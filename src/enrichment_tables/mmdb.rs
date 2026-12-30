//! Handles enrichment tables for `type = mmdb`.
//! Enrichment data is loaded from any database in [MaxMind][maxmind] format.
//!
//! [maxmind]: https://maxmind.com
use std::{fs, net::IpAddr, path::PathBuf, sync::Arc, time::SystemTime};

use maxminddb::{MaxMindDbError, Reader};
use vector_lib::{
    configurable::configurable_component,
    enrichment::{Case, Condition, Error, IndexHandle, Table},
};
use vrl::value::{ObjectMap, Value};

use crate::config::{EnrichmentTableConfig, GenerateConfig};

/// Configuration for the `mmdb` enrichment table.
#[derive(Clone, Debug, Eq, PartialEq)]
#[configurable_component(enrichment_table("mmdb"))]
pub struct MmdbConfig {
    /// Path to the [MaxMind][maxmind] database
    ///
    /// [maxmind]: https://maxmind.com
    pub path: PathBuf,
}

impl GenerateConfig for MmdbConfig {
    fn generate_config() -> serde_json::Value {
        serde_json::to_value(Self {
            path: "/path/to/GeoLite2-City.mmdb".into(),
        })
        .unwrap()
    }
}

impl EnrichmentTableConfig for MmdbConfig {
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Preserve the async trait interface and when its body runs"
    )]
    async fn build(
        &self,
        _: &crate::config::GlobalOptions,
        _: Option<Box<dyn std::any::Any + Send + Sync>>,
    ) -> crate::Result<Box<dyn Table + Send + Sync>> {
        Ok(Box::new(Mmdb::new(self.clone())?))
    }
}

#[derive(Clone)]
/// A struct that implements [`vector_lib::enrichment::Table`] to handle loading enrichment data from a `MaxMind` database.
pub struct Mmdb {
    config: MmdbConfig,
    dbreader: Arc<maxminddb::Reader<Vec<u8>>>,
    last_modified: SystemTime,
}

impl Mmdb {
    /// Creates a new Mmdb struct from the provided config.
    ///
    /// # Errors
    ///
    /// Returns an error if the database file cannot be opened or parsed, a test lookup against
    /// the database fails or its result cannot be decoded, or the file's modification time
    /// cannot be read.
    pub fn new(config: MmdbConfig) -> crate::Result<Self> {
        let dbreader = Arc::new(Reader::open_readfile(&config.path)?);

        // Check if we can read database with dummy Ip.
        let ip = IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED);
        let result = dbreader.lookup(ip)?.decode::<ObjectMap>().map(|_| ());

        match result {
            Ok(()) => Ok(Mmdb {
                last_modified: fs::metadata(&config.path)?.modified()?,
                dbreader,
                config,
            }),
            Err(error) => Err(error.into()),
        }
    }

    fn lookup(&self, ip: IpAddr, select: Option<&[String]>) -> Result<Option<ObjectMap>, Error> {
        let result = match self.dbreader.lookup(ip) {
            Ok(result) => result,
            // Looking up an IPv6 address in an IPv4-only database returns InvalidInput;
            // treat that as a miss rather than a runtime error.
            Err(MaxMindDbError::InvalidInput { .. }) => return Ok(None),
            Err(error) => {
                return Err(Error::FailedToDecodeValue {
                    details: error.to_string(),
                });
            }
        };

        let Some(data) =
            result
                .decode::<ObjectMap>()
                .map_err(|error| Error::FailedToDecodeValue {
                    details: error.to_string(),
                })?
        else {
            return Ok(None);
        };

        if let Some(fields) = select {
            let mut filtered = Value::from(ObjectMap::new());
            let mut data_value = Value::from(data);
            for field in fields {
                // Unparseable field names in the caller's `select` list are
                // skipped: this matches the pre-migration behavior where the
                // JIT `&str` path parser failed to iterate and the field was
                // omitted from the output entirely.
                let Ok(field_path) = vrl::path::parse_value_path(field) else {
                    continue;
                };
                filtered.insert(
                    &field_path,
                    data_value.remove(&field_path, false).unwrap_or(Value::Null),
                );
            }
            Ok(filtered.into_object())
        } else {
            Ok(Some(data))
        }
    }
}

