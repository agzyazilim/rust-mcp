//! Warm validation slots for changeset candidates.
//!
//! Every changeset has its own candidate copy. Compiling that copy in place
//! gives each change a new source path and an empty Cargo target directory, so
//! every validation rebuilds the complete dependency graph. A slot is a
//! server-owned directory with a stable source path and a retained target
//! directory. Before each validation the slot source is reconciled byte for
//! byte with the recorded candidate revision, and Cargo then runs normally.
//!
//! Layout (under the configured `change.scratch_dir`):
//!
//! ```text
//! <scratch>/slots/<workspace-key>-<n>/candidate/   reconciled source tree
//! <scratch>/slots/<workspace-key>-<n>/cache/       retained Cargo target
//! <scratch>/slots/<workspace-key>-<n>/state        present only while clean
//! <scratch>/slots/<workspace-key>-<n>.lock         cross-process lock
//! ```
//!
//! A slot never answers a request by itself: it stores artifacts, not
//! verdicts. Freshness is decided by Cargo, and the slot removes the cases in
//! which Cargo's file timestamps cannot see a change:
//!
//! - only existing `.rs` files changed: Cargo's incremental state is kept;
//! - any other file changed, appeared, or disappeared: every workspace unit is
//!   invalidated, because build scripts and procedural macros may read files
//!   that Cargo does not track, and only external dependencies stay warm;
//! - a manifest, lockfile, build script, toolchain file, or Cargo
//!   configuration changed: the retained target directory is removed;
//! - the previous run did not finish cleanly: the slot has no state file and
//!   is removed before use.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions, TryLockError},
    io,
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use super::{capture::sha256_hex, store::write_atomic};

const SLOTS_DIR: &str = "slots";
const SOURCE_DIR: &str = "candidate";
const CACHE_DIR: &str = "cache";
const STATE_FILE: &str = "state";
const STATE_HEADER: &str = "agz-rust-mcp-warm-slot-v1";
const INCREMENTAL_DIR: &str = "incremental";
/// `<cache>/<workspace>/<mode>/<triple>/<profile>/incremental`.
const INCREMENTAL_SEARCH_DEPTH: usize = 5;
/// Slots retained across all workspaces that share one scratch directory.
const MAX_SLOTS: usize = 8;
/// A retained target directory above this size is dropped after its run.
const MAX_CACHE_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// Candidate-relative path to its recorded SHA-256 and byte length.
pub(crate) type ExpectedFiles = BTreeMap<String, (String, u64)>;

/// How much of the retained target directory the next Cargo run may reuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotReuse {
    /// Nothing: the target directory starts empty.
    Cold,
    /// External dependencies only; every workspace unit is rebuilt.
    Dependencies,
    /// Everything Cargo considers fresh, including incremental state.
    Incremental,
}

impl SlotReuse {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Cold => "cold",
            Self::Dependencies => "dependencies",
            Self::Incremental => "incremental",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SlotPool {
    root: PathBuf,
    per_workspace: u64,
    ttl: Duration,
}

impl SlotPool {
    pub(crate) fn new(scratch_root: &Path, per_workspace: u64, ttl_ms: u64) -> Self {
        Self {
            root: scratch_root.join(SLOTS_DIR),
            per_workspace,
            ttl: Duration::from_millis(ttl_ms),
        }
    }

    pub(crate) const fn enabled(&self) -> bool {
        self.per_workspace > 0
    }

