//! Telemetry from Laravel Rust's own spans: each request, with the queries,
//! cache calls and outgoing requests it made, sent to LaraBug as the
//! `requests_batch` the PHP SDK sends.
//!
//! Nothing here instruments anything. The framework already opens a `tracing`
//! span for every request, query, cache call and outgoing request (the same
//! spans it exports to OpenTelemetry), and this layer listens to them: it
//! keeps a request's children while the request runs, and when the request's
//! span closes it turns the lot into one record. Records go into a bounded
//! queue and a thread of the SDK's own posts them in batches, so the
//! application never waits on LaraBug, and a full queue drops records rather
//! than growing.
//!
//! The span names and fields this reads are the ones `laravel-rust` 0.1.4
//! documents for OpenTelemetry (`laravel::config::opentelemetry`), plus the
//! plain `method`, `path` and `route` fields its log lines show.
//!
//! This is the spike's version: requests and their children only. Jobs,
//! commands, scheduled tasks and logs follow the same pattern.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing_subscriber::layer::{Context as LayerContext, Layer};
use tracing_subscriber::registry::LookupSpan;

/// A request's record: the request span's fields, and what its children
/// added while it ran. Kept in the request span's extensions.
#[derive(Debug)]
struct RequestRecord {
    started: Instant,
    started_at: SystemTime,
    trace_id: String,
    fields: Fields,
    queries: Vec<Value>,
    query_count: u64,
    cache: Vec<Value>,
    cache_hits: u64,
    cache_misses: u64,
    outgoing: Vec<Value>,
    outgoing_count: u64,
    mail_sent: u64,
}

/// What a child span is, and the request it belongs to. Kept in the child
/// span's extensions.
#[derive(Debug)]
struct Child {
    kind: ChildKind,
    request: Arc<Mutex<RequestRecord>>,
    started: Instant,
    fields: Fields,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChildKind {
    Query,
    Cache,
    Outgoing,
    MailSend,
}

/// A request keeps at most this many of each child, like the PHP SDK. The
/// counters on the request keep the true numbers.
const MOST_QUERIES: usize = 100;
const MOST_CACHE_EVENTS: usize = 100;
const MOST_OUTGOING: usize = 50;

/// The trace id of a span the SDK tracks, shared with the error reporter so
/// an error and the request it happened in carry the same one.
#[derive(Debug, Clone)]
pub(crate) struct TraceId(pub String);

/// A new trace id: 32 hex characters, the W3C shape. Unique rather than
/// secret, so it is the process's random hasher seed over a counter and the
/// clock, without a dependency for randomness.
pub(crate) fn new_trace_id() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    static SEED: OnceLock<RandomState> = OnceLock::new();
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let seed = SEED.get_or_init(RandomState::new);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();

    let mut high = seed.build_hasher();
    high.write_u64(count);
    high.write_u128(nanos);
    let mut low = seed.build_hasher();
    low.write_u64(high.finish());
    low.write_u64(count.rotate_left(17));

    format!("{:016x}{:016x}", high.finish(), low.finish())
}

/// The fields the layer reads, by name. Values are kept as JSON so numbers
/// stay numbers.
#[derive(Debug, Default)]
struct Fields(Map<String, Value>);

impl Fields {
    fn text(&self, name: &str) -> Option<&str> {
        self.0.get(name).and_then(Value::as_str)
    }

    fn number(&self, name: &str) -> Option<i64> {
        match self.0.get(name)? {
            Value::Number(number) => number.as_i64(),
            Value::String(text) => text.parse().ok(),
            _ => None,
        }
    }

    fn flag(&self, name: &str) -> Option<bool> {
        match self.0.get(name)? {
            Value::Bool(flag) => Some(*flag),
            Value::String(text) => text.parse().ok(),
            _ => None,
        }
    }

