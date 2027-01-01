use jiff::SignedDuration;

use super::*;
use crate::config::{SeedingConfig, TrackerOverride};

fn config() -> SeedingConfig {
    let rule = |host: &str, min_seed_days| TrackerOverride {
        host: host.into(),
        min_seed_days,
    };
    SeedingConfig {
        min_seed_days: 14,
        grace_days: Some(7),
        overrides: vec![
            rule("example.org", 21),
            rule("strict.example.org", 60),
            rule("forever.example.net", 0),
        ],
    }
}

fn seeded(count: i64) -> Torrent {
    Torrent {
        hash: "h".into(),
        seeding_time: Some(DAY * count as u32),
        completed_on: now().minus(days(count)),
        ..Torrent::default()
    }
}

fn status(torrent: &Torrent, hosts: &[&str]) -> Seeding {
    Seeding::of(torrent, &tracker_hosts(&[("h", hosts)]), &config(), now())
}

#[test]
fn the_strictest_tracker_sets_the_requirement() {
    #[track_caller]
    fn check(seeded_days: i64, hosts: &[&str], required: Option<i64>, met: bool, rule: &str) {
        let got = status(&seeded(seeded_days), hosts);
        let want = Seeding::Known {
            seeded: days(seeded_days),
            required: required.map(days),
            rule: rule.into(),
        };
        assert_eq!(got, want);
        assert_eq!(got.met(), met);
    }
    check(20, &["other.net"], Some(21), false, "default: 14 days");
    check(21, &["other.net"], Some(21), true, "default: 14 days");
    check(
        28,
        &["tracker.example.org"],
        Some(28),
        true,
        "example.org: 21 days",
    );
    // The most specific override wins.
    check(
        30,
        &["a.strict.example.org"],
        Some(67),
        false,
        "strict.example.org: 60 days",
    );
    for both in [
        ["other.net", "tracker.example.org"],
        ["tracker.example.org", "other.net"],
    ] {
        check(30, &both, Some(28), true, "example.org: 21 days");
    }
    let with_forever = ["tracker.example.org", "forever.example.net"];
    check(
        999,
        &with_forever,
        None,
        false,
        "forever.example.net: forever",
    );
    // No trackers at all gets the default.
    check(30, &[], Some(21), true, "default: 14 days");
    // Only whole labels of a host match.
    check(30, &["notexample.org"], Some(21), true, "default: 14 days");
}

#[test]
fn what_is_missing_is_never_met() {
    let unscanned = trackercache::Snapshot::default();
    let got = Seeding::of(&seeded(99), &unscanned, &config(), now());
    assert_eq!(
        got,
        Seeding::Unknown("its trackers haven't been scanned yet")
    );
    assert!(!got.met());

    let unreported = Torrent {
        seeding_time: None,
        ..seeded(99)
    };
    let got = status(&unreported, &["other.net"]);
    assert_eq!(
        got,
        Seeding::Unknown("the download client doesn't report how long it has seeded")
    );
    assert!(!got.met());
}

/// Seeding time can reset, and time since finishing includes time stopped - the
/// smaller one counts.
#[test]
fn takes_the_smaller_clock() {
    #[track_caller]
    fn check(seeding_days: i64, finished_days_ago: i64, counted: i64) {
        let torrent = Torrent {
            completed_on: now().minus(days(finished_days_ago)),
            ..seeded(seeding_days)
        };
        let Seeding::Known { seeded, .. } = status(&torrent, &["other.net"]) else {
            panic!("known");
        };
        assert_eq!(seeded, days(counted));
    }
    check(2, 30, 2);
    check(30, 3, 3);
    check(1, -1, 0); // finishing in the future counts for nothing
    let unfinished = Torrent {
        completed_on: Time::ZERO,
        ..seeded(5)
    };
    let only_clock = status(&unfinished, &["other.net"]);
    assert!(matches!(only_clock, Seeding::Known { seeded, .. } if seeded == days(5)));
}

/// Nothing is ever done until someone says what done is.
#[test]
fn the_default_is_forever() {
    let trackers = tracker_hosts(&[("h", &["other.net"])]);
    let got = Seeding::of(&seeded(500), &trackers, &SeedingConfig::default(), now());
    let want = Seeding::Known {
        seeded: days(500),
        required: None,
        rule: "default: forever".into(),
    };
    assert_eq!(got, want);
    assert!(!got.met());
}

#[test]
fn an_endless_seeding_time_is_as_long_as_can_be_counted() {
    assert_eq!(
        super::super::seeding::signed(Duration::MAX),
        SignedDuration::MAX
    );
}
