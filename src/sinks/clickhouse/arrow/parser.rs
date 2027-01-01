//! ClickHouse type parsing and conversion to Arrow types.

use std::{collections::HashMap, str::FromStr};

use arrow::datatypes::{DataType, Field, Fields, TimeUnit};
use itertools::Itertools;
use nom::{
    IResult, Parser,
    bytes::complete::{tag, take_till, take_while1},
    character::complete::{char, i8 as parse_i8, u8 as parse_u8, u32 as parse_u32},
    combinator::{all_consuming, cut, opt},
    error::{Error, ErrorKind},
    multi::separated_list0,
    sequence::{delimited, preceded, separated_pair, terminated},
};
use vector_lib::codecs::encoding::IP_ADDRESS_FIELD_METADATA_KEY;

const DECIMAL32_PRECISION: u8 = 9;
const DECIMAL64_PRECISION: u8 = 18;
const DECIMAL128_PRECISION: u8 = 38;
const DECIMAL256_PRECISION: u8 = 76;

/// Represents a ClickHouse type with its modifiers and nested structure.
#[derive(Debug, PartialEq, Clone)]
pub enum ClickHouseType {
    // Numeric types
    Int8,
    Int16,
    Int32,
    Int64,
    UInt8,
    UInt16,
    UInt32,
    UInt64,
    Float32,
    Float64,
    Bool,

    // Decimal with precision and scale
    Decimal { precision: u8, scale: i8 },

    // String types
    String,
    FixedString(u32),

    // UUID type
    Uuid,

    // IP address types
    IPv4,
    IPv6,

    // Date/time types
    Date,
    DateTime,
    DateTime64 { precision: u8 },

    // Wrapper types
    Nullable(Box<ClickHouseType>),
    LowCardinality(Box<ClickHouseType>),
    Array(Box<ClickHouseType>),
    Tuple(Vec<(Option<String>, ClickHouseType)>),
    Map(Box<ClickHouseType>, Box<ClickHouseType>),
}

impl ClickHouseType {
    /// Returns true if this type or any of its nested types is Nullable.
    pub fn is_nullable(&self) -> bool {
        match self {
            Self::Nullable(_) => true,
            Self::LowCardinality(inner) => inner.is_nullable(),
            _ => false,
        }
    }

    /// Returns true if this type, without its Nullable/LowCardinality wrappers, is `IPv6`.
    fn is_ipv6(&self) -> bool {
        match self {
            Self::Nullable(inner) | Self::LowCardinality(inner) => inner.is_ipv6(),
            Self::IPv6 => true,
            _ => false,
        }
    }

    /// Converts this ClickHouse type to an Arrow `Field` with the given name.
    ///
    /// `IPv6` fields carry [`IP_ADDRESS_FIELD_METADATA_KEY`], so the Arrow encoder writes the
    /// address strings as 16-byte values.
    pub fn to_field(&self, name: impl Into<String>) -> Result<Field, String> {
        let field = Field::new(name, self.to_data_type()?, self.is_nullable());
        Ok(if self.is_ipv6() {
            field.with_metadata(HashMap::from([(
                IP_ADDRESS_FIELD_METADATA_KEY.to_string(),
                "true".to_string(),
            )]))
        } else {
            field
        })
    }

