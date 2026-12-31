//! OTLP-derived Datadog `Span.type` and `Span.resource`.
//!
//! Both follow current Datadog Agent V2 (`GetOTelSpanType` and `GetOTelResourceV2` in
//! `pkg/trace/transform/otelutil.go`): each concept key is read from the span, then the
//! resource, and only a non-empty string counts. Derived resource names are truncated
//! to `MaxResourceLen` on a UTF-8 boundary.

use std::borrow::Cow;

use crate::event::typed_trace::{AttrValue, Attributes, Resource, Span, SpanKind};

/// Datadog Agent `normalize.MaxResourceLen`.
const MAX_RESOURCE_LEN: usize = 5000;

/// Datadog Agent `normalize.maxTagLength`.
const MAX_TAG_LEN: usize = 200;

/// Datadog Agent `semantics.ConceptDBSystem` key precedence (`pkg/trace/semantics/mappings.json`,
/// verified at `DataDog/datadog-agent@c2093e95bf`).
const DB_SYSTEM_KEYS: &[&str] = &["db.system", "db.system.name"];

/// Derives wire `Span.type` when [`crate::event::typed_trace::DatadogSpanContext::span_type`]
/// is absent, following Datadog Agent `GetOTelSpanType`.
///
/// Borrows a `span.type` attribute verbatim when present; otherwise returns a
/// static Datadog type name.
#[must_use]
pub(super) fn derive_span_type<'a>(span: &'a Span, resource: &'a Resource) -> &'a str {
    if let Some(span_type) = text_at(span, resource, &["span.type"]) {
        return span_type;
    }
    match span.kind {
        SpanKind::Server => "web",
        SpanKind::Client => match text_at(span, resource, DB_SYSTEM_KEYS) {
            Some(raw) => {
                let db = normalize_tag_value(raw);
                if db.is_empty() {
                    "http"
                } else {
                    check_db_type(&db)
                }
            }
            None => "http",
        },
        SpanKind::Internal
        | SpanKind::Producer
        | SpanKind::Consumer
        | SpanKind::Unspecified
        | SpanKind::Other(_) => "custom",
    }
}

/// Derives wire `Span.resource` when
/// [`crate::event::typed_trace::DatadogSpanContext::resource_name`] is absent.
///
/// Borrows an attribute or `Span.name` when that text is the result. Owns a
/// string only when two parts are joined.
#[must_use]
pub(super) fn derive_resource_name<'a>(span: &'a Span, resource: &'a Resource) -> Cow<'a, str> {
    truncate_utf8(resource_name(span, resource), MAX_RESOURCE_LEN)
}

/// Maps a normalized `db.system` / `db.system.name` value to a Datadog `Span.type`,
/// matching `checkDBType` (`pkg/trace/transform/otelutil.go`) and `attributes.DBTypes`
/// (`pkg/opentelemetry-mapping-go/otlp/attributes/constants.go`) in Datadog Agent.
fn check_db_type(db: &str) -> &'static str {
    match db {
        "other_sql"
        | "mssql"
        | "microsoft.sql_server"
        | "mysql"
        | "oracle"
        | "oracle.db"
        | "db2"
        | "ibm.db2"
        | "postgresql"
        | "redshift"
        | "aws.redshift"
        | "cloudscape"
        | "hsqldb"
        | "maxdb"
        | "sap.maxdb"
        | "ingres"
        | "actian.ingres"
        | "firstsql"
        | "edb"
        | "cache"
        | "intersystems.cache"
        | "firebird"
        | "firebirdsql"
        | "derby"
        | "informix"
        | "ibm.informix"
        | "mariadb"
        | "sqlite"
        | "sybase"
        | "teradata"
        | "vertica"
        | "h2"
        | "h2database"
        | "coldfusion"
        | "cockroachdb"
        | "progress"
        | "hanadb"
        | "sap.hana"
        | "adabas"
        | "softwareag.adabas"
        | "filemaker"
        | "instantdb"
        | "interbase"
        | "netezza"
        | "ibm.netezza"
        | "pervasive"
        | "pointbase"
        | "clickhouse" => "sql",
        "cassandra" => "cassandra",
        "redis" => "redis",
        "memcached" => "memcached",
        "mongodb" => "mongodb",
        "elasticsearch" => "elasticsearch",
        "opensearch" => "opensearch",
        // Generic DB systems (e.g. hive, hbase, neo4j, couchbase, couchdb, cosmosdb,
        // azure.cosmosdb, dynamodb, aws.dynamodb, geode) and unknown values.
        _ => "db",
    }
}

