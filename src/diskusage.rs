//! Filesystem usage and mount-point safety checks for configured tier paths.
//! Coldarr must never mistake an unmounted satellite drive's empty mountpoint
//! directory for the drive itself, so every usage lookup is paired with a mount
//! check the planner is expected to consult before treating a path as usable
//! storage.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::os::unix::fs::MetadataExt as _;

use anyhow::{Context as _, bail};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Usage {
    pub path: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub used_bytes: u64,
    pub used_percent: f64,
}

/// A size as every report and page shows it.
pub fn gb(bytes: impl Into<i128>) -> String {
    format!("{:.1} GB", bytes.into() as f64 / (1u64 << 30) as f64)
}

/// A size for reading at a glance: in TB once there's that much of it.
pub fn size(bytes: u64) -> String {
    const TB: u64 = 1 << 40;
    if bytes < TB {
        return gb(bytes);
    }
    format!("{:.1} TB", bytes as f64 / TB as f64)
}

/// Filesystem usage for `path`, which must exist.
pub fn stat(path: &str) -> anyhow::Result<Usage> {
    let stat = rustix::fs::statvfs(path).with_context(|| format!("statfs {path}"))?;
    let total = stat.f_blocks * stat.f_frsize;
    let free = stat.f_bavail * stat.f_frsize;
    let used = total.saturating_sub(stat.f_bfree * stat.f_frsize);
    Ok(Usage {
        path: path.to_string(),
        total_bytes: total,
        free_bytes: free,
        used_bytes: used,
        used_percent: percent_used(used, free),
    })
}

/// Computes usage the way `df` does: used / (used + avail), not used /
/// raw-total. Filesystems like ext4 reserve a slice of blocks that only root
/// can write into, which the available count already excludes; dividing by the
/// raw total instead would count that reserved slice as headroom Coldarr could
/// still pack into, so the planner would keep filling a tier past the point
/// where its own writes actually start failing with ENOSPC - and df would
/// already be reporting 100% used while Coldarr still thought there was room.
pub fn percent_used(used_bytes: u64, free_bytes: u64) -> f64 {
    let denom = used_bytes + free_bytes;
    if denom == 0 {
        return 0.0;
    }
    used_bytes as f64 / denom as f64 * 100.0
}

/// The identifier of the filesystem `path` resides on - the same underlying
/// value tools like `du -x`/`find -xdev` use to detect filesystem boundaries.
/// Two paths with the same device ID are on the same physical volume (or
/// partition/dataset), and therefore share the same capacity, no matter how
/// differently they're named or nested.
pub fn device_id(path: &str) -> anyhow::Result<u64> {
    let info = std::fs::metadata(path).with_context(|| format!("stat {path}"))?;
    Ok(info.dev())
}

/// The kernel's list of this process's mounts - read from inside Coldarr's own
/// mount namespace, so in Docker it describes the container's view of each path.
const MOUNT_INFO_PATH: &str = "/proc/self/mountinfo";

#[derive(Clone, Debug, PartialEq)]
struct MountEntry {
    /// "major:minor" of the filesystem behind the mount.
    device: String,
    point: String,
}

fn read_mounts(mount_info: &str) -> anyhow::Result<Vec<MountEntry>> {
    let data = std::fs::read(mount_info).with_context(|| format!("open {mount_info}"))?;
    let mounts: Vec<MountEntry> = String::from_utf8_lossy(&data)
        .lines()
        .filter_map(|line| {
            // Fields: mount ID, parent ID, major:minor, root, mount point, ...
            let mut fields = line.split_ascii_whitespace().skip(2);
            let device = fields.next()?.to_string();
            let point = unescape_mount_field(fields.nth(1)?);
            Some(MountEntry { device, point })
        })
        .collect();
    if mounts.is_empty() {
        bail!("{mount_info} lists no mounts");
    }
    Ok(mounts)
}

