//! Keep cleanup and small state-file I/O on the private directory we actually
//! opened. Never recurse into unknown directory trees in scratch space.
use std::fs::Metadata;
use std::io;
use std::path::Path;
#[cfg(unix)]
use {
    super::{
        MAX_RESUME_META_BYTES, RESUME_LOCK_NAME, RESUME_META_NAME, same_workspace,
        validate_private_workspace,
    },
    rustix::fs::{self, AtFlags, Dir, Mode, OFlags},
    std::ffi::OsString,
    std::fs::File,
    std::io::{Read, Write},
    std::os::unix::fs::MetadataExt,
};

pub(super) struct OneOff(WorkspaceDir);

impl OneOff {
    pub(super) fn create(path: &Path) -> io::Result<Self> {
        WorkspaceDir::acquire(path, None).map(Self)
    }
}

impl Drop for OneOff {
    fn drop(&mut self) {
        let _ = self.0.remove();
    }
}

pub(super) struct WorkspaceDir {
    #[cfg(unix)]
    parent: File,
    #[cfg(unix)]
    name: OsString,
    #[cfg(unix)]
    dir: File,
}

impl WorkspaceDir {
    pub(super) fn open(path: &Path, ident: &Metadata) -> io::Result<Self> {
        Self::acquire(path, Some(ident))
    }
}

#[cfg(unix)]
impl WorkspaceDir {
    fn directory_flags() -> OFlags {
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW
    }

    fn acquire(path: &Path, expected: Option<&Metadata>) -> io::Result<Self> {
        let name = path
            .file_name()
            .ok_or(io::ErrorKind::InvalidInput)?
            .to_owned();
        let base = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let parent = File::from(fs::open(base, Self::directory_flags(), Mode::empty())?);
        if expected.is_none() {
            fs::mkdirat(&parent, &name, Mode::RWXU)?;
        }
        let dir = File::from(fs::openat(
            &parent,
            &name,
            Self::directory_flags(),
            Mode::empty(),
        )?);
        let metadata = dir.metadata()?;
        if !validate_private_workspace(&metadata)
            || expected.is_some_and(|id| !same_workspace(&metadata, id))
        {
            return Err(io::Error::other(
                "workspace identity or permissions changed",
            ));
        }
        Ok(Self { parent, name, dir })
    }

    fn check_name(&self) -> io::Result<()> {
        let current = File::from(fs::openat(
            &self.parent,
            &self.name,
            Self::directory_flags(),
            Mode::empty(),
        )?);
        let metadata = current.metadata()?;
        if !validate_private_workspace(&metadata)
            || !same_workspace(&metadata, &self.dir.metadata()?)
        {
            return Err(io::Error::other("workspace was replaced"));
        }
        Ok(())
    }

