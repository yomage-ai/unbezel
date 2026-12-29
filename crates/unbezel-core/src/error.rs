use thiserror::Error;
use unbezel_proto::DeviceId;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CoreError {
    #[error("device `{0}` already exists in desk layout")]
    DuplicateDevice(DeviceId),
    #[error("device `{0}` not found in desk layout")]
    DeviceNotFound(DeviceId),
    #[error("device `{0}` has invalid display dimensions")]
    InvalidDisplay(DeviceId),
    #[error("device `{0}` cannot receive input focus because it is offline or non-control")]
    DeviceNotFocusable(DeviceId),
    #[error("device `{0}` has an invalid proportional edge portal slot")]
    InvalidPortalSlot(DeviceId),
}
