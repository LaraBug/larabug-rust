//! The tracer provider the SDK gives the framework.
//!
//! Laravel Rust takes one tracer provider. Without the SDK it builds one
//! itself when `OTEL_EXPORTER_OTLP_ENDPOINT` is set, to export the
//! application's traces to a tool of its own. The SDK's provider replaces
//! that one, so when the application has an endpoint, the SDK's provider
//! exports to it too, the way the framework would have: same endpoint, same
//! headers, same service name and resource. The application's traces keep
//! going where they went.
//!
//! One difference. The SDK needs every span to fold, so its provider keeps
//! every trace, and the application's sampler (`OTEL_TRACES_SAMPLER`) is
//! applied to what goes to the application's endpoint instead: a ratio keeps
//! the same share of traces, by trace id, as OpenTelemetry's own ratio
//! sampler. A parent based sampler is applied as its ratio, since a span that
//! ended no longer says whether its remote parent was sampled.

use std::collections::HashMap;
use std::time::Duration;

use laravel::config::Config;
use laravel::config::opentelemetry::Sampler;
use opentelemetry::{Context, KeyValue};
use opentelemetry_otlp::{WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::resource::TelemetryResourceDetector;
use opentelemetry_sdk::trace::{
    BatchSpanProcessor, SdkTracerProvider, Span, SpanData, SpanProcessor,
};

use super::spans::FoldingProcessor;

/// The provider: every trace kept, the SDK's processor on it, and the
/// application's own exporter when it has one.
pub(crate) fn provider(processor: FoldingProcessor, config: &Config) -> SdkTracerProvider {
    let mut builder = SdkTracerProvider::builder()
        .with_sampler(opentelemetry_sdk::trace::Sampler::AlwaysOn)
        .with_resource(service_resource(config))
        .with_span_processor(processor);

    if let Some(exporter) = applications_exporter(config) {
        builder = builder.with_span_processor(exporter);
    }

    builder.build()
}

/// The application's own OTLP exporter, as the framework would build it, or
/// `None` without an endpoint, or when it cannot be built (which the
/// framework would have refused to start for; the SDK only notes it).
fn applications_exporter(config: &Config) -> Option<Sampled> {
    let otel = &config.opentelemetry;
    let endpoint = otel.endpoint.as_ref()?;

    let ratio = match otel.sampler {
        Sampler::AlwaysOn | Sampler::ParentBasedAlwaysOn => 1.0,
        Sampler::AlwaysOff | Sampler::ParentBasedAlwaysOff => return None,
        Sampler::TraceIdRatio(ratio) | Sampler::ParentBasedTraceIdRatio(ratio) => ratio,
        #[allow(unreachable_patterns)]
        _ => 1.0,
    };

    // The config holds decoded values, and `with_headers` decodes them
    // again, so a `%` stays literal only when it is encoded. The framework's
    // own rule.
    let headers: HashMap<String, String> = otel
        .headers
        .iter()
        .map(|(name, value)| (name.clone(), value.replace('%', "%25")))
        .collect();

    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_endpoint(endpoint)
        .with_headers(headers)
        .build();

    match exporter {
        Ok(exporter) => Some(Sampled {
            ratio,
            inner: BatchSpanProcessor::builder(exporter).build(),
        }),
        Err(error) => {
            crate::debug!(
                "LaraBug could not keep exporting to OTEL_EXPORTER_OTLP_ENDPOINT: {error}"
            );
            None
        }
    }
}

/// The service's resource, from the config alone, as the framework builds it.
fn service_resource(config: &Config) -> Resource {
    let otel = &config.opentelemetry;
    let service_name = otel
        .service_name
        .as_ref()
        .or_else(|| {
            otel.resource_attributes
                .get("service.name")
                .filter(|name| !name.is_empty())
        })
        .unwrap_or(&config.app.name)
        .clone();
    let attributes = otel
        .resource_attributes
        .iter()
        .map(|(key, value)| KeyValue::new(key.clone(), value.clone()));

    Resource::builder_empty()
        .with_detector(Box::new(TelemetryResourceDetector))
        .with_attributes(attributes)
        .with_service_name(service_name)
        .build()
}

/// The application's exporter, given only the share of traces its sampler
/// keeps.
#[derive(Debug)]
struct Sampled {
    ratio: f64,
    inner: BatchSpanProcessor,
}

impl SpanProcessor for Sampled {
    fn on_start(&self, span: &mut Span, context: &Context) {
        self.inner.on_start(span, context);
    }

    fn on_end(&self, span: SpanData) {
        if keeps(self.ratio, span.span_context.trace_id()) {
            self.inner.on_end(span);
        }
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}

/// OpenTelemetry's `TraceIdRatioBased` decision: the trace id's low 63 bits
/// against the ratio's share of them.
fn keeps(ratio: f64, trace: opentelemetry::trace::TraceId) -> bool {
    if ratio >= 1.0 {
        return true;
    }
    if ratio <= 0.0 {
        return false;
    }

    let bound = (ratio * (1_u64 << 63) as f64) as u64;
    let bytes = trace.to_bytes();
    let mut low = [0_u8; 8];
    low.copy_from_slice(&bytes[8..]);

    (u64::from_be_bytes(low) >> 1) < bound
}

#[cfg(test)]
mod tests {
    use opentelemetry::trace::TraceId;

    use super::*;

    #[test]
    fn keeps_a_share_of_traces_by_their_id() {
        let low = TraceId::from_bytes([0; 16]);
        let high = TraceId::from_bytes([0xff; 16]);

        assert!(keeps(1.0, high));
        assert!(!keeps(0.0, low));
        assert!(keeps(0.5, low));
        assert!(!keeps(0.5, high));
    }
}
