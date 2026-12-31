//! Decode the fixed-depth BER subset used by SNMP traps. Each reader borrows just
//! its enclosing value, so a field cannot consume bytes from the next sequence.
use std::{
    fmt::Write as _,
    net::{Ipv4Addr, SocketAddr},
};

use vector_lib::{
    event::{LogEvent, Value},
    lookup::event_path,
    sensitive_string::SensitiveString,
};
use vrl::value::ObjectMap;

use self::ParseError::{InvalidVarbind, Malformed};
use super::field;

const SYS_UP_TIME_OID: &str = "1.3.6.1.2.1.1.3.0";
const SNMP_TRAP_OID: &str = "1.3.6.1.6.3.1.1.4.1.0";
const SNMP_TRAP_COMMUNITY: &str = "1.3.6.1.6.3.18.1.4.0";
// Include the arc separator so that column 2 never matches e.g. column 20.
const SNMP_COMMUNITY_NAME_PREFIX: &str = "1.3.6.1.6.3.18.1.1.1.2.";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ParseError {
    Malformed,
    UnsupportedVersion,
    InvalidPdu,
    InvalidVarbind,
    CommunityNotAllowed,
}

impl ParseError {
    pub(super) const fn code(&self) -> &'static str {
        match self {
            Self::Malformed => "malformed_message",
            Self::UnsupportedVersion => "unsupported_version",
            Self::InvalidPdu => "invalid_pdu_type",
            Self::InvalidVarbind => "invalid_varbind",
            Self::CommunityNotAllowed => "community_not_allowed",
        }
    }
}

type Result<T> = std::result::Result<T, ParseError>;

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        self.0.split_off(..len).ok_or(Malformed)
    }

    fn byte(&mut self) -> Result<u8> {
        self.0.split_off_first().copied().ok_or(Malformed)
    }

    fn field(&mut self) -> Result<(u8, &'a [u8])> {
        let tag = self.byte()?;
        // RFC 3417 section 8 permits padded long-form lengths, but never
        // indefinite lengths. 0xff is reserved by X.690.
        let len = match self.byte()? {
            0x80 | 0xff => return Err(Malformed),
            n @ 0..=127 => usize::from(n),
            n => self
                .take(usize::from(n & 0x7f))?
                .iter()
                .try_fold(0usize, |len, &b| {
                    len.checked_mul(256)
                        .map(|v| v + usize::from(b))
                        .ok_or(Malformed)
                })?,
        };
        Ok((tag, self.take(len)?))
    }

    fn expect(&mut self, tag: u8) -> Result<&'a [u8]> {
        let (actual, value) = self.field()?;
        if actual != tag {
            return Err(Malformed);
        }
        Ok(value)
    }

    fn integer(&mut self) -> Result<i32> {
        integer(self.expect(0x02)?)?
            .try_into()
            .map_err(|_| Malformed)
    }

    const fn finish(self) -> Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(Malformed)
        }
    }
}

// BER integers use minimal two's complement, even when the value is ignored.
const fn validate_integer(bytes: &[u8]) -> Result<()> {
    if matches!(bytes, [] | [0, 0..=127, ..] | [255, 128..=255, ..]) {
        return Err(Malformed);
    }
    Ok(())
}

// Counter64 can need a ninth octet to keep its sign positive.
fn integer(bytes: &[u8]) -> Result<i128> {
    validate_integer(bytes)?;
    if bytes.len() > 9 {
        return Err(Malformed);
    }
    let sign = if bytes[0] & 0x80 == 0 { 0 } else { -1 };
    Ok(bytes
        .iter()
        .fold(sign, |v, &byte| (v << 8) | i128::from(byte)))
}

fn unsigned(bytes: &[u8]) -> Result<u32> {
    integer(bytes)?.try_into().map_err(|_| Malformed)
}

fn address(bytes: &[u8]) -> Result<Ipv4Addr> {
    <[u8; 4]>::try_from(bytes)
        .map(Ipv4Addr::from)
        .map_err(|_| Malformed)
}

