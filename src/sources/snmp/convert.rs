//! Conversion of SNMP values into the numbers and strings that make up Vector metrics.

use std::{
    fmt::Write as _,
    net::{Ipv4Addr, Ipv6Addr},
};

use snmp2::{Oid, Value};

use super::config::Conversion;

/// An owned, simplified SNMP value.
///
/// SNMP responses borrow from the session's receive buffer, so values are converted into this
/// type before the next request is sent.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Datum {
    /// An integer, kept exact so that large values survive being used as tags. `counter` is true
    /// when the SNMP type is monotonic (Counter32 or Counter64).
    Integer { value: i128, counter: bool },

    /// A finite number with a fractional part, parsed from text by a conversion.
    Float(f64),

    /// Raw bytes from an OCTET STRING or Opaque value.
    Bytes(Vec<u8>),

    /// A value that already has a canonical text form, such as an `IpAddress` or an OID.
    Text(String),

    /// The agent has no value for this OID (`noSuchObject`, `noSuchInstance`, or `NULL`).
    Missing,

    /// The walk reached the end of the agent's MIB view.
    EndOfMibView,
}

impl Datum {
    pub(super) fn from_value(value: &Value<'_>) -> Self {
        match value {
            Value::Boolean(b) => Self::gauge(*b),
            Value::Integer(n) => Self::gauge(*n),
            Value::Unsigned32(n) | Value::Timeticks(n) => Self::gauge(*n),
            Value::Counter32(n) => Self::counter(*n),
            Value::Counter64(n) => Self::counter(*n),
            Value::OctetString(bytes) | Value::Opaque(bytes) => Self::Bytes(bytes.to_vec()),
            Value::IpAddress(ip) => Self::Text(Ipv4Addr::from(*ip).to_string()),
            Value::ObjectIdentifier(oid) => Self::Text(oid.iter().map_or_else(
                || oid.to_id_string(),
                |arcs| format_oid(&arcs.collect::<Vec<_>>()),
            )),
            Value::EndOfMibView => Self::EndOfMibView,
            // `Null`, `noSuchObject` and `noSuchInstance` mean that the agent has no value.
            // Constructed types and PDUs never appear as varbind values in a valid response.
            _ => Self::Missing,
        }
    }

    fn gauge(value: impl Into<i128>) -> Self {
        Self::Integer {
            value: value.into(),
            counter: false,
        }
    }

    fn counter(value: impl Into<i128>) -> Self {
        Self::Integer {
            value: value.into(),
            counter: true,
        }
    }

