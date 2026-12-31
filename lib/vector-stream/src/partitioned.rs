use std::{
    pin::Pin,
    task::{Context, Poll, ready},
};

use futures::stream::Stream;
use pin_project::pin_project;
use vector_core::{
    event::Finalizable,
    partition::{PartitionDecision, Partitioner},
};

/// A [`Stream`] that computes a partition key for each item without batching.
///
/// Mirrors [`crate::PartitionedBatcher`]'s routing semantics for sinks that send
/// or batch items independently of their partition key:
/// - [`PartitionDecision::Route`] yields `Ok((key, item))`.
/// - [`PartitionDecision::Discard`] drops the item with neutral finalizers and yields to the
///   executor if the cooperative budget is exhausted.
/// - `Err(error)` updates the item's finalizers via
///   [`vector_core::sink::PreparationError::record_failure`] and yields `Err(err)`.
#[pin_project]
pub struct Partitioned<St, P> {
    #[pin]
    stream: St,
    partitioner: P,
}

impl<St, P> Partitioned<St, P>
where
    St: Stream<Item = P::Item>,
    P: Partitioner,
    P::Item: Finalizable,
{
    #[must_use]
    pub const fn new(stream: St, partitioner: P) -> Self {
        Self {
            stream,
            partitioner,
        }
    }
}

impl<St, P> Stream for Partitioned<St, P>
where
    St: Stream<Item = P::Item>,
    P: Partitioner,
    P::Item: Finalizable,
{
    type Item = Result<(P::Key, P::Item), P::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.project();

        loop {
            let Some(mut item) = ready!(this.stream.as_mut().poll_next(cx)) else {
                return Poll::Ready(None);
            };

            match this.partitioner.partition(&item) {
                Ok(PartitionDecision::Route(key)) => {
                    return Poll::Ready(Some(Ok((key, item))));
                }
                Ok(PartitionDecision::Discard) => {
                    // Discarding a ready input may produce no output indefinitely.
                    if let Poll::Ready(budget) = tokio::task::coop::poll_proceed(cx) {
                        budget.made_progress();
                        continue;
                    }
                    return Poll::Pending;
                }
                Err(error) => {
                    return Poll::Ready(Some(Err(error.record_failure(&item.take_finalizers()))));
                }
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let (_, upper) = self.stream.size_hint();
        (0, upper)
    }
}

#[cfg(test)]
mod tests {
    use std::{io, pin::Pin, task::Context};

    use futures::{Stream, StreamExt, stream};
    use vector_core::{
        event::{BatchNotifier, BatchStatus, Event, LogEvent, Value},
        partition::{PartitionDecision, Partitioner},
        sink::PreparationError,
    };

    use super::Partitioned;

    #[tokio::test]
    async fn updates_finalizers_for_route_discard_and_errors() {
        struct TestPartitioner;

        impl Partitioner for TestPartitioner {
            type Item = Event;
            type Key = String;
            type Error = io::Error;

            fn partition(
                &self,
                event: &Event,
            ) -> Result<PartitionDecision<Self::Key>, PreparationError<Self::Error>> {
                match event.as_log().value().to_string_lossy().as_ref() {
                    "reject" => Err(PreparationError::Permanent(io::Error::other("rejected"))),
                    "retry" => Err(PreparationError::Transient(io::Error::other("transient"))),
                    "discard" => Ok(PartitionDecision::Discard),
                    value => Ok(PartitionDecision::Route(format!("key-{value}"))),
                }
            }
        }

        let make_event = |message: &str| {
            let (notifier, receiver) = BatchNotifier::new_with_receiver();
            (
                Event::Log(LogEvent::from(Value::from(message)).with_batch_notifier(&notifier)),
                receiver,
            )
        };

        let (rejected, rejected_status) = make_event("reject");
        let (transient, transient_status) = make_event("retry");
        let (discarded, discarded_status) = make_event("discard");
        let (routed, mut routed_status) = make_event("ok");

        let mut partitioned = Partitioned::new(
            stream::iter([rejected, transient, discarded, routed]),
            TestPartitioner,
        );

        assert_eq!(
            partitioned.next().await.unwrap().unwrap_err().to_string(),
            "rejected"
        );
        assert_eq!(rejected_status.await, BatchStatus::Rejected);

        assert_eq!(
            partitioned.next().await.unwrap().unwrap_err().to_string(),
            "transient"
        );
        assert_eq!(transient_status.await, BatchStatus::Errored);

        let (key, event) = partitioned.next().await.unwrap().unwrap();
        assert_eq!(key, "key-ok");
        assert_eq!(discarded_status.await, BatchStatus::Delivered);
        assert_eq!(
            routed_status.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        drop(event);
        assert_eq!(routed_status.await, BatchStatus::Delivered);

        assert!(partitioned.next().await.is_none());
    }

    #[tokio::test]
    async fn yields_cooperatively_when_continuously_discarding() {
        struct AlwaysDiscard;

        impl Partitioner for AlwaysDiscard {
            type Item = Event;
            type Key = ();
            type Error = std::convert::Infallible;

            fn partition(
                &self,
                _item: &Event,
            ) -> Result<PartitionDecision<Self::Key>, PreparationError<Self::Error>> {
                Ok(PartitionDecision::Discard)
            }
        }

        let input = stream::repeat_with(|| Event::Log(LogEvent::default()));
        let mut partitioned = Partitioned::new(input, AlwaysDiscard);

        let mut saw_pending = false;
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        for _ in 0..1024 {
            if Pin::new(&mut partitioned).poll_next(&mut cx).is_pending() {
                saw_pending = true;
                break;
            }
        }
        assert!(saw_pending, "expected coop budget to return Poll::Pending");
    }
}
