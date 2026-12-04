// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Telemetry of a client process: the CLI, the Lore service, and a host that links the library.
//!
//! [`init`] installs OpenTelemetry providers in the slots of `lore-telemetry`, never as the
//! process's global providers, and nothing is recorded until it has run. Each command gets one
//! operation span, whose context travels in the call's `LoreGlobalArgs` so that a relayed call
//! and a call made under a host's own trace join one trace. Log lines reach the logger provider
//! from the one log callback of the library.

use std::sync::Mutex;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;
use std::time::Duration;

use lore_base::error::AlreadyExists;
use lore_base::error::InvalidArguments;
use lore_base::log::LoreLogLevel;
use lore_base::version::LORE_LIBRARY_VERSION;
use lore_error_set::FfiError;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreGlobalArgs;
use lore_telemetry::ClientTelemetryConfig;
use lore_telemetry::OperationSpan;
use lore_telemetry::TelemetryError;
use lore_telemetry::export;
use lore_telemetry::trace_context::format_trace_parent;
use lore_telemetry::trace_context::parse_trace_context;
use opentelemetry::KeyValue;
use opentelemetry::logs::AnyValue;
use opentelemetry::logs::LogRecord as _;
use opentelemetry::logs::Logger as _;
use opentelemetry::logs::LoggerProvider as _;
use opentelemetry::logs::Severity;
use opentelemetry::trace::SpanKind;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::BatchConfigBuilder as LogBatchConfigBuilder;
use opentelemetry_sdk::logs::BatchLogProcessor;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::metrics::PeriodicReader;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::trace::BatchConfigBuilder as SpanBatchConfigBuilder;
use opentelemetry_sdk::trace::BatchSpanProcessor;
use opentelemetry_sdk::trace::Sampler;
use opentelemetry_sdk::trace::SdkTracerProvider;
use thiserror::Error;

/// The `service.name` of a client process that is the CLI.
const CLI_SERVICE_NAME: &str = "lore-cli";
/// The `service.name` of the Lore service.
const SERVICE_SERVICE_NAME: &str = "lore-service";
/// The `service.name` of a host that names none.
pub const DEFAULT_HOST_SERVICE_NAME: &str = "lore-capi";

/// What kind of process is setting up telemetry, which names its `service.name`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Process {
    /// The `lore` command line.
    Cli,
    /// `lore service run`.
    Service,
    /// A program that links the library, such as a C API host.
    Host { service_name: String },
}

impl Process {
    fn service_name(&self) -> &str {
        match self {
            Process::Cli => CLI_SERVICE_NAME,
            Process::Service => SERVICE_SERVICE_NAME,
            Process::Host { service_name } => service_name,
        }
    }
}

