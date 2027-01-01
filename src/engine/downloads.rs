use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::thread;

use anyhow::{Context as _, anyhow, bail};

use super::inventory::join;
use super::reservations::Reservations;
use super::{Engine, Storage};
use crate::config::RemovalMode;
use crate::diskusage::percent_used;
use crate::downloader::{Downloader, Torrent};
use crate::importcache::ImportKey;
use crate::logf;
use crate::model::{Tier, TierDomain, tiers_in};
use crate::mover;
use crate::parallel;
use crate::paths;
use crate::time::Time;
use crate::torrents::{
    self, Disk, Download, Files as _, ImportResult, Plan, PlanInput, RemovalPlan, Remover, State,
    TorrentMover,
};

/// A snapshot of the download client's downloads, classified (see [`torrents`]), alongside the
/// state of every tier path.
#[derive(Clone, Debug)]
pub struct DownloadsInventory {
    /// The downloads tiers, in their configured order.
    pub tiers: Vec<Tier>,
    /// Covers every configured tier path, library ones too, so a downloads path sharing a
    /// disk with a library path is planned as the one capacity pool it is.
    pub storage: Storage,
    pub downloads: Vec<Download>,
    /// Marks downloads tier paths where the client lists finished downloads but Coldarr
    /// can't see any of them - most likely mounted somewhere else in Coldarr than in
    /// the client. Nothing moves to or from such a path.
    pub unseen: HashSet<String>,
    /// What downloads still in progress will write to each path's disk.
    pub(super) reserved: Reservations,
    pub warnings: Vec<String>,
}

impl DownloadsInventory {
    /// How many downloads are in each state - only those on a downloads tier, since the
    /// rest are none of Coldarr's business.
    pub fn count(&self) -> HashMap<State, usize> {
        let mut counts = HashMap::new();
        for d in self.downloads.iter().filter(|d| d.place.is_some()) {
            *counts.entry(d.state).or_default() += 1;
        }
        counts
    }

    /// For each seed storage path that unmanaged content alone fills past its max -
    /// downloads Coldarr leaves alone, and anything that isn't a download at all - how
    /// much of it there is. Nothing Coldarr can do will make room there: the content it
    /// manages could all expire and the path would still be over its ceiling, so no
    /// amount of waiting helps. Unusable paths aren't judged.
    pub fn wedged(&self) -> BTreeMap<&str, u64> {
        let mut managed: HashMap<&str, u64> = HashMap::new();
        let ours = self.downloads.iter().filter(|d| d.state != State::Ignored);
        for (path, d) in ours.filter_map(|d| Some((d.tier_path()?, d))) {
            *managed.entry(path).or_default() += u64::try_from(d.torrent.size).unwrap_or(0);
        }
        let mut wedged = BTreeMap::new();
        for tier in self.tiers.iter().filter(|tier| tier.is_cold()) {
            for path in &tier.paths {
                let Some(Ok(usage)) = self.storage.get(path).map(|status| &status.usage) else {
                    continue;
                };
                let managed = managed.get(paths::clean(path).as_str()).unwrap_or(&0);
                let unmanaged = usage.used_bytes.saturating_sub(*managed);
                let rest = usage.used_bytes + usage.free_bytes - unmanaged;
                if unmanaged > 0 && percent_used(unmanaged, rest) >= tier.max_used_percent {
                    wedged.insert(path.as_str(), unmanaged);
                }
            }
        }
        wedged
    }

    /// Checks, for each usable downloads tier path, whether Coldarr can see the finished
    /// downloads `client` says are there. Coldarr and the client are meant to see the
    /// same paths; if a path was mounted from a different drive in one of them,
    /// everything the client lists on it is invisible here - and moving into it would put
    /// downloads somewhere Coldarr isn't measuring. Only a path where every sampled
    /// download is missing counts, since one missing download is more likely deleted than
    /// mis-mounted.
    fn find_unseen(&mut self, client: &str, exists: impl Fn(&str) -> anyhow::Result<bool>) {
        let mut sampled: BTreeMap<&str, Vec<&Torrent>> = BTreeMap::new();
        for d in &self.downloads {
            if let Some(path) = d.tier_path()
                && d.torrent.complete()
                && d.torrent.state.seeding()
            {
                let sample = sampled.entry(path).or_default();
                if sample.len() < UNSEEN_SAMPLE {
                    sample.push(&d.torrent);
                }
            }
        }
        for (path, sample) in sampled {
            let mut statuses = self.storage.0.values();
            let status = statuses.find(|status| paths::clean(&status.path) == path);
            let usable = status.is_some_and(|status| status.usage.is_ok());
            let missing = |t: &Torrent| matches!(exists(&t.content_path), Ok(false));
            if usable && sample.into_iter().all(missing) {
                self.warnings.push(format!(
                    "{client} lists finished downloads under {path}, but Coldarr can't see any of them there - is {path} mounted into Coldarr from the same drive, at the same path, as in {client}? Nothing moves to or from it until it is."
                ));
                self.unseen.insert(path.to_string());
            }
        }
    }
}