    pub(super) fn read_meta(&self) -> io::Result<(Vec<u8>, Metadata)> {
        let file = File::from(fs::openat(
            &self.dir,
            RESUME_META_NAME,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let info = file.metadata()?;
        if !info.is_file()
            || info.nlink() != 1
            || !validate_private_workspace(&info)
            || info.len() > MAX_RESUME_META_BYTES as u64
        {
            return Err(io::Error::other("invalid workspace metadata file"));
        }
        let mut data = Vec::new();
        file.take(MAX_RESUME_META_BYTES as u64 + 1)
            .read_to_end(&mut data)?;
        if data.len() > MAX_RESUME_META_BYTES {
            return Err(io::Error::other("oversize workspace metadata"));
        }
        Ok((data, info))
    }

    pub(super) fn write_meta(&self, data: &[u8]) -> io::Result<()> {
        let tmp = format!(".meta-{}.part", uuid::Uuid::new_v4());
        let mut file = File::from(fs::openat(
            &self.dir,
            &tmp,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        let result = (|| -> io::Result<()> {
            file.write_all(data)?;
            file.sync_all()?;
            fs::renameat(&self.dir, &tmp, &self.dir, RESUME_META_NAME)?;
            Ok(())
        })();
        if let Err(err) = result {
            let _ = fs::unlinkat(&self.dir, &tmp, AtFlags::empty());
            return Err(err);
        }
        self.dir.sync_all()
    }

    pub(super) fn clear(&self, keep_lock: bool, keep_meta: bool) -> io::Result<()> {
        let mut first_error = None;
        for entry in Dir::read_from(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..")
                || (keep_lock && name.to_bytes() == RESUME_LOCK_NAME.as_bytes())
                || (keep_meta && name.to_bytes() == RESUME_META_NAME.as_bytes())
            {
                continue;
            }
            // unlinkat without REMOVEDIR removes links themselves and refuses directories.
            if let Err(err) = fs::unlinkat(&self.dir, name, AtFlags::empty()) {
                first_error.get_or_insert(err);
            }
        }
        if let Some(err) = first_error {
            return Err(err.into());
        }
        self.dir.sync_all()
    }

    pub(super) fn remove(&self) -> io::Result<()> {
        self.check_name()?;
        self.clear(false, false)?;
        self.check_name()?;
        fs::unlinkat(&self.parent, &self.name, AtFlags::REMOVEDIR)?;
        Ok(())
    }

    pub(super) fn retire(mut self, owner: i64) -> io::Result<()> {
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let trash = format!(".rust-lecture-{owner}-trash-{}", &suffix[..16]);
        self.check_name()?;
        fs::renameat(&self.parent, &self.name, &self.parent, &trash)?;
        self.name = trash.into();
        self.remove()
    }
}

#[cfg(not(unix))]
impl WorkspaceDir {
    fn acquire(_: &Path, _: Option<&Metadata>) -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub(super) fn read_meta(&self) -> io::Result<(Vec<u8>, Metadata)> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub(super) fn write_meta(&self, _: &[u8]) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub(super) fn clear(&self, _: bool, _: bool) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub(super) fn remove(&self) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub(super) fn retire(self, _: i64) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::{LectureWorkspace, private_child};
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    #[tokio::test]
    async fn cancellation_drops_one_off_scratch_files() {
        let root = tempdir().unwrap();
        let path = root.path().join("one-off");
        let workspace = LectureWorkspace::one_off(path.clone(), 1).unwrap();
        fs::write(path.join("scratch"), b"temporary data").unwrap();
        let task = tokio::spawn(async move {
            let _workspace = workspace;
            std::future::pending::<()>().await;
        });
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!path.exists());
    }

    #[test]
    fn workspace_metadata_is_private_bounded_and_retained_only_on_request() {
        let root = tempdir().unwrap();
        let path = root.path().join("scratch");
        let guard = OneOff::create(&path).unwrap();
        let dir = &guard.0;
        dir.write_meta(b"initial").unwrap();
        dir.write_meta(b"current").unwrap();
        let (bytes, info) = dir.read_meta().unwrap();
        assert_eq!(bytes, b"current");
        assert_eq!(info.permissions().mode() & 0o777, 0o600);
        fs::write(path.join(RESUME_LOCK_NAME), b"").unwrap();
        fs::write(path.join("temporary"), b"").unwrap();
        dir.clear(true, true).unwrap();
        assert!(path.join(RESUME_LOCK_NAME).exists());
        assert_eq!(dir.read_meta().unwrap().0, b"current");
        assert!(!path.join("temporary").exists());
        fs::write(
            path.join(RESUME_META_NAME),
            vec![0; MAX_RESUME_META_BYTES + 1],
        )
        .unwrap();
        assert!(dir.read_meta().is_err());
        dir.clear(true, false).unwrap();
        assert!(path.join(RESUME_LOCK_NAME).exists());
        assert!(!path.join(RESUME_META_NAME).exists());
    }

    #[test]
    fn rejects_wrong_directory_identity_and_never_descends_into_subdirectories() {
        let root = tempdir().unwrap();
        let path = root.path().join("scratch");
        let guard = OneOff::create(&path).unwrap();
        assert!(WorkspaceDir::open(&path, &root.path().metadata().unwrap()).is_err());
        let nested = path.join(RESUME_META_NAME);
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("keep"), b"fixture").unwrap();
        assert!(guard.0.read_meta().is_err());
        assert!(guard.0.clear(false, false).is_err());
        drop(guard);
        assert_eq!(fs::read(nested.join("keep")).unwrap(), b"fixture");
    }

    #[test]
    fn moved_directory_keeps_its_handle_but_not_ownership_of_the_old_name() {
        let root = tempdir().unwrap();
        let path = root.path().join("scratch");
        let old = OneOff::create(&path).unwrap();
        old.0.write_meta(b"old").unwrap();
        let old_id = path.metadata().unwrap();
        fs::rename(&path, root.path().join("archived")).unwrap();
        let new = OneOff::create(&path).unwrap();
        new.0.write_meta(b"new").unwrap();
        assert!(WorkspaceDir::open(&path, &old_id).is_err());
        assert_eq!(old.0.read_meta().unwrap().0, b"old");
        drop(old);
        assert_eq!(new.0.read_meta().unwrap().0, b"new");
    }

    #[test]
    fn metadata_must_be_a_regular_file_not_a_local_link() {
        let root = tempdir().unwrap();
        let path = root.path().join("scratch");
        let guard = OneOff::create(&path).unwrap();
        guard.0.write_meta(b"note").unwrap();
        let metadata = path.join(RESUME_META_NAME);
        fs::rename(&metadata, path.join("note")).unwrap();
        std::os::unix::fs::symlink("note", &metadata).unwrap();
        assert!(guard.0.read_meta().is_err());
    }

    #[test]
    fn child_command_explicitly_removes_login_environment() {
        let child = private_child(Path::new("stub"));
        for name in ["IMPARTUS_USERNAME", "IMPARTUS_PASSWORD"] {
            assert!(
                child
                    .as_std()
                    .get_envs()
                    .any(|(key, value)| key == name && value.is_none())
            );
        }
    }
}
