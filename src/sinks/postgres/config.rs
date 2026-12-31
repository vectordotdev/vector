use std::{collections::BTreeMap, str::FromStr};

use futures::FutureExt;
use itertools::Itertools;
use sqlx::{
    Pool, Postgres,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use tower::ServiceBuilder;
use vector_lib::{
    config::AcknowledgementsConfig,
    configurable::{component::GenerateConfig, configurable_component},
    sink::VectorSink,
    stream::BatcherSettings,
};

use super::{
    service::{OnConflict, PostgresRetryLogic, PostgresService},
    sink::PostgresSink,
};
use crate::{
    config::{Input, SinkConfig, SinkContext, ValidatedSink},
    serde::OneOrMany,
    sinks::{
        Healthcheck,
        util::{
            BatchConfig, RealtimeSizeBasedDefaultBatchSettings, ServiceBuilderExt,
            TowerRequestConfig, TowerRequestSettings, UriSerde, uri::protocol_endpoint,
        },
    },
};

const fn default_pool_size() -> u32 {
    5
}

/// How the sink handles rows that violate a unique or exclusion constraint on insert.
#[configurable_component]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OnConflictConfig {
    /// Fail the whole batch when any row conflicts with an existing row.
    ///
    /// This is the default.
    #[default]
    Error,

    /// Skip rows that conflict with an existing row and insert the rest of the batch.
    ///
    /// This appends `ON CONFLICT DO NOTHING` to the insert statement. Skipped rows are reported
    /// as intentionally discarded events.
    ///
    /// PostgreSQL rejects this statement on a table that has a `DEFERRABLE` unique or exclusion
    /// constraint, even when no row conflicts. Keep the default for such tables.
    DoNothing,

    /// Upserts rows on conflict with an existing row and insert the rest of the batch.
    ///
    /// When an event's insert conflicts with a table's primary key,
    /// an update will be performed instead of an insert.
    ///
    /// **Note**: This only handles **primary key conflicts**. Other
    /// constraint violations when inserting will cause an error and
    /// fail the entire batch.
    ///
    /// **Note**: If multiple events in a single batch will update the
    /// same row, only the first event will be used to update the row
    /// base on your upsert.order_column(s). To handle this behavior
    /// yourself, use a *dedupe* transform long enough for the sink's
    /// batch size.
    DoUpdate,
}

/// DoUpdate-specific options
#[configurable_component]
#[derive(Clone, Debug, Derivative)]
#[serde(rename_all = "lowercase")]
pub struct DoUpdateOption {
    /// Column(s) part of the table's primary key.
    ///
    /// This parameter is vulnerable to SQL injection attacks as it
    /// is used directly in an SQL query and cannot be injected as a
    /// parameter to a prepared statement. Only use trusted inputs/values
    /// for this field.
    ///
    /// **Note**: If a column name needs to be quoted, you must place
    /// double quotes around the column name here.
    #[serde(alias = "primary_key")]
    pub primary_keys: OneOrMany<String>,

    /// Column(s) to update when an insert conflicts with a table's
    /// primary key.
    ///
    /// This parameter is vulnerable to SQL injection attacks as it
    /// is used directly in an SQL query and cannot be injected as a
    /// parameter to a prepared statement. Only use trusted inputs/values
    /// for this field.
    ///
    /// **Note**: If a column name needs to be quoted, you must place
    /// double quotes around the column name here.
    /// ex: "\"column name\""
    #[serde(alias = "update_column")]
    pub update_columns: OneOrMany<String>,

    /// Column(s) to use to determine the order events should be ordered
    /// when upserting.
    #[serde(alias = "order_column")]
    pub order_columns: Vec<OrderColumn>,
}

/// A mapping of column `name` to its ordering
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(
    into = "BTreeMap<String, OrderingDirection>",
    try_from = "BTreeMap<String, OrderingDirection>"
)]
pub struct OrderColumn {
    pub name: String,

    pub direction: OrderingDirection,
}

impl From<OrderColumn> for BTreeMap<String, OrderingDirection> {
    fn from(value: OrderColumn) -> Self {
        BTreeMap::from([(value.name, value.direction)])
    }
}

impl TryFrom<BTreeMap<String, OrderingDirection>> for OrderColumn {
    type Error = &'static str;