/// How many finished downloads per tier path are checked for being visible to Coldarr -
/// enough to tell a mismatched mount from a download whose files were deleted behind
/// the client's back.
const UNSEEN_SAMPLE: usize = 5;

/// Bounds how many import checks run at once, so a first run with a backlog of settled
/// downloads doesn't fire hundreds of history lookups at Radarr in the same instant.
const IMPORT_CHECK_CONCURRENCY: usize = 4;

impl Engine {
    /// The download client every downloads operation works through.
    fn connected_downloader(&self) -> anyhow::Result<&Arc<dyn Downloader>> {
        self.downloader().ok_or_else(|| {
            anyhow!(
                "{} isn't connected - set it up under Settings > Connections",
                self.config.torrents.client.title()
            )
        })
    }

    /// Checks every tier path, lists the download client's downloads, joins them against every
    /// *arr app's queue, and classifies them. It performs no writes, besides remembering
    /// confirmed imports.
    ///
    /// `live_import_checks` asks the *arr apps about any import not yet confirmed - one
    /// request per download that's otherwise ready to move, and never again once confirmed
    /// (see [`crate::importcache`]). Plans and applies pass true; a page that only counts
    /// things passes false and makes do with what's already known.
    pub fn build_downloads_inventory(
        &self,
        now: Time,
        live_import_checks: bool,
    ) -> anyhow::Result<DownloadsInventory> {
        let client = self.connected_downloader()?;
        let storage = Storage::check(&self.config.tiers);
        let (list, queued) = thread::scope(|s| {
            let list = s.spawn(|| client.torrents());
            let queued = self.arr_queues();
            (join(list), queued)
        });
        let list = list.with_context(|| format!("listing {}'s downloads", client.name()))?;
        // Fatal, not a warning: without the queues there's no telling which downloads are
        // mid-import, and moving one of those breaks the import.
        let queued = queued?;

        // Remembers answers - classification runs twice when import checks are needed, and
        // shouldn't look for every download twice.
        let seen: RefCell<HashMap<String, bool>> = RefCell::default();
        let exists = |path: &str| {
            if let Some(&exists) = seen.borrow().get(path) {
                return Ok(exists);
            }
            let exists = Disk.exists(path)?;
            seen.borrow_mut().insert(path.to_string(), exists);
            Ok(exists)
        };
        let connected = [
            ("radarr", self.radarr.is_some()),
            ("sonarr", self.sonarr.is_some()),
            ("lidarr", self.lidarr.is_some()),
        ];
        let connected = connected
            .into_iter()
            .filter_map(|(app, yes)| yes.then_some(app))
            .collect();
        let trackers = self.trackers.get();
        let classify = |imports: &HashMap<ImportKey, ImportResult>| {
            torrents::classify(&torrents::Input {
                torrents: &list,
                tiers: &self.config.tiers,
                config: &self.config.torrents,
                queued: &queued,
                imports,
                connected: &connected,
                trackers: &trackers,
                exists: &exists,
                now,
            })
        };
        let mut downloads = classify(&HashMap::new());
        let needed = torrents::import_checks_needed(&downloads);
        if !needed.is_empty() {
            downloads = classify(&self.import_results(needed, &list, live_import_checks, now));
        }

        let mut inventory = DownloadsInventory {
            tiers: tiers_in(&self.config.tiers, &TierDomain::Downloads),
            reserved: Reservations::of(&list, &storage),
            storage,
            downloads,
            unseen: HashSet::new(),
            warnings: Vec::new(),
        };
        inventory.find_unseen(client.name(), exists);
        Ok(inventory)
    }

    /// Every *arr app's queued download IDs, mapped to the app - fetched at once, since
    /// each is a separate backend.
    fn arr_queues(&self) -> anyhow::Result<HashMap<String, String>> {
        type Fetch<'a> = Box<dyn Fn() -> anyhow::Result<HashSet<String>> + Sync + 'a>;
        let mut sources: Vec<(&str, Fetch)> = Vec::new();
        if let Some(radarr) = &self.radarr {
            sources.push(("radarr", Box::new(|| radarr.queue_download_ids())));
        }
        if let Some(sonarr) = &self.sonarr {
            sources.push(("sonarr", Box::new(|| sonarr.queue_download_ids())));
        }
        if let Some(lidarr) = &self.lidarr {
            sources.push(("lidarr", Box::new(|| lidarr.queue_download_ids())));
        }
        let results = parallel::map(&sources, sources.len(), |(_, fetch)| fetch());
        let mut queued = HashMap::new();
        for ((app, _), ids) in sources.iter().zip(results) {
            let ids = ids.with_context(|| format!("reading {app}'s queue"))?;
            queued.extend(ids.into_iter().map(|id| (id, app.to_string())));
        }
        Ok(queued)
    }

