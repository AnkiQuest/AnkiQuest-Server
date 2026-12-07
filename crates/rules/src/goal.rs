//! Which cards count toward today's part of the daily goal, and which are the overdue backlog.
//! The cases are `tests/fixtures/daily_goal_cards.json`.

/// A card's kind, in the order the study queue gathers them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum GoalCardKind {
    /// Queue 1 or 4, due before the day ends.
    Learning,
    /// Queue 3, due on or before today.
    DayLearning,
    /// Queue 2.
    Review,
}

/// A card that may be due, with the burying options of its home deck's preset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct GoalCard {
    pub note: i64,
    pub kind: GoalCardKind,
    /// The due day of a review or day learning card; unused for learning cards.
    pub day: i32,
    pub bury_reviews: bool,
    pub bury_day_learning: bool,
}

/// Cards to study today, buried siblings left out, and overdue reviews.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct GoalCards {
    pub due_today: u32,
    pub backlog: u32,
}

/// Counts `cards` for the daily goal on `today`. A card is buried when a card of its note
/// gathered before it has the burying option for its kind; learning cards never are. Overdue
/// reviews always count in the backlog. Reviews after today count nowhere.
#[cfg_attr(feature = "ffi", uniffi::export)]
pub fn goal_cards(mut cards: Vec<GoalCard>, today: i32) -> GoalCards {
    cards.retain(|card| card.kind != GoalCardKind::Review || card.day <= today);
    // Gather order: by note, then kind, then due day.
    cards.sort_by_key(|card| (card.note, card.kind, card.day));

    let mut counts = GoalCards::default();
    for note in cards.chunk_by(|a, b| a.note == b.note) {
        let mut seen_buries_reviews = false;
        let mut seen_buries_day_learning = false;
        for card in note {
            let buried = match card.kind {
                GoalCardKind::Learning => false,
                GoalCardKind::DayLearning => seen_buries_day_learning,
                GoalCardKind::Review => seen_buries_reviews,
            };
            seen_buries_reviews |= card.bury_reviews;
            seen_buries_day_learning |= card.bury_day_learning;

            if card.kind == GoalCardKind::Review && card.day < today {
                counts.backlog += 1;
                continue;
            }
            if !buried {
                counts.due_today += 1;
            }
        }
    }
    counts
}
