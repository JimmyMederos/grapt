//! The provider-confirmed request later requests are sized from, and the
//! local units both are measured in.
use super::{estimate, input, item_charge, Calibration, TargetKey};
use grapt_provider::{CodexInputItem, ProviderRequest, RequestEncoding};
use grapt_types::ContextFailure;

/// A request's local units, with the encrypted and signed bytes of the
/// provider replay it carries ([`grapt_provider::ProviderReplay::opaque_len`])
/// apart from the rest. Only the rest is text a tokens-per-byte ratio
/// describes, thinking a signature stands beside included.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Units {
    pub(super) text: u64,
    pub(super) opaque: u64,
}

impl Units {
    pub(super) fn of(request: &ProviderRequest) -> Result<Self, ContextFailure> {
        let opaque = input(request).iter().map(opaque_units).sum();
        Ok(Self {
            text: estimate(request)?.saturating_sub(opaque),
            opaque,
        })
    }

    /// Every unit, as the densest bound and the read bounds count them.
    pub(super) fn total(self) -> u64 {
        self.text.saturating_add(self.opaque)
    }

    /// The count before any usage is observed: a token per unit of text.
    pub(super) fn uncalibrated(self) -> u64 {
        self.text
            .saturating_add(grapt_provider::opaque_tokens(self.opaque))
    }

    /// What these units add to `prior`, a request they repeat.
    pub(super) fn since(self, prior: Self) -> Result<Self, ContextFailure> {
        let less = |now: u64, then| {
            now.checked_sub(then)
                .ok_or(ContextFailure::CompactionFailed)
        };
        Ok(Self {
            text: less(self.text, prior.text)?,
            opaque: less(self.opaque, prior.opaque)?,
        })
    }
}

fn opaque_units(item: &CodexInputItem) -> u64 {
    match item {
        CodexInputItem::ProviderReplay(replay) => replay.opaque_len() as u64,
        _ => 0,
    }
}

/// What `items` add to an uncalibrated count, as [`Units::uncalibrated`]
/// charges them inside a request.
pub fn uncalibrated_units(items: &[CodexInputItem]) -> Result<u64, ContextFailure> {
    items.iter().try_fold(0u64, |units, item| {
        let opaque = opaque_units(item);
        let item = Units {
            text: item_charge(item)?.saturating_sub(opaque),
            opaque,
        };
        units
            .checked_add(item.uncalibrated())
            .ok_or(ContextFailure::CompactionFailed)
    })
}

/// `request` counted by its encoded body, as a recovery sizes it.
pub(super) fn encoded_tokens(
    encoding: &RequestEncoding,
    request: &ProviderRequest,
) -> Result<u64, ContextFailure> {
    encoding
        .estimate_tokens(request)
        .map_err(|_| ContextFailure::CompactionFailed)
}

/// What later admission needs of an admitted request, without retaining it:
/// its target, its input length, a digest of its shape and input, and its
/// local units.
#[derive(Debug, Clone)]
pub(super) struct Prior {
    pub(super) attempt: Option<grapt_types::PhysicalAttemptId>,
    pub(super) target: TargetKey,
    pub(super) items: usize,
    pub(super) digest: [u8; 32],
    pub(super) units: Units,
    pub(super) context: Option<grapt_types::RequestContextIdentity>,
}

impl Prior {
    pub(super) fn of(request: &ProviderRequest, target: TargetKey, units: Units) -> Option<Self> {
        let items = input(request).len();
        Some(Self {
            attempt: None,
            target,
            items,
            digest: grapt_provider::prefix_digest(request, items)?,
            units,
            context: None,
        })
    }

    /// Whether `request` repeats this one exactly and only adds input. A
    /// compaction, revert or edit since replaces part of that input, so the
    /// prior confirmed count would no longer describe the prefix.
    pub(super) fn prefix_of(&self, request: &ProviderRequest) -> bool {
        grapt_provider::prefix_digest(request, self.items) == Some(self.digest)
    }
}

/// The last request its provider answered with a plausible input count. A
/// later request sent and never answered (a dropped connection, a server
/// error, an interrupt), or answered with a count too small for it, says
/// nothing about size, so this one stands until another answer replaces it,
/// and still counts whatever repeats it.
#[derive(Debug, Clone)]
pub(super) struct Anchor {
    pub(super) prior: Prior,
    /// The confirmed count, and what it says of any other request.
    pub(super) calibration: Calibration,
}

impl Anchor {
    /// `None` when `confirmed` cannot be all of `prior`'s input.
    pub(super) fn new(prior: Prior, confirmed: u64) -> Option<Self> {
        let Units { text, opaque } = prior.units;
        let calibration = Calibration::new(prior.target.clone(), confirmed, text)?.beside(opaque);
        Some(Self { prior, calibration })
    }
}
