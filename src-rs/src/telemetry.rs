//! OTLP/gRPC traces and metrics, exported only when `OTEL_EXPORTER_OTLP_ENDPOINT` is set. The SDK reads the
//! endpoint, `OTEL_SERVICE_NAME` and `OTEL_RESOURCE_ATTRIBUTES` itself.

use std::sync::OnceLock;
use std::time::Instant;

use hyper::{Request, StatusCode};
use opentelemetry::metrics::Histogram;
use opentelemetry::propagation::{Extractor, TextMapPropagator};
use opentelemetry::trace::{Span as _, SpanKind, Status, Tracer};
use opentelemetry::{KeyValue, global};
use opentelemetry_otlp::{MetricExporter, SpanExporter};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;

pub struct Providers {
    traces: SdkTracerProvider,
    metrics: SdkMeterProvider,
}

impl Providers {
    /// Flushes what is still batched.
    pub fn shutdown(self) {
        let _ = self.traces.shutdown();
        let _ = self.metrics.shutdown();
    }
}

static ENABLED: OnceLock<Histogram<f64>> = OnceLock::new();

pub fn start() -> Result<Option<Providers>, opentelemetry_otlp::ExporterBuildError> {
    if std::env::var_os("OTEL_EXPORTER_OTLP_ENDPOINT").is_none_or(|v| v.is_empty()) {
        return Ok(None);
    }
    let mut resource = Resource::builder();
    if std::env::var_os("OTEL_SERVICE_NAME").is_none() {
        resource = resource.with_service_name("RuleEngine");
    }
    let resource = resource.build();
    let providers = Providers {
        traces: SdkTracerProvider::builder()
            .with_resource(resource.clone())
            .with_batch_exporter(SpanExporter::builder().with_tonic().build()?)
            .build(),
        metrics: SdkMeterProvider::builder()
            .with_resource(resource)
            .with_periodic_exporter(MetricExporter::builder().with_tonic().build()?)
            .build(),
    };
    global::set_tracer_provider(providers.traces.clone());
    global::set_meter_provider(providers.metrics.clone());
    ENABLED.get_or_init(|| {
        global::meter("RuleEngine")
            .f64_histogram("http.server.request.duration")
            .with_unit("s")
            .with_boundaries(vec![0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0])
            .build()
    });
    Ok(Some(providers))
}

struct Headers<'a>(&'a hyper::HeaderMap);

impl Extractor for Headers<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(|k| k.as_str()).collect()
    }
}

/// The server span of one request; nothing when telemetry is off.
pub struct Span(Option<(global::BoxedSpan, Instant, String)>);

impl Span {
    pub fn start<B>(request: &Request<B>) -> Span {
        if ENABLED.get().is_none() {
            return Span(None);
        }
        let parent = TraceContextPropagator::new().extract(&Headers(request.headers()));
        let method = request.method().as_str().to_string();
        let tracer = global::tracer("RuleEngine");
        let span = tracer
            .span_builder(method.clone())
            .with_kind(SpanKind::Server)
            .with_attributes([
                KeyValue::new("http.request.method", method.clone()),
                KeyValue::new("url.path", request.uri().path().to_string()),
            ])
            .start_with_context(&tracer, &parent);
        Span(Some((span, Instant::now(), method)))
    }

    pub fn end(self, route: &str, status: StatusCode) {
        let (Some((mut span, started, method)), Some(duration)) = (self.0, ENABLED.get()) else {
            return;
        };
        let code = KeyValue::new("http.response.status_code", i64::from(status.as_u16()));
        let route_key = KeyValue::new("http.route", route.to_string());
        if !route.is_empty() {
            span.update_name(format!("{method} {route}"));
        }
        span.set_attributes([code.clone(), route_key.clone()]);
        if status.is_server_error() {
            span.set_status(Status::error(""));
        }
        span.end();
        let method = KeyValue::new("http.request.method", method);
        duration.record(started.elapsed().as_secs_f64(), &[method, route_key, code]);
    }
}

pub fn route_template(pattern: Option<&[&str]>) -> String {
    let mut out = String::from("v2/templates");
    for segment in pattern.unwrap_or_default() {
        out.push('/');
        out.push_str(if *segment == "*" { "{}" } else { segment });
    }
    out
}
