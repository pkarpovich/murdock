mod loki;

use std::collections::HashMap;
use std::time::Duration;

use opentelemetry::propagation::TextMapPropagator;
use opentelemetry::trace::{Status, TraceContextExt, TracerProvider};
use opentelemetry::{Context, Value};
use opentelemetry_otlp::{ExporterBuildError, SpanExporter, WithExportConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use tracing::Span;
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::filter::{FilterExt, filter_fn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::{SubscriberInitExt, TryInitError};
use tracing_subscriber::{EnvFilter, Layer, fmt};
use url::Url;

use crate::config;
use loki::Loki;

const SERVICE: &str = "murdock";
/// What goes to Loki. The HTTP and TLS libraries must stay out: they can write a line about each push,
/// and that line would cause the next push.
const LOGGED: [&str; 3] = [SERVICE, "async_nats", "opentelemetry"];
const STOP_LIMIT: Duration = Duration::from_secs(3);
const TRACEPARENT: &str = "traceparent";

#[derive(Debug, thiserror::Error)]
pub enum TelemetryError {
    #[error("the exporter of the traces could not be made")]
    Traces(#[from] ExporterBuildError),
    #[error("the HTTP client of the logs could not be made")]
    Logs(#[from] reqwest::Error),
    #[error("the thread of the logs could not start")]
    Thread(#[from] std::io::Error),
    #[error(transparent)]
    Subscriber(#[from] TryInitError),
}

/// What sends the traces and the logs away.
pub struct Telemetry {
    traces: SdkTracerProvider,
    logs: Loki,
}

impl Telemetry {
    /// Writes the log to stderr, and with `settings` sends it to Loki and the traces to an OTLP
    /// receiver. It makes blocking HTTP clients, so no async code can call it.
    ///
    /// # Errors
    /// When a client cannot be made or the process has a log already.
    pub fn start(settings: Option<&config::Telemetry>) -> Result<Option<Self>, TelemetryError> {
        let stderr = fmt::layer()
            .with_ansi(false)
            .with_writer(std::io::stderr)
            .with_filter(level().and(filter_fn(|metadata| !metadata.is_span())));
        let registry = tracing_subscriber::registry().with(stderr);
        let Some(config::Telemetry { otlp, loki }) = settings else {
            registry.try_init()?;
            return Ok(None);
        };
        let exporter = SpanExporter::builder()
            .with_http()
            .with_endpoint(under(otlp, "v1/traces"))
            .build()?;
        let resource = Resource::builder().with_service_name(SERVICE).build();
        let traces = SdkTracerProvider::builder()
            .with_batch_exporter(exporter)
            .with_resource(resource)
            .build();
        let spans = tracing_opentelemetry::layer()
            .with_tracer(traces.tracer(SERVICE))
            .with_location(false)
            .with_threads(false)
            .with_target(false)
            .with_tracked_inactivity(false)
            .with_filter(filter_fn(|metadata| {
                metadata.is_span() && metadata.target().starts_with(SERVICE)
            }));
        let logs = Loki::start(under(loki, "loki/api/v1/push"))?;
        let lines = logs.layer().with_filter(level().and(filter_fn(|metadata| {
            !metadata.is_span()
                && LOGGED
                    .iter()
                    .any(|name| metadata.target().starts_with(name))
        })));
        registry.with(spans).with(lines).try_init()?;
        Ok(Some(Self { traces, logs }))
    }

    /// Sends what is left. A receiver that is away holds this up only for a few seconds.
    pub fn stop(self) {
        let Self { traces, logs } = self;
        if let Err(error) = traces.shutdown_with_timeout(STOP_LIMIT) {
            tracing::warn!(%error, "the last traces were not sent");
        }
        logs.stop(STOP_LIMIT);
    }
}

fn level() -> EnvFilter {
    EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"))
}

fn under(base: &Url, path: &str) -> String {
    format!("{}/{path}", base.as_str().trim_end_matches('/'))
}

/// The W3C form of the trace that `span` belongs to.
#[must_use]
pub fn traceparent(span: &Span) -> Option<String> {
    let mut headers = HashMap::new();
    TraceContextPropagator::new().inject_context(&span.context(), &mut headers);
    headers.remove(TRACEPARENT)
}

/// Puts a new span into the trace of `traceparent`. Without a valid one it starts its own.
pub fn follow(span: &Span, traceparent: Option<&str>) {
    let Some(traceparent) = traceparent else {
        return;
    };
    let headers = HashMap::from([(TRACEPARENT.to_string(), traceparent.to_string())]);
    let parent = TraceContextPropagator::new().extract_with_context(&Context::new(), &headers);
    if parent.span().span_context().is_valid() {
        // It fails when no traces are sent, and then the parent is not needed.
        let _ = span.set_parent(parent);
    }
}

pub fn set(span: &Span, key: &'static str, value: impl Into<Value>) {
    span.set_attribute(key, value);
}

pub fn fail(span: &Span, problem: &str) {
    span.set_status(Status::error(problem.to_string()));
}
