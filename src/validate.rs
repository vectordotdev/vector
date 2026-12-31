#![allow(missing_docs)]

use std::{
    collections::HashMap,
    fmt,
    fs::remove_dir_all,
    path::{Path, PathBuf},
};

use clap::Parser;
use colored::Colorize;
use exitcode::ExitCode;
use vector_lib::enrichment::{Case, IndexHandle, TableRegistry};
use vector_vrl_metrics::MetricsStorage;
use vrl::value::ObjectMap;

use crate::cli::LogFormat;
use crate::{
    config::{
        self, Config, ConfigDiff, DynValidatedSink, SinkContext, TransformContext,
        loading::ConfigBuilderLoader,
    },
    schema::Definition,
    topology::{
        self,
        builder::{TopologyPieces, TopologyPiecesBuilder},
    },
};

/// Stub enrichment table used during config validation so VRL can resolve
/// table name references without loading actual table data.
#[derive(Clone)]
pub(crate) struct StubEnrichmentTable;

impl vector_lib::enrichment::Table for StubEnrichmentTable {
    fn find_table_row<'a>(
        &self,
        _: Case,
        _: &'a [vector_lib::enrichment::Condition<'a>],
        _: Option<&[String]>,
        _: Option<&vrl::value::Value>,
        _: Option<IndexHandle>,
    ) -> Result<ObjectMap, vector_lib::enrichment::Error> {
        unreachable!("stub table is compile-time only")
    }

    fn find_table_rows<'a>(
        &self,
        _: Case,
        _: &'a [vector_lib::enrichment::Condition<'a>],
        _: Option<&[String]>,
        _: Option<&vrl::value::Value>,
        _: Option<IndexHandle>,
    ) -> Result<Vec<ObjectMap>, vector_lib::enrichment::Error> {
        unreachable!("stub table is compile-time only")
    }

    fn add_index(
        &mut self,
        _: Case,
        _: &[&str],
    ) -> Result<IndexHandle, vector_lib::enrichment::Error> {
        Ok(IndexHandle(0))
    }

    fn index_fields(&self) -> Vec<(Case, Vec<String>)> {
        vec![]
    }

    fn needs_reload(&self) -> bool {
        false
    }
}

const TEMPORARY_DIRECTORY: &str = "validate_tmp";

#[derive(Parser, Debug)]
#[command(rename_all = "kebab-case")]
// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::struct_excessive_bools,
    reason = "Independent validation flags"
)]
pub struct Opts {
    /// Disables environment checks. That includes component checks and health checks.
    /// Secret placeholders are not resolved unless `--resolve-secrets` is also given.
    #[arg(long)]
    pub no_environment: bool,

    /// Resolves `SECRET[...]` placeholders from the configured secret backends
    /// before validating. Only applies together with `--no-environment`;
    /// without it, secrets are always resolved.
    #[arg(long, requires = "no_environment")]
    pub resolve_secrets: bool,

    /// Disables health checks during validation.
    #[arg(long)]
    pub skip_healthchecks: bool,

    /// Fail validation on warnings that are probably a mistake in the configuration
    /// or are recommended to be fixed.
    #[arg(short, long)]
    pub deny_warnings: bool,

    /// Vector config files in TOML format to validate.
    #[arg(
        id = "config-toml",
        long,
        env = "VECTOR_CONFIG_TOML",
        value_delimiter(',')
    )]
    pub paths_toml: Vec<PathBuf>,

    /// Vector config files in JSON format to validate.
    #[arg(
        id = "config-json",
        long,
        env = "VECTOR_CONFIG_JSON",
        value_delimiter(',')
    )]
    pub paths_json: Vec<PathBuf>,

    /// Vector config files in YAML format to validate.
    #[arg(
        id = "config-yaml",
        long,
        env = "VECTOR_CONFIG_YAML",
        value_delimiter(',')
    )]
    pub paths_yaml: Vec<PathBuf>,

    /// Any number of Vector config files to validate.
    /// Format is detected from the file name.
    /// If none are specified, the default config path `/etc/vector/vector.yaml`
    /// is targeted.
    #[arg(env = "VECTOR_CONFIG", value_delimiter(','))]
    pub paths: Vec<PathBuf>,

    /// Read configuration from files in one or more directories.
    /// File format is detected from the file name.
    ///
    /// Files not ending in .toml, .json, .yaml, or .yml will be ignored.
    #[arg(
        id = "config-dir",
        short = 'C',
        long,
        env = "VECTOR_CONFIG_DIR",
        value_delimiter(',')
    )]
    pub config_dirs: Vec<PathBuf>,

    /// Allow interpolation of environment variables in configuration files. Enabling this may
    /// expose environment secrets into your Vector configuration.
    #[arg(
        long,
        env = "VECTOR_DANGEROUSLY_ALLOW_ENV_VAR_INTERPOLATION",
        default_value = "false"
    )]
    pub dangerously_allow_env_var_interpolation: bool,
}

