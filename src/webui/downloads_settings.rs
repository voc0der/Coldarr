use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, bail, ensure};
use askama::Template;

use super::scheduler::Task;
use super::web::{Request, Response};
use super::{Nav, Outcome, Server, filters};
use crate::config::{
    DownloadClient, LabelAction, LabelRule, RemovalConfig, RemovalMode, TorrentsConfig,
    TrackerOverride, normalize_tracker_host,
};
use crate::downloader::LabelKind;
use crate::engine::Engine;
use crate::time::Time;

#[derive(Template)]
#[template(path = "settings_downloads.html")]
struct DownloadsSettings {
    nav: Nav,
    outcome: Outcome,
    config: TorrentsConfig,
    /// What the seed label can be picked from: every label of the kind it will be.
    seed_labels: Vec<String>,
    labels: Vec<Label>,
    /// Why the client's labels couldn't be read. The saved rules still show, and can still
    /// be changed.
    labels_error: Option<String>,
    /// Each override, and how many scanned downloads use its tracker right now. One that
    /// none use is kept - downloads come and go - but flagged, so it can be removed if it
    /// really is no longer wanted.
    overrides: Vec<(TrackerOverride, usize)>,
    /// To pick an override's tracker from: every one a scan has seen, and those the
    /// downloads use now.
    tracker_hosts: BTreeSet<String>,
    tracker_error: Option<String>,
    trackers_scanned: Time,
}

impl DownloadsSettings {
    /// What the client calls its labels.
    fn kinds(&self) -> &'static str {
        match self.config.client {
            DownloadClient::Qbittorrent => "categories and tags",
            DownloadClient::Deluge | DownloadClient::Transmission => "labels",
        }
    }
}

/// One of the client's labels, and the rule saved for it, if any.
struct Label {
    name: String,
    /// How the client uses it now: in qBittorrent as a "category", a "tag", or both. Empty
    /// for a saved rule whose label it no longer has. Those are kept until someone removes
    /// them: a label can go and come back, and nobody should have to set it up again.
    used_as: String,
    rule: LabelRule,
    is_seed_label: bool,
}

const IMPORTERS: [(&str, &str); 3] = [
    ("radarr", "Radarr"),
    ("sonarr", "Sonarr"),
    ("lidarr", "Lidarr"),
];

/// How the client uses each of its labels.
type Uses = BTreeMap<String, Vec<LabelKind>>;

fn read_labels(engine: &Engine) -> anyhow::Result<Uses> {
    let name = engine.config.torrents.client.title();
    let Some(client) = engine.downloader() else {
        bail!("{name} isn't connected, so only saved rules are shown.");
    };
    let labels = client
        .labels()
        .with_context(|| format!("Couldn't read {name}'s labels, so only saved rules are shown"))?;
    let mut uses = Uses::new();
    for label in labels {
        uses.entry(label.name).or_default().push(label.kind);
    }
    Ok(uses)
}

impl Server {
    pub(super) fn downloads_settings_page(&self, outcome: Outcome) -> Response {
        let config = self.config().torrents.clone();
        let engine = self.engine();

        let uses = match &engine {
            Ok(engine) => read_labels(engine).map_err(|err| format!("{err:#}")),
            Err(err) => Err(format!("{err:#}")),
        };
        let (uses, labels_error) = match uses {
            Ok(uses) => (uses, None),
            Err(err) => (Uses::new(), Some(err)),
        };
        // Every label the client has, and then every saved rule for one it doesn't. Each
        // group is in alphabetical order, so the table reads the same from one visit to the
        // next.
        let missing = config.labels.iter().map(|rule| rule.label.clone());
        let missing: BTreeSet<String> = missing.filter(|name| !uses.contains_key(name)).collect();
        let label = |name: &String| Label {
            name: name.clone(),
            used_as: uses
                .get(name)
                .map(|uses| uses.iter().map(LabelKind::to_string).collect::<Vec<_>>())
                .unwrap_or_default()
                .join(" and "),
            rule: config.rule(name).cloned().unwrap_or_default(),
            is_seed_label: *name == config.seed_label,
        };
        let labels = uses.keys().chain(&missing).map(label).collect();
        let fits_seeds = |(name, uses): (&String, &Vec<LabelKind>)| {
            (*uses != [LabelKind::Tag]).then(|| name.clone())
        };

        let mut overrides = config.seeding.overrides.clone();
        overrides.sort_by(|a, b| a.host.cmp(&b.host));
        let mut tracker_hosts: BTreeSet<String> =
            overrides.iter().map(|rule| rule.host.clone()).collect();
        let (mut trackers, mut tracker_error) = (None, None);
        if let Ok(engine) = &engine {
            let known = engine.trackers.get();
            tracker_hosts.extend(known.seen.keys().cloned());
            trackers = Some(known);
            match engine.downloader().map(|client| client.torrents()) {
                Some(Ok(torrents)) => {
                    let hosts = torrents.into_iter().map(|torrent| torrent.tracker_host);
                    tracker_hosts.extend(hosts.filter(|host| !host.is_empty()));
                }
                Some(Err(err)) => {
                    tracker_error = Some(format!(
                        "Couldn't read {}'s current trackers: {err:#}",
                        config.client.title()
                    ));
                }
                None => {}
            }
        }
        let trackers = trackers.unwrap_or_default();
        let count = |rule: TrackerOverride| {
            let downloads = trackers.downloads.values();
            let used = downloads.filter(|entry| entry.hosts.iter().any(|host| rule.covers(host)));
            let used = used.count();
            (rule, used)
        };

        Response::page(&DownloadsSettings {
            nav: self.nav(),
            outcome,
            seed_labels: uses.iter().filter_map(fits_seeds).collect(),
            labels,
            labels_error,
            overrides: overrides.into_iter().map(count).collect(),
            tracker_hosts,
            tracker_error,
            trackers_scanned: trackers.refreshed_at,
            config,
        })
    }

