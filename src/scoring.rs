//! Coldarr's policy engine: given a media item and the configured policy, decide
//! whether it must stay put (protected), should stay on hot storage (hot), or is
//! safe to relocate to cold storage (cold), along with a human-readable trail of
//! why.

use std::fmt;

use crate::config::PolicyConfig;
use crate::model::{MediaItem, MediaType};
use crate::time::{Time, days};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Protected,
    Hot,
    Cold,
}

impl fmt::Display for Decision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(match self {
            Decision::Protected => "protected",
            Decision::Hot => "hot",
            Decision::Cold => "cold",
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Evaluation {
    pub decision: Decision,
    /// Only meaningful for cold items: higher means colder (safer/better to move
    /// first). It has no fixed unit - it's a relative ranking, not a percentage.
    pub score: f64,
    pub reasons: Vec<String>,
}

impl Evaluation {
    fn because(decision: Decision, reason: impl Into<String>) -> Evaluation {
        Evaluation {
            decision,
            score: 0.0,
            reasons: vec![reason.into()],
        }
    }

    pub fn first_reason(&self) -> &str {
        first_reason(&self.reasons)
    }
}

/// The leading reason, which is the one worth showing where there's room for
/// only one.
pub fn first_reason(reasons: &[String]) -> &str {
    reasons.first().map_or("", String::as_str)
}

const DAY_HOURS: f64 = 24.0;

const SCORE_ENDED: f64 = 30.0;
const SCORE_COLD_OK_TAG: f64 = 60.0;
const SCORE_LOW_PRIORITY: f64 = 15.0;
const SCORE_UNMONITORED: f64 = 10.0;
const MAX_AGE_SCORE: f64 = 30.0;
const AGE_SCORE_PER_MONTH: f64 = 5.0;
const MAX_AIRED_SCORE: f64 = 40.0;
const AIRED_SCORE_PER_WEEK: f64 = 4.0;
const MAX_SIZE_SCORE: f64 = 20.0;
const SIZE_SCORE_PER_10_GB: f64 = 2.0;

/// Scores a single item against policy. `now` is passed in explicitly so scoring
/// is deterministic and testable.
pub fn evaluate(item: &MediaItem, policy: &PolicyConfig, now: Time) -> Evaluation {
    use Decision::{Cold, Hot, Protected};

    if has_any_tag(&item.tags, &policy.never_move_tags) {
        return Evaluation::because(Protected, "tagged never-move");
    }
    if has_any_tag(&item.tags, &policy.protected_tags) {
        return Evaluation::because(Protected, "tagged protected/keep-hot");
    }
    if item.in_active_queue {
        return Evaluation::because(Protected, "active download/import in progress");
    }
    // A Favorite is an explicit "this belongs on fast storage" from a user, so it
    // is hot rather than protected: hot already keeps it out of the hot->cold
    // candidate set (which requires exactly cold), and it also lets the planner
    // pull the item back if it is currently on cold - a Favorite marked after
    // Coldarr already demoted the title. It sits below the absolute states above
    // on purpose: a Favorite mid-import or tagged never-move must still not be
    // touched at all.
    if let Some(server) = item.favorite {
        return Evaluation::because(Hot, server.favorite());
    }
    if item.upcoming {
        return Evaluation::because(Hot, "upcoming - not yet released/premiered");
    }
    if item.monitored && item.quality_cutoff_not_met {
        return Evaluation::because(
            Hot,
            "quality cutoff not met - expect this file to be replaced with an upgrade",
        );
    }
    if item.monitored && !item.has_file {
        return Evaluation::because(
            Hot,
            "monitored but no file yet - nothing downloaded to judge coldness of",
        );
    }

    let age = now.since(item.added);
    if age < days(policy.hot_grace_days) {
        return Evaluation::because(
            Hot,
            format!(
                "added within the last {} days (grace period)",
                policy.hot_grace_days
            ),
        );
    }

    let is_tv = item.media_type == MediaType::Tv;
    if is_tv && !item.ended && policy.protect_continuing_series {
        return Evaluation::because(Hot, "series is continuing/currently airing");
    }

    let mut score = 0.0;
    let mut reasons = Vec::new();

    if has_any_tag(&item.tags, &policy.cold_ok_tags) {
        score += SCORE_COLD_OK_TAG;
        reasons.push("tagged cold-ok".to_string());
    }
    if is_tv && item.ended {
        score += SCORE_ENDED;
        reasons.push("series has ended".to_string());
    }
    if let Some(last_aired) = item.last_aired {
        let weeks = hours(now.since(last_aired)) / (DAY_HOURS * 7.0);
        if weeks > 0.0 {
            score += (weeks * AIRED_SCORE_PER_WEEK).min(MAX_AIRED_SCORE);
            reasons.push(format!("last aired {weeks:.0} weeks ago"));
        }
    }

    let age_months = hours(age) / (DAY_HOURS * 30.0);
    score += (age_months * AGE_SCORE_PER_MONTH).min(MAX_AGE_SCORE);
    reasons.push(format!("added {age_months:.1} months ago"));

    let size_gb = item.size_bytes as f64 / f64::from(1 << 30);
    score += (size_gb / 10.0 * SIZE_SCORE_PER_10_GB).min(MAX_SIZE_SCORE);
    if size_gb >= 1.0 {
        reasons.push(format!("{size_gb:.1} GB on disk"));
    }

    if policy
        .low_priority_quality_profiles
        .contains(&item.quality_profile_name)
    {
        score += SCORE_LOW_PRIORITY;
        reasons.push(format!(
            "low-priority quality profile {:?}",
            item.quality_profile_name
        ));
    }

    // A monitored-but-missing item never reaches this far - it's returned hot
    // above - so by this point a missing file can only coincide with being
    // unmonitored anyway; this is really just the unmonitored bonus.
    if !item.monitored {
        score += SCORE_UNMONITORED;
        reasons.push("unmonitored".to_string());
    }

    let decision = if score >= policy.cold_score_threshold {
        Cold
    } else {
        reasons.push(format!(
            "score {score:.1} below cold threshold {:.1}",
            policy.cold_score_threshold
        ));
        Hot
    };
    Evaluation {
        decision,
        score,
        reasons,
    }
}

fn hours(d: jiff::SignedDuration) -> f64 {
    d.as_secs_f64() / 3600.0
}

fn has_any_tag(item_tags: &[String], watch_tags: &[String]) -> bool {
    item_tags.iter().any(|t| watch_tags.contains(t))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MediaServer;

    const GB: i64 = 1 << 30;

    fn policy() -> PolicyConfig {
        PolicyConfig {
            cooldown_days: 30,
            hot_grace_days: 14,
            protected_tags: vec!["keep-hot".into()],
            cold_ok_tags: vec!["cold-ok".into()],
            never_move_tags: vec!["never-move".into()],
            protect_continuing_series: true,
            low_priority_quality_profiles: vec!["SD".into()],
            cold_score_threshold: 40.0,
            ..PolicyConfig::default()
        }
    }

    fn now() -> Time {
        Time::parse("2026-07-05T12:00:00Z").unwrap()
    }

    /// Old, big, tagged cold-ok and on disk: cold unless something says not.
    fn obvious(media_type: MediaType) -> MediaItem {
        MediaItem {
            media_type,
            added: now().minus(days(5 * 365)),
            tags: vec!["cold-ok".into()],
            size_bytes: 500 * GB,
            monitored: true,
            has_file: true,
            ended: true,
            ..MediaItem::default()
        }
    }

    fn decide(item: &MediaItem) -> Decision {
        evaluate(item, &policy(), now()).decision
    }

    #[test]
    fn absolute_protections_outrank_everything_even_a_favorite() {
        type Edit = fn(&mut MediaItem);
        let edits: [Edit; 3] = [
            |i| i.tags.push("never-move".into()),
            |i| i.tags.push("keep-hot".into()),
            |i| i.in_active_queue = true,
        ];
        for edit in edits {
            for favorite in [None, Some(MediaServer::Plex)] {
                let mut item = obvious(MediaType::Movie);
                item.favorite = favorite;
                edit(&mut item);
                assert_eq!(decide(&item), Decision::Protected);
            }
        }
    }

    /// Hot (not protected) is what makes the planner willing to pull an item back
    /// off cold, while still keeping it out of the hot->cold candidates.
    #[test]
    fn grow_risks_and_favorites_are_hot() {
        type Edit = fn(&mut MediaItem);
        let edits: [(Edit, &str); 6] = [
            (
                |i| i.favorite = Some(MediaServer::Jellyfin),
                "marked Favorite in Jellyfin",
            ),
            (
                |i| i.favorite = Some(MediaServer::Plex),
                "in Plex's Favorites collection",
            ),
            (|i| i.upcoming = true, "upcoming"),
            (|i| i.quality_cutoff_not_met = true, "quality cutoff"),
            (|i| i.has_file = false, "no file yet"),
            (
                |i| i.added = now().minus(days(1)),
                "within the last 14 days",
            ),
        ];
        for media_type in [MediaType::Movie, MediaType::Tv] {
            assert_eq!(decide(&obvious(media_type.clone())), Decision::Cold);
            for (edit, why) in edits {
                let mut item = obvious(media_type.clone());
                edit(&mut item);
                let eval = evaluate(&item, &policy(), now());
                assert_eq!(eval.decision, Decision::Hot, "{why}");
                assert!(eval.first_reason().contains(why), "{:?}", eval.reasons);
            }
        }
    }

    #[test]
    fn an_unmonitored_item_is_never_searched_for() {
        let mut item = obvious(MediaType::Movie);
        item.monitored = false;
        item.quality_cutoff_not_met = true;
        assert_eq!(decide(&item), Decision::Cold);
        item.has_file = false;
        assert_eq!(decide(&item), Decision::Cold);
    }

    #[test]
    fn a_continuing_series_stays_hot_only_if_policy_says_so() {
        let mut item = obvious(MediaType::Tv);
        item.ended = false;
        assert_eq!(decide(&item), Decision::Hot);
        let relaxed = PolicyConfig {
            protect_continuing_series: false,
            ..policy()
        };
        assert_eq!(evaluate(&item, &relaxed, now()).decision, Decision::Cold);
    }

    #[test]
    fn an_old_ended_series_goes_cold_and_says_why() {
        let item = MediaItem {
            tags: vec![],
            size_bytes: 300 * GB,
            added: now().minus(days(900)),
            last_aired: Some(now().minus(days(70))),
            ..obvious(MediaType::Tv)
        };
        let eval = evaluate(&item, &policy(), now());
        assert_eq!(eval.decision, Decision::Cold);
        assert_eq!(
            eval.reasons,
            [
                "series has ended",
                "last aired 10 weeks ago",
                "added 30.0 months ago",
                "300.0 GB on disk"
            ]
        );
        // 30 ended + 40 aired (capped) + 30 age (capped) + 20 size (capped).
        assert_eq!(eval.score, 120.0);
    }

    #[test]
    fn an_unremarkable_recent_movie_stays_hot() {
        let item = MediaItem {
            tags: vec![],
            size_bytes: 2 * GB,
            added: now().minus(days(30)),
            last_aired: Some(now().plus(days(30))),
            ..obvious(MediaType::Movie)
        };
        let eval = evaluate(&item, &policy(), now());
        assert_eq!(eval.decision, Decision::Hot);
        assert_eq!(
            eval.reasons.last().unwrap(),
            "score 5.4 below cold threshold 40.0"
        );

        let low = MediaItem {
            quality_profile_name: "SD".into(),
            monitored: false,
            ..item
        };
        let low = evaluate(&low, &policy(), now());
        assert_eq!(low.score, eval.score + 25.0);
        assert!(
            low.reasons
                .contains(&"low-priority quality profile \"SD\"".to_string())
        );
        assert!(low.reasons.contains(&"unmonitored".to_string()));
    }

    #[test]
    fn decisions_and_missing_reasons_print() {
        assert_eq!(
            format!(
                "{} {} {}",
                Decision::Protected,
                Decision::Hot,
                Decision::Cold
            ),
            "protected hot cold"
        );
        assert_eq!(first_reason(&[]), "");
    }
}