impl Opts {
    fn paths_with_formats(&self) -> Vec<config::ConfigPath> {
        config::merge_path_lists(vec![
            (&self.paths, None),
            (&self.paths_toml, Some(config::Format::Toml)),
            (&self.paths_json, Some(config::Format::Json)),
            (&self.paths_yaml, Some(config::Format::Yaml)),
        ])
        .map(|(path, hint)| config::ConfigPath::File(path, hint))
        .chain(
            self.config_dirs
                .iter()
                .map(|dir| config::ConfigPath::Dir(dir.clone())),
        )
        .collect()
    }
}

/// Performs topology, component, and health checks.
pub async fn validate(
    opts: &Opts,
    signal_handler: &mut crate::signal::SignalHandler,
    color: bool,
    log_format: LogFormat,
) -> ExitCode {
    let mut fmt = Formatter::new(color, log_format);

    let mut validated = true;

    let Some(mut config) = Box::pin(validate_config(opts, signal_handler, &mut fmt)).await else {
        return exitcode::CONFIG;
    };

    validated &= validate_transforms(opts, &config, &mut fmt);
    validated &= validate_sinks_with_context(&config, &mut fmt);

    if !opts.no_environment {
        if let Some(tmp_directory) = create_tmp_directory(&mut config, &mut fmt) {
            validated &= validate_environment(opts, &config, &mut fmt).await;
            remove_tmp_directory(&tmp_directory);
        } else {
            validated = false;
        }
    }

    if validated {
        fmt.validated();
        exitcode::OK
    } else {
        exitcode::CONFIG
    }
}

pub async fn validate_config(
    opts: &Opts,
    signal_handler: &mut crate::signal::SignalHandler,
    fmt: &mut Formatter,
) -> Option<Config> {
    // Prepare paths
    let paths = opts.paths_with_formats();
    let Some(paths) = config::process_paths(&paths) else {
        fmt.error("No config file paths");
        return None;
    };

    // Load
    let paths_list: Vec<_> = paths.iter().map(<&PathBuf>::from).collect();

    let mut report_error = |errors| {
        fmt.title(format!("Failed to load {paths_list:?}"));
        fmt.sub_error(errors);
    };

    // `--no-environment` keeps the config textually unmodified unless
    // `--resolve-secrets` is also given: no secret backends are contacted and
    // `SECRET[...]` placeholders stay in place. Otherwise resolve them like
    // the run path, so validation checks the config that would actually run.
    let builder = if opts.no_environment && !opts.resolve_secrets {
        ConfigBuilderLoader::default().load_from_paths(&paths)
    } else {
        Box::pin(config::loading::load_builder_from_paths_with_secrets(
            &paths,
            signal_handler,
            false,
        ))
        .await
    }
    .map_err(&mut report_error)
    .ok()?;

    config::init_log_schema(builder.global.log_schema.clone(), true);

    // Build
    let (config, warnings) = builder
        .build_with_warnings()
        .map_err(&mut report_error)
        .ok()?;

    // Warnings
    if warnings.is_empty() {
        fmt.success(format!("Loaded {paths_list:?}"));
    } else {
        if opts.deny_warnings {
            report_error(warnings);
            return None;
        }

        fmt.title(format!("Loaded with warnings {paths_list:?}"));
        fmt.sub_warning(warnings);
    }

    Some(config)
}