    /// Returns the numeric value and whether it is a counter, or `None` if this is not a number.
    #[allow(
        clippy::cast_precision_loss,
        reason = "SNMP integers are converted to f64 metric values, matching other Vector metric sources."
    )]
    pub(super) const fn as_number(&self) -> Option<(f64, bool)> {
        match self {
            Self::Integer { value, counter } => Some((*value as f64, *counter)),
            Self::Float(value) => Some((*value, false)),
            _ => None,
        }
    }

    /// Approximate number of payload bytes this value occupied on the wire.
    pub(super) const fn wire_len(&self) -> usize {
        match self {
            Self::Integer { .. } | Self::Float(_) => 8,
            Self::Bytes(bytes) => bytes.len(),
            Self::Text(text) => text.len(),
            Self::Missing | Self::EndOfMibView => 0,
        }
    }

    /// Applies a configured conversion.
    pub(super) fn convert(self, conversion: Conversion) -> Result<Self, String> {
        match conversion {
            Conversion::Hwaddr => match self {
                // Interfaces without a hardware address, such as loopbacks and tunnels, report an
                // empty octet string. Treat it as no value rather than as an error.
                Self::Bytes(bytes) if bytes.is_empty() => Ok(Self::Missing),
                Self::Bytes(bytes) => Ok(Self::Text(format_hwaddr(&bytes))),
                other => Err(format!(
                    "expected an octet string, got {}",
                    other.describe()
                )),
            },
            Conversion::Ipaddr => match self {
                Self::Bytes(bytes) if bytes.is_empty() => Ok(Self::Missing),
                Self::Bytes(bytes) => match bytes.len() {
                    4 => {
                        let octets: [u8; 4] = bytes.try_into().expect("length checked");
                        Ok(Self::Text(Ipv4Addr::from(octets).to_string()))
                    }
                    16 => {
                        let octets: [u8; 16] = bytes.try_into().expect("length checked");
                        Ok(Self::Text(Ipv6Addr::from(octets).to_string()))
                    }
                    len => Err(format!(
                        "expected an octet string of 4 or 16 bytes, got {len} bytes"
                    )),
                },
                // An SNMP IpAddress value is already rendered as text.
                Self::Text(text) => Ok(Self::Text(text)),
                other => Err(format!(
                    "expected an IP address or octet string, got {}",
                    other.describe()
                )),
            },
            Conversion::Int => Ok(match self.into_number()? {
                Self::Float(value) => Self::Float(value.trunc()),
                integer => integer,
            }),
            Conversion::Float => self.into_number(),
        }
    }

    /// Parses text as a number. Values that are already numbers are returned unchanged, so counters
    /// stay counters.
    fn into_number(self) -> Result<Self, String> {
        match self {
            Self::Integer { .. } | Self::Float(_) => Ok(self),
            Self::Bytes(bytes) => std::str::from_utf8(trim_nul(&bytes))
                .map_err(|_| "octet string is not valid UTF-8".to_string())
                .and_then(parse_number),
            Self::Text(text) => parse_number(&text),
            other => Err(format!("expected a number, got {}", other.describe())),
        }
    }

    /// Renders the value as a tag value.
    pub(super) fn into_tag_value(self) -> Option<String> {
        match self {
            Self::Integer { value, .. } => Some(value.to_string()),
            Self::Float(value) => Some(value.to_string()),
            Self::Bytes(bytes) => Some(render_bytes(&bytes)),
            Self::Text(text) => Some(text),
            Self::Missing | Self::EndOfMibView => None,
        }
    }

    pub(super) const fn describe(&self) -> &'static str {
        match self {
            Self::Integer { .. } | Self::Float(_) => "a number",
            Self::Bytes(_) => "an octet string",
            Self::Text(_) => "a text value",
            Self::Missing => "no value",
            Self::EndOfMibView => "the end of the MIB view",
        }
    }
}

/// Renders an OCTET STRING.
///
/// Printable UTF-8 text is returned as is, without trailing NUL bytes that some agents append.
/// Anything else is hex-encoded, which keeps the value lossless so that VRL can decode it with
/// `decode_base16`.
pub(super) fn render_bytes(bytes: &[u8]) -> String {
    let trimmed = trim_nul(bytes);
    match std::str::from_utf8(trimmed) {
        Ok(text)
            if text
                .chars()
                .all(|c| !c.is_control() || matches!(c, '\t' | '\n' | '\r')) =>
        {
            text.to_string()
        }
        _ => hex::encode(bytes),
    }
}

fn trim_nul(bytes: &[u8]) -> &[u8] {
    let end = bytes.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
    &bytes[..end]
}

fn format_hwaddr(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 3);
    for (i, byte) in bytes.iter().enumerate() {
        if i > 0 {
            out.push(':');
        }
        write!(out, "{byte:02x}").expect("writing to a String cannot fail");
    }
    out
}

/// Parses text as a number.
///
/// `f64` parsing also accepts `nan` and `inf`, which sensors use for "no reading" and which are not
/// meaningful metric values, so those are rejected.
fn parse_number(text: &str) -> Result<Datum, String> {
    let trimmed = text.trim();
    if let Ok(value) = trimmed.parse::<i128>() {
        return Ok(Datum::gauge(value));
    }
    trimmed
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
        .map(Datum::Float)
        .ok_or_else(|| format!("cannot parse {text:?} as a number"))
}

/// An absolute OID, held both as numbers for comparisons and in the encoded form that requests need.
///
/// Encoding happens once, when the value is created, so building a request cannot fail.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct NumericOid {
    arcs: Vec<u64>,
    encoded: Oid<'static>,
}

