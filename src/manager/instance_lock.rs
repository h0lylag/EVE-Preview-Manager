//! One Manager per config directory.
//!
//! The lock sits on a side file, not on `config.json`, because atomic saves replace the
//! config file. It coordinates Managers only; other writers can still edit the file.

use anyhow::Context;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use tracing::warn;

const LOCK_FILENAME: &str = "manager.lock";

/// Held for the Manager's whole life. Dropping it releases the directory; the file stays.
pub struct InstanceLock {
    file: Option<File>,
}

impl Drop for InstanceLock {
    /// Closing the file is not enough while a child process that is just starting has a copy.
    fn drop(&mut self) {
        if let Some(file) = &self.file
            && let Err(error) = file.unlock()
        {
            warn!(%error, "Failed to release the config directory");
        }
    }
}

pub enum AcquireError {
    /// Another Manager holds this config directory.
    AlreadyRunning(PathBuf),
    Io(anyhow::Error),
}

/// Lock the directory that holds `config_path`, creating it if needed.
///
/// A filesystem without lock support (such as some network mounts) runs unlocked with a
/// warning rather than refusing to start.
pub fn acquire(config_path: &Path) -> Result<InstanceLock, AcquireError> {
    let dir = config_path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let path = dir.join(LOCK_FILENAME);
    let open = || -> anyhow::Result<File> {
        fs::create_dir_all(dir)
            .with_context(|| format!("Failed to create config directory {}", dir.display()))?;
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("Failed to open lock file {}", path.display()))
    };
    let file = open().map_err(AcquireError::Io)?;
    match file.try_lock() {
        Ok(()) => Ok(InstanceLock { file: Some(file) }),
        Err(TryLockError::WouldBlock) => Err(AcquireError::AlreadyRunning(dir.to_path_buf())),
        Err(TryLockError::Error(error))
            if error.kind() == std::io::ErrorKind::Unsupported
                || error.raw_os_error() == Some(libc::ENOLCK) =>
        {
            warn!(%error, path = %path.display(), "Config directory cannot be locked; running without single-instance protection");
            Ok(InstanceLock { file: None })
        }
        Err(TryLockError::Error(error)) => Err(AcquireError::Io(
            anyhow::Error::new(error).context(format!("Failed to lock {}", path.display())),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_in(dir: &Path) -> PathBuf {
        dir.join("config.json")
    }

    #[test]
    fn one_manager_per_config_directory() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let config = config_in(&first.path().join("created"));

        let held = acquire(&config).ok().expect("first launch takes the lock");
        match acquire(&config) {
            Err(AcquireError::AlreadyRunning(dir)) => assert_eq!(dir, config.parent().unwrap()),
            _ => panic!("second launch must see the running Manager"),
        }
        // A separate EVE_PREVIEW_MANAGER_CONFIG_DIR is independent.
        let other = acquire(&config_in(second.path())).ok();
        assert!(
            other.is_some(),
            "a separate directory must lock independently"
        );

        // The daemon child must not keep the lock alive after the Manager lets go.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        // Neither may one that is just starting, which still has a copy of the open file.
        let copy = held.file.as_ref().unwrap().try_clone().unwrap();
        drop(held);
        let relaunched = acquire(&config).ok();
        let _ = child.kill();
        let _ = child.wait();
        drop(copy);
        assert!(
            relaunched.is_some(),
            "relaunch must succeed once the Manager exits"
        );
        assert!(config.parent().unwrap().join(LOCK_FILENAME).exists());
    }

    #[test]
    fn unwritable_directory_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        fs::write(&blocker, b"").unwrap();
        // A regular file where the directory should be: neither created nor locked.
        assert!(matches!(
            acquire(&config_in(&blocker)),
            Err(AcquireError::Io(_))
        ));
    }
}
