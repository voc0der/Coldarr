//! Removing downloads that are done seeding, from the Downloads page or on a schedule.

use anyhow::anyhow;

use super::Server;
use super::downloads::not_set_up;
use super::scheduler::Task;
use super::tasks::{Halt, bold, take};
use super::web::{Request, Response};
use crate::config::RemovalMode;
use crate::diskusage::gb;
use crate::engine::Engine;
use crate::logf;
use crate::notify::{Level, Notifier};
use crate::time::Time;
use crate::torrents::Removal;

/// What a click on "Remove these now" did, kept for the page it's sent on to.
#[derive(Default)]
pub struct RemovalResult {
    pub removed: Option<String>,
    pub error: Option<String>,
}

/// What a plan removes, as "Remove these now" sends it back: each removal's downloads, and
/// whether their files go too, in an order that doesn't depend on the plan's. The page shows
/// exactly this, so this is what a click confirms.
pub(super) fn removal_list(removals: &[Removal]) -> String {
    let describe = |removal: &Removal| {
        let mut hashes = removal.hashes.clone();
        hashes.sort();
        let files = if removal.kept_for.is_some() {
            "keep"
        } else {
            "delete"
        };
        format!("{}:{files}", hashes.join(","))
    };
    let mut list: Vec<String> = removals.iter().map(describe).collect();
    list.sort();
    list.join(" ")
}

/// What one run of removals did.
#[derive(Default)]
struct Removed {
    removed: Vec<Removal>,
    failed: Vec<String>,
    deferred: usize,
}

/// How much space removals free: nothing, where the files stay for another download.
fn freed<'a>(removals: impl IntoIterator<Item = &'a Removal>) -> String {
    let deleted = removals
        .into_iter()
        .filter(|removal| removal.kept_for.is_none());
    gb(deleted.map(|removal| removal.size_bytes).sum::<i64>())
}

/// Why nothing was removed.
struct Refusal {
    error: anyhow::Error,
    /// Another apply is in the way: for a scheduled task that's a reason to try again next
    /// tick, not a failure.
    busy: bool,
}

impl From<anyhow::Error> for Refusal {
    fn from(error: anyhow::Error) -> Refusal {
        Refusal { error, busy: false }
    }
}

impl Server {
    /// Removes every download that's done seeding and safe to remove (see
    /// [`crate::torrents::plan_removals`]). It passes the same checks as an apply and takes
    /// the same lock: removing frees space that a plan may be counting on, so it never runs
    /// alongside one, nor while anything is still moving or a drive is missing.
    ///
    /// `confirmed`, from a click, is the list its page showed. If the plan made now differs
    /// from that at all, nothing is removed: it isn't what was confirmed.
    fn remove_finished_seeds(
        &self,
        engine: &Engine,
        now: Time,
        confirmed: Option<&str>,
    ) -> Result<Removed, Refusal> {
        if engine.config.torrents.removal.effective_mode() != RemovalMode::Remove {
            return Err(anyhow!("removal isn't set to remove - see Settings > Downloads").into());
        }
        if !engine.downloads_enabled() {
            return Err(not_set_up(engine).into());
        }
        if self.applying() {
            let error = anyhow!("an apply is running, and removals wait until it's finished");
            return Err(Refusal { error, busy: true });
        }
        if let Some(busy) = engine.moves_in_flight()? {
            return Err(anyhow!("refusing to remove anything: {busy}").into());
        }
        engine.check_storage()?;
        let _lock = self
            .lock_moves()
            .map_err(|error| Refusal { error, busy: true })?;

        let inventory = engine.build_downloads_inventory(now, true)?;
        let plan = engine.plan_removals(&inventory)?;
        if confirmed.is_some_and(|confirmed| removal_list(&plan.removals) != confirmed) {
            let changed = "refusing to remove anything: the list has changed since the page was loaded - check it again";
            return Err(anyhow!(changed).into());
        }
        let remover = engine.remover()?;
        let mut outcome = Removed {
            deferred: plan
                .deferred
                .iter()
                .map(|removal| removal.hashes.len())
                .sum(),
            ..Removed::default()
        };
        for removal in plan.removals {
            if let Err(err) = remover.remove(&removal, now) {
                logf!("webui: removing {}: {err:#}", removal.name);
                outcome.failed.push(format!("{err:#}"));
                continue;
            }
            let files = match &removal.kept_for {
                Some(other) => format!("files kept for {other}"),
                None => "with its files".to_string(),
            };
            logf!(
                "webui: removed {} from {} ({files}), done seeding after {}",
                removal.name,
                engine.config.torrents.client.title(),
                removal.seeded_days()
            );
            outcome.removed.push(removal);
        }
        Ok(outcome)
    }

