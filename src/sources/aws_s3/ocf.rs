use std::io::{self, BufRead};

use futures::Stream;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    runtime::Handle,
    sync::mpsc,
};
use vector_lib::{codecs::decoding::format::AvroDeserializer, config::LogNamespace, event::Event};

// Avro reads synchronously. Keep the network reader on the async runtime and
// stop a pending read as soon as the downstream consumer drops the receiver.
struct ObjectReader<'a, R, F> {
    reader: R,
    receiver_lifetime: &'a mpsc::Sender<Event>,
    runtime: Handle,
    bytes_received: F,
}

impl<R: AsyncRead + Unpin, F: FnMut(usize)> io::Read for ObjectReader<'_, R, F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.runtime.block_on(async {
            tokio::select! {
                biased;
                () = self.receiver_lifetime.closed() => Err(io::Error::other("OCF consumer closed")),
                result = self.reader.read(buf) => result.map_err(|error| {
                    // Avro uses UnexpectedEof to detect clean termination at a block boundary.
                    if error.kind() == io::ErrorKind::UnexpectedEof {
                        io::Error::other(error)
                    } else {
                        error
                    }
                }),
            }
        })?;
        if count != 0 {
            (self.bytes_received)(count);
        }
        Ok(count)
    }
}

pub(super) fn stream_ocf(
    decoder: AvroDeserializer,
    reader: impl AsyncRead + Send + Unpin + 'static,
    namespace: LogNamespace,
    bytes_received: impl FnMut(usize) + Send + 'static,
) -> impl Stream<Item = io::Result<Event>> + Send {
    async_stream::stream! {
        let (sender, mut receiver) = mpsc::channel(1);
        let runtime = Handle::current();
        let worker = tokio::task::spawn_blocking(move || -> io::Result<()> {
            let mut reader = io::BufReader::new(ObjectReader {
                reader,
                receiver_lifetime: &sender,
                runtime,
                bytes_received,
            });
            // Match the frame decoder: a clean empty object is not a malformed OCF header.
            if reader.fill_buf()?.is_empty() {
                return Ok(());
            }
            let events = decoder.read_ocf(reader, namespace).map_err(io::Error::other)?;
            for event in events {
                if sender.blocking_send(event.map_err(io::Error::other)?).is_err() {
                    break;
                }
            }
            Ok(())
        });
        while let Some(event) = receiver.recv().await {
            yield Ok(event);
        }
        match worker.await {
            Ok(Ok(())) => {},
            Ok(Err(error)) => yield Err(error),
            Err(error) => yield Err(io::Error::other(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures::{StreamExt, pin_mut};
    use tokio::io::AsyncWriteExt;
    use vector_lib::{
        codecs::{
            avro::{AvroEncoding, AvroSchemaSource},
            decoding::DeserializerConfig,
        },
        config::LogNamespace,
    };

    const OCF: &[u8] =
        include_bytes!("../../../lib/codecs/tests/data/avro/generated/record.ocf.avro");

    fn decoder() -> vector_lib::codecs::decoding::Deserializer {
        serde_json::from_value::<DeserializerConfig>(serde_json::json!({
            "codec": "avro", "avro": {
                "schema": "", "strip_schema_id_prefix": false,
                "encoding": AvroEncoding::ObjectContainerFile,
                "schema_source": AvroSchemaSource::Embedded
            }
        }))
        .unwrap()
        .build()
        .unwrap()
    }

    #[tokio::test]
    async fn object_reader_distinguishes_upstream_error_from_clean_eof() {
        use std::{
            io::{self, Read},
            pin::Pin,
            task::{Context, Poll},
        };
        use tokio::io::{AsyncRead, ReadBuf};

        struct FailedRead;
        impl AsyncRead for FailedRead {
            fn poll_read(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
                _: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "upstream read failed",
                )))
            }
        }

        let runtime = tokio::runtime::Handle::current();
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        tokio::task::spawn_blocking(move || {
            let mut reader = super::ObjectReader {
                reader: FailedRead,
                receiver_lifetime: &sender,
                runtime,
                bytes_received: |_| {},
            };
            let error = reader.read(&mut [0]).unwrap_err();
            assert_ne!(error.kind(), io::ErrorKind::UnexpectedEof);
            assert_eq!(error.to_string(), "upstream read failed");
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn empty_object_finishes_without_events() {
        let vector_lib::codecs::decoding::Deserializer::Avro(decoder) = decoder() else {
            panic!("expected Avro decoder");
        };
        let events = super::stream_ocf(decoder, tokio::io::empty(), LogNamespace::Vector, |_| {});
        pin_mut!(events);
        assert!(events.next().await.is_none());
    }

    #[tokio::test]
    async fn yields_before_object_eof() {
        let vector_lib::codecs::decoding::Deserializer::Avro(decoder) = decoder() else {
            panic!("expected Avro decoder");
        };
        let (reader, mut writer) = tokio::io::duplex(OCF.len());
        writer.write_all(OCF).await.unwrap();
        let events = super::stream_ocf(decoder, reader, LogNamespace::Vector, |_| {});
        pin_mut!(events);
        assert!(
            tokio::time::timeout(Duration::from_secs(5), events.next())
                .await
                .unwrap()
                .unwrap()
                .is_ok()
        );
        drop(writer);
        assert!(events.next().await.is_none());
    }

    #[tokio::test]
    async fn dropping_stream_cancels_pending_read() {
        let vector_lib::codecs::decoding::Deserializer::Avro(decoder) = decoder() else {
            panic!("expected Avro decoder");
        };
        let (reader, mut writer) = tokio::io::duplex(OCF.len());
        writer.write_all(OCF).await.unwrap();
        let mut events = Box::pin(super::stream_ocf(
            decoder,
            reader,
            LogNamespace::Vector,
            |_| {},
        ));
        assert!(events.next().await.unwrap().is_ok());
        drop(events);
        let error = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Err(error) = writer.write_all(OCF).await {
                    break error;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }

    #[tokio::test]
    async fn reports_incomplete_block_as_object_error() {
        let vector_lib::codecs::decoding::Deserializer::Avro(decoder) = decoder() else {
            panic!("expected Avro decoder");
        };
        let events =
            super::stream_ocf(decoder, &OCF[..OCF.len() - 1], LogNamespace::Vector, |_| {});
        pin_mut!(events);
        assert!(events.next().await.unwrap().is_err());
        assert!(events.next().await.is_none());
    }
}
