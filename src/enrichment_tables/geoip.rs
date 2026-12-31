//! Handles enrichment tables for `type = geoip`.
//! Enrichment data is loaded from one of the `MaxMind` `GeoIP` databases,
//! [MaxMind GeoIP2][maxmind] or [GeoLite2 binary city database][geolite].
//!
//! [maxmind]: https://dev.maxmind.com/geoip/geoip2/downloadable
//! [geolite]: https://dev.maxmind.com/geoip/geoip2/geolite2/#Download_Access
use std::{fs, net::IpAddr, path::PathBuf, sync::Arc, time::SystemTime};

use maxminddb::{
    MaxMindDbError, Reader,
    geoip2::{AnonymousIp, City, ConnectionType, Isp, Names},
};
use ordered_float::NotNan;
use serde::Deserialize;
use vector_lib::{
    configurable::configurable_component,
    enrichment::{Case, Condition, Error, IndexHandle, Table},
};
use vrl::value::{ObjectMap, Value};

use crate::config::{EnrichmentTableConfig, GenerateConfig};

// MaxMind GeoIP database files have a type field we can use to recognize specific
// products. If it is an unknown type, an error will be returned.
#[derive(Copy, Clone, Debug)]
#[allow(missing_docs)]
pub enum DatabaseKind {
    Asn,
    Isp,
    ConnectionType,
    City,
    AnonymousIp,
}

impl TryFrom<&str> for DatabaseKind {
    type Error = ();

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "GeoLite2-ASN" => Ok(Self::Asn),
            "GeoIP2-ISP" => Ok(Self::Isp),
            "GeoIP2-Connection-Type" => Ok(Self::ConnectionType),
            "GeoIP2-City" | "GeoLite2-City" => Ok(Self::City),
            "GeoIP2-Anonymous-IP" => Ok(Self::AnonymousIp),
            _ => Err(()),
        }
    }
}

/// Configuration for the `geoip` enrichment table.
#[derive(Clone, Debug, Eq, PartialEq)]
#[configurable_component(enrichment_table("geoip"))]
pub struct GeoipConfig {
    /// Path to the [MaxMind GeoIP2][geoip2] or [GeoLite2 binary city database file][geolite2]
    /// (**GeoLite2-City.mmdb**).
    ///
    /// Other databases, such as the country database, are not supported.
    /// `mmdb` enrichment table can be used for other databases.
    ///
    /// [geoip2]: https://dev.maxmind.com/geoip/geoip2/downloadable
    /// [geolite2]: https://dev.maxmind.com/geoip/geoip2/geolite2/#Download_Access
    pub path: PathBuf,

    /// The locale to use when querying the database.
    ///
    /// `MaxMind` includes localized versions of some of the fields within their database, such as
    /// country name. This setting can control which of those localized versions are returned by the
    /// transform.
    ///
    /// More information on which portions of the geolocation data are localized, and what languages
    /// are available, can be found [here][locale_docs].
    ///
    /// [locale_docs]: https://support.maxmind.com/hc/en-us/articles/4414877149467-IP-Geolocation-Data#h_01FRRGRYTGZB29ERDBZCX3MR8Q
    #[serde(default = "default_locale")]
    pub locale: String,
}

fn default_locale() -> String {
    // Valid locales at the time of writing are: "de”, "en", “es”, “fr”, “ja”, “pt-BR”, “ru”, and
    // “zh-CN”.
    //
    // More information, including the up-to-date list of locales, can be found at
    // https://dev.maxmind.com/geoip/docs/databases/city-and-country?lang=en.

    // TODO: could we detect the system locale and use that as the default locale if it matches one
    // of the available locales in the dataset, and then fallback to "en" otherwise?
    "en".to_string()
}

impl GenerateConfig for GeoipConfig {
    fn generate_config() -> serde_json::Value {
        serde_json::to_value(Self {
            path: "/path/to/GeoLite2-City.mmdb".into(),
            locale: default_locale(),
        })
        .unwrap()
    }
}

