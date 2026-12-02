//! The Gemini group when the quota summary leaves it out.
//!
//! Since Antigravity 2.37 Google's quota summary carries the Claude and GPT group alone. Two
//! sources still tell the Gemini limits:
//!
//! - every Gemini model's quota in `fetchAvailableModels`, which is the tighter of the group's
//!   5-hour and weekly limits, with that limit's reset time;
//! - Antigravity's own language server, which knows both limits of the account it is signed in
//!   with (see [`crate::local`]).
//!
//! [`piece_together`] joins them: what Antigravity knows (or what was known earlier), brought up
//! to date with the models' quota. Within one window a limit only goes down until it resets, so
//! two readings of the same window keep the lower one.

use jiff::{SignedDuration, Timestamp};

use crate::model::{QuotaBucket, QuotaGroup};

/// The window lengths, for telling which limit a model's reset time belongs to.
const FIVE_HOURS: SignedDuration = SignedDuration::from_hours(5);

/// Two reset times this close belong to the same window.
const SAME_RESET: SignedDuration = SignedDuration::from_secs(90);

/// What a model's quota says: the part left of the tighter limit and when that limit resets.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tightest {
    /// The part left, 0 to 1.
    pub fraction: f64,
    /// When the tighter limit fills up again.
    pub reset: Option<Timestamp>,
}

/// The windows Google gives the Gemini group, shortest first.
const WINDOWS: [&str; 2] = ["5h", "weekly"];

fn bucket_named(window: &str, fraction: f64, reset: Option<Timestamp>) -> QuotaBucket {
    let (id, name) = if window == "5h" {
        ("gemini-5h", "Five Hour Limit Remaining")
    } else {
        ("gemini-weekly", "Weekly Limit Remaining")
    };
    QuotaBucket { id: id.into(), name: name.into(), window: window.into(), fraction, reset }
}

fn same_reset(a: Option<Timestamp>, b: Option<Timestamp>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.duration_since(b).abs() <= SAME_RESET,
        _ => false,
    }
}

/// `bucket` as it stands at `now`: a limit whose reset has passed has filled up again.
fn current(bucket: &QuotaBucket, now: Timestamp) -> QuotaBucket {
    match bucket.reset {
        Some(reset) if reset <= now => QuotaBucket { fraction: 1.0, reset: None, ..bucket.clone() },
        _ => bucket.clone(),
    }
}

/// Two readings of one limit: of the same window the lower one, of different windows the later.
fn newer(a: QuotaBucket, b: QuotaBucket) -> QuotaBucket {
    if same_reset(a.reset, b.reset) || a.reset == b.reset {
        if b.fraction < a.fraction { b } else { a }
    } else if b.reset > a.reset {
        b
    } else {
        a
    }
}

