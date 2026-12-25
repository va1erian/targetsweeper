//! Deleting verified target directories, and nothing else.
//!
//! Every path is verified again immediately before it is touched, and the
//! recursive removal never follows a symlink or junction: a reparse point is
//! removed as the link itself, so a `target` containing one can never reach
//! outside its own tree. `std::fs::remove_dir_all` is deliberately not used.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use std::{fs, io};

use crate::format;
use crate::pool::{self, Queue};
use crate::scan;

/// What one deletion run removed and what it could not.
#[derive(Debug, Default)]
pub struct DeleteReport {
    /// The target directories fully removed.
    pub removed: Vec<PathBuf>,
    /// Total bytes freed by the removals.
    pub freed: u64,
    /// The directories that could not be fully removed, with the reason.
    pub failures: Vec<(PathBuf, String)>,
}

impl DeleteReport {
    /// The freed bytes, human-readable.
    pub fn freed_text(&self) -> String {
        format::human_size(self.freed)
    }
}

/// Files handed to one worker at a time, so a directory with thousands of
/// files (`deps`) is shared between the threads.
const FILE_BATCH: usize = 32;
/// How often a running deletion reports progress.
const PROGRESS_EVERY: Duration = Duration::from_millis(150);

/// Verifies and removes one target directory, returning the bytes freed.
/// `progress` is called on this thread while the removal runs, with the files
/// and bytes removed so far.
pub fn delete_target(path: &Path, progress: &mut dyn FnMut(u64, u64)) -> Result<u64, String> {
    scan::verify_target(path)?;
    let removal = Removal::default();
    let root = Arc::new(Dir::new(path.to_path_buf(), None));
    pool::run(
        pool::workers(),
        vec![Job::Empty(root)],
        |job, queue| removal.work(job, queue),
        PROGRESS_EVERY,
        &mut || {
            progress(
                removal.files.load(Ordering::Relaxed),
                removal.freed.load(Ordering::Relaxed),
            );
        },
    );
    let errors = removal
        .errors
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    match errors.first {
        None => Ok(removal.freed.into_inner()),
        Some(first) => Err(format!(
            "{} item(s) could not be removed (first: {first})",
            errors.count
        )),
    }
}

/// A directory being emptied. It is removed when nothing in it is pending.
struct Dir {
    path: PathBuf,
    parent: Option<Arc<Dir>>,
    /// Its own listing, plus its file batches and subdirectories not finished.
    pending: AtomicUsize,
    /// Whether something in it could not be removed, so it cannot be either.
    failed: AtomicBool,
}

impl Dir {
    fn new(path: PathBuf, parent: Option<Arc<Dir>>) -> Dir {
        Dir {
            path,
            parent,
            pending: AtomicUsize::new(1),
            failed: AtomicBool::new(false),
        }
    }
}

enum Job {
    /// List a directory and remove what is in it.
    Empty(Arc<Dir>),
    /// Remove these files (name and size) of a directory.
    Files(Arc<Dir>, Vec<(OsString, u64)>),
}

#[derive(Default)]
struct Errors {
    count: usize,
    first: Option<String>,
}

/// One target's removal, shared by the workers. Failures are collected instead
/// of aborting, so one locked file does not stop the rest.
#[derive(Default)]
struct Removal {
    files: AtomicU64,
    freed: AtomicU64,
    errors: Mutex<Errors>,
}

impl Removal {
    fn work(&self, job: Job, queue: &Queue<Job>) {
        match job {
            Job::Empty(dir) => {
                if let Err(error) = self.empty(&dir, queue) {
                    self.fail(&dir, &dir.path, &error);
                }
                self.finish(dir);
            }
            Job::Files(dir, files) => {
                for (name, size) in files {
                    let path = dir.path.join(name);
                    match remove_file(&path) {
                        Ok(()) => {
                            self.files.fetch_add(1, Ordering::Relaxed);
                            self.freed.fetch_add(size, Ordering::Relaxed);
                        }
                        Err(error) => self.fail(&dir, &path, &error),
                    }
                }
                self.finish(dir);
            }
        }
    }

