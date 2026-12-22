//! Review XP and the level curve, shared with the clients. See `tests/fixtures/review_xp.json`.

/// Interval in days at which an answer gains the maturity bonus.
pub const MATURE_IVL: i64 = 21;

/// Under diminishing weighting, each further answer to the same card on
/// the same day is worth this much of the last one.
const REPEAT_DECAY: f64 = 0.5;

/// Added to the base rate of an answer to a mature card.
const MATURE_BONUS: f64 = 5.0;

/// Each answer in a combo adds half a percent, up to this many answers.
const COMBO_CAP: u64 = 100;
const COMBO_DIVISOR: f64 = 200.0;

/// Each streak day adds one percent to the day's review XP, up to this many days.
const STREAK_CAP: u64 = 30;
const STREAK_DIVISOR: f64 = 100.0;

/// The weighting policy used to compute a profile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum ReviewWeighting {
    /// Every answer earns its full type rate.
    #[default]
    Flat,
    /// Learning steps earn 9 XP and repeats pay half as much each time.
    Diminishing,
}

/// XP for one answer. `prior` counts previous answers to this card on this
/// study day. The first exact answer in a combo has `combo` 1. Observed
/// answers have no combo. A day count without a card has no prior answers.
#[cfg_attr(feature = "ffi", uniffi::export)]
pub fn review_xp(
    kind: u8,
    last_ivl: i64,
    weighting: ReviewWeighting,
    prior: u32,
    combo: u64,
) -> f64 {
    let base = match (kind, weighting) {
        (1, _) => 10.0,
        (0, ReviewWeighting::Diminishing) => 9.0,
        (0 | 2, _) => 6.0,
        _ => 2.0,
    };
    let rate = if last_ivl >= MATURE_IVL {
        base + MATURE_BONUS
    } else {
        base
    };
    let decay = match weighting {
        ReviewWeighting::Flat => 1.0,
        ReviewWeighting::Diminishing => REPEAT_DECAY.powi(i32::try_from(prior).unwrap_or(i32::MAX)),
    };
    rate * decay * (1.0 + combo.min(COMBO_CAP) as f64 / COMBO_DIVISOR)
}

/// Apply the streak bonus once to the unrounded sum of the day's answers.
/// Quests and achievements are added separately.
#[cfg_attr(feature = "ffi", uniffi::export)]
pub fn day_review_xp(review_xp: f64, streak: u64) -> u64 {
    (review_xp * (1.0 + streak.min(STREAK_CAP) as f64 / STREAK_DIVISOR)).round() as u64
}

/// The same three fields as a player profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct LevelProgress {
    pub level: u64,
    pub xp_into_level: u64,
    pub xp_for_next: u64,
}

fn level_need(level: u64) -> u64 {
    ((level as f64).powf(1.5) * 10.0).round() as u64 * 10
}

/// Level and progress for total XP, including rewards.
#[cfg_attr(feature = "ffi", uniffi::export)]
pub fn level_for(xp: u64) -> LevelProgress {
    let mut level = 1;
    let mut rest = xp;
    loop {
        let need = level_need(level);
        if rest < need {
            return LevelProgress {
                level,
                xp_into_level: rest,
                xp_for_next: need,
            };
        }
        rest -= need;
        level += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_are_monotonic() {
        let progress = |xp| {
            let p = level_for(xp);
            (p.level, p.xp_into_level, p.xp_for_next)
        };
        assert_eq!(progress(0), (1, 0, 100));
        assert_eq!(level_for(99).level, 1);
        assert_eq!(progress(100), (2, 0, 280));
        let mut last = 0;
        for level in 1..200 {
            assert!(level_need(level) > last);
            last = level_need(level);
        }
    }
}
