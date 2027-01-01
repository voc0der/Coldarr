use std::collections::HashSet;
use std::thread;

use anyhow::{Context as _, anyhow};

use super::reservations::Reservations;
use super::{Engine, Storage};
use crate::model::{ArrApp, Tier, TierDomain, tiers_in};
use crate::paths;
use crate::planner::{self, ItemEval, Plan};
use crate::scoring;
use crate::time::Time;

/// The library and its storage, as they are now.
#[derive(Clone, Debug, Default)]
pub struct Inventory {
    pub tiers: Vec<Tier>,
    pub storage: Storage,
    pub items: Vec<ItemEval>,
    /// Non-fatal problems encountered while building the inventory that the operator
    /// should see but that shouldn't block report/plan/apply. Failure to fetch enabled
    /// favorites is deliberately fatal instead: without that snapshot, Coldarr
    /// cannot know which items must be kept on hot storage.
    pub warnings: Vec<String>,
    /// What downloads still in progress will write to each path's disk. The planner
    /// treats that space as already used.
    pub(super) reserved: Reservations,
}

impl Engine {
    /// Checks every configured path, fetches the library from every enabled *arr app,
    /// snapshots the media server's favorites, and scores each item. It performs no
    /// writes. If that snapshot fails, the entire build fails closed so no plan
    /// or apply can proceed without favorite protection.
    pub fn build_inventory(&self, now: Time) -> anyhow::Result<Inventory> {
        let storage = Storage::check(&self.config.tiers);

        // These are independent backends, so fetch from all of them at once -
        // sequentially they'd add up to that many backends' worth of network latency on
        // every plan/dashboard page load. The download client is read for the downloads still in
        // progress.
        let media = self.media_library();
        let (movies, series, favorites, downloads) = thread::scope(|s| {
            let radarr = self.radarr.as_ref();
            let movies = radarr.map(|app| s.spawn(|| app.fetch_movies()));
            let sonarr = self.sonarr.as_ref();
            let series = sonarr.map(|app| s.spawn(|| app.fetch_series()));
            let favorites = media.map(|app| s.spawn(|| app.favorite_paths()));
            let downloads = self.downloader().map(|app| s.spawn(|| app.torrents()));
            (
                movies.map(join).unwrap_or(Ok(Vec::new())),
                series.map(join).unwrap_or(Ok(Vec::new())),
                favorites.map(join).unwrap_or(Ok(HashSet::new())),
                downloads.map(join).unwrap_or(Ok(Vec::new())),
            )
        });
        let movies = movies.context("fetching movies from radarr")?;
        let series = series.context("fetching series from sonarr")?;
        let server = self.config.media_server;
        let favorites = favorites.map_err(|err| {
            anyhow!("fetching favorites from {}: {err:#}; refusing to continue because favorite protection could not be established", server.title())
        })?;

        let mut warnings = Vec::new();
        // Not fatal: a plan or apply refuses on its own when the client can't be reached
        // (see `moves_in_flight`), and the dashboard has no use for the reservations.
        let reserved = match downloads {
            Ok(downloads) => Reservations::of(&downloads, &storage),
            Err(err) => {
                warnings.push(format!(
                    "Couldn't read {}'s downloads, so space they're still due to write isn't held back: {err:#}",
                    self.config.torrents.client.title()
                ));
                Reservations::default()
            }
        };

        let cutoffs = self.cutoffs.get();
        if cutoffs.refreshed_at.is_zero() && (self.radarr.is_some() || self.sonarr.is_some()) {
            warnings.push(r#"Quality-cutoff status has never been scanned - items whose file doesn't meet its quality profile's cutoff won't be kept on hot storage for that reason yet. Enable or manually run "Scan Quality Cutoffs" under Settings > Scheduler."#.into());
        }

        let items = movies.into_iter().chain(series).map(|mut item| {
            item.favorite = favorites
                .contains(&paths::clean(&item.path))
                .then_some(server);
            item.quality_cutoff_not_met = match item.arr_app {
                ArrApp::Radarr => cutoffs.radarr_unmet_ids.contains(&item.id),
                ArrApp::Sonarr => cutoffs.sonarr_unmet_ids.contains(&item.id),
            };
            let eval = scoring::evaluate(&item, &self.config.policy, now);
            ItemEval { item, eval }
        });
        Ok(Inventory {
            tiers: self.config.tiers.clone(),
            storage,
            items: items.collect(),
            warnings,
            reserved,
        })
    }

    /// Runs the planner over an inventory. It performs no writes. Only library tiers are
    /// offered as sources and destinations - downloads tiers are the download client's - but
    /// usage still covers every path, so a library path sharing a disk with a downloads
    /// path is planned as the one capacity pool it is.
    ///
    /// Space that downloads still in progress will write is treated as already used, so
    /// the projected usage includes it.
    pub fn build_plan(&self, inventory: &Inventory, now: Time) -> Plan {
        let mut plan = planner::build(planner::Input {
            tiers: &tiers_in(&inventory.tiers, &TierDomain::Library),
            usage: &inventory.reserved.apply(inventory.storage.usable_usage()),
            volume_of: &inventory.storage.volume_of(),
            items: &inventory.items,
            history: &self.history,
            policy: &self.config.policy,
            now,
        });
        plan.warnings
            .extend(inventory.reserved.notes(&inventory.tiers));
        plan
    }
}

/// A thread's result, passing on its panic.
pub(super) fn join<T>(thread: thread::ScopedJoinHandle<'_, T>) -> T {
    thread
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}
