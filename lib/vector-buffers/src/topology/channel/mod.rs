mod limited_queue;
mod receiver;
mod sender;

pub use limited_queue::{
    BufferChannelKind, ChannelMetricMetadata, DEFAULT_EWMA_HALF_LIFE_SECONDS, LimitedReceiver,
    LimitedSender, SendError, limited,
};
pub use receiver::*;
pub use sender::*;

#[cfg(test)]
mod tests;

pub(crate) use receiver::{ReadOrigin, StageReceiver};
pub(crate) use sender::StageSender;
