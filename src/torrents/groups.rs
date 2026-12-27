//! Downloads that share files.

use std::collections::{BTreeMap, HashMap};

use super::{Download, State, cleaned};
use crate::paths;

/// Applies the cross-seed rule: downloads sharing files move together or not at
/// all. A group moves only if every member is ready, and a download whose files sit
/// inside another download's folder (or whose folder holds another's files) can't
/// be moved safely as either a group or alone - one move would pull the files out
/// from under the other.
pub(super) fn hold(downloads: &mut [Download]) {
    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, d) in downloads.iter().enumerate() {
        if d.place.is_some() && !d.group.is_empty() {
            groups.entry(d.group.clone()).or_default().push(i);
        }
    }

    // Sorted, a path's descendants follow it directly (after any sibling whose name
    // merely starts with the same characters), so comparing each key with those
    // after it, until the prefix stops matching, finds every nested pair.
    for (outer, outer_members) in &groups {
        let following = groups
            .range::<String, _>((std::ops::Bound::Excluded(outer), std::ops::Bound::Unbounded))
            .take_while(|(path, _)| path.starts_with(outer.as_str()));
        for (inner, inner_members) in following {
            if paths::inside(outer, inner).is_none() {
                continue;
            }
            let name = |members: &[usize]| downloads[members[0]].torrent.name.clone();
            let holding = format!(
                "shares files with {}, which sits inside its folder",
                name(inner_members)
            );
            let held = format!(
                "shares files with {}, whose folder holds them",
                name(outer_members)
            );
            hold_ready(downloads, outer_members, &holding);
            hold_ready(downloads, inner_members, &held);
        }
    }

    for members in groups.values() {
        let blocker = members
            .iter()
            .find(|&&i| downloads[i].state != State::Ready);
        if let Some(&blocker) = blocker {
            let blocker = &downloads[blocker];
            let reason = format!(
                "cross-seeded with {}, which is {}",
                blocker.torrent.name,
                describe(blocker)
            );
            hold_ready(downloads, members, &reason);
        }
    }
}

fn hold_ready(downloads: &mut [Download], members: &[usize], reason: &str) {
    for &i in members {
        let d = &mut downloads[i];
        if d.state == State::Ready {
            d.state = State::Held;
            d.reason = reason.to_string();
        }
    }
}

/// What state a cross-seed partner is in, for a held download's reason.
fn describe(d: &Download) -> String {
    match d.state {
        State::Ignored => format!("left alone ({})", d.reason),
        State::Waiting => "still settling".into(),
        State::Parked => "already on seed storage".into(),
        State::Active | State::Held | State::Ready => d.reason.clone(),
    }
}

/// Groups downloads whose content overlaps - the same path, or one inside another's
/// folder - in content-path order. Downloads with no content path share nothing.
pub(super) fn sharing(downloads: &[Download]) -> Vec<Vec<&Download>> {
    let mut by_path: HashMap<String, Vec<&Download>> = HashMap::new();
    for d in downloads {
        let path = cleaned(&d.torrent.content_path);
        if !path.is_empty() {
            by_path.entry(path).or_default().push(d);
        }
    }
    // Sorted with the separator lowest, everything inside a folder comes straight
    // after it - plain string order would put "Show.S01" between "Show" and
    // "Show/ep.mkv", since '.' sorts before '/'. So a path either belongs to the
    // folder that opened the current cluster, or starts the next one.
    let mut by_path: Vec<_> = by_path.into_iter().collect();
    by_path.sort_by_cached_key(|(path, _)| path.replace('/', "\0"));
    let mut clusters: Vec<Vec<&Download>> = Vec::new();
    let mut outermost: Option<String> = None;
    for (path, members) in by_path {
        let inside = outermost
            .as_ref()
            .is_some_and(|outer| paths::inside(outer, &path).is_some());
        match clusters.last_mut() {
            Some(cluster) if inside => cluster.extend(members),
            _ => {
                clusters.push(members);
                outermost = Some(path);
            }
        }
    }
    clusters
}
