//! Following up on moves: having Jellyfin find items at their new paths, with
//! their artwork intact.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};

use super::{Client, ItemNotFound};
use crate::time::format_duration;
use crate::{errors, logf, paths};

/// Caps the backoff between polls. Each poll lists every movie and series in the
/// library, once per Jellyfin user, so polling on a fixed short interval for the
/// whole timeout would put its heaviest read load on a server that is, by
/// construction, busy running the very scan being waited for.
pub(super) const MAX_RESOLVE_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// One item's relocation, in the folder paths Jellyfin matches on - NOT the tier
/// root the move targeted. A plan entry's destination is the tier root
/// ("/mnt/sat1/movies"), which every item in that tier shares; refreshing it would
/// target the library folder rather than the item.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MovedItem {
    pub title: String,
    pub old_path: String,
    pub new_path: String,
}

/// How far the poll interval may back off from the configured base.
///
/// Floored at base, because backoff must only ever slow polling down. The cap is
/// there to stop a short interval from hammering a server that's mid-scan; an
/// operator who configures an interval above it is asking for even less polling
/// pressure, so folding their interval into the cap unconditionally would silently
/// poll more often than they asked for - the opposite of what the knob is for,
/// aimed at exactly the large-library setup most likely to be reaching for it.
pub(super) fn resolve_backoff_ceiling(base: Duration) -> Duration {
    base.max(base.saturating_mul(8).min(MAX_RESOLVE_POLL_INTERVAL))
}

impl Client {
    /// Tells Jellyfin which folders items have just vacated and occupied, so it
    /// rescans those rather than walking every library root.
    ///
    /// This is deliberately callable on its own, one item at a time, and that is
    /// how a mid-run caller should use it. Jellyfin does not act on a report when
    /// it arrives: it debounces for LibraryMonitorDelay (60s by default) and only
    /// then validates the affected folder, which for a path it has never seen
    /// before means resolving up to the containing library root and re-validating
    /// the whole root. Reporting each item the moment it lands puts that work in
    /// parallel with the rest of the run - moves take minutes to hours - instead of
    /// starting it cold after the last move finishes and then waiting on it. See
    /// [`Self::resolve_and_refresh`] for the other half.
    ///
    /// Reporting the same path twice is not free. Jellyfin folds a new report into
    /// the pending refresher already covering that path and restarts its timer, so
    /// a redundant second report pushes the rescan back by another
    /// LibraryMonitorDelay - delaying the very work the first report asked for.
    /// Callers that reported an item during the run must not report it again.
    ///
    /// Errors are worth returning rather than swallowing: `resolve_and_refresh` is
    /// what ultimately establishes the item exists, so a failed report is not
    /// fatal, but it does mean this item got no head start and the caller may want
    /// to retry it later.
    pub fn report_moved(&self, items: &[MovedItem]) -> anyhow::Result<()> {
        let landed: Vec<_> = items.iter().filter(|i| !i.new_path.is_empty()).collect();
        for item in &landed {
            logf!(
                "jellyfin: reporting move {} -> {}",
                item.old_path,
                item.new_path
            );
        }
        let mut failures = Vec::new();
        for (paths, update_type, what) in [
            (
                landed
                    .iter()
                    .map(|i| i.old_path.as_str())
                    .collect::<Vec<_>>(),
                "Deleted",
                "vacated",
            ),
            (
                landed.iter().map(|i| i.new_path.as_str()).collect(),
                "Created",
                "new",
            ),
        ] {
            if let Err(e) = self.report_media_updated(paths, update_type) {
                failures.push(e.context(format!("reporting {what} paths")));
            }
        }
        errors::join(failures)
    }