fn oid(bytes: &[u8]) -> Result<String> {
    // RFC 2578 section 3.5: at most 128 arcs, each at most 2^32 - 1.
    // BER combines the first two arcs into one base-128 number (40*x + y).
    let mut result = String::new();
    let mut arc = 0u64;
    let mut count = 1;
    for &byte in bytes {
        if count == 128 || (arc == 0 && byte == 0x80) {
            return Err(Malformed);
        }
        arc = (arc << 7) | u64::from(byte & 0x7f);
        if arc > u64::from(u32::MAX) + 80 {
            return Err(Malformed);
        }
        if byte & 0x80 == 0 {
            if count == 1 {
                let first = (arc / 40).min(2);
                write!(result, "{first}").expect("writing to a string cannot fail");
                arc -= first * 40;
            }
            let value = u32::try_from(arc).map_err(|_| Malformed)?;
            write!(result, ".{value}").expect("writing to a string cannot fail");
            count += 1;
            arc = 0;
        }
    }
    if arc != 0 || count == 1 {
        return Err(Malformed);
    }
    Ok(result)
}

pub(super) fn parse_snmp_trap(
    data: &[u8],
    peer: SocketAddr,
    communities: Option<&[SensitiveString]>,
) -> Result<LogEvent> {
    let mut packet = Reader(data);
    let mut message = Reader(packet.expect(0x30)?);
    packet.finish()?;
    let version = message.integer()?;
    if !matches!(version, 0 | 1) {
        return Err(ParseError::UnsupportedVersion);
    }
    let community = message.expect(0x04)?;
    if let Some(allowed) = communities
        && !allowed.iter().any(|s| s.inner().as_bytes() == community)
    {
        return Err(ParseError::CommunityNotAllowed);
    }
    let (tag, content) = message.field()?;
    message.finish()?;
    let mut pdu = Reader(content);
    let mut log = LogEvent::default();
    match (version, tag) {
        (0, 0xa4) => parse_v1(&mut pdu, &mut log)?,
        (1, 0xa7) => {
            let request_id = pdu.integer()?;
            // Traps ignore both values (RFC 3416 sections 3 and 4.2).
            // Naming error-status values does not restrict the INTEGER range.
            // Only error-index is constrained to 0..=max-bindings (i32::MAX).
            validate_integer(pdu.expect(0x02)?)?;
            if pdu.integer()? < 0 {
                return Err(Malformed);
            }
            log.insert(event_path!(field::REQUEST_ID), i64::from(request_id));
            log.insert(event_path!(field::SNMP_VERSION), "2c");
            log.insert(event_path!(field::PDU_TYPE), "trap_v2");
        }
        _ => return Err(ParseError::InvalidPdu),
    }

    let mut list = Reader(pdu.expect(0x30)?);
    pdu.finish()?;
    let mut bindings = Vec::new();
    while !list.0.is_empty() {
        let mut binding = Reader(list.expect(0x30)?);
        let name = oid(binding.expect(0x06)?)?;
        let (tag, bytes) = binding.field()?;
        binding.finish()?;
        let mut fields = ObjectMap::new();
        // RFC 3584 sections 5.3 and 8. Both a forwarding proxy and the
        // community table can carry credentials. Never create a hex copy.
        let (kind, value) =
            if name == SNMP_TRAP_COMMUNITY || name.starts_with(SNMP_COMMUNITY_NAME_PREFIX) {
                if tag != 0x04 {
                    return Err(InvalidVarbind);
                }
                ("octet_string", Value::from_static_str("**REDACTED**"))
            } else {
                varbind_value(tag, bytes, version, &mut fields)?
            };
        // RFC 3416 section 4.2.6 requires these two bindings in wire order.
        if version == 1 {
            match bindings.len() {
                0 if name == SYS_UP_TIME_OID && tag == 0x43 => {
                    log.insert(event_path!(field::UPTIME), i64::from(unsigned(bytes)?));
                }
                1 if name == SNMP_TRAP_OID && tag == 0x06 => {
                    log.insert(event_path!(field::TRAP_OID), value.clone());
                }
                0 | 1 => return Err(InvalidVarbind),
                _ => {}
            }
        }
        fields.insert(field::OID.into(), name.into());
        fields.insert(field::TYPE.into(), Value::from_static_str(kind));
        fields.insert(field::VALUE.into(), value);
        bindings.push(Value::Object(fields));
    }
    if version == 1 && bindings.len() < 2 {
        return Err(InvalidVarbind);
    }
    log.insert(event_path!(field::VARBINDS), Value::Array(bindings));
    log.insert(event_path!(field::SOURCE_ADDRESS), peer.to_string());
    Ok(log)
}