    /// Queues the removal of everything in `dir`; links are removed here.
    fn empty(&self, dir: &Arc<Dir>, queue: &Queue<Job>) -> io::Result<()> {
        // The directory waited in the queue since it was listed: make sure it
        // has not become a link that would lead outside the target.
        if scan::is_reparse(&fs::symlink_metadata(&dir.path)?) {
            return Err(io::Error::other("became a link during the deletion"));
        }
        let mut batch = Vec::new();
        for entry in fs::read_dir(&dir.path)? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    self.fail(dir, &dir.path, &error);
                    continue;
                }
            };
            // On Windows this comes with the listing and costs no extra call;
            // it describes a link itself, never what the link points to.
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) => {
                    self.fail(dir, &entry.path(), &error);
                    continue;
                }
            };
            if scan::is_reparse(&metadata) {
                // Remove the link itself; its target is never touched. A
                // directory link (junction or directory symlink) must go
                // through `remove_dir`: `Metadata::is_dir` is false for it.
                let path = entry.path();
                let result = if scan::is_directory(&metadata) {
                    fs::remove_dir(&path)
                } else {
                    fs::remove_file(&path)
                };
                if let Err(error) = result {
                    self.fail(dir, &path, &error);
                }
            } else if metadata.is_dir() {
                dir.pending.fetch_add(1, Ordering::Relaxed);
                let child = Dir::new(entry.path(), Some(Arc::clone(dir)));
                queue.push(Job::Empty(Arc::new(child)));
            } else {
                batch.push((entry.file_name(), metadata.len()));
                if batch.len() == FILE_BATCH {
                    dir.pending.fetch_add(1, Ordering::Relaxed);
                    queue.push(Job::Files(Arc::clone(dir), std::mem::take(&mut batch)));
                }
            }
        }
        if !batch.is_empty() {
            dir.pending.fetch_add(1, Ordering::Relaxed);
            queue.push(Job::Files(Arc::clone(dir), batch));
        }
        Ok(())
    }

    /// Marks one of `dir`'s pending parts finished. The last one removes the
    /// directory, which in turn finishes a part of its parent.
    fn finish(&self, dir: Arc<Dir>) {
        let mut next = Some(dir);
        while let Some(dir) = next {
            if dir.pending.fetch_sub(1, Ordering::AcqRel) != 1 {
                return;
            }
            if !dir.failed.load(Ordering::Relaxed)
                && let Err(error) = fs::remove_dir(&dir.path)
            {
                self.fail(&dir, &dir.path, &error);
            }
            if dir.failed.load(Ordering::Relaxed)
                && let Some(parent) = &dir.parent
            {
                parent.failed.store(true, Ordering::Relaxed);
            }
            next = dir.parent.clone();
        }
    }

    /// Records that `path`, which is `dir` or something in it, stays.
    fn fail(&self, dir: &Dir, path: &Path, error: &io::Error) {
        dir.failed.store(true, Ordering::Relaxed);
        let mut errors = self.errors.lock().unwrap_or_else(PoisonError::into_inner);
        errors.count += 1;
        errors
            .first
            .get_or_insert_with(|| format!("{}: {error}", path.display()));
    }
}

