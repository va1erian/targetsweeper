//! Finding Cargo `target` directories on the fixed drives.
//!
//! A directory qualifies only when every check holds: it is named `target`,
//! its parent has a `Cargo.toml`, it carries Cargo's cache marker
//! (`CACHEDIR.TAG` with the cache-directory signature, or `.rustc_info.json`),
//! and neither it nor anything on the way to it is a reparse point. The same
//! verification runs again immediately before a deletion, so a directory the
//! scanner missed can never be removed by a stale row.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use crate::format;
use crate::pool::{self, Queue};

/// Cargo's cache-directory signature, the first line of `target/CACHEDIR.TAG`.
const CACHE_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
/// `winnt.h`: `FILE_ATTRIBUTE_REPARSE_POINT` — a symlink, junction or other
/// reparse point. The walker never traverses one.
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
/// Directories that never hold a Cargo target and cost a lot to walk.
const SKIP: &[&str] = &[
    "$recycle.bin",
    "$winreagent",
    "config.msi",
    "msocache",
    "node_modules",
    "onedrivetemp",
    "perflogs",
    "program files",
    "program files (x86)",
    "programdata",
    "recovery",
    "system volume information",
    "windows",
    "windows.old",
    ".cargo",
    ".git",
    ".hg",
    ".rustup",
    ".svn",
];
/// How often the walker reports progress.
const PROGRESS_EVERY: Duration = Duration::from_millis(150);

/// One verified Cargo target directory, with the numbers the list shows.
///
/// The text fields are shared (`Arc`) so streaming a batch into the list can
/// copy a row without allocating its strings.
#[derive(Clone, Debug)]
pub struct Target {
    /// The `…\project\target` directory.
    pub path: Arc<Path>,
    /// The project directory's name.
    pub project: Arc<str>,
    /// Total logical bytes under the target directory.
    pub size: u64,
    /// The number of files under the target directory.
    pub files: u64,
    /// The newest file modification time seen, if any.
    pub modified: Option<SystemTime>,
    /// `path` preformatted for the list (lossy on non-Unicode names).
    pub path_text: Arc<str>,
    /// `size` preformatted for the list.
    pub size_text: Arc<str>,
    /// `modified` preformatted for the list.
    pub modified_text: Arc<str>,
}

/// What a scan found and what it could not read.
#[derive(Debug, Default)]
pub struct ScanOutcome {
    /// The verified target directories, in the order they were found.
    pub targets: Vec<Target>,
    /// The directories visited.
    pub dirs: u64,
    /// Entries that could not be read (permissions, locked files).
    pub errors: u64,
    /// Whether the scan stopped early because it was cancelled.
    pub cancelled: bool,
}

/// The fixed local drives to scan, as `C:\`-style roots.
#[cfg(windows)]
pub fn fixed_drives() -> Vec<PathBuf> {
    use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    use windows::Win32::System::WindowsProgramming::DRIVE_FIXED;
    use windows::core::PCWSTR;

    let mask = unsafe { GetLogicalDrives() };
    let mut roots = Vec::new();
    for index in 0..26u32 {
        if mask & (1 << index) == 0 {
            continue;
        }
        let letter = (b'A' + index as u8) as char;
        let root = format!("{letter}:\\");
        let mut wide: Vec<u16> = root.encode_utf16().collect();
        wide.push(0);
        let kind = unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) };
        if kind == DRIVE_FIXED {
            roots.push(PathBuf::from(root));
        }
    }
    roots
}

/// A non-Windows placeholder: the app is built for Windows, this keeps the
/// crate checkable elsewhere.
#[cfg(not(windows))]
pub fn fixed_drives() -> Vec<PathBuf> {
    vec![PathBuf::from("/")]
}