fn parse_v1(pdu: &mut Reader<'_>, log: &mut LogEvent) -> Result<()> {
    let enterprise = oid(pdu.expect(0x06)?)?;
    let agent = address(pdu.expect(0x40)?)?;
    let generic = pdu.integer()?;
    let specific = i64::try_from(integer(pdu.expect(0x02)?)?).map_err(|_| Malformed)?;
    let uptime = unsigned(pdu.expect(0x43)?)?;
    let name = match generic {
        0 => "coldStart",
        1 => "warmStart",
        2 => "linkDown",
        3 => "linkUp",
        4 => "authenticationFailure",
        5 => "egpNeighborLoss",
        6 => "enterpriseSpecific",
        _ => return Err(Malformed),
    };
    // RFC 3584 section 3.1 translates the trap identity, not the payload.
    let trap_oid = if generic == 6 {
        let specific = u32::try_from(specific).map_err(|_| Malformed)?;
        if enterprise.split('.').count() > 126 {
            return Err(Malformed);
        }
        format!("{enterprise}.0.{specific}")
    } else {
        format!("1.3.6.1.6.3.1.1.5.{}", generic + 1)
    };
    log.insert(event_path!(field::SNMP_VERSION), "1");
    log.insert(event_path!(field::PDU_TYPE), "trap_v1");
    log.insert(event_path!(field::ENTERPRISE_OID), enterprise);
    log.insert(event_path!(field::AGENT_ADDRESS), agent.to_string());
    log.insert(event_path!(field::GENERIC_TRAP), i64::from(generic));
    log.insert(event_path!(field::GENERIC_TRAP_NAME), name);
    log.insert(event_path!(field::SPECIFIC_TRAP), specific);
    log.insert(event_path!(field::TRAP_OID), trap_oid);
    log.insert(event_path!(field::UPTIME), i64::from(uptime));
    Ok(())
}

fn varbind_value(
    tag: u8,
    bytes: &[u8],
    version: i32,
    fields: &mut ObjectMap,
) -> Result<(&'static str, Value)> {
    let (kind, value) = match tag {
        0x02 if version == 0 => (
            "integer",
            i64::try_from(integer(bytes)?)
                .map_err(|_| InvalidVarbind)?
                .to_string(),
        ),
        0x02 => (
            "integer",
            i32::try_from(integer(bytes)?)
                .map_err(|_| InvalidVarbind)?
                .to_string(),
        ),
        0x04 | 0x44 => {
            let hex = Value::from(hex::encode(bytes));
            fields.insert(field::VALUE_BYTES_HEX.into(), hex.clone());
            if tag == 0x44 {
                return Ok(("opaque", hex));
            }
            let text = std::str::from_utf8(bytes).ok().filter(|s| {
                s.chars()
                    .all(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'))
            });
            return Ok(("octet_string", text.map(Value::from).unwrap_or(hex)));
        }
        0x05 if bytes.is_empty() => ("unspecified", "unspecified".to_owned()),
        0x06 => ("object_identifier", oid(bytes)?),
        0x40 => ("ip_address", address(bytes)?.to_string()),
        0x41 => ("counter32", unsigned(bytes)?.to_string()),
        0x42 => ("gauge32", unsigned(bytes)?.to_string()),
        0x43 => ("timeticks", unsigned(bytes)?.to_string()),
        0x46 if version == 1 => (
            "counter64",
            u64::try_from(integer(bytes)?)
                .map_err(|_| InvalidVarbind)?
                .to_string(),
        ),
        _ => return Err(InvalidVarbind),
    };
    Ok((kind, value.into()))
}