impl NumericOid {
    /// Parses an OID in dotted numeric form. One leading dot is accepted.
    pub(super) fn parse(text: &str) -> Result<Self, String> {
        let trimmed = text.trim();
        let arcs = trimmed
            .strip_prefix('.')
            .unwrap_or(trimmed)
            .split('.')
            .map(|arc| {
                // `u32::from_str` also accepts a leading `+`, which is not valid in an OID.
                if !arc.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(format!("invalid OID {text:?}: {arc:?} is not a number"));
                }
                // SNMP limits every sub-identifier to 32 bits.
                arc.parse::<u32>().map(u64::from).map_err(|_| {
                    format!("invalid OID {text:?}: {arc:?} is not a 32-bit unsigned number")
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        if arcs.len() < 2 {
            return Err(format!(
                "invalid OID {text:?}: at least two numbers are required"
            ));
        }
        // The encoder does not support second numbers above 39 under `2`, such as `2.999`. SNMP
        // objects all live under `1.3.6.1`.
        if arcs[0] > 2 || arcs[1] > 39 {
            return Err(format!("invalid OID {text:?}: unsupported leading numbers"));
        }
        let encoded =
            Oid::from(&arcs).map_err(|_| format!("invalid OID {text:?}: it cannot be encoded"))?;
        Ok(Self { arcs, encoded })
    }

    /// Copies an OID out of a response. Returns `None` if one of its numbers does not fit in 64
    /// bits, in which case it cannot be related to any configured OID.
    pub(super) fn from_encoded(oid: &Oid<'_>) -> Option<Self> {
        let arcs = oid.iter()?.collect();
        Some(Self {
            arcs,
            encoded: oid.to_owned(),
        })
    }

    pub(super) fn arcs(&self) -> &[u64] {
        &self.arcs
    }

    pub(super) const fn encoded(&self) -> &Oid<'static> {
        &self.encoded
    }

    /// Returns the part of this OID below `root`, or `None` if it is not inside that subtree.
    pub(super) fn index_under(&self, root: &Self) -> Option<&[u64]> {
        self.arcs
            .strip_prefix(root.arcs())
            .filter(|index| !index.is_empty())
    }
}

/// Formats an OID in dotted numeric form.
pub(super) fn format_oid(arcs: &[u64]) -> String {
    let mut out = String::new();
    for (i, arc) in arcs.iter().enumerate() {
        if i > 0 {
            out.push('.');
        }
        write!(out, "{arc}").expect("writing to a String cannot fail");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_snmp_types() {
        assert_eq!(
            Datum::from_value(&Value::Counter64(42)),
            Datum::Integer {
                value: 42,
                counter: true
            }
        );
        assert_eq!(
            Datum::from_value(&Value::Counter32(7)),
            Datum::counter(7u32)
        );
        assert_eq!(
            Datum::from_value(&Value::Integer(-3)),
            Datum::Integer {
                value: -3,
                counter: false
            }
        );
        assert_eq!(
            Datum::from_value(&Value::Timeticks(100)),
            Datum::gauge(100u32)
        );
        assert_eq!(
            Datum::from_value(&Value::IpAddress([10, 0, 0, 1])),
            Datum::Text("10.0.0.1".into())
        );
        assert_eq!(Datum::from_value(&Value::NoSuchObject), Datum::Missing);
        assert_eq!(Datum::from_value(&Value::EndOfMibView), Datum::EndOfMibView);
    }

    #[test]
    fn renders_printable_text_as_is() {
        assert_eq!(render_bytes(b"eth0"), "eth0");
        assert_eq!(render_bytes(b"router\0"), "router");
        assert_eq!(render_bytes(b""), "");
    }

    #[test]
    fn renders_binary_as_hex() {
        assert_eq!(
            render_bytes(&[0x00, 0x1a, 0x2b, 0x3c, 0x4d, 0x5e]),
            "001a2b3c4d5e"
        );
        assert_eq!(render_bytes(&[0xff, 0xfe]), "fffe");
        assert_eq!(render_bytes(&[0x41, 0x01]), "4101");
    }

    #[test]
    fn converts_hwaddr() {
        let datum = Datum::Bytes(vec![0x00, 0x1a, 0x2b, 0x3c, 0x4d, 0x5e]);
        assert_eq!(
            datum.convert(Conversion::Hwaddr),
            Ok(Datum::Text("00:1a:2b:3c:4d:5e".into()))
        );
        assert!(Datum::gauge(1).convert(Conversion::Hwaddr).is_err());
        assert_eq!(
            Datum::Bytes(vec![]).convert(Conversion::Hwaddr),
            Ok(Datum::Missing)
        );
    }

    #[test]
    fn converts_ipaddr() {
        assert_eq!(
            Datum::Bytes(vec![192, 168, 1, 1]).convert(Conversion::Ipaddr),
            Ok(Datum::Text("192.168.1.1".into()))
        );
        let mut v6 = vec![0u8; 16];
        v6[15] = 1;
        assert_eq!(
            Datum::Bytes(v6).convert(Conversion::Ipaddr),
            Ok(Datum::Text("::1".into()))
        );
        assert_eq!(
            Datum::Bytes(vec![]).convert(Conversion::Ipaddr),
            Ok(Datum::Missing)
        );
        assert_eq!(
            Datum::Text("10.0.0.1".into()).convert(Conversion::Ipaddr),
            Ok(Datum::Text("10.0.0.1".into()))
        );
        assert!(
            Datum::Bytes(vec![1, 2, 3])
                .convert(Conversion::Ipaddr)
                .is_err()
        );
    }

    #[test]
    fn converts_numbers() {
        let bytes = |text: &str| Datum::Bytes(text.as_bytes().to_vec());

        assert_eq!(
            bytes(" 42.5 ").convert(Conversion::Float),
            Ok(Datum::Float(42.5))
        );
        assert_eq!(
            bytes("42.9\0").convert(Conversion::Int),
            Ok(Datum::Float(42.0))
        );
        assert_eq!(bytes("42").convert(Conversion::Int), Ok(Datum::gauge(42)));
        for text in ["abc", "", "nan", "inf", "-infinity"] {
            assert!(
                bytes(text).convert(Conversion::Float).is_err(),
                "{text:?} should be rejected"
            );
        }
    }

    #[test]
    fn numeric_conversions_keep_counters() {
        for conversion in [Conversion::Int, Conversion::Float] {
            assert_eq!(
                Datum::counter(5u32).convert(conversion),
                Ok(Datum::counter(5u32))
            );
        }
    }

    #[test]
    fn formats_tag_values() {
        assert_eq!(Datum::gauge(-3).into_tag_value(), Some("-3".into()));
        assert_eq!(Datum::Float(2.5).into_tag_value(), Some("2.5".into()));
        assert_eq!(Datum::Float(42.0).into_tag_value(), Some("42".into()));
        assert_eq!(Datum::Missing.into_tag_value(), None);
        // Neither value is exactly representable as an f64.
        for value in [9_007_199_254_740_993, u64::MAX] {
            assert_eq!(
                Datum::counter(value).into_tag_value(),
                Some(value.to_string())
            );
        }
    }

    fn oid(text: &str) -> NumericOid {
        NumericOid::parse(text).expect("OID should parse")
    }

    #[test]
    fn parses_oids() {
        assert_eq!(oid("1.3.6.1.2.1.1.3.0").arcs(), [1, 3, 6, 1, 2, 1, 1, 3, 0]);
        assert_eq!(oid(".1.3.6").arcs(), [1, 3, 6]);
        assert_eq!(oid("1.3.4294967295").arcs(), [1, 3, 4_294_967_295]);
        for text in [
            "",
            ".",
            "1",
            "..1.3",
            "1..3",
            "1.3.",
            "1.3.x",
            "1.+3",
            "1.-3",
            "1.3.4294967296",
            "3.1",
            "1.40",
            "2.999.1",
            "sysUpTime.0",
        ] {
            assert!(
                NumericOid::parse(text).is_err(),
                "{text:?} should be rejected"
            );
        }
    }

    #[test]
    fn copies_encoded_oids() {
        let parsed = oid("1.3.6.1.2.1.2.2.1.10.300");
        assert_eq!(
            NumericOid::from_encoded(parsed.encoded()),
            Some(parsed.clone())
        );
    }

    #[test]
    fn finds_index_under_root() {
        let root = oid("1.3.6.1");
        assert_eq!(oid("1.3.6.1.7.8").index_under(&root), Some(&[7, 8][..]));
        assert_eq!(root.index_under(&root), None);
        assert_eq!(oid("1.3.6.10").index_under(&root), None);
        assert_eq!(oid("1.3").index_under(&root), None);
    }

    #[test]
    fn formats_oids() {
        assert_eq!(format_oid(&[1, 3, 6, 1]), "1.3.6.1");
        assert_eq!(format_oid(&[]), "");
    }
}