/// Walks `roots` on several threads and returns every verified target
/// directory. Both callbacks run on the calling thread, every
/// [`PROGRESS_EVERY`]: `found` once for each target measured since, so a caller
/// can show results while the scan is still running, then `progress` with a
/// directory being walked, the number of directories visited and the number of
/// targets found.
pub fn scan(
    roots: &[PathBuf],
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path, u64, usize),
    found: &mut dyn FnMut(&Target),
) -> ScanOutcome {
    let walker = Walker {
        cancel,
        dirs: AtomicU64::new(0),
        errors: AtomicU64::new(0),
        found: Mutex::new(Vec::new()),
        current: Mutex::new(PathBuf::new()),
        want_current: AtomicBool::new(true),
    };
    let mut targets = Vec::new();
    let mut deliver = |targets: &mut Vec<Target>| {
        let fresh = std::mem::take(&mut *lock(&walker.found));
        fresh.iter().for_each(&mut *found);
        targets.extend(fresh);
    };
    pool::run(
        pool::workers(),
        roots.iter().cloned().map(Job::Walk).collect(),
        |job, queue| walker.work(job, queue),
        PROGRESS_EVERY,
        &mut || {
            deliver(&mut targets);
            let current = lock(&walker.current).clone();
            walker.want_current.store(true, Ordering::Relaxed);
            progress(&current, walker.dirs.load(Ordering::Relaxed), targets.len());
        },
    );
    deliver(&mut targets);
    ScanOutcome {
        targets,
        dirs: walker.dirs.into_inner(),
        errors: walker.errors.into_inner(),
        cancelled: cancel.load(Ordering::Relaxed),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

enum Job {
    /// Look for targets in a directory.
    Walk(PathBuf),
    /// Add the files of a directory to a target's numbers.
    Measure(Arc<Measure>, PathBuf),
}

/// A verified target being measured.
struct Measure {
    path: PathBuf,
    size: AtomicU64,
    files: AtomicU64,
    modified: Mutex<Option<SystemTime>>,
    /// Directories not measured yet.
    pending: AtomicUsize,
    /// Whether a cancelled scan skipped some of them.
    partial: AtomicBool,
}

/// One scan, shared by the workers.
struct Walker<'a> {
    cancel: &'a AtomicBool,
    dirs: AtomicU64,
    errors: AtomicU64,
    /// The targets measured since they were last delivered.
    found: Mutex<Vec<Target>>,
    /// A recently visited directory, refreshed when `want_current` is set.
    current: Mutex<PathBuf>,
    want_current: AtomicBool,
}

impl Walker<'_> {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn work(&self, job: Job, queue: &Queue<Job>) {
        match job {
            Job::Walk(dir) => self.walk(&dir, queue),
            Job::Measure(target, dir) => {
                self.measure(&target, &dir, queue);
                if target.pending.fetch_sub(1, Ordering::AcqRel) == 1
                    && !target.partial.load(Ordering::Relaxed)
                {
                    lock(&self.found).push(target.finish());
                }
            }
        }
    }

    fn walk(&self, dir: &Path, queue: &Queue<Job>) {
        if self.cancelled() {
            return;
        }
        self.dirs.fetch_add(1, Ordering::Relaxed);
        if self.want_current.load(Ordering::Relaxed)
            && self.want_current.swap(false, Ordering::Relaxed)
        {
            *lock(&self.current) = dir.to_path_buf();
        }

        let Ok(entries) = fs::read_dir(dir) else {
            self.errors.fetch_add(1, Ordering::Relaxed);
            return;
        };
        for entry in entries {
            if self.cancelled() {
                return;
            }
            // `DirEntry::metadata` does not traverse a symlink.
            let Ok((entry, metadata)) = entry.and_then(|entry| {
                let metadata = entry.metadata()?;
                Ok((entry, metadata))
            }) else {
                self.errors.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            if is_reparse(&metadata) || !metadata.is_dir() {
                continue;
            }
            // A name with an unpaired surrogate is not UTF-8; compare lossily
            // and keep walking so its subtree is not silently skipped.
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if SKIP.iter().any(|skip| name.eq_ignore_ascii_case(skip)) {
                continue;
            }
            let child = entry.path();
            if name.eq_ignore_ascii_case("target") && is_project_target(&child) {
                // A verified target holds build artifacts, not projects.
                let target = Arc::new(Measure::new(child.clone()));
                queue.push(Job::Measure(target, child));
                continue;
            }
            queue.push(Job::Walk(child));
        }
    }

    /// Adds the files in `dir` to `target`, never descending into a reparse
    /// point.
    fn measure(&self, target: &Arc<Measure>, dir: &Path, queue: &Queue<Job>) {
        if self.cancelled() {
            target.partial.store(true, Ordering::Relaxed);
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let (mut size, mut files) = (0, 0);
        let mut modified: Option<SystemTime> = None;
        for entry in entries.flatten() {
            // `DirEntry::metadata` does not traverse a symlink.
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if is_reparse(&metadata) {
                continue;
            }
            modified = modified.max(metadata.modified().ok());
            if metadata.is_dir() {
                target.pending.fetch_add(1, Ordering::Relaxed);
                queue.push(Job::Measure(Arc::clone(target), entry.path()));
            } else {
                size += metadata.len();
                files += 1;
            }
        }
        target.size.fetch_add(size, Ordering::Relaxed);
        target.files.fetch_add(files, Ordering::Relaxed);
        let mut newest = lock(&target.modified);
        *newest = newest.max(modified);
    }
}

/// Verifies that `path` is a Cargo `target` directory that may be deleted:
/// named `target`, not a reparse point itself, on a path with no reparse
/// point, and marked by Cargo (`Cargo.toml` next to it plus a cache marker).
pub fn verify_target(path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err("path is not absolute".into());
    }
    if !path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("target"))
    {
        return Err("the directory is not named `target`".into());
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err("the path contains `..`".into());
    }

    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if !metadata.is_dir() {
        return Err("not a directory".into());
    }
    if is_reparse(&metadata) {
        return Err("the target directory is a reparse point (symlink or junction)".into());
    }

    // A symlinked project directory would make the path point outside where
    // the user believes it does, so refuse any reparse point on the way up.
    let mut ancestor = path.parent();
    while let Some(dir) = ancestor {
        let metadata = fs::symlink_metadata(dir)
            .map_err(|error| format!("cannot read {}: {error}", dir.display()))?;
        if is_reparse(&metadata) {
            return Err(format!(
                "{} is a reparse point (symlink or junction)",
                dir.display()
            ));
        }
        if !metadata.is_dir() {
            return Err(format!("{} is not a directory", dir.display()));
        }
        ancestor = dir.parent();
    }

    if !is_project_target(path) {
        return Err(
            "not a Cargo target directory (missing Cargo.toml or the Cargo cache marker)".into(),
        );
    }
    Ok(())
}

