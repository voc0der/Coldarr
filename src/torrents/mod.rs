//! Decides what Coldarr does with each download: which ones it
//! manages at all, which have settled long enough to move from the download drive
//! to seed storage, and what holds the rest back. Like [`crate::scoring`] it makes
//! decisions and touches nothing - the download client does every move - but there's no
//! score: whether a download moves is a matter of rules, not ranking.
//!
//! A download's state comes from where the client says it is - which tier its
//! save path sits under - never from its labels. The seed label is applied only
//! after a move has landed, as a courtesy to whoever looks at the client, so a
//! move that fails part way can never leave a download labeled as archived while
//! its data is still on the download drive.

mod executor;
mod files;
mod groups;
mod plan;
mod remove;
mod seeding;
#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::config::{DownloadClient, LabelAction, LabelRule, TorrentsConfig};
use crate::downloader::{Activity, Torrent};
use crate::model::{Tier, TierDomain, tiers_in};
use crate::paths;
use crate::time::{Time, days};
use crate::trackercache;

pub use crate::importcache::ImportKey;
pub use executor::TorrentMover;
pub use files::{Disk, Files};
pub use plan::{MoveEntry, Plan, PlanInput, Relabel, build_plan};
pub use remove::{HeldRemoval, Removal, RemovalPlan, Remover, plan_removals};
pub use seeding::Seeding;

/// Where a download stands in the download-tiering lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum State {
    /// Coldarr never touches it - it's outside every downloads tier, or none of
    /// its labels say to move it. Its bytes still count toward each drive's usage,
    /// which comes from the filesystem.
    Ignored,
    /// Still downloading, being moved or checked by its client, errored, or in an
    /// *arr app's queue. Never moved while so.
    Active,
    /// Finished, on the download drive, sitting out the settle time before it
    /// moves.
    Waiting,
    /// Settled, and nothing stands in the way of moving it.
    Ready,
    /// Settled, but something stands in the way of moving it - its reason says
    /// what.
    Held,
    /// On seed storage.
    Parked,
}

/// The answer to one import check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportResult {
    Imported,
    NotImported,
    /// The app couldn't be asked, and why.
    Failed(String),
}

/// Everything [`classify`] needs.
pub struct Input<'a> {
    pub torrents: &'a [Torrent],
    /// Every configured tier; only downloads tiers are used.
    pub tiers: &'a [Tier],
    pub config: &'a TorrentsConfig,
    /// Maps the upper-cased hash of every download an *arr app still has queued -
    /// still fetching, or waiting to be imported - to that app.
    pub queued: &'a HashMap<String, String>,
    /// The answer to each import check that has been run. A download that needs
    /// one that hasn't is held, and listed by [`import_checks_needed`] so the
    /// caller can run it and classify again.
    pub imports: &'a HashMap<ImportKey, ImportResult>,
    /// Which *arr apps Coldarr can ask about imports.
    pub connected: &'a HashSet<&'static str>,
    /// Which trackers each download announces to. One not in it has no known
    /// seeding requirement.
    pub trackers: &'a trackercache::Snapshot,
    /// Whether something exists at a path, as Coldarr sees the disk - which isn't
    /// necessarily how the download client does, if someone mounted a drive somewhere
    /// else.
    pub exists: &'a dyn Fn(&str) -> anyhow::Result<bool>,
    pub now: Time,
}

/// Where a download sits: the downloads tier, and the configured path its save
/// path is under.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Place {
    pub tier: Tier,
    /// Cleaned, whatever way it was configured.
    pub path: String,
}

/// Whether every app that should have imported a download has.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Imports {
    /// Only worked out where it matters: before a move or relabel, and for a
    /// download whose seeding is done.
    #[default]
    NotChecked,
    /// From the start when no app imports downloads with its labels.
    Confirmed,
    /// Not confirmed, and why.
    Missing(String),
}

