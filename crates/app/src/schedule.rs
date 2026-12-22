// SPDX-License-Identifier: GPL-3.0-or-later
//! When a job runs by itself. The app checks this while it is running (it
//! should open at login): a run missed while the Mac slept or was off, or
//! while iBindle was not running, starts as soon as it can. iBindle does not
//! wake the Mac up.

// Off macOS only the tests use this module.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use crate::i18n::t;
use ibindle_core::jiff::{Timestamp, ToSpan, Zoned, civil::Time, tz::TimeZone};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "every", rename_all = "snake_case")]
pub enum Schedule {
    /// Only when started by hand.
    #[default]
    Manual,
    /// Every day at this time (minutes after midnight, local time).
    Daily { minutes: u16 },
    /// Every so many hours after the previous run finished.
    Hours { hours: u16 },
}

/// Intervals offered for `Hours`.
pub const HOUR_CHOICES: [u16; 7] = [1, 2, 3, 4, 6, 8, 12];
/// Times offered for `Daily`: every half hour.
pub const DAILY_STEP_MIN: u16 = 30;

impl Schedule {
    /// "каждый день в 03:00", "каждые 6 ч", "только вручную".
    pub fn text(&self) -> String {
        match *self {
            Schedule::Manual => t("только вручную").into(),
            Schedule::Daily { minutes } => crate::tr!("каждый день в {}", hhmm(minutes)),
            Schedule::Hours { hours } => crate::tr!("каждые {} ч", hours),
        }
    }

    /// The latest scheduled time that has come and was not followed by a run:
    /// the job should start now. `since`: when the schedule was set; `last`:
    /// when the job last finished.
    ///
    /// The time also identifies the run. If the job does not start (taken out
    /// of the queue, disk not connected), it is due again at the next
    /// scheduled time, not never.
    pub fn due(
        &self,
        since: i64,
        last: Option<i64>,
        now: Timestamp,
        tz: &TimeZone,
    ) -> Option<Timestamp> {
        let first = self.after(
            Timestamp::from_second(since.max(last.unwrap_or(0))).ok()?,
            tz,
        )?;
        if first > now {
            return None;
        }
        match *self {
            Schedule::Manual => None,
            Schedule::Hours { hours } => {
                let step = i64::from(hours.max(1)) * 3600;
                let passed = (now.as_second() - first.as_second()) / step;
                Timestamp::from_second(first.as_second() + passed * step).ok()
            }
            Schedule::Daily { .. } => {
                let mut at = first;
                let recent = now.checked_sub(49.hours()).ok()?;
                if recent > first {
                    at = self.after(recent, tz)?;
                }
                while let Some(next) = self.after(at, tz)
                    && next <= now
                {
                    at = next;
                }
                Some(at)
            }
        }
    }

    /// The next scheduled time from `now` on, for display.
    pub fn next_run(
        &self,
        since: i64,
        last: Option<i64>,
        now: Timestamp,
        tz: &TimeZone,
    ) -> Option<Timestamp> {
        match self.due(since, last, now, tz) {
            Some(at) => match *self {
                Schedule::Hours { hours } => at.checked_add(i64::from(hours.max(1)).hours()).ok(),
                _ => self.after(now, tz),
            },
            None => self.after(
                Timestamp::from_second(since.max(last.unwrap_or(0))).ok()?,
                tz,
            ),
        }
    }

    /// The first scheduled time after `base`.
    fn after(&self, base: Timestamp, tz: &TimeZone) -> Option<Timestamp> {
        match *self {
            Schedule::Manual => None,
            Schedule::Hours { hours } => base.checked_add((hours.max(1) as i64).hours()).ok(),
            Schedule::Daily { minutes } => {
                let at =
                    Time::new((minutes / 60).min(23) as i8, (minutes % 60) as i8, 0, 0).ok()?;
                let b: Zoned = base.to_zoned(tz.clone());
                let today = b.date().to_datetime(at).to_zoned(tz.clone()).ok()?;
                let next = if today.timestamp() > base {
                    today
                } else {
                    b.date()
                        .tomorrow()
                        .ok()?
                        .to_datetime(at)
                        .to_zoned(tz.clone())
                        .ok()?
                };
                Some(next.timestamp())
            }
        }
    }
}