/// Whether `path` looks like a Cargo `target`: its parent has a regular
/// `Cargo.toml` and the directory carries a Cargo cache marker.
fn is_project_target(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    if !is_plain_file(&parent.join("Cargo.toml")) {
        return false;
    }
    let tag = path.join("CACHEDIR.TAG");
    if is_plain_file(&tag) && fs::read(&tag).is_ok_and(|bytes| bytes.starts_with(CACHE_SIGNATURE)) {
        return true;
    }
    is_plain_file(&path.join(".rustc_info.json"))
}

/// Whether `path` is a regular file and not a reparse point.
fn is_plain_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file() && !is_reparse(&metadata))
}

/// Whether `metadata` describes a reparse point (symlink, junction or other
/// Windows reparse tag). Renamed for its use in the safety checks.
pub(crate) fn is_reparse(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

/// Whether `metadata` (usually from `symlink_metadata`) describes a directory
/// or a directory reparse point. Rust's `Metadata::is_dir` is false for
/// reparse points, so the directory attribute is read directly; a junction
/// must be removed with `remove_dir`, which deletes the link and not its
/// target.
pub(crate) fn is_directory(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // winnt.h: FILE_ATTRIBUTE_DIRECTORY.
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
        metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0
    }
    #[cfg(not(windows))]
    {
        metadata.is_dir()
    }
}

impl Measure {
    fn new(path: PathBuf) -> Measure {
        Measure {
            path,
            size: AtomicU64::new(0),
            files: AtomicU64::new(0),
            modified: Mutex::new(None),
            pending: AtomicUsize::new(1),
            partial: AtomicBool::new(false),
        }
    }