/// Builds a `TableRegistry` with stub tables for the configured enrichment tables,
/// so VRL can resolve table names without loading actual data. This lets config
/// validation catch real VRL errors (syntax, type, wrong table name) while
/// deferring data-loading to the environment phase.
fn stub_enrichment_tables(config: &Config) -> TableRegistry {
    let enrichment_tables = TableRegistry::default();
    let stubs: HashMap<String, Box<dyn vector_lib::enrichment::Table + Send + Sync>> = config
        .enrichment_tables
        .keys()
        .map(|key| {
            (
                key.to_string(),
                Box::new(StubEnrichmentTable)
                    as Box<dyn vector_lib::enrichment::Table + Send + Sync>,
            )
        })
        .collect();
    if !stubs.is_empty() {
        enrichment_tables.load(stubs);
        // Do not call finish_load(): table_ids() and add_index() (used during
        // VRL compilation) both operate on the loading stage. finish_load()
        // would move tables to the ArcSwap and make table_ids() return nothing.
    }
    enrichment_tables
}

fn validate_transforms(opts: &Opts, config: &Config, fmt: &mut Formatter) -> bool {
    let enrichment_tables = stub_enrichment_tables(config);
    let mut definition_cache = HashMap::new();
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    for (key, transform) in config.transforms() {
        let input_definitions = topology::schema::input_definitions(
            &transform.inputs,
            config,
            &enrichment_tables,
            &mut definition_cache,
        )
        .unwrap_or_default();

        let merged_schema_definition = input_definitions
            .iter()
            .map(|(_, definition)| definition.clone())
            .reduce(Definition::merge)
            .unwrap_or_else(Definition::any);

        let context = TransformContext {
            key: Some(key.clone()),
            globals: config.global.clone(),
            enrichment_tables: enrichment_tables.clone(),
            metrics_storage: MetricsStorage::default(),
            merged_schema_definition,
            schema: config.schema,
            ..Default::default()
        };

        let validation = transform.inner.validate_with_context(&context);
        warnings.extend(
            validation
                .warnings
                .into_iter()
                .map(|warning| format!("Transform \"{key}\": {warning}")),
        );
        errors.extend(
            validation
                .errors
                .into_iter()
                .map(|err| format!("Transform \"{key}\": {err}")),
        );
    }

    if !errors.is_empty() {
        fmt.title("Transform errors");
        fmt.sub_error(errors);
        if !warnings.is_empty() {
            fmt.title("Transform warnings");
            fmt.sub_warning(warnings);
        }
        return false;
    }

    if warnings.is_empty() {
        fmt.success("Transforms configuration");
        true
    } else if opts.deny_warnings {
        fmt.title("Transform warnings");
        fmt.sub_error(warnings);
        false
    } else {
        fmt.title("Transforms configuration with warnings");
        fmt.sub_warning(warnings);
        true
    }
}

fn validate_sinks_with_context(config: &Config, fmt: &mut Formatter) -> bool {
    let cx = SinkContext {
        enrichment_tables: stub_enrichment_tables(config),
        ..Default::default()
    };
    let mut errors = Vec::new();

    for (key, sink) in config.sinks() {
        let dyn_sink: &dyn DynValidatedSink = sink.inner.as_ref();
        if let Err(error) = dyn_sink.validate_with_context_dyn(&cx) {
            errors.push(format!("Sink \"{key}\": {error}"));
        }
    }

    if errors.is_empty() {
        fmt.success("Sinks configuration");
        true
    } else {
        fmt.title("Sink errors");
        fmt.sub_error(errors);
        false
    }
}

async fn validate_environment(opts: &Opts, config: &Config, fmt: &mut Formatter) -> bool {
    let diff = ConfigDiff::initial(config);

    let Some(mut pieces) = validate_components(config, &diff, fmt).await else {
        return false;
    };
    opts.skip_healthchecks || validate_healthchecks(opts, config, &diff, &mut pieces, fmt).await
}

async fn validate_components(
    config: &Config,
    diff: &ConfigDiff,
    fmt: &mut Formatter,
) -> Option<TopologyPieces> {
    match TopologyPiecesBuilder::new(config, diff).build().await {
        Ok(pieces) => {
            fmt.success("Component configuration");
            Some(pieces)
        }
        Err(errors) => {
            fmt.title("Component errors");
            fmt.sub_error(errors);
            None
        }
    }
}

