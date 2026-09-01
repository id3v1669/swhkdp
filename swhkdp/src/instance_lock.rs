use nix::fcntl::{Flock, FlockArg};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

const LOCK_DIR: &str = "/run/swhkdp";
const LOCK_FILE_NAME: &str = "swhkdp.lock";

#[derive(Debug)]
pub struct InstanceLock {
    // Dropping this handle releases the lock.
    _lock_file: Flock<File>,
}

pub fn acquire() -> io::Result<InstanceLock> {
    acquire_in(Path::new(LOCK_DIR), 0)
}

fn acquire_in(lock_dir: &Path, owner_uid: u32) -> io::Result<InstanceLock> {
    prepare_lock_dir(lock_dir, owner_uid)?;
    let lock_path = lock_dir.join(LOCK_FILE_NAME);
    let file = open_lock_file(&lock_path, owner_uid)?;
    let mut file = Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, errno)| {
        if errno == nix::errno::Errno::EWOULDBLOCK {
            io::Error::new(io::ErrorKind::AlreadyExists, "swhkdp is already running")
        } else {
            io::Error::from_raw_os_error(errno as i32)
        }
    })?;

    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    write!(file, "{}", std::process::id())?;
    file.flush()?;

    Ok(InstanceLock { _lock_file: file })
}

fn prepare_lock_dir(path: &Path, owner_uid: u32) -> io::Result<()> {
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }

    let mut metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_dir() {
        return Err(invalid_data(format!("{} is not a directory", path.display())));
    }
    if metadata.uid() != owner_uid {
        return Err(invalid_data(format!(
            "{} has UID {}, expected {owner_uid}",
            path.display(),
            metadata.uid()
        )));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    metadata = fs::symlink_metadata(path)?;
    if metadata.mode() & 0o777 != 0o700 {
        return Err(invalid_data(format!("could not set {} to mode 0700", path.display())));
    }
    Ok(())
}

fn open_lock_file(path: &Path, owner_uid: u32) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_CLOEXEC | nix::libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(invalid_data(format!("{} is not a regular file", path.display())));
    }
    if metadata.uid() != owner_uid {
        return Err(invalid_data(format!(
            "{} has UID {}, expected {owner_uid}",
            path.display(),
            metadata.uid()
        )));
    }
    if metadata.mode() & 0o022 != 0 {
        return Err(invalid_data(format!(
            "{} must not be writable by group or others",
            path.display()
        )));
    }
    if metadata.nlink() != 1 {
        return Err(invalid_data(format!("{} must have exactly one link", path.display())));
    }
    Ok(file)
}

fn invalid_data(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new() -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("swhkdp-instance-lock-test-{}-{id}", std::process::id()));
            fs::create_dir(&path).expect("create test directory");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                .expect("set test directory permissions");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn rejects_second_concurrent_instance() {
        let lock_dir = TempDir::new();
        let uid = nix::unistd::Uid::current().as_raw();
        let first = acquire_in(&lock_dir.0, uid).expect("first process should take the lock");

        let error = acquire_in(&lock_dir.0, uid).expect_err("second process should be rejected");

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        drop(first);
    }

    #[test]
    fn accepts_stale_lock_file_after_guard_is_dropped() {
        let lock_dir = TempDir::new();
        let uid = nix::unistd::Uid::current().as_raw();
        drop(acquire_in(&lock_dir.0, uid).expect("first process should take the lock"));

        let second = acquire_in(&lock_dir.0, uid).expect("stale lock file should be reusable");

        drop(second);
    }

    #[test]
    fn rejects_symbolic_link_lock_file() {
        let lock_dir = TempDir::new();
        let target = lock_dir.0.join("target");
        File::create(&target).expect("create symlink target");
        symlink(&target, lock_dir.0.join(LOCK_FILE_NAME)).expect("create lock-file symlink");
        let uid = nix::unistd::Uid::current().as_raw();

        let error = acquire_in(&lock_dir.0, uid).expect_err("symlink should be rejected");

        assert!(matches!(error.raw_os_error(), Some(nix::libc::ELOOP)));
    }
}