/// Mirrors Datadog Agent `normalize.NormalizeTagValue`
/// (`pkg/trace/traceutil/normalize/normalize.go`).
///
/// Fast-paths already-normalized ASCII tag values without allocating. Note that
/// `char::is_alphabetic` and `char::is_numeric` are slightly broader than Go's
/// `unicode.IsLetter`/`unicode.IsDigit` (`Nd` only), which is harmless for ASCII
/// `db.system` values but worth revisiting if reused for arbitrary tags.
fn normalize_tag_value(value: &str) -> Cow<'_, str> {
    if is_normalized_ascii_tag_value(value) {
        return Cow::Borrowed(value);
    }
    let mut out = String::with_capacity(value.len().min(MAX_TAG_LEN));
    let mut pending_underscore = false;
    let mut chars = 0usize;
    for (byte_idx, ch) in value.char_indices() {
        if ch.is_ascii_lowercase() || ch == ':' {
            flush_underscore(&mut out, &mut pending_underscore);
            out.push(ch);
        } else if ch.is_ascii_uppercase() {
            flush_underscore(&mut out, &mut pending_underscore);
            out.push(ch.to_ascii_lowercase());
        } else if ch.is_alphabetic() {
            flush_underscore(&mut out, &mut pending_underscore);
            // Go's NormalizeTagValue lowercases a Unicode letter only when its
            // lowercased form is a single rune of identical UTF-8 byte width.
            let mut lower = ch.to_lowercase();
            match (lower.next(), lower.next()) {
                (Some(low), None) if low.len_utf8() == ch.len_utf8() => out.push(low),
                _ => out.push(ch),
            }
        } else if ch.is_numeric() || matches!(ch, '.' | '/' | '-') {
            flush_underscore(&mut out, &mut pending_underscore);
            out.push(ch);
        } else {
            pending_underscore = true;
        }
        chars += 1;
        if byte_idx + ch.len_utf8() >= 2 * MAX_TAG_LEN || chars >= MAX_TAG_LEN {
            break;
        }
    }
    Cow::Owned(out)
}

fn flush_underscore(out: &mut String, pending: &mut bool) {
    if *pending {
        out.push('_');
        *pending = false;
    }
}

const fn is_normalized_ascii_tag_value(value: &str) -> bool {
    if value.len() > MAX_TAG_LEN {
        return false;
    }
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if is_valid_ascii_tag_byte(bytes[i]) {
            i += 1;
            continue;
        }
        if bytes[i] == b'_' {
            i += 1;
            if i == bytes.len() || !is_valid_ascii_tag_byte(bytes[i]) {
                return false;
            }
            i += 1;
        } else {
            return false;
        }
    }
    true
}

const fn is_valid_ascii_tag_byte(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b':' | b'.' | b'/' | b'-')
}

