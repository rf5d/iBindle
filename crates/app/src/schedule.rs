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

    /// When the job should run next (it may be in the past: then it is due).
    /// `since`: when the schedule was set; `last`: when the job last finished.
    pub fn next_run(&self, since: i64, last: Option<i64>, tz: &TimeZone) -> Option<Timestamp> {
        let base = since.max(last.unwrap_or(0));
        let base = Timestamp::from_second(base).ok()?;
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
        // Set up in the afternoon: first run tomorrow at 03:00, not right away.
        let since = ts("2026-12-21T15:00:00");
        assert_eq!(
            s.next_run(since, None, &tz).unwrap().as_second(),
            ts("2026-12-22T03:00:00")
        );
        // Ran (and finished) at 03:40: next one the day after.
        let last = ts("2026-12-22T03:40:00");
        assert_eq!(
            s.next_run(since, Some(last), &tz).unwrap().as_second(),
            ts("2026-12-23T03:00:00")
        );
        // Last finished before 03:00 today: due today at 03:00.
        let last = ts("2026-12-23T01:00:00");
        assert_eq!(
            s.next_run(since, Some(last), &tz).unwrap().as_second(),
            ts("2026-12-23T03:00:00")
        );
    }

    #[test]
    fn hours_count_from_the_last_run() {
        let tz = TimeZone::UTC;
        let s = Schedule::Hours { hours: 6 };
        let since = ts("2026-12-21T10:00:00");
        assert_eq!(
            s.next_run(since, Some(ts("2026-12-21T12:30:00")), &tz)
                .unwrap()
                .as_second(),
            ts("2026-12-21T18:30:00")
        );
        assert_eq!(Schedule::Manual.next_run(since, None, &tz), None);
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