async fn validate_healthchecks(
    opts: &Opts,
    config: &Config,
    diff: &ConfigDiff,
    pieces: &mut TopologyPieces,
    fmt: &mut Formatter,
) -> bool {
    if !config.healthchecks.enabled {
        fmt.warning("Health checks are disabled");
        return !opts.deny_warnings;
    }

    let healthchecks = topology::take_healthchecks(diff, pieces);
    // We are running health checks in serial so it's easier for the users
    // to parse which errors/warnings/etc. belong to which healthcheck.
    let mut validated = true;
    for (id, healthcheck) in healthchecks {
        let mut failed = |error| {
            validated = false;
            fmt.error(error);
        };

        trace!("Healthcheck for {id} starting.");
        match tokio::spawn(healthcheck).await {
            Ok(Ok(_)) => {
                if config
                    .sink(&id)
                    .expect("Sink not present")
                    .healthcheck()
                    .enabled
                {
                    fmt.success(format!("Health check \"{id}\""));
                } else {
                    fmt.warning(format!("Health check disabled for \"{id}\""));
                    validated &= !opts.deny_warnings;
                }
            }
            Ok(Err(e)) => failed(format!("Health check for \"{id}\" failed: {e}")),
            Err(error) if error.is_cancelled() => {
                failed(format!("Health check for \"{id}\" was cancelled"));
            }
            Err(_) => failed(format!("Health check for \"{id}\" panicked")),
        }
        trace!("Healthcheck for {id} done.");
    }

    validated
}

/// For data directory that we write to:
/// 1. Create a tmp directory in it.
/// 2. Change config to point to that tmp directory.
fn create_tmp_directory(config: &mut Config, fmt: &mut Formatter) -> Option<PathBuf> {
    match config
        .global
        .resolve_and_make_data_subdir(None, TEMPORARY_DIRECTORY)
    {
        Ok(path) => {
            config.global.data_dir = Some(path.clone());
            Some(path)
        }
        Err(error) => {
            fmt.error(error.to_string());
            None
        }
    }
}

fn remove_tmp_directory(path: &Path) {
    if let Err(error) = remove_dir_all(path) {
        error!(message = "Failed to remove temporary directory.", path = ?path, %error);
    }
}

pub enum Formatter {
    Text(TextFormatter),
    Json,
}

impl Formatter {
    fn new(color: bool, log_format: LogFormat) -> Self {
        match log_format {
            LogFormat::Text => Self::Text(TextFormatter::new(color)),
            LogFormat::Json => Self::Json,
        }
    }

    fn validated(&self) {
        match self {
            Self::Text(f) => f.validated(),
            Self::Json => JsonFormatter::validated(),
        }
    }

    fn success(&mut self, msg: impl AsRef<str>) {
        match self {
            Self::Text(f) => f.success(msg),
            Self::Json => JsonFormatter::success(msg),
        }
    }

    fn warning(&mut self, warning: impl AsRef<str>) {
        match self {
            Self::Text(f) => f.warning(warning),
            Self::Json => JsonFormatter::warning(warning),
        }
    }

    fn error(&mut self, error: impl AsRef<str>) {
        match self {
            Self::Text(f) => f.error(error),
            Self::Json => JsonFormatter::error(error),
        }
    }

    fn title(&mut self, title: impl AsRef<str>) {
        match self {
            Self::Text(f) => f.title(title),
            Self::Json => JsonFormatter::title(title),
        }
    }

    fn sub_warning<I: IntoIterator>(&mut self, warnings: I)
    where
        I::Item: fmt::Display,
    {
        match self {
            Self::Text(f) => f.sub_warning(warnings),
            Self::Json => JsonFormatter::sub_warning(warnings),
        }
    }

    fn sub_error<I: IntoIterator>(&mut self, errors: I)
    where
        I::Item: fmt::Display,
    {
        match self {
            Self::Text(f) => f.sub_error(errors),
            Self::Json => JsonFormatter::sub_error(errors),
        }
    }
}

pub struct JsonFormatter;

impl JsonFormatter {
    fn validated() {
        info!(message = "Validated.", internal_log_rate_limit = false);
    }

    fn success(msg: impl AsRef<str>) {
        info!(internal_log_rate_limit = false, "{}", msg.as_ref());
    }

    fn warning(warning: impl AsRef<str>) {
        warn!(internal_log_rate_limit = false, "{}", warning.as_ref());
    }

