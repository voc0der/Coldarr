//! A value kept in memory and in a JSON file, which every one of Coldarr's
//! caches and ledgers is.

use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::fsutil;

/// Safe for concurrent use within one process, but not across separate ones; the
/// CLI and the web GUI each run their own apply at a time thanks to
/// `mover::Lock`.
#[derive(Debug)]
pub struct FileStore<T> {
    path: String,
    /// Names the file in errors.
    what: &'static str,
    value: Mutex<Arc<T>>,
}

impl<T: Clone + Default + Serialize + DeserializeOwned> FileStore<T> {
    /// Reads the file at `path`, starting out empty if there isn't one or nothing
    /// was ever written to it. One that exists but can't be read is an error:
    /// taken for empty, it would silently drop whatever was in it.
    pub fn load(path: &str, what: &'static str) -> anyhow::Result<FileStore<T>> {
        let value = fsutil::load_json::<Option<T>>(path, what)?;
        Ok(FileStore {
            path: path.to_string(),
            what,
            value: Mutex::new(Arc::new(value.flatten().unwrap_or_default())),
        })
    }

    /// The current value, unaffected by later changes.
    pub fn get(&self) -> Arc<T> {
        self.value.lock().unwrap().clone()
    }

    /// Changes the value and saves it at once, so a crash midway through a run
    /// doesn't lose what already happened.
    pub fn update(&self, change: impl FnOnce(&mut T)) -> anyhow::Result<()> {
        self.update_if(|value| {
            change(value);
            true
        })
    }

    /// As `update`, but saves only if `change` says it changed something.
    pub fn update_if(&self, change: impl FnOnce(&mut T) -> bool) -> anyhow::Result<()> {
        let mut value = self.value.lock().unwrap();
        if !change(Arc::make_mut(&mut value)) {
            return Ok(());
        }
        fsutil::save_json(&self.path, self.what, &**value)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn load(path: &str) -> anyhow::Result<FileStore<Vec<i32>>> {
        FileStore::load(path, "test state")
    }

    #[test]
    fn changes_survive_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/sub/state.json", dir.path().display());
        let store = load(&path).unwrap();
        let before = store.get();
        assert!(before.is_empty());
        store.update(|v| v.push(1)).unwrap();
        assert!(before.is_empty(), "a snapshot stays as it was");
        assert_eq!(*store.get(), [1]);
        assert_eq!(*load(&path).unwrap().get(), [1]);

        std::fs::remove_file(&path).unwrap();
        store.update_if(|_| false).unwrap();
        assert!(
            !Path::new(&path).exists(),
            "nothing changed, so nothing is written"
        );
    }

    #[test]
    fn empty_files_are_empty_and_unreadable_ones_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().display().to_string();
        let path = format!("{folder}/state.json");
        for (contents, ok) in [("", true), ("null", true), ("[{", false)] {
            std::fs::write(&path, contents).unwrap();
            assert_eq!(load(&path).is_ok(), ok, "{contents:?}");
        }
        let e = load(&path).unwrap_err();
        assert!(e.to_string().starts_with("parsing test state "));
        assert!(
            load(&folder)
                .unwrap_err()
                .to_string()
                .starts_with("reading test state ")
        );
    }

    #[test]
    fn failed_saves_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let save = |path: &str| {
            let e = load(path).unwrap().update(|v| v.push(1)).unwrap_err();
            format!("{e:#}")
        };
        let folder = dir.path().display().to_string();
        let store = load(&format!("{folder}/file/state.json")).unwrap();
        std::fs::write(format!("{folder}/file"), "").unwrap();
        let e = store.update(|v| v.push(1)).unwrap_err();
        assert!(e.to_string().starts_with("creating test state directory"));

        std::fs::create_dir(format!("{folder}/a.json.tmp")).unwrap();
        assert!(save(&format!("{folder}/a.json")).starts_with("writing "));
        let store = load(&format!("{folder}/b.json")).unwrap();
        std::fs::create_dir(format!("{folder}/b.json")).unwrap();
        let e = store.update(|v| v.push(1)).unwrap_err();
        assert!(e.to_string().starts_with("saving "));
    }
}