    /// Locks a slot for `workspace_root` and reconciles it with the candidate.
    ///
    /// `Ok(None)` means that slots are disabled or all of them are in use; the
    /// caller then validates with the per-change target directory.
    ///
    /// # Errors
    ///
    /// Returns a bounded reason when the slot could not be reconciled. The slot
    /// is left without a state file, so its next user starts cold.
    pub(crate) fn acquire(
        &self,
        workspace_root: &Path,
        candidate_root: &Path,
        expected: &ExpectedFiles,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<WarmSlot>, String> {
        if !self.enabled() {
            return Ok(None);
        }
        ensure_plain_directory(&self.root)?;
        let key = workspace_key(workspace_root);
        for index in 0..self.per_workspace {
            let name = format!("{key}-{index}");
            let Some(lock) = SlotLock::try_acquire(&self.lock_path(&name))? else {
                continue;
            };
            let dir = self.root.join(&name);
            if fs::symlink_metadata(&dir).is_err() {
                self.evict_to(MAX_SLOTS - 1);
            }
            return WarmSlot::prepare(dir, lock, candidate_root, expected, cancelled).map(Some);
        }
        Ok(None)
    }

    /// Removes slots that no validation has used within the scratch TTL.
    /// Returns the number of removed slots and bounded cleanup warnings.
    pub(crate) fn sweep(&self) -> (u64, Vec<String>) {
        let mut removed = 0;
        let mut warnings = Vec::new();
        for (name, used_at) in self.slots() {
            let expired = used_at.elapsed().is_ok_and(|idle| idle >= self.ttl);
            if !expired {
                continue;
            }
            match self.remove_unlocked(&name) {
                Ok(true) => removed += 1,
                Ok(false) => {}
                Err(error) => warnings.push(error),
            }
        }
        (removed, warnings)
    }

    /// Best-effort bound on the number of retained slots, least recent first.
    fn evict_to(&self, limit: usize) {
        let mut slots = self.slots();
        slots.sort_by_key(|(_, used_at)| *used_at);
        let mut retained = slots.len();
        for (name, _) in slots {
            if retained <= limit {
                break;
            }
            if matches!(self.remove_unlocked(&name), Ok(true)) {
                retained -= 1;
            }
        }
    }

    fn slots(&self) -> Vec<(String, SystemTime)> {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|entry| {
                let metadata = fs::symlink_metadata(entry.path()).ok()?;
                if !metadata.is_dir() {
                    return None;
                }
                let used_at = fs::metadata(entry.path().join(STATE_FILE))
                    .and_then(|state| state.modified())
                    .or_else(|_| metadata.modified())
                    .ok()?;
                Some((entry.file_name().into_string().ok()?, used_at))
            })
            .collect()
    }

    /// The lock file stays in place: unlinking it would let two processes hold
    /// locks on different files behind the same name.
    fn remove_unlocked(&self, name: &str) -> Result<bool, String> {
        let Some(_lock) = SlotLock::try_acquire(&self.lock_path(name))? else {
            return Ok(false);
        };
        remove_path(&self.root.join(name))?;
        Ok(true)
    }