impl EnrichmentTableConfig for GeoipConfig {
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Preserve the async trait interface and when its body runs"
    )]
    async fn build(
        &self,
        _: &crate::config::GlobalOptions,
        _: Option<Box<dyn std::any::Any + Send + Sync>>,
    ) -> crate::Result<Box<dyn Table + Send + Sync>> {
        Ok(Box::new(Geoip::new(self.clone())?))
    }
}

#[derive(Clone)]
/// A struct that implements [`vector_lib::enrichment::Table`] to handle loading enrichment data from a `GeoIP` database.
pub struct Geoip {
    config: GeoipConfig,
    dbreader: Arc<maxminddb::Reader<Vec<u8>>>,
    dbkind: DatabaseKind,
    last_modified: SystemTime,
}

fn lookup_value<'de, A: Deserialize<'de>>(
    dbreader: &'de Reader<Vec<u8>>,
    address: IpAddr,
) -> Result<Option<(A, String)>, MaxMindDbError> {
    let result = match dbreader.lookup(address) {
        Ok(result) => result,
        // Looking up an IPv6 address in an IPv4-only database returns InvalidInput;
        // treat that as a miss rather than a runtime error.
        Err(MaxMindDbError::InvalidInput { .. }) => return Ok(None),
        Err(error) => return Err(error),
    };
    match result.decode::<A>()? {
        Some(data) => {
            let network = result.network()?.to_string();
            Ok(Some((data, network)))
        }
        None => Ok(None),
    }
}

impl Geoip {
    /// Creates a new `GeoIP` struct from the provided config.
    ///
    /// # Errors
    ///
    /// Returns an error if the database file cannot be opened or parsed, its database type is
    /// not supported by this table, a test lookup against the database fails, or the file's
    /// modification time cannot be read.
    pub fn new(config: GeoipConfig) -> crate::Result<Self> {
        let dbreader = Arc::new(Reader::open_readfile(&config.path)?);
        let dbkind =
            DatabaseKind::try_from(dbreader.metadata().database_type.as_str()).map_err(|()| {
                format!(
                    "Unsupported MMDB database type ({}). Use `mmdb` enrichment table instead.",
                    dbreader.metadata().database_type
                )
            })?;

        // Check if we can read database with dummy Ip.
        let ip = IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED);
        match dbkind {
            // Isp
            DatabaseKind::Asn | DatabaseKind::Isp => lookup_value::<Isp>(&dbreader, ip).map(|_| ()),
            DatabaseKind::ConnectionType => {
                lookup_value::<ConnectionType>(&dbreader, ip).map(|_| ())
            }
            DatabaseKind::City => lookup_value::<City>(&dbreader, ip).map(|_| ()),
            DatabaseKind::AnonymousIp => lookup_value::<AnonymousIp>(&dbreader, ip).map(|_| ()),
        }?;