    /// Answers the import checks: confirmations already on file come from the cache, and -
    /// when `live` - the rest are asked of each app, with any new confirmations remembered.
    /// Entries for downloads the client no longer has are pruned along the way.
    fn import_results(
        &self,
        needed: Vec<ImportKey>,
        list: &[Torrent],
        live: bool,
        now: Time,
    ) -> HashMap<ImportKey, ImportResult> {
        let (known, ask): (Vec<_>, Vec<_>) = needed
            .into_iter()
            .partition(|key| self.imports.imported(&key.app, &key.hash));
        let mut results: HashMap<ImportKey, ImportResult> = known
            .into_iter()
            .map(|key| (key, ImportResult::Imported))
            .collect();
        if !live || ask.is_empty() {
            return results;
        }

        let answers = parallel::map(&ask, IMPORT_CHECK_CONCURRENCY, |key| {
            match self.imported(key) {
                Ok(true) => ImportResult::Imported,
                Ok(false) => ImportResult::NotImported,
                Err(err) => ImportResult::Failed(format!("{err:#}")),
            }
        });
        let answered = || ask.iter().zip(&answers);
        let confirmed = answered().filter(|(_, answer)| **answer == ImportResult::Imported);
        let confirmed: Vec<ImportKey> = confirmed.map(|(key, _)| key.clone()).collect();
        let keep = list.iter().map(|t| t.hash.to_uppercase()).collect();
        // Losing the cache only costs asking again next time.
        if let Err(err) = self.imports.record(&confirmed, &keep, now) {
            logf!(
                "engine: remembering confirmed imports failed, they'll be checked again: {err:#}"
            );
        }
        results.extend(answered().map(|(key, answer)| (key.clone(), answer.clone())));
        results
    }

    pub(super) fn imported(&self, key: &ImportKey) -> anyhow::Result<bool> {
        match (key.app.as_str(), &self.radarr, &self.sonarr, &self.lidarr) {
            ("radarr", Some(radarr), _, _) => radarr.imported(&key.hash),
            ("sonarr", _, Some(sonarr), _) => sonarr.imported(&key.hash),
            ("lidarr", _, _, Some(lidarr)) => lidarr.imported(&key.hash),
            (app, ..) => bail!("{app} isn't connected"),
        }
    }

    /// The counterpart of checking Radarr/Sonarr for moves: whether the download client is
    /// still moving, hash-checking or allocating any download. Those carry on inside it
    /// whether or not the Coldarr process that asked for them is still alive, and disk
    /// numbers read meanwhile are unreliable - for library tiers as much as downloads ones,
    /// when they share a disk. An error is returned as an error, never treated as idle.
    /// Without download tiering, Coldarr never asks the client to move anything, so it
    /// isn't consulted - and its being down can't hold library tiering up.
    pub(super) fn torrent_moves_in_flight(&self) -> anyhow::Result<Option<String>> {
        let Some(client) = self.downloader().filter(|_| self.downloads_enabled()) else {
            return Ok(None);
        };
        let name = client.name();
        let list = client
            .torrents()
            .with_context(|| format!("checking {name} for in-flight moves"))?;
        let busy = list.iter().filter(|t| t.state.in_flight());
        let mut busy: Vec<&str> = busy.map(|t| t.name.as_str()).collect();
        if busy.is_empty() {
            return Ok(None);
        }
        busy.sort_unstable();
        let count = busy.len();
        if count > 3 {
            busy.truncate(3);
            busy.push("...");
        }
        Ok(Some(format!(
            "{name} is still moving or checking {count} download(s) ({}) - this carries on even across Coldarr restarts. Wait for it to finish before planning or applying anything.",
            busy.join(", ")
        )))
    }