    /// Converts this ClickHouse type to an Arrow `DataType`.
    /// Recursively handles nested types including Nullable/LowCardinality wrappers.
    fn to_data_type(&self) -> Result<DataType, String> {
        match self {
            // Wrapper types - recurse to inner type
            Self::Nullable(inner) | Self::LowCardinality(inner) => inner.to_data_type(),

            // Numeric types
            Self::Int8 => Ok(DataType::Int8),
            Self::Int16 => Ok(DataType::Int16),
            Self::Int32 => Ok(DataType::Int32),
            Self::Int64 => Ok(DataType::Int64),
            Self::UInt8 => Ok(DataType::UInt8),
            Self::UInt16 => Ok(DataType::UInt16),
            Self::UInt32 => Ok(DataType::UInt32),
            Self::UInt64 => Ok(DataType::UInt64),
            Self::Float32 => Ok(DataType::Float32),
            Self::Float64 => Ok(DataType::Float64),
            Self::Bool => Ok(DataType::Boolean),

            // Decimal
            Self::Decimal { precision, scale } => Ok(if *precision <= DECIMAL128_PRECISION {
                DataType::Decimal128(*precision, *scale)
            } else {
                DataType::Decimal256(*precision, *scale)
            }),

            // String types
            // Note: UUID is mapped to Utf8 for two reasons:
            // 1. Vector has no native UUID type — UUIDs are represented as strings in the event model
            // 2. ClickHouse does not support UUID in Arrow format:
            //    https://github.com/ClickHouse/ClickHouse/blob/master/src/Processors/Formats/Impl/CHColumnToArrowColumn.cpp
            //    https://github.com/ClickHouse/ClickHouse/blob/master/src/Processors/Formats/Impl/ArrowColumnToCHColumn.cpp
            // ClickHouse handles the String → UUID cast implicitly on insert.
            // IPv4 follows the same pattern: Vector holds IP addresses as strings, and
            // ClickHouse parses the text form into the IPv4 column on insert.
            Self::String | Self::FixedString(_) | Self::Uuid | Self::IPv4 => Ok(DataType::Utf8),
            // IPv6 cannot be sent as text: ClickHouse reads a String column whose values are all
            // 16 bytes long (e.g. "2001:db8:abcd::1") as raw IPv6 bytes instead of parsing it.
            // It is sent as the 16-byte address, which is how ClickHouse itself writes IPv6 to
            // Arrow. `to_field` marks the field so the encoder converts the strings.
            Self::IPv6 => Ok(DataType::FixedSizeBinary(16)),

            // Date/time types
            Self::Date => Ok(DataType::Date32),
            Self::DateTime => Ok(DataType::Timestamp(TimeUnit::Second, None)),
            Self::DateTime64 { precision } => {
                let unit = match precision {
                    0 => TimeUnit::Second,
                    1..=3 => TimeUnit::Millisecond,
                    4..=6 => TimeUnit::Microsecond,
                    7..=9 => TimeUnit::Nanosecond,
                    _ => {
                        return Err(format!(
                            "Unsupported DateTime64 precision {precision}. Must be 0-9"
                        ));
                    }
                };
                Ok(DataType::Timestamp(unit, None))
            }

            // Container types
            Self::Array(inner) => Ok(DataType::List(inner.to_field("item")?.into())),
            Self::Tuple(elements) => {
                let fields: Vec<Field> = elements
                    .iter()
                    .enumerate()
                    .map(|(i, (name_opt, elem))| {
                        let name = name_opt.clone().unwrap_or_else(|| format!("f{i}"));
                        elem.to_field(name)
                    })
                    .try_collect()?;
                Ok(DataType::Struct(Fields::from(fields)))
            }
            Self::Map(key_type, value_type) => {
                let (key_arrow, _): (DataType, bool) = key_type.as_ref().try_into()?;
                if !matches!(key_arrow, DataType::Utf8) && !key_type.is_ipv6() {
                    return Err("Map keys must be String or IPv6 type.".to_string());
                }
                // `to_field` marks IPv6 keys, so the encoder writes them as 16-byte values.
                let entries = DataType::Struct(Fields::from(vec![
                    key_type.to_field("keys")?.with_nullable(false),
                    value_type.to_field("values")?,
                ]));
                Ok(DataType::Map(
                    Field::new("entries", entries, false).into(),
                    false,
                ))
            }
        }
    }
}

impl TryFrom<&ClickHouseType> for (DataType, bool) {
    type Error = String;

    fn try_from(ch_type: &ClickHouseType) -> Result<Self, Self::Error> {
        Ok((ch_type.to_data_type()?, ch_type.is_nullable()))
    }
}

/// Wraps a parser in parentheses with cut (no backtracking after open paren).
fn parens<'a, O>(
    inner: impl Parser<&'a str, Output = O, Error = nom::error::Error<&'a str>>,
) -> impl Parser<&'a str, Output = O, Error = nom::error::Error<&'a str>> {
    delimited(char('('), cut(inner), char(')'))
}