/// Removes a file, clearing a read-only attribute and retrying once (Cargo
/// leaves some artifacts read-only).
// The clippy lint is about Unix world-writability; this app is Windows-only,
// where `set_readonly(false)` just clears FILE_ATTRIBUTE_READONLY.
#[allow(clippy::permissions_set_readonly_false)]
fn remove_file(path: &Path) -> io::Result<()> {
    let Err(first) = fs::remove_file(path) else {
        return Ok(());
    };
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return Err(first);
    };
    let mut permissions = metadata.permissions();
    if scan::is_reparse(&metadata) || !permissions.readonly() {
        return Err(first);
    }
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions)?;
    fs::remove_file(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::tests::{Scratch, cargo_target};

    #[test]
    fn deleting_a_target_removes_its_tree_and_keeps_the_project() {
        let scratch = Scratch::new("delete");
        let root = scratch.path();
        let target = cargo_target(root, "real");
        let freed = delete_target(&target, &mut |_, _| {}).expect("delete");

        assert!(!target.exists(), "the target tree is gone");
        assert!(
            root.join("real").join("Cargo.toml").exists(),
            "the manifest stayed"
        );
        assert!(root.join("real").exists(), "the project directory stayed");
        assert!(freed >= 2048);
    }

    #[test]
    fn a_non_target_directory_is_refused() {
        let scratch = Scratch::new("refuse");
        let root = scratch.path();
        let plain = root.join("plain");
        fs::create_dir_all(&plain).unwrap();
        fs::write(plain.join("keep.txt"), "keep").unwrap();

        assert!(delete_target(&plain, &mut |_, _| {}).is_err());
        assert!(plain.join("keep.txt").exists(), "nothing was removed");
    }

    #[test]
    fn a_reparse_point_inside_a_target_is_removed_as_a_link() {
        let scratch = Scratch::new("reparse");
        let root = scratch.path();
        let target = cargo_target(root, "real");
        let outside = root.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("precious.txt"), "precious").unwrap();

        // A symbolic link needs Developer Mode or elevation; a junction does
        // not, and it is the more common escape vector on Windows.
        if !make_directory_link(&target.join("link"), &outside) {
            eprintln!("skipping: cannot create a directory link here");
            return;
        }

        let freed = delete_target(&target, &mut |_, _| {}).expect("delete");
        assert!(freed >= 2048);
        assert!(!target.exists(), "the target tree is gone");
        assert!(
            outside.join("precious.txt").exists(),
            "the link's target was never followed"
        );
    }

    #[test]
    fn a_large_nested_tree_is_removed_and_counted() {
        let scratch = Scratch::new("large");
        let target = cargo_target(scratch.path(), "real");
        for dir in ["deps", "build/a/out", "build/b/out"] {
            let dir = target.join("debug").join(dir);
            fs::create_dir_all(&dir).unwrap();
            for file in 0..150 {
                fs::write(dir.join(format!("{file}.o")), [0u8; 10]).unwrap();
            }
        }
        let read_only = target.join("debug/deps/0.o");
        let mut permissions = fs::metadata(&read_only).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&read_only, permissions).unwrap();
        let tag = fs::metadata(target.join("CACHEDIR.TAG")).unwrap().len();

        let freed = delete_target(&target, &mut |_, _| {}).expect("delete");
        assert_eq!(freed, 2048 + tag + 450 * 10);
        assert!(!target.exists());
    }

    #[test]
    fn a_locked_file_is_the_one_failure_and_the_rest_is_removed() {
        use std::os::windows::fs::OpenOptionsExt;
        let scratch = Scratch::new("locked");
        let target = cargo_target(scratch.path(), "real");
        let deps = target.join("debug").join("deps");
        fs::create_dir_all(&deps).unwrap();
        fs::write(deps.join("locked.dll"), "x").unwrap();
        fs::write(deps.join("free.dll"), "x").unwrap();
        // No sharing: nothing else can open the file, not even to delete it.
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(deps.join("locked.dll"))
            .unwrap();

        let error = delete_target(&target, &mut |_, _| {}).expect_err("a file is locked");
        assert!(error.starts_with("1 item(s)"), "{error}");
        assert!(error.contains("locked.dll"), "{error}");
        assert!(!deps.join("free.dll").exists());
        assert!(!target.join("debug").join("app.exe").exists());
        drop(lock);
        assert!(deps.join("locked.dll").exists());
    }

    /// Creates a directory symlink, falling back to a junction, which needs no
    /// privilege. Returns whether a link was created.
    fn make_directory_link(link: &Path, target: &Path) -> bool {
        if std::os::windows::fs::symlink_dir(target, link).is_ok() {
            return true;
        }
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .status()
            .is_ok_and(|status| status.success())
    }

    /// Times deleting a synthetic target shaped like a big debug build (about
    /// 7,000 files). Set `TARGETSWEEPER_BENCH_DIR` to pick the drive:
    /// `cargo test --release bench_delete -- --ignored --nocapture`.
    #[test]
    #[ignore = "a benchmark, not a check"]
    fn bench_delete() {
        let base = std::env::var_os("TARGETSWEEPER_BENCH_DIR")
            .map_or_else(std::env::temp_dir, PathBuf::from);
        let root = base.join(format!("targetsweeper-bench-{}", std::process::id()));
        for _ in 0..2 {
            let target = cargo_target(&root, "big");
            let files = fill_like_a_build(&target.join("debug"));
            let started = std::time::Instant::now();
            delete_target(&target, &mut |_, _| {}).expect("delete");
            println!("deleted {files} files in {:?}", started.elapsed());
            assert!(!target.exists());
        }
        fs::remove_dir_all(&root).expect("remove the benchmark directory");
    }

    /// Writes the directories of a large debug build; returns the file count.
    fn fill_like_a_build(debug: &Path) -> usize {
        // (directory, files in it, bytes per file)
        let mut dirs = vec![(debug.join("deps"), 2000, 16 * 1024)];
        for krate in 0..27 {
            let session = format!("incremental/crate{krate}-abc/s-session");
            dirs.push((debug.join(session), 150, 4 * 1024));
        }
        for krate in 0..160 {
            dirs.push((debug.join(format!(".fingerprint/crate{krate}")), 4, 200));
            dirs.push((debug.join(format!("build/crate{krate}/out")), 2, 2048));
        }
        std::thread::scope(|scope| {
            for part in dirs.chunks(dirs.len().div_ceil(8)) {
                scope.spawn(move || {
                    for (dir, files, bytes) in part {
                        fs::create_dir_all(dir).expect("create a directory");
                        for file in 0..*files {
                            fs::write(dir.join(format!("unit-{file}.o")), vec![1u8; *bytes])
                                .expect("write a file");
                        }
                    }
                });
            }
        });
        dirs.iter().map(|(_, files, _)| files).sum()
    }
}