/// One torrent with what Coldarr makes of it.
#[derive(Clone, Debug, PartialEq)]
pub struct Download {
    pub torrent: Torrent,
    /// `None` for a download outside every downloads tier.
    pub place: Option<Place>,
    /// Coldarr's; the client's own state is `torrent.state`.
    pub state: State,
    /// Why the download is in its state, for the Downloads page. Empty where the
    /// state says it all.
    pub reason: String,
    /// The download's content path, cleaned. Downloads sharing one are cross-seeds
    /// of the same files, and only ever move together.
    group: String,
    /// The apps that import downloads with this one's labels - each must have
    /// imported it before it moves.
    imported_by: Vec<String>,
    /// When the download will have sat finished for the settle time; zero when
    /// the client doesn't say when it finished.
    pub settled_at: Time,
    /// Marks a download already on seed storage that still has a download label
    /// rather than the seed label - left by a move whose relabel never ran
    /// (Coldarr stopped in between), or by a download that landed straight on seed
    /// storage. Set only once it's clear to relabel: the same import and Automatic
    /// Torrent Management checks a move gets.
    pub relabel: bool,
    /// Marks a download whose Automatic Torrent Management Coldarr will switch off
    /// before moving or relabeling it - only ever set when the settings allow
    /// that.
    pub disable_auto_tmm: bool,
    /// How the download stands against its trackers' seeding requirement - worked
    /// out for every finished download Coldarr manages, wherever it is.
    pub seeding: Seeding,
    pub imports: Imports,
    /// The import checks the download is waiting on.
    pending_imports: Vec<ImportKey>,
}

impl Download {
    /// The tier path the download sits under, if any.
    pub fn tier_path(&self) -> Option<&str> {
        self.place.as_ref().map(|place| place.path.as_str())
    }
}

/// Works out the state of every download, cross-seeds included: downloads sharing
/// files only ever move together, so one that's held holds back the rest. The
/// result is sorted by name.
pub fn classify(input: &Input) -> Vec<Download> {
    let tiers = tiers_in(input.tiers, &TierDomain::Downloads);
    let mut downloads: Vec<Download> = input
        .torrents
        .iter()
        .map(|torrent| classify_one(input, &tiers, torrent))
        .collect();
    groups::hold(&mut downloads);
    downloads.sort_by_cached_key(|d| (d.torrent.name.to_lowercase(), d.torrent.hash.clone()));
    downloads
}

/// Every import check a download is waiting on - once each, in a stable order.
pub fn import_checks_needed(downloads: &[Download]) -> Vec<ImportKey> {
    let needed: BTreeSet<&ImportKey> = downloads.iter().flat_map(|d| &d.pending_imports).collect();
    needed.into_iter().cloned().collect()
}

fn classify_one(input: &Input, tiers: &[Tier], torrent: &Torrent) -> Download {
    let mut d = Download {
        torrent: torrent.clone(),
        place: locate(&torrent.save_path, tiers),
        state: State::Ignored,
        reason: String::new(),
        group: cleaned(&torrent.content_path),
        imported_by: Vec::new(),
        settled_at: Time::ZERO,
        relabel: false,
        disable_auto_tmm: false,
        seeding: Seeding::default(),
        imports: Imports::default(),
        pending_imports: Vec::new(),
    };
    (d.state, d.reason) = d.judge(input);
    d
}