/// Parses an identifier (alphanumeric + underscore, at least one char).
fn identifier(input: &str) -> IResult<&str, &str> {
    take_while1(|c: char| c.is_alphanumeric() || c == '_')(input)
}

/// Parses a single tuple element (either "Type" or "name Type").
fn tuple_element(input: &str) -> IResult<&str, (Option<String>, ClickHouseType)> {
    let (rest, name) = identifier(input)?;
    if let Some(after_space) = rest.strip_prefix(' ') {
        let (rest, ty) = ch_type(after_space)?;
        Ok((rest, (Some(name.to_owned()), ty)))
    } else {
        // No space after identifier, so re-parse as a type
        let (rest, ty) = ch_type(input)?;
        Ok((rest, (None, ty)))
    }
}

/// Parses a complete ClickHouse type.
///
/// Nom parsers return `(rest, output)` where `rest` is the remaining unparsed input.
/// For example, parsing `"Array(String)"`:
///   - `identifier` consumes `"Array"`, returns `rest = "(String)"`, `name = "Array"`
///   - The `"Array"` match arm then parses `rest` with `parens(ch_type)`
fn ch_type(input: &str) -> IResult<&str, ClickHouseType> {
    let (rest, name) = identifier(input)?;

    match name {
        // Wrapper types
        "Nullable" => parens(ch_type)
            .map(|t| ClickHouseType::Nullable(Box::new(t)))
            .parse(rest),
        "LowCardinality" => parens(ch_type)
            .map(|t| ClickHouseType::LowCardinality(Box::new(t)))
            .parse(rest),
        "Array" => parens(ch_type)
            .map(|t| ClickHouseType::Array(Box::new(t)))
            .parse(rest),
        "Map" => parens(separated_pair(ch_type, tag(", "), ch_type))
            .map(|(k, v)| ClickHouseType::Map(Box::new(k), Box::new(v)))
            .parse(rest),
        "Tuple" => parens(separated_list0(tag(", "), tuple_element))
            .map(ClickHouseType::Tuple)
            .parse(rest),

        // Numeric types
        "Int8" => Ok((rest, ClickHouseType::Int8)),
        "Int16" => Ok((rest, ClickHouseType::Int16)),
        "Int32" => Ok((rest, ClickHouseType::Int32)),
        "Int64" => Ok((rest, ClickHouseType::Int64)),
        "UInt8" => Ok((rest, ClickHouseType::UInt8)),
        "UInt16" => Ok((rest, ClickHouseType::UInt16)),
        "UInt32" => Ok((rest, ClickHouseType::UInt32)),
        "UInt64" => Ok((rest, ClickHouseType::UInt64)),
        "Float32" => Ok((rest, ClickHouseType::Float32)),
        "Float64" => Ok((rest, ClickHouseType::Float64)),
        "Bool" => Ok((rest, ClickHouseType::Bool)),

        // String types
        "String" => Ok((rest, ClickHouseType::String)),
        "UUID" => Ok((rest, ClickHouseType::Uuid)),
        "IPv4" => Ok((rest, ClickHouseType::IPv4)),
        "IPv6" => Ok((rest, ClickHouseType::IPv6)),
        "FixedString" => parens(parse_u32)
            .map(ClickHouseType::FixedString)
            .parse(rest),

        // Date/time types
        "Date" | "Date32" => Ok((rest, ClickHouseType::Date)),
        "DateTime" => Ok((rest, ClickHouseType::DateTime)),
        "DateTime64" => {
            let tz = delimited(char('\''), take_till(|c| c == '\''), char('\''));
            parens(terminated(parse_u8, opt(preceded(tag(", "), tz))))
                .map(|p| ClickHouseType::DateTime64 { precision: p })
                .parse(rest)
        }

        // Decimal types
        "Decimal" => parens(separated_pair(parse_u8, tag(", "), parse_i8))
            .map(|(precision, scale)| ClickHouseType::Decimal { precision, scale })
            .parse(rest),
        "Decimal32" => parens(parse_i8)
            .map(|scale| ClickHouseType::Decimal {
                precision: DECIMAL32_PRECISION,
                scale,
            })
            .parse(rest),
        "Decimal64" => parens(parse_i8)
            .map(|scale| ClickHouseType::Decimal {
                precision: DECIMAL64_PRECISION,
                scale,
            })
            .parse(rest),
        "Decimal128" => parens(parse_i8)
            .map(|scale| ClickHouseType::Decimal {
                precision: DECIMAL128_PRECISION,
                scale,
            })
            .parse(rest),
        "Decimal256" => parens(parse_i8)
            .map(|scale| ClickHouseType::Decimal {
                precision: DECIMAL256_PRECISION,
                scale,
            })
            .parse(rest),

        _ => Err(nom::Err::Error(Error::new(input, ErrorKind::Tag))),
    }
}

