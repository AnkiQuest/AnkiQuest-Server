//! When to ask the player to donate their review data to improve scheduling, and what each answer
//! does. The cases are `tests/fixtures/donation_prompt.json`.
//!
//! The server holds both choices for the collection's synced donation ID. Clients pass the
//! current account's verified collection state. A missing response cannot authorize uploads.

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

/// The two recipients of a player's donation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum DonationRecipient {
    Server,
    Campaign,
}

/// The collection's choice for one recipient under a given disclosure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(tag = "kind", rename_all = "snake_case"))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub enum RecipientConsent {
    Undecided,
    Enrolled { disclosure: u32 },
    OptedOut,
}

impl RecipientConsent {
    pub fn valid(&self) -> bool {
        match *self {
            Self::Undecided | Self::OptedOut => true,
            Self::Enrolled { disclosure } => disclosure > 0,
        }
    }
}

/// Both recipients for one collection ID registered to the authenticated account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct DonationConsent {
    pub server: RecipientConsent,
    pub campaign: RecipientConsent,
}

impl DonationConsent {
    fn choice(self, recipient: DonationRecipient) -> RecipientConsent {
        match recipient {
            DonationRecipient::Server => self.server,
            DonationRecipient::Campaign => self.campaign,
        }
    }

    fn retracted(self) -> bool {
        self.server == RecipientConsent::OptedOut || self.campaign == RecipientConsent::OptedOut
    }

    fn both(choice: RecipientConsent) -> Self {
        Self {
            server: choice,
            campaign: choice,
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
    TurnOffServer,
    TurnOffCampaign,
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
    /// None when the account or collection state could not be verified.
    pub consent: Option<DonationConsent>,
}

/// The current or requested state. A request is never proof of enrollment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct DonationStep {
    pub prompt: DonationPrompt,
    pub consent: Option<DonationConsent>,
}

/// Whether to show the prompt, and if not, why not: the first rule that holds. Only `Ask` shows
/// it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum DonationVerdict {
    NoExport,
    Unverified,
    NoDisclosure,
    Enrolled,
    OptedOut,
    NeverAsk,
    AskLater,
    Ask,
}

/// Ask only after resolving the account and collection. An unregistered collection
/// has two undecided recipients. It is distinct from an unavailable lookup.
#[cfg_attr(feature = "ffi", uniffi::export)]
pub fn donation_verdict(inputs: DonationInputs) -> DonationVerdict {
    if inputs.export == DonationExport::Missing {
        return DonationVerdict::NoExport;
    }
    let Some(consent) = inputs.consent else {
        return DonationVerdict::Unverified;
    };
    if inputs.disclosure == 0 {
        return DonationVerdict::NoDisclosure;
    }

    let current = RecipientConsent::Enrolled {
        disclosure: inputs.disclosure,
    };
    if consent.server == current || consent.campaign == current {
        return DonationVerdict::Enrolled;
    }
    if consent.retracted() {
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

/// Compute a requested change. The server must validate and commit it for this account
/// and collection ID. After a retraction, enrollment requires a fresh ID.
#[cfg_attr(feature = "ffi", uniffi::export)]
pub fn donation_next(
    mut step: DonationStep,
    event: DonationEvent,
    now_ms: i64,
    disclosure: u32,
    export: DonationExport,
) -> DonationStep {
    match event {
        DonationEvent::Yes | DonationEvent::TurnOn => {
            let Some(consent) = step.consent else {
                return step;
            };
            if export == DonationExport::Missing || disclosure == 0 || consent.retracted() {
                return step;
            }
            let choice = RecipientConsent::Enrolled { disclosure };
            step.consent = Some(DonationConsent::both(choice));
        }
        DonationEvent::TurnOffServer | DonationEvent::TurnOffCampaign => {
            if let Some(consent) = &mut step.consent {
                if event == DonationEvent::TurnOffServer {
                    consent.server = RecipientConsent::OptedOut;
                } else {
                    consent.campaign = RecipientConsent::OptedOut;
                }
            }
        }
        DonationEvent::No => {
            step.prompt = DonationPrompt::AskLater {
                until_ms: now_ms.saturating_add(i64::from(DONATION_ASK_AGAIN_DAYS) * DAY_MS),
            };
        }
        DonationEvent::DontAskAgain => step.prompt = DonationPrompt::NeverAsk,
    }
    step
}

/// The three moments a client may ask at. It never asks at any other time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum DonationMoment {
    /// The first start after a fresh install.
    FirstStart,
    /// The player just created an account.
    SignUp,
    /// The player just turned RWKV on. It works fully whatever they answer.
    RwkvOn,
}

/// What ends the question, or a later withdrawal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum DonationAnswer {
    Yes,
    /// "Not now", or closing the question.
    NotNow,
    No,
    /// Either recipient withdrawn.
    Withdraw,
}

