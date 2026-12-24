//! Lumberjack v2 framing, as described in the Beats input's
//! [protocol documentation](https://github.com/logstash-plugins/logstash-input-beats/blob/main/PROTOCOL.md).

use std::io::{self, Write};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use flate2::write::ZlibEncoder;
use snafu::Snafu;
use tokio_util::codec::Decoder;

const VERSION: u8 = b'2';
const FRAME_WINDOW: u8 = b'W';
const FRAME_JSON: u8 = b'J';
const FRAME_COMPRESSED: u8 = b'C';
const FRAME_ACK: u8 = b'A';

const HEADER_LEN: usize = 2;
const ACK_FRAME_LEN: usize = HEADER_LEN + 4;

/// Encodes one window: a `W` frame with the event count, followed by one `J` frame per payload,
/// numbered from `1`. With `compression`, the `J` frames are wrapped in a single zlib `C` frame.
pub(super) fn encode_window<'a, I>(
    payloads: I,
    compression: Option<flate2::Compression>,
) -> io::Result<Bytes>
where
    I: IntoIterator<Item = &'a [u8]>,
    I::IntoIter: ExactSizeIterator,
{
    let payloads = payloads.into_iter();
    let count = u32::try_from(payloads.len()).map_err(io::Error::other)?;

    let mut frames = BytesMut::new();
    for (seq, payload) in (1..).zip(payloads) {
        put_json_frame(&mut frames, seq, payload)?;
    }

    let mut window = BytesMut::with_capacity(HEADER_LEN + 4 + frames.len());
    window.put_u8(VERSION);
    window.put_u8(FRAME_WINDOW);
    window.put_u32(count);

    match compression {
        None => window.extend_from_slice(&frames),
        Some(level) => {
            let mut encoder = ZlibEncoder::new(Vec::new(), level);
            encoder.write_all(&frames)?;
            let compressed = encoder.finish()?;
            window.put_u8(VERSION);
            window.put_u8(FRAME_COMPRESSED);
            window.put_u32(u32::try_from(compressed.len()).map_err(io::Error::other)?);
            window.extend_from_slice(&compressed);
        }
    }

    Ok(window.freeze())
}

fn put_json_frame(buf: &mut BytesMut, seq: u32, payload: &[u8]) -> io::Result<()> {
    buf.reserve(HEADER_LEN + 8 + payload.len());
    buf.put_u8(VERSION);
    buf.put_u8(FRAME_JSON);
    buf.put_u32(seq);
    buf.put_u32(u32::try_from(payload.len()).map_err(io::Error::other)?);
    buf.extend_from_slice(payload);
    Ok(())
}

#[derive(Debug, Snafu)]
pub(super) enum AckDecodeError {
    #[snafu(display(
        "Unexpected frame header {version:#04x} {frame_type:#04x}, expected a v2 ACK"
    ))]
    UnexpectedFrame { version: u8, frame_type: u8 },

    #[snafu(display("I/O error: {source}"))]
    Io { source: io::Error },
}

impl From<io::Error> for AckDecodeError {
    fn from(source: io::Error) -> Self {
        Self::Io { source }
    }
}

/// Decodes the receiver's `A` frames into acknowledged sequence numbers.
#[derive(Debug, Default)]
pub(super) struct AckDecoder;

impl Decoder for AckDecoder {
    type Item = u32;
    type Error = AckDecodeError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<u32>, AckDecodeError> {
        if let [version, frame_type, ..] = src[..]
            && (version, frame_type) != (VERSION, FRAME_ACK)
        {
            return Err(AckDecodeError::UnexpectedFrame {
                version,
                frame_type,
            });
        }
        if src.len() < ACK_FRAME_LEN {
            return Ok(None);
        }
        src.advance(HEADER_LEN);
        Ok(Some(src.get_u32()))
    }
}

#[cfg(test)]
mod tests {
    use vector_common::decompression::CappedDecoder;

    use super::*;

    fn json_frame(seq: u32, payload: &[u8]) -> Vec<u8> {
        let mut buf = BytesMut::new();
        put_json_frame(&mut buf, seq, payload).unwrap();
        buf.to_vec()
    }

    #[test]
    fn json_frame_layout() {
        assert_eq!(
            json_frame(7, br#"{"a":1}"#),
            b"2J\x00\x00\x00\x07\x00\x00\x00\x07{\"a\":1}"
        );
    }

    #[test]
    fn uncompressed_window() {
        let payloads: [&[u8]; 3] = [b"{}", br#"{"a":1}"#, br#"{"b":2}"#];
        let window = encode_window(payloads, None).unwrap();

        let mut expected = b"2W\x00\x00\x00\x03".to_vec();
        for (seq, payload) in (1..).zip(payloads) {
            expected.extend(json_frame(seq, payload));
        }
        assert_eq!(window.to_vec(), expected);
    }

    #[test]
    fn compressed_window() {
        let payloads: [&[u8]; 2] = [br#"{"a":1}"#, br#"{"b":2}"#];
        let mut window = encode_window(payloads, Some(flate2::Compression::default())).unwrap();

        assert_eq!(&window[..6], b"2W\x00\x00\x00\x02");
        window.advance(6);
        assert_eq!(&window[..2], b"2C");
        window.advance(2);
        let len = window.get_u32() as usize;
        assert_eq!(window.len(), len);

        let frames = CappedDecoder::zlib(&window[..]).decompress().unwrap();
        let mut expected = json_frame(1, payloads[0]);
        expected.extend(json_frame(2, payloads[1]));
        assert_eq!(frames, expected);
    }

    #[test]
    fn empty_window() {
        assert_eq!(
            encode_window(std::iter::empty(), None).unwrap().to_vec(),
            b"2W\x00\x00\x00\x00"
        );
    }

    #[test]
    fn decodes_acks() {
        let mut src = BytesMut::from(&b"2A\x00\x00\x00\x002A\x00\x00\x00\x032A\x00"[..]);
        let mut decoder = AckDecoder;
        assert_eq!(decoder.decode(&mut src).unwrap(), Some(0));
        assert_eq!(decoder.decode(&mut src).unwrap(), Some(3));
        assert_eq!(decoder.decode(&mut src).unwrap(), None);
        src.extend_from_slice(b"\x00\x00\x05");
        assert_eq!(decoder.decode(&mut src).unwrap(), Some(5));
        assert!(src.is_empty());
    }

    #[test]
    fn rejects_non_ack_frames() {
        for bytes in [&b"1A\x00\x00\x00\x01"[..], b"2W\x00\x00\x00\x01", b"2J"] {
            let mut src = BytesMut::from(bytes);
            assert!(matches!(
                AckDecoder.decode(&mut src),
                Err(AckDecodeError::UnexpectedFrame { .. })
            ));
        }
    }
}
