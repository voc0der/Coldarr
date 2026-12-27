//! The pure due-check logic behind Coldarr's in-app task scheduler: given a
//! [`Schedule`] and the last time a task actually ran, decide whether it's due
//! now. It has no threads and does no I/O - the ticking loop and the tasks
//! themselves (running a plan, rescanning cold storage) live in
//! [`crate::webui`], which is what makes this module trivially testable with
//! fixed times instead of real waits.

use anyhow::bail;
use jiff::{ToSpan as _, ZonedDateTime, civil};
use serde::{Deserialize, Serialize};

use crate::config::{int, null_default};
use crate::model::text_enum;
use crate::time::Time;

text_enum! {
    /// How a schedule's `every` field is measured.
    Unit {
        Daily = "daily",
        Hourly = "hourly",
    }
}

impl Default for Unit {
    fn default() -> Self {
        Unit::Other(String::new())
    }
}

text_enum! {
    /// The stable, human-readable form used for weekly scheduler blackout days
    /// in coldarr.yaml.
    Weekday {
        Sunday = "sunday",
        Monday = "monday",
        Tuesday = "tuesday",
        Wednesday = "wednesday",
        Thursday = "thursday",
        Friday = "friday",
        Saturday = "saturday",
    }
}

impl From<civil::Weekday> for Weekday {
    fn from(day: civil::Weekday) -> Self {
        match day {
            civil::Weekday::Sunday => Weekday::Sunday,
            civil::Weekday::Monday => Weekday::Monday,
            civil::Weekday::Tuesday => Weekday::Tuesday,
            civil::Weekday::Wednesday => Weekday::Wednesday,
            civil::Weekday::Thursday => Weekday::Thursday,
            civil::Weekday::Friday => Weekday::Friday,
            civil::Weekday::Saturday => Weekday::Saturday,
        }
    }
}

/// One task's recurrence: run every `every` `unit`(s), and for a daily schedule,
/// at clock time `at`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Schedule {
    #[serde(deserialize_with = "null_default")]
    pub enabled: bool,
    #[serde(deserialize_with = "null_default")]
    pub unit: Unit,
    #[serde(deserialize_with = "int")]
    pub every: i64,
    /// "HH:MM", 24h local time - daily only.
    #[serde(deserialize_with = "null_default")]
    pub at: String,
}

impl Schedule {
    /// Checks that an enabled schedule is well-formed. A disabled schedule is
    /// never rejected regardless of its other fields, so turning a task off
    /// never requires first fixing unrelated fields.
    pub fn validate(&self) -> anyhow::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if matches!(self.unit, Unit::Other(_)) {
            bail!(
                "schedule: unit must be {:?} or {:?}, got {:?}",
                Unit::Daily.as_str(),
                Unit::Hourly.as_str(),
                self.unit.as_str()
            );
        }
        if self.every < 1 {
            bail!("schedule: every must be at least 1, got {}", self.every);
        }
        if self.unit == Unit::Daily && parse_hhmm(&self.at).is_none() {
            bail!("schedule: at must be in HH:MM form, got {:?}", self.at);
        }
        Ok(())
    }

    /// Whether this schedule should fire now, given the last time it actually
    /// started running ([`Time::ZERO`] means "has never run"). `last_run` is
    /// evaluated in `now`'s time zone, so an anchor read back from disk with a
    /// fixed UTC offset still lands on the calendar day it was recorded on.
    pub fn due(&self, last_run: Time, now: &ZonedDateTime) -> bool {
        if !self.enabled {
            return false;
        }
        let every = self.every.max(1);
        if self.unit == Unit::Hourly {
            return last_run.is_zero()
                || Time::from(now).since(last_run) >= jiff::SignedDuration::from_hours(every);
        }
        self.due_daily(every, last_run, now)
    }

    fn due_daily(&self, every: i64, last_run: Time, now: &ZonedDateTime) -> bool {
        if *now < self.slot_on(now) {
            return false;
        }
        if last_run.is_zero() {
            return true;
        }
        // Calendar-date arithmetic, not a 24h*every duration - a 23/25-hour DST
        // day must never shift which calendar day counts as "every days later."
        let last_date = last_run
            .timestamp()
            .to_zoned_datetime(now.time_zone().clone())
            .date();
        last_date
            .checked_add(every.min(1_000_000).days())
            .is_ok_and(|next_due| now.date() >= next_due)
    }

    /// Today's slot. Validation should already have rejected a malformed `at` at
    /// save time - midnight as its fallback only matters for a schedule
    /// persisted before validation existed, or edited by hand.
    fn slot_on(&self, now: &ZonedDateTime) -> ZonedDateTime {
        let (hour, minute) = parse_hhmm(&self.at).unwrap_or((0, 0));
        now.date()
            .at(hour, minute, 0, 0)
            .to_zoned_datetime(now.time_zone().clone())
            .unwrap_or(now.clone())
    }

    /// The due-check anchor after (re)arming this schedule at `now` without a
    /// genuine run - at process start, or when its schedule is saved - given the
    /// anchor it already has ([`Time::ZERO`] if none). Arming must never start a
    /// task, and must never change when a task next runs.
    ///
    /// So an anchor that isn't due yet is returned untouched: a restart at 03:00
    /// still runs at 06:00, and an every-2-days cycle keeps its place. Only when
    /// the schedule would fire on the spot - a slot came and went while nothing
    /// was ticking, or it has never run and today's slot has passed - is that
    /// slot treated as consumed: a daily schedule anchors to today's slot (being
    /// due means it has passed), so its next fire is the next scheduled one; an
    /// hourly schedule has no slot, so it anchors to now.
    pub fn arm(&self, anchor: Time, now: &ZonedDateTime) -> Time {
        if !self.due(anchor, now) {
            anchor
        } else if self.unit == Unit::Daily {
            Time::from(&self.slot_on(now))
        } else {
            Time::from(now)
        }
    }
}

