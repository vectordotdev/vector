//! Configuration for the `snmp` source.

use std::{collections::BTreeMap, time::Duration};

use itertools::Itertools as _;
use serde_with::serde_as;
use snafu::Snafu;
use vector_lib::{
    config::LogNamespace, configurable::configurable_component, sensitive_string::SensitiveString,
};

use super::{
    convert::NumericOid,
    poller::{Agent, PlannedField, PlannedTable, PollPlan, SessionSettings, UP_METRIC},
};
use crate::config::{SourceConfig, SourceContext, SourceOutput};

const DEFAULT_PORT: u16 = 161;
const DEFAULT_COMMUNITY: &str = "public";

/// Configuration for the `snmp` source.
#[serde_as]
#[configurable_component(source(
    "snmp",
    "Collect metrics from routers, switches, and other devices using SNMP."
))]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct SnmpConfig {
    /// The devices to poll.
    ///
    /// Each endpoint is a host name or IP address, with an optional port. The default port is `161`.
    #[configurable(metadata(docs::examples = "udp://192.168.1.1:161"))]
    #[configurable(metadata(docs::examples = "10.0.0.2"))]
    #[configurable(metadata(docs::examples = "[2001:db8::1]:1161"))]
    pub endpoints: Vec<String>,

    /// The interval between polls.
    #[serde(default = "default_scrape_interval")]
    #[serde_as(as = "serde_with::DurationSeconds<u64>")]
    #[serde(rename = "scrape_interval_secs")]
    #[configurable(metadata(docs::human_name = "Scrape Interval"))]
    pub scrape_interval: Duration,

    /// The time to wait for a response before a request is retried.
    #[serde(default = "default_scrape_timeout")]
    #[serde_as(as = "serde_with::DurationSecondsWithFrac<f64>")]
    #[serde(rename = "scrape_timeout_secs")]
    #[configurable(metadata(docs::human_name = "Scrape Timeout"))]
    pub scrape_timeout: Duration,

    /// The number of times to retry a failed request.
    #[serde(default = "default_retries")]
    pub retries: u32,

    /// The SNMP version to use.
    #[serde(default)]
    pub version: SnmpVersion,

    /// The community string to use with SNMP `v1` and `v2c`.
    ///
    /// Defaults to `public`. Not allowed with `v3`.
    #[configurable(metadata(docs::examples = "public"))]
    pub community: Option<SensitiveString>,

    /// The number of values to request at a time when reading a table.
    ///
    /// Higher values read large tables with fewer requests. Use a lower value if a device has trouble
    /// with large responses. This has no effect with SNMP `v1`.
    #[serde(default = "default_max_repetitions")]
    pub max_repetitions: u32,

    /// Security settings for SNMP `v3`.
    ///
    /// Required when `version` is `v3`. Not allowed with other versions.
    pub usm: Option<UsmConfig>,

    /// The namespace for the metrics emitted by the source.
    ///
    /// If set to an empty string, no namespace is added to the metrics.
    #[serde(default = "default_namespace")]
    pub namespace: String,

    /// The name of the tag that shows which device a metric came from.
    ///
    /// The tag value is the endpoint, as written in `endpoints`. If set to an empty string, the tag is
    /// not added.
    #[serde(default = "default_endpoint_tag")]
    pub endpoint_tag: String,

    /// Tags to add to every metric.
    #[serde(default)]
    #[configurable(metadata(
        docs::additional_props_description = "A tag name and its value.",
        docs::examples = "tags_example()",
    ))]
    pub tags: BTreeMap<String, String>,

    /// Single values to collect from each device, such as its name or uptime.
    ///
    /// Set `fields`, `tables`, or both.
    #[serde(default)]
    pub fields: Vec<FieldConfig>,

    /// Tables to collect from each device, such as its network interfaces.
    ///
    /// Each table row produces one metric for every column that is not a tag.
    ///
    /// Set `fields`, `tables`, or both.
    #[serde(default)]
    pub tables: Vec<TableConfig>,
}

/// SNMP version.
#[configurable_component]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum SnmpVersion {
    /// SNMP v1.
    V1,

    /// SNMP v2c.
    #[default]
    V2c,

    /// SNMP v3. Requires `usm`.
    V3,
}

