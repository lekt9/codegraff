use std::path::PathBuf;

use tracing::debug;
use tracing_appender::non_blocking::{self, WorkerGuard};
use tracing_subscriber::prelude::*;
use tracing_subscriber::{self, Layer, filter};

pub fn init_tracing(log_path: PathBuf) -> anyhow::Result<Guard> {
    debug!(path = %log_path.display(), "Initializing logging system in JSON format");

    let (writer, guard, level) = prepare_writer(log_path);

    // Create a filter that only allows logs from forge_ modules
    let filter = filter::filter_fn(|metadata| metadata.target().starts_with("forge_"));

    let fmt_layer = tracing_subscriber::fmt::layer()
        .json()
        .with_timer(tracing_subscriber::fmt::time::uptime())
        .with_thread_ids(false)
        .with_target(false)
        .with_file(true)
        .with_line_number(true)
        .with_writer(writer)
        .with_filter(filter);

    // Opt-in OTLP export (enabled via OTEL_EXPORTER_OTLP_ENDPOINT). `otel_layer`
    // is a no-op `None` when telemetry is disabled.
    let otel = crate::otel::try_init();
    let otel_layer = otel.as_ref().map(|p| crate::otel::tracing_layer(p));

    tracing_subscriber::registry()
        .with(
            // Honor FORGE_LOG first (graff's documented var), then fall back
            // to RUST_LOG so anyone with Rust muscle memory just works.
            tracing_subscriber::EnvFilter::try_from_env("FORGE_LOG")
                .or_else(|_| tracing_subscriber::EnvFilter::try_from_env("RUST_LOG"))
                .unwrap_or(level),
        )
        .with(fmt_layer)
        .with(otel_layer)
        .init();

    Ok(Guard { _worker: guard, otel })
}

fn prepare_writer(
    log_path: PathBuf,
) -> (
    non_blocking::NonBlocking,
    WorkerGuard,
    tracing_subscriber::EnvFilter,
) {
    // EnvFilter directives are matched as module path *segments* (so `forge`
    // would only match `forge` and `forge::*`, not `forge_infra::*`). Set a
    // universal default level here and let `fmt_layer`'s `filter_fn` below
    // narrow output to `forge_*` crates — otherwise debug events from
    // `forge_infra`, `forge_domain`, `forge_main`, etc. are silently dropped
    // unless the user sets `FORGE_LOG`/`RUST_LOG` explicitly.
    let append = tracing_appender::rolling::daily(log_path, "forge.log");
    let (non_blocking, guard) = tracing_appender::non_blocking(append);
    (
        non_blocking,
        guard,
        tracing_subscriber::EnvFilter::new("debug"),
    )
}

pub struct Guard {
    #[allow(dead_code)]
    _worker: WorkerGuard,
    otel: Option<crate::otel::OtelProviders>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(otel) = &self.otel {
            otel.shutdown();
        }
    }
}