    fn lock_path(&self, name: &str) -> PathBuf {
        self.root.join(format!("{name}.lock"))
    }
}

/// Exclusive use of one reconciled slot for the duration of a validation.
#[derive(Debug)]
pub(crate) struct WarmSlot {
    dir: PathBuf,
    global_inputs: String,
    reuse: SlotReuse,
    changed_files: usize,
    _lock: SlotLock,
}

impl WarmSlot {
    fn prepare(
        dir: PathBuf,
        lock: SlotLock,
        candidate_root: &Path,
        expected: &ExpectedFiles,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Self, String> {
        let now = SystemTime::now();
        let global_inputs = global_inputs_digest(expected);
        let state = read_state(&dir);
        // Without a state file an interrupted run can only be followed by a
        // cold one. It is written again by `release`.
        remove_path(&dir.join(STATE_FILE))?;
        // Reconciled files are stamped with the current time. A clock that ran
        // backwards could hide them from Cargo, so it is treated as unknown.
        let retained = state
            .is_some_and(|state| state.global_inputs == global_inputs && state.released_at < now);
        if !retained {
            remove_path(&dir)?;
        }
        let source = dir.join(SOURCE_DIR);
        let cache = dir.join(CACHE_DIR);
        for path in [&dir, &source, &cache] {
            ensure_plain_directory(path)?;
        }
        let delta = reconcile(candidate_root, &source, expected, now, cancelled)?;
        let reuse = if !retained {
            SlotReuse::Cold
        } else if delta.structural {
            invalidate_workspace_units(&source, &cache, expected, now)?;
            SlotReuse::Dependencies
        } else {
            SlotReuse::Incremental
        };
        Ok(Self {
            dir,
            global_inputs,
            reuse,
            changed_files: delta.changed_files,
            _lock: lock,
        })
    }

    pub(crate) fn source_dir(&self) -> PathBuf {
        self.dir.join(SOURCE_DIR)
    }

    pub(crate) fn cache_dir(&self) -> PathBuf {
        self.dir.join(CACHE_DIR)
    }

    /// Names the candidate copy instead of the slot in a reported command. The
    /// next validation replaces the slot source, so a recorded command that
    /// names the slot would later build another candidate. Both directories hold
    /// the same bytes while the slot is held.
    ///
    /// The comparison starts below the shared scratch root because the process
    /// layer may spell that root differently on Windows.
    pub(crate) fn command_for_candidate(&self, command: &str, candidate_dir: &Path) -> String {
        let source = self.source_dir();
        let below_scratch = self.dir.ancestors().nth(2).and_then(|scratch| {
            Some((
                source.strip_prefix(scratch).ok()?,
                candidate_dir.strip_prefix(scratch).ok()?,
            ))
        });
        match below_scratch {
            Some((slot, candidate)) => command.replace(
                slot.to_string_lossy().as_ref(),
                candidate.to_string_lossy().as_ref(),
            ),
            None => command.to_owned(),
        }
    }

    pub(crate) const fn reuse(&self) -> SlotReuse {
        self.reuse
    }

    pub(crate) const fn changed_files(&self) -> usize {
        self.changed_files
    }

    /// Ends the validation. `reusable` must be false unless every Cargo process
    /// finished and was reaped; the slot then stays cold for its next user.
    ///
    /// # Errors
    ///
    /// Returns a bounded reason when the slot could not be retained.
    pub(crate) fn release(self, reusable: bool) -> Result<(), String> {
        if !reusable {
            return Ok(());
        }
        let cache = self.cache_dir();
        if directory_bytes(&cache, MAX_CACHE_BYTES) > MAX_CACHE_BYTES {
            return remove_path(&cache);
        }
        let released_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "the system clock is before the Unix epoch".to_owned())?;
        let state = format!(
            "{STATE_HEADER}\n{}\n{}\n",
            self.global_inputs,
            released_at.as_nanos()
        );
        write_atomic(&self.dir.join(STATE_FILE), state.as_bytes())
    }
}

#[derive(Debug)]
struct SlotLock {
    file: File,
}

impl SlotLock {
    fn try_acquire(path: &Path) -> Result<Option<Self>, String> {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .map_err(|error| format!("could not open {}: {error}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { file })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => {
                Err(format!("could not lock {}: {error}", path.display()))
            }
        }
    }
}

impl Drop for SlotLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

struct SlotState {
    global_inputs: String,
    released_at: SystemTime,
}

fn read_state(dir: &Path) -> Option<SlotState> {
    let text = fs::read_to_string(dir.join(STATE_FILE)).ok()?;
    let mut lines = text.lines();
    if lines.next()? != STATE_HEADER {
        return None;
    }
    let global_inputs = lines.next()?.to_owned();
    let nanos = lines.next()?.parse::<u64>().ok()?;
    Some(SlotState {
        global_inputs,
        released_at: UNIX_EPOCH.checked_add(Duration::from_nanos(nanos))?,
    })
}

struct SlotDelta {
    changed_files: usize,
    /// Something other than the contents of an existing `.rs` file changed.
    structural: bool,
}

/// Makes `source` hold exactly the `expected` files. Unchanged files keep their
/// timestamps; every written file is stamped with `now`.
fn reconcile(
    candidate_root: &Path,
    source: &Path,
    expected: &ExpectedFiles,
    now: SystemTime,
    cancelled: &dyn Fn() -> bool,
) -> Result<SlotDelta, String> {
    let mut delta = SlotDelta {
        changed_files: 0,
        structural: false,
    };
    let mut directories = BTreeSet::new();
    for relative in expected.keys() {
        let relative = plain_relative(relative)?;
        directories.extend(relative.ancestors().skip(1).map(Path::to_owned));
    }
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let directory = source.join(&relative);
        let entries = fs::read_dir(&directory)
            .map_err(|error| format!("could not list {}: {error}", directory.display()))?;
        for entry in entries {
            let entry = entry
                .map_err(|error| format!("could not list {}: {error}", directory.display()))?;
            let child = relative.join(entry.file_name());
            let metadata = fs::symlink_metadata(entry.path())
                .map_err(|error| format!("could not stat {}: {error}", entry.path().display()))?;
            if metadata.is_dir() && directories.contains(&child) {
                pending.push(child);
            } else if !metadata.is_file() || !expected.contains_key(&slash_path(&child)) {
                remove_path(&entry.path())?;
                delta.changed_files += 1;
                delta.structural = true;
            }
        }
    }
    for (name, (sha256, bytes)) in expected {
        if cancelled() {
            return Err("cancelled while the warm slot was reconciled".to_owned());
        }
        let relative = plain_relative(name)?;
        let target = source.join(relative);
        let exists = target.is_file();
        if exists && file_matches(&target, sha256, *bytes) {
            continue;
        }
        let contents = fs::read(candidate_root.join(relative))
            .map_err(|error| format!("candidate file {name} could not be read: {error}"))?;
        if contents.len() as u64 != *bytes || sha256_hex(&contents) != *sha256 {
            return Err(format!(
                "candidate file {name} does not match the recorded revision"
            ));
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
        }
        fs::write(&target, &contents)
            .map_err(|error| format!("could not write {}: {error}", target.display()))?;
        stamp(&target, now)?;
        delta.changed_files += 1;
        delta.structural |= !exists || relative.extension().is_none_or(|kind| kind != "rs");
    }
    Ok(delta)
}