/// Checks that a weekly omit-day list only contains known weekdays and does not
/// repeat one. An empty list means there is no weekly blackout.
pub fn validate_omit_days(days: &[Weekday]) -> anyhow::Result<()> {
    for (i, day) in days.iter().enumerate() {
        if matches!(day, Weekday::Other(_)) {
            bail!("weekly omit days: unknown weekday {:?}", day.as_str());
        }
        if days[..i].contains(day) {
            bail!("weekly omit days: weekday {:?} is repeated", day.as_str());
        }
    }
    Ok(())
}

/// Converts form values to weekdays and validates the result.
pub fn parse_omit_days(values: &[&str]) -> anyhow::Result<Vec<Weekday>> {
    let days: Vec<Weekday> = values.iter().map(|&v| Weekday::from(v)).collect();
    validate_omit_days(&days)?;
    Ok(days)
}

/// Whether automated scheduler work should be suppressed at `now`, going by the
/// same server-local calendar as daily schedules.
pub fn omitted_on(days: &[Weekday], now: &ZonedDateTime) -> bool {
    days.contains(&Weekday::from(now.weekday()))
}

fn parse_hhmm(s: &str) -> Option<(i8, i8)> {
    let (h, m) = s.split_once(':')?;
    let (h, m): (i8, i8) = (h.parse().ok()?, m.parse().ok()?);
    ((0..24).contains(&h) && (0..60).contains(&m)).then_some((h, m))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> ZonedDateTime {
        format!("{s}[America/New_York]").parse().unwrap()
    }

    fn time(s: &str) -> Time {
        Time::from(&at(s))
    }

    fn daily(every: i64, at: &str) -> Schedule {
        Schedule {
            enabled: true,
            unit: Unit::Daily,
            every,
            at: at.into(),
        }
    }

    fn hourly(every: i64) -> Schedule {
        Schedule {
            unit: Unit::Hourly,
            at: String::new(),
            ..daily(every, "")
        }
    }

    #[test]
    fn validates_only_enabled_schedules() {
        let mut broken = Schedule {
            unit: "weekly".into(),
            ..Schedule::default()
        };
        assert!(broken.validate().is_ok());
        broken.enabled = true;
        let err = |s: &Schedule| s.validate().unwrap_err().to_string();
        assert_eq!(
            err(&broken),
            r#"schedule: unit must be "daily" or "hourly", got "weekly""#
        );
        assert!(err(&daily(0, "03:00")).contains("at least 1, got 0"));
        for bad in ["", "3", "24:00", "12:60", "aa:00", "-1:00", "1:2:3"] {
            assert!(err(&daily(1, bad)).contains("HH:MM"), "{bad}");
        }
        assert!(daily(1, "03:00").validate().is_ok());
        assert!(hourly(6).validate().is_ok());
    }

    #[test]
    fn omit_days() {
        assert!(parse_omit_days(&[]).unwrap().is_empty());
        let days = parse_omit_days(&["sunday", "wednesday"]).unwrap();
        // 2026-07-05 is a Sunday.
        assert!(omitted_on(&days, &at("2026-07-05T12:00")));
        assert!(!omitted_on(&days, &at("2026-07-06T12:00")));
        assert!(
            parse_omit_days(&["someday"])
                .unwrap_err()
                .to_string()
                .contains("unknown weekday")
        );
        assert!(
            parse_omit_days(&["monday", "monday"])
                .unwrap_err()
                .to_string()
                .contains("repeated")
        );
        for (i, name) in [
            "sunday",
            "monday",
            "tuesday",
            "wednesday",
            "thursday",
            "friday",
            "saturday",
        ]
        .into_iter()
        .enumerate()
        {
            let day = at("2026-07-05T12:00")
                .checked_add((i as i64).days())
                .unwrap();
            assert!(omitted_on(&[Weekday::from(name)], &day), "{name}");
        }
    }

    #[test]
    fn a_disabled_schedule_is_never_due() {
        let s = Schedule {
            enabled: false,
            ..daily(1, "03:00")
        };
        assert!(!s.due(Time::ZERO, &at("2026-07-05T04:00")));
    }

    #[test]
    fn daily_waits_for_its_slot() {
        let s = daily(1, "03:00");
        assert!(!s.due(Time::ZERO, &at("2026-07-05T02:59")));
        assert!(s.due(Time::ZERO, &at("2026-07-05T03:00")));
        let ran = time("2026-07-04T03:00:30");
        assert!(!s.due(ran, &at("2026-07-04T23:00")));
        assert!(!s.due(ran, &at("2026-07-05T02:59")));
        assert!(s.due(ran, &at("2026-07-05T03:00")));
        // A malformed time falls back to midnight rather than never running.
        assert!(daily(1, "junk").due(ran, &at("2026-07-05T00:00")));
    }

    #[test]
    fn every_n_days_counts_calendar_days_across_dst() {
        let s = daily(2, "03:30");
        // Clocks go forward on 2026-03-08 and back on 2026-11-01.
        for (ran, early, due) in [
            ("2026-03-07T03:30", "2026-03-08T12:00", "2026-03-09T03:30"),
            ("2026-10-31T03:30", "2026-11-01T12:00", "2026-11-02T03:30"),
        ] {
            assert!(!s.due(time(ran), &at(early)));
            assert!(s.due(time(ran), &at(due)));
        }
    }

    #[test]
    fn an_anchor_is_read_on_the_local_calendar() {
        // 23:30 on the 4th in New York is already the 5th in UTC.
        let ran = Time::parse("2026-07-05T03:30:00Z").unwrap();
        assert!(daily(1, "03:00").due(ran, &at("2026-07-05T03:00")));
    }

    #[test]
    fn hourly_counts_elapsed_time() {
        let s = hourly(6);
        assert!(s.due(Time::ZERO, &at("2026-07-05T00:00")));
        let ran = time("2026-07-05T00:00");
        assert!(!s.due(ran, &at("2026-07-05T05:59:59")));
        assert!(s.due(ran, &at("2026-07-05T06:00")));
        // Nonsense every counts as 1.
        assert!(hourly(0).due(ran, &at("2026-07-05T01:00")));
    }

    #[test]
    fn arming_never_starts_or_shifts_a_task() {
        let s = daily(1, "06:00");
        let ran = time("2026-07-04T06:00");
        // Not due yet: untouched, so it still runs at 06:00.
        assert_eq!(s.arm(ran, &at("2026-07-05T03:00")), ran);
        assert_eq!(s.arm(Time::ZERO, &at("2026-07-05T03:00")), Time::ZERO);
        // The slot passed while nothing was ticking: it's consumed.
        let armed = s.arm(ran, &at("2026-07-05T09:00"));
        assert_eq!(armed, time("2026-07-05T06:00"));
        assert!(!s.due(armed, &at("2026-07-05T23:59")));
        assert!(s.due(armed, &at("2026-07-06T06:00")));

        let now = at("2026-07-05T09:00");
        assert_eq!(hourly(1).arm(Time::ZERO, &now), Time::from(&now));
        assert_eq!(
            daily(1, "junk").arm(Time::ZERO, &now),
            time("2026-07-05T00:00")
        );
    }
}