impl Download {
    /// The download's state and the reason for it, filling in the rest of what
    /// there is to know along the way.
    fn judge(&mut self, input: &Input) -> (State, String) {
        let config = input.config;
        let Some(Place { tier, path }) = self.place.clone() else {
            return (State::Ignored, "not in a downloads tier".into());
        };
        match match_labels(&self.torrent, config) {
            Labels::Ignore(label) => {
                let reason = format!("labeled {label:?}, which Coldarr leaves alone");
                return (State::Ignored, reason);
            }
            Labels::NoRule => {
                return (
                    State::Ignored,
                    unmapped_reason(&self.torrent, config.client),
                );
            }
            Labels::Move { imported_by } => self.imported_by = imported_by,
        }
        if let Some(reason) = active_reason(&self.torrent, config.client.title(), input.queued) {
            return (State::Active, reason);
        }

        self.seeding = Seeding::of(&self.torrent, input.trackers, &config.seeding, input.now);
        if self.seeding.met() {
            // Done seeding means a removal candidate, wherever it is - and removing
            // a download its importer hasn't imported loses it.
            self.check_imports(input);
        }

        if tier.is_cold() {
            if has_seed_label(&self.torrent, config) {
                return (State::Parked, String::new());
            }
            let reason = match self.obstacle(input) {
                Some(reason) => format!("not relabeled yet: {reason}"),
                None => {
                    self.relabel = true;
                    String::new()
                }
            };
            return (State::Parked, reason);
        }

        self.settled_at = settled_at(&self.torrent, config.settle_days, input.now);
        if self.settled_at.is_zero() {
            return (
                State::Held,
                format!("{} doesn't say when it finished", config.client.title()),
            );
        }
        if input.now < self.settled_at {
            return (State::Waiting, String::new());
        }
        if let Some(reason) = self.obstacle(input) {
            return (State::Held, reason);
        }
        let content = &self.torrent.content_path;
        match (input.exists)(content) {
            Err(err) => (State::Held, format!("checking {content}: {err:#}")),
            Ok(false) => (
                State::Held,
                format!(
                    "Coldarr can't see it at {content} - is {path} mounted into Coldarr at the same path {} uses?",
                    config.client.title()
                ),
            ),
            Ok(true) => (State::Ready, String::new()),
        }
    }

    /// Runs the checks a download must pass before Coldarr moves or relabels it,
    /// returning why it can't, if it can't. As a side effect it records the import
    /// checks still to run, and whether Automatic Torrent Management has to be
    /// switched off first.
    fn obstacle(&mut self, input: &Input) -> Option<String> {
        if self.torrent.auto_tmm {
            if !input.config.allow_disabling_auto_tmm {
                return Some("Automatic Torrent Management is on, so qBittorrent would undo the move - turn it off for this download, or let Coldarr do that under Settings > Downloads".into());
            }
            self.disable_auto_tmm = true;
        }
        self.check_imports(input);
        match &self.imports {
            Imports::Missing(reason) => Some(reason.clone()),
            _ => None,
        }
    }

    /// Works out whether the download's imports are confirmed, recording any
    /// checks still to run - once, however often it's asked.
    fn check_imports(&mut self, input: &Input) {
        if self.imports != Imports::NotChecked {
            return;
        }
        let hash = self.torrent.hash.to_uppercase();
        let mut waiting = Vec::new();
        for app in &self.imported_by {
            let name = app_name(app);
            let key = ImportKey {
                app: app.clone(),
                hash: hash.clone(),
            };
            let missing = if input.connected.contains(app.as_str()) {
                match input.imports.get(&key) {
                    None => {
                        self.pending_imports.push(key);
                        waiting.push(name);
                        continue;
                    }
                    Some(ImportResult::Imported) => continue,
                    Some(ImportResult::NotImported) => format!("{name} hasn't imported it yet"),
                    Some(ImportResult::Failed(err)) => {
                        format!("couldn't ask {name} whether it imported this download: {err}")
                    }
                }
            } else {
                format!(
                    "{name} isn't connected, so Coldarr can't confirm it imported this download"
                )
            };
            self.imports = Imports::Missing(missing);
            return;
        }
        self.imports = if waiting.is_empty() {
            Imports::Confirmed
        } else {
            Imports::Missing(format!(
                "not yet checked whether {} imported it",
                waiting.join(" and ")
            ))
        };
    }
}

/// What the label rules say about a download.
enum Labels {
    Ignore(String),
    NoRule,
    Move { imported_by: Vec<String> },
}

/// Applies the label rules to a download's labels. An ignore rule wins
/// over any move rule - "never touch" means never - and a download with no label
/// that has a rule is left alone, so a label created next month is never acted
/// on until someone says it should be. The seed label is always a move label: it's
/// the one Coldarr gives downloads on seed storage.
fn match_labels(torrent: &Torrent, config: &TorrentsConfig) -> Labels {
    let seed_rule = LabelRule {
        label: config.seed_label.clone(),
        action: LabelAction::Move,
        imported_by: String::new(),
    };
    let labels = torrent.labels();
    let rules = labels.iter().filter_map(|label| {
        let is_seed = *label == config.seed_label;
        config.rule(label).or(is_seed.then_some(&seed_rule))
    });
    let mut managed = false;
    let mut imported_by: Vec<String> = Vec::new();
    for rule in rules {
        match rule.action {
            LabelAction::Ignore => return Labels::Ignore(rule.label.clone()),
            LabelAction::Move => {
                managed = true;
                if !rule.imported_by.is_empty() && !imported_by.contains(&rule.imported_by) {
                    imported_by.push(rule.imported_by.clone());
                }
            }
            LabelAction::Other(_) => {}
        }
    }
    if managed {
        Labels::Move { imported_by }
    } else {
        Labels::NoRule
    }
}

