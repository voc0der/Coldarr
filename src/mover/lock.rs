use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt as _;

use anyhow::{Context as _, bail};
use rustix::fs::{FlockOperation, flock};

use crate::paths;

/// A crash-safe, cross-process guard ensuring only one apply runs at a time
/// system-wide - the CLI and the web GUI both respect it. It's backed by flock()
/// on a file in the config directory: the kernel releases the lock automatically
/// the moment the holding process exits for any reason, including a crash, so
/// there's no stale-lock file to clean up by hand after exactly the kind of
/// incident this exists to prevent. Dropping it releases it.
#[derive(Debug)]
pub struct Lock {
    _file: File,
}

impl Lock {
    /// Takes the apply lock in `dir`. It never blocks - if another process
    /// already holds it, it returns an error immediately.
    pub fn acquire(dir: &str) -> anyhow::Result<Lock> {
        let path = paths::join(dir, ".apply.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("opening apply lock {path}"))?;
        if flock(&file, FlockOperation::NonBlockingLockExclusive).is_err() {
            bail!(
                "another apply is already running - wait for it to finish before starting another"
            );
        }
        Ok(Lock { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_holder_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().to_str().unwrap();
        let held = Lock::acquire(dir).unwrap();
        let err = Lock::acquire(dir).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("another apply is already running")
        );
        drop(held);
        Lock::acquire(dir).unwrap();

        let err = Lock::acquire(&format!("{dir}/missing")).unwrap_err();
        assert!(err.to_string().contains("missing/.apply.lock"), "{err}");
    }
}
