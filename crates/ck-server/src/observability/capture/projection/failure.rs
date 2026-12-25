use ck_provider::exec::ExecError;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Origin {
    Provider,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    BeforeOutput,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Terminal {
    Rejected,
}

/// The provider's original rejection status, not a downstream or local error.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(try_from = "u16")]
struct FailureStatus(u16);

impl TryFrom<u16> for FailureStatus {
    type Error = &'static str;

    fn try_from(status: u16) -> Result<Self, Self::Error> {
        (400..=599)
            .contains(&status)
            .then_some(Self(status))
            .ok_or("not a failure status")
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum AttemptFailure {
    Rejection(Rejection),
    Protocol {
        origin: Origin,
        phase: AcceptedPhase,
        terminal: ProtocolTerminal,
    },
}
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) enum AcceptedPhase {
    #[serde(rename = "after_acceptance")]
    AfterAcceptance,
}
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) enum ProtocolTerminal {
    #[serde(rename = "protocol-error")]
    ProtocolError,
}
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Rejection {
    origin: Origin,
    phase: Phase,
    terminal: Terminal,
    status: FailureStatus,
}

impl AttemptFailure {
    /// Call only on a rejected executor start, before an accepted response exists.
    pub(crate) fn rejected_start(error: &ExecError) -> Option<Self> {
        if !error.upstream {
            return None;
        }
        Self::provider_rejected(error.status)
    }

    /// Only a positive provider rejection before accepted output qualifies.
    pub(crate) fn provider_rejected(status: u16) -> Option<Self> {
        Some(Self::Rejection(Rejection {
            origin: Origin::Provider,
            phase: Phase::BeforeOutput,
            terminal: Terminal::Rejected,
            status: status.try_into().ok()?,
        }))
    }
    pub(crate) fn matches_response(self, status: super::HttpStatus) -> bool {
        matches!(self, Self::Rejection(r) if r.status.0 == status.0)
    }
    pub(crate) fn protocol(_: ck_provider::codec::ExplicitProtocolError) -> Self {
        Self::Protocol {
            origin: Origin::Provider,
            phase: AcceptedPhase::AfterAcceptance,
            terminal: ProtocolTerminal::ProtocolError,
        }
    }
    pub(crate) fn is_protocol(self) -> bool {
        matches!(self, Self::Protocol { .. })
    }
}
