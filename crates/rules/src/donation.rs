//! When to ask the player to donate their review data to improve scheduling, and what each answer
//! does. The cases are `tests/fixtures/donation_prompt.json`.
//!
//! Two states: the prompt, one for all the player's devices (the synced setting
//! `donation_prompt`), and the consent, one per device and never synced, since each device
//! uploads its own export. Times are epoch milliseconds.

use crate::optimize::DAY_MS;

/// Days after "No" before the prompt asks again.
pub const DONATION_ASK_AGAIN_DAYS: i32 = 30;

/// The version of the disclosure (what is sent and to whom) this rule's clients show. A consent
/// given under another version doesn't count: the player is asked again.
pub const DONATION_DISCLOSURE: u32 = 1;

/// Whether to ask, one for all the player's devices (the synced setting `donation_prompt`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(tag = "kind", rename_all = "snake_case"))]
pub enum DonationPrompt {
    Unasked,
    /// "No": not asked while now is before `until_ms`.
    AskLater {
        until_ms: i64,
    },
    /// "Don't ask again".
    NeverAsk,
}

impl DonationPrompt {
    /// Whether the time is one a client writes: `until_ms` from 0.
    pub fn valid(&self) -> bool {
        match *self {
            DonationPrompt::Unasked | DonationPrompt::NeverAsk => true,
            DonationPrompt::AskLater { until_ms } => until_ms >= 0,
        }
    }
}

/// This device's choice. Never synced: each device uploads its own export.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(tag = "kind", rename_all = "snake_case"))]
pub enum DonationConsent {
    Undecided,
    /// "Yes" or the settings switch, under the disclosure version shown then.
    Enrolled {
        disclosure: u32,
    },
    /// The settings switch turned off.
    OptedOut,
}

impl DonationConsent {
    /// Whether the disclosure is a version a client shows: from 1.
    pub fn valid(&self) -> bool {
        match *self {
            DonationConsent::Undecided | DonationConsent::OptedOut => true,
            DonationConsent::Enrolled { disclosure } => disclosure >= 1,
        }
    }
}

/// Whether this client can make the donation export.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum DonationExport {
    Available,
    Missing,
}

/// What the player does: an answer to the prompt or the settings switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum DonationEvent {
    Yes,
    No,
    DontAskAgain,
    TurnOn,
    TurnOff,
}

/// What a client reads when the app opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct DonationInputs {
    pub now_ms: i64,
    pub export: DonationExport,
    /// The disclosure version this client shows, [`DONATION_DISCLOSURE`].
    pub disclosure: u32,
    pub prompt: DonationPrompt,
    pub consent: DonationConsent,
}

/// Both states, before and after an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct DonationStep {
    pub prompt: DonationPrompt,
    pub consent: DonationConsent,
}

/// Whether to show the prompt, and if not, why not: the first rule that holds. Only `Ask` shows
/// it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum DonationVerdict {
    NoExport,
    Enrolled,
    OptedOut,
    NeverAsk,
    AskLater,
    Ask,
}

/// Whether to ask the player now. An enrollment under another disclosure counts as undecided.
#[cfg_attr(feature = "ffi", uniffi::export)]
pub fn donation_verdict(inputs: DonationInputs) -> DonationVerdict {
    if inputs.export == DonationExport::Missing {
        return DonationVerdict::NoExport;
    }

    // This device's own choice comes before the synced prompt.
    if donation_uploads(inputs.consent, inputs.disclosure) {
        return DonationVerdict::Enrolled;
    }
    if inputs.consent == DonationConsent::OptedOut {
        return DonationVerdict::OptedOut;
    }

    match inputs.prompt {
        DonationPrompt::NeverAsk => DonationVerdict::NeverAsk,
        DonationPrompt::AskLater { until_ms } if inputs.now_ms < until_ms => {
            DonationVerdict::AskLater
        }
        _ => DonationVerdict::Ask,
    }
}

/// The states after `event`. An answer changes only the prompt or only the consent: "Yes" leaves
/// the prompt, so the player's other devices still ask.
#[cfg_attr(feature = "ffi", uniffi::export)]
pub fn donation_next(
    step: DonationStep,
    event: DonationEvent,
    now_ms: i64,
    disclosure: u32,
) -> DonationStep {
    match event {
        DonationEvent::Yes | DonationEvent::TurnOn => {
            // An unversioned disclosure cannot replace this device's choice.
            let consent = DonationConsent::Enrolled { disclosure };
            if !consent.valid() {
                return step;
            }
            DonationStep { consent, ..step }
        }
        DonationEvent::TurnOff => DonationStep {
            consent: DonationConsent::OptedOut,
            ..step
        },
        DonationEvent::No => DonationStep {
            prompt: DonationPrompt::AskLater {
                until_ms: now_ms.saturating_add(i64::from(DONATION_ASK_AGAIN_DAYS) * DAY_MS),
            },
            ..step
        },
        DonationEvent::DontAskAgain => DonationStep {
            prompt: DonationPrompt::NeverAsk,
            ..step
        },
    }
}

/// Whether this device may upload: only when enrolled under the disclosure the client shows.
#[cfg_attr(feature = "ffi", uniffi::export)]
pub fn donation_uploads(consent: DonationConsent, disclosure: u32) -> bool {
    consent.valid() && consent == DonationConsent::Enrolled { disclosure }
}