/// Whether a download has the seed label already, where giving it one puts it.
fn has_seed_label(torrent: &Torrent, config: &TorrentsConfig) -> bool {
    match config.client {
        DownloadClient::Transmission => torrent.tags.contains(&config.seed_label),
        _ => torrent.category == config.seed_label,
    }
}

fn unmapped_reason(torrent: &Torrent, client: DownloadClient) -> String {
    let labels = torrent.labels();
    if labels.is_empty() {
        return match client {
            DownloadClient::Qbittorrent => "no category or tag".into(),
            DownloadClient::Deluge | DownloadClient::Transmission => "no label".into(),
        };
    }
    let quoted: Vec<String> = labels.iter().map(|label| format!("{label:?}")).collect();
    format!("no rule for {}", quoted.join(", "))
}

/// Why the download is busy, if it is - anything that means it must not be touched
/// right now.
fn active_reason(
    torrent: &Torrent,
    client: &str,
    queued: &HashMap<String, String>,
) -> Option<String> {
    let state = &torrent.state;
    match state.activity {
        Activity::Moving => return Some(format!("{client} is moving it")),
        Activity::Allocating => return Some(format!("{client} is allocating its files")),
        Activity::Checking => return Some(format!("{client} is checking it")),
        Activity::Errored => return Some(format!("{client} reports {state}")),
        Activity::Seeding | Activity::Other => {}
    }
    if !torrent.complete() {
        return Some(format!(
            "downloading, {:.0}% done",
            torrent.progress * 100.0
        ));
    }
    if !state.seeding() {
        // A complete download in a state this version doesn't know: leave it alone
        // rather than guess what the state means.
        return Some(format!(
            "in a state Coldarr doesn't recognize ({:?})",
            state.name
        ));
    }
    let app = queued.get(&torrent.hash.to_uppercase())?;
    Some(format!("still in {}'s queue", app_name(app)))
}

/// When the download will have been finished for `settle_days`. The client's
/// completion time is the clock that counts; failing that, time spent seeding is a
/// lower bound on time since finishing, so it errs toward waiting longer. Zero when
/// neither is known.
fn settled_at(torrent: &Torrent, settle_days: i64, now: Time) -> Time {
    let settle = days(settle_days);
    if !torrent.completed_on.is_zero() {
        return torrent.completed_on.plus(settle);
    }
    match torrent.seeding_time {
        Some(seeded) => now.minus(seeding::signed(seeded)).plus(settle),
        None => Time::ZERO,
    }
}

/// Finds the downloads tier a save path sits under, and which of its configured
/// paths. The deepest configured path wins, so a tier path nested inside another
/// tier's is still matched to its own tier.
fn locate(save_path: &str, tiers: &[Tier]) -> Option<Place> {
    if save_path.is_empty() {
        return None;
    }
    let mut best: Option<Place> = None;
    for tier in tiers {
        for path in &tier.paths {
            let path = paths::clean(path);
            let deeper = best.as_ref().is_none_or(|b| path.len() > b.path.len());
            if deeper && paths::inside(&path, save_path).is_some() {
                best = Some(Place {
                    tier: tier.clone(),
                    path,
                });
            }
        }
    }
    best
}

/// The path cleaned, or empty when there is none.
fn cleaned(path: &str) -> String {
    if path.is_empty() {
        String::new()
    } else {
        paths::clean(path)
    }
}

/// An *arr app's name as it reads in a sentence.
fn app_name(app: &str) -> &str {
    match app {
        "radarr" => "Radarr",
        "sonarr" => "Sonarr",
        "lidarr" => "Lidarr",
        _ => app,
    }
}
