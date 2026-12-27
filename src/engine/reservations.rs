use std::collections::{BTreeMap, HashMap};

use super::Storage;
use crate::diskusage::{self, UsageMap};
use crate::model::Tier;
use crate::paths;
use crate::qbit::{self, Torrent};

/// Per usable tier path, how many more bytes downloads still in progress will write to
/// its disk: qBittorrent's amount left, for every incomplete download that isn't paused
/// or errored. Neither planner can see that space being claimed until it already has
/// been, so it's held back up front instead. A download is attributed to a disk by where
/// its data is (or, if that doesn't exist yet, where it's going); one Coldarr can't place
/// on any tier's disk is no concern of the plan.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reservations(pub BTreeMap<String, i64>);

impl Reservations {
    pub fn of(downloads: &[Torrent], storage: &Storage) -> Reservations {
        let mut by_device: HashMap<u64, i64> = HashMap::new();
        let mut by_path: HashMap<&str, i64> = HashMap::new();
        for t in downloads {
            let stopped = qbit::paused(&t.state) || qbit::errored(&t.state);
            if t.complete() || t.amount_left <= 0 || stopped {
                continue;
            }
            if let Some(device) = download_device(t) {
                *by_device.entry(device).or_default() += t.amount_left;
            } else if let Some(path) = tier_path_for(&t.save_path, storage) {
                match storage.0[path].device_id {
                    Some(device) => *by_device.entry(device).or_default() += t.amount_left,
                    None => *by_path.entry(path).or_default() += t.amount_left,
                }
            }
        }

        let usable = storage.0.iter().filter(|(_, status)| status.usage.is_ok());
        let reserved = usable.map(|(path, status)| {
            let on_device = status.device_id.and_then(|device| by_device.get(&device));
            let on_path = by_path.get(path.as_str());
            let bytes = on_device.unwrap_or(&0) + on_path.unwrap_or(&0);
            (path.clone(), bytes)
        });
        Reservations(reserved.filter(|(_, bytes)| *bytes > 0).collect())
    }

    /// `usage` with each path's reservation counted as already used.
    pub fn apply(&self, mut usage: UsageMap) -> UsageMap {
        for (path, bytes) in &self.0 {
            if let Some(u) = usage.get_mut(path) {
                *u = u.plus(*bytes);
            }
        }
        usage
    }

    /// Describes each reservation once per tier path, in configured order, so a plan's
    /// projected usage can be read in the light of it.
    pub fn notes<'a>(&'a self, tiers: &'a [Tier]) -> impl Iterator<Item = String> + 'a {
        tiers.iter().flat_map(|tier| &tier.paths).filter_map(|path| {
            let bytes = self.0.get(path)?;
            Some(format!(
                "{:.1} GB is held back on {path} for downloads still in progress - projected usage counts it as used",
                *bytes as f64 / (1_u64 << 30) as f64
            ))
        })
    }
}

/// The disk a download is writing to: its content's if that exists yet, else that of the
/// folder it's going into.
fn download_device(t: &Torrent) -> Option<u64> {
    let places = [
        t.content_path.clone(),
        paths::dir(&t.content_path),
        t.save_path.clone(),
    ];
    places
        .iter()
        .filter(|path| !matches!(path.as_str(), "" | "."))
        .find_map(|path| diskusage::device_id(path).ok())
}

/// The deepest configured tier path containing `path`.
fn tier_path_for<'a>(path: &str, storage: &'a Storage) -> Option<&'a str> {
    let containing = storage
        .0
        .keys()
        .filter(|root| paths::inside(root, path).is_some());
    containing
        .max_by_key(|root| paths::clean(root).len())
        .map(String::as_str)
}
