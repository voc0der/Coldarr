use std::collections::BTreeMap;

use askama::Template;

use super::web::Response;
use super::{Nav, Server, filters};
use crate::diskusage::{Usage, gb};
use crate::engine::{Engine, Inventory};
use crate::model::Tier;
use crate::scoring::Decision;
use crate::time::Time;
use crate::torrents::State;

#[derive(Template)]
#[template(path = "dashboard.html")]
struct Dashboard {
    nav: Nav,
    error: Option<anyhow::Error>,
    warnings: Vec<String>,
    connected: Connected,
    items: usize,
    protected: usize,
    hot: usize,
    cold: usize,
    /// `None` unless download tiering is set up, so a library-only dashboard shows nothing
    /// of it.
    downloads: Option<DownloadCounts>,
    rows: Vec<Row>,
}

/// Which apps are connected. Lidarr and qBittorrent are optional extras for download tiers,
/// so unlike the others they're only listed once they are.
#[derive(Default)]
struct Connected {
    radarr: bool,
    sonarr: bool,
    jellyfin: bool,
    lidarr: bool,
    qbittorrent: bool,
}

/// How many of the downloads Coldarr manages are in each state.
#[derive(Default)]
pub(super) struct DownloadCounts {
    pub active: usize,
    pub waiting: usize,
    pub ready: usize,
    pub held: usize,
    pub parked: usize,
}

impl DownloadCounts {
    pub fn of(inventory: &crate::engine::DownloadsInventory) -> DownloadCounts {
        let counts = inventory.count();
        let count = |state| counts.get(&state).copied().unwrap_or(0);
        DownloadCounts {
            active: count(State::Active),
            waiting: count(State::Waiting),
            ready: count(State::Ready),
            held: count(State::Held),
            parked: count(State::Parked),
        }
    }
}

/// One tier path.
struct Row {
    tier: Tier,
    path: String,
    usage: Result<Usage, String>,
    shares_with: Vec<String>,
    /// Colors the glyph that marks tiers sharing a disk.
    link_class: &'static str,
    /// Why nothing can move here, when downloads Coldarr doesn't manage fill seed storage
    /// past its max on their own - which no amount of waiting will change.
    wedged: Option<String>,
}

/// Tiers sharing a physical disk get the same color, assigned in the order they're
/// configured - so the same config always paints the same colors. Skips the hues that mean
/// ok and danger elsewhere (green, red), so a link is never mistaken for a status.
const LINK_CLASSES: [&str; 6] = [
    "tier-link-1", // blue
    "tier-link-2", // aqua
    "tier-link-3", // yellow
    "tier-link-4", // violet
    "tier-link-5", // magenta
    "tier-link-6", // orange
];

impl Row {
    /// Whether `usage` is past the tier's hard limit, as far as the page shows it: compared
    /// to one decimal, so a tier sitting exactly at its ceiling - its designed steady state,
    /// not a fault - isn't flagged for jitter nobody can see. Hot storage's max only limits
    /// what's reclaimed onto it; runoff may already sit above it, so only full counts.
    fn over(&self, usage: &Usage) -> bool {
        let shown = |percent: f64| (percent * 10.0).round() / 10.0;
        if self.tier.is_cold() {
            shown(usage.used_percent) > shown(self.tier.max_used_percent)
        } else {
            shown(usage.used_percent) >= 100.0
        }
    }
}

impl Server {
    pub(super) fn dashboard(&self) -> Response {
        let mut page = Dashboard {
            nav: self.nav(),
            error: None,
            warnings: Vec::new(),
            connected: Connected::default(),
            items: 0,
            protected: 0,
            hot: 0,
            cold: 0,
            downloads: None,
            rows: Vec::new(),
        };
        page.error = self.engine().and_then(|engine| page.fill(&engine)).err();
        Response::page(&page)
    }
}

impl Dashboard {
    fn fill(&mut self, engine: &Engine) -> anyhow::Result<()> {
        self.connected = Connected {
            radarr: engine.radarr.is_some(),
            sonarr: engine.sonarr.is_some(),
            jellyfin: engine.jellyfin.is_some(),
            lidarr: engine.lidarr.is_some(),
            qbittorrent: engine.qbit.is_some(),
        };

        let now = Time::now();
        let inventory = engine.build_inventory(now)?;
        self.items = inventory.items.len();
        for item in &inventory.items {
            *match item.eval.decision {
                Decision::Protected => &mut self.protected,
                Decision::Hot => &mut self.hot,
                Decision::Cold => &mut self.cold,
            } += 1;
        }
        self.warnings.clone_from(&inventory.warnings);

        // Downloads are summarized from what's already known: no import checks are made just
        // to draw the dashboard. A failure is a warning, not an error, as the rest is still
        // worth showing.
        let mut wedged = BTreeMap::new();
        if engine.downloads_enabled() {
            match engine.build_downloads_inventory(now, false) {
                Ok(downloads) => {
                    self.downloads = Some(DownloadCounts::of(&downloads));
                    let paths = downloads.wedged().into_iter();
                    wedged = paths
                        .map(|(path, bytes)| (path.to_string(), bytes))
                        .collect();
                    self.warnings.extend(downloads.warnings);
                }
                Err(err) => self
                    .warnings
                    .push(format!("Couldn't read downloads: {err:#}")),
            }
        }
        self.rows = rows(&inventory, &wedged);
        Ok(())
    }
}

fn rows(inventory: &Inventory, wedged: &BTreeMap<String, u64>) -> Vec<Row> {
    let mut volumes: Vec<u64> = Vec::new();
    let mut rows = Vec::new();
    for tier in &inventory.tiers {
        let checked = tier
            .paths
            .iter()
            .filter_map(|path| Some((path, inventory.storage.get(path)?)));
        for (path, status) in checked {
            let shares_with = inventory.storage.shared_volume_paths(path);
            let mut link_class = "";
            if let Some(device) = status.device_id
                && !shares_with.is_empty()
            {
                let seen = volumes.iter().position(|&volume| volume == device);
                let index = seen.unwrap_or_else(|| {
                    volumes.push(device);
                    volumes.len() - 1
                });
                link_class = LINK_CLASSES[index % LINK_CLASSES.len()];
            }
            let explain = |&bytes: &u64| {
                format!(
                    "{} here isn't Coldarr's to move - downloads it leaves alone, or other files - and that alone fills it past its {:.1}% max, so nothing can move here until some of it is cleared or the max is raised.",
                    gb(bytes),
                    tier.effective_max_used_percent()
                )
            };
            rows.push(Row {
                tier: tier.clone(),
                path: path.clone(),
                usage: status.usage.clone(),
                shares_with: shares_with.into_iter().map(str::to_string).collect(),
                link_class,
                wedged: wedged.get(path).map(explain),
            });
        }
    }
    rows
}