    /// The finished measurement as a list row.
    fn finish(&self) -> Target {
        let path = self.path.as_path();
        let size = self.size.load(Ordering::Relaxed);
        let modified = *lock(&self.modified);
        let project = path
            .parent()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        Target {
            project: Arc::from(project),
            path_text: Arc::from(path.to_string_lossy().into_owned()),
            path: Arc::from(path),
            size,
            files: self.files.load(Ordering::Relaxed),
            modified,
            size_text: Arc::from(format::human_size(size)),
            modified_text: Arc::from(
                modified
                    .map(format::local_stamp)
                    .unwrap_or_else(|| "unknown".into()),
            ),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    /// A unique scratch directory that removes itself.
    pub(crate) struct Scratch(PathBuf);

    impl Scratch {
        pub(crate) fn new(label: &str) -> Scratch {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("targetsweeper-{label}-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create the scratch directory");
            Scratch(path)
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Writes a project with a Cargo-marked target under `root`.
    pub(crate) fn cargo_target(root: &Path, project: &str) -> PathBuf {
        let project_dir = root.join(project);
        let target = project_dir.join("target");
        fs::create_dir_all(&target).expect("create the target directory");
        fs::write(project_dir.join("Cargo.toml"), "[package]\nname = \"x\"\n")
            .expect("write Cargo.toml");
        fs::write(
            target.join("CACHEDIR.TAG"),
            format!(
                "{}{}",
                String::from_utf8_lossy(CACHE_SIGNATURE),
                "\n# cache\n"
            ),
        )
        .expect("write the cache tag");
        fs::create_dir_all(target.join("debug")).expect("create a build directory");
        fs::write(target.join("debug").join("app.exe"), vec![0u8; 2048])
            .expect("write an artifact");
        target
    }

    #[test]
    fn a_scan_finds_only_verified_targets() {
        let scratch = Scratch::new("scan");
        let root = scratch.path();
        let real = cargo_target(root, "real");
        // A `target` without a Cargo.toml next to it is not a Cargo target.
        fs::create_dir_all(root.join("stray").join("target")).unwrap();
        // A project whose target lacks both markers is not verified.
        let no_marker = root.join("unmarked");
        fs::create_dir_all(no_marker.join("target")).unwrap();
        fs::write(no_marker.join("Cargo.toml"), "[package]\n").unwrap();
        // A directory that is skipped outright.
        fs::create_dir_all(root.join("node_modules").join("x").join("target")).unwrap();

        let cancel = AtomicBool::new(false);
        let streamed = std::cell::RefCell::new(Vec::new());
        let outcome = scan(
            &[root.to_path_buf()],
            &cancel,
            &mut |_, _, _| {},
            &mut |target| {
                streamed
                    .borrow_mut()
                    .push(target.path.as_ref().to_path_buf())
            },
        );
        let found: Vec<&Path> = outcome.targets.iter().map(|t| t.path.as_ref()).collect();
        assert_eq!(found, vec![real.as_path()]);
        assert_eq!(
            streamed.borrow().as_slice(),
            std::slice::from_ref(&real),
            "the target was streamed as it was found"
        );
        assert!(outcome.targets[0].size >= 2048);
        assert!(outcome.targets[0].files >= 1);
        assert!(!outcome.cancelled);
    }

    #[test]
    fn a_scan_stops_on_cancel_and_keeps_what_it_found() {
        let scratch = Scratch::new("cancel");
        let root = scratch.path();
        let real = cargo_target(root, "real");
        let cancel = AtomicBool::new(true);
        let outcome = scan(
            &[root.to_path_buf()],
            &cancel,
            &mut |_, _, _| {},
            &mut |_| {},
        );
        assert!(outcome.cancelled);
        assert!(outcome.targets.is_empty(), "{real:?} was not reached");
    }

    #[test]
    fn verify_accepts_a_cargo_target_and_rejects_everything_else() {
        let scratch = Scratch::new("verify");
        let root = scratch.path();
        let target = cargo_target(root, "real");
        assert!(verify_target(&target).is_ok());

        assert!(
            verify_target(&root.join("real")).is_err(),
            "not named target"
        );
        assert!(verify_target(&root.join("missing").join("target")).is_err());
        fs::create_dir_all(root.join("stray").join("target")).unwrap();
        assert!(
            verify_target(&root.join("stray").join("target")).is_err(),
            "no Cargo.toml"
        );
        assert!(verify_target(Path::new("target")).is_err(), "not absolute");
    }

    /// Times a scan of `TARGETSWEEPER_BENCH_DIR` (which it only reads):
    /// `cargo test --release bench_scan -- --ignored --nocapture`.
    #[test]
    #[ignore = "a benchmark, not a check"]
    fn bench_scan() {
        let Some(root) = std::env::var_os("TARGETSWEEPER_BENCH_DIR") else {
            println!("set TARGETSWEEPER_BENCH_DIR to the directory to scan");
            return;
        };
        let cancel = AtomicBool::new(false);
        let started = std::time::Instant::now();
        let outcome = scan(
            &[PathBuf::from(root)],
            &cancel,
            &mut |_, _, _| {},
            &mut |_| {},
        );
        println!(
            "scanned {} directories, {} targets, {} files, {} bytes in {:?}",
            outcome.dirs,
            outcome.targets.len(),
            outcome.targets.iter().map(|t| t.files).sum::<u64>(),
            outcome.targets.iter().map(|t| t.size).sum::<u64>(),
            started.elapsed()
        );
    }
}
