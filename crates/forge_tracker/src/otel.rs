//! Opt-in OpenTelemetry (OTLP) pipeline for GenAI / API-response telemetry.
//!
//! Disabled unless the standard `OTEL_EXPORTER_OTLP_ENDPOINT` env var is set
//! (and `OTEL_SDK_DISABLED` is not `"true"`). When enabled it exports, per model
//! response: a `gen_ai.chat` span (bridged from `tracing`) and GenAI
//! semantic-convention metrics — token usage, operation duration, and cost —
//! over OTLP/HTTP. Endpoint/headers come from the standard `OTEL_EXPORTER_OTLP_*`
//! environment variables. Zero overhead when disabled.

use std::sync::OnceLock;
use std::time::Duration;

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Histogram, MeterProvider as _};
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_otlp::{Protocol, WithExportConfig as _};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::trace::{SdkTracer, SdkTracerProvider};

const SERVICE_NAME: &str = "graff";

struct Instruments {
    token_usage: Histogram<u64>,
    operation_duration: Histogram<f64>,
    cost: Counter<f64>,
}

static INSTRUMENTS: OnceLock<Instruments> = OnceLock::new();

/// Live OTel providers. Held by the tracing [`crate::Guard`] so pending
/// telemetry is flushed on shutdown.
pub struct OtelProviders {
    tracer: SdkTracerProvider,
    meter: SdkMeterProvider,
}

impl OtelProviders {
    /// Flush and shut down the exporters. Best-effort.
    pub fn shutdown(&self) {
        let _ = self.tracer.shutdown();
        let _ = self.meter.shutdown();
    }

    /// The tracer used to bridge `tracing` spans into OTel.
    pub fn tracer(&self) -> SdkTracer {
        self.tracer.tracer(SERVICE_NAME)
    }
}

fn resource() -> Resource {
    Resource::builder().with_service_name(SERVICE_NAME).build()
}

/// Initialise OTLP exporters if telemetry is enabled via the environment.
/// Returns `None` (and incurs no overhead) when `OTEL_EXPORTER_OTLP_ENDPOINT`
/// is unset or `OTEL_SDK_DISABLED=true`.
pub fn try_init() -> Option<OtelProviders> {
    if std::env::var_os("OTEL_EXPORTER_OTLP_ENDPOINT").is_none() {
        return None;
    }
    if std::env::var("OTEL_SDK_DISABLED").is_ok_and(|v| v == "true") {
        return None;
    }

    let span_exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_protocol(Protocol::HttpBinary)
        .with_timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| tracing::warn!(error = %e, "otel: span exporter init failed"))
        .ok()?;
    let tracer = SdkTracerProvider::builder()
        .with_resource(resource())
        .with_batch_exporter(span_exporter)
        .build();

    let metric_exporter = opentelemetry_otlp::MetricExporter::builder()
        .with_http()
        .with_protocol(Protocol::HttpBinary)
        .with_timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| tracing::warn!(error = %e, "otel: metric exporter init failed"))
        .ok()?;
    let meter = SdkMeterProvider::builder()
        .with_resource(resource())
        .with_periodic_exporter(metric_exporter)
        .build();

    let m = meter.meter(SERVICE_NAME);
    let _ = INSTRUMENTS.set(Instruments {
        token_usage: m
            .u64_histogram("gen_ai.client.token.usage")
            .with_description("Number of tokens used per GenAI request")
            .with_unit("token")
            .build(),
        operation_duration: m
            .f64_histogram("gen_ai.client.operation.duration")
            .with_description("Duration of GenAI operations")
            .with_unit("s")
            .build(),
        cost: m
            .f64_counter("gen_ai.client.cost")
            .with_description("Estimated cost of GenAI requests")
            .with_unit("USD")
            .build(),
    });

    tracing::info!("otel: OTLP telemetry enabled");
    Some(OtelProviders { tracer, meter })
}

/// Build the `tracing` layer that exports spans through the given providers.
/// Generic over the subscriber so the caller adds it to its registry.
pub fn tracing_layer<S>(
    providers: &OtelProviders,
) -> tracing_opentelemetry::OpenTelemetryLayer<S, SdkTracer>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    tracing_opentelemetry::layer().with_tracer(providers.tracer())
}

/// Record GenAI metrics for one completed model response. No-op unless OTel is
/// enabled. Token usage is split by `gen_ai.token.type` (input/output), keyed by
/// `gen_ai.request.model`.
pub fn record_chat_response(
    model: &str,
    input_tokens: u64,
    output_tokens: u64,
    cost: Option<f64>,
    duration: Duration,
) {
    let Some(inst) = INSTRUMENTS.get() else {
        return;
    };
    let model_attr = KeyValue::new("gen_ai.request.model", model.to_string());
    inst.token_usage.record(
        input_tokens,
        &[model_attr.clone(), KeyValue::new("gen_ai.token.type", "input")],
    );
    inst.token_usage.record(
        output_tokens,
        &[model_attr.clone(), KeyValue::new("gen_ai.token.type", "output")],
    );
    inst.operation_duration
        .record(duration.as_secs_f64(), std::slice::from_ref(&model_attr));
    if let Some(cost) = cost {
        inst.cost.add(cost, std::slice::from_ref(&model_attr));
    }
}


/// Process-wide telemetry guard for embedders (e.g. the Node SDK). Holds the
/// OTel providers so pending spans/metrics are flushed when it is dropped.
pub struct TelemetryGuard {
    providers: Option<OtelProviders>,
}

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        if let Some(providers) = &self.providers {
            providers.shutdown();
        }
    }
}

static SDK_TELEMETRY_INIT: OnceLock<()> = OnceLock::new();

/// Initialise OTLP telemetry once per process for embedders that do not go
/// through [`crate::init_tracing`] (e.g. the TypeScript / N-API SDK).
///
/// Opt-in via `OTEL_EXPORTER_OTLP_ENDPOINT` (same switch as the CLI). Sets up
/// the GenAI metric instruments and registers a tracing subscriber carrying the
/// OTel span layer. Subscriber registration is non-panicking: if the host
/// process already installed a global subscriber, spans will not attach but
/// metrics (recorded via [`record_chat_response`]) still flow. Returns a guard
/// whose drop flushes pending telemetry; only the first caller per process
/// performs setup.
pub fn init_telemetry_once() -> TelemetryGuard {
    if SDK_TELEMETRY_INIT.set(()).is_err() {
        return TelemetryGuard { providers: None };
    }
    let Some(providers) = try_init() else {
        return TelemetryGuard { providers: None };
    };
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;
    let _ = tracing_subscriber::registry()
        .with(tracing_subscriber::filter::LevelFilter::INFO)
        .with(tracing_layer(&providers))
        .try_init();
    TelemetryGuard {
        providers: Some(providers),
    }
}
