//! One agent per user session.
//!
//! An exclusive lock (`std::fs::File::try_lock`) on `%LOCALAPPDATA%\passerelle\agent.lock`,
//! held for the process's life. Windows releases it when the process ends, crash included.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

/// Held while the agent runs: dropping it releases the lock.
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
}

#[derive(Debug, thiserror::Error)]
pub enum InstanceError {
    #[error("another passerelle agent already runs in this session")]
    AlreadyRunning,
    #[error("cannot lock {}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("cannot locate the lock file: LOCALAPPDATA is not set")]
    NoLocalAppData,
}

/// `%LOCALAPPDATA%\passerelle\agent.lock`.
pub fn default_path() -> Result<PathBuf, InstanceError> {
    let local = std::env::var_os("LOCALAPPDATA")
        .filter(|dir| Path::new(dir).is_absolute())
        .ok_or(InstanceError::NoLocalAppData)?;
    Ok(Path::new(&local).join("passerelle").join("agent.lock"))
}

/// Takes the lock at `path`, creating the file and its directory when needed.
pub fn acquire(path: &Path) -> Result<InstanceLock, InstanceError> {
    let io_error = |source| InstanceError::Io {
        path: path.to_owned(),
        source,
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(io_error)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(io_error)?;
    match file.try_lock() {
        Ok(()) => Ok(InstanceLock { _file: file }),
        Err(TryLockError::WouldBlock) => Err(InstanceError::AlreadyRunning),
        Err(TryLockError::Error(source)) => Err(io_error(source)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_instance_is_refused_until_the_first_ends() {
        let path = std::env::temp_dir()
            .join(format!("passerelle-lock-{}", std::process::id()))
            .join("agent.lock");
        let first = acquire(&path).unwrap();
        // Windows locks belong to the handle, so a second handle in this process stands
        // for a second agent.
        assert!(matches!(acquire(&path), Err(InstanceError::AlreadyRunning)));
        drop(first);
        let again = acquire(&path).unwrap();
        drop(again);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