    fn try_from(value: BTreeMap<String, OrderingDirection>) -> Result<Self, Self::Error> {
        let mut iter = value.into_iter();

        let Some((name, direction)) = iter.next() else {
            return Err("expected a map with exactly one entry");
        };

        if iter.next().is_some() {
            return Err("expected a map with exactly one entry");
        }

        Ok(OrderColumn { name, direction })
    }
}

/// Direction to order the column in.
#[configurable_component]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OrderingDirection {
    /// Order the column in ascending order.
    ///
    /// This is the default.
    #[default]
    #[serde(alias = "asc")]
    Ascending,

    /// Order the column in descending order.
    #[serde(alias = "desc")]
    Descending,
}

impl std::fmt::Display for OrderingDirection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Ascending => "ASC",
            Self::Descending => "DESC",
        })
    }
}

/// Configuration for the `postgres` sink.
#[configurable_component(sink("postgres", "Deliver log data to a PostgreSQL database."))]
#[derive(Clone, Default, Debug)]
#[serde(deny_unknown_fields)]
pub struct PostgresConfig {
    /// The PostgreSQL server connection string. It can contain the username and password.
    /// See [PostgreSQL documentation](https://www.postgresql.org/docs/current/libpq-connect.html#LIBPQ-CONNSTRING) about connection strings for more information
    /// about valid formats and options that can be used.
    pub endpoint: String,

    /// The table that data is inserted into. This table parameter is vulnerable
    /// to SQL injection attacks as Vector does not validate or sanitize it, you must not use untrusted input.
    /// This parameter will be directly interpolated in the SQL query statement,
    /// as table names as parameters in prepared statements are not allowed in PostgreSQL.
    pub table: String,

    /// The postgres connection pool size. See [this](https://docs.rs/sqlx/latest/sqlx/struct.Pool.html#why-use-a-pool) for more
    /// information about why a connection pool should be used.
    #[serde(default = "default_pool_size")]
    pub pool_size: u32,

    /// Event batching behavior.
    ///
    /// Note that as PostgreSQL's `jsonb_populate_recordset` function is used to insert events,
    /// a single event in the batch can make the whole batch to fail. For example, if a single event within the batch triggers
    /// a unique constraint violation in the destination table, the whole event batch will fail.
    ///
    /// To skip rows that violate a unique constraint without failing the batch, set `on_conflict` to `do_nothing`.
    ///
    /// For other kinds of constraint violations, [triggers](https://www.postgresql.org/docs/current/sql-createtrigger.html)
    /// on constraint violations can be defined at a database level to change the behavior of the insert operation on specific tables.
    /// Alternatively, setting `max_events` batch setting to `1` will make each event to be inserted independently,
    /// so events that trigger a constraint violation will not affect the rest of the events.
    #[serde(default)]
    pub batch: BatchConfig<RealtimeSizeBasedDefaultBatchSettings>,

    #[serde(default)]
    pub on_conflict: OnConflictConfig,

    #[serde(default)]
    #[serde(alias = "do_update")]
    pub do_update_option: Option<DoUpdateOption>,

    #[serde(default)]
    pub request: TowerRequestConfig,

    #[serde(
        default,
        deserialize_with = "crate::serde::object_only",
        skip_serializing_if = "crate::serde::is_default"
    )]
    pub acknowledgements: AcknowledgementsConfig,
}

impl GenerateConfig for PostgresConfig {
    fn generate_config() -> serde_json::Value {
        serde_yaml::from_str(indoc::indoc! {
            r#"endpoint: "postgres://user:password@localhost/default"
            table: table
        "#,
        })
        .unwrap()
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "postgres")]
impl SinkConfig for PostgresConfig {
    fn input(&self) -> Input {
        Input::all()
    }

    fn acknowledgements(&self) -> &AcknowledgementsConfig {
        &self.acknowledgements
    }
}

#[derive(Clone, Debug)]
pub struct ValidatedPostgres {
    batch_settings: BatcherSettings,
    request_settings: TowerRequestSettings,
    endpoint_uri: UriSerde,
    on_conflict: OnConflict,
}

/// PostgreSQL endpoints may carry credentials as userinfo or as a `password`
/// query parameter (SQLx percent-decodes query keys), so they are always
/// redacted from error messages.
fn redact_endpoint(_endpoint: &str) -> String {
    "<redacted endpoint>".to_owned()
}

