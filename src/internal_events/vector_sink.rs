use vector_lib::{
    NamedInternalEvent, histogram,
    internal_event::{HistogramName, InternalEvent},
};

#[derive(Debug, NamedInternalEvent)]
pub struct VectorSinkBatchDelivered {
    pub count: usize,
    pub byte_size: usize,
}

impl InternalEvent for VectorSinkBatchDelivered {
    #[allow(clippy::cast_precision_loss)]
    fn emit(self) {
        trace!(
            message = "Batch delivered.",
            count = %self.count,
            byte_size = %self.byte_size,
        );
        histogram!(HistogramName::ComponentSentBatchEvents).record(self.count as f64);
        histogram!(HistogramName::ComponentSentBatchBytes).record(self.byte_size as f64);
    }
}
