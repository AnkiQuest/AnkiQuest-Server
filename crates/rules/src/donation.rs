//! When to ask the player to donate their review data to improve scheduling, and what each answer
//! does. The cases are `tests/fixtures/donation_prompt.json`.
//!
//! The prompt is synced across a player's devices; each device/profile holds separate consent
//! for each recipient, scoped to the signed-in account. Consent never syncs. A withdrawal
//! increments the account's server-issued consent epoch, invalidating all earlier enrollments.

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

/// The device's choice for one recipient, given under a disclosure and account consent epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(tag = "kind", rename_all = "snake_case"))]
pub enum RecipientConsent {
    Undecided,
    Enrolled {
        disclosure: u32,
        epoch: i64,
    },
    OptedOut,
}

impl RecipientConsent {
    pub fn valid(&self) -> bool {
        match *self {
            Self::Undecided | Self::OptedOut => true,
            Self::Enrolled { disclosure, epoch } => disclosure > 0 && epoch >= 0,
        }
    }
}

/// Both choices on this device/profile, scoped to the signed-in account; never synced.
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

    fn set(&mut self, recipient: DonationRecipient, choice: RecipientConsent) {
        match recipient {
            DonationRecipient::Server => self.server = choice,
            DonationRecipient::Campaign => self.campaign = choice,
        }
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
    TurnOnServer,
    TurnOffServer,
    TurnOnCampaign,
    TurnOffCampaign,
    /// Local stop; the withdrawal request must also advance the account's server epoch.
    Withdraw,
}

/// What a client reads when the app opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct DonationInputs {
    pub now_ms: i64,
    pub export: DonationExport,
    /// The disclosure version this client shows, [`DONATION_DISCLOSURE`].
    pub disclosure: u32,
    /// The freshly authenticated account epoch, absent if it could not be verified.
    pub epoch: Option<i64>,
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
    NoEpoch,
    NoDisclosure,
    Enrolled,
    OptedOut,
    NeverAsk,
    AskLater,
    Ask,
}

/// Whether to ask now. Do not present an enrollment prompt without the authenticated epoch.
#[cfg_attr(feature = "ffi", uniffi::export)]
pub fn donation_verdict(inputs: DonationInputs) -> DonationVerdict {
    if inputs.export == DonationExport::Missing {
        return DonationVerdict::NoExport;
    }
    if inputs.epoch.is_none_or(|epoch| epoch < 0) {
        return DonationVerdict::NoEpoch;
    }
    if inputs.disclosure == 0 {
        return DonationVerdict::NoDisclosure;
    }

    // One active recipient is enough to suppress the combined prompt.
    if [DonationRecipient::Server, DonationRecipient::Campaign]
        .into_iter()
        .any(|recipient| {
            donation_uploads(
                inputs.consent,
                recipient,
                inputs.disclosure,
                inputs.epoch,
                inputs.export,
            )
        })
    {
        return DonationVerdict::Enrolled;
    }

    // Never use the combined prompt to reverse an explicit recipient opt-out.
    if inputs.consent.server == RecipientConsent::OptedOut
        || inputs.consent.campaign == RecipientConsent::OptedOut
    {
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

/// Apply an explicit decision. Pass the epoch verified when the consent was presented, never a
/// newer epoch fetched afterwards. The upload gate checks against a fresh authenticated epoch.
#[cfg_attr(feature = "ffi", uniffi::export)]
pub fn donation_next(
    mut step: DonationStep,
    event: DonationEvent,
    now_ms: i64,
    disclosure: u32,
    epoch: Option<i64>,
    export: DonationExport,
) -> DonationStep {
    match event {
        DonationEvent::Yes | DonationEvent::TurnOnServer | DonationEvent::TurnOnCampaign => {
            let Some(epoch) = epoch.filter(|epoch| *epoch >= 0) else {
                return step;
            };
            let choice = RecipientConsent::Enrolled { disclosure, epoch };
            if export == DonationExport::Missing || !choice.valid() {
                return step;
            }
            // Yes is the explicit combined opt-in; settings change only the named recipient.
            match event {
                DonationEvent::Yes => step.consent = DonationConsent::both(choice),
                DonationEvent::TurnOnServer => {
                    step.consent.set(DonationRecipient::Server, choice);
                }
                DonationEvent::TurnOnCampaign => {
                    step.consent.set(DonationRecipient::Campaign, choice);
                }
                _ => unreachable!(),
            }
        }
        DonationEvent::TurnOffServer => step
            .consent
            .set(DonationRecipient::Server, RecipientConsent::OptedOut),
        DonationEvent::TurnOffCampaign => step
            .consent
            .set(DonationRecipient::Campaign, RecipientConsent::OptedOut),
        DonationEvent::Withdraw => {
            step.consent = DonationConsent::both(RecipientConsent::OptedOut);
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

/// Gate each recipient separately. Call before export, before each request and while transferring,
/// with live account/epoch information. Missing or stale epochs never authorize uploads.
#[cfg_attr(feature = "ffi", uniffi::export)]
pub fn donation_uploads(
    consent: DonationConsent,
    recipient: DonationRecipient,
    disclosure: u32,
    epoch: Option<i64>,
    export: DonationExport,
) -> bool {
    let Some(epoch) = epoch else {
        return false;
    };
    let choice = consent.choice(recipient);
    export == DonationExport::Available
        && choice.valid()
        && choice == RecipientConsent::Enrolled { disclosure, epoch }
}