/// Makes Cargo rebuild every workspace unit, including build-script runs, while
/// registry and Git dependencies outside the slot source stay fresh.
fn invalidate_workspace_units(
    source: &Path,
    cache: &Path,
    expected: &ExpectedFiles,
    now: SystemTime,
) -> Result<(), String> {
    for name in expected.keys() {
        stamp(&source.join(plain_relative(name)?), now)?;
    }
    remove_named_directories(cache, INCREMENTAL_DIR, INCREMENTAL_SEARCH_DEPTH)
}

fn remove_named_directories(root: &Path, name: &str, depth: usize) -> Result<(), String> {
    if depth == 0 {
        return Ok(());
    }
    let Ok(entries) = fs::read_dir(root) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        if entry.file_name() == name {
            remove_path(&entry.path())?;
        } else {
            remove_named_directories(&entry.path(), name, depth - 1)?;
        }
    }
    Ok(())
}

/// Digest over the inputs that select the dependency graph, the compiler, or
/// code that Cargo runs while building.
fn global_inputs_digest(expected: &ExpectedFiles) -> String {
    let mut text = String::new();
    for (name, (sha256, _)) in expected {
        let file = name.rsplit('/').next().unwrap_or(name);
        if matches!(
            file,
            "Cargo.toml" | "Cargo.lock" | "build.rs" | "rust-toolchain" | "rust-toolchain.toml"
        ) || name.split('/').any(|component| component == ".cargo")
        {
            text.push_str(name);
            text.push('\0');
            text.push_str(sha256);
            text.push('\n');
        }
    }
    sha256_hex(text.as_bytes())
}

fn workspace_key(workspace_root: &Path) -> String {
    let mut key = sha256_hex(
        format!(
            "agz-rust-mcp-warm-slot\0{}",
            workspace_root.as_os_str().to_string_lossy()
        )
        .as_bytes(),
    );
    // Short for the same MAX_PATH reason as the gate cache directory name.
    key.truncate(16);
    key
}

fn plain_relative(name: &str) -> Result<&Path, String> {
    let path = Path::new(name);
    if name.is_empty()
        || !path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return Err(format!(
            "candidate path {name} is not a plain relative path"
        ));
    }
    Ok(path)
}

fn slash_path(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn file_matches(path: &Path, sha256: &str, bytes: u64) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.len() == bytes)
        && fs::read(path).is_ok_and(|contents| sha256_hex(&contents) == sha256)
}

fn stamp(path: &Path, now: SystemTime) -> Result<(), String> {
    OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(now))
        .map_err(|error| format!("could not stamp {}: {error}", path.display()))
}

/// Total size of regular files, stopping once `limit` is exceeded.
fn directory_bytes(root: &Path, limit: u64) -> u64 {
    let mut total = 0_u64;
    let mut pending = vec![root.to_owned()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if metadata.is_dir() {
                pending.push(entry.path());
            } else {
                total = total.saturating_add(metadata.len());
                if total > limit {
                    return total;
                }
            }
        }
    }
    total
}

fn ensure_plain_directory(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path)
        .map_err(|error| format!("could not create {}: {error}", path.display()))?;
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
        Ok(())
    } else {
        Err(format!("{} is not a plain directory", path.display()))
    }
}