fn resource_name<'a>(span: &'a Span, resource: &'a Resource) -> Cow<'a, str> {
    if let Some(name) = text_at(span, resource, &["resource.name"]) {
        Cow::Borrowed(name)
    } else if let Some(method) = http_method(span, resource) {
        http_resource(span, resource, method)
    } else if let Some(operation) = text_at(span, resource, &["messaging.operation"]) {
        join_optional(
            Cow::Borrowed(operation),
            text_at(
                span,
                resource,
                &["messaging.destination", "messaging.destination.name"],
            ),
        )
    } else if let Some(method) = text_at(span, resource, &["rpc.method"]) {
        join_optional(
            Cow::Borrowed(method),
            text_at(span, resource, &["rpc.service"]),
        )
    } else if let Some(operation) = text_at(span, resource, &["graphql.operation.type"]) {
        join_optional(
            Cow::Borrowed(operation),
            text_at(span, resource, &["graphql.operation.name"]),
        )
    } else if text_at(span, resource, DB_SYSTEM_KEYS).is_some()
        && let Some(statement) = text_at(span, resource, &["db.statement", "db.query.text"])
    {
        Cow::Borrowed(statement)
    } else {
        Cow::Borrowed(&span.name)
    }
}

fn http_method<'a>(span: &'a Span, resource: &'a Resource) -> Option<Cow<'a, str>> {
    text_at(span, resource, &["http.request.method", "http.method"]).map(|method| {
        if method == "_OTHER" {
            Cow::Borrowed("HTTP")
        } else {
            Cow::Borrowed(method)
        }
    })
}

fn http_resource<'a>(span: &'a Span, resource: &'a Resource, method: Cow<'a, str>) -> Cow<'a, str> {
    let suffix = match span.kind {
        SpanKind::Client => text_at(span, resource, &["url.template"]),
        SpanKind::Server => text_at(span, resource, &["http.route"]),
        SpanKind::Internal
        | SpanKind::Producer
        | SpanKind::Consumer
        | SpanKind::Unspecified
        | SpanKind::Other(_) => None,
    };
    join_optional(method, suffix)
}

fn join_optional<'a>(primary: Cow<'a, str>, extra: Option<&str>) -> Cow<'a, str> {
    match extra {
        Some(extra) => Cow::Owned(format!("{primary} {extra}")),
        None => primary,
    }
}

/// First non-empty string. Each key is taken from the span, then the resource.
///
/// This is the Agent `OTelSpanAccessor` walk used by `GetOTelSpanType` and
/// `GetOTelResourceV2`: `GetString` ignores non-strings, and an earlier concept key on
/// the resource wins over a later key that exists only on the span.
fn text_at<'a>(span: &'a Span, resource: &'a Resource, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        non_empty_string(&span.attributes, key)
            .or_else(|| non_empty_string(&resource.attributes, key))
    })
}

fn non_empty_string<'a>(attributes: &'a Attributes, key: &str) -> Option<&'a str> {
    match attributes.get(key) {
        Some(AttrValue::String(value)) if !value.is_empty() => Some(value),
        _ => None,
    }
}