impl Table for Mmdb {
    /// Search the enrichment table data with the given condition.
    /// All conditions must match (AND).
    ///
    /// # Errors
    /// Errors if no rows, or more than 1 row is found.
    fn find_table_row<'a>(
        &self,
        case: Case,
        condition: &'a [Condition<'a>],
        select: Option<&[String]>,
        wildcard: Option<&Value>,
        index: Option<IndexHandle>,
    ) -> Result<ObjectMap, Error> {
        let mut rows = self.find_table_rows(case, condition, select, wildcard, index)?;

        match rows.pop() {
            Some(row) if rows.is_empty() => Ok(row),
            Some(_) => Err(Error::MoreThanOneRowFound),
            None => Err(Error::NoRowsFound),
        }
    }

    /// Search the enrichment table data with the given condition.
    /// All conditions must match (AND).
    /// Can return multiple matched records
    fn find_table_rows<'a>(
        &self,
        _: Case,
        condition: &'a [Condition<'a>],
        select: Option<&[String]>,
        _wildcard: Option<&Value>,
        _: Option<IndexHandle>,
    ) -> Result<Vec<ObjectMap>, Error> {
        match condition.first() {
            Some(_) if condition.len() > 1 => Err(Error::OnlyOneConditionAllowed),
            Some(Condition::Equals { value, .. }) => {
                let ip = value
                    .to_string_lossy()
                    .parse::<IpAddr>()
                    .map_err(|source| Error::InvalidAddress { source })?;
                Ok(self
                    .lookup(ip, select)?
                    .map(|values| vec![values])
                    .unwrap_or_default())
            }
            Some(_) => Err(Error::OnlyEqualityConditionAllowed),
            None => Err(Error::MissingCondition { kind: "IP" }),
        }
    }

    /// Hints to the enrichment table what data is going to be searched to allow it to index the
    /// data in advance.
    ///
    /// # Errors
    /// Errors if the fields are not in the table.
    fn add_index(&mut self, _: Case, fields: &[&str]) -> Result<IndexHandle, Error> {
        match fields.len() {
            0 => Err(Error::MissingRequiredField { field: "IP" }),
            1 => Ok(IndexHandle(0)),
            _ => Err(Error::OnlyOneFieldAllowed),
        }
    }

    /// Returns a list of the field names that are in each index
    fn index_fields(&self) -> Vec<(Case, Vec<String>)> {
        Vec::new()
    }

    /// Returns true if the underlying data has changed and the table needs reloading.
    fn needs_reload(&self) -> bool {
        matches!(fs::metadata(&self.config.path)
            .and_then(|metadata| metadata.modified()),
            Ok(modified) if modified != self.last_modified)
    }
}

