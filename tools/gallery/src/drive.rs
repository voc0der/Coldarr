//! One fake disk: a FUSE filesystem mounted where a real drive would be, whose
//! statfs reports the fixture's capacity.
//!
//! It keeps names and sizes in memory and no contents: reads return zeros, so a
//! 58 GiB "remux" costs nothing. Used space is a fixed baseline (everything a full
//! drive holds that the fixture doesn't bother to model) plus the size of every
//! file on it, so copying one onto the drive grows its usage by 58 GiB, exactly
//! what Coldarr's settle check watches for.
//!
//! Because each drive is a separate mount, Coldarr sees what it would in
//! production: its own device ID (so shared-volume detection works), its own
//! /proc/self/mountinfo entry (so `require_mount` passes), and, once unmounted, an
//! empty directory on the system disk (so the dead-drive check fires).

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result, ensure};
use fuser::{
    BackgroundSession, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags,
    Generation, INodeNo, LockOwner, Mode, MountOption, OpenFlags, Owner, RenameFlags, ReplyAttr,
    ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyStatfs, ReplyWrite,
    Request, SecurityContext, SessionACL, SetAttr, WriteFlags,
};

use crate::fixture::DriveSpec;

const BLOCK: u32 = 4096;

/// The fake Radarr/Sonarr change these trees while Coldarr is watching them, and
/// a stale entry in the kernel's cache would hide a move.
const NO_CACHE: Duration = Duration::ZERO;

pub struct Drive {
    name: String,
    pub mountpoint: PathBuf,
    total: u64,
    used_percent: f64,
    files: Mutex<Files>,
}

impl Drive {
    pub fn new(spec: &DriveSpec) -> Arc<Drive> {
        let block = u64::from(BLOCK);
        Arc::new(Drive {
            name: spec.name.clone(),
            mountpoint: spec.mount.clone(),
            total: spec.size / block * block,
            used_percent: spec.used_percent,
            files: Mutex::new(Files::new()),
        })
    }

    /// Mounts the drive until what this returns is dropped.
    pub fn mount(self: &Arc<Self>) -> Result<BackgroundSession> {
        let mut config = Config::default();
        config.mount_options = vec![
            MountOption::FSName(format!("gallery-{}", self.name)),
            MountOption::Subtype("gallery".into()),
        ];
        config.acl = SessionACL::All;
        std::fs::create_dir_all(&self.mountpoint)
            .and_then(|()| fuser::spawn_mount(Mounted(self.clone()), &self.mountpoint, &config))
            .with_context(|| {
                format!(
                    "mounting fake drive {} at {} (the container needs --device /dev/fuse --cap-add SYS_ADMIN)",
                    self.name,
                    self.mountpoint.display()
                )
            })
    }

    /// Sets the baseline so the drive reports the fixture's used percentage with
    /// everything seeded so far counted in it.
    pub fn calibrate(&self) -> Result<()> {
        let mut files = self.files();
        let have = files.held();
        let want = (self.total as f64 * self.used_percent / 100.0) as u64;
        ensure!(
            have <= want,
            "drive {}: the fixture puts {} of media on it, more than the {}% used it asks for",
            self.name,
            gib(have),
            self.used_percent
        );
        files.baseline = want - have;
        Ok(())
    }

    fn used(&self) -> u64 {
        let files = self.files();
        (files.baseline + files.held()).min(self.total)
    }

    fn files(&self) -> MutexGuard<'_, Files> {
        self.files.lock().unwrap()
    }
}

impl fmt::Display for Drive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let used = self.used();
        write!(
            f,
            "{} at {}: {} of {} used ({:.1}%)",
            self.name,
            self.mountpoint.display(),
            gib(used),
            gib(self.total),
            used as f64 / self.total as f64 * 100.0
        )
    }
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / f64::from(1 << 30))
}

/// The files on a drive, by inode number.
struct Files {
    nodes: HashMap<u64, Node>,
    /// The inode number given out last. They're never used again, so a directory
    /// can be listed in their order while its entries come and go.
    last: u64,
    baseline: u64,
}

struct Node {
    modified: SystemTime,
    content: Content,
}

enum Content {
    /// A file's size, which is all there is to it.
    File(u64),
    Folder(BTreeMap<OsString, u64>),
}