/// Why telemetry could not be set up.
#[derive(Debug, Error)]
pub enum TelemetryInitError {
    /// [`init`] succeeded earlier in this process.
    #[error("telemetry is already set up in this process")]
    AlreadyInitialized,
    /// An exporter could not be built.
    #[error("{0}")]
    Exporter(#[from] TelemetryError),
}

/// What [`init`] leaves for the rest of the process.
struct State {
    shutdown_timeout: Duration,
}

/// `Some` once [`init`] has succeeded. Held across `init`, so two callers don't both set up.
static STATE: Mutex<Option<State>> = Mutex::new(None);

/// The discriminant of the least severe level exported as a log record, 0 when none is.
static EXPORTED_LOG_LEVEL: AtomicU32 = AtomicU32::new(0);

/// Sets up telemetry for this process from `config`: builds the exporters on the net runtime and
/// installs the tracer, logger and meter providers.
///
/// Runs once per process, and before any instrument is created, as an instrument takes the meter
/// provider current when it is created. Building the exporters builds the net runtime, whose
/// size is fixed from then on, so a process sizes its runtimes first.
///
/// Where `config.logs` is enabled, installs the library's log callback unless the host installed
/// one, and sets the log level to the more verbose of the current level and `config.logs.level`.
/// A host with a callback of its own exports no logs.
pub fn init(config: &ClientTelemetryConfig, process: Process) -> Result<(), TelemetryInitError> {
    let mut state = STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.is_some() {
        return Err(TelemetryInitError::AlreadyInitialized);
    }
    if lore_telemetry::meter_requested() {
        lore_base::lore_warn!(
            "Telemetry is set up after an instrument was created, which stays unexported"
        );
    }

    let resource = resource(config, &process);
    let tracer_provider = tracer_provider(config, &resource)?;
    let logger_provider = config
        .logs
        .enabled
        .then(|| logger_provider(config, &resource))
        .transpose()?;
    let meter_provider = meter_provider(config, &resource)?;

    lore_telemetry::set_tracer_provider(tracer_provider);
    lore_telemetry::set_meter_provider(meter_provider);
    lore_storage::client_metrics::register();
    if let Some(logger_provider) = logger_provider {
        lore_telemetry::set_logger_provider(logger_provider);
        export_logs(config.logs.level);
    }
    lore_telemetry::set_enabled(true);

    *state = Some(State {
        shutdown_timeout: config.shutdown_timeout(),
    });
    Ok(())
}

/// Starts exporting log lines of `level` and above, taking the library's log callback where the
/// host installed none.
fn export_logs(level: LoreLogLevel) {
    EXPORTED_LOG_LEVEL.store(level as u32, Ordering::Relaxed);
    if lore_base::log::log_callback().is_none() {
        lore_base::log::set_log_callback(Some(crate::log::lore_log_dispatch));
    }
    keep_exported_log_level();
}

/// Lowers the library's log level to the level exported, where that is more verbose, so a later
/// reset of the level does not stop the export.
pub(crate) fn keep_exported_log_level() {
    let exported = match EXPORTED_LOG_LEVEL.load(Ordering::Relaxed) {
        1 => LoreLogLevel::Trace,
        2 => LoreLogLevel::Debug,
        3 => LoreLogLevel::Info,
        4 => LoreLogLevel::Warn,
        5 => LoreLogLevel::Error,
        _ => return,
    };
    // A level of None passes every message, and a callback reached only by the messages at or
    // above the level it is set to must see the ones this exports. Never less verbose than set.
    let current = lore_base::log::log_level();
    if current == LoreLogLevel::None || exported < current {
        lore_base::log::set_log_level(exported);
    }
}

/// Shuts the providers down, which flushes what they hold, waiting at most `timeout` for all of
/// them together. Telemetry is off from here on.
pub fn shutdown(timeout: Duration) {
    lore_telemetry::shutdown_providers(timeout);
}

/// [`shutdown`] with the timeout [`init`] stored, where [`init`] has succeeded.
pub(crate) fn shutdown_configured() {
    let timeout = STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .map(|state| state.shutdown_timeout);
    if let Some(timeout) = timeout {
        shutdown(timeout);
    }
}

/// The resource every signal of this process carries.
fn resource(config: &ClientTelemetryConfig, process: &Process) -> Resource {
    let mut attributes = vec![
        KeyValue::new("service.name", process.service_name().to_owned()),
        KeyValue::new("service.version", LORE_LIBRARY_VERSION.as_str()),
        KeyValue::new("service.instance.id", uuid::Uuid::new_v4().to_string()),
        KeyValue::new("os.type", os_type()),
    ];
    if let Some(host) = host_name() {
        attributes.push(KeyValue::new("host.name", host));
    }
    attributes.extend(
        config
            .additional_labels
            .iter()
            .map(|(name, value)| KeyValue::new(name.clone(), value.clone())),
    );
    Resource::builder_empty()
        .with_attributes(attributes)
        .build()
}

/// The operating system, as the `os.type` attribute names it.
fn os_type() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    }
}

#[cfg(unix)]
fn host_name() -> Option<String> {
    let mut buffer = [0u8; 256];
    // SAFETY: the buffer is writable for its whole length, which the call is told.
    let status = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    if status != 0 {
        return None;
    }
    let length = buffer.iter().position(|&byte| byte == 0)?;
    Some(String::from_utf8_lossy(&buffer[..length]).into_owned())
}