/// Whether the collection's ID was withdrawn from both recipients. A new ID may ask again.
fn donation_withdrawn(consent: Option<DonationConsent>) -> bool {
    consent == Some(DonationConsent::both(RecipientConsent::OptedOut))
}

/// [`donation_verdict`] at one of the three moments. "Not now" allows the question at the next
/// moment. After a "No", or after withdrawing from both recipients, only turning RWKV on asks, once.
/// The time of [`DonationPrompt::AskLater`] doesn't matter here. Older clients still read it.
#[cfg_attr(feature = "ffi", uniffi::export)]
pub fn donation_moment_verdict(
    mut inputs: DonationInputs,
    moment: DonationMoment,
) -> DonationVerdict {
    let prompt = std::mem::replace(&mut inputs.prompt, DonationPrompt::Unasked);
    let rwkv = moment == DonationMoment::RwkvOn;
    match (donation_verdict(inputs), prompt) {
        (DonationVerdict::Ask, DonationPrompt::NeverAsk) => DonationVerdict::NeverAsk,
        (DonationVerdict::Ask, DonationPrompt::AskLater { .. }) if !rwkv => {
            DonationVerdict::AskLater
        }
        (DonationVerdict::OptedOut, DonationPrompt::Unasked | DonationPrompt::AskLater { .. })
            if rwkv && donation_withdrawn(inputs.consent) =>
        {
            DonationVerdict::Ask
        }
        (verdict, _) => verdict,
    }
}

/// The prompt state after `answer` at `moment` (None for a withdrawal in the settings). It never
/// changes consent.
#[cfg_attr(feature = "ffi", uniffi::export)]
pub fn donation_moment_answer(
    prompt: DonationPrompt,
    consent: Option<DonationConsent>,
    moment: Option<DonationMoment>,
    answer: DonationAnswer,
    now_ms: i64,
) -> DonationPrompt {
    if prompt == DonationPrompt::NeverAsk {
        return prompt;
    }
    // They refused or withdrew before, so this was the one time to ask again.
    let refused = matches!(prompt, DonationPrompt::AskLater { .. }) || donation_withdrawn(consent);
    if moment == Some(DonationMoment::RwkvOn) && refused {
        return DonationPrompt::NeverAsk;
    }
    match (answer, prompt) {
        (DonationAnswer::No | DonationAnswer::Withdraw, DonationPrompt::Unasked) => {
            DonationPrompt::AskLater {
                until_ms: now_ms.saturating_add(i64::from(DONATION_ASK_AGAIN_DAYS) * DAY_MS),
            }
        }
        _ => prompt,
    }
}

/// Pass only fresh authenticated state for the current account and synced collection ID.
/// Recheck before export, before each request and while transferring.
#[cfg_attr(feature = "ffi", uniffi::export)]
pub fn donation_uploads(
    consent: Option<DonationConsent>,
    recipient: DonationRecipient,
    disclosure: u32,
    export: DonationExport,
) -> bool {
    let Some(consent) = consent else {
        return false;
    };
    let choice = consent.choice(recipient);
    export == DonationExport::Available
        && choice.valid()
        && choice == RecipientConsent::Enrolled { disclosure }
}