/// Security settings for SNMP `v3`.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct UsmConfig {
    /// The user name.
    #[configurable(metadata(docs::examples = "monitor"))]
    pub username: String,

    /// Whether to use authentication and encryption.
    #[serde(default)]
    pub security_level: SecurityLevel,

    /// The authentication protocol.
    ///
    /// Required when `security_level` is `auth_no_priv` or `auth_priv`.
    pub auth_protocol: Option<AuthProtocol>,

    /// The authentication password.
    ///
    /// Required when `security_level` is `auth_no_priv` or `auth_priv`.
    #[configurable(metadata(docs::examples = "${SNMP_AUTH_PASSWORD}"))]
    pub auth_password: Option<SensitiveString>,

    /// The encryption protocol.
    ///
    /// Required when `security_level` is `auth_priv`.
    pub privacy_protocol: Option<PrivacyProtocol>,

    /// The encryption password.
    ///
    /// Required when `security_level` is `auth_priv`.
    #[configurable(metadata(docs::examples = "${SNMP_PRIV_PASSWORD}"))]
    pub privacy_password: Option<SensitiveString>,

    /// The context name. Only needed if the device requires one.
    #[configurable(metadata(docs::examples = "vlan-10"))]
    pub context_name: Option<String>,

    /// The method for extending an encryption key that is too short for the encryption protocol.
    ///
    /// Required for `aes192` with `md5` or `sha1`, and for `aes256` with `md5`, `sha1`, or `sha224`.
    /// Set it to the method your device uses.
    pub key_extension: Option<KeyExtension>,
}

/// SNMP v3 security level.
#[configurable_component]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
#[allow(
    clippy::enum_variant_names,
    reason = "The variant names follow the security level names in RFC 3414."
)]
pub enum SecurityLevel {
    /// No authentication and no encryption.
    NoAuthNoPriv,

    /// Authentication without encryption.
    #[default]
    AuthNoPriv,

    /// Authentication and encryption.
    AuthPriv,
}

/// SNMP v3 authentication protocol.
#[configurable_component]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum AuthProtocol {
    /// MD5.
    Md5,

    /// SHA-1.
    Sha1,

    /// SHA-224.
    Sha224,

    /// SHA-256.
    Sha256,

    /// SHA-384.
    Sha384,

    /// SHA-512.
    Sha512,
}

/// SNMP v3 encryption protocol.
#[configurable_component]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum PrivacyProtocol {
    /// DES.
    Des,

    /// AES-128.
    Aes128,

    /// AES-192.
    Aes192,

    /// AES-256.
    Aes256,
}

/// Encryption key extension method.
#[configurable_component]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum KeyExtension {
    /// The Blumenthal method, used by Net-SNMP and most devices.
    Blumenthal,

    /// The Reeder method, used by some Cisco devices.
    Reeder,
}

/// A value to collect.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct FieldConfig {
    /// The name of the metric or tag.
    ///
    /// Metrics from a table column also start with the table name, such as `interface_in_octets`.
    #[configurable(metadata(docs::examples = "uptime"))]
    pub name: String,

    /// The numeric OID of the value.
    ///
    /// For a single value, use the full OID, which usually ends in `.0`. For a table column, use the
    /// OID of the column.
    #[configurable(metadata(docs::examples = "1.3.6.1.2.1.1.3.0"))]
    pub oid: String,

    /// Whether to use the value as a tag instead of a metric.
    #[serde(default)]
    pub is_tag: bool,

    /// How to convert the value.
    ///
    /// By default, text is used as is, and binary data is hex-encoded.
    pub conversion: Option<Conversion>,

    /// A number to multiply the value by.
    ///
    /// For example, use `0.01` to convert hundredths of a second to seconds. Not allowed for tags.
    #[configurable(metadata(docs::examples = 0.01))]
    pub scale: Option<f64>,

    /// The type of metric to emit.
    ///
    /// By default, SNMP counters become counters, and all other numbers become gauges. Not allowed for
    /// tags.
    pub metric_type: Option<MetricTypeOverride>,
}

/// A conversion applied to a value.
#[configurable_component]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Conversion {
    /// Formats binary data as a MAC address, such as `00:1a:2b:3c:4d:5e`. Only allowed for tags.
    Hwaddr,

    /// Formats binary data as an IPv4 or IPv6 address. Only allowed for tags.
    Ipaddr,

    /// Converts text to a whole number, dropping any fraction.
    Int,

    /// Converts text to a decimal number.
    Float,
}

