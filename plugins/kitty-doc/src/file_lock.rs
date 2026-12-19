//! One writer per file at a time.
//!
//! Every edit tool reads a file, changes it and writes it back. The engine
//! runs a message's tool calls concurrently, and models often send several
//! edits to one file in one message, so two edits read the same original and
//! the second write silently undid the first, while both reported success.
//! In a test of seven parallel `lean_file_replace_str` calls on one file,
//! every run lost edits. Holding [`lock`] across the read-modify-write makes
//! same-file calls run one after another; different files never wait on each
//! other.
//!
//! In this library rather than the engine because Bacon links the same
//! writers, and on Android every server shares one process anyway.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};

static HELD: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
static RELEASED: Condvar = Condvar::new();

/// Held while a file is being changed; dropping it lets the next writer in.
#[must_use = "the file is unlocked as soon as the guard is dropped"]
pub struct FileGuard {
    key: PathBuf,
}

impl Drop for FileGuard {
    fn drop(&mut self) {
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        held.remove(&self.key);
        RELEASED.notify_all();
    }
}

/// The key two spellings of one file share: normalized (`.`/`..` folded),
/// canonicalized when the file/parent exists (handles symlinks/junctions/8.3),
/// verbatim `\\?\` stripped, separators unified, and case-folded on Windows.
fn key(path: &Path) -> PathBuf {
    let resolved = crate::paths::resolve(&path.to_string_lossy());
    let real = std::fs::canonicalize(&resolved).unwrap_or(resolved);
    let mut s = real.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        if let Some(rest) = s.strip_prefix("//?/UNC/") {
            s = format!("//{rest}");
        } else if let Some(rest) = s.strip_prefix("//?/") {
            s = rest.to_string();
        }
        PathBuf::from(s.to_lowercase())
    } else {
        PathBuf::from(s)
    }
}

/// Wait until no one else is changing `path`, then hold it until the guard
/// drops. Blocking: call it on a blocking thread, as every tool call already
/// is (`config::spawn_blocking`).
pub fn lock(path: &Path) -> FileGuard {
    let key = key(path);
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    while held.contains(&key) {
        held = RELEASED.wait(held).unwrap_or_else(|e| e.into_inner());
    }
    held.insert(key.clone());
    FileGuard { key }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn one_holder_per_file_and_none_across_files() {
        let inside = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (inside, most) = (inside.clone(), most.clone());
                std::thread::spawn(move || {
                    let _g = lock(Path::new("C:/Work/Report.md"));
                    let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                    most.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    inside.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(most.load(Ordering::SeqCst), 1);

        let _a = lock(Path::new("C:/Work/a.md"));
        let _b = lock(Path::new("C:/Work/b.md"));
    }

    #[cfg(windows)]
    #[test]
    fn two_spellings_of_one_windows_file_share_a_lock() {
        assert_eq!(
            key(Path::new(r"C:\Work\Report.md")),
            key(Path::new("c:/work/report.MD"))
        );
    }
}