        Ok(Geoip {
            last_modified: fs::metadata(&config.path)?.modified()?,
            dbreader,
            dbkind,
            config,
        })
    }

    fn lookup(&self, ip: IpAddr, select: Option<&[String]>) -> Result<Option<ObjectMap>, Error> {
        let mut map = ObjectMap::new();
        let mut add_field = |key: &str, value: Option<Value>| {
            if select.is_none_or(|fields| fields.iter().any(|field| field == key)) {
                map.insert(key.into(), value.unwrap_or(Value::Null));
            }
        };

        macro_rules! add_field {
            ($k:expr_2021, $v:expr_2021) => {
                add_field($k, $v.map(Into::into))
            };
        }

        let map_err = |error: MaxMindDbError| Error::FailedToDecodeValue {
            details: error.to_string(),
        };

        match self.dbkind {
            DatabaseKind::Asn | DatabaseKind::Isp => {
                let Some((data, network)) =
                    lookup_value::<Isp>(&self.dbreader, ip).map_err(map_err)?
                else {
                    return Ok(None);
                };

                add_field!("autonomous_system_number", data.autonomous_system_number);
                add_field!(
                    "autonomous_system_organization",
                    data.autonomous_system_organization
                );
                add_field!("isp", data.isp);
                add_field!("organization", data.organization);
                add_field!("network", Some(network));
            }
            DatabaseKind::City => {
                let Some((data, network)) =
                    lookup_value::<City>(&self.dbreader, ip).map_err(map_err)?
                else {
                    return Ok(None);
                };

                add_field!("city_name", self.take_translation(&data.city.names));

                add_field!("continent_code", data.continent.code);

                let country = data.country;
                add_field!("country_code", country.iso_code);
                add_field!("country_name", self.take_translation(&country.names));

                let location = data.location;
                add_field!("timezone", location.time_zone);
                add_field!(
                    "latitude",
                    location.latitude.map(|latitude| Value::Float(
                        NotNan::new(latitude).expect("latitude cannot be Nan")
                    ))
                );
                add_field!(
                    "longitude",
                    location
                        .longitude
                        .map(|longitude| NotNan::new(longitude).expect("longitude cannot be Nan"))
                );
                add_field!("metro_code", location.metro_code);

                // last subdivision is most specific per https://github.com/maxmind/GeoIP2-java/blob/39385c6ce645374039450f57208b886cf87ade47/src/main/java/com/maxmind/geoip2/model/AbstractCityResponse.java#L96-L107
                let subdivision = data.subdivisions.last();
                add_field!(
                    "region_name",
                    subdivision.map(|s| self.take_translation(&s.names))
                );

                add_field!(
                    "region_code",
                    subdivision.and_then(|subdivision| subdivision.iso_code)
                );
                add_field!("postal_code", data.postal.code);
                add_field!("network", Some(network));
            }
            DatabaseKind::ConnectionType => {
                let Some((data, network)) =
                    lookup_value::<ConnectionType>(&self.dbreader, ip).map_err(map_err)?
                else {
                    return Ok(None);
                };

                add_field!("connection_type", data.connection_type);
                add_field!("network", Some(network));
            }
            DatabaseKind::AnonymousIp => {
                let Some((data, network)) =
                    lookup_value::<AnonymousIp>(&self.dbreader, ip).map_err(map_err)?
                else {
                    return Ok(None);
                };

                add_field!("is_anonymous", data.is_anonymous);
                add_field!("is_anonymous_vpn", data.is_anonymous_vpn);
                add_field!("is_hosting_provider", data.is_hosting_provider);
                add_field!("is_public_proxy", data.is_public_proxy);
                add_field!("is_residential_proxy", data.is_residential_proxy);
                add_field!("is_tor_exit_node", data.is_tor_exit_node);
                add_field!("network", Some(network));
            }
        }

        Ok(Some(map))
    }

    fn take_translation<'a>(&self, translations: &'a Names<'a>) -> Option<&'a str> {
        match self.config.locale.as_ref() {
            "en" => translations.english,
            "de" => translations.german,
            "es" => translations.spanish,
            "fr" => translations.french,
            "ja" => translations.japanese,
            "pt-BR" => translations.brazilian_portuguese,
            "ru" => translations.russian,
            "zh-CN" => translations.simplified_chinese,
            _ => None,
        }
    }
}