/// The type of the emitted metric.
#[configurable_component]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum MetricTypeOverride {
    /// A counter, for values that only increase.
    Counter,

    /// A gauge.
    Gauge,
}

/// A table to collect.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct TableConfig {
    /// The name of the table.
    ///
    /// Metric names start with the table name.
    #[configurable(metadata(docs::examples = "interface"))]
    pub name: String,

    /// The name of the tag that shows which table row a metric came from.
    ///
    /// The tag value is the SNMP index of the row, such as an interface number. If set to an empty
    /// string, the tag is not added.
    #[serde(default = "default_index_tag")]
    pub index_tag: String,

    /// Tags from `fields` to add to the metrics of this table.
    ///
    /// List the names of fields that have `is_tag` set.
    #[serde(default)]
    #[configurable(metadata(docs::examples = "inherit_tags_example()"))]
    pub inherit_tags: Vec<String>,

    /// The columns to collect.
    pub columns: Vec<FieldConfig>,
}

const fn default_scrape_interval() -> Duration {
    Duration::from_secs(15)
}

const fn default_scrape_timeout() -> Duration {
    Duration::from_secs(5)
}

const fn default_retries() -> u32 {
    3
}

const fn default_max_repetitions() -> u32 {
    10
}

fn default_namespace() -> String {
    "snmp".to_string()
}

fn default_endpoint_tag() -> String {
    "endpoint".to_string()
}

fn default_index_tag() -> String {
    "index".to_string()
}

fn tags_example() -> BTreeMap<String, String> {
    BTreeMap::from([("site".to_string(), "dc1".to_string())])
}

fn inherit_tags_example() -> Vec<String> {
    vec!["sys_name".to_string()]
}

impl Default for SnmpConfig {
    fn default() -> Self {
        Self {
            endpoints: vec!["udp://127.0.0.1:161".to_string()],
            scrape_interval: default_scrape_interval(),
            scrape_timeout: default_scrape_timeout(),
            retries: default_retries(),
            version: SnmpVersion::default(),
            community: None,
            max_repetitions: default_max_repetitions(),
            usm: None,
            namespace: default_namespace(),
            endpoint_tag: default_endpoint_tag(),
            tags: BTreeMap::new(),
            fields: vec![FieldConfig {
                name: "uptime".to_string(),
                oid: "1.3.6.1.2.1.1.3.0".to_string(),
                is_tag: false,
                conversion: None,
                scale: None,
                metric_type: None,
            }],
            tables: Vec::new(),
        }
    }
}

impl_generate_config_from_default!(SnmpConfig);

#[derive(Debug, Snafu, PartialEq)]
pub(super) enum BuildError {
    #[snafu(display("At least one field or table must be configured."))]
    NothingToCollect,

    #[snafu(display("At least one endpoint must be configured."))]
    NoEndpoints,

    #[snafu(display(
        "The tag {tag:?} is already used for the endpoint. Rename the tag or set `endpoint_tag`."
    ))]
    EndpointTagConflict { tag: String },

    #[snafu(display("Invalid endpoint {endpoint:?}: {reason}"))]
    InvalidEndpoint { endpoint: String, reason: String },

    #[snafu(display("Invalid `{path}`: {reason}"))]
    InvalidField { path: String, reason: String },

    #[snafu(display("Invalid table {table:?}: {reason}"))]
    InvalidTable { table: String, reason: String },

    #[snafu(display("`usm` is required when `version` is `v3`."))]
    MissingUsm,

    #[snafu(display("`usm` is only allowed when `version` is `v3`."))]
    UnexpectedUsm,

    #[snafu(display("`community` is not allowed when `version` is `v3`. Set `usm` instead."))]
    UnexpectedCommunity,

    #[snafu(display("Invalid `usm`: {reason}"))]
    InvalidUsm { reason: String },

    #[snafu(display("`{option}` must be greater than zero."))]
    Zero { option: &'static str },
}

#[async_trait::async_trait]
#[typetag::serde(name = "snmp")]
impl SourceConfig for SnmpConfig {
    async fn build(&self, cx: SourceContext) -> crate::Result<crate::sources::Source> {
        let (agents, plan) = self.prepare()?;
        Ok(super::run(agents, plan, self.scrape_interval, cx))
    }

    fn validate_structure(&self) -> Result<(), Vec<String>> {
        self.prepare()
            .map(|_| ())
            .map_err(|error| vec![error.to_string()])
    }