    /// Saves a change to the download settings, and shows the page again.
    fn save_downloads(
        &self,
        saved: &str,
        change: impl FnOnce(&mut TorrentsConfig) -> anyhow::Result<()>,
    ) -> Response {
        let outcome = self.update_config(|config| change(&mut config.torrents));
        self.downloads_settings_page(Some(outcome.map(|()| saved.to_string())))
    }

    pub(super) fn save_moving(&self, request: &Request) -> Response {
        self.save_downloads("Moving settings saved.", |config| {
            let Some(settle_days) = whole_number(request, "settle_days", 1) else {
                bail!("settle time must be a whole number of days, at least 1");
            };
            let seed_label = request.trimmed("seed_label");
            ensure!(!seed_label.is_empty(), "the seed label can't be empty");
            config.settle_days = settle_days;
            config.seed_label = seed_label;
            // The form only asks where it means anything.
            if config.client == DownloadClient::Qbittorrent {
                config.allow_disabling_auto_tmm = request.checked("allow_disabling_auto_tmm");
            }
            Ok(())
        })
    }

    /// Replaces the label rules with the table as submitted. A row left at "No rule" is
    /// dropped, and its label left alone like any other nobody has set up. Rows are
    /// numbered rather than named after their label, so that no label can be taken for one
    /// of the form's own fields.
    pub(super) fn save_labels(&self, request: &Request) -> Response {
        self.save_downloads("Label rules saved.", |config| {
            let rows =
                (0..).map_while(|row| Some((row, request.submitted(&format!("label_{row}"))?)));
            config.labels = rows
                .filter_map(|(row, label)| {
                    let action = request.field(&format!("action_{row}"));
                    if action.is_empty() || request.checked(&format!("remove_{row}")) {
                        return None;
                    }
                    let action = LabelAction::from(action.as_str());
                    let imported_by = match action {
                        LabelAction::Move => request.field(&format!("imported_by_{row}")),
                        _ => String::new(),
                    };
                    Some(LabelRule {
                        label: label.trim().to_string(),
                        action,
                        imported_by,
                    })
                })
                .collect();
            Ok(())
        })
    }

    pub(super) fn save_seeding(&self, request: &Request) -> Response {
        self.save_downloads("Seeding defaults saved.", |config| {
            let days = whole_number(request, "min_seed_days", 0);
            let grace = whole_number(request, "grace_days", 0);
            let (Some(days), Some(grace)) = (days, grace) else {
                bail!("seeding days and grace days must be whole numbers, 0 or more");
            };
            config.seeding.min_seed_days = days;
            config.seeding.grace_days = Some(grace);
            Ok(())
        })
    }

    /// Adds an override for a tracker, or changes the one it has. Whatever was typed or
    /// pasted, a whole announce URL included, is cut down to its host first, so that a
    /// passkey never ends up in coldarr.yaml.
    pub(super) fn save_tracker(&self, request: &Request) -> Response {
        let host = normalize_tracker_host(&request.field("host"));
        self.save_downloads(&format!("Override for {host} saved."), |config| {
            let days = whole_number(request, "min_seed_days", 0);
            let Some(min_seed_days) = days.filter(|_| !host.is_empty()) else {
                bail!("an override needs a tracker host and a whole number of days, 0 or more");
            };
            let overrides = &mut config.seeding.overrides;
            match overrides.iter_mut().find(|rule| rule.host == host) {
                Some(rule) => rule.min_seed_days = min_seed_days,
                None => overrides.push(TrackerOverride {
                    host: host.clone(),
                    min_seed_days,
                }),
            }
            Ok(())
        })
    }

    pub(super) fn delete_tracker(&self, request: &Request) -> Response {
        let host = request.field("host");
        self.save_downloads(&format!("Override for {host} removed."), |config| {
            config.seeding.overrides.retain(|rule| rule.host != host);
            Ok(())
        })
    }

    pub(super) fn scan_trackers(&self) -> Response {
        self.downloads_settings_page(Some(self.refresh_now(Task::ScanTrackers)))
    }

    pub(super) fn save_removal(&self, request: &Request) -> Response {
        self.save_downloads("Removal settings saved.", |config| {
            let Some(max_per_run) = whole_number(request, "max_per_run", 1) else {
                bail!("the most to remove per run must be a whole number, at least 1");
            };
            let mode = RemovalMode::from(request.field("mode").as_str());
            config.removal = RemovalConfig { mode, max_per_run };
            Ok(())
        })
    }
}

fn whole_number(request: &Request, field: &str, at_least: i64) -> Option<i64> {
    request
        .trimmed(field)
        .parse()
        .ok()
        .filter(|&number| number >= at_least)
}
