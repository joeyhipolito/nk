//! Small arithmetic shared by the summary, the trend and the oddities.

use serde::{Deserialize, Serialize};

/// The `p`-th percentile (0.0 to 100.0) of values already sorted ascending, by linear
/// interpolation between the two nearest values. One value is its own every percentile.
/// `None` for no values.
pub fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    let last = sorted.len().checked_sub(1)?;
    let rank = (p.clamp(0.0, 100.0) / 100.0) * last as f64;
    let low = rank.floor() as usize;
    let high = rank.ceil() as usize;
    let fraction = rank - low as f64;
    Some(sorted[low] + (sorted[high.min(last)] - sorted[low]) * fraction)
}

/// How a set of numbers is spread: the count, the sum, the mean, and the middle (50th) and
/// 90th percentiles. Every figure but `n` is `None` when there are no values.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Spread {
    pub n: u64,
    pub total: Option<f64>,
    pub mean: Option<f64>,
    pub p50: Option<f64>,
    pub p90: Option<f64>,
}

impl Spread {
    /// Measures `values`. Values that are not finite numbers are ignored.
    pub fn of(values: &[f64]) -> Spread {
        let mut sorted: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
        sorted.sort_by(f64::total_cmp);
        if sorted.is_empty() {
            return Spread::default();
        }
        let total: f64 = sorted.iter().sum();
        Spread {
            n: sorted.len() as u64,
            total: Some(total),
            mean: Some(total / sorted.len() as f64),
            p50: percentile(&sorted, 50.0),
            p90: percentile(&sorted, 90.0),
        }
    }
}

/// The median of values in any order. `None` for no values.
pub(crate) fn median(values: &[f64]) -> Option<f64> {
    let mut sorted: Vec<f64> = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    percentile(&sorted, 50.0)
}

/// `part / whole`, or `None` when there is no whole.
pub(crate) fn share(part: u64, whole: u64) -> Option<f64> {
    (whole > 0).then(|| part as f64 / whole as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_of_nothing_is_none_and_of_one_value_is_that_value() {
        assert_eq!(percentile(&[], 50.0), None);
        assert_eq!(percentile(&[7.0], 50.0), Some(7.0));
        assert_eq!(percentile(&[7.0], 90.0), Some(7.0));
    }

    #[test]
    fn percentile_interpolates_between_neighbours() {
        let v = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(percentile(&v, 50.0), Some(2.5));
        // rank 0.9 * 3 = 2.7 -> 3 + 0.7 * (4 - 3)
        assert!((percentile(&v, 90.0).unwrap() - 3.7).abs() < 1e-9);
        assert_eq!(percentile(&v, 0.0), Some(1.0));
        assert_eq!(percentile(&v, 100.0), Some(4.0));
    }

    #[test]
    fn spread_of_two_values_has_a_middle_and_a_high_end() {
        let s = Spread::of(&[10.0, 20.0]);
        assert_eq!((s.n, s.total, s.mean, s.p50), (2, Some(30.0), Some(15.0), Some(15.0)));
        assert!((s.p90.unwrap() - 19.0).abs() < 1e-9);
    }

    #[test]
    fn spread_ignores_unsorted_input_and_non_finite_values() {
        let s = Spread::of(&[3.0, f64::NAN, 1.0, f64::INFINITY, 2.0]);
        assert_eq!((s.n, s.p50, s.total), (3, Some(2.0), Some(6.0)));
    }

    #[test]
    fn spread_of_nothing_is_all_none() {
        assert_eq!(Spread::of(&[]), Spread::default());
    }

    #[test]
    fn median_handles_even_and_odd_counts() {
        assert_eq!(median(&[3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(&[4.0, 1.0, 2.0, 3.0]), Some(2.5));
        assert_eq!(median(&[]), None);
    }

    #[test]
    fn share_needs_a_whole() {
        assert_eq!(share(1, 0), None);
        assert_eq!(share(1, 4), Some(0.25));
    }
}