    fn outputs(&self, _global_log_namespace: LogNamespace) -> Vec<SourceOutput> {
        vec![SourceOutput::new_metrics()]
    }

    fn can_acknowledge(&self) -> bool {
        false
    }
}

impl SnmpConfig {
    /// Validates the whole configuration and turns it into the agents to poll and what to collect.
    pub(super) fn prepare(&self) -> Result<(Vec<Agent>, PollPlan), BuildError> {
        for (option, is_zero) in [
            ("scrape_interval_secs", self.scrape_interval.is_zero()),
            ("scrape_timeout_secs", self.scrape_timeout.is_zero()),
            ("max_repetitions", self.max_repetitions == 0),
        ] {
            if is_zero {
                return Err(BuildError::Zero { option });
            }
        }
        if self.endpoints.is_empty() {
            return Err(BuildError::NoEndpoints);
        }

        let plan = self.plan()?;
        let settings = self.session_settings()?;
        let agents = self
            .endpoints
            .iter()
            .map(|endpoint| {
                let (host, port) = parse_endpoint(endpoint)?;
                Ok(Agent::new(endpoint.clone(), host, port, settings.clone()))
            })
            .collect::<Result<Vec<_>, BuildError>>()?;
        Ok((agents, plan))
    }

    fn session_settings(&self) -> Result<SessionSettings, BuildError> {
        let security = match (self.version, &self.usm) {
            (SnmpVersion::V3, _) if self.community.is_some() => {
                return Err(BuildError::UnexpectedCommunity);
            }
            (SnmpVersion::V3, None) => return Err(BuildError::MissingUsm),
            (SnmpVersion::V3, Some(usm)) => Some(usm.security()?),
            (SnmpVersion::V1 | SnmpVersion::V2c, Some(_)) => return Err(BuildError::UnexpectedUsm),
            (SnmpVersion::V1 | SnmpVersion::V2c, None) => None,
        };
        Ok(SessionSettings {
            version: self.version,
            community: self
                .community
                .clone()
                .unwrap_or_else(|| DEFAULT_COMMUNITY.to_string().into()),
            security,
            timeout: self.scrape_timeout,
            retries: self.retries,
            max_repetitions: self.max_repetitions,
        })
    }