/// The Gemini limits known from `sources` (Antigravity's, then what was pieced together
/// before), each brought to `now`, and the models' quota `tightest` on top. `None` when nothing
/// is known.
#[must_use]
pub fn piece_together(
    sources: &[Option<&QuotaGroup>],
    tightest: Option<Tightest>,
    now: Timestamp,
) -> Option<QuotaGroup> {
    let mut limits: Vec<Option<QuotaBucket>> = WINDOWS
        .iter()
        .map(|window| {
            sources
                .iter()
                .flatten()
                .filter_map(|group| group.bucket(window))
                .map(|bucket| current(bucket, now))
                .reduce(newer)
                .map(|bucket| bucket_named(window, bucket.fraction, bucket.reset))
        })
        .collect();

    if let Some(tight) = tightest {
        if tight.fraction >= 1.0 {
            // Nothing of either limit is used.
            limits = WINDOWS.iter().map(|window| Some(bucket_named(window, 1.0, None))).collect();
        } else {
            let slot = limits
                .iter()
                .position(|limit| limit.as_ref().is_some_and(|l| same_reset(l.reset, tight.reset)))
                .unwrap_or_else(|| {
                    // No known limit resets then: a reset within five hours is the 5-hour one.
                    let soon =
                        tight.reset.is_none_or(|reset| reset.duration_since(now) <= FIVE_HOURS);
                    usize::from(!soon)
                });
            limits[slot] = Some(bucket_named(WINDOWS[slot], tight.fraction, tight.reset));
            // The other limit has at least as much left; a reading with less is out of date.
            let other = 1 - slot;
            if limits[other].as_ref().is_some_and(|limit| limit.fraction < tight.fraction) {
                limits[other] = None;
            }
        }
    }

    let buckets: Vec<QuotaBucket> = limits.into_iter().flatten().collect();
    if buckets.is_empty() {
        return None;
    }
    let description = sources
        .iter()
        .flatten()
        .map(|group| group.description.clone())
        .find(|text| !text.is_empty())
        .unwrap_or_default();
    Some(QuotaGroup { name: "Gemini Models".into(), description, buckets })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    const NOW: &str = "2026-12-02T15:00:00Z";

    fn limit(window: &str, fraction: f64, reset: Option<&str>) -> QuotaBucket {
        bucket_named(window, fraction, reset.map(at))
    }

    fn group(buckets: Vec<QuotaBucket>) -> QuotaGroup {
        QuotaGroup { name: "Gemini Models".into(), description: "Gemini 4".into(), buckets }
    }

    #[allow(clippy::unnecessary_wraps, reason = "reads as the argument it stands for")]
    fn tight(fraction: f64, reset: Option<&str>) -> Option<Tightest> {
        Some(Tightest { fraction, reset: reset.map(at) })
    }

    fn windows(group: &QuotaGroup) -> Vec<(String, f64, Option<Timestamp>)> {
        group.buckets.iter().map(|b| (b.window.clone(), b.fraction, b.reset)).collect()
    }

    #[test]
    fn nothing_known_is_no_group() {
        assert_eq!(piece_together(&[], None, at(NOW)), None);
        assert_eq!(piece_together(&[None, None], None, at(NOW)), None);
    }

    #[test]
    fn an_unused_account_has_both_limits_full() {
        let old = group(vec![limit("weekly", 0.4, Some("2026-12-05T00:00:00Z"))]);
        let pieced =
            piece_together(&[Some(&old)], tight(1.0, Some("2026-12-02T20:00:00Z")), at(NOW))
                .unwrap();
        assert_eq!(windows(&pieced), [("5h".into(), 1.0, None), ("weekly".into(), 1.0, None)]);
        assert_eq!(pieced.buckets[0].id, "gemini-5h");
        assert_eq!(pieced.buckets[1].id, "gemini-weekly");
        assert_eq!(pieced.name, "Gemini Models");
        assert!(pieced.is_gemini());
    }

    #[test]
    fn antigravitys_limits_take_the_models_fresher_number_for_the_same_window() {
        // Antigravity said 66% and 91%; the models now say 61% with the 5-hour reset.
        let antigravity = group(vec![
            limit("5h", 0.663, Some("2026-12-02T18:49:47Z")),
            limit("weekly", 0.909, Some("2026-12-09T13:49:47Z")),
        ]);
        let pieced = piece_together(
            &[Some(&antigravity), None],
            tight(0.609, Some("2026-12-02T18:49:47Z")),
            at(NOW),
        )
        .unwrap();
        assert_eq!(
            windows(&pieced),
            [
                ("5h".into(), 0.609, Some(at("2026-12-02T18:49:47Z"))),
                ("weekly".into(), 0.909, Some(at("2026-12-09T13:49:47Z"))),
            ]
        );
        assert_eq!(pieced.description, "Gemini 4");
    }

    #[test]
    fn a_tight_weekly_limit_is_known_by_its_reset() {
        let known = group(vec![
            limit("5h", 0.9, Some("2026-12-02T17:00:00Z")),
            limit("weekly", 0.3, Some("2026-12-02T16:00:00Z")),
        ]);
        let pieced =
            piece_together(&[Some(&known)], tight(0.2, Some("2026-12-02T16:00:30Z")), at(NOW))
                .unwrap();
        assert_eq!(pieced.buckets[1].fraction, 0.2, "the weekly limit, though it resets soon");
        assert_eq!(pieced.buckets[0].fraction, 0.9);
    }

    #[test]
    fn without_known_limits_the_reset_tells_the_window() {
        let soon = piece_together(&[], tight(0.6, Some("2026-12-02T19:00:00Z")), at(NOW)).unwrap();
        assert_eq!(windows(&soon), [("5h".into(), 0.6, Some(at("2026-12-02T19:00:00Z")))]);
        let later = piece_together(&[], tight(0.6, Some("2026-12-06T19:00:00Z")), at(NOW)).unwrap();
        assert_eq!(windows(&later), [("weekly".into(), 0.6, Some(at("2026-12-06T19:00:00Z")))]);
        let unknown = piece_together(&[], tight(0.6, None), at(NOW)).unwrap();
        assert_eq!(windows(&unknown), [("5h".into(), 0.6, None)]);
        assert_eq!(unknown.description, "");
    }

    #[test]
    fn a_limit_whose_reset_passed_is_full_again() {
        let known = group(vec![
            limit("5h", 0.1, Some("2026-12-02T14:00:00Z")),
            limit("weekly", 0.8, Some("2026-12-08T00:00:00Z")),
        ]);
        let pieced = piece_together(&[Some(&known)], None, at(NOW)).unwrap();
        assert_eq!(
            windows(&pieced),
            [("5h".into(), 1.0, None), ("weekly".into(), 0.8, Some(at("2026-12-08T00:00:00Z")))]
        );
    }

    #[test]
    fn a_new_window_replaces_an_old_one_and_a_used_one_an_unused_one() {
        let antigravity = group(vec![limit("5h", 0.5, Some("2026-12-02T16:00:00Z"))]);
        let earlier = group(vec![limit("5h", 0.2, Some("2026-12-02T12:00:00Z"))]);
        let pieced = piece_together(&[Some(&antigravity), Some(&earlier)], None, at(NOW)).unwrap();
        assert_eq!(pieced.buckets[0].fraction, 0.5, "the earlier window has reset");
        let pieced = piece_together(&[Some(&earlier), Some(&antigravity)], None, at(NOW)).unwrap();
        assert_eq!(pieced.buckets[0].fraction, 0.5, "in either order");

        let same = group(vec![limit("5h", 0.4, Some("2026-12-02T16:00:20Z"))]);
        let pieced = piece_together(&[Some(&antigravity), Some(&same)], None, at(NOW)).unwrap();
        assert_eq!(pieced.buckets[0].fraction, 0.4, "the same window keeps the lower reading");
        let pieced = piece_together(&[Some(&same), Some(&antigravity)], None, at(NOW)).unwrap();
        assert_eq!(pieced.buckets[0].fraction, 0.4);
    }

    #[test]
    fn a_remembered_limit_below_the_tightest_is_dropped() {
        // The weekly limit was remembered at 30%, but the models say the tighter limit has 50%.
        let known = group(vec![limit("weekly", 0.3, Some("2026-12-08T00:00:00Z"))]);
        let pieced =
            piece_together(&[Some(&known)], tight(0.5, Some("2026-12-02T18:00:00Z")), at(NOW))
                .unwrap();
        assert_eq!(windows(&pieced), [("5h".into(), 0.5, Some(at("2026-12-02T18:00:00Z")))]);
    }
}
