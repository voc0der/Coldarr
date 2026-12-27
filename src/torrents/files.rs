use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use crate::fsutil;

/// What planning and carrying out moves needs to know about the disk, as Coldarr
/// sees it.
pub trait Files: Send + Sync {
    fn exists(&self, path: &str) -> anyhow::Result<bool>;
    /// The total size of the files at `path` - the file itself, or everything under
    /// a folder.
    fn size(&self, path: &str) -> anyhow::Result<u64>;
    /// Whether any file at or under `path` has another hard link.
    fn has_hard_links(&self, path: &str) -> anyhow::Result<bool>;
}

/// The real filesystem.
pub struct Disk;

impl Files for Disk {
    fn exists(&self, path: &str) -> anyhow::Result<bool> {
        match fs::symlink_metadata(path) {
            Ok(_) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    fn size(&self, path: &str) -> anyhow::Result<u64> {
        Ok(fsutil::size(Path::new(path))?)
    }

    /// Stops at the first.
    fn has_hard_links(&self, path: &str) -> anyhow::Result<bool> {
        let mut linked = false;
        fsutil::each_file(Path::new(path), &mut |_, file| {
            linked = file.nlink() > 1;
            !linked
        })?;
        Ok(linked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_at_the_files_themselves() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let at = |name: &str| root.join(name).to_str().unwrap().to_string();
        fs::create_dir_all(root.join("album/disc2")).unwrap();
        fs::write(root.join("album/1.flac"), [0; 10]).unwrap();
        fs::write(root.join("album/disc2/2.flac"), [0; 5]).unwrap();
        std::os::unix::fs::symlink("album/1.flac", root.join("album/link")).unwrap();
        std::os::unix::fs::symlink("nowhere", root.join("dangling")).unwrap();

        assert_eq!(Disk.size(&at("album")).unwrap(), 15);
        assert_eq!(Disk.size(&at("album/1.flac")).unwrap(), 10);
        assert!(!Disk.has_hard_links(&at("album")).unwrap());
        fs::hard_link(root.join("album/disc2/2.flac"), root.join("library.flac")).unwrap();
        assert!(Disk.has_hard_links(&at("album")).unwrap());
        assert!(!Disk.has_hard_links(&at("album/1.flac")).unwrap());

        assert!(Disk.exists(&at("album")).unwrap());
        assert!(Disk.exists(&at("dangling")).unwrap(), "something is there");
        assert!(!Disk.exists(&at("missing")).unwrap());
        assert!(
            Disk.exists(&at("album/1.flac/below")).is_err(),
            "not a folder"
        );
        assert!(Disk.size(&at("missing")).is_err());
        assert!(Disk.has_hard_links(&at("missing")).is_err());
    }
}