impl Files {
    fn new() -> Files {
        let mut files = Files {
            nodes: HashMap::new(),
            last: 0,
            baseline: 0,
        };
        files.insert(Content::Folder(BTreeMap::new()));
        files
    }

    /// The size of everything on the drive.
    fn held(&self) -> u64 {
        let size = |node: &Node| match node.content {
            Content::File(size) => size,
            Content::Folder(_) => 0,
        };
        self.nodes.values().map(size).sum()
    }

    fn insert(&mut self, content: Content) -> u64 {
        self.last += 1;
        let modified = SystemTime::now();
        self.nodes.insert(self.last, Node { modified, content });
        self.last
    }

    fn node(&self, id: u64) -> Result<&Node, Errno> {
        self.nodes.get(&id).ok_or(Errno::ENOENT)
    }

    fn folder(&self, id: u64) -> Result<&BTreeMap<OsString, u64>, Errno> {
        match &self.node(id)?.content {
            Content::Folder(entries) => Ok(entries),
            Content::File(_) => Err(Errno::ENOTDIR),
        }
    }

    /// The entries of a folder about to change.
    fn folder_mut(&mut self, id: u64) -> Result<&mut BTreeMap<OsString, u64>, Errno> {
        let node = self.nodes.get_mut(&id).ok_or(Errno::ENOENT)?;
        match &mut node.content {
            Content::Folder(entries) => {
                node.modified = SystemTime::now();
                Ok(entries)
            }
            Content::File(_) => Err(Errno::ENOTDIR),
        }
    }

    fn find(&self, parent: u64, name: &OsStr) -> Result<u64, Errno> {
        self.folder(parent)?.get(name).copied().ok_or(Errno::ENOENT)
    }

    fn attr(&self, id: u64) -> Result<FileAttr, Errno> {
        let node = self.node(id)?;
        let (kind, perm, size) = match node.content {
            Content::File(size) => (FileType::RegularFile, 0o644, size),
            Content::Folder(_) => (FileType::Directory, 0o755, 0),
        };
        Ok(FileAttr {
            ino: INodeNo(id),
            size,
            blocks: size.div_ceil(512),
            atime: node.modified,
            mtime: node.modified,
            ctime: node.modified,
            crtime: node.modified,
            kind,
            perm,
            nlink: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: BLOCK,
            flags: 0,
        })
    }

    fn add(&mut self, parent: u64, name: &OsStr, content: Content) -> Result<FileAttr, Errno> {
        if self.folder(parent)?.contains_key(name) {
            return Err(Errno::EEXIST);
        }
        let id = self.insert(content);
        self.folder_mut(parent)?.insert(name.into(), id);
        self.attr(id)
    }

    /// Deletes a file or an empty folder.
    fn remove(&mut self, parent: u64, name: &OsStr) -> Result<(), Errno> {
        let id = self.find(parent, name)?;
        if self.folder(id).is_ok_and(|entries| !entries.is_empty()) {
            return Err(Errno::ENOTEMPTY);
        }
        self.folder_mut(parent)?.remove(name);
        self.nodes.remove(&id);
        Ok(())
    }

    /// Moves an entry, over whatever has the new name already.
    fn rename(&mut self, from: (u64, &OsStr), to: (u64, &OsStr)) -> Result<(), Errno> {
        let id = self.find(from.0, from.1)?;
        match self.remove(to.0, to.1) {
            Ok(()) | Err(Errno::ENOENT) => {}
            Err(e) => return Err(e),
        }
        self.folder_mut(to.0)?.insert(to.1.into(), id);
        self.folder_mut(from.0)?.remove(from.1);
        Ok(())
    }

    /// Gives a file the size `size` makes of the one it has.
    fn resize(&mut self, id: u64, size: impl FnOnce(u64) -> u64) -> Result<(), Errno> {
        let node = self.nodes.get_mut(&id).ok_or(Errno::ENOENT)?;
        match &mut node.content {
            Content::File(current) => {
                *current = size(*current);
                node.modified = SystemTime::now();
                Ok(())
            }
            Content::Folder(_) => Err(Errno::EISDIR),
        }
    }

