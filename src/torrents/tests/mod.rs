use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::anyhow;

use super::*;
use crate::model::TierRole;
use crate::qbit;

mod carrying_out;
mod classify;
mod plan;
mod seeding;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const GB: i64 = 1 << 30;

fn now() -> Time {
    Time::parse("2026-10-11T12:00:00Z").unwrap()
}

fn downloads_tier(name: &str, role: TierRole, paths: &[&str]) -> Tier {
    Tier {
        name: name.into(),
        domain: TierDomain::Downloads,
        role,
        paths: paths.iter().map(|p| p.to_string()).collect(),
        ..Tier::default()
    }
}

/// A finished, seeding download that completed long enough ago to move.
fn settled(hash: &str, name: &str, category: &str) -> Torrent {
    Torrent {
        hash: hash.into(),
        name: name.into(),
        state: qbit::state("stalledUP"),
        category: category.into(),
        save_path: "/downloads".into(),
        content_path: format!("/downloads/{name}"),
        completed_on: now().minus(days(5)),
        progress: 1.0,
        size: 10 * GB,
        seeding_time: Some(5 * DAY),
        ..Torrent::default()
    }
}

fn tracker_hosts(hosts: &[(&str, &[&str])]) -> trackercache::Snapshot {
    let entry = |hosts: &[&str]| trackercache::Entry {
        hosts: hosts.iter().map(|h| h.to_string()).collect(),
        ..trackercache::Entry::default()
    };
    trackercache::Snapshot {
        downloads: hosts
            .iter()
            .map(|(hash, list)| (hash.to_string(), entry(list)))
            .collect(),
        ..trackercache::Snapshot::default()
    }
}

/// A disk with only what a test puts on it.
#[derive(Default)]
struct FakeFiles {
    sizes: HashMap<String, u64>,
    linked: HashSet<String>,
    exists_error: Option<String>,
    size_error: Option<String>,
}

impl FakeFiles {
    fn with(sizes: &[(&str, u64)]) -> FakeFiles {
        FakeFiles {
            sizes: sizes
                .iter()
                .map(|(path, size)| (path.to_string(), *size))
                .collect(),
            ..FakeFiles::default()
        }
    }
}

impl Files for FakeFiles {
    fn exists(&self, path: &str) -> anyhow::Result<bool> {
        match &self.exists_error {
            Some(err) => Err(anyhow!(err.clone())),
            None => Ok(self.sizes.contains_key(path)),
        }
    }

    fn size(&self, path: &str) -> anyhow::Result<u64> {
        match &self.size_error {
            Some(err) => Err(anyhow!(err.clone())),
            None => Ok(self.sizes[path]),
        }
    }

    fn has_hard_links(&self, path: &str) -> anyhow::Result<bool> {
        Ok(self.linked.contains(path))
    }
}