/// Undoes the kernel's octal escaping of spaces, tabs, newlines and backslashes
/// in mountinfo paths (e.g. `\040` for a space).
fn unescape_mount_field(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = (bytes[i] == b'\\')
            .then(|| field.get(i + 1..i + 4))
            .flatten()
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        match escaped {
            Some(byte) => {
                out.push(byte);
                i += 4;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The mount `path` lives on: the longest mount point containing it, and among
/// equal ones the last listed, since a later mount on the same point hides the
/// earlier one.
fn backing_mount<'a>(mounts: &'a [MountEntry], path: &str) -> Option<&'a MountEntry> {
    mounts
        .iter()
        .filter(|m| crate::paths::inside(&m.point, path).is_some())
        .max_by_key(|m| m.point.len())
}

/// The mount identifying the system disk. Inside a Docker container "/" is the
/// container's own overlay, so the device behind Docker's per-container
/// /etc/hostname bind mount - kept under Docker's data directory on the host -
/// stands in for the host's system disk. Outside a container it is simply "/".
fn system_disk(mounts: &[MountEntry]) -> Option<&MountEntry> {
    mounts
        .iter()
        .find(|m| m.point == "/etc/hostname")
        .or_else(|| mounts.iter().rfind(|m| m.point == "/"))
}

/// Refuses a path that isn't backed by a drive of its own - the state a missing
/// or dead drive leaves behind. Its mountpoint directory still exists as a plain
/// directory on the system disk, and in Docker the bind mount of that directory
/// still exists too, so neither "does the directory exist" nor "is it a mount
/// point" can tell the difference. Where the path's filesystem actually comes
/// from can: the system disk, not the drive.
fn check_on_own_drive(path: &str, mount_info: &str) -> anyhow::Result<()> {
    let resolved = std::fs::canonicalize(path).with_context(|| format!("resolving {path}"))?;
    let mounts = read_mounts(mount_info).map_err(|e| {
        anyhow::anyhow!(
            "reading the mount table to confirm {path} is on a mounted drive: {e:#} - refusing to use it"
        )
    })?;
    let backing = backing_mount(&mounts, &resolved.to_string_lossy());
    let (Some(backing), Some(system)) = (backing, system_disk(&mounts)) else {
        bail!("could not find which filesystem {path} is on in {mount_info} - refusing to use it");
    };
    if backing.point == "/" || backing.device == system.device {
        bail!(
            "path {path} is required to be on its own mounted drive but is on the system disk - refusing to use it (the drive is probably unmounted, missing, or not passed through to this machine, and this is the empty directory left behind)"
        );
    }
    Ok(())
}

/// Verifies `path` exists and, if `require_mount` is true, that it is backed by
/// its own mounted drive rather than the system disk (see
/// [`check_on_own_drive`]). The error describes exactly what's wrong so
/// operators can fix misconfigurations (or a missing drive) before Coldarr ever
/// plans a move.
pub fn check_path(path: &str, require_mount: bool) -> anyhow::Result<()> {
    check_path_in(path, require_mount, MOUNT_INFO_PATH)
}

fn check_path_in(path: &str, require_mount: bool, mount_info: &str) -> anyhow::Result<()> {
    let info = match std::fs::metadata(path) {
        Ok(info) => info,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            bail!("path {path} does not exist - is the drive mounted?")
        }
        Err(e) => return Err(e).with_context(|| format!("checking path {path}")),
    };
    if !info.is_dir() {
        bail!("path {path} is not a directory");
    }
    if require_mount {
        check_on_own_drive(path, mount_info)?;
    }
    Ok(())
}

/// `path`'s usage once [`check_path`] has passed it, so a path that isn't usable
/// is never measured.
pub fn checked_stat(path: &str, require_mount: bool) -> anyhow::Result<Usage> {
    check_path(path, require_mount)?;
    stat(path)
}

impl Usage {
    /// This usage with `delta_bytes` more used (or, negative, freed), as a
    /// planner projects a move: used and free shift by the same amount, floored
    /// at zero, and the percentage follows.
    pub fn plus(&self, delta_bytes: i64) -> Usage {
        let used_bytes = self.used_bytes.saturating_add_signed(delta_bytes);
        let free_bytes = self
            .free_bytes
            .saturating_add_signed(delta_bytes.saturating_neg());
        Usage {
            used_bytes,
            free_bytes,
            used_percent: percent_used(used_bytes, free_bytes),
            ..self.clone()
        }
    }
}

impl Usage {
    /// How much more can be written before passing `ceiling` percent used.
    pub fn room_under(&self, ceiling: f64) -> u64 {
        let capacity = (self.used_bytes + self.free_bytes) as f64;
        ((capacity * ceiling / 100.0) as u64).saturating_sub(self.used_bytes)
    }

    /// Whether `size_bytes` more would fit, both in the space there is to write and
    /// without passing `ceiling` percent used. Nothing fits where the size isn't
    /// known.
    pub fn fits(&self, size_bytes: i64, ceiling: f64) -> bool {
        let writable = u64::try_from(size_bytes).is_ok_and(|size| size <= self.free_bytes);
        if self.total_bytes == 0 || !writable {
            return false;
        }
        let projected = self.plus(size_bytes);
        projected.used_percent <= ceiling && projected.used_bytes <= self.total_bytes
    }
}

