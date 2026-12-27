//! Writing Coldarr's own config and state files.

use std::fs::{DirBuilder, Metadata, OpenOptions, Permissions};
use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// Reads a state file. `None` when it doesn't exist or is empty, which is how
/// every store starts out; `what` names it in errors.
pub fn load_json<T: DeserializeOwned>(path: &str, what: &str) -> anyhow::Result<Option<T>> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {what} {path}")),
    };
    if data.is_empty() {
        return Ok(None);
    }
    serde_json::from_slice(&data).with_context(|| format!("parsing {what} {path}"))
}

/// Writes a state file as indented JSON, creating its folder if need be.
pub fn save_json<T: Serialize>(path: &str, what: &str, value: &T) -> anyhow::Result<()> {
    let data = serde_json::to_vec_pretty(value).with_context(|| format!("encoding {what}"))?;
    create_parent(path).with_context(|| format!("creating {what} directory"))?;
    replace(path, &data)
}

/// Creates the folder `path` goes in.
pub fn create_parent(path: &str) -> anyhow::Result<()> {
    match Path::new(path).parent() {
        Some(dir) if !dir.as_os_str().is_empty() => DirBuilder::new()
            .recursive(true)
            .mode(0o750)
            .create(dir)
            .with_context(|| format!("creating {}", dir.display())),
        _ => Ok(()),
    }
}

/// Replaces `path` in one step, so a crash midway leaves the old contents.
pub fn replace(path: &str, data: &[u8]) -> anyhow::Result<()> {
    let tmp = format!("{path}.tmp");
    write_private(&tmp, data).with_context(|| format!("writing {tmp}"))?;
    std::fs::rename(&tmp, path).with_context(|| format!("saving {path}"))
}

/// Writes a file only its owner can read.
pub fn write_private(path: &str, data: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // The mode above applies only to a new file.
    file.set_permissions(Permissions::from_mode(0o600))?;
    file.write_all(data)
}

/// `path` made absolute against the working directory, for log messages.
pub fn absolute(path: &str) -> String {
    std::path::absolute(path)
        .unwrap_or_else(|_| PathBuf::from(path))
        .display()
        .to_string()
}

/// The total size of the regular files at or under `path`.
pub fn size(path: &Path) -> io::Result<u64> {
    let mut total = 0;
    each_file(path, &mut |_, file| {
        total += file.len();
        true
    })?;
    Ok(total)
}

/// Calls `visit` with every regular file at or under `path` until it returns false,
/// and returns whether it never did. Links aren't followed.
pub fn each_file(path: &Path, visit: &mut dyn FnMut(&Path, &Metadata) -> bool) -> io::Result<bool> {
    let info = std::fs::symlink_metadata(path)?;
    if info.is_file() {
        return Ok(visit(path, &info));
    }
    if info.is_dir() {
        for entry in std::fs::read_dir(path)? {
            if !each_file(&entry?.path(), visit)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_round_trip_is_private_and_atomic() {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/new/dir/state.json", dir.path().display());
        assert_eq!(load_json::<Vec<i32>>(&path, "state").unwrap(), None);
        save_json(&path, "state", &vec![1, 2]).unwrap();
        assert_eq!(load_json(&path, "state").unwrap(), Some(vec![1, 2]));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!Path::new(&format!("{path}.tmp")).exists());

        std::fs::write(&path, "").unwrap();
        assert_eq!(load_json::<Vec<i32>>(&path, "state").unwrap(), None);
        std::fs::write(&path, "{").unwrap();
        let err = load_json::<Vec<i32>>(&path, "state").unwrap_err();
        assert!(format!("{err:#}").starts_with(&format!("parsing state {path}: ")));
    }

    #[test]
    fn unusable_paths_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().display().to_string();
        assert!(load_json::<i32>(&folder, "state").is_err());
        std::fs::write(format!("{folder}/file"), "x").unwrap();
        assert!(save_json(&format!("{folder}/file/state.json"), "state", &1).is_err());
        std::fs::create_dir(format!("{folder}/taken")).unwrap();
        assert!(save_json(&format!("{folder}/taken"), "state", &1).is_err());
        assert!(create_parent("bare.json").is_ok());
    }

    #[test]
    fn a_path_that_cant_be_made_absolute_is_shown_as_it_is() {
        assert_eq!(absolute("/a/b"), "/a/b");
        assert_eq!(absolute(""), "");
    }
}