#[cfg(not(unix))]
#[allow(clippy::disallowed_methods)]
fn host_name() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

fn tracer_provider(
    config: &ClientTelemetryConfig,
    resource: &Resource,
) -> Result<SdkTracerProvider, TelemetryError> {
    let exporter = export::span_exporter(&config.exporter)?;
    let processor = BatchSpanProcessor::builder(exporter)
        .with_batch_config(
            SpanBatchConfigBuilder::default()
                .with_max_queue_size(config.exporter.exporter.queue_size)
                .build(),
        )
        .build();
    Ok(SdkTracerProvider::builder()
        .with_span_processor(processor)
        .with_sampler(Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(
            config.traces.sample_rate,
        ))))
        .with_resource(resource.clone())
        .build())
}

fn logger_provider(
    config: &ClientTelemetryConfig,
    resource: &Resource,
) -> Result<SdkLoggerProvider, TelemetryError> {
    let exporter = export::log_exporter(&config.exporter)?;
    let processor = BatchLogProcessor::builder(exporter)
        .with_batch_config(
            LogBatchConfigBuilder::default()
                .with_max_queue_size(config.exporter.exporter.queue_size)
                .build(),
        )
        .build();
    Ok(SdkLoggerProvider::builder()
        .with_log_processor(processor)
        .with_resource(resource.clone())
        .build())
}

fn meter_provider(
    config: &ClientTelemetryConfig,
    resource: &Resource,
) -> Result<SdkMeterProvider, TelemetryError> {
    let exporter = export::metric_exporter(&config.exporter)?;
    let reader = PeriodicReader::builder(exporter)
        .with_interval(Duration::from_millis(config.metrics.export_interval_millis))
        .build();
    Ok(SdkMeterProvider::builder()
        .with_resource(resource.clone())
        .with_reader(reader)
        .build())
}

/// Starts the span of the command `name` and makes it the parent of everything the call does:
/// `globals.trace_parent` and `trace_state` name the new span afterwards. The span is a child of
/// the span they named on entry, where that parses, and a root otherwise. `None` where telemetry
/// is off.
///
/// Called once per command, by the entry that runs it, and never by a call made from inside a
/// command. The caller ends the span with [`OperationSpan::complete`], or drops it.
#[lore_macro::test_pub]
pub(crate) fn start_operation(
    name: &'static str,
    kind: SpanKind,
    globals: &mut LoreGlobalArgs,
) -> Option<Box<OperationSpan>> {
    if !lore_telemetry::enabled() {
        return None;
    }
    let parent = std::str::from_utf8(globals.trace_parent.as_bytes())
        .ok()
        .filter(|trace_parent| !trace_parent.is_empty())
        .and_then(|trace_parent| {
            let trace_state = std::str::from_utf8(globals.trace_state.as_bytes()).unwrap_or("");
            parse_trace_context(trace_parent, trace_state)
        });
    let mut attributes = vec![
        KeyValue::new("lore.operation", name),
        KeyValue::new("lore.version", LORE_LIBRARY_VERSION.as_str()),
    ];
    // Settle the correlation id here, so the span, the globals relayed to the service and the
    // execution context built from them all carry the same one.
    if globals.correlation_id.is_empty() {
        globals.correlation_id = uuid::Uuid::new_v4().to_string().into();
    }
    if let Ok(correlation_id) = std::str::from_utf8(globals.correlation_id.as_bytes()) {
        attributes.push(KeyValue::new(
            "lore.correlation_id",
            correlation_id.to_owned(),
        ));
    }
    if let Ok(repository_path) = std::str::from_utf8(globals.repository_path.as_bytes())
        && !repository_path.is_empty()
    {
        attributes.push(KeyValue::new(
            "lore.repository.path",
            repository_path.to_owned(),
        ));
    }
    let span = OperationSpan::start(name, kind, parent.as_ref(), attributes)?;
    let context = span.span_context();
    globals.trace_parent = format_trace_parent(&context).into();
    globals.trace_state = context.trace_state().header().into();
    Some(span)
}