    /// Plans which ready downloads move to seed storage (see [`torrents::build_plan`]), with
    /// space downloads still in progress will claim already counted as used. Its warnings
    /// add what the inventory knows about seed storage nothing can make room on.
    ///
    /// With removal on, a download on the download drive that's done seeding is left there
    /// to be removed, rather than copied to seed storage only to be deleted.
    pub fn build_downloads_plan(&self, inventory: &DownloadsInventory) -> Plan {
        let mut leave = HashSet::new();
        if self.config.torrents.removal.effective_mode() == RemovalMode::Remove
            && let Ok(removals) = self.plan_removals(inventory)
        {
            let removals = removals.removals.into_iter().chain(removals.deferred);
            leave.extend(removals.flat_map(|r| r.hashes));
        }
        let mut plan = torrents::build_plan(&PlanInput {
            client: self.config.torrents.client.title(),
            downloads: &inventory.downloads,
            tiers: &self.config.tiers,
            usage: &inventory.reserved.apply(inventory.storage.usable_usage()),
            volume_of: &inventory.storage.volume_of(),
            unseen: &inventory.unseen,
            leave: &leave,
            files: &Disk,
        });
        plan.warnings.extend(inventory.wedged().into_iter().map(|(path, bytes)| {
            format!(
                "{path} is full of content Coldarr can't move: {:.1} GB there is downloads it leaves alone or files that aren't downloads at all, and that alone passes its max - nothing will move there until some of it is cleared or the max is raised",
                bytes as f64 / (1_u64 << 30) as f64
            )
        }));
        plan.warnings
            .extend(inventory.reserved.notes(&inventory.tiers));
        plan
    }

    /// What carries out downloads plans through the download client.
    pub fn torrent_mover(&self) -> anyhow::Result<TorrentMover> {
        Ok(TorrentMover::new(
            self.connected_downloader()?.clone(),
            &self.config.torrents.seed_label,
            Arc::new(Disk),
            self.download_log.clone(),
        ))
    }

    /// The move engine's settings for a downloads run: the same settle timing and storage
    /// re-check as a library run, but one move at a time, whichever drive it's bound for -
    /// each one confirmed finished before the next begins.
    pub fn downloads_move_options(&self) -> mover::Options {
        mover::Options {
            serial: true,
            ..self.move_options()
        }
    }

    /// Looks up the trackers of every download not yet in the tracker cache - the only thing
    /// that ever refreshes it. It returns how many downloads were looked up along with the
    /// first failure.
    pub fn scan_trackers(&self, now: Time) -> (usize, anyhow::Result<()>) {
        let scan = || -> anyhow::Result<_> {
            let client = self.connected_downloader()?;
            let list = client
                .torrents()
                .with_context(|| format!("listing {}'s downloads", client.name()))?;
            Ok(self.trackers.refresh(client.as_ref(), &list, now))
        };
        scan().unwrap_or_else(|err| (0, Err(err)))
    }

    /// Works out which downloads are done seeding and safe to remove (see
    /// [`torrents::plan_removals`]) - nothing at all when removal is off. The library guard
    /// needs every Radarr, Sonarr and Lidarr item's folder, so a failure reading any of them
    /// refuses, rather than guess.
    pub fn plan_removals(&self, inventory: &DownloadsInventory) -> anyhow::Result<RemovalPlan> {
        let removal = &self.config.torrents.removal;
        if removal.effective_mode() == RemovalMode::Off {
            return Ok(RemovalPlan::default());
        }
        let library = self.library_paths()?;
        Ok(torrents::plan_removals(
            &inventory.downloads,
            &library,
            removal.limit(),
        ))
    }

    /// What carries out removals through the download client.
    pub fn remover(&self) -> anyhow::Result<Remover> {
        Ok(Remover {
            client: self.connected_downloader()?.clone(),
            trackers: self.trackers.get(),
            seeding: self.config.torrents.seeding.clone(),
            log: self.download_log.clone(),
        })
    }

    /// The folder of every item Radarr, Sonarr and Lidarr manage, fetched at once.
    pub(super) fn library_paths(&self) -> anyhow::Result<Vec<String>> {
        type Fetch<'a> = Box<dyn Fn() -> anyhow::Result<Vec<String>> + Sync + 'a>;
        let mut sources: Vec<(&str, Fetch)> = Vec::new();
        if let Some(radarr) = &self.radarr {
            let folders = || {
                Ok(radarr
                    .link_targets()?
                    .into_values()
                    .map(|t| t.path)
                    .collect())
            };
            sources.push(("radarr", Box::new(folders)));
        }
        if let Some(sonarr) = &self.sonarr {
            let folders = || {
                Ok(sonarr
                    .link_targets()?
                    .into_values()
                    .map(|t| t.path)
                    .collect())
            };
            sources.push(("sonarr", Box::new(folders)));
        }
        if let Some(lidarr) = &self.lidarr {
            sources.push(("lidarr", Box::new(|| lidarr.artist_paths())));
        }
        let results = parallel::map(&sources, sources.len(), |(_, fetch)| fetch());
        let mut library = Vec::new();
        for ((app, _), folders) in sources.iter().zip(results) {
            library.extend(folders.with_context(|| {
                format!(
                    "reading {app}'s library, needed to be sure no download shares a folder with it"
                )
            })?);
        }
        // An item with no folder yet has nothing to protect.
        library.retain(|path| !path.is_empty());
        Ok(library)
    }
}