    /// The entries of a folder numbered above `after`, in that order.
    fn list(&self, id: u64, after: u64) -> Result<Vec<(FileAttr, &OsStr)>, Errno> {
        let mut entries = Vec::new();
        for (name, &id) in self.folder(id)? {
            if id > after {
                entries.push((self.attr(id)?, name.as_os_str()));
            }
        }
        entries.sort_by_key(|(attr, _)| attr.ino);
        Ok(entries)
    }
}

/// What the kernel asks of a mounted drive.
struct Mounted(Arc<Drive>);

impl Filesystem for Mounted {
    fn destroy(&self) {
        let Drive {
            name, mountpoint, ..
        } = &*self.0;
        eprintln!(
            "gallery: drive {name}: unmounted from {}",
            mountpoint.display()
        );
    }

    fn statfs(&self, _: &Request, _: INodeNo, reply: ReplyStatfs) {
        let block = u64::from(BLOCK);
        let free = (self.0.total - self.0.used()) / block;
        let blocks = self.0.total / block;
        reply.statfs(blocks, free, free, 1 << 32, 1 << 31, BLOCK, 255, BLOCK);
    }

    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let files = self.0.files();
        let found = files.find(parent.0, name).and_then(|id| files.attr(id));
        answer_entry(found, reply);
    }

    fn getattr(&self, _: &Request, id: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        match self.0.files().attr(id.0) {
            Ok(attr) => reply.attr(&NO_CACHE, &attr),
            Err(e) => reply.error(e),
        }
    }

    /// Only a file's size can change. Its owner, mode and times aren't kept, and
    /// asking to change those does nothing.
    fn setattr(
        &self,
        _: &Request,
        id: INodeNo,
        changes: SetAttr,
        _: Option<FileHandle>,
        _: bool,
        reply: ReplyAttr,
    ) {
        let mut files = self.0.files();
        let resized = changes
            .size
            .map_or(Ok(()), |size| files.resize(id.0, |_| size));
        match resized.and_then(|()| files.attr(id.0)) {
            Ok(attr) => reply.attr(&NO_CACHE, &attr),
            Err(e) => reply.error(e),
        }
    }

    fn mkdir(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        _: Mode,
        _: Mode,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        let folder = Content::Folder(BTreeMap::new());
        answer_entry(self.0.files().add(parent.0, name, folder), reply);
    }

    fn create(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        _: Mode,
        _: Mode,
        _: OpenFlags,
        _: bool,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyCreate,
    ) {
        match self.0.files().add(parent.0, name, Content::File(0)) {
            Ok(attr) => reply.created(
                &NO_CACHE,
                &attr,
                Generation(0),
                FileHandle(0),
                FopenFlags::empty(),
            ),
            Err(e) => reply.error(e),
        }
    }

    // The kernel has checked by now that unlink is of a file and rmdir of a folder.
    fn unlink(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        answer(self.0.files().remove(parent.0, name), reply);
    }

    fn rmdir(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        answer(self.0.files().remove(parent.0, name), reply);
    }

    fn rename(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        new_parent: INodeNo,
        new_name: &OsStr,
        flags: RenameFlags,
        _: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        if !flags.is_empty() {
            return reply.error(Errno::EINVAL);
        }
        let renamed = self
            .0
            .files()
            .rename((parent.0, name), (new_parent.0, new_name));
        answer(renamed, reply);
    }

    fn read(
        &self,
        _: &Request,
        id: INodeNo,
        _: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        match self.0.files().attr(id.0) {
            Ok(attr) => {
                let left = attr.size.saturating_sub(offset).min(size.into());
                reply.data(&vec![0; left as usize]);
            }
            Err(e) => reply.error(e),
        }
    }

    fn write(
        &self,
        _: &Request,
        id: INodeNo,
        _: FileHandle,
        offset: u64,
        data: &[u8],
        _: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let end = offset + data.len() as u64;
        match self.0.files().resize(id.0, |size| size.max(end)) {
            Ok(()) => reply.written(data.len() as u32),
            Err(e) => reply.error(e),
        }
    }

    fn readdir(
        &self,
        _: &Request,
        id: INodeNo,
        _: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        match self.0.files().list(id.0, offset) {
            Ok(entries) => {
                for (attr, name) in entries {
                    if reply.add(attr.ino, attr.ino.0, attr.kind, name) {
                        break;
                    }
                }
                reply.ok();
            }
            Err(e) => reply.error(e),
        }
    }
}

