//! Local-only scratch files. Never change permissions on a caller's existing directory.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use tokio::fs;

pub(crate) async fn ensure_private_workspace(path: &Path) -> io::Result<()> {
    let mut dirs = fs::DirBuilder::new();
    dirs.recursive(true);
    #[cfg(unix)]
    dirs.mode(0o700);
    dirs.create(path).await?;
    let meta = fs::symlink_metadata(path).await?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "workspace must be a directory, not a symlink",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "workspace must be private (0700)",
            ));
        }
    }
    Ok(())
}

/// Remove a uniquely named staging file on any early return or dropped future.
pub(crate) struct PartialOutput {
    path: PathBuf,
    published: bool,
}

impl PartialOutput {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            published: false,
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) async fn publish(mut self, destination: &Path) -> io::Result<()> {
        fs::rename(&self.path, destination).await?;
        self.published = true;
        Ok(())
    }
}

impl Drop for PartialOutput {
    fn drop(&mut self) {
        if !self.published {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Create a private file from the start, even when replacing a less-private
/// destination. Only the fresh staging file is ever opened for writing.
pub(crate) async fn write_private(
    path: &Path,
    data: impl AsRef<[u8]> + Send + 'static,
) -> io::Result<()> {
    let part = path.with_file_name(format!(".{}.part", uuid::Uuid::new_v4()));
    let pending = tokio::task::spawn_blocking(move || {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&part)?;
        let pending = PartialOutput::new(part);
        file.write_all(data.as_ref())?;
        Ok::<_, io::Error>(pending)
    })
    .await??;
    pending.publish(path).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[cfg(unix)]
    #[tokio::test]
    async fn scratch_files_are_private_and_existing_directories_are_not_chmodded() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempdir().unwrap();
        let workspace = root.path().join("scratch");
        ensure_private_workspace(&workspace).await.unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&workspace), 0o700);
        let path = workspace.join("notes.txt");
        write_private(&path, b"synthetic").await.unwrap();
        assert_eq!(mode(&path), 0o600);
        fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .await
            .unwrap();
        write_private(&path, b"other").await.unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(fs::metadata(&path).await.unwrap().len(), 5);
        fs::set_permissions(&workspace, std::fs::Permissions::from_mode(0o755))
            .await
            .unwrap();
        assert!(ensure_private_workspace(&workspace).await.is_err());
        assert_eq!(mode(&workspace), 0o755);
    }

    #[tokio::test]
    async fn failed_publish_removes_the_partial_file_only() {
        let root = tempdir().unwrap();
        let part = root.path().join("notes.part");
        fs::write(&part, b"synthetic").await.unwrap();
        let pending = PartialOutput::new(part.clone());
        assert!(pending.publish(root.path()).await.is_err());
        assert!(!part.exists());
        assert!(root.path().is_dir());
    }

    #[tokio::test]
    async fn cancellation_removes_the_partial_file() {
        let root = tempdir().unwrap();
        let path = root.path().join("notes.part");
        fs::write(&path, b"synthetic").await.unwrap();
        let pending = PartialOutput::new(path.clone());
        let (ready, started) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            ready.send(()).unwrap();
            std::future::pending::<()>().await;
            drop(pending);
        });
        started.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!path.exists());
    }
}
