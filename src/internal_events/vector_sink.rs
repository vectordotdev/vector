use vector_lib::{
    NamedInternalEvent, histogram,
    internal_event::{HistogramName, InternalEvent},
};

#[derive(Debug, NamedInternalEvent)]
pub struct VectorSinkBatchDelivered {
    pub count: usize,
}

impl InternalEvent for VectorSinkBatchDelivered {
    #[allow(clippy::cast_precision_loss)]
    fn emit(self) {
        trace!(message = "Batch delivered.", count = %self.count);
        histogram!(HistogramName::ComponentSentBatchEvents).record(self.count as f64);
    }
}