fn answer(result: Result<(), Errno>, reply: ReplyEmpty) {
    match result {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(e),
    }
}

fn answer_entry(result: Result<FileAttr, Errno>, reply: ReplyEntry) {
    match result {
        Ok(attr) => reply.entry(&NO_CACHE, &attr, Generation(0)),
        Err(e) => reply.error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: u64 = 1;

    fn drive(size: u64, used_percent: f64) -> Arc<Drive> {
        Drive::new(&DriveSpec {
            name: "sat1".into(),
            mount: "/mnt/sat1".into(),
            size,
            used_percent,
        })
    }

    fn names(files: &Files, folder: u64, after: u64) -> Vec<String> {
        let entries = files.list(folder, after).unwrap();
        let name = |(_, name): &(FileAttr, &OsStr)| name.to_string_lossy().into_owned();
        entries.iter().map(name).collect()
    }

    #[test]
    fn usage_follows_the_files() {
        let drive = drive(1_000_000, 50.0);
        assert_eq!(drive.total, 999_424, "whole blocks");
        let film = {
            let mut files = drive.files();
            let film = files.add(ROOT, OsStr::new("film.mkv"), Content::File(0));
            let film = film.unwrap().ino.0;
            files.resize(film, |_| 400_000).unwrap();
            film
        };
        assert_eq!(drive.used(), 400_000);
        drive.calibrate().unwrap();
        assert_eq!(drive.used(), 499_712);

        drive.files().resize(film, |size| size + 1000).unwrap();
        assert_eq!(drive.used(), 500_712);
        drive.files().resize(film, |_| u64::MAX / 2).unwrap();
        assert_eq!(drive.used(), drive.total, "never more than full");
        assert!(drive.calibrate().is_err());
        drive.files().remove(ROOT, OsStr::new("film.mkv")).unwrap();
        assert_eq!(drive.used(), 99_712);
    }

    #[test]
    fn folders() {
        let mut files = Files::new();
        let folder = || Content::Folder(BTreeMap::new());
        let [movies, tv, film] = ["movies", "tv", "film"].map(OsStr::new);
        let hot = files.add(ROOT, movies, folder()).unwrap().ino.0;
        files.add(ROOT, tv, folder()).unwrap();
        let dir = files.add(hot, film, folder()).unwrap().ino.0;
        let file = files.add(dir, film, Content::File(7)).unwrap().ino.0;

        assert_eq!(files.add(hot, film, folder()), Err(Errno::EEXIST));
        assert_eq!(files.add(file, film, folder()), Err(Errno::ENOTDIR));
        assert_eq!(files.resize(dir, |_| 1), Err(Errno::EISDIR));
        assert_eq!(files.find(hot, tv), Err(Errno::ENOENT));
        assert_eq!(files.remove(ROOT, movies), Err(Errno::ENOTEMPTY));

        // A move takes what's inside along, and replaces an empty folder.
        files.rename((hot, film), (ROOT, tv)).unwrap();
        assert_eq!(files.find(ROOT, tv), Ok(dir));
        assert_eq!(files.find(dir, film), Ok(file));
        assert_eq!(files.held(), 7);
        assert_eq!(
            files.rename((ROOT, movies), (ROOT, tv)),
            Err(Errno::ENOTEMPTY)
        );

        files.remove(dir, film).unwrap();
        files.remove(ROOT, tv).unwrap();
        files.remove(ROOT, movies).unwrap();
        assert_eq!(names(&files, ROOT, 0), [""; 0]);
        assert_eq!(files.nodes.len(), 1);
    }

    /// Deleting a folder's contents reads it in parts, deleting as it goes.
    #[test]
    fn a_listing_goes_on_where_it_left_off() {
        let mut files = Files::new();
        for name in ["d", "c", "b", "a"] {
            files.add(ROOT, OsStr::new(name), Content::File(0)).unwrap();
        }
        assert_eq!(names(&files, ROOT, 0), ["d", "c", "b", "a"]);
        let read = files.find(ROOT, OsStr::new("c")).unwrap();
        files.remove(ROOT, OsStr::new("d")).unwrap();
        files.remove(ROOT, OsStr::new("c")).unwrap();
        assert_eq!(names(&files, ROOT, read), ["b", "a"]);
    }
}
