use askama::Template;

use super::scheduler::Task;
use super::tasks::{orphan_sources, take};
use super::web::{Request, Response};
use super::{Nav, Outcome, Server, filters};
use crate::diskusage::gb;
use crate::logf;
use crate::model::TierDomain;
use crate::orphans::Candidate;
use crate::time::Time;

/// What the last scan found. Opening the page never starts one.
#[derive(Template)]
#[template(path = "settings_orphans.html")]
struct OrphansPage {
    nav: Nav,
    outcome: Outcome,
    warnings: Vec<String>,
    scanned_at: Time,
    /// Each tier path that was tested: whether Coldarr could write to it, and if not, why.
    /// It shows up front which ones a delete would fail on.
    tiers: Vec<(String, bool, String)>,
    library: Vec<Candidate>,
    downloads: Vec<Candidate>,
    /// Download tiers whose orphans can be deleted, and those marked read-only.
    deletable: Vec<String>,
    read_only: Vec<String>,
}

impl OrphansPage {
    fn total(&self, orphans: &[Candidate]) -> String {
        gb(orphans.iter().map(|orphan| orphan.size_bytes).sum::<u64>())
    }
}

impl Server {
    pub(super) fn orphans_page(&self, outcome: Outcome) -> Response {
        let found = self.orphans.get();
        let mut candidates = found.candidates.clone();
        candidates.sort_by_key(|orphan| std::cmp::Reverse(orphan.size_bytes));
        let (downloads, library) = candidates.into_iter().partition(Candidate::is_downloads);

        let config = self.config();
        let tiers = config.tiers.iter();
        let (deletable, read_only) = tiers
            .filter(|tier| tier.effective_domain() == TierDomain::Downloads)
            .partition::<Vec<_>, _>(|tier| tier.allow_deletes);
        let names = |tiers: Vec<&crate::model::Tier>| -> Vec<String> {
            tiers.into_iter().map(|tier| tier.name.clone()).collect()
        };
        let writable = |(path, writable): (&String, &bool)| {
            let error = found
                .tier_write_error
                .get(path)
                .cloned()
                .unwrap_or_default();
            (path.clone(), *writable, error)
        };
        Response::page(&OrphansPage {
            nav: self.nav(),
            outcome,
            warnings: found.warnings.clone(),
            scanned_at: found.scanned_at,
            tiers: found.tier_writable.iter().map(writable).collect(),
            library,
            downloads,
            deletable: names(deletable),
            read_only: names(read_only),
        })
    }

    pub(super) fn scan_orphans(&self) -> Response {
        let scanned = self
            .refresh_now(Task::ScanOrphans)
            .map(|_| "Scan finished.".to_string());
        self.orphans_page(Some(scanned))
    }

    /// Deletes something the last scan found in a download folder - see
    /// [`crate::orphans::Store::delete_download`] for all it checks first. Never alongside a
    /// scan, which could list what was just deleted, or replace the list this goes by.
    pub(super) fn delete_orphan(&self, request: &Request) -> Response {
        let path = request.field("path");
        let delete = || {
            let Some(_scanning) = take(&self.busy.orphans) else {
                anyhow::bail!("a scan is in progress - try again once it's finished");
            };
            let engine = self.engine()?;
            let sources = orphan_sources(&engine);
            let deleted = self
                .orphans
                .delete_download(&path, &sources, &engine.config.tiers)
                .inspect_err(|err| {
                    logf!(
                        "orphans: refused to delete {path:?}: {:?}",
                        format!("{err:#}")
                    );
                })?;
            logf!(
                "orphans: deleted {:?} ({}) from tier {:?}, as asked on the Orphaned Storage page",
                deleted.path,
                gb(deleted.size_bytes),
                deleted.tier_name
            );
            Ok(format!("Deleted {}.", deleted.path))
        };
        self.orphans_page(Some(delete()))
    }
}
