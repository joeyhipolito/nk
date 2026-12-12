//! Runs over time: one bucket per day or week.

use serde::{Deserialize, Serialize};

use crate::facts::{RunFacts, RunStatus};
use crate::math::share;

const DAY_MS: u64 = 86_400_000;

/// How wide each trend bucket is. Days and weeks are in UTC; a week starts on Monday.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bucket {
    Day,
    Week,
}

/// The runs that started in one day or week.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrendBucket {
    /// The bucket's first day as `YYYY-MM-DD` (UTC; the Monday for a week).
    pub label: String,
    pub start_ms: u64,
    pub runs: u64,
    pub accepted: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub running: u64,
    /// Accepted over accepted plus failed; `None` when neither happened.
    pub share_accepted: Option<f64>,
    /// Cost of the runs whose cost is known.
    pub cost_usd: f64,
    /// Runs whose cost is not known and so are not in `cost_usd`.
    pub unknown_cost_runs: u64,
}

/// Counts runs by the day or week they started, oldest first. Days and weeks with no runs
/// between the first and the last are included, empty, so the line has no holes. Runs with
/// no start time (unreadable logs) are left out.
pub fn trend(facts: &[RunFacts], bucket: Bucket) -> Vec<TrendBucket> {
    let mut starts: Vec<(&RunFacts, u64)> =
        facts.iter().filter_map(|f| f.started_at_ms.map(|s| (f, bucket_day(s / DAY_MS, bucket)))).collect();
    starts.sort_by_key(|(_, day)| *day);
    let (Some((_, first_day)), Some((_, last_day))) = (starts.first(), starts.last()) else { return Vec::new() };
    let (first_day, last_day) = (*first_day, *last_day);
    let step = match bucket {
        Bucket::Day => 1,
        Bucket::Week => 7,
    };
    let mut out: Vec<TrendBucket> = (0..=(last_day - first_day) / step)
        .map(|i| {
            let day = first_day + i * step;
            TrendBucket {
                label: date_label(day),
                start_ms: day * DAY_MS,
                runs: 0,
                accepted: 0,
                failed: 0,
                cancelled: 0,
                running: 0,
                share_accepted: None,
                cost_usd: 0.0,
                unknown_cost_runs: 0,
            }
        })
        .collect();
    for (run, day) in starts {
        let b = &mut out[((day - first_day) / step) as usize];
        b.runs += 1;
        match run.status {
            RunStatus::Accepted => b.accepted += 1,
            RunStatus::Failed => b.failed += 1,
            RunStatus::Cancelled => b.cancelled += 1,
            RunStatus::Running => b.running += 1,
            RunStatus::Unreadable => {}
        }
        match run.cost_usd {
            Some(c) => b.cost_usd += c,
            None => b.unknown_cost_runs += 1,
        }
    }
    for b in &mut out {
        b.share_accepted = share(b.accepted, b.accepted + b.failed);
    }
    out
}

/// The first day of the bucket that `day` (days since 1970-01-01) falls in.
fn bucket_day(day: u64, bucket: Bucket) -> u64 {
    match bucket {
        Bucket::Day => day,
        // 1970-01-01 was a Thursday, so Monday-based weekday = (day + 3) % 7.
        Bucket::Week => day - (day + 3) % 7,
    }
}

/// `YYYY-MM-DD` for a count of days since 1970-01-01 (the civil-from-days algorithm).
fn date_label(days: u64) -> String {
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::scan;
    use crate::testkit::*;

    /// 2026-11-09 is a Monday, day 20,766 since the epoch.
    const MONDAY: u64 = 20_766;
    const MON_NOV_9: u64 = MONDAY * DAY_MS;

    #[test]
    fn dates_are_written_from_days_since_the_epoch() {
        assert_eq!(date_label(0), "1970-01-01");
        assert_eq!(date_label(MONDAY), "2026-11-09");
        assert_eq!(date_label(19_782), "2024-02-29");
        assert_eq!(date_label(19_783), "2024-03-01");
    }

    #[test]
    fn a_week_starts_on_monday() {
        for offset in 0..7 {
            assert_eq!(bucket_day(MONDAY + offset, Bucket::Week), MONDAY, "offset {offset}");
        }
        assert_eq!(bucket_day(MONDAY + 7, Bucket::Week), MONDAY + 7);
    }

    #[test]
    fn runs_are_counted_by_day_with_share_and_cost() {
        let dir = tempfile::tempdir().unwrap();
        quick_run(dir.path(), 1, MON_NOV_9 + 3_600_000, None, 1_000, Some(1.0), true);
        quick_run(dir.path(), 2, MON_NOV_9 + 7_200_000, None, 1_000, Some(2.0), false);
        quick_run(dir.path(), 3, MON_NOV_9 + DAY_MS + 1_000, None, 1_000, None, true);
        let t = trend(&scan(dir.path()).unwrap(), Bucket::Day);
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].label, "2026-11-09");
        assert_eq!((t[0].runs, t[0].accepted, t[0].failed, t[0].share_accepted), (2, 1, 1, Some(0.5)));
        assert_eq!((t[0].cost_usd, t[0].unknown_cost_runs), (3.0, 0));
        assert_eq!(t[1].label, "2026-11-10");
        assert_eq!((t[1].runs, t[1].share_accepted, t[1].cost_usd, t[1].unknown_cost_runs), (1, Some(1.0), 0.0, 1));
    }

    #[test]
    fn days_with_no_runs_between_the_first_and_last_are_empty_buckets() {
        let dir = tempfile::tempdir().unwrap();
        quick_run(dir.path(), 1, MON_NOV_9, None, 1_000, Some(1.0), true);
        quick_run(dir.path(), 2, MON_NOV_9 + 3 * DAY_MS, None, 1_000, Some(1.0), true);
        let t = trend(&scan(dir.path()).unwrap(), Bucket::Day);
        assert_eq!(t.iter().map(|b| b.runs).collect::<Vec<_>>(), vec![1, 0, 0, 1]);
        assert_eq!(t[1].share_accepted, None);
    }

    #[test]
    fn weeks_group_monday_to_sunday() {
        let dir = tempfile::tempdir().unwrap();
        quick_run(dir.path(), 1, MON_NOV_9 + 6 * DAY_MS + 80_000_000, None, 1_000, Some(1.0), true); // Sunday
        quick_run(dir.path(), 2, MON_NOV_9 + 7 * DAY_MS, None, 1_000, Some(1.0), false); // next Monday
        quick_run(dir.path(), 3, MON_NOV_9 - DAY_MS, None, 1_000, Some(1.0), true); // the Sunday before
        let t = trend(&scan(dir.path()).unwrap(), Bucket::Week);
        let labels: Vec<&str> = t.iter().map(|b| b.label.as_str()).collect();
        assert_eq!(labels, vec!["2026-11-02", "2026-11-09", "2026-11-16"]);
        assert_eq!(t.iter().map(|b| b.runs).collect::<Vec<_>>(), vec![1, 1, 1]);
    }

    #[test]
    fn nothing_and_unreadable_runs_give_no_buckets() {
        assert_eq!(trend(&[], Bucket::Day), Vec::new());
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("run_bad")).unwrap();
        assert_eq!(trend(&scan(dir.path()).unwrap(), Bucket::Week), Vec::new());
    }
}
