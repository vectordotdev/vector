use std::{error, fmt, io, mem};

use bytes::{Buf, BufMut};
use quickcheck::{Arbitrary, Gen};
use vector_common::{
    byte_size_of::ByteSizeOf,
    finalization::{
        AddBatchNotifier, BatchNotifier, EventFinalizer, EventFinalizers, Finalizable,
        MergeFinalizable,
    },
};

use crate::{Bufferable, EventCount, encoding::FixedEncodable};

impl Bufferable for SizedRecord {}
impl Bufferable for UndecodableRecord {}
impl Bufferable for MultiEventRecord {}

macro_rules! message_wrapper {
    ($id:ident: $ty:ty, $event_count:expr) => {
        #[derive(Clone, Debug, Eq)]
        pub(crate) struct $id(pub $ty, EventFinalizers);

        impl $id {
            pub const fn new(value: $ty) -> Self {
                Self(value, EventFinalizers::DEFAULT)
            }
        }

        impl AddBatchNotifier for $id {
            fn add_batch_notifier(&mut self, batch: BatchNotifier) {
                self.1.add(EventFinalizer::new(batch));
            }
        }

        impl ByteSizeOf for $id {
            fn allocated_bytes(&self) -> usize {
                0
            }
        }

        impl EventCount for $id {
            #[allow(clippy::redundant_closure_call)]
            fn event_count(&self) -> usize {
                usize::try_from($event_count(self)).unwrap_or(usize::MAX)
            }
        }

        impl Finalizable for $id {
            fn take_finalizers(&mut self) -> EventFinalizers {
                std::mem::take(&mut self.1)
            }
        }

        impl MergeFinalizable for $id {
            fn merge_finalizers(&mut self, finalizers: EventFinalizers) {
                self.1.merge(finalizers);
            }
        }

        impl PartialEq for $id {
            fn eq(&self, other: &Self) -> bool {
                self.0 == other.0
            }
        }
    };
}

#[derive(Debug)]
pub struct EncodeError;

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl error::Error for EncodeError {}

#[derive(Debug)]
pub struct DecodeError;

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl error::Error for DecodeError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    id: u64,
}

impl Message {
    pub(crate) fn new(id: u64) -> Self {
        Message { id }
    }
}

impl ByteSizeOf for Message {
    fn allocated_bytes(&self) -> usize {
        0
    }
}

impl EventCount for Message {
    fn event_count(&self) -> usize {
        1
    }
}

impl Arbitrary for Message {
    fn arbitrary(g: &mut Gen) -> Self {
        Message {
            id: u64::arbitrary(g),
        }
    }

    fn shrink(&self) -> Box<dyn Iterator<Item = Self>> {
        Box::new(self.id.shrink().map(|id| Message { id }))
    }
}

impl FixedEncodable for Message {
    type EncodeError = EncodeError;
    type DecodeError = DecodeError;

    fn encode<B>(self, buffer: &mut B) -> Result<(), Self::EncodeError>
    where
        B: BufMut,
        Self: Sized,
    {
        buffer.put_u64(self.id);
        Ok(())
    }

    fn encoded_size(&self) -> Option<usize> {
        Some(mem::size_of::<u64>())
    }

    fn decode<B>(mut buffer: B) -> Result<Self, Self::DecodeError>
    where
        B: Buf,
        Self: Sized,
    {
        let id = buffer.get_u64();
        Ok(Message::new(id))
    }
}

message_wrapper!(SizedRecord: u32, |_| 1);

impl SizedRecord {
    fn encoded_len(&self) -> usize {
        let payload_len: usize = self
            .0
            .try_into()
            .expect("`SizedRecord` should never have a payload length greater than `usize`.");

        payload_len + mem::size_of_val(&self.0)
    }
}

impl FixedEncodable for SizedRecord {
    type EncodeError = io::Error;
    type DecodeError = io::Error;

    fn encode<B>(self, buffer: &mut B) -> Result<(), Self::EncodeError>
    where
        B: BufMut,
    {
        let minimum_len = self.encoded_len();
        if buffer.remaining_mut() < minimum_len {
            return Err(io::Error::other(format!(
                "not enough capacity to encode record: need {minimum_len}, only have {}",
                buffer.remaining_mut()
            )));
        }

        buffer.put_u32(self.0);
        buffer.put_bytes(0x42, self.0 as usize);
        Ok(())
    }

    fn decode<B>(mut buffer: B) -> Result<Self, Self::DecodeError>
    where
        B: Buf,
    {
        let buf_len = buffer.get_u32();
        buffer.advance(buf_len as usize);
        Ok(SizedRecord::new(buf_len))
    }