fn truncate_utf8(value: Cow<'_, str>, max_bytes: usize) -> Cow<'_, str> {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    match value {
        Cow::Borrowed(text) => Cow::Borrowed(text.get(..end).expect("end is a char boundary")),
        Cow::Owned(mut text) => {
            text.truncate(end);
            Cow::Owned(text)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{derive_resource_name, derive_span_type};
    use crate::event::typed_trace::{AttrValue, Resource, Span, SpanId, SpanKind};

    fn span(name: &str) -> Span {
        Span::new(SpanId::new(1).expect("non-zero"), name)
    }

    fn kind_type(kind: SpanKind, key: &str, db: Option<&str>) -> String {
        let mut span = span("op");
        span.kind = kind;
        if let Some(db) = db {
            span.attributes.insert(key, AttrValue::String(db.into()));
        }
        derive_span_type(&span, &Resource::default()).to_owned()
    }

    fn assert_client_db_types<'a>(cases: impl IntoIterator<Item = (&'a str, &'a str, &'a str)>) {
        for (key, input, expected) in cases {
            assert_eq!(
                kind_type(SpanKind::Client, key, Some(input)),
                expected,
                "{key}={input:?}",
            );
        }
    }

    #[test]
    fn span_kind_and_non_sql_db_types_follow_agent_v2() {
        assert_eq!(kind_type(SpanKind::Server, "db.system", None), "web");
        assert_eq!(
            kind_type(SpanKind::Server, "db.system", Some("postgresql")),
            "web"
        );
        assert_eq!(kind_type(SpanKind::Client, "db.system", None), "http");
        assert_eq!(kind_type(SpanKind::Internal, "db.system", None), "custom");
        assert_eq!(
            kind_type(SpanKind::Internal, "db.system", Some("postgresql")),
            "custom"
        );
        assert_eq!(kind_type(SpanKind::Producer, "db.system", None), "custom");
        assert_eq!(kind_type(SpanKind::Consumer, "db.system", None), "custom");
        assert_eq!(
            kind_type(SpanKind::Unspecified, "db.system", None),
            "custom"
        );
        assert_eq!(
            kind_type(SpanKind::from_i32(9), "db.system", None),
            "custom"
        );

        assert_client_db_types(
            [
                ("cassandra", "cassandra"),
                ("redis", "redis"),
                ("memcached", "memcached"),
                ("mongodb", "mongodb"),
                ("elasticsearch", "elasticsearch"),
                ("opensearch", "opensearch"),
            ]
            .into_iter()
            .map(|(db, expected)| ("db.system", db, expected)),
        );

        assert_client_db_types(
            [
                "hive",
                "hbase",
                "neo4j",
                "couchbase",
                "couchdb",
                "cosmosdb",
                "azure.cosmosdb",
                "dynamodb",
                "aws.dynamodb",
                "geode",
                "postgres",
                "unknown_db",
            ]
            .into_iter()
            .map(|db| ("db.system", db, "db")),
        );

        // Newer OTel semconv `db.system.name` attribute
        assert_eq!(
            kind_type(SpanKind::Client, "db.system.name", Some("postgresql")),
            "sql"
        );
        // Non-fallback order: a raw non-empty `db.system` that normalizes to `""`
        // does not fall back to `db.system.name` (matching Agent `lookupString`).
        let mut span = span("query");
        span.kind = SpanKind::Client;
        span.attributes.insert("db.system", "   ".into());
        span.attributes
            .insert("db.system.name", "postgresql".into());
        assert_eq!(derive_span_type(&span, &Resource::default()), "http");
    }

    #[test]
    fn sql_db_types_follow_agent_v2() {
        assert_client_db_types(
            [
                "other_sql",
                "mssql",
                "microsoft.sql_server",
                "mysql",
                "oracle",
                "oracle.db",
                "db2",
                "ibm.db2",
                "postgresql",
                "redshift",
                "aws.redshift",
                "cloudscape",
                "hsqldb",
                "maxdb",
                "sap.maxdb",
                "ingres",
                "actian.ingres",
                "firstsql",
                "edb",
                "cache",
                "intersystems.cache",
                "firebird",
                "firebirdsql",
                "derby",
                "informix",
                "ibm.informix",
                "mariadb",
                "sqlite",
                "sybase",
                "teradata",
                "vertica",
                "h2",
                "h2database",
                "coldfusion",
                "cockroachdb",
                "progress",
                "hanadb",
                "sap.hana",
                "adabas",
                "softwareag.adabas",
                "filemaker",
                "instantdb",
                "interbase",
                "netezza",
                "ibm.netezza",
                "pervasive",
                "pointbase",
                "clickhouse",
            ]
            .into_iter()
            .map(|db| ("db.system", db, "sql")),
        );
    }

    #[test]
    fn db_system_precedence_and_normalization_follow_agent_v2() {
        // Span attribute wins over resource attribute for the same key.
        let mut span = span("op");
        span.kind = SpanKind::Client;
        span.attributes
            .insert("db.system", AttrValue::String("postgresql".into()));
        let mut resource = Resource::default();
        resource
            .attributes
            .insert("db.system", AttrValue::String("redis".into()));
        assert_eq!(derive_span_type(&span, &resource), "sql");

        // Non-string on span falls back to resource for the same key.
        span.attributes.insert("db.system", AttrValue::Integer(1));
        assert_eq!(derive_span_type(&span, &resource), "redis");

        // Earlier concept key (`db.system`) on resource wins over later key (`db.system.name`) on span.
        span.attributes
            .insert("db.system.name", AttrValue::String("postgresql".into()));
        assert_eq!(derive_span_type(&span, &resource), "redis");

        // Earlier concept key (`db.system`) on span wins over later key (`db.system.name`) on resource.
        span.attributes
            .insert("db.system", AttrValue::String("postgresql".into()));
        resource.attributes.remove("db.system");
        resource
            .attributes
            .insert("db.system.name", AttrValue::String("redis".into()));
        assert_eq!(derive_span_type(&span, &resource), "sql");

        // When `db.system` is absent/non-string on both, `db.system.name` is used.
        span.attributes.insert("db.system", AttrValue::Integer(1));
        assert_eq!(derive_span_type(&span, &resource), "sql");

        // Non-string on both keys falls through to "http".
        span.attributes
            .insert("db.system.name", AttrValue::Integer(1));
        resource
            .attributes
            .insert("db.system.name", AttrValue::Integer(1));
        assert_eq!(derive_span_type(&span, &resource), "http");

        // Tag value normalization (case, trailing illegal chars, collapsed internal illegal chars, all-illegal -> "").
        assert_client_db_types([
            ("db.system", "Redis", "redis"),
            ("db.system.name", "PostgreSQL", "sql"),
            ("db.system.name", "Microsoft.SQL_Server", "sql"),
            ("db.system", "redis  ", "redis"),
            ("db.system", "other  sql", "sql"),
            ("db.system", "  redis", "db"),
            ("db.system", "___", "http"),
            ("db.system", "   ", "http"),
        ]);
    }

    #[test]
    fn explicit_span_type_attribute_wins_over_kind_and_db() {
        let mut span = span("op");
        span.kind = SpanKind::Client;
        span.attributes
            .insert("db.system", AttrValue::String("postgresql".into()));
        span.attributes
            .insert("span.type", AttrValue::String("MyCustomType".into()));
        let mut resource = Resource::default();
        resource
            .attributes
            .insert("span.type", AttrValue::String("resource-type".into()));
        // Span attribute wins over resource, kind, and db.system, and is not normalized.
        assert_eq!(derive_span_type(&span, &resource), "MyCustomType");

        // Empty or non-string on span falls back to resource.
        span.attributes
            .insert("span.type", AttrValue::String(String::new()));
        assert_eq!(derive_span_type(&span, &resource), "resource-type");

        span.attributes.insert("span.type", AttrValue::Integer(1));
        assert_eq!(derive_span_type(&span, &resource), "resource-type");

        // When absent/empty on both, falls back to kind/db derivation.
        resource.attributes.remove("span.type");
        assert_eq!(derive_span_type(&span, &resource), "sql");

        span.kind = SpanKind::Server;
        span.attributes
            .insert("span.type", AttrValue::String("graphql".into()));
        assert_eq!(derive_span_type(&span, &Resource::default()), "graphql");
    }

    #[test]
    fn resource_name_uses_span_attributes_then_name() {
        let mut span = span("fallback");
        span.kind = SpanKind::Server;
        span.attributes
            .insert("http.request.method", AttrValue::String("GET".into()));
        span.attributes
            .insert("http.route", AttrValue::String("/users".into()));
        assert_eq!(
            derive_resource_name(&span, &Resource::default()),
            "GET /users"
        );

        span.kind = SpanKind::Client;
        span.attributes
            .insert("url.template", AttrValue::String("/users/{id}".into()));
        assert_eq!(
            derive_resource_name(&span, &Resource::default()),
            "GET /users/{id}"
        );

        span.attributes
            .insert("http.request.method", AttrValue::String("_OTHER".into()));
        assert_eq!(
            derive_resource_name(&span, &Resource::default()),
            "HTTP /users/{id}"
        );
    }

    #[test]
    fn resource_name_covers_rpc_messaging_graphql_and_db() {
        let mut span = span("fallback");
        span.attributes
            .insert("rpc.method", AttrValue::String("Get".into()));
        span.attributes
            .insert("rpc.service", AttrValue::String("Users".into()));
        assert_eq!(
            derive_resource_name(&span, &Resource::default()),
            "Get Users"
        );

        span.attributes = crate::event::typed_trace::Attributes::new();
        span.attributes
            .insert("messaging.operation", AttrValue::String("publish".into()));
        span.attributes.insert(
            "messaging.destination.name",
            AttrValue::String("orders".into()),
        );
        assert_eq!(
            derive_resource_name(&span, &Resource::default()),
            "publish orders"
        );

        span.attributes = crate::event::typed_trace::Attributes::new();
        span.attributes
            .insert("graphql.operation.type", AttrValue::String("query".into()));
        span.attributes
            .insert("graphql.operation.name", AttrValue::String("User".into()));
        assert_eq!(
            derive_resource_name(&span, &Resource::default()),
            "query User"
        );

        span.attributes = crate::event::typed_trace::Attributes::new();
        span.attributes
            .insert("db.system", AttrValue::String("postgresql".into()));
        span.attributes
            .insert("db.query.text", AttrValue::String("select 1".into()));
        assert_eq!(
            derive_resource_name(&span, &Resource::default()),
            "select 1"
        );

        span.attributes.remove("db.query.text");
        assert_eq!(
            derive_resource_name(&span, &Resource::default()),
            "fallback"
        );
    }

    #[test]
    fn span_attribute_wins_over_resource_and_long_names_truncate() {
        let mut span = span("fallback");
        span.kind = SpanKind::Server;
        span.attributes
            .insert("http.route", AttrValue::String("/span".into()));
        let mut resource = Resource::default();
        resource
            .attributes
            .insert("http.route", AttrValue::String("/resource".into()));
        resource
            .attributes
            .insert("http.request.method", AttrValue::String("POST".into()));
        assert_eq!(derive_resource_name(&span, &resource), "POST /span");

        span.attributes = crate::event::typed_trace::Attributes::new();
        span.attributes
            .insert("http.method", AttrValue::String("GET".into()));
        resource.attributes = crate::event::typed_trace::Attributes::new();
        resource
            .attributes
            .insert("http.request.method", AttrValue::String("POST".into()));
        assert_eq!(derive_resource_name(&span, &resource), "POST");

        span.attributes = crate::event::typed_trace::Attributes::new();
        span.attributes
            .insert("db.query.text", AttrValue::String("select span".into()));
        resource.attributes = crate::event::typed_trace::Attributes::new();
        resource
            .attributes
            .insert("db.system.name", AttrValue::String("postgresql".into()));
        resource
            .attributes
            .insert("db.statement", AttrValue::String("select resource".into()));
        assert_eq!(derive_resource_name(&span, &resource), "select resource");

        span.attributes = crate::event::typed_trace::Attributes::new();
        span.attributes
            .insert("http.request.method", AttrValue::Integer(1));
        span.attributes
            .insert("http.method", AttrValue::String("GET".into()));
        assert_eq!(derive_resource_name(&span, &Resource::default()), "GET");

        let mut name = "a".repeat(4999);
        name.push('é');
        name.push('z');
        assert_eq!(
            derive_resource_name(
                &Span::new(SpanId::new(2).expect("non-zero"), &name),
                &Resource::default()
            ),
            "a".repeat(4999)
        );
        assert_eq!(
            derive_resource_name(
                &Span::new(SpanId::new(3).expect("non-zero"), "b".repeat(5001)),
                &Resource::default()
            )
            .len(),
            5000
        );
    }
}
