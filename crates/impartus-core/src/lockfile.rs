//! OS advisory lockfile support matching `internal/lockfile/lock_unix.go`.
//! Prevents concurrent download/watch workers from racing on the same artifact.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

const RETRY_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Sanitizes an artifact or scope identifier into a safe lockfile stem
/// (trims whitespace and replaces `:` with `_`).
pub fn sanitize_name(id: &str) -> String {
    id.trim().replace(':', "_")
}

/// Computes `<dir>/<sanitized_id>.lock`.
pub fn lock_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{}.lock", sanitize_name(id)))
}

/// Holds an exclusive OS advisory lock on a regular file.
pub struct LockFile {
    file: Option<File>,
}

impl LockFile {
    /// Attempts a single non-blocking exclusive advisory lock on `path`.
    /// Rejects empty paths, symlinks on parent or target, and non-directory parents.
    pub fn try_acquire(path: &Path) -> Result<Self> {
        if path.as_os_str().is_empty() {
            return Err(Error::InvalidConfig(
                "lockfile path must not be empty".into(),
            ));
        }
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };

        if let Some(parent) = abs.parent().filter(|p| !p.as_os_str().is_empty()) {
            if !parent.exists() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
                    fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(parent)?;
                    fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
                }
                #[cfg(not(unix))]
                fs::create_dir_all(parent)?;
            }
            let parent_meta = fs::symlink_metadata(parent)?;
            if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
                return Err(Error::InvalidConfig(format!(
                    "lockfile parent is not a real directory: {}",
                    parent.display()
                )));
            }
        }

        if let Ok(meta) = fs::symlink_metadata(&abs)
            && (meta.file_type().is_symlink() || !meta.is_file())
        {
            return Err(Error::InvalidConfig(format!(
                "lockfile path must not be a symlink or non-regular file: {}",
                abs.display()
            )));
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            use std::os::unix::io::AsRawFd;

            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&abs)?;

            let meta = file.metadata()?;
            if !meta.is_file() {
                return Err(Error::InvalidConfig(format!(
                    "lockfile target is not a regular file: {}",
                    abs.display()
                )));
            }

            // SAFETY: `file.as_raw_fd()` is a valid open file descriptor owned by `file`.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::WouldBlock {
                    return Err(Error::LockHeld(abs));
                }
                return Err(Error::Io(err));
            }
            Ok(Self { file: Some(file) })
        }

        #[cfg(not(unix))]
        {
            let _ = abs;
            Err(Error::InvalidConfig(
                "advisory lockfile is only supported on Unix targets".into(),
            ))
        }
    }

    /// Acquires an exclusive advisory lock, polling every 20ms up to `wait`.
    /// When `wait` is zero, performs a single `try_acquire`.
    pub async fn acquire(path: &Path, wait: Duration) -> Result<Self> {
        let deadline = Instant::now() + wait;
        loop {
            match Self::try_acquire(path) {
                Ok(lock) => return Ok(lock),
                Err(Error::LockHeld(held)) => {
                    if wait.is_zero() || Instant::now() >= deadline {
                        return Err(Error::LockHeld(held));
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    tokio::time::sleep(remaining.min(RETRY_POLL_INTERVAL)).await;
                }
                Err(other) => return Err(other),
            }
        }
    }

    /// Returns `true` iff this lock still refers to the same inode currently at `path`.
    pub fn holds_path(&self, path: &Path) -> bool {
        let Some(file) = self.file.as_ref() else {
            return false;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let (Ok(held_meta), Ok(path_meta)) = (file.metadata(), fs::symlink_metadata(path))
            else {
                return false;
            };
            !path_meta.file_type().is_symlink()
                && path_meta.is_file()
                && held_meta.dev() == path_meta.dev()
                && held_meta.ino() == path_meta.ino()
        }
        #[cfg(not(unix))]
        {
            let _ = (file, path);
            false
        }
    }

    /// Explicitly unlocks and closes the lockfile (idempotent with `Drop`).
    pub fn release(mut self) -> Result<()> {
        self.unlock_inner()
    }

    fn unlock_inner(&mut self) -> Result<()> {
        let Some(file) = self.file.take() else {
            return Ok(());
        };
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            // SAFETY: `file.as_raw_fd()` is valid until `file` drops at the end of this scope.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
            if rc != 0 {
                return Err(Error::Io(std::io::Error::last_os_error()));
            }
        }
        drop(file);
        Ok(())
    }
}

impl Drop for LockFile {
    fn drop(&mut self) {
        let _ = self.unlock_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn sanitize_and_lock_path_format() {
        assert_eq!(sanitize_name(" impartus:v1:abc "), "impartus_v1_abc");
        let p = lock_path(Path::new("/tmp/locks"), "impartus:v1:abc");
        assert_eq!(p, PathBuf::from("/tmp/locks/impartus_v1_abc.lock"));
    }

    #[cfg(unix)]
    #[test]
    fn exclusive_lock_blocks_second_acquirer_and_tracks_rename() {
        let dir = tempdir().unwrap();
        let path = lock_path(dir.path(), "impartus:v1:test");

        let lock1 = LockFile::try_acquire(&path).unwrap();
        assert!(lock1.holds_path(&path));

        let err = LockFile::try_acquire(&path).err().unwrap();
        assert!(matches!(err, Error::LockHeld(_)));

        // Rename away -> holds_path returns false
        let moved = dir.path().join("moved.lock");
        fs::rename(&path, &moved).unwrap();
        assert!(!lock1.holds_path(&path));

        lock1.release().unwrap();
        let lock2 = LockFile::try_acquire(&path).unwrap();
        assert!(lock2.holds_path(&path));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_lockfile() {
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let real = dir.path().join("real.txt");
        fs::write(&real, b"hi").unwrap();
        let link = dir.path().join("bad.lock");
        symlink(&real, &link).unwrap();

        let err = LockFile::try_acquire(&link).err().unwrap();
        assert!(matches!(err, Error::InvalidConfig(_)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn acquire_waits_until_lock_released() {
        let dir = tempdir().unwrap();
        let path = lock_path(dir.path(), "impartus:v1:wait");
        let lock1 = LockFile::try_acquire(&path).unwrap();

        let path_clone = path.clone();
        let waiter = tokio::spawn(async move {
            LockFile::acquire(&path_clone, Duration::from_millis(500)).await
        });

        tokio::time::sleep(Duration::from_millis(60)).await;
        lock1.release().unwrap();

        let lock2 = waiter.await.unwrap().unwrap();
        assert!(lock2.holds_path(&path));
    }
}
