//! What Coldarr needs of a media server: which titles are favorites, which item is in
//! which folder, and a way to tell it about moves. A media server is a consumer of the
//! library, never the mover.
//!
//! [`crate::jellyfin`] and [`crate::plex`] each implement [`MediaLibrary`]. What's the same
//! for both - waiting for moved items to turn up at their new paths - is here.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::bail;

use crate::config::MediaServer;
use crate::time::format_duration;
use crate::{logf, paths};

pub trait MediaLibrary: Send + Sync {
    /// Which media server this is.
    fn server(&self) -> MediaServer;

    /// The server's version - the connection test, and the cheapest call that proves the
    /// credentials work.
    fn version(&self) -> anyhow::Result<String>;

    /// The server's own ID, which a link to one of its items has to name.
    fn server_id(&self) -> anyhow::Result<String>;

    /// The folder of every movie and series marked as a favorite, for matching back to
    /// Radarr/Sonarr items by path.
    fn favorite_paths(&self) -> anyhow::Result<HashSet<String>>;

    /// Every movie and series the server knows about: its folder, as Radarr/Sonarr would
    /// know it, mapped to the server's ID for it.
    fn library_item_ids(&self) -> anyhow::Result<HashMap<String, String>>;

    /// Tells the server which folders items have just vacated and occupied. Callable one
    /// item at a time, so that its work runs alongside the rest of the moves.
    fn report_moved(&self, items: &[MovedItem]) -> anyhow::Result<()>;

    /// Waits for each moved item to appear at its new path, and does what's left to do for
    /// it then. It doesn't report the moves: the caller is expected to have done that.
    /// Fails naming every item it couldn't finish.
    fn resolve_and_refresh(&self, items: &[MovedItem]) -> anyhow::Result<()>;

    /// Starts a scan of every library - the fallback for items that couldn't be resolved.
    fn refresh_library(&self) -> anyhow::Result<()>;

    /// Starts putting back the watch state that moved items lost. Nothing by default: only
    /// Jellyfin loses it.
    fn restore_user_data(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

/// One item's relocation, in the folder paths media servers are matched on - NOT the tier
/// root the move targeted. A plan entry's destination is the tier root
/// ("/mnt/sat1/movies"), which every item in that tier shares; refreshing it would
/// target the library folder rather than the item.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MovedItem {
    pub title: String,
    pub old_path: String,
    pub new_path: String,
}

/// How long to wait for a server to find moved items at their new paths.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Patience {
    /// The wait before the second look. Later ones back off from here.
    pub interval: Duration,
    /// How long to keep looking.
    pub timeout: Duration,
}

/// Caps the backoff between polls. Each poll lists every movie and series in the
/// library, so polling on a fixed short interval for the whole timeout would put its
/// heaviest read load on a server that is, by construction, busy running the very scan
/// being waited for.
const MAX_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// How far the poll interval may back off from the configured base.
///
/// Floored at base, because backoff must only ever slow polling down. The cap is
/// there to stop a short interval from hammering a server that's mid-scan; an
/// operator who configures an interval above it is asking for even less polling
/// pressure, so folding their interval into the cap unconditionally would silently
/// poll more often than they asked for - the opposite of what the knob is for,
/// aimed at exactly the large-library setup most likely to be reaching for it.
fn backoff_ceiling(base: Duration) -> Duration {
    base.max(base.saturating_mul(8).min(MAX_POLL_INTERVAL))
}

/// Waits for each of `items` to be listed at its new path, and hands it to `found` with
/// the server's ID for it. `found` says whether that settles the item: one that doesn't
/// is looked for again. `missing` is given those still not listed after a wait, before the
/// next look.
pub(crate) fn wait_for_moved(
    library: &dyn MediaLibrary,
    patience: Patience,
    items: &[MovedItem],
    found: impl Fn(&MovedItem, &str) -> anyhow::Result<bool>,
    missing: impl Fn(&[MovedItem]),
) -> anyhow::Result<()> {
    let (app, name) = (library.server().app(), library.server().title());
    // Keyed by the item's new path rather than by title: two items can legitimately share
    // a title (a remake, or the same show tracked in two libraries), and keying by it
    // would collapse them into one - under-reporting both the count and which items were
    // actually left behind.
    let mut pending: BTreeMap<String, &MovedItem> = items
        .iter()
        .filter(|item| !item.new_path.is_empty())
        .map(|item| (paths::clean(&item.new_path), item))
        .collect();
    if pending.is_empty() {
        return Ok(());
    }

    let max_interval = backoff_ceiling(patience.interval);
    let mut failures = Vec::new();
    let deadline = Instant::now() + patience.timeout;
    let mut wait = patience.interval;
    loop {
        // The last round is the first to start once the budget is spent. That's
        // decided as a round starts, because its listings take time: a round
        // that runs past the deadline was never the last, so the last one
        // starts straight after it.
        let last = Instant::now() >= deadline;

        // One library snapshot per round, matched against every outstanding
        // item - resolving them one at a time would re-list the entire library,
        // once per item per round.
        match library.library_item_ids() {
            Err(e) => logf!("{app}: listing items to resolve moved paths failed: {e:#}"),
            Ok(ids) => pending.retain(|path, item| {
                let Some(id) = ids.get(path) else {
                    return true;
                };
                logf!("{app}: resolved {:?} at {path} to item {id}", item.title);
                match found(item, id) {
                    Ok(settled) => !settled,
                    Err(e) => {
                        failures.push(format!("{}: {e:#}", item.title));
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
                "{app}: {} item(s) not yet visible at their new path, re-checking in {}",
                pending.len(),
                format_duration(Duration::from_secs(sleep.as_secs_f64().round() as u64))
            );
            std::thread::sleep(sleep);
        }
        wait = (wait * 2).min(max_interval);
        let left: Vec<MovedItem> = pending.values().map(|item| (*item).clone()).collect();
        missing(&left);
    }

    let timeout = format_duration(patience.timeout);
    failures.extend(pending.values().map(|item| {
        let MovedItem {
            title, new_path, ..
        } = item;
        format!("{title}: no {name} item appeared at {new_path} within {timeout}")
    }));
    if failures.is_empty() {
        return Ok(());
    }
    failures.sort();
    bail!(
        "could not refresh {} item(s) in {name}: {}",
        failures.len(),
        failures.join("; ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backing_off_only_ever_slows_polling_down() {
        let secs = Duration::from_secs;
        assert_eq!(backoff_ceiling(secs(10)), MAX_POLL_INTERVAL);
        assert_eq!(backoff_ceiling(secs(5)), secs(40));
        assert_eq!(
            backoff_ceiling(Duration::from_millis(1)),
            Duration::from_millis(8)
        );
        assert_eq!(backoff_ceiling(MAX_POLL_INTERVAL), MAX_POLL_INTERVAL);
        assert_eq!(backoff_ceiling(secs(300)), secs(300));
    }
}