    fn error(error: impl AsRef<str>) {
        error!(internal_log_rate_limit = false, "{}", error.as_ref());
    }

    fn title(title: impl AsRef<str>) {
        info!(internal_log_rate_limit = false, "{}", title.as_ref());
    }

    fn sub_warning<I: IntoIterator>(warnings: I)
    where
        I::Item: fmt::Display,
    {
        for warning in warnings {
            warn!(internal_log_rate_limit = false, "{warning}");
        }
    }

    fn sub_error<I: IntoIterator>(errors: I)
    where
        I::Item: fmt::Display,
    {
        for error in errors {
            error!(internal_log_rate_limit = false, "{error}");
        }
    }
}

pub struct TextFormatter {
    /// Width of largest printed line
    max_line_width: usize,
    /// Can empty line be printed
    print_space: bool,
    color: bool,
    // Intros
    error_intro: String,
    warning_intro: String,
    success_intro: String,
}

impl TextFormatter {
    #[must_use]
    fn new(color: bool) -> Self {
        Self {
            max_line_width: 0,
            print_space: false,
            error_intro: if color {
                "x".red().to_string()
            } else {
                "x".to_owned()
            },
            warning_intro: if color {
                "~".yellow().to_string()
            } else {
                "~".to_owned()
            },
            success_intro: if color {
                "√".green().to_string()
            } else {
                "√".to_owned()
            },
            color,
        }
    }

    /// Final confirmation that validation process was successful.
    fn validated(&self) {
        #[allow(clippy::print_stdout)]
        {
            println!("{:-^width$}", "", width = self.max_line_width);
        }
        if self.color {
            // Coloring needs to be used directly so that print
            // infrastructure correctly determines length of the
            // "Validated". Otherwise, ansi escape coloring is
            // calculated into the length.
            #[allow(clippy::print_stdout)]
            {
                println!(
                    "{:>width$}",
                    "Validated".green(),
                    width = self.max_line_width
                );
            }
        } else {
            #[allow(clippy::print_stdout)]
            {
                println!("{:>width$}", "Validated", width = self.max_line_width);
            }
        }
    }

    /// Standalone line
    fn success(&mut self, msg: impl AsRef<str>) {
        self.print(format!("{} {}\n", self.success_intro, msg.as_ref()));
    }

    /// Standalone line
    fn warning(&mut self, warning: impl AsRef<str>) {
        self.print(format!("{} {}\n", self.warning_intro, warning.as_ref()));
    }

    /// Standalone line
    fn error(&mut self, error: impl AsRef<str>) {
        self.print(format!("{} {}\n", self.error_intro, error.as_ref()));
    }

    /// Marks sub
    fn title(&mut self, title: impl AsRef<str>) {
        self.space();
        self.print(format!(
            "{}\n{:-<width$}\n",
            title.as_ref(),
            "",
            width = title.as_ref().len()
        ));
    }

    /// A list of warnings that go with a title.
    fn sub_warning<I: IntoIterator>(&mut self, warnings: I)
    where
        I::Item: fmt::Display,
    {
        self.sub(self.warning_intro.clone(), warnings);
    }

    /// A list of errors that go with a title.
    fn sub_error<I: IntoIterator>(&mut self, errors: I)
    where
        I::Item: fmt::Display,
    {
        self.sub(self.error_intro.clone(), errors);
    }

    fn sub<I: IntoIterator>(&mut self, intro: impl AsRef<str>, msgs: I)
    where
        I::Item: fmt::Display,
    {
        for msg in msgs {
            self.print(format!("{} {msg}\n", intro.as_ref()));
        }
        self.space();
    }

    /// Prints empty space if necessary.
    fn space(&mut self) {
        if self.print_space {
            self.print_space = false;
            #[allow(clippy::print_stdout)]
            {
                println!();
            }
        }
    }

    fn print(&mut self, print: impl AsRef<str>) {
        let width = print
            .as_ref()
            .lines()
            .map(|line| {
                String::from_utf8_lossy(&strip_ansi_escapes::strip(line))
                    .chars()
                    .count()
            })
            .max()
            .unwrap_or(0);
        self.max_line_width = width.max(self.max_line_width);
        self.print_space = true;
        #[allow(clippy::print_stdout)]
        {
            print!("{}", print.as_ref());
        }
    }
}
