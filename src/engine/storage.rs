use std::collections::BTreeMap;

use anyhow::bail;

use crate::diskusage::{self, Usage, UsageMap};
use crate::model::Tier;

/// The result of checking one configured tier path: either it's usable and there's a
/// usage, or an explanation of why Coldarr is refusing to touch it (missing, not a
/// directory, not the expected mount).
#[derive(Clone, Debug, PartialEq)]
pub struct PathStatus {
    pub tier: Tier,
    pub path: String,
    pub usage: Result<Usage, String>,
    /// Identifies the underlying filesystem, so paths that are really the same physical
    /// volume (however differently named or nested) can be treated as one shared
    /// capacity pool instead of independent ones. `None` when it can't be told, which
    /// degrades to "don't group," not an error, since it's not essential to using the
    /// path.
    pub device_id: Option<u64>,
}

/// The state of every configured tier path. One that failed its checks is in here with
/// the reason, not dropped: callers treat it as unusable, never as empty.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Storage(pub BTreeMap<String, PathStatus>);

impl Storage {
    /// Checks and measures every path of `tiers`, library and downloads alike.
    pub fn check(tiers: &[Tier]) -> Storage {
        let mut paths = BTreeMap::new();
        for tier in tiers {
            for path in &tier.paths {
                let usage = diskusage::checked_stat(path, tier.require_mount);
                let device_id = usage
                    .as_ref()
                    .ok()
                    .and_then(|_| diskusage::device_id(path).ok());
                let status = PathStatus {
                    tier: tier.clone(),
                    path: path.clone(),
                    usage: usage.map_err(|err| format!("{err:#}")),
                    device_id,
                };
                paths.insert(path.clone(), status);
            }
        }
        Storage(paths)
    }

    pub fn get(&self, path: &str) -> Option<&PathStatus> {
        self.0.get(path)
    }

    /// Usage for only the paths that passed their existence/mount checks. Paths that
    /// failed are simply absent - the planner treats "absent" as "cannot be used,"
    /// never as "assume empty."
    pub fn usable_usage(&self) -> UsageMap {
        let paths = self.0.iter();
        paths
            .filter_map(|(path, status)| Some((path.clone(), status.usage.clone().ok()?)))
            .collect()
    }

    /// The configured tier a filesystem path belongs to, if any.
    pub fn tier_of(&self, path: &str) -> Option<&Tier> {
        self.get(path).map(|status| &status.tier)
    }

    /// Each path's device ID, where known - for grouping paths that share a physical
    /// volume so the planner treats their capacity as one shared pool instead of
    /// independent ones.
    pub fn volume_of(&self) -> BTreeMap<String, u64> {
        let paths = self.0.iter();
        paths
            .filter_map(|(path, status)| Some((path.clone(), status.device_id?)))
            .collect()
    }

    /// Every path belonging to a cold-role tier - for the scheduled "Rescan Cold
    /// Storage" task, which only reports on cold storage, not the whole inventory.
    pub fn cold_paths(&self) -> impl Iterator<Item = &PathStatus> {
        self.0.values().filter(|status| status.tier.is_cold())
    }

    /// Every other configured path that is on the same physical volume as `path`, for
    /// surfacing in the UI.
    pub fn shared_volume_paths(&self, path: &str) -> Vec<&str> {
        let Some(device) = self.get(path).and_then(|status| status.device_id) else {
            return Vec::new();
        };
        let others = self.0.iter().filter(|(other, _)| *other != path);
        others
            .filter(|(_, status)| status.device_id == Some(device))
            .map(|(other, _)| other.as_str())
            .collect()
    }
}

/// Checks every path of `tiers` (see [`diskusage::check_path`]) and refuses if any
/// fails. A missing or dead drive doesn't only affect moves to or from it: its
/// mountpoint directory is still there, reporting the system disk's free space, and a
/// plan built around an absent drive is built on a false picture of the library. So one
/// unavailable path blocks every move until it's back.
pub fn check_storage(tiers: &[Tier]) -> anyhow::Result<()> {
    let mut problems = Vec::new();
    for tier in tiers {
        for path in &tier.paths {
            if let Err(err) = diskusage::check_path(path, tier.require_mount) {
                problems.push(format!("{}: {err:#}", tier.name));
            }
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    bail!(
        "storage unavailable, refusing to move anything until every tier path checks healthy - {}",
        problems.join("; ")
    )
}