    /// Waits for each moved item to reappear at its new path and then refreshes
    /// it, which is the reason a moved item keeps its artwork. It does not report
    /// any paths itself - see [`Self::report_moved`], which the caller is expected
    /// to have already done, ideally per item as each move landed.
    ///
    /// Re-resolving is not optional, and cannot be collapsed into a library scan.
    /// Jellyfin hashes an item's path into its ID, so the move necessarily produced
    /// a *different* item; any ID held from before the move now refers to something
    /// that no longer exists. And only a replacing refresh displaces artwork
    /// records still pointing at the old tier (see [`Self::refresh_item`]), which
    /// needs that new ID.
    ///
    /// Fails naming every item it could not refresh, so the caller can fall back to
    /// a whole-library scan. Items that did get refreshed stay refreshed - a
    /// partial failure is never rolled back.
    pub fn resolve_and_refresh(&self, items: &[MovedItem]) -> anyhow::Result<()> {
        // Keyed by the item's new path rather than by title: two items can
        // legitimately share a title (a remake, or the same show tracked in two
        // libraries), and keying by it would collapse them into one -
        // under-reporting both the count and which items were actually left with
        // stale artwork.
        let mut pending: BTreeMap<String, &MovedItem> = items
            .iter()
            .filter(|item| !item.new_path.is_empty())
            .map(|item| (paths::clean(&item.new_path), item))
            .collect();
        if pending.is_empty() {
            return Ok(());
        }

        let or_default = |set: Duration, default| if set.is_zero() { default } else { set };
        let interval = or_default(
            self.resolve_poll_interval,
            super::DEFAULT_RESOLVE_POLL_INTERVAL,
        );
        let timeout = or_default(self.resolve_timeout, super::DEFAULT_RESOLVE_TIMEOUT);
        let max_interval = resolve_backoff_ceiling(interval);

        let mut failures = Vec::new();
        let deadline = Instant::now() + timeout;
        let mut wait = interval;
        loop {
            // The last round is the first to start once the budget is spent. That's
            // decided as a round starts, because its listings take time: a round
            // that runs past the deadline was never the last, so the last one
            // starts straight after it.
            let last = Instant::now() >= deadline;

            // One library snapshot per round, matched against every outstanding
            // item - resolving them one at a time would re-list the entire library,
            // for every user, once per item per round.
            match self.library_item_ids() {
                Err(e) => logf!("jellyfin: listing items to resolve moved paths failed: {e:#}"),
                Ok(ids) => pending.retain(|path, item| {
                    let Some(id) = ids.get(path) else {
                        return true;
                    };
                    let title = &item.title;
                    logf!("jellyfin: resolved {title:?} at {path} to item {id}, refreshing");
                    match self.refresh_item(id) {
                        Ok(()) => false,
                        // Resolved and then vanished: the listing was stale. Leave
                        // it pending for the next round.
                        Err(e) if e.is::<ItemNotFound>() => true,
                        Err(e) => {
                            failures.push(format!("{title}: {e:#}"));
                            false
                        }
                    }
                }),
            }

            if pending.is_empty() || last {
                break;
            }

            // Clamp the sleep to what's left rather than breaking out early on a
            // backed-off interval that overshoots the deadline: a poll that still
            // fits inside the budget is always worth taking, so the last one lands
            // right at it. Clamping the sleep and not `wait` keeps that from also
            // shortening the interval every round after it.
            let sleep = wait.min(deadline.saturating_duration_since(Instant::now()));
            if !sleep.is_zero() {
                logf!(
                    "jellyfin: {} item(s) not yet visible at their new path, re-checking in {}",
                    pending.len(),
                    format_duration(Duration::from_secs(sleep.as_secs_f64().round() as u64))
                );
                std::thread::sleep(sleep);
            }
            wait = (wait * 2).min(max_interval);
        }

        let timeout = format_duration(timeout);
        failures.extend(pending.values().map(|item| {
            let MovedItem {
                title, new_path, ..
            } = item;
            format!("{title}: no Jellyfin item appeared at {new_path} within {timeout}")
        }));
        if failures.is_empty() {
            return Ok(());
        }
        failures.sort();
        bail!(anyhow!(
            "could not refresh {} item(s) in Jellyfin: {}",
            failures.len(),
            failures.join("; ")
        ))
    }
}