impl std::fmt::Debug for Mmdb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Maxmind database {})", self.config.path.display())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use vrl::value::Value;

    use super::*;

    #[test]
    fn needs_reload_on_mtime_change_in_either_direction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.mmdb");
        fs::copy("tests/data/GeoIP2-City-Test.mmdb", &path).unwrap();

        let table = Mmdb::new(MmdbConfig { path: path.clone() }).unwrap();
        assert!(!table.needs_reload());

        let set_mtime = |time: SystemTime| {
            fs::File::options()
                .write(true)
                .open(&path)
                .and_then(|f| f.set_modified(time))
                .unwrap();
        };
        let loaded = table.last_modified;

        // wall clock stepped backwards before the file was rewritten
        set_mtime(loaded - Duration::from_secs(300));
        assert!(table.needs_reload());

        set_mtime(loaded + Duration::from_secs(300));
        assert!(table.needs_reload());

        set_mtime(loaded);
        assert!(!table.needs_reload());
    }

    #[test]
    fn city_partial_lookup() {
        let values = find_select(
            "2.125.160.216",
            "tests/data/GeoIP2-City-Test.mmdb",
            Some(&[
                "location.latitude".to_string(),
                "location.longitude".to_string(),
            ]),
        )
        .unwrap();

        let mut expected = ObjectMap::new();
        expected.insert(
            "location".into(),
            ObjectMap::from([
                ("latitude".into(), Value::from(51.75)),
                ("longitude".into(), Value::from(-1.25)),
            ])
            .into(),
        );

        assert_eq!(values, expected);
    }

    #[test]
    fn city_partial_lookup_skips_unparseable_selects() {
        // An unparseable path in the select list is silently dropped from the
        // output rather than surfacing as a null-valued literal field.
        let values = find_select(
            "2.125.160.216",
            "tests/data/GeoIP2-City-Test.mmdb",
            Some(&[
                "location.latitude".to_string(),
                "not a valid path".to_string(),
            ]),
        )
        .unwrap();

        let mut expected = ObjectMap::new();
        expected.insert(
            "location".into(),
            ObjectMap::from([("latitude".into(), Value::from(51.75))]).into(),
        );

        assert_eq!(values, expected);
    }

    #[test]
    fn isp_lookup() {
        let values = find("208.192.1.2", "tests/data/GeoIP2-ISP-Test.mmdb").unwrap();

        let mut expected = ObjectMap::new();
        expected.insert("autonomous_system_number".into(), 701i64.into());
        expected.insert(
            "autonomous_system_organization".into(),
            "MCI Communications Services, Inc. d/b/a Verizon Business".into(),
        );
        expected.insert("isp".into(), "Verizon Business".into());
        expected.insert("organization".into(), "Verizon Business".into());

        assert_eq!(values, expected);
    }

    #[test]
    fn connection_type_lookup_success() {
        let values = find(
            "201.243.200.1",
            "tests/data/GeoIP2-Connection-Type-Test.mmdb",
        )
        .unwrap();

        let mut expected = ObjectMap::new();
        expected.insert("connection_type".into(), "Corporate".into());

        assert_eq!(values, expected);
    }

    #[test]
    fn lookup_missing() {
        let values = find("10.1.12.1", "tests/data/custom-type.mmdb");

        assert!(values.is_none());
    }

    #[test]
    fn custom_mmdb_type() {
        let values = find("208.192.1.2", "tests/data/custom-type.mmdb").unwrap();

        let mut expected = ObjectMap::new();
        expected.insert("hostname".into(), "custom".into());
        expected.insert(
            "nested".into(),
            ObjectMap::from([
                ("hostname".into(), "custom".into()),
                ("original_cidr".into(), "208.192.1.2/24".into()),
            ])
            .into(),
        );

        assert_eq!(values, expected);
    }

    fn build_ipv4_mmdb(database_type: &str, data_section: &[u8], root_offset: usize) -> Vec<u8> {
        let mut buf = Vec::new();
        // 1-node 24-bit search tree: left (0.0.0.0/1) = no data (1), right (128.0.0.0/1) = root.
        let right = u32::try_from(1 + 16 + root_offset).unwrap();
        buf.extend_from_slice(&[0x00, 0x00, 0x01]);
        buf.extend_from_slice(&right.to_be_bytes()[1..]);
        // 16-byte data section separator.
        buf.extend_from_slice(&[0u8; 16]);
        buf.extend_from_slice(data_section);
        // Metadata marker and map.
        buf.extend_from_slice(b"\xab\xcd\xefMaxMind.com");
        let push_str = |b: &mut Vec<u8>, s: &str| {
            assert!(s.len() < 29);
            b.push(0x40 | u8::try_from(s.len()).unwrap());
            b.extend_from_slice(s.as_bytes());
        };
        buf.push(0xE8); // 8-entry map
        push_str(&mut buf, "node_count");
        buf.extend_from_slice(&[0xC1, 1]); // uint32(1)
        push_str(&mut buf, "record_size");
        buf.extend_from_slice(&[0xA1, 24]); // uint16(24)
        push_str(&mut buf, "ip_version");
        buf.extend_from_slice(&[0xA1, 4]); // uint16(4)
        push_str(&mut buf, "database_type");
        push_str(&mut buf, database_type);
        push_str(&mut buf, "binary_format_major_version");
        buf.extend_from_slice(&[0xA1, 2]); // uint16(2)
        push_str(&mut buf, "binary_format_minor_version");
        buf.push(0xA0); // uint16(0)
        push_str(&mut buf, "build_epoch");
        buf.extend_from_slice(&[0x00, 0x02]); // uint64(0)
        push_str(&mut buf, "description");
        buf.push(0xE0); // empty map
        buf
    }

    #[test]
    fn decode_limit_error_is_reported_and_ipv6_in_ipv4_db_is_miss() {
        // Build a 17-level pointer-doubling array (2^17 = 131,072 > 65,536 values).
        let mut data = Vec::new();
        // Leaf: 2-element array [1u16, 1u16].
        let mut prev_offset = data.len();
        data.extend_from_slice(&[0x02, 0x04, 0xA1, 1, 0xA1, 1]);
        let encode_ptr = |off: usize| -> [u8; 2] {
            assert!(off < 2048);
            [
                0x20 | u8::try_from(off >> 8).unwrap(),
                u8::try_from(off & 0xff).unwrap(),
            ]
        };
        for _ in 0..16 {
            let ptr = encode_ptr(prev_offset);
            prev_offset = data.len();
            data.extend_from_slice(&[0x02, 0x04, ptr[0], ptr[1], ptr[0], ptr[1]]);
        }
        // Root map: {"data": ptr(prev_offset)}.
        let root_offset = data.len();
        data.push(0xE1); // 1-entry map
        data.push(0x44); // 4-byte UTF-8 string
        data.extend_from_slice(b"data");
        data.extend_from_slice(&encode_ptr(prev_offset));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bomb.mmdb");
        fs::write(&path, build_ipv4_mmdb("custom", &data, root_offset)).unwrap();

        let table = Mmdb::new(MmdbConfig { path }).unwrap();

        let condition = [Condition::Equals {
            field: "ip",
            value: "128.0.0.1".into(),
        }];
        let err = table
            .find_table_rows(Case::Insensitive, &condition, None, None, None)
            .unwrap_err();
        assert!(
            matches!(err, Error::FailedToDecodeValue { ref details } if details.contains("resource limit exceeded")),
            "expected resource limit decode error, got: {err:?}"
        );

        let row_err = table
            .find_table_row(
                Case::Insensitive,
                &condition,
                Some(&["data".to_string()]),
                None,
                None,
            )
            .unwrap_err();
        assert!(
            matches!(row_err, Error::FailedToDecodeValue { ref details } if details.contains("resource limit exceeded")),
            "expected resource limit decode error from find_table_row, got: {row_err:?}"
        );

        // IPv6 lookup in an IPv4-only DB returns a miss, not an error.
        let ipv6_condition = [Condition::Equals {
            field: "ip",
            value: "::1".into(),
        }];
        let rows = table
            .find_table_rows(Case::Insensitive, &ipv6_condition, None, None, None)
            .unwrap();
        assert_eq!(rows, Vec::<ObjectMap>::new());
    }

    fn find(ip: &str, database: &str) -> Option<ObjectMap> {
        find_select(ip, database, None)
    }

    fn find_select(ip: &str, database: &str, select: Option<&[String]>) -> Option<ObjectMap> {
        Mmdb::new(MmdbConfig {
            path: database.into(),
        })
        .unwrap()
        .find_table_rows(
            Case::Insensitive,
            &[Condition::Equals {
                field: "ip",
                value: ip.into(),
            }],
            select,
            None,
            None,
        )
        .unwrap()
        .pop()
    }
}