/// Validates the PostgreSQL connection string without touching the network or
/// filesystem.
///
/// SQLx applies `.pgpass` when a connection string has no password. An empty
/// password is appended to the validation-only URL so SQLx validates every
/// option without reading `$PGPASSFILE` or `~/.pgpass`.
fn validate_pg_endpoint(endpoint: &str) -> crate::Result<()> {
    let mut url = url::Url::parse(endpoint).map_err(|e| {
        format!(
            "invalid PostgreSQL connection string `{}`: {e}",
            redact_endpoint(endpoint)
        )
    })?;
    if !matches!(url.scheme(), "postgres" | "postgresql") {
        return Err(format!(
            "invalid PostgreSQL connection string `{}`: expected a \
             `postgres://` or `postgresql://` URL, got scheme `{}`",
            redact_endpoint(endpoint),
            url.scheme()
        )
        .into());
    }
    url.query_pairs_mut().append_pair("password", "");
    pg_connect_options(url.as_str()).map(|_| ())
}

/// Parses the PostgreSQL connection string into SQLx connect options.
///
/// Unlike [`validate_pg_endpoint`], this may read `$PGPASSFILE` or `~/.pgpass`
/// to resolve a missing password, so it is only invoked at build time.
fn pg_connect_options(endpoint: &str) -> crate::Result<PgConnectOptions> {
    PgConnectOptions::from_str(endpoint).map_err(|e| {
        format!(
            "invalid PostgreSQL connection string `{}`: {e}",
            redact_endpoint(endpoint)
        )
        .into()
    })
}

/// Validates that all items, the one or many, are non-empty strings
fn confirm_non_empty_items<'i, I>(mut items: I, name: &str) -> crate::Result<()>
where
    I: Iterator<Item = &'i String>,
{
    match items.next() {
        None => return Err(format!("`{name}` must contain at least one column.").into()),
        Some(item) if item.is_empty() => {
            return Err(format!("`{name}` cannot be empty.").into());
        }
        _ => (),
    };

    if items.any(String::is_empty) {
        return Err(format!("`{name}` cannot have an empty entry.").into());
    }

    Ok(())
}

fn confirm_non_empty_one_or_many(items: &OneOrMany<String>, name: &str) -> crate::Result<()> {
    match items {
        OneOrMany::One(item) => confirm_non_empty_items(std::iter::once(item), name),
        OneOrMany::Many(items) => confirm_non_empty_items(items.iter(), name),
    }
}

#[async_trait::async_trait]
impl ValidatedSink for PostgresConfig {
    type Validated = ValidatedPostgres;

    fn validate(&self) -> crate::Result<ValidatedPostgres> {
        if self.pool_size == 0 {
            return Err("`pool_size` must be greater than zero".into());
        }

        let batch_settings = self.batch.into_batcher_settings()?;
        let request_settings = self.request.into_settings();
        let endpoint_uri: UriSerde = self.endpoint.parse()?;
        validate_pg_endpoint(&self.endpoint)?;

        let on_conflict = match &self.on_conflict {
            OnConflictConfig::Error => OnConflict::Error,
            OnConflictConfig::DoNothing => OnConflict::DoNothing,
            OnConflictConfig::DoUpdate => {
                let Some(ref options) = self.do_update_option else {
                    return Err(
                        "`do_update` must be defined when using \"do_update\" for `on_conflict`."
                            .into(),
                    );
                };

                confirm_non_empty_one_or_many(&options.primary_keys, "primary_keys")?;
                confirm_non_empty_one_or_many(&options.update_columns, "update_columns")?;
                confirm_non_empty_items(
                    options.order_columns.iter().map(|entry| &entry.name),
                    "order_columns",
                )?;

                // Ordering columns must start with select distinct expression columns (the primary key columns)
                let primary_keys = options.primary_keys.clone().to_vec();
                let order_columns = &options.order_columns;

                // Ensure a direction is only set once for a given column
                let mut directions = BTreeMap::new();
                for OrderColumn { name, direction } in &options.order_columns {
                    if directions
                        .insert(name, direction)
                        .is_some_and(|previous| previous != direction)
                    {
                        return Err(format!(
                            "`order_columns` specifies conflicting directions for `{name}`."
                        )
                        .into());
                    }
                }
                drop(directions);

                if order_columns.len() < primary_keys.len() {
                    return Err("`order_columns` must start with `primary_keys`.".into());
                }

                if order_columns
                    .iter()
                    .zip(primary_keys.iter())
                    .any(|(order, primary)| &order.name != primary)
                {
                    return Err("`order_columns` must start with `primary_keys`.".into());
                }

                if order_columns.len() == primary_keys.len() {
                    warn!(
                        "`order_columns` are the same as `primary_keys`, this doesn't guarantee any ordering of conflicting upsert updates."
                    );
                }

                OnConflict::DoUpdate {
                    primary_keys: primary_keys.join(","),
                    update_columns: match options.update_columns {
                        OneOrMany::One(ref column) => {
                            format!("{column}=EXCLUDED.{column}").to_owned()
                        }
                        OneOrMany::Many(ref columns) => columns
                            .iter()
                            .map(|column| format!("{column}=EXCLUDED.{column}"))
                            .join(","),
                    },
                    order_columns: order_columns
                        .iter()
                        .map(|OrderColumn { name, direction }: &OrderColumn| {
                            format!("{name} {direction}")
                        })
                        .join(","),
                }
            }
        };

        Ok(ValidatedPostgres {
            batch_settings,
            request_settings,
            endpoint_uri,
            on_conflict,
        })
    }