    fn plan(&self) -> Result<PollPlan, BuildError> {
        if self.fields.is_empty() && self.tables.is_empty() {
            return Err(BuildError::NothingToCollect);
        }

        let fields = self
            .fields
            .iter()
            .enumerate()
            .map(|(i, field)| {
                if !field.is_tag && field.name == UP_METRIC {
                    return Err(BuildError::InvalidField {
                        path: format!("fields[{i}].name"),
                        reason: format!("`{UP_METRIC}` is reserved for the reachability metric"),
                    });
                }
                plan_field(field, &format!("fields[{i}]"))
            })
            .collect::<Result<Vec<_>, _>>()?;

        let scalar_tags: Vec<&str> = self
            .fields
            .iter()
            .filter(|field| field.is_tag)
            .map(|field| field.name.as_str())
            .collect();

        let tables = self
            .tables
            .iter()
            .enumerate()
            .map(|(i, table)| {
                if table.name.is_empty() {
                    return Err(BuildError::InvalidField {
                        path: format!("tables[{i}].name"),
                        reason: "must not be empty".to_string(),
                    });
                }
                if table.columns.is_empty() {
                    return Err(BuildError::InvalidTable {
                        table: table.name.clone(),
                        reason: "at least one column is required".to_string(),
                    });
                }
                if let Some(unknown) = table
                    .inherit_tags
                    .iter()
                    .find(|tag| !scalar_tags.contains(&tag.as_str()))
                {
                    return Err(BuildError::InvalidTable {
                        table: table.name.clone(),
                        reason: format!(
                            "`inherit_tags` refers to {unknown:?}, which is not a field with `is_tag` set"
                        ),
                    });
                }
                let columns = table
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(j, column)| plan_field(column, &format!("tables[{i}].columns[{j}]")))
                    .collect::<Result<Vec<_>, _>>()?;
                // Overwriting the row index would merge the metrics of different rows.
                let mut other_tags = table
                    .columns
                    .iter()
                    .filter(|column| column.is_tag)
                    .map(|column| &column.name)
                    .chain(&table.inherit_tags);
                if other_tags.contains(&table.index_tag) {
                    return Err(BuildError::InvalidTable {
                        table: table.name.clone(),
                        reason: format!(
                            "the tag {:?} is already used for the row index, rename the tag or set `index_tag`",
                            table.index_tag
                        ),
                    });
                }
                Ok(PlannedTable {
                    name: table.name.clone(),
                    index_tag: Some(table.index_tag.clone()).filter(|tag| !tag.is_empty()),
                    inherit_tags: table.inherit_tags.clone(),
                    columns,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;

        // Overwriting the endpoint tag would merge the metrics of different devices.
        let endpoint_tag = Some(self.endpoint_tag.clone()).filter(|tag| !tag.is_empty());
        if let Some(tag) = &endpoint_tag {
            let mut table_tags = tables.iter().flat_map(|table| {
                let columns = table.columns.iter().filter(|column| column.is_tag);
                columns.map(|column| &column.name).chain(&table.index_tag)
            });
            if scalar_tags.contains(&tag.as_str()) || table_tags.contains(tag) {
                return Err(BuildError::EndpointTagConflict { tag: tag.clone() });
            }
        }

        Ok(PollPlan {
            namespace: Some(self.namespace.clone()).filter(|ns| !ns.is_empty()),
            endpoint_tag,
            static_tags: self.tags.clone(),
            fields,
            tables,
        })
    }
}

fn plan_field(field: &FieldConfig, path: &str) -> Result<PlannedField, BuildError> {
    let invalid = |suffix: &str, reason: &str| BuildError::InvalidField {
        path: format!("{path}.{suffix}"),
        reason: reason.to_string(),
    };

    if field.name.is_empty() {
        return Err(invalid("name", "must not be empty"));
    }
    let oid = NumericOid::parse(&field.oid).map_err(|reason| invalid("oid", &reason))?;

    if field.is_tag {
        if field.scale.is_some() {
            return Err(invalid("scale", "not allowed when `is_tag` is set"));
        }
        if field.metric_type.is_some() {
            return Err(invalid("metric_type", "not allowed when `is_tag` is set"));
        }
    } else if matches!(
        field.conversion,
        Some(Conversion::Hwaddr | Conversion::Ipaddr)
    ) {
        return Err(invalid(
            "conversion",
            "`hwaddr` and `ipaddr` produce text, so `is_tag` must be set",
        ));
    }
    if let Some(scale) = field.scale
        && !scale.is_finite()
    {
        return Err(invalid("scale", "must be a finite number"));
    }

    Ok(PlannedField {
        name: field.name.clone(),
        oid,
        is_tag: field.is_tag,
        conversion: field.conversion,
        scale: field.scale,
        metric_type: field.metric_type,
    })
}

impl UsmConfig {
    fn security(&self) -> Result<snmp2::v3::Security, BuildError> {
        let invalid = |reason: &str| BuildError::InvalidUsm {
            reason: reason.to_string(),
        };

        if self.username.is_empty() {
            return Err(invalid("`username` must not be empty"));
        }

        let needs_auth = self.security_level != SecurityLevel::NoAuthNoPriv;
        let needs_priv = self.security_level == SecurityLevel::AuthPriv;

        if !needs_auth && (self.auth_protocol.is_some() || self.auth_password.is_some()) {
            return Err(invalid(
                "`auth_protocol` and `auth_password` are not allowed with `no_auth_no_priv`",
            ));
        }
        if !needs_priv && (self.privacy_protocol.is_some() || self.privacy_password.is_some()) {
            return Err(invalid(
                "`privacy_protocol` and `privacy_password` are only allowed with `auth_priv`",
            ));
        }

        // The passwords are validated here because the crate only uses them when it connects.
        let password = |password: &Option<SensitiveString>, reason: &str| {
            password
                .as_ref()
                .map(|password| password.inner().as_bytes().to_vec())
                .filter(|password| !password.is_empty())
                .ok_or_else(|| invalid(reason))
        };

        let auth_password = if needs_auth {
            password(
                &self.auth_password,
                "`auth_password` is required for this security level",
            )?
        } else {
            Vec::new()
        };
        let mut security = snmp2::v3::Security::new(self.username.as_bytes(), &auth_password);

        if needs_auth {
            let protocol = self
                .auth_protocol
                .ok_or_else(|| invalid("`auth_protocol` is required for this security level"))?
                .into();
            security = security.with_auth_protocol(protocol);

            if needs_priv {
                let cipher: snmp2::v3::Cipher = self
                    .privacy_protocol
                    .ok_or_else(|| invalid("`privacy_protocol` is required with `auth_priv`"))?
                    .into();
                if self.key_extension.is_none() && cipher.priv_key_needs_extension(&protocol) {
                    return Err(invalid(
                        "`key_extension` is required for this combination of `auth_protocol` and `privacy_protocol`",
                    ));
                }
                security = security.with_auth(snmp2::v3::Auth::AuthPriv {
                    cipher,
                    privacy_password: password(
                        &self.privacy_password,
                        "`privacy_password` is required with `auth_priv`",
                    )?,
                });
            }
        } else {
            security = security.with_auth(snmp2::v3::Auth::NoAuthNoPriv);
        }

        if let Some(context_name) = &self.context_name {
            security = security.with_context_name(context_name);
        }
        if let Some(method) = self.key_extension {
            security = security.with_key_extension_method(method.into());
        }

        Ok(security)
    }
}

impl From<AuthProtocol> for snmp2::v3::AuthProtocol {
    fn from(protocol: AuthProtocol) -> Self {
        match protocol {
            AuthProtocol::Md5 => Self::Md5,
            AuthProtocol::Sha1 => Self::Sha1,
            AuthProtocol::Sha224 => Self::Sha224,
            AuthProtocol::Sha256 => Self::Sha256,
            AuthProtocol::Sha384 => Self::Sha384,
            AuthProtocol::Sha512 => Self::Sha512,
        }
    }
}

impl From<PrivacyProtocol> for snmp2::v3::Cipher {
    fn from(protocol: PrivacyProtocol) -> Self {
        match protocol {
            PrivacyProtocol::Des => Self::Des,
            PrivacyProtocol::Aes128 => Self::Aes128,
            PrivacyProtocol::Aes192 => Self::Aes192,
            PrivacyProtocol::Aes256 => Self::Aes256,
        }
    }
}

impl From<KeyExtension> for snmp2::v3::KeyExtension {
    fn from(method: KeyExtension) -> Self {
        match method {
            KeyExtension::Blumenthal => Self::Blumenthal,
            KeyExtension::Reeder => Self::Reeder,
        }
    }
}

/// Splits an endpoint into a host and a port.
///
/// Endpoints are parsed as URIs, like the addresses of other UDP components. Accepted forms are
/// `host`, `host:port`, `[v6]` and `[v6]:port`, each optionally prefixed with `udp://`.
pub(super) fn parse_endpoint(endpoint: &str) -> Result<(String, u16), BuildError> {
    // SNMP URLs (RFC 4088) carry the community before `@`. Reject it instead of ignoring it, so
    // nobody polls with a different community than they think. This comes first and leaves out the
    // endpoint, so that no error can reveal the community.
    if endpoint.contains('@') {
        return Err(BuildError::InvalidEndpoint {
            endpoint: "<redacted>".to_string(),
            reason: "credentials are not allowed in endpoints, set `community` or `usm` instead"
                .to_string(),
        });
    }

    let invalid = |reason: &str| BuildError::InvalidEndpoint {
        endpoint: endpoint.to_string(),
        reason: reason.to_string(),
    };

    let uri = endpoint
        .parse::<http::Uri>()
        .map_err(|error| invalid(&error.to_string()))?;
    if let Some(scheme) = uri.scheme_str()
        && scheme != "udp"
    {
        return Err(invalid(&format!(
            "unsupported scheme {scheme:?}, only \"udp\" is supported"
        )));
    }
    if !matches!(uri.path(), "" | "/") || uri.query().is_some() {
        return Err(invalid("paths and query strings are not supported"));
    }
    let host = uri
        .host()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| invalid("host is missing"))?;
    // `http::Uri` keeps the brackets around IPv6 addresses.
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    // `http::Uri` drops a port it cannot parse, such as `host:abc`, instead of failing.
    let authority = uri.authority().map_or("", |authority| authority.as_str());
    let after_host = authority
        .rsplit_once(']')
        .map_or(authority, |(_, rest)| rest);
    let port = match uri.port() {
        None if after_host.contains(':') => return Err(invalid("invalid port")),
        None => DEFAULT_PORT,
        Some(port) => match port.as_str().parse::<u16>() {
            Ok(0) | Err(_) => return Err(invalid(&format!("invalid port {:?}", port.as_str()))),
            Ok(port) => port,
        },
    };
    Ok((host.to_string(), port))
}