impl FromStr for ClickHouseType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        all_consuming(ch_type)
            .parse(s)
            .map(|(_, parsed)| parsed)
            .map_err(|e| format!("Failed to parse ClickHouse type '{s}': {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Helper function for tests
    fn convert_type(s: &str) -> Result<(DataType, bool), String> {
        (&ClickHouseType::from_str(s)?).try_into()
    }

    #[test]
    fn test_clickhouse_type_mapping() {
        assert_eq!(convert_type("String").unwrap(), (DataType::Utf8, false));
        assert_eq!(convert_type("Int64").unwrap(), (DataType::Int64, false));
        assert_eq!(convert_type("Float64").unwrap(), (DataType::Float64, false));
        assert_eq!(convert_type("Bool").unwrap(), (DataType::Boolean, false));
        assert_eq!(
            convert_type("DateTime").unwrap(),
            (DataType::Timestamp(TimeUnit::Second, None), false)
        );
    }

    #[test]
    fn test_datetime64_precision_mapping() {
        assert_eq!(
            convert_type("DateTime64(0)").unwrap(),
            (DataType::Timestamp(TimeUnit::Second, None), false)
        );
        assert_eq!(
            convert_type("DateTime64(3)").unwrap(),
            (DataType::Timestamp(TimeUnit::Millisecond, None), false)
        );
        assert_eq!(
            convert_type("DateTime64(6)").unwrap(),
            (DataType::Timestamp(TimeUnit::Microsecond, None), false)
        );
        assert_eq!(
            convert_type("DateTime64(9)").unwrap(),
            (DataType::Timestamp(TimeUnit::Nanosecond, None), false)
        );
        // Test with timezones (ignored)
        assert_eq!(
            convert_type("DateTime64(9, 'UTC')").unwrap(),
            (DataType::Timestamp(TimeUnit::Nanosecond, None), false)
        );
        assert_eq!(
            convert_type("DateTime64(6, 'America/New_York')").unwrap(),
            (DataType::Timestamp(TimeUnit::Microsecond, None), false)
        );
        // Edge cases
        assert_eq!(
            convert_type("DateTime64(1)").unwrap(),
            (DataType::Timestamp(TimeUnit::Millisecond, None), false)
        );
        assert_eq!(
            convert_type("DateTime64(4)").unwrap(),
            (DataType::Timestamp(TimeUnit::Microsecond, None), false)
        );
        assert_eq!(
            convert_type("DateTime64(7)").unwrap(),
            (DataType::Timestamp(TimeUnit::Nanosecond, None), false)
        );
    }

    #[test]
    fn test_nullable_type_mapping() {
        assert_eq!(convert_type("String").unwrap(), (DataType::Utf8, false));
        assert_eq!(
            convert_type("Nullable(String)").unwrap(),
            (DataType::Utf8, true)
        );
        assert_eq!(
            convert_type("Nullable(Int64)").unwrap(),
            (DataType::Int64, true)
        );
        assert_eq!(
            convert_type("Nullable(Float64)").unwrap(),
            (DataType::Float64, true)
        );
    }

    #[test]
    fn test_lowcardinality_type_mapping() {
        assert_eq!(
            convert_type("LowCardinality(String)").unwrap(),
            (DataType::Utf8, false)
        );
        assert_eq!(
            convert_type("LowCardinality(FixedString(10))").unwrap(),
            (DataType::Utf8, false)
        );
        assert_eq!(
            convert_type("LowCardinality(Nullable(String))").unwrap(),
            (DataType::Utf8, true)
        );
    }

    #[test]
    fn test_decimal_type_mapping() {
        // Decimal(P, S)
        assert_eq!(
            convert_type("Decimal(10, 2)").unwrap(),
            (DataType::Decimal128(10, 2), false)
        );
        assert_eq!(
            convert_type("Decimal(38, 6)").unwrap(),
            (DataType::Decimal128(38, 6), false)
        );
        assert_eq!(
            convert_type("Decimal(50, 10)").unwrap(),
            (DataType::Decimal256(50, 10), false)
        );

        // Decimal32(S) - precision 9
        assert_eq!(
            convert_type("Decimal32(2)").unwrap(),
            (DataType::Decimal128(9, 2), false)
        );

        // Decimal64(S) - precision 18
        assert_eq!(
            convert_type("Decimal64(4)").unwrap(),
            (DataType::Decimal128(18, 4), false)
        );

        // Decimal128(S) - precision 38
        assert_eq!(
            convert_type("Decimal128(10)").unwrap(),
            (DataType::Decimal128(38, 10), false)
        );

        // Decimal256(S) - precision 76
        assert_eq!(
            convert_type("Decimal256(20)").unwrap(),
            (DataType::Decimal256(76, 20), false)
        );

        // Nullable
        assert_eq!(
            convert_type("Nullable(Decimal(18, 6))").unwrap(),
            (DataType::Decimal128(18, 6), true)
        );
    }

    #[test]
    fn test_array_type() {
        let (data_type, is_nullable) = convert_type("Array(Int32)").unwrap();
        assert!(!is_nullable);
        match data_type {
            DataType::List(field) => {
                assert_eq!(field.data_type(), &DataType::Int32);
                assert!(!field.is_nullable());
            }
            _ => panic!("Expected List type"),
        }
    }

    #[test]
    fn test_tuple_type() {
        let (data_type, is_nullable) = convert_type("Tuple(String, Int64)").unwrap();
        assert!(!is_nullable);
        match data_type {
            DataType::Struct(fields) => {
                assert_eq!(fields.len(), 2);
                assert_eq!(fields[0].data_type(), &DataType::Utf8);
                assert_eq!(fields[1].data_type(), &DataType::Int64);
            }
            _ => panic!("Expected Struct type"),
        }
    }

    #[test]
    fn test_map_type() {
        let (data_type, is_nullable) = convert_type("Map(String, Int64)").unwrap();
        assert!(!is_nullable);
        assert!(matches!(data_type, DataType::Map(_, _)));
    }

    #[test]
    fn test_uuid_type_mapping() {
        assert_eq!(convert_type("UUID").unwrap(), (DataType::Utf8, false));
        assert_eq!(
            convert_type("Nullable(UUID)").unwrap(),
            (DataType::Utf8, true)
        );
        assert_eq!(
            convert_type("LowCardinality(Nullable(UUID))").unwrap(),
            (DataType::Utf8, true)
        );
    }

    #[test]
    fn test_ip_type_mapping() {
        assert_eq!(convert_type("IPv4").unwrap(), (DataType::Utf8, false));
        assert_eq!(
            convert_type("IPv6").unwrap(),
            (DataType::FixedSizeBinary(16), false)
        );
        assert_eq!(
            convert_type("Nullable(IPv4)").unwrap(),
            (DataType::Utf8, true)
        );
        assert_eq!(
            convert_type("LowCardinality(Nullable(IPv6))").unwrap(),
            (DataType::FixedSizeBinary(16), true)
        );
    }

    #[test]
    fn test_ipv6_fields_are_marked() {
        let is_marked = |field: &Field| {
            field
                .metadata()
                .get(IP_ADDRESS_FIELD_METADATA_KEY)
                .is_some_and(|v| v == "true")
        };
        let ip_type = |s: &str| ClickHouseType::from_str(s).unwrap();

        let field = ip_type("Nullable(IPv6)").to_field("addr").unwrap();
        assert!(field.is_nullable());
        assert!(is_marked(&field));
        assert!(!is_marked(&ip_type("IPv4").to_field("addr").unwrap()));
        assert!(!is_marked(&ip_type("String").to_field("s").unwrap()));

        // IPv6 nested in containers is marked too.
        match ip_type("Array(IPv6)")
            .to_field("addrs")
            .unwrap()
            .data_type()
        {
            DataType::List(item) => assert!(is_marked(item)),
            other => panic!("Expected List type, got {other:?}"),
        }
        match ip_type("Tuple(a IPv6, b String)")
            .to_field("t")
            .unwrap()
            .data_type()
        {
            DataType::Struct(fields) => {
                assert!(is_marked(&fields[0]));
                assert!(!is_marked(&fields[1]));
            }
            other => panic!("Expected Struct type, got {other:?}"),
        }
        match ip_type("Map(String, IPv6)")
            .to_field("m")
            .unwrap()
            .data_type()
        {
            DataType::Map(entries, _) => match entries.data_type() {
                DataType::Struct(fields) => assert!(is_marked(&fields[1])),
                other => panic!("Expected Struct entries, got {other:?}"),
            },
            other => panic!("Expected Map type, got {other:?}"),
        }
        match ip_type("Map(IPv6, String)")
            .to_field("m")
            .unwrap()
            .data_type()
        {
            DataType::Map(entries, _) => match entries.data_type() {
                DataType::Struct(fields) => {
                    assert_eq!(fields[0].data_type(), &DataType::FixedSizeBinary(16));
                    assert!(!fields[0].is_nullable());
                    assert!(is_marked(&fields[0]));
                    assert!(!is_marked(&fields[1]));
                }
                other => panic!("Expected Struct entries, got {other:?}"),
            },
            other => panic!("Expected Map type, got {other:?}"),
        }
    }

    #[test]
    fn test_unknown_type_fails() {
        let result = convert_type("UnknownType");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_primitives() {
        assert_eq!("String".parse(), Ok(ClickHouseType::String));
        assert_eq!("Int64".parse(), Ok(ClickHouseType::Int64));
        assert_eq!(
            "DateTime64(3)".parse(),
            Ok(ClickHouseType::DateTime64 { precision: 3 })
        );
    }

    #[test]
    fn test_parse_nullable() {
        assert_eq!(
            "Nullable(String)".parse(),
            Ok(ClickHouseType::Nullable(Box::new(ClickHouseType::String)))
        );
        assert_eq!(
            "Nullable(Int64)".parse(),
            Ok(ClickHouseType::Nullable(Box::new(ClickHouseType::Int64)))
        );
    }

    #[test]
    fn test_parse_lowcardinality() {
        assert_eq!(
            "LowCardinality(String)".parse(),
            Ok(ClickHouseType::LowCardinality(Box::new(
                ClickHouseType::String
            )))
        );
        assert_eq!(
            "LowCardinality(Nullable(String))".parse(),
            Ok(ClickHouseType::LowCardinality(Box::new(
                ClickHouseType::Nullable(Box::new(ClickHouseType::String))
            )))
        );
    }

    #[test]
    fn test_is_nullable() {
        assert!(!ClickHouseType::from_str("String").unwrap().is_nullable());
        assert!(
            ClickHouseType::from_str("Nullable(String)")
                .unwrap()
                .is_nullable()
        );
        assert!(
            ClickHouseType::from_str("LowCardinality(Nullable(String))")
                .unwrap()
                .is_nullable()
        );
        assert!(
            !ClickHouseType::from_str("LowCardinality(String)")
                .unwrap()
                .is_nullable()
        );
    }

    #[test]
    fn test_array_type_parsing() {
        let (dtype, nullable) = convert_type("Array(Int32)").unwrap();
        assert!(matches!(dtype, DataType::List(_)));
        assert!(!nullable);

        // Nested array
        let (dtype, _) = convert_type("Array(Array(String))").unwrap();
        if let DataType::List(inner) = dtype {
            assert!(matches!(inner.data_type(), DataType::List(_)));
        } else {
            panic!("Expected List type");
        }

        // Nullable array
        let (_, nullable) = convert_type("Nullable(Array(Int64))").unwrap();
        assert!(nullable);
    }

    #[test]
    fn test_tuple_type_parsing() {
        let (dtype, _) = convert_type("Tuple(String, Int64)").unwrap();
        if let DataType::Struct(fields) = dtype {
            assert_eq!(fields.len(), 2);
            assert_eq!(fields[0].name(), "f0");
            assert_eq!(fields[1].name(), "f1");
        } else {
            panic!("Expected Struct type");
        }

        // Nested tuple
        let (dtype, _) = convert_type("Tuple(Int32, Tuple(String, Float64))").unwrap();
        if let DataType::Struct(fields) = dtype {
            assert_eq!(fields.len(), 2);
            assert!(matches!(fields[1].data_type(), DataType::Struct(_)));
        } else {
            panic!("Expected Struct type");
        }
    }

    #[test]
    fn test_map_type_parsing() {
        let (dtype, _) = convert_type("Map(String, Int64)").unwrap();
        assert!(matches!(dtype, DataType::Map(_, _)));

        // Map with complex value
        let (dtype, _) = convert_type("Map(String, Array(Int32))").unwrap();
        if let DataType::Map(entries, _) = dtype
            && let DataType::Struct(fields) = entries.data_type()
        {
            assert!(matches!(fields[1].data_type(), DataType::List(_)));
        }

        // Non-string key should error
        let result = convert_type("Map(Int32, String)");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .contains("Map keys must be String or IPv6")
        );
    }

    #[test]
    fn test_complex_nested_types() {
        // Array of tuples
        let (dtype, _) = convert_type("Array(Tuple(String, Int64))").unwrap();
        if let DataType::List(inner) = dtype {
            assert!(matches!(inner.data_type(), DataType::Struct(_)));
        } else {
            panic!("Expected List type");
        }

        // Tuple with array and map
        let (dtype, _) = convert_type("Tuple(Array(Int32), Map(String, Float64))").unwrap();
        if let DataType::Struct(fields) = dtype {
            assert_eq!(fields.len(), 2);
            assert!(matches!(fields[0].data_type(), DataType::List(_)));
            assert!(matches!(fields[1].data_type(), DataType::Map(_, _)));
        } else {
            panic!("Expected Struct type");
        }

        // Map with tuple values
        let (dtype, _) = convert_type("Map(String, Tuple(Int64, String))").unwrap();
        if let DataType::Map(entries, _) = dtype
            && let DataType::Struct(fields) = entries.data_type()
        {
            assert!(matches!(fields[1].data_type(), DataType::Struct(_)));
        }
    }

    #[test]
    fn test_named_tuple_fields() {
        let (dtype, _) = convert_type("Tuple(category String, tag String)").unwrap();
        if let DataType::Struct(fields) = dtype {
            assert_eq!(fields.len(), 2);
            assert_eq!(fields[0].name(), "category");
            assert_eq!(fields[1].name(), "tag");
        } else {
            panic!("Expected Struct type");
        }

        // Array of named tuples
        let (dtype, _) = convert_type("Array(Tuple(category String, tag String))").unwrap();
        if let DataType::List(inner) = dtype {
            if let DataType::Struct(fields) = inner.data_type() {
                assert_eq!(fields[0].name(), "category");
                assert_eq!(fields[1].name(), "tag");
            } else {
                panic!("Expected Struct type inside List");
            }
        } else {
            panic!("Expected List type");
        }

        // Named tuple with complex types
        let (dtype, _) =
            convert_type("Tuple(items Array(Int32), metadata Map(String, String))").unwrap();
        if let DataType::Struct(fields) = dtype {
            assert_eq!(fields[0].name(), "items");
            assert_eq!(fields[1].name(), "metadata");
            assert!(matches!(fields[0].data_type(), DataType::List(_)));
            assert!(matches!(fields[1].data_type(), DataType::Map(_, _)));
        } else {
            panic!("Expected Struct type");
        }
    }
}