    /// Removes the list the page showed, and nothing else. It sends the browser on to the
    /// page rather than answering with it, as reloading an answer would submit it again.
    pub(super) fn remove_downloads(&self, request: &Request) -> Response {
        // A list that's missing - from a page that didn't have it yet, or a made-up request -
        // reads as empty, which only an empty plan matches.
        let confirmed = request.field("removals");
        let removed = self.engine().map_err(Refusal::from).and_then(|engine| {
            let removed = self.remove_finished_seeds(&engine, Time::now(), Some(&confirmed))?;
            Ok((removed, engine.config.torrents.removal.limit()))
        });
        let mut result = RemovalResult::default();
        match removed {
            Err(refusal) => result.error = Some(format!("{:#}", refusal.error)),
            Ok((outcome, limit)) => {
                let mut removed = format!(
                    "Removed {} download(s), freeing {}.",
                    outcome.removed.len(),
                    freed(&outcome.removed)
                );
                if outcome.deferred > 0 {
                    removed += &format!(
                        " One run removes at most {limit}, so {} more done seeding wait for the next run.",
                        outcome.deferred
                    );
                }
                result.removed = Some(removed);
                if !outcome.failed.is_empty() {
                    let count = outcome.failed.len();
                    let failed = outcome.failed.join("; ");
                    result.error = Some(format!("{count} couldn't be removed: {failed}"));
                }
                if !outcome.removed.is_empty() {
                    announce(&self.notifier(), "Finished seeds removed", &outcome);
                }
            }
        }
        self.runs.lock().unwrap().removal = Some(result);
        Response::see_other("/downloads")
    }

    /// Refreshes the trackers, then reports or removes what's done seeding, whichever the
    /// removal mode says.
    pub(super) fn expire_seeds(&self, n: &Notifier, now: Time) -> Result<(), Halt> {
        const FAILED: &str = "Removing finished seeds failed";
        let engine = self.idle_engine(FAILED)?;
        let mode = engine.config.torrents.removal.effective_mode();
        if mode == RemovalMode::Off {
            n.summary(
                "Finished seeds: removal is off",
                "Nothing was checked - turn removal on, or report-only, under Settings > Downloads.",
                Level::Info,
            );
            return Ok(());
        }
        if !engine.downloads_enabled() {
            return Err(Halt::Failed(FAILED, not_set_up(&engine)));
        }

        // Trackers decide what's done. As with the plan's cutoffs, if they're being scanned
        // already or can't be, what's already known will do.
        if let Some(_scanning) = take(&self.busy.trackers) {
            match self.refresh(Task::ScanTrackers, &engine, now) {
                Ok(_) => self.record_ran(Task::ScanTrackers, now),
                Err(err) => logf!(
                    "scheduler: expire-seeds: tracker scan failed, going on with what's known: {err:#}"
                ),
            }
        }

        if mode == RemovalMode::Report {
            return report(&engine, n, now)
                .map_err(|err| Halt::Failed("Checking finished seeds failed", err));
        }
        self.wait_for_moves(&engine)?;
        let outcome = self
            .remove_finished_seeds(&engine, now, None)
            .map_err(|refusal| {
                if refusal.busy {
                    Halt::Retry(format!("{:#}", refusal.error))
                } else {
                    Halt::Failed(FAILED, refusal.error)
                }
            })?;
        announce(n, "Scheduled removal of finished seeds", &outcome);
        Ok(())
    }
}

/// Sends the summary every run of removals does, verbose or not: a download being removed is
/// never something to find out about later.
fn announce(n: &Notifier, title: &str, outcome: &Removed) {
    let mut body = format!(
        "removed {} download(s), freeing {}, failed {}",
        bold(n, outcome.removed.len()),
        n.bold(&freed(&outcome.removed)),
        bold(n, outcome.failed.len())
    );
    if !outcome.removed.is_empty() {
        body += &format!(": {}", names(n, &outcome.removed));
    }
    if outcome.deferred > 0 {
        body += &format!(
            " - {} more wait for the next run (per-run cap)",
            outcome.deferred
        );
    }
    let level = if outcome.failed.is_empty() {
        Level::Success
    } else {
        Level::Warning
    };
    n.summary(title, &body, level);
    for failed in &outcome.failed {
        n.item(
            "Failed to remove a download",
            &n.code(failed),
            Level::Failure,
        );
    }
}

fn names(n: &Notifier, removals: &[Removal]) -> String {
    let names: Vec<String> = removals
        .iter()
        .map(|removal| n.code(&removal.name))
        .collect();
    n.join_lines(&names)
}

/// Sends what would be removed, and removes nothing.
fn report(engine: &Engine, n: &Notifier, now: Time) -> anyhow::Result<()> {
    let inventory = engine.build_downloads_inventory(now, true)?;
    let plan = engine.plan_removals(&inventory)?;
    let removals = [plan.removals, plan.deferred].concat();
    let mut body = format!(
        "{} download(s) would be removed, freeing {} - report only, nothing was removed",
        bold(n, removals.len()),
        n.bold(&freed(&removals))
    );
    if !removals.is_empty() {
        body += &format!(": {}", names(n, &removals));
    }
    n.summary("Finished seeds (report only)", &body, Level::Info);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_is_the_same_whatever_its_order() {
        let removal = |hashes: &[&str], kept_for: Option<&str>| Removal {
            hashes: hashes.iter().map(|hash| hash.to_string()).collect(),
            kept_for: kept_for.map(str::to_string),
            ..Removal::default()
        };
        let (a, b) = (removal(&["b", "a"], None), removal(&["c"], Some("Other")));
        assert_eq!(removal_list(&[b.clone(), a.clone()]), "a,b:delete c:keep");
        assert_eq!(removal_list(&[a, b]), "a,b:delete c:keep");
        // Whether the files go is part of what's confirmed.
        assert_eq!(removal_list(&[removal(&["c"], None)]), "c:delete");
        assert_eq!(removal_list(&[]), "");
    }
}
