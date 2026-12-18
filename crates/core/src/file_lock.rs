//! Advisory file locks that are released as soon as their holder drops.
//!
//! `flock(2)` locks belong to the open file description, and dropping a `File`
//! only closes this process's descriptor. A child forked by another thread holds
//! a copy of that descriptor until it execs, so a plain drop can leave the lock
//! held for a moment after its owner is gone. Unlocking explicitly releases it
//! for every copy at once.

use std::fs::File;

/// Holds an advisory lock taken on `File` and unlocks it on drop.
#[derive(Debug)]
pub(crate) struct FileLock(File);

impl FileLock {
    /// Takes ownership of a file whose lock the caller already holds.
    pub(crate) fn new(file: File) -> Self {
        Self(file)
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::path::Path;

    fn open(path: &Path) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .unwrap()
    }

    #[test]
    fn drop_releases_lock_while_a_duplicate_descriptor_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.lock");

        // A duplicated descriptor stands in for a forked child that has not
        // exec'd yet. A plain drop leaves the lock held through it.
        let file = open(&path);
        file.try_lock().unwrap();
        let duplicate = file.try_clone().unwrap();
        drop(file);
        assert!(open(&path).try_lock().is_err());
        drop(duplicate);

        // A separate file, in case a child forked by another test still holds
        // the lock left above.
        let path = dir.path().join("guarded.lock");
        let file = open(&path);
        file.try_lock().unwrap();
        let duplicate = file.try_clone().unwrap();
        drop(FileLock::new(file));
        let other = open(&path);
        other.try_lock().unwrap();
        other.unlock().unwrap();
        drop(duplicate);
    }
}