/// Ends the operation span `span`, where there is one, with `status`, and returns `status`.
pub(crate) fn finish_operation(span: Option<Box<OperationSpan>>, status: i32) -> i32 {
    if let Some(span) = span {
        span.complete(status);
    }
    status
}

/// Records on `span`, where there is one, whether the call ran in the Lore service.
pub(crate) fn set_relayed(span: &mut Option<Box<OperationSpan>>, relayed: bool) {
    if let Some(span) = span {
        span.set_attribute(KeyValue::new("lore.relayed", relayed));
    }
}

/// Exports a log line as a log record, where a logger provider is installed and `level` is at or
/// above the level exported. The record carries the trace and span IDs of `execution`'s span. A
/// line with no execution context, from a background task, carries none.
pub(crate) fn emit_log(
    level: LoreLogLevel,
    location: &str,
    message: &str,
    execution: Option<&ExecutionContext>,
) {
    let exported = EXPORTED_LOG_LEVEL.load(Ordering::Relaxed);
    if exported == 0 || (level as u32) < exported {
        return;
    }
    let Some(provider) = lore_telemetry::logger_provider() else {
        return;
    };
    let logger = provider.logger("lore");
    let mut record = logger.create_log_record();
    let (severity, text) = match level {
        LoreLogLevel::None | LoreLogLevel::Trace => (Severity::Trace, "TRACE"),
        LoreLogLevel::Debug => (Severity::Debug, "DEBUG"),
        LoreLogLevel::Info => (Severity::Info, "INFO"),
        LoreLogLevel::Warn => (Severity::Warn, "WARN"),
        LoreLogLevel::Error => (Severity::Error, "ERROR"),
    };
    record.set_severity_number(severity);
    record.set_severity_text(text);
    record.set_body(AnyValue::String(message.to_owned().into()));
    record.add_attribute("code.namespace", location.to_owned());
    if let Some(execution) = execution {
        record.add_attribute(
            "lore.correlation_id",
            execution.dispatcher.correlation_id.clone(),
        );
        if let Some(trace) = execution.trace() {
            record.set_trace_context(trace.trace_id(), trace.span_id(), Some(trace.trace_flags()));
        }
    }
    logger.emit(record);
}

/// [`init`] for a C API host: `toml` is a whole TOML document with a `[telemetry]` table, in the
/// form of the user-level `config.toml`, and `service_name` the host's `service.name`, where
/// given. Returns 0, or the FFI code of why telemetry was not set up: `InvalidArguments` for text
/// that is missing, not TOML, with no `[telemetry]` table or with invalid fields in it, or for
/// exporters that can't be built, each leaving the single call available, and `AlreadyExists`
/// once an earlier call has set telemetry up.
pub(crate) fn configure_host(toml: Option<&[u8]>, service_name: Option<&[u8]>) -> i32 {
    let invalid = |reason: &str| {
        lore_base::lore_warn!("Telemetry is not configured: {reason}");
        InvalidArguments {
            reason: reason.to_owned(),
        }
        .ffi_code()
    };
    let Some(toml) = toml else {
        return invalid("no telemetry configuration given");
    };
    let Ok(toml) = std::str::from_utf8(toml) else {
        return invalid("the telemetry configuration is not UTF-8");
    };
    let service_name = match service_name.map(std::str::from_utf8) {
        None | Some(Ok("")) => DEFAULT_HOST_SERVICE_NAME.to_owned(),
        Some(Ok(name)) => name.to_owned(),
        Some(Err(_)) => return invalid("the service name is not UTF-8"),
    };
    let config = match lore_revision::global::telemetry_from_toml(toml) {
        Ok(Some(config)) => config,
        Ok(None) => return invalid("the configuration has no [telemetry] table"),
        Err(error) => return invalid(&error.to_string()),
    };
    match init(&config, Process::Host { service_name }) {
        Ok(()) => 0,
        Err(TelemetryInitError::AlreadyInitialized) => AlreadyExists.ffi_code(),
        Err(error @ TelemetryInitError::Exporter(_)) => invalid(&error.to_string()),
    }
}