/// Projected or measured usage per configured path.
pub type UsageMap = BTreeMap<String, Usage>;

/// Maps each path to every configured path on the same device (itself included)
/// - one capacity pool, however differently the paths are named.
#[derive(Clone, Debug, Default)]
pub struct Volumes(HashMap<String, Vec<String>>);

impl Volumes {
    /// Groups paths by device ID, where known. A path with no known device is
    /// its own pool.
    pub fn group(volume_of: &BTreeMap<String, u64>) -> Volumes {
        let mut by_device: HashMap<u64, Vec<String>> = HashMap::new();
        for (path, dev) in volume_of {
            by_device.entry(*dev).or_default().push(path.clone());
        }
        Volumes(
            volume_of
                .iter()
                .map(|(path, dev)| (path.clone(), by_device[dev].clone()))
                .collect(),
        )
    }

    /// Every path sharing `path`'s device, itself included.
    pub fn siblings<'a>(&'a self, path: &'a str) -> impl Iterator<Item = &'a str> {
        let group = self.0.get(path);
        group
            .into_iter()
            .flatten()
            .map(String::as_str)
            .chain(group.is_none().then_some(path))
    }

    /// Adds `delta_bytes` to `path`'s usage and to every other path sharing its
    /// device - a move affecting one must be reflected on all of them, or the
    /// same free space would be counted twice.
    pub fn apply(&self, usage: &mut UsageMap, path: &str, delta_bytes: i64) {
        for sibling in self.siblings(path) {
            if let Some(u) = usage.get_mut(sibling) {
                *u = u.plus(delta_bytes);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOCKER: &str = "\
100 90 0:55 / / rw - overlay overlay rw
101 100 0:60 / /proc rw - proc proc rw
102 100 8:1 /var/lib/docker/containers/x/hostname /etc/hostname rw - ext4 /dev/sda1 rw
103 100 8:17 / {root}/drive\\040one rw - ext4 /dev/sdb1 rw
104 100 8:1 /mnt/dead {root}/dead rw - ext4 /dev/sda1 rw
short line
";

    struct Fixture {
        dir: tempfile::TempDir,
        mounts: String,
    }

    fn fixture(mounts: &str) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().display().to_string();
        for sub in ["drive one/movies", "dead", "plain"] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        let file = format!("{root}/mountinfo");
        std::fs::write(&file, mounts.replace("{root}", &root)).unwrap();
        Fixture { dir, mounts: file }
    }

    impl Fixture {
        fn check(&self, sub: &str) -> Result<(), String> {
            let path = self.dir.path().join(sub).display().to_string();
            check_path_in(&path, true, &self.mounts).map_err(|e| format!("{e:#}"))
        }
    }

    #[test]
    fn fits_only_in_known_free_space_under_the_ceiling() {
        let used = |used: u64| Usage {
            total_bytes: 100,
            used_bytes: used,
            free_bytes: 100 - used,
            used_percent: percent_used(used, 100 - used),
            ..Usage::default()
        };
        assert!(!Usage::default().fits(1, 100.0), "not measured");
        assert!(!used(0).fits(-1, 100.0));
        assert!(!used(95).fits(10, 100.0));
        assert!(used(50).fits(30, 80.0));
        assert!(!used(50).fits(31, 80.0));
    }

    #[test]
    fn room_is_what_fits_under_the_ceiling() {
        let usage = Usage {
            total_bytes: 110,
            used_bytes: 50,
            free_bytes: 50,
            ..Usage::default()
        };
        assert_eq!(usage.room_under(80.0), 30, "of what can be written to");
        assert_eq!(usage.room_under(40.0), 0);
    }

    #[test]
    fn sizes_change_unit_at_a_terabyte() {
        const GB: u64 = 1 << 30;
        assert_eq!(size(0), "0.0 GB");
        assert_eq!(size(1023 * GB), "1023.0 GB");
        assert_eq!(size(1024 * GB), "1.0 TB");
        assert_eq!(size(37_253 * GB), "36.4 TB");
    }

    #[test]
    fn percent_matches_df() {
        assert_eq!(percent_used(0, 0), 0.0);
        assert_eq!(percent_used(50, 50), 50.0);
        // 100 total, 5 reserved: df says 90 / (90 + 5).
        assert!((percent_used(90, 5) - 94.736_842).abs() < 1e-5);
    }

    #[test]
    fn stats_a_real_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().display().to_string();
        let usage = checked_stat(&path, false).unwrap();
        assert_eq!(usage.path, path);
        assert!(usage.total_bytes > 0);
        assert!(device_id(&path).unwrap() > 0);
        assert!(device_id("/no/such").is_err());
        assert!(stat("/no/such").is_err());
        assert!(checked_stat("/no/such", false).is_err());
    }

    #[test]
    fn a_drive_of_its_own_passes_even_from_a_subfolder() {
        let f = fixture(DOCKER);
        assert_eq!(f.check("drive one"), Ok(()));
        assert_eq!(f.check("drive one/movies"), Ok(()));
    }

    #[test]
    fn a_dead_drive_is_refused() {
        let f = fixture(DOCKER);
        for sub in ["dead", "plain"] {
            let err = f.check(sub).unwrap_err();
            assert!(err.contains("is on the system disk"), "{err}");
        }
    }

    #[test]
    fn a_symlink_is_judged_by_its_target() {
        let f = fixture(DOCKER);
        std::os::unix::fs::symlink(f.dir.path().join("dead"), f.dir.path().join("link")).unwrap();
        assert!(f.check("link").unwrap_err().contains("system disk"));
    }

    #[test]
    fn an_unreadable_or_useless_mount_table_is_refused() {
        let mut f = fixture("nothing useful\n");
        assert!(f.check("dead").unwrap_err().contains("lists no mounts"));
        f.mounts = "/no/such/mountinfo".into();
        assert!(f.check("dead").unwrap_err().contains("refusing to use it"));
        assert!(check_on_own_drive("/no/such", &f.mounts).is_err());
        let f = fixture("1 2 8:1 / /elsewhere rw\n");
        assert!(
            f.check("dead")
                .unwrap_err()
                .contains("could not find which filesystem")
        );
    }

    #[test]
    fn outside_a_container_the_root_mount_is_the_system_disk() {
        let mounts = "1 0 8:1 / / rw\n2 1 8:2 / {root}/dead rw\n3 1 8:1 /x {root}/plain rw\n";
        let f = fixture(mounts);
        assert_eq!(f.check("dead"), Ok(()));
        assert!(f.check("plain").is_err());
    }

    #[test]
    fn a_later_mount_hides_an_earlier_one() {
        let mounts =
            [("8:1", "/data"), ("8:2", "/data"), ("8:3", "/database")].map(|(device, point)| {
                MountEntry {
                    device: device.into(),
                    point: point.into(),
                }
            });
        assert_eq!(backing_mount(&mounts, "/data/x").unwrap().device, "8:2");
        assert_eq!(backing_mount(&mounts, "/other"), None);
    }

    #[test]
    fn check_path_explains_what_is_wrong() {
        let f = fixture(DOCKER);
        let err = |p: &str| format!("{:#}", check_path(p, false).unwrap_err());
        assert!(err("/no/such/path").contains("does not exist - is the drive mounted?"));
        assert!(err(&f.mounts).contains("is not a directory"));
        assert!(err(&format!("{}/below", f.mounts)).contains("checking path"));
    }

    #[test]
    fn unescapes_only_octal() {
        assert_eq!(unescape_mount_field(r"/a\040b\134c"), r"/a b\c");
        assert_eq!(unescape_mount_field(r"/a\04"), r"/a\04");
        assert_eq!(unescape_mount_field(r"/a\999"), r"/a\999");
    }

    #[test]
    fn plus_floors_at_zero() {
        let u = Usage {
            used_bytes: 60,
            free_bytes: 40,
            ..Usage::default()
        };
        let more = u.plus(20);
        assert_eq!(
            (more.used_bytes, more.free_bytes, more.used_percent),
            (80, 20, 80.0)
        );
        let less = u.plus(-100);
        assert_eq!((less.used_bytes, less.free_bytes), (0, 140));
        let over = u.plus(100);
        assert_eq!((over.used_bytes, over.free_bytes), (160, 0));
    }

    #[test]
    fn a_move_shows_on_every_path_of_the_same_device() {
        let volume_of = [("/a", 1), ("/b", 1), ("/c", 2)].map(|(p, d)| (p.to_string(), d));
        let volumes = Volumes::group(&volume_of.into());
        let mut usage: UsageMap = ["/a", "/b", "/c", "/d"]
            .map(|p| {
                let u = Usage {
                    free_bytes: 100,
                    ..Usage::default()
                };
                (p.to_string(), u)
            })
            .into();
        volumes.apply(&mut usage, "/a", 10);
        volumes.apply(&mut usage, "/d", 5);
        volumes.apply(&mut usage, "/unknown", 5);
        let used: Vec<u64> = usage.values().map(|u| u.used_bytes).collect();
        assert_eq!(used, [10, 10, 0, 5]);
    }
}