    fn failed(&self) -> bool {
        self.text("otel.status_code") == Some("error")
    }
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_string(), value.into());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.0.insert(field.name().to_string(), value.into());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.insert(field.name().to_string(), value.into());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.0.insert(field.name().to_string(), value.into());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        // The framework records most text fields with `%`, which arrive here
        // as their `Display`, unquoted.
        self.0
            .insert(field.name().to_string(), format!("{value:?}").into());
    }
}

/// The `tracing` layer that turns the framework's spans into records.
pub(crate) struct TelemetryLayer {
    sender: SyncSender<Value>,
    dropped: Arc<AtomicU64>,
}

impl TelemetryLayer {
    fn child_kind(metadata: &tracing::Metadata<'_>, fields: &Fields) -> Option<ChildKind> {
        match (metadata.target(), metadata.name()) {
            ("laravel::db", "db_query") => Some(ChildKind::Query),
            ("laravel::cache", "cache") => Some(ChildKind::Cache),
            ("laravel::http::client", "http_client") => Some(ChildKind::Outgoing),
            ("laravel::mail", "mail") if fields.text("otel.name") == Some("mail.send") => {
                Some(ChildKind::MailSend)
            }
            _ => None,
        }
    }

    fn queue(&self, record: Value) {
        if self.sender.try_send(record).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl<S> Layer<S> for TelemetryLayer
where
    S: tracing::Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_new_span(&self, attributes: &Attributes<'_>, id: &Id, context: LayerContext<'_, S>) {
        let metadata = attributes.metadata();
        let Some(span) = context.span(id) else {
            return;
        };

        if metadata.target() == "laravel::request" && metadata.name() == "request" {
            let mut fields = Fields::default();
            attributes.record(&mut fields);

            let trace_id = span
                .extensions()
                .get::<TraceId>()
                .map_or_else(new_trace_id, |trace| trace.0.clone());

            span.extensions_mut()
                .insert(Arc::new(Mutex::new(RequestRecord {
                    started: Instant::now(),
                    started_at: SystemTime::now(),
                    trace_id,
                    fields,
                    queries: Vec::new(),
                    query_count: 0,
                    cache: Vec::new(),
                    cache_hits: 0,
                    cache_misses: 0,
                    outgoing: Vec::new(),
                    outgoing_count: 0,
                    mail_sent: 0,
                })));
            return;
        }

        // Only the work of a request is kept. A query outside one, in a job
        // or a command, is for the streams this spike does not cover.
        let mut fields = Fields::default();
        attributes.record(&mut fields);
        let Some(kind) = Self::child_kind(metadata, &fields) else {
            return;
        };

        let request = span.scope().skip(1).find_map(|ancestor| {
            let extensions = ancestor.extensions();
            extensions
                .get::<Arc<Mutex<RequestRecord>>>()
                .cloned()
                .or_else(|| {
                    extensions
                        .get::<Child>()
                        .map(|child| Arc::clone(&child.request))
                })
        });

        if let Some(request) = request {
            span.extensions_mut().insert(Child {
                kind,
                request,
                started: Instant::now(),
                fields,
            });
        }
    }

    /// The framework records a request's route and status, a query's text,
    /// and a cache read's hit after the span opened.
    fn on_record(&self, id: &Id, values: &Record<'_>, context: LayerContext<'_, S>) {
        let Some(span) = context.span(id) else {
            return;
        };
        let mut extensions = span.extensions_mut();

        if let Some(child) = extensions.get_mut::<Child>() {
            values.record(&mut child.fields);
        } else if let Some(request) = extensions.get_mut::<Arc<Mutex<RequestRecord>>>()
            && let Ok(mut request) = request.lock()
        {
            values.record(&mut request.fields);
        }
    }

    fn on_close(&self, id: Id, context: LayerContext<'_, S>) {
        let Some(span) = context.span(&id) else {
            return;
        };
        let mut extensions = span.extensions_mut();

        if let Some(child) = extensions.remove::<Child>() {
            let duration_ms = child.started.elapsed().as_secs_f64() * 1000.0;
            if let Ok(mut request) = child.request.lock() {
                let start_ms = child
                    .started
                    .saturating_duration_since(request.started)
                    .as_secs_f64()
                    * 1000.0;
                add_child(&mut request, &child, start_ms, duration_ms);
            }
            return;
        }

        if let Some(request) = extensions.remove::<Arc<Mutex<RequestRecord>>>()
            && let Ok(request) = request.lock()
        {
            self.queue(request_record(&request));
        }
    }
}

fn add_child(request: &mut RequestRecord, child: &Child, start_ms: f64, duration_ms: f64) {
    let fields = &child.fields;

    match child.kind {
        ChildKind::Query => {
            request.query_count += 1;
            if request.queries.len() >= MOST_QUERIES {
                return;
            }
            // The framework leaves the text out when it cannot parse the SQL,
            // so the operation and table are what is left to tell it by.
            let sql = fields
                .text("db.query.text")
                .or_else(|| fields.text("otel.name"))
                .unwrap_or_default();
            let sql = normalise_sql(sql);
            // Laravel Rust's span names the database system, not the
            // connection, so the system stands in for the connection.
            let connection = fields.text("db.system.name").unwrap_or_default();
            request.queries.push(json!({
                "sql": sql,
                "hash": sql_hash(connection, &sql),
                "connection": connection,
                "duration_ms": round(duration_ms),
                "start_ms": round(start_ms),
            }));
        }
        ChildKind::Cache => {
            let op = match fields.text("otel.name") {
                Some("cache.get") => match fields.flag("cache.hit") {
                    Some(true) => "hit",
                    Some(false) => "miss",
                    None => return,
                },
                Some("cache.put" | "cache.increment") => "write",
                Some("cache.remove" | "cache.flush") => "forget",
                _ => return,
            };
            match op {
                "hit" => request.cache_hits += 1,
                "miss" => request.cache_misses += 1,
                _ => {}
            }
            if request.cache.len() >= MOST_CACHE_EVENTS {
                return;
            }
            request.cache.push(json!({
                "op": op,
                // The server templates the key again and caps the number of
                // prefixes per project, as it does for the PHP SDK.
                "key_prefix": fields.text("cache.key").unwrap_or_default(),
                "store": fields.text("cache.store").unwrap_or_default(),
                "ttl": 0,
                "start_ms": round(start_ms),
            }));
        }
        ChildKind::Outgoing => {
            request.outgoing_count += 1;
            if request.outgoing.len() >= MOST_OUTGOING {
                return;
            }
            let status = fields.number("http.response.status_code").unwrap_or(0);
            request.outgoing.push(json!({
                "method": fields.text("http.request.method").or_else(|| fields.text("method")).unwrap_or_default(),
                "host": fields.text("server.address").unwrap_or_default(),
                // Without credentials and with every query value replaced,
                // as the framework exports it.
                "url": fields.text("url.full").unwrap_or_default(),
                "status_code": status,
                "duration_ms": round(duration_ms),
                "start_ms": round(start_ms),
                "failed": fields.failed() && status == 0,
                "error": "",
            }));
        }
        ChildKind::MailSend => request.mail_sent += 1,
    }
}

/// One request as the `requests_batch` record the PHP SDK sends.
fn request_record(request: &RequestRecord) -> Value {
    let fields = &request.fields;
    let duration_ms = request.started.elapsed().as_secs_f64() * 1000.0;
    let status = fields.number("http.response.status_code").unwrap_or(0);

    // The PHP SDK sends Laravel's route URI, which has no leading slash.
    let route = fields
        .text("http.route")
        .or_else(|| fields.text("route"))
        .map(|route| match route.trim_start_matches('/') {
            "" => "/".to_string(),
            route => route.to_string(),
        })
        .unwrap_or_default();

    json!({
        "timestamp": rfc3339(request.started_at),
        "method": fields.text("http.request.method").or_else(|| fields.text("method")).unwrap_or("GET"),
        "route_path": route,
        "path": fields.text("url.path").or_else(|| fields.text("path")).unwrap_or_default(),
        "status_code": status,
        "duration_ms": round(duration_ms),
        "queries": request.query_count,
        "cache_hits": request.cache_hits,
        "cache_misses": request.cache_misses,
        "outgoing_requests": request.outgoing_count,
        "mail_sent": request.mail_sent,
        "sample_rate": 1.0,
        "trace_id": request.trace_id,
        "sql": request.queries,
        "cache": request.cache,
        "outgoing": request.outgoing,
    })
}

fn round(milliseconds: f64) -> f64 {
    (milliseconds * 1000.0).round() / 1000.0
}

/// The statement in the shape it shares with every other run of itself, the
/// PHP SDK's `QueryNormaliser`: an `IN` list and a multi-row `VALUES` collapse,
/// and whitespace is folded. Laravel Rust has already replaced every literal
/// with `?`. The patterns are linear time, as everything in `regex` is.
fn normalise_sql(sql: &str) -> String {
    use regex::Regex;

    static IN_LIST: OnceLock<Regex> = OnceLock::new();
    static VALUES: OnceLock<Regex> = OnceLock::new();
    static WHITESPACE: OnceLock<Regex> = OnceLock::new();

    let in_list = IN_LIST.get_or_init(|| {
        Regex::new(r#"(?i)\bin\s*\([\d?\s,'"$]+\)"#).expect("the pattern is valid")
    });
    let values = VALUES.get_or_init(|| {
        Regex::new(r"(?i)\bvalues\s*(\([^()]*\)\s*,\s*)+\([^()]*\)").expect("the pattern is valid")
    });
    let whitespace = WHITESPACE.get_or_init(|| Regex::new(r"\s+").expect("the pattern is valid"));

    let sql = in_list.replace_all(sql, "in (...?)");
    let sql = values.replace_all(&sql, "values (...?)");

    whitespace.replace_all(sql.trim(), " ").into_owned()
}

/// The hash the server groups a statement by: the PHP SDK's
/// `md5(connection.','.normalised_sql)`.
fn sql_hash(connection: &str, normalised_sql: &str) -> String {
    use md5::{Digest, Md5};

    let mut hasher = Md5::new();
    hasher.update(connection.as_bytes());
    hasher.update(b",");
    hasher.update(normalised_sql.as_bytes());

    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A time as RFC 3339 in UTC, with milliseconds.
fn rfc3339(time: SystemTime) -> String {
    let since_epoch = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = since_epoch.as_secs();
    let days = i64::try_from(seconds / 86_400).unwrap_or_default();
    let of_day = seconds % 86_400;

    // Howard Hinnant's days-to-civil.
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let of_era = shifted.rem_euclid(146_097);
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let day_of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);

    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        of_day / 3600,
        of_day % 3600 / 60,
        of_day % 60,
        since_epoch.subsec_millis()
    )
}

/// Where and how batches are posted.
#[derive(Debug, Clone)]
pub(crate) struct BatchSettings {
    pub url: String,
    pub login_key: String,
    pub project_key: String,
    pub environment: String,
    pub release: Option<String>,
    pub host: String,
    /// The most records one post carries.
    pub batch_size: usize,
    /// How long a record waits for a batch to fill.
    pub interval: Duration,
    /// How many records may wait in memory; more are dropped.
    pub queue_size: usize,
}

/// Counters the tests and the measurements read.
#[derive(Debug, Default)]
pub(crate) struct BatchCounters {
    pub posted_batches: AtomicU64,
    pub posted_records: AtomicU64,
    pub posted_bytes: AtomicU64,
    pub failed_batches: AtomicU64,
}

static COUNTERS: OnceLock<Arc<BatchCounters>> = OnceLock::new();

/// The counters of the running batcher, if telemetry is on.
#[allow(dead_code)]
pub(crate) fn counters() -> Option<Arc<BatchCounters>> {
    COUNTERS.get().cloned()
}

/// Starts the batching thread and returns the layer that feeds it.
pub(crate) fn start(settings: BatchSettings) -> TelemetryLayer {
    let (sender, receiver) = mpsc::sync_channel(settings.queue_size.max(1));
    let counters = Arc::clone(COUNTERS.get_or_init(Arc::default));

    let started = std::thread::Builder::new()
        .name("larabug-telemetry".to_string())
        .spawn(move || Batcher::new(settings, counters).run(receiver));

    if let Err(error) = started {
        crate::debug!("LaraBug could not start its telemetry thread: {error}");
    }

    TelemetryLayer {
        sender,
        dropped: Arc::new(AtomicU64::new(0)),
    }
}

struct Batcher {
    agent: ureq::Agent,
    settings: BatchSettings,
    counters: Arc<BatchCounters>,
    paused_until: Option<Instant>,
}

impl Batcher {
    fn new(settings: BatchSettings, counters: Arc<BatchCounters>) -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(10)))
            .http_status_as_error(false)
            .max_redirects(0)
            .user_agent(format!("larabug-rust/{}", env!("CARGO_PKG_VERSION")));

        #[cfg(feature = "platform-certs")]
        let config = config.tls_config(
            ureq::tls::TlsConfig::builder()
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        );

        Self {
            agent: config.build().into(),
            settings,
            counters,
            paused_until: None,
        }
    }

    fn run(mut self, receiver: Receiver<Value>) {
        let mut batch = Vec::with_capacity(self.settings.batch_size);
        let mut deadline = Instant::now() + self.settings.interval;

        loop {
            let wait = deadline.saturating_duration_since(Instant::now());
            match receiver.recv_timeout(wait) {
                Ok(record) => {
                    batch.push(record);
                    if batch.len() < self.settings.batch_size {
                        continue;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    self.post(std::mem::take(&mut batch));
                    return;
                }
            }

            self.post(std::mem::take(&mut batch));
            deadline = Instant::now() + self.settings.interval;
        }
    }

    fn post(&mut self, records: Vec<Value>) {
        if records.is_empty() {
            return;
        }
        if self
            .paused_until
            .is_some_and(|until| Instant::now() < until)
        {
            return;
        }

        let count = records.len() as u64;
        let mut records = records;
        for record in &mut records {
            record["environment"] = self.settings.environment.clone().into();
            record["release"] = self.settings.release.clone().into();
            record["host"] = self.settings.host.clone().into();
        }

        let body = json!({
            "type": "requests_batch",
            "project": self.settings.project_key,
            "sample_rates": { "requests": 1.0 },
            "requests": records,
        })
        .to_string();
        let bytes = body.len() as u64;

        let response = self
            .agent
            .post(&self.settings.url)
            .header(
                "Authorization",
                format!("Bearer {}", self.settings.login_key),
            )
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .header(
                "X-LaraBug-Sdk",
                format!("larabug-rust/{}", env!("CARGO_PKG_VERSION")),
            )
            .send(body);

        let Ok(response) = response else {
            self.counters.failed_batches.fetch_add(1, Ordering::Relaxed);
            return;
        };

        let status = response.status().as_u16();
        if (200..300).contains(&status) {
            self.counters.posted_batches.fetch_add(1, Ordering::Relaxed);
            self.counters
                .posted_records
                .fetch_add(count, Ordering::Relaxed);
            self.counters
                .posted_bytes
                .fetch_add(bytes, Ordering::Relaxed);
            return;
        }

        self.counters.failed_batches.fetch_add(1, Ordering::Relaxed);
        crate::debug!("LaraBug refused a telemetry batch with status {status}");

        // Over the plan's allowance or throttled: stop for as long as the
        // server says, and drop what arrives meanwhile.
        if matches!(status, 402 | 429) {
            let seconds = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                .unwrap_or(60)
                .clamp(1, 3600);
            self.paused_until = Some(Instant::now() + Duration::from_secs(seconds));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn normalises_sql_like_the_php_sdk() {
        assert_eq!(
            normalise_sql("SELECT *  FROM users\n WHERE id IN (?, ?, ?)"),
            "SELECT * FROM users WHERE id in (...?)"
        );
        assert_eq!(
            normalise_sql("INSERT INTO t (a, b) VALUES (?, ?), (?, ?)"),
            "INSERT INTO t (a, b) values (...?)"
        );
    }

    #[test]
    fn hashes_a_statement_as_md5_of_the_connection_and_the_sql() {
        // md5("mysql,select 1"), as PHP computes it.
        assert_eq!(
            sql_hash("mysql", "select 1"),
            "6c70948ed55497132a8efc5e7bbe9b36"
        );
    }

    #[test]
    fn formats_times_as_rfc3339() {
        let time = UNIX_EPOCH + Duration::from_millis(1_796_400_000_123);
        assert_eq!(rfc3339(time), "2026-12-04T16:00:00.123Z");
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
    }

    #[test]
    fn trace_ids_are_32_hex_characters_and_differ() {
        let first = new_trace_id();
        let second = new_trace_id();
        assert_eq!(first.len(), 32);
        assert!(first.chars().all(|character| character.is_ascii_hexdigit()));
        assert_ne!(first, second);
    }

    #[test]
    fn turns_a_request_and_its_children_into_one_record() {
        let (sender, receiver) = mpsc::sync_channel(10);
        let layer = TelemetryLayer {
            sender,
            dropped: Arc::new(AtomicU64::new(0)),
        };
        let subscriber = tracing_subscriber::registry().with(layer);

        tracing::subscriber::with_default(subscriber, || {
            let request = tracing::info_span!(
                target: "laravel::request",
                "request",
                method = %"GET",
                path = %"/orders/7",
                route = tracing::field::Empty,
                http.request.method = "GET",
                http.route = tracing::field::Empty,
                http.response.status_code = tracing::field::Empty,
                url.path = %"/orders/7",
            );
            request.record("http.route", "/orders/{order}");
            request.in_scope(|| {
                for _ in 0..3 {
                    let query = tracing::debug_span!(
                        target: "laravel::db",
                        "db_query",
                        otel.name = "sqlite",
                        db.system.name = "sqlite",
                        db.query.text = tracing::field::Empty,
                    );
                    query.record("db.query.text", "SELECT name FROM customers WHERE id = ?");
                    drop(query);
                }
                let cache = tracing::debug_span!(
                    target: "laravel::cache",
                    "cache",
                    otel.name = "cache.get",
                    cache.store = %"memory",
                    cache.key = "orders:7",
                    cache.hit = tracing::field::Empty,
                );
                cache.record("cache.hit", false);
                drop(cache);
            });
            request.record("http.response.status_code", 200_i64);
            drop(request);
        });

        let record = receiver.try_recv().expect("the request was recorded");
        assert_eq!(record["method"], "GET");
        assert_eq!(record["route_path"], "orders/{order}");
        assert_eq!(record["path"], "/orders/7");
        assert_eq!(record["status_code"], 200);
        assert_eq!(record["queries"], 3);
        assert_eq!(record["cache_misses"], 1);
        assert_eq!(record["cache"][0]["op"], "miss");
        assert_eq!(record["trace_id"].as_str().map(str::len), Some(32));

        let queries = record["sql"].as_array().unwrap();
        assert_eq!(queries.len(), 3);
        assert_eq!(queries[0]["hash"], queries[2]["hash"]);
        assert_eq!(queries[0]["connection"], "sqlite");
    }
}
