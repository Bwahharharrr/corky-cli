use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

// Retain the lock name used by earlier Qubes-aware installers.
pub fn lock() -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = File::options()
        .custom_flags(libc::O_NOFOLLOW)
        .create(true)
        .truncate(false)
        .write(true)
        .open("/run/corky-qubes-install.lock")?;
    // SAFETY: file owns this descriptor for the life of the lock.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

pub fn replace(path: &Path, write: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("missing install directory"))?;
    fs::create_dir_all(dir)?;
    let temp = tempfile::NamedTempFile::new_in(dir)?;
    write(temp.path())?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    File::open(dir)?.sync_all()
}

pub fn current_file(path: &Path, data: &[u8], mode: u32) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() && m.uid() == 0 && m.gid() == 0 && m.mode() & 0o7777 == mode => {
            Ok(fs::read(path)? == data)
        }
        Ok(_) => Ok(false),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub fn install_file(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    if current_file(path, data, mode)? {
        return Ok(());
    }
    replace(path, |temp| {
        fs::write(temp, data)?;
        fs::set_permissions(temp, fs::Permissions::from_mode(mode))
    })
}

pub fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Ok(()) => File::open(
            path.parent()
                .ok_or_else(|| io::Error::other("missing parent"))?,
        )?
        .sync_all(),
        Err(e) => Err(e),
    }
}

/// Keep original inodes (including permissions and SELinux labels) until the
/// service manager accepts this install or uninstall.
pub struct Snapshot {
    path: std::path::PathBuf,
    original: Option<tempfile::TempDir>,
}

impl Snapshot {
    pub fn capture(path: &Path) -> io::Result<Self> {
        let original = match path.symlink_metadata() {
            Ok(m) if m.is_file() => {
                let dir = tempfile::Builder::new()
                    .prefix(".corky-backup-")
                    .tempdir_in(
                        path.parent()
                            .ok_or_else(|| io::Error::other("missing installation directory"))?,
                    )?;
                fs::hard_link(path, dir.path().join("original"))?;
                Some(dir)
            }
            Ok(_) => {
                return Err(io::Error::other(format!(
                    "{} is not a regular file",
                    path.display()
                )));
            }
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        Ok(Self {
            path: path.to_owned(),
            original,
        })
    }

    pub fn restore(self) -> io::Result<()> {
        if let Some(dir) = self.original {
            let backup = dir.path().join("original");
            if let Err(error) = fs::rename(&backup, &self.path) {
                let saved = dir.keep();
                return Err(io::Error::other(format!(
                    "restore {}: {error}; original retained in {}",
                    self.path.display(),
                    saved.display()
                )));
            }
            File::open(
                dir.path()
                    .parent()
                    .ok_or_else(|| io::Error::other("missing backup parent"))?,
            )?
            .sync_all()
        } else {
            remove_file(&self.path)
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_restores_original_inode_and_removes_new_files() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("existing");
        let fresh = dir.path().join("fresh");
        fs::write(&existing, b"running").unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o750)).unwrap();
        let inode = existing.metadata().unwrap().ino();
        let old = Snapshot::capture(&existing).unwrap();
        let absent = Snapshot::capture(&fresh).unwrap();
        install_file(&existing, b"updated", 0o644).unwrap();
        install_file(&fresh, b"new", 0o644).unwrap();
        old.restore().unwrap();
        absent.restore().unwrap();
        assert_eq!(fs::read(&existing).unwrap(), b"running");
        assert_eq!(existing.metadata().unwrap().ino(), inode);
        assert_eq!(existing.metadata().unwrap().mode() & 0o7777, 0o750);
        assert!(!fresh.exists());
    }
}
