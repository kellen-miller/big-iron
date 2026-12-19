//! Restarts of units to and from the messages of `proto/bigiron/v1/state.proto`.

use big_iron_proto::generated::bigiron::v1 as proto;
use buffa::EnumValue;

use super::{WireError, WireFault};
use crate::state::{RestartReason, UnitRestart};

impl From<RestartReason> for proto::RestartReason {
    fn from(reason: RestartReason) -> Self {
        match reason {
            RestartReason::Trapped => proto::RestartReason::RESTART_REASON_TRAPPED,
            RestartReason::OutOfMemory => proto::RestartReason::RESTART_REASON_OUT_OF_MEMORY,
            RestartReason::Stuck => proto::RestartReason::RESTART_REASON_STUCK,
        }
    }
}

/// Refuses the zero value and any value this build does not know.
pub(super) fn restart_reason(
    field: &'static str,
    reason: EnumValue<proto::RestartReason>,
) -> Result<RestartReason, WireError> {
    let fault = match reason {
        EnumValue::Known(proto::RestartReason::RESTART_REASON_TRAPPED) => {
            return Ok(RestartReason::Trapped);
        }

        EnumValue::Known(proto::RestartReason::RESTART_REASON_OUT_OF_MEMORY) => {
            return Ok(RestartReason::OutOfMemory);
        }

        EnumValue::Known(proto::RestartReason::RESTART_REASON_STUCK) => {
            return Ok(RestartReason::Stuck);
        }

        EnumValue::Known(proto::RestartReason::RESTART_REASON_UNSPECIFIED) => {
            WireFault::Unspecified
        }

        EnumValue::Unknown(_) => WireFault::UnknownValue,
    };
    Err(WireError { field, fault })
}

impl From<UnitRestart> for proto::UnitRestart {
    fn from(restart: UnitRestart) -> Self {
        proto::UnitRestart {
            incarnation: restart.incarnation,
            reason: proto::RestartReason::from(restart.reason).into(),
            at: restart.at,
            ..Default::default()
        }
    }
}

impl TryFrom<proto::UnitRestart> for UnitRestart {
    type Error = WireError;

    fn try_from(message: proto::UnitRestart) -> Result<Self, Self::Error> {
        Ok(UnitRestart {
            incarnation: message.incarnation,
            reason: restart_reason("UnitRestart.reason", message.reason)?,
            at: message.at,
        })
    }
}

#[cfg(test)]
mod tests;