    async fn build(
        &self,
        validated: &ValidatedPostgres,
        _cx: SinkContext,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        let ValidatedPostgres {
            batch_settings,
            request_settings,
            endpoint_uri,
            on_conflict,
        } = validated.clone();

        // `PgConnectOptions::from_str` may read `$PGPASSFILE` or `~/.pgpass`
        // to resolve a missing password, so it runs here rather than in
        // `validate`.
        let pg_connect_options = pg_connect_options(&self.endpoint)?;

        let connection_pool = PgPoolOptions::new()
            .max_connections(self.pool_size)
            .connect_lazy_with(pg_connect_options);

        let healthcheck = healthcheck(connection_pool.clone()).boxed();

        // The endpoint label must not carry credentials or query parameters.
        let endpoint = protocol_endpoint(endpoint_uri.uri).1;
        let service =
            PostgresService::new(connection_pool, self.table.clone(), endpoint, on_conflict);
        let service = ServiceBuilder::new()
            .settings(request_settings, PostgresRetryLogic)
            .service(service);

        let sink = PostgresSink::new(service, batch_settings);

        Ok((VectorSink::from_event_streamsink(sink), healthcheck))
    }
}

async fn healthcheck(connection_pool: Pool<Postgres>) -> crate::Result<()> {
    sqlx::query("SELECT 1").execute(&connection_pool).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<PostgresConfig>();
    }

    #[test]
    fn parse_config() {
        let cfg = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "postgres://user:password@localhost/default"
            table: "mytable"
        "#})
        .unwrap();
        assert_eq!(cfg.endpoint, "postgres://user:password@localhost/default");
        assert_eq!(cfg.table, "mytable");
    }

    #[test]
    fn parse_on_conflict() {
        let default_cfg = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "postgres://user:password@localhost/default"
            table: "mytable"
        "#})
        .unwrap();
        assert_eq!(default_cfg.on_conflict, OnConflictConfig::Error);

        let cfg = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "postgres://user:password@localhost/default"
            table: "mytable"
            on_conflict: do_nothing
        "#})
        .unwrap();
        assert_eq!(cfg.on_conflict, OnConflictConfig::DoNothing);

        let cfg = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "postgres://user:password@localhost/default"
            table: "mytable"
            on_conflict: do_update
        "#})
        .unwrap();
        assert_eq!(cfg.on_conflict, OnConflictConfig::DoUpdate);
    }

    #[test]
    fn validate_produces_usable_values() {
        use crate::config::ValidatedSink;

        let cfg = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "postgres://user:password@localhost/default"
            table: "mytable"
        "#})
        .unwrap();
        let validated = cfg.validate().expect("validation should succeed");
        // The parsed endpoint URI redacts the password in its Display output.
        assert_eq!(validated.endpoint_uri.uri.host(), Some("localhost"));
        assert_eq!(validated.endpoint_uri.uri.path(), "/default");
    }

    #[test]
    fn validate_accepts_valid_postgres_dsn() {
        use crate::config::ValidatedSink;

        let cfg = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "postgres://user:password@localhost/default"
            table: "mytable"
        "#})
        .unwrap();
        cfg.validate().expect("valid postgres DSN should validate");
    }

    #[test]
    fn validate_rejects_zero_pool_size() {
        use crate::config::ValidatedSink;

        let cfg = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "postgres://user:password@localhost/default"
            table: "mytable"
            pool_size: 0
        "#})
        .unwrap();
        assert!(
            cfg.validate().is_err(),
            "zero connection pool size should not validate"
        );
    }

    #[test]
    fn validate_rejects_invalid_sqlx_dsn_option() {
        use crate::config::ValidatedSink;

        let cfg = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "postgres://user:password@localhost/default?sslmode=bogus"
            table: "mytable"
        "#})
        .unwrap();
        assert!(
            cfg.validate().is_err(),
            "invalid SQLx DSN option should not validate"
        );
    }

    #[test]
    fn validate_rejects_non_postgres_uri() {
        use crate::config::ValidatedSink;

        let cfg = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "https://example.com"
            table: "mytable"
        "#})
        .unwrap();
        let err = cfg
            .validate()
            .expect_err("generic URI should not validate as a postgres DSN");
        assert!(
            err.to_string()
                .contains("invalid PostgreSQL connection string"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_rejects_malformed_postgres_dsn() {
        use crate::config::ValidatedSink;

        let cfg = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "postgres://user:password@localhost:notaport/default"
            table: "mytable"
        "#})
        .unwrap();
        assert!(
            cfg.validate().is_err(),
            "malformed postgres DSN should not validate"
        );
    }

    #[test]
    fn validate_redacts_credentials_from_errors() {
        use crate::config::ValidatedSink;

        // A valid URI with credentials but a non-`postgres` scheme parses as a
        // `UriSerde` and reaches `parse_pg_connect_options`, whose error must
        // not echo the credentials back into validation output.
        let cfg = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "https://user:secret@example.com/db"
            table: "mytable"
        "#})
        .unwrap();
        let err = cfg
            .validate()
            .expect_err("non-postgres URI should not validate as a postgres DSN");
        let message = err.to_string();
        assert!(
            !message.contains("secret"),
            "credentials must not leak into validation errors: {message}"
        );
        assert!(
            message.contains("<redacted endpoint>"),
            "unexpected error: {message}"
        );
    }

    #[test]
    fn validate_redacts_password_query_param_from_errors() {
        use crate::config::ValidatedSink;

        // SQLx also accepts the password as a `password` query parameter; a
        // DSN carrying one must not echo it into validation errors.
        let cfg = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "https://example.com/db?password=secret"
            table: "mytable"
        "#})
        .unwrap();
        let err = cfg
            .validate()
            .expect_err("non-postgres URI should not validate as a postgres DSN");
        let message = err.to_string();
        assert!(
            !message.contains("secret"),
            "credentials must not leak into validation errors: {message}"
        );
        assert!(
            message.contains("<redacted endpoint>"),
            "unexpected error: {message}"
        );
    }

    #[test]
    fn validate_accepts_valid_do_update_options() {
        use crate::config::ValidatedSink;

        let cfg = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "postgres://user:password@localhost/default"
            table: "mytable"
            on_conflict: do_update
            do_update:
              primary_key: primary
              update_column: update
              order_columns:
                - primary: asc
                - order: desc
        "#})
        .unwrap();
        let validated = cfg.validate().expect("validation should succeed");
        assert_eq!(
            validated.on_conflict,
            OnConflict::DoUpdate {
                primary_keys: "primary".to_owned(),
                update_columns: "update=EXCLUDED.update".to_owned(),
                order_columns: "primary ASC,order DESC".to_owned(),
            }
        );
    }

    #[test]
    fn validate_rejects_missing_do_update_options() {
        use crate::config::ValidatedSink;

        let cfg = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "postgres://user:password@localhost/default"
            table: "mytable"
            on_conflict: do_update
        "#})
        .unwrap();
        let err = cfg
            .validate()
            .expect_err("missing do_update should not validate");

        let message = err.to_string();
        assert!(
            message.contains("`do_update` must be defined"),
            "unexpected error: {message}"
        );
    }

    #[test]
    fn validate_rejects_empty_primary_entries() {
        use crate::config::ValidatedSink;

        let cfg = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "postgres://user:password@localhost/default"
            table: "mytable"
            on_conflict: do_update
            do_update:
              primary_keys: []
              update_column: update
              order_columns:
                - primary: asc
                - order: desc
        "#})
        .unwrap();
        let err = cfg
            .validate()
            .expect_err("empty primary_keys should not validate");

        let message = err.to_string();
        assert_eq!(
            message, "`primary_keys` must contain at least one column.",
            "unexpected error: {message}"
        );
    }

    #[test]
    fn validate_rejects_blank_update_column_entry() {
        use crate::config::ValidatedSink;

        let cfg = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "postgres://user:password@localhost/default"
            table: "mytable"
            on_conflict: do_update
            do_update:
              primary_key: primary
              update_columns:
                - update
                - ""
              order_columns:
                - primary: asc
                - order: desc
        "#})
        .unwrap();
        let err = cfg
            .validate()
            .expect_err("empty update_columns entry should not validate");

        let message = err.to_string();
        assert_eq!(
            message, "`update_columns` cannot have an empty entry.",
            "unexpected error: {message}"
        );
    }

    #[test]
    fn validate_rejects_blank_primary_key() {
        use crate::config::ValidatedSink;

        let cfg = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "postgres://user:password@localhost/default"
            table: "mytable"
            on_conflict: do_update
            do_update:
              primary_key: ""
              update_column: update
              order_columns:
                - primary: asc
                - order: desc
        "#})
        .unwrap();
        let err = cfg
            .validate()
            .expect_err("blank primary_key should not validate");

        let message = err.to_string();
        assert_eq!(
            message, "`primary_keys` cannot be empty.",
            "unexpected error: {message}"
        );
    }

    #[test]
    fn validate_rejects_fewer_order_columns_than_primary_keys() {
        use crate::config::ValidatedSink;

        let cfg = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "postgres://user:password@localhost/default"
            table: "mytable"
            on_conflict: do_update
            do_update:
              primary_keys:
                - primary
                - keys
              update_column: update
              order_columns:
                - order: desc
        "#})
        .unwrap();
        let err = cfg
            .validate()
            .expect_err("fewer order columns than primary keys should not validate");

        let message = err.to_string();
        assert!(
            message.contains("must start with"),
            "unexpected error: {message}"
        );
    }

    #[test]
    fn validate_rejects_order_columns_not_leading_with_primary_keys() {
        use crate::config::ValidatedSink;

        let cfg = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "postgres://user:password@localhost/default"
            table: "mytable"
            on_conflict: do_update
            do_update:
              primary_keys:
                - a
                - b
                - c
              update_column: update
              order_columns:
                - a: asc
                - c: desc
                - b: desc
                - d: asc
        "#})
        .unwrap();
        let err = cfg
            .validate()
            .expect_err("order columns not starting with primary keys should not validate");

        let message = err.to_string();
        assert!(
            message.contains("must start with"),
            "unexpected error: {message}"
        );
    }

    #[test]
    fn validate_rejects_order_columns_with_multiple_keys_per_entry() {
        let err = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "postgres://user:password@localhost/default"
            table: "mytable"
            on_conflict: do_update
            do_update:
              primary_keys:
                - a
                - b
                - c
              update_column: update
              order_columns:
                - a: asc
                  wrong: desc
                - b: desc
                - c: desc
                - d: asc
        "#})
        .expect_err("order columns with more than one key/value per entry should not validate");

        let message = err.to_string();
        assert!(
            message.contains("expected a map with exactly one entry"),
            "unexpected error: {message}"
        );
    }

    #[test]
    fn validate_rejects_order_columns_with_conflicting_directions() {
        use crate::config::ValidatedSink;

        let cfg = serde_yaml::from_str::<PostgresConfig>(indoc::indoc! {r#"
            endpoint: "postgres://user:password@localhost/default"
            table: "mytable"
            on_conflict: do_update
            do_update:
              primary_keys:
                - a
                - b
                - c
              update_column: update
              order_columns:
                - a: asc
                - b: desc
                - c: desc
                - dup: asc
                - dup: desc
        "#})
        .unwrap();
        let err = cfg
            .validate()
            .expect_err("order columns with conflicting directions should not validate");

        let message = err.to_string();
        assert!(
            message.contains("conflicting directions for `dup`"),
            "unexpected error: {message}"
        );
    }
}