    fn encoded_size(&self) -> Option<usize> {
        Some(self.encoded_len())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct UndecodableRecord;

impl AddBatchNotifier for UndecodableRecord {
    fn add_batch_notifier(&mut self, batch: BatchNotifier) {
        drop(batch); // We never check acknowledgements for this type
    }
}

impl Finalizable for UndecodableRecord {
    fn take_finalizers(&mut self) -> EventFinalizers {
        EventFinalizers::DEFAULT
    }
}

impl MergeFinalizable for UndecodableRecord {
    fn merge_finalizers(&mut self, _finalizers: EventFinalizers) {
        // We never check acknowledgements for this type.
    }
}

impl ByteSizeOf for UndecodableRecord {
    fn allocated_bytes(&self) -> usize {
        0
    }
}

impl EventCount for UndecodableRecord {
    fn event_count(&self) -> usize {
        1
    }
}

impl FixedEncodable for UndecodableRecord {
    type EncodeError = io::Error;
    type DecodeError = io::Error;

    fn encode<B>(self, buffer: &mut B) -> Result<(), Self::EncodeError>
    where
        B: BufMut,
    {
        if buffer.remaining_mut() < 4 {
            return Err(io::Error::other("not enough capacity to encode record"));
        }

        buffer.put_u32(42);
        Ok(())
    }

    fn decode<B>(_buffer: B) -> Result<Self, Self::DecodeError>
    where
        B: Buf,
    {
        Err(io::Error::other("failed to decode"))
    }
}

message_wrapper!(MultiEventRecord: u32, |m: &Self| m.0);

impl MultiEventRecord {
    pub fn encoded_size(&self) -> usize {
        usize::try_from(self.0).unwrap_or(usize::MAX) + std::mem::size_of::<u32>()
    }
}

impl FixedEncodable for MultiEventRecord {
    type EncodeError = io::Error;
    type DecodeError = io::Error;

    fn encode<B>(self, buffer: &mut B) -> Result<(), Self::EncodeError>
    where
        B: BufMut,
    {
        if buffer.remaining_mut() < self.encoded_size() {
            return Err(io::Error::other("not enough capacity to encode record"));
        }

        buffer.put_u32(self.0);
        buffer.put_bytes(0x42, usize::try_from(self.0).unwrap_or(usize::MAX));
        Ok(())
    }

    fn decode<B>(mut buffer: B) -> Result<Self, Self::DecodeError>
    where
        B: Buf,
    {
        let event_count = buffer.get_u32();
        buffer.advance(usize::try_from(event_count).unwrap_or(usize::MAX));
        Ok(MultiEventRecord::new(event_count))
    }
}

/// A bufferable carrying a self-declared `event_count` of `events`, whose
/// `filter_unencodable` shrinks it to `post_filter` events (or drops it entirely
/// when `post_filter == 0`). Lets the test pin "before vs after filter" sizing
/// without needing the full `EventArray` machinery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FilterableBatch {
    pub(crate) events: u32,
    pub(crate) post_filter: u32,
}

impl AddBatchNotifier for FilterableBatch {
    fn add_batch_notifier(&mut self, batch: BatchNotifier) {
        drop(batch);
    }
}

// This fixture carries no finalizers -- it exists only to pin event counts either side of
// the filter -- so both impls are inert, matching `add_batch_notifier` above. They are
// required because `Bufferable` gained a `GroupedFinalizable` bound, which is satisfied for
// any `MergeFinalizable` via a blanket impl.
impl Finalizable for FilterableBatch {
    fn take_finalizers(&mut self) -> EventFinalizers {
        EventFinalizers::default()
    }
}

impl MergeFinalizable for FilterableBatch {
    fn merge_finalizers(&mut self, finalizers: EventFinalizers) {
        drop(finalizers);
    }
}
impl ByteSizeOf for FilterableBatch {
    fn allocated_bytes(&self) -> usize {
        0
    }
}
impl EventCount for FilterableBatch {
    fn event_count(&self) -> usize {
        self.events as usize
    }
}

#[derive(Debug)]
pub(crate) struct CodecError;
impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl error::Error for CodecError {}

impl FixedEncodable for FilterableBatch {
    type EncodeError = CodecError;
    type DecodeError = CodecError;
    fn encode<B: BufMut>(self, buf: &mut B) -> Result<(), Self::EncodeError> {
        if buf.remaining_mut() < 8 {
            return Err(CodecError);
        }
        buf.put_u32(self.events);
        buf.put_u32(self.post_filter);
        Ok(())
    }
    fn decode<B: Buf>(mut buf: B) -> Result<Self, Self::DecodeError> {
        Ok(FilterableBatch {
            events: buf.get_u32(),
            post_filter: buf.get_u32(),
        })
    }
    fn encoded_size(&self) -> Option<usize> {
        Some(8)
    }
}

impl Bufferable for FilterableBatch {
    fn filter_unencodable(self) -> Option<Self> {
        if self.post_filter == 0 {
            None
        } else {
            Some(FilterableBatch {
                events: self.post_filter,
                post_filter: self.post_filter,
            })
        }
    }
}