impl Table for Geoip {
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

impl std::fmt::Debug for Geoip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Geoip {} database {})",
            self.config.locale,
            self.config.path.display()
        )
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn needs_reload_on_mtime_change_in_either_direction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.mmdb");
        fs::copy("tests/data/GeoIP2-City-Test.mmdb", &path).unwrap();

        let table = Geoip::new(GeoipConfig {
            path: path.clone(),
            locale: default_locale(),
        })
        .unwrap();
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
    fn city_lookup() {
        let values = find("2.125.160.216", "tests/data/GeoIP2-City-Test.mmdb").unwrap();

        let mut expected = ObjectMap::new();
        expected.insert("city_name".into(), "Boxford".into());
        expected.insert("country_code".into(), "GB".into());
        expected.insert("continent_code".into(), "EU".into());
        expected.insert("country_name".into(), "United Kingdom".into());
        expected.insert("region_code".into(), "WBK".into());
        expected.insert("region_name".into(), "West Berkshire".into());
        expected.insert("timezone".into(), "Europe/London".into());
        expected.insert("latitude".into(), Value::from(51.75));
        expected.insert("longitude".into(), Value::from(-1.25));
        expected.insert("postal_code".into(), "OX1".into());
        expected.insert("metro_code".into(), Value::Null);
        expected.insert("network".into(), "2.125.160.216/29".into());

        assert_eq!(values, expected);
    }

    #[test]
    fn city_partial_lookup() {
        let values = find_select(
            "2.125.160.216",
            "tests/data/GeoIP2-City-Test.mmdb",
            Some(&["latitude".to_string(), "longitude".to_string()]),
        )
        .unwrap();

        let mut expected = ObjectMap::new();
        expected.insert("latitude".into(), Value::from(51.75));
        expected.insert("longitude".into(), Value::from(-1.25));

        assert_eq!(values, expected);
    }

    #[test]
    fn city_lookup_partial_results() {
        let values = find("67.43.156.9", "tests/data/GeoIP2-City-Test.mmdb").unwrap();

        let mut expected = ObjectMap::new();
        expected.insert("city_name".into(), Value::Null);
        expected.insert("country_code".into(), "BT".into());
        expected.insert("country_name".into(), "Bhutan".into());
        expected.insert("continent_code".into(), "AS".into());
        expected.insert("region_code".into(), Value::Null);
        expected.insert("region_name".into(), Value::Null);
        expected.insert("timezone".into(), "Asia/Thimphu".into());
        expected.insert("latitude".into(), Value::from(27.5));
        expected.insert("longitude".into(), Value::from(90.5));
        expected.insert("postal_code".into(), Value::Null);
        expected.insert("metro_code".into(), Value::Null);
        expected.insert("network".into(), "67.43.156.0/24".into());

        assert_eq!(values, expected);
    }

    #[test]
    fn city_lookup_no_results() {
        let values = find("10.1.12.1", "tests/data/GeoIP2-City-Test.mmdb");

        assert!(values.is_none());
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
        expected.insert("network".into(), "208.192.0.0/10".into());

        assert_eq!(values, expected);
    }

    #[test]
    fn isp_lookup_partial_results() {
        let values = find("2600:7000::1", "tests/data/GeoLite2-ASN-Test.mmdb").unwrap();

        let mut expected = ObjectMap::new();
        expected.insert("autonomous_system_number".into(), 6939i64.into());
        expected.insert(
            "autonomous_system_organization".into(),
            "Hurricane Electric, Inc.".into(),
        );
        expected.insert("isp".into(), Value::Null);
        expected.insert("organization".into(), Value::Null);
        expected.insert("network".into(), "2600:7000::/24".into());

        assert_eq!(values, expected);
    }

    #[test]
    fn isp_lookup_no_results() {
        let values = find("10.1.12.1", "tests/data/GeoLite2-ASN-Test.mmdb");

        assert!(values.is_none());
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
        expected.insert("network".into(), "201.243.200.0/24".into());

        assert_eq!(values, expected);
    }

    #[test]
    fn connection_type_lookup_missing() {
        let values = find("10.1.12.1", "tests/data/GeoIP2-Connection-Type-Test.mmdb");

        assert!(values.is_none());
    }

    #[test]
    fn custom_mmdb_type_error() {
        let result = Geoip::new(GeoipConfig {
            path: "tests/data/custom-type.mmdb".into(),
            locale: default_locale(),
        });

        assert!(result.is_err());
    }
    #[test]
    fn anonymous_ip_lookup() {
        let values = find("101.99.92.179", "tests/data/GeoIP2-Anonymous-IP-Test.mmdb").unwrap();

        let mut expected = ObjectMap::new();
        expected.insert("is_anonymous".into(), true.into());
        expected.insert("is_anonymous_vpn".into(), true.into());
        expected.insert("is_hosting_provider".into(), true.into());
        expected.insert("is_tor_exit_node".into(), true.into());
        expected.insert("is_public_proxy".into(), Value::Null);
        expected.insert("is_residential_proxy".into(), Value::Null);
        expected.insert("network".into(), "101.99.92.179/32".into());

        assert_eq!(values, expected);
    }

    #[test]
    fn anonymous_ip_lookup_no_results() {
        let values = find("10.1.12.1", "tests/data/GeoIP2-Anonymous-IP-Test.mmdb");

        assert!(values.is_none());
    }

    fn build_ipv4_city_mmdb(data_section: &[u8], root_offset: usize) -> Vec<u8> {
        let mut buf = Vec::new();
        let right = u32::try_from(1 + 16 + root_offset).unwrap();
        buf.extend_from_slice(&[0x00, 0x00, 0x01]);
        buf.extend_from_slice(&right.to_be_bytes()[1..]);
        buf.extend_from_slice(&[0u8; 16]);
        buf.extend_from_slice(data_section);
        buf.extend_from_slice(b"\xab\xcd\xefMaxMind.com");
        let push_str = |b: &mut Vec<u8>, s: &str| {
            assert!(s.len() < 29);
            b.push(0x40 | u8::try_from(s.len()).unwrap());
            b.extend_from_slice(s.as_bytes());
        };
        buf.push(0xE8);
        push_str(&mut buf, "node_count");
        buf.extend_from_slice(&[0xC1, 1]);
        push_str(&mut buf, "record_size");
        buf.extend_from_slice(&[0xA1, 24]);
        push_str(&mut buf, "ip_version");
        buf.extend_from_slice(&[0xA1, 4]);
        push_str(&mut buf, "database_type");
        push_str(&mut buf, "GeoIP2-City");
        push_str(&mut buf, "binary_format_major_version");
        buf.extend_from_slice(&[0xA1, 2]);
        push_str(&mut buf, "binary_format_minor_version");
        buf.push(0xA0);
        push_str(&mut buf, "build_epoch");
        buf.extend_from_slice(&[0x00, 0x02]);
        push_str(&mut buf, "description");
        buf.push(0xE0);
        buf
    }

    #[test]
    fn decode_error_is_reported_and_ipv6_in_ipv4_db_is_miss() {
        // City record with 33 subdivisions (exceeds MAX_SUBDIVISIONS = 32).
        let mut data = Vec::new();
        data.push(0xE1); // 1-entry map
        data.push(0x4C); // 12-byte UTF-8 string
        data.extend_from_slice(b"subdivisions");
        data.extend_from_slice(&[0x1D, 0x04, 33 - 29]); // 33-element array
        data.resize(data.len() + 33, 0xE0); // 33 empty subdivision maps

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oversized-subdivisions.mmdb");
        fs::write(&path, build_ipv4_city_mmdb(&data, 0)).unwrap();

        let table = Geoip::new(GeoipConfig {
            path,
            locale: default_locale(),
        })
        .unwrap();

        let condition = [Condition::Equals {
            field: "ip",
            value: "128.0.0.1".into(),
        }];
        let err = table
            .find_table_rows(Case::Insensitive, &condition, None, None, None)
            .unwrap_err();
        assert!(
            matches!(err, Error::FailedToDecodeValue { ref details } if details.contains("subdivisions exceeds maximum length")),
            "expected subdivision limit decode error, got: {err:?}"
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
        Geoip::new(GeoipConfig {
            path: database.into(),
            locale: default_locale(),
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