pub fn hhmm(minutes: u16) -> String {
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

/// "сегодня в 03:00", "завтра в 03:00", "24.12 в 03:00".
pub fn when_future(ts: Timestamp, tz: &TimeZone) -> String {
    let z = ts.to_zoned(tz.clone());
    let now = Timestamp::now().to_zoned(tz.clone());
    let hm = z.strftime("%H:%M").to_string();
    match (z.date() - now.date()).get_days() {
        ..=0 => crate::tr!("сегодня в {}", hm),
        1 => crate::tr!("завтра в {}", hm),
        _ => crate::tr!(
            "{} в {}",
            z.strftime(crate::i18n::day_format()).to_string(),
            hm
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> i64 {
        // Local time in UTC for the test.
        format!("{s}Z").parse::<Timestamp>().unwrap().as_second()
    }

    #[test]
    fn daily_runs_at_the_next_time_after_the_last_run() {
        let tz = TimeZone::UTC;
        let s = Schedule::Daily { minutes: 3 * 60 };
        let at = |t: &str| Timestamp::from_second(ts(t)).unwrap();
        // Set up in the afternoon: first run tomorrow at 03:00, not right away.
        let since = ts("2026-12-21T15:00:00");
        assert_eq!(s.due(since, None, at("2026-12-21T16:00:00"), &tz), None);
        assert_eq!(
            s.next_run(since, None, at("2026-12-21T16:00:00"), &tz),
            Some(at("2026-12-22T03:00:00"))
        );
        assert_eq!(
            s.due(since, None, at("2026-12-22T03:00:10"), &tz),
            Some(at("2026-12-22T03:00:00"))
        );
        // Ran (and finished) at 03:40: next one the day after.
        let last = Some(ts("2026-12-22T03:40:00"));
        assert_eq!(s.due(since, last, at("2026-12-22T09:00:00"), &tz), None);
        assert_eq!(
            s.next_run(since, last, at("2026-12-22T09:00:00"), &tz),
            Some(at("2026-12-23T03:00:00"))
        );
    }

    #[test]
    fn a_run_that_did_not_happen_is_due_again_the_next_day() {
        let tz = TimeZone::UTC;
        let s = Schedule::Daily { minutes: 3 * 60 };
        let at = |t: &str| Timestamp::from_second(ts(t)).unwrap();
        let since = ts("2026-12-01T15:00:00");
        for day in ["05", "06", "20"] {
            assert_eq!(
                s.due(since, None, at(&format!("2026-12-{day}T04:00:00")), &tz),
                Some(at(&format!("2026-12-{day}T03:00:00")))
            );
        }
        // While it is due, the next time shown is the following one.
        assert_eq!(
            s.next_run(since, None, at("2026-12-06T04:00:00"), &tz),
            Some(at("2026-12-07T03:00:00"))
        );
    }

    #[test]
    fn hours_count_from_the_last_run() {
        let tz = TimeZone::UTC;
        let s = Schedule::Hours { hours: 6 };
        let at = |t: &str| Timestamp::from_second(ts(t)).unwrap();
        let since = ts("2026-12-21T10:00:00");
        let last = Some(ts("2026-12-21T12:30:00"));
        assert_eq!(s.due(since, last, at("2026-12-21T18:00:00"), &tz), None);
        assert_eq!(
            s.next_run(since, last, at("2026-12-21T18:00:00"), &tz),
            Some(at("2026-12-21T18:30:00"))
        );
        assert_eq!(
            s.due(since, last, at("2026-12-22T01:00:00"), &tz),
            Some(at("2026-12-22T00:30:00"))
        );
        let m = Schedule::Manual;
        assert_eq!(m.due(since, None, at("2026-12-30T00:00:00"), &tz), None);
        assert_eq!(
            m.next_run(since, None, at("2026-12-30T00:00:00"), &tz),
            None
        );
    }

    #[test]
    fn saved_form() {
        let j = serde_json::to_string(&Schedule::Daily { minutes: 90 }).unwrap();
        assert_eq!(j, r#"{"every":"daily","minutes":90}"#);
        assert_eq!(
            serde_json::from_str::<Schedule>(r#"{"every":"manual"}"#).unwrap(),
            Schedule::Manual
        );
    }
}