/// Removes a subtree without following symlinks; a missing path is success.
fn remove_path(path: &Path) -> Result<(), String> {
    let result = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match result {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(format!("could not remove {}: {error}", path.display()))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        base: PathBuf,
        candidate: PathBuf,
        pool: SlotPool,
    }

    impl Fixture {
        fn new(files: &[(&str, &str)]) -> Self {
            let base = fs::canonicalize(std::env::temp_dir())
                .expect("canonical temp directory")
                .join(format!(
                    "agz-warm-slot-{}-{}",
                    std::process::id(),
                    SEQUENCE.fetch_add(1, Ordering::Relaxed)
                ));
            let candidate = base.join("change/candidate");
            fs::create_dir_all(&candidate).expect("create candidate");
            let fixture = Self {
                pool: SlotPool::new(&base, 1, 60_000),
                base,
                candidate,
            };
            for (name, contents) in files {
                fixture.write(name, contents);
            }
            fixture
        }

        fn write(&self, name: &str, contents: &str) {
            let path = self.candidate.join(name);
            fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
            fs::write(path, contents).expect("write candidate file");
        }

        fn expected(&self) -> ExpectedFiles {
            let mut files = ExpectedFiles::new();
            let mut pending = vec![self.candidate.clone()];
            while let Some(directory) = pending.pop() {
                for entry in fs::read_dir(directory).expect("list").flatten() {
                    if entry.path().is_dir() {
                        pending.push(entry.path());
                        continue;
                    }
                    let bytes = fs::read(entry.path()).expect("read");
                    let relative = entry.path();
                    let relative = relative.strip_prefix(&self.candidate).expect("relative");
                    files.insert(
                        slash_path(relative),
                        (sha256_hex(&bytes), bytes.len() as u64),
                    );
                }
            }
            files
        }

        fn acquire(&self) -> WarmSlot {
            self.pool
                .acquire(
                    Path::new("/workspace"),
                    &self.candidate,
                    &self.expected(),
                    &|| false,
                )
                .expect("reconcile slot")
                .expect("free slot")
        }

        /// One validation that leaves a marker in the retained target.
        fn cycle(&self) -> SlotReuse {
            let slot = self.acquire();
            let reuse = slot.reuse();
            assert_eq!(
                slot.cache_dir().join("marker").exists(),
                reuse != SlotReuse::Cold,
                "only a cold slot may start with an empty target"
            );
            fs::write(slot.cache_dir().join("marker"), b"artifact").expect("write marker");
            slot.release(true).expect("release slot");
            reuse
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    const PROJECT: &[(&str, &str)] = &[
        ("Cargo.toml", "[package]"),
        ("src/lib.rs", "pub fn a() {}"),
        ("src/nested/b.rs", "pub fn b() {}"),
        ("data/table.sql", "select 1"),
    ];

    #[test]
    fn reuse_depends_on_what_changed() {
        let fixture = Fixture::new(PROJECT);
        assert_eq!(fixture.cycle(), SlotReuse::Cold);
        assert_eq!(fixture.cycle(), SlotReuse::Incremental);
        fixture.write("src/lib.rs", "pub fn a() { let _x = 1; }");
        assert_eq!(fixture.cycle(), SlotReuse::Incremental);
        fixture.write("data/table.sql", "select 2");
        assert_eq!(fixture.cycle(), SlotReuse::Dependencies);
        fixture.write("src/added.rs", "");
        assert_eq!(fixture.cycle(), SlotReuse::Dependencies);
        fs::remove_file(fixture.candidate.join("src/added.rs")).expect("remove");
        assert_eq!(fixture.cycle(), SlotReuse::Dependencies);
        for global in ["Cargo.toml", "build.rs", ".cargo/config.toml", "Cargo.lock"] {
            fixture.write(global, "changed = true");
            assert_eq!(fixture.cycle(), SlotReuse::Cold, "{global}");
        }
    }

    #[test]
    fn an_unfinished_run_is_never_reused() {
        let fixture = Fixture::new(PROJECT);
        fixture.cycle();
        let slot = fixture.acquire();
        assert_eq!(slot.reuse(), SlotReuse::Incremental);
        slot.release(false).expect("release");
        assert_eq!(fixture.cycle(), SlotReuse::Cold);
        drop(fixture.acquire());
        assert_eq!(fixture.cycle(), SlotReuse::Cold);
    }

    #[test]
    fn the_slot_source_is_byte_exact_after_foreign_writes() {
        let fixture = Fixture::new(PROJECT);
        let slot = fixture.acquire();
        let source = slot.source_dir();
        fs::write(source.join("src/lib.rs"), b"tampered").expect("tamper");
        fs::write(source.join("src/generated.rs"), b"left behind").expect("extra");
        fs::create_dir_all(source.join("empty/tree")).expect("extra directory");
        #[cfg(unix)]
        std::os::unix::fs::symlink("/", source.join("src/escape")).expect("symlink");
        slot.release(true).expect("release");

        let slot = fixture.acquire();
        assert_eq!(slot.reuse(), SlotReuse::Dependencies);
        assert_eq!(
            fs::read(source.join("src/lib.rs")).expect("read"),
            b"pub fn a() {}"
        );
        for extra in ["src/generated.rs", "src/escape", "empty"] {
            assert!(
                fs::symlink_metadata(source.join(extra)).is_err(),
                "{extra} must be removed"
            );
        }
    }

    #[test]
    fn reported_commands_name_the_candidate_copy() {
        let fixture = Fixture::new(PROJECT);
        let slot = fixture.acquire();
        let manifest = |root: &Path| {
            format!(
                "cargo check --manifest-path {} --locked",
                root.join("Cargo.toml").display()
            )
        };
        assert_eq!(
            slot.command_for_candidate(&manifest(&slot.source_dir()), &fixture.candidate),
            manifest(&fixture.candidate)
        );
    }

    #[test]
    fn a_busy_slot_is_not_shared() {
        let fixture = Fixture::new(PROJECT);
        let held = fixture.acquire();
        let second = fixture
            .pool
            .acquire(
                Path::new("/workspace"),
                &fixture.candidate,
                &fixture.expected(),
                &|| false,
            )
            .expect("busy is not an error");
        assert!(second.is_none());
        drop(held);
        fixture.acquire();
    }

    #[test]
    fn mismatched_candidate_bytes_and_cancellation_are_refused() {
        let fixture = Fixture::new(PROJECT);
        let expected = fixture.expected();
        fixture.write("src/lib.rs", "pub fn different() {}");
        let workspace = Path::new("/workspace");
        let mismatch = fixture
            .pool
            .acquire(workspace, &fixture.candidate, &expected, &|| false);
        assert!(mismatch.is_err_and(|reason| reason.contains("src/lib.rs")));
        let cancelled = fixture
            .pool
            .acquire(workspace, &fixture.candidate, &expected, &|| true);
        assert!(cancelled.is_err_and(|reason| reason.contains("cancelled")));
        let mut escaping = fixture.expected();
        escaping.insert("../outside".to_owned(), (String::new(), 0));
        assert!(
            fixture
                .pool
                .acquire(workspace, &fixture.candidate, &escaping, &|| false)
                .is_err()
        );
    }

    #[test]
    fn retention_is_bounded_and_skips_locked_slots() {
        let fixture = Fixture::new(PROJECT);
        for index in 0..MAX_SLOTS + 3 {
            let slot = fixture
                .pool
                .acquire(
                    Path::new(&format!("/workspace-{index}")),
                    &fixture.candidate,
                    &fixture.expected(),
                    &|| false,
                )
                .expect("reconcile")
                .expect("slot");
            slot.release(true).expect("release");
        }
        assert_eq!(fixture.pool.slots().len(), MAX_SLOTS);

        let expired = SlotPool::new(&fixture.base, 1, 0);
        let held = fixture.acquire();
        let (removed, warnings) = expired.sweep();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(removed, MAX_SLOTS as u64 - 1);
        drop(held);
        assert_eq!(expired.slots().len(), 1);
    }

    #[test]
    fn a_disabled_pool_creates_nothing() {
        let fixture = Fixture::new(PROJECT);
        let pool = SlotPool::new(&fixture.base, 0, 60_000);
        let slot = pool
            .acquire(
                Path::new("/workspace"),
                &fixture.candidate,
                &fixture.expected(),
                &|| false,
            )
            .expect("disabled");
        assert!(slot.is_none());
        assert!(!fixture.base.join(SLOTS_DIR).exists());
    }
}
