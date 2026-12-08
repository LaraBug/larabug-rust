//! The span processor: the framework's spans, folded into one record per
//! request, job and command.
//!
//! Laravel Rust describes its work as OpenTelemetry spans: a request, the
//! queries, cache calls, outgoing requests and mail inside it, a job attempt,
//! a command. The SDK registers a tracer provider with the framework and this
//! processor on it, so it is handed every span as the span ends, in the
//! OpenTelemetry data model.
//!
//! A span ends before the span it ran inside, so the folding goes upwards.
//! When a query ends, it is filed under its parent's id. When the parent ends
//! and is not a request, a job or a command (a cache call that ran the query,
//! say), whatever was filed under it moves on to its own parent. When a
//! request, job or command ends, what was filed under it is its children, and
//! the lot becomes one record. So a request with twenty queries is one record,
//! as it is for the PHP SDK.
//!
//! This runs on the application's thread, inside the framework's call that
//! ends the span, so it does as little as it can: it reads the few attributes
//! it needs, moves them into small structs, and hands the finished record to
//! the SDK's telemetry thread, which builds the JSON, normalises the SQL and
//! masks the secrets. It never waits for anything but a short lock of its
//! own, and never panics.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use opentelemetry::trace::{Span as _, SpanId, SpanKind, Status};
use opentelemetry::{Context, KeyValue, Value};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{Span, SpanData, SpanProcessor};

use super::records::{
    CacheCall, Children, CommandRun, JobRun, JobStatus, Mail, OutgoingRequest, Query, Record,
    RequestRun, TraceSpot,
};
use super::{JobOutcome, Telemetry, is_ignored_command, is_ignored_path, kept, reported_rate};

/// How many shards the waiting children are kept in. Spans end on every
/// worker thread at once, and each shard has its own lock, so threads rarely
/// wait for each other.
const SHARDS: usize = 32;

/// The most spans that may have children waiting under them, per shard. A
/// span whose parent never ends would otherwise keep its children forever.
const MOST_WAITING_PER_SHARD: usize = 2_000;

/// How long children may wait for their parent to end. A request that
/// streams for longer loses the children it had at the start, which is
/// better than keeping everything for a parent that will never end.
const LONGEST_WAIT: Duration = Duration::from_secs(15 * 60);

/// How often, in ended spans, one shard is swept of children that waited
/// too long.
const SWEEP_EVERY: usize = 4_096;

/// The processor the SDK registers on its tracer provider.
#[derive(Debug)]
pub(crate) struct FoldingProcessor {
    telemetry: Telemetry,
    waiting: Vec<Mutex<HashMap<SpanId, Waiting>>>,
    ended: AtomicUsize,
}

/// The children filed under a span that has not ended yet.
#[derive(Debug)]
struct Waiting {
    children: Children,
    since: Instant,
}

impl FoldingProcessor {
    pub(crate) fn new(telemetry: Telemetry) -> Self {
        Self {
            telemetry,
            waiting: (0..SHARDS).map(|_| Mutex::new(HashMap::new())).collect(),
            ended: AtomicUsize::new(0),
        }
    }

    /// The shard a span's children wait in. Span ids are random, so their
    /// last byte spreads them evenly without hashing.
    fn shard(&self, span: SpanId) -> &Mutex<HashMap<SpanId, Waiting>> {
        let index = usize::from(span.to_bytes()[7]);

        &self.waiting[index % self.waiting.len()]
    }

    /// Takes the children filed under this span, if any.
    fn take_children(&self, span: SpanId) -> Option<Children> {
        self.shard(span)
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&span)
            .map(|waiting| waiting.children)
    }

    /// Files children under their parent, which has not ended yet.
    fn file_under(&self, parent: SpanId, children: Children) {
        let caps = self.telemetry.settings().caps;
        let mut shard = self
            .shard(parent)
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        if let Some(waiting) = shard.get_mut(&parent) {
            waiting.children.merge(children, caps);
            return;
        }

        if shard.len() >= MOST_WAITING_PER_SHARD {
            self.telemetry.note_dropped(1);
            return;
        }

        shard.insert(
            parent,
            Waiting {
                children,
                since: Instant::now(),
            },
        );
    }

    /// Every few thousand spans, forgets the children of one shard that
    /// waited too long for their parent.
    fn sweep_now_and_then(&self) {
        let ended = self.ended.fetch_add(1, Ordering::Relaxed);
        if !ended.is_multiple_of(SWEEP_EVERY) {
            return;
        }

        let index = (ended / SWEEP_EVERY) % self.waiting.len();
        if let Some(shard) = self.waiting.get(index) {
            shard
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|_, waiting| waiting.since.elapsed() < LONGEST_WAIT);
        }
    }

    fn fold(&self, span: SpanData) {
        self.sweep_now_and_then();

        let span_id = span.span_context.span_id();
        let parent = span.parent_span_id;
        // A parent in another process (the browser's, or the request that
        // queued this job) is not one this processor will see end.
        let parent_is_local = parent != SpanId::INVALID && !span.parent_span_is_remote;

        let ended = Ended::read(span);
        let settings = self.telemetry.settings();
        let detail = self.telemetry.keeps_detail(ended.spot.roll);

        match ended.kind {
            Kind::Request => {
                let children = self.take_children(span_id).unwrap_or_default();
                // Taken whatever happens to the request, so they never wait.
                let details = self.telemetry.take_request_details(span_id);
                if settings.requests
                    && let Some(run) = self.request(ended, children, details)
                {
                    self.telemetry.send(Record::Request(Box::new(run)));
                }
            }
            Kind::Job => {
                let children = self.take_children(span_id).unwrap_or_default();
                if settings.jobs
                    && let Some(run) = self.job(ended, children)
                {
                    self.telemetry.send(Record::Job(Box::new(run)));
                }
            }
            Kind::Command => {
                let children = self.take_children(span_id).unwrap_or_default();
                // A command run inside other work (a scheduled task's
                // callback, another command) is part of that work, as the
                // PHP SDK sees it.
                if settings.commands
                    && !parent_is_local
                    && !is_ignored_command(&ended.text("command").unwrap_or_default())
                {
                    self.telemetry
                        .send(Record::Command(Box::new(ended.into_command(children))));
                }
            }
            // Scheduled tasks are recorded from the framework's events, which
            // know the cron expression and the skipped runs. Their children
            // stop here, so they do not count as the `schedule:run` command's.
            Kind::ScheduledTask => {
                let _ = self.take_children(span_id);
            }
            Kind::Child => {
                let mut children = self.take_children(span_id).unwrap_or_default();
                ended.add_to(&mut children, settings.caps, detail);
                if parent_is_local {
                    self.file_under(parent, children);
                }
            }
            Kind::Other => {
                if let Some(children) = self.take_children(span_id)
                    && parent_is_local
                {
                    self.file_under(parent, children);
                }
            }
        }
    }

    /// A request's record, or `None` when it is not sampled. The share set by
    /// `LB_REQUEST_SAMPLE_RATE` is decided by the trace, before the children
    /// were kept. Of the others, a `5xx` is kept at
    /// `LB_REQUEST_EXCEPTION_SAMPLE_RATE`, with its counts but without the
    /// lists of children it did not keep. The PHP SDK decides the same way.
    fn request(
        &self,
        ended: Ended,
        children: Children,
        details: Option<super::RequestDetails>,
    ) -> Option<RequestRun> {
        let settings = self.telemetry.settings();
        let run = ended.into_request(children, details);

        if is_ignored_path(&run.path) {
            return None;
        }

        let head = settings.request_sample_rate;
        let sampled = kept(run.spot.roll, head);
        let failed = run.status >= 500;

        let sample_rate = if sampled {
            reported_rate(head)
        } else if failed
            && kept(
                second_roll(run.spot.span),
                settings.request_exception_sample_rate,
            )
        {
            let head = head.clamp(0.0, 1.0);
            let exception = settings.request_exception_sample_rate.clamp(0.0, 1.0);
            reported_rate(head + (1.0 - head) * exception)
        } else {
            return None;
        };

        Some(RequestRun { sample_rate, ..run })
    }

    /// A job attempt's record, or `None` when it is not sampled. Only a
    /// completed first attempt is sampled; a retry, a release and a failure
    /// are always sent, as by the PHP SDK.
    fn job(&self, ended: Ended, children: Children) -> Option<JobRun> {
        let settings = self.telemetry.settings();
        let id = ended.text("id").unwrap_or_default();
        let attempt = ended
            .number("attempt")
            .and_then(|attempt| u32::try_from(attempt).ok())
            .unwrap_or(1);

        // From the framework's event when it came, else from the span alone,
        // which says failed or not. The `sync` connection sends no events.
        let status = match self.telemetry.take_job_outcome(&id, attempt) {
            Some(JobOutcome::Completed) => JobStatus::Completed,
            Some(JobOutcome::Released) => JobStatus::Released,
            Some(JobOutcome::Failed) => JobStatus::Failed,
            Some(JobOutcome::Skipped) => return None,
            None if ended.failed => JobStatus::Failed,
            None => JobStatus::Completed,
        };

        let sample_rate = if status == JobStatus::Completed && attempt <= 1 {
            let rate = settings.job_sample_rate;
            if !kept(job_roll(&id), rate) {
                return None;
            }
            reported_rate(rate)
        } else {
            1.0
        };

        Some(ended.into_job(id, attempt, status, sample_rate, children))
    }
}

/// A second roll for a request, independent of the trace's: from its span id.
fn second_roll(span: SpanId) -> f64 {
    (u64::from_be_bytes(span.to_bytes()) >> 11) as f64 / (1_u64 << 53) as f64
}

/// A roll for a job, the same for every attempt of it, as the PHP SDK rolls
/// on the job's id.
fn job_roll(id: &str) -> f64 {
    // FNV-1a: stable across processes, unlike std's random hasher.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in id.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }

    (hash >> 11) as f64 / (1_u64 << 53) as f64
}

impl SpanProcessor for FoldingProcessor {
    /// Notes the parent of a span that starts a new piece of work, which only
    /// the context it starts in says, so an error report inside the work can
    /// carry its ids while it runs.
    fn on_start(&self, span: &mut Span, context: &Context) {
        super::trace::note_start(span.span_context(), context);
    }

    fn on_end(&self, span: SpanData) {
        // A bug here must not reach the framework's code that ended the span.
        let folded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.fold(span)));

        if folded.is_err() {
            self.telemetry.note_dropped(1);
        }
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.telemetry.flush(Duration::from_secs(2));
        Ok(())
    }

    /// The framework shuts the provider down when the application exits,
    /// after the last span ended, so this is where the records of the spans
    /// that ended last get out. Up to five seconds, one post's timeout.
    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.telemetry.flush(timeout.min(Duration::from_secs(5)));
        Ok(())
    }
}

/// What kind of work a span is, read from the target the framework opened
/// it under. The span's name is the one the framework gives OpenTelemetry
/// (`GET /orders/{order}`, `SELECT orders`), so it does not say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Request,
    Job,
    Command,
    ScheduledTask,
    /// A query, a cache call, an outgoing request or mail.
    Child,
    Other,
}

/// An ended span, with the attributes the SDK reads taken out of it.
#[derive(Debug)]
struct Ended {
    kind: Kind,
    target: String,
    name: String,
    spot: TraceSpot,
    started_at: SystemTime,
    duration: Duration,
    failed: bool,
    error_type: Option<String>,
    attributes: HashMap<&'static str, Value>,
}

/// The attributes the SDK reads. Everything else on a span stays unread.
const READ: [&str; 25] = [
    "http.request.method",
    "http.route",
    "http.response.status_code",
    "url.path",
    "url.full",
    "server.address",
    "method",
    "path",
    "route",
    "db.system.name",
    "db.query.text",
    "cache.store",
    "cache.key",
    "cache.hit",
    "mail.mailable",
    "mail.message.id",
    "mail.recipients",
    "id",
    "job",
    "connection",
    "queue",
    "attempt",
    "command",
    "process.exit.code",
    "error.type",
];

impl Ended {
    fn read(span: SpanData) -> Self {
        let span_kind = span.span_kind.clone();
        let mut target = String::new();
        let mut attributes = HashMap::new();

        for KeyValue { key, value, .. } in span.attributes {
            let key = key.as_str();
            if key == "target" {
                target = value.as_str().into_owned();
            } else if let Some(known) = READ.iter().find(|known| **known == key) {
                attributes.insert(*known, value);
            }
        }

        let kind = match target.as_str() {
            "laravel::request" => Kind::Request,
            "laravel::queue" if span_kind == SpanKind::Consumer => Kind::Job,
            "laravel::console" if attributes.contains_key("command") => Kind::Command,
            "laravel::schedule" => Kind::ScheduledTask,
            "laravel::db" | "laravel::cache" | "laravel::http::client" | "laravel::mail" => {
                Kind::Child
            }
            _ => Kind::Other,
        };

        let error_type = attributes.get("error.type").and_then(text);

        Ended {
            kind,
            target,
            name: span.name.into_owned(),
            spot: TraceSpot {
                roll: super::trace::roll_of(&span.span_context),
                span: span.span_context.span_id(),
                ids: super::trace::Ids {
                    trace_id: super::trace::own_id(&span.span_context),
                    parent_trace_id: super::trace::take_parent(span.span_context.span_id()),
                },
            },
            started_at: span.start_time,
            duration: span
                .end_time
                .duration_since(span.start_time)
                .unwrap_or_default(),
            failed: matches!(span.status, Status::Error { .. }),
            error_type,
            attributes,
        }
    }

    fn text(&self, key: &str) -> Option<String> {
        self.attributes.get(key).and_then(text)
    }

    fn number(&self, key: &str) -> Option<i64> {
        self.attributes.get(key).and_then(number)
    }

    fn flag(&self, key: &str) -> Option<bool> {
        match self.attributes.get(key)? {
            Value::Bool(flag) => Some(*flag),
            Value::String(text) => text.as_str().parse().ok(),
            _ => None,
        }
    }

    /// Adds this span, a query, a cache call, an outgoing request or mail, to
    /// the children it is filed with.
    fn add_to(&self, children: &mut Children, caps: super::records::Caps, detail: bool) {
        match self.target.as_str() {
            "laravel::db" => children.add_query(
                Query {
                    // The framework leaves the text out when it cannot parse
                    // the statement; the span's name (`SELECT orders`) is
                    // what is left to tell it by. Only read when kept.
                    sql: if detail {
                        self.text("db.query.text")
                            .unwrap_or_else(|| self.name.clone())
                    } else {
                        String::new()
                    },
                    system: self.text("db.system.name").unwrap_or_default(),
                    started_at: self.started_at,
                    duration: self.duration,
                },
                caps,
                detail,
            ),
            "laravel::cache" => {
                if let Some(operation) = CacheCall::operation(&self.name, self.flag("cache.hit")) {
                    children.add_cache_call(
                        CacheCall {
                            operation,
                            key: self.text("cache.key").unwrap_or_default(),
                            store: self.text("cache.store").unwrap_or_default(),
                            started_at: self.started_at,
                        },
                        caps,
                        detail,
                    );
                }
            }
            "laravel::http::client" => children.add_outgoing(
                OutgoingRequest {
                    method: self
                        .text("http.request.method")
                        .or_else(|| self.text("method"))
                        .unwrap_or_default(),
                    host: self.text("server.address").unwrap_or_default(),
                    url: self.text("url.full").unwrap_or_default(),
                    status: self
                        .number("http.response.status_code")
                        .and_then(|status| u16::try_from(status).ok()),
                    started_at: self.started_at,
                    duration: self.duration,
                    failed: self.failed,
                    error_type: self.error_type.clone(),
                },
                caps,
                detail,
            ),
            "laravel::mail" if matches!(self.name.as_str(), "mail.send" | "mail.render") => {
                children.add_mail(
                    Mail {
                        sent: self.name == "mail.send",
                        mailable: self.text("mail.mailable"),
                        message_id: self.text("mail.message.id"),
                        recipients: self
                            .number("mail.recipients")
                            .and_then(|count| u32::try_from(count).ok())
                            .unwrap_or(0),
                        started_at: self.started_at,
                        duration: self.duration,
                        failed: self.failed,
                    },
                    caps,
                    true,
                );
            }
            _ => {}
        }
    }

    fn into_request(
        self,
        children: Children,
        details: Option<super::RequestDetails>,
    ) -> RequestRun {
        RequestRun {
            spot: self.spot.clone(),
            started_at: self.started_at,
            duration: self.duration,
            method: self
                .text("http.request.method")
                .or_else(|| self.text("method"))
                .unwrap_or_else(|| "GET".to_string()),
            route: self.text("http.route").or_else(|| self.text("route")),
            path: self
                .text("url.path")
                .or_else(|| self.text("path"))
                .unwrap_or_default(),
            status: self
                .number("http.response.status_code")
                .and_then(|status| u16::try_from(status).ok())
                .unwrap_or(0),
            sample_rate: 1.0,
            children,
            details,
        }
    }

    fn into_job(
        self,
        id: String,
        attempt: u32,
        status: JobStatus,
        sample_rate: f64,
        children: Children,
    ) -> JobRun {
        JobRun {
            spot: self.spot.clone(),
            started_at: self.started_at,
            ended_at: self.started_at + self.duration,
            duration: self.duration,
            name: self.text("job").unwrap_or_else(|| self.name.clone()),
            id: (!id.is_empty()).then_some(id),
            connection: self.text("connection").unwrap_or_default(),
            queue: self.text("queue").unwrap_or_default(),
            attempt,
            status,
            sample_rate,
            children,
        }
    }

    fn into_command(self, children: Children) -> CommandRun {
        let exit_code = self
            .number("process.exit.code")
            .unwrap_or(i64::from(self.failed));

        CommandRun {
            spot: self.spot.clone(),
            started_at: self.started_at,
            duration: self.duration,
            name: self.text("command").unwrap_or_else(|| self.name.clone()),
            exit_code,
            children,
        }
    }
}

/// A text attribute. Numbers and flags are read as text too: the framework
/// records some text fields with `%`, and some identifiers as numbers.
fn text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.as_str().to_string()),
        Value::I64(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::F64(number) => Some(number.to_string()),
        _ => None,
    }
}

fn number(value: &Value) -> Option<i64> {
    match value {
        Value::I64(number) => Some(*number),
        Value::String(text) => text.as_str().parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::sync::mpsc::Receiver;
    use std::time::UNIX_EPOCH;

    use opentelemetry::InstrumentationScope;
    use opentelemetry::trace::{SpanContext, TraceFlags, TraceId, TraceState};
    use opentelemetry_sdk::trace::{SpanEvents, SpanLinks};
    use serde_json::Value as Json;

    use super::*;
    use crate::telemetry::sender::Message;
    use crate::telemetry::{Settings, for_tests, records, test_identity, test_settings};

    /// What Laravel Rust 0.1.4 ended, in order, for one request that reads
    /// customers one query at a time (an N+1), uses the cache, sends mail,
    /// calls two services (one of them retried after a 503) and queues a job;
    /// a request that fails; a command; and the queued job, worked by
    /// `queue:work` and continuing the request's trace. Captured by
    /// `tests/fixtures/spans/capture.rs.txt`.
    const FIXTURE: &str = include_str!("../../tests/fixtures/spans/laravel-rust-0.1.4.json");

    fn fixture() -> Vec<SpanData> {
        let spans: Vec<Json> = serde_json::from_str(FIXTURE).unwrap();

        spans.iter().map(span_data).collect()
    }

    fn span_data(span: &Json) -> SpanData {
        let nanos = |key: &str| {
            UNIX_EPOCH + Duration::from_nanos(span[key].as_str().unwrap().parse::<u64>().unwrap())
        };
        let kind = match span["kind"].as_str().unwrap() {
            "Server" => SpanKind::Server,
            "Client" => SpanKind::Client,
            "Consumer" => SpanKind::Consumer,
            "Producer" => SpanKind::Producer,
            _ => SpanKind::Internal,
        };
        let attributes = span["attributes"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, value)| match value {
                Json::Bool(flag) => KeyValue::new(key.clone(), *flag),
                Json::Number(number) if number.is_i64() => {
                    KeyValue::new(key.clone(), number.as_i64().unwrap())
                }
                Json::Number(number) => KeyValue::new(key.clone(), number.as_f64().unwrap()),
                other => KeyValue::new(key.clone(), other.as_str().unwrap_or_default().to_string()),
            })
            .collect();

        SpanData {
            span_context: SpanContext::new(
                TraceId::from_hex(span["trace_id"].as_str().unwrap()).unwrap(),
                SpanId::from_hex(span["span_id"].as_str().unwrap()).unwrap(),
                TraceFlags::SAMPLED,
                false,
                TraceState::default(),
            ),
            parent_span_id: SpanId::from_hex(span["parent_span_id"].as_str().unwrap()).unwrap(),
            parent_span_is_remote: span["parent_is_remote"].as_bool().unwrap(),
            span_kind: kind,
            name: Cow::Owned(span["name"].as_str().unwrap().to_string()),
            start_time: nanos("start_unix_nanos"),
            end_time: nanos("end_unix_nanos"),
            attributes,
            dropped_attributes_count: 0,
            events: SpanEvents::default(),
            links: SpanLinks::default(),
            status: match span["error"].as_str() {
                Some(description) => Status::error(description.to_string()),
                None => Status::Unset,
            },
            instrumentation_scope: InstrumentationScope::default(),
        }
    }

    /// Runs the spans through a processor with these settings, and returns
    /// the records it queued, as the JSON the telemetry thread would post.
    fn fold(settings: Settings, spans: Vec<SpanData>) -> Vec<Json> {
        let (telemetry, receiver) = for_tests(settings);
        fold_with(&telemetry, &receiver, spans)
    }

    fn fold_with(
        telemetry: &Telemetry,
        receiver: &Receiver<Message>,
        spans: Vec<SpanData>,
    ) -> Vec<Json> {
        let processor = FoldingProcessor::new(telemetry.clone());
        for span in spans {
            processor.on_end(span);
        }

        receiver
            .try_iter()
            .filter_map(|message| match message {
                Message::Record(record) => Some(records::to_json(
                    record,
                    &test_identity("http://larabug.test"),
                )),
                Message::Flush(_) => None,
            })
            .collect()
    }

    fn request<'a>(records: &'a [Json], path: &str) -> &'a Json {
        records
            .iter()
            .find(|record| record["path"] == path)
            .unwrap_or_else(|| panic!("no request to {path} in {records:?}"))
    }

    #[test]
    fn folds_a_request_with_its_queries_cache_calls_mail_and_outgoing_requests() {
        let records = fold(test_settings(), fixture());
        let orders = request(&records, "/orders");

        assert_eq!(orders["method"], "GET");
        assert_eq!(orders["route_path"], "/orders");
        assert_eq!(orders["status_code"], 200);
        assert_eq!(orders["sample_rate"], 1.0);
        assert!(orders["duration_ms"].as_f64().unwrap() > 0.0);

        // Every query, with literals already `?` and the same hash for the
        // same statement, which is what LaraBug's N+1 detection reads.
        assert_eq!(orders["queries"], 8);
        let sql = orders["sql"].as_array().unwrap();
        assert_eq!(sql.len(), 8);
        assert_eq!(sql[0]["connection"], "sqlite");
        let selects: Vec<&Json> = sql
            .iter()
            .filter(|query| query["sql"] == r#"select "name" from "customers" where "id" = ?"#)
            .collect();
        assert_eq!(selects.len(), 3);
        assert_eq!(selects[0]["hash"], selects[2]["hash"]);
        assert_eq!(selects[0]["hash"].as_str().unwrap().len(), 32);
        assert!(
            sql.iter()
                .all(|query| query["start_ms"].as_f64().unwrap() >= 0.0)
        );

        assert_eq!(orders["cache_hits"], 1);
        assert_eq!(orders["cache_misses"], 1);
        let operations: Vec<&str> = orders["cache"]
            .as_array()
            .unwrap()
            .iter()
            .map(|call| call["op"].as_str().unwrap())
            .collect();
        assert_eq!(operations, ["miss", "write", "hit", "forget"]);
        assert_eq!(orders["cache"][0]["key_prefix"], "customer:{int}:profile");

        assert_eq!(orders["mail_sent"], 1);
        assert_eq!(orders["mail"].as_array().unwrap().len(), 1);
        assert_eq!(
            orders["mail"][0]["mailable"],
            "laravel::mail::message::Message"
        );
        assert_eq!(orders["mail"][0]["to_count"], 1);

        // Each attempt is its own row, as each is its own span.
        assert_eq!(orders["outgoing_requests"], 4);
        let outgoing = orders["outgoing"].as_array().unwrap();
        assert_eq!(
            outgoing[0]["url"],
            "https://payments.test/charges/{int}?token="
        );
        assert_eq!(outgoing[0]["host"], "payments.test");
        assert_eq!(outgoing[0]["status_code"], 201);
        assert_eq!(outgoing[1]["status_code"], 503);
        // An answer, even a failed one, is not a failure to connect.
        assert_eq!(outgoing[1]["failed"], 0);
        assert_eq!(outgoing[2]["status_code"], 200);
    }

    #[test]
    fn folds_a_failed_request_with_its_one_query() {
        let records = fold(test_settings(), fixture());
        let fails = request(&records, "/fails");

        assert_eq!(fails["status_code"], 500);
        assert_eq!(fails["queries"], 1);
        assert_eq!(fails["sql"][0]["sql"], "select ?");
        assert_eq!(fails["parent_trace_id"], "");
    }

    #[test]
    fn folds_the_job_and_the_command_into_their_own_records() {
        let records = fold(test_settings(), fixture());

        let job = records
            .iter()
            .find(|record| record.get("job_class").is_some())
            .expect("the job was recorded");
        assert_eq!(job["job_class"], "larabug_capture::SendReceipt");
        assert_eq!(job["queue"], "receipts");
        assert_eq!(job["connection"], "memory");
        assert_eq!(job["attempts"], 1);
        // Without the framework's event, as on the `sync` connection, the
        // span alone says it did not fail.
        assert_eq!(job["status"], "completed");
        assert_eq!(job["mail_sent"], 1);
        assert_eq!(job["sample_rate"], 1.0);

        let command = records
            .iter()
            .find(|record| record.get("command").is_some())
            .expect("the command was recorded");
        assert_eq!(command["command"], "report");
        assert_eq!(command["exit_code"], 0);

        // The job's cache call and mail are not counted as the request's.
        assert_eq!(request(&records, "/orders")["mail_sent"], 1);
        assert_eq!(records.len(), 4);
    }

    #[test]
    fn takes_a_job_s_outcome_from_the_framework_s_event() {
        for (outcome, status) in [
            (JobOutcome::Released, Some("released")),
            (JobOutcome::Failed, Some("failed")),
            (JobOutcome::Completed, Some("completed")),
            (JobOutcome::Skipped, None),
        ] {
            let (telemetry, receiver) = for_tests(test_settings());
            telemetry.note_job_outcome("01a2571b-1218-7bce-b1d3-75bded5a6f37", 1, outcome);
            let records = fold_with(&telemetry, &receiver, fixture());

            let job = records
                .iter()
                .find(|record| record.get("job_class").is_some());
            assert_eq!(
                job.map(|job| job["status"].as_str().unwrap()),
                status,
                "{outcome:?}"
            );
            if outcome == JobOutcome::Failed {
                assert!(job.unwrap()["failed_at"].is_string());
            }
        }
    }

    #[test]
    fn samples_requests_and_always_keeps_a_5xx() {
        let mut settings = test_settings();
        settings.request_sample_rate = 0.0;
        let records = fold(settings.clone(), fixture());

        assert!(records.iter().all(|record| record["path"] != "/orders"));
        // The failed request is kept, with its count but without the list
        // of queries it did not keep, and says it stands for itself alone.
        let fails = request(&records, "/fails");
        assert_eq!(fails["sample_rate"], 1.0);
        assert_eq!(fails["queries"], 1);
        assert_eq!(fails["sql"].as_array().unwrap().len(), 0);

        settings.request_exception_sample_rate = 0.0;
        let records = fold(settings, fixture());
        assert!(records.iter().all(|record| record.get("path").is_none()));
    }

    #[test]
    fn sends_the_sample_rate_with_a_sampled_request() {
        let mut settings = test_settings();
        settings.request_sample_rate = 0.999_999;
        let records = fold(settings, fixture());

        assert_eq!(request(&records, "/orders")["sample_rate"], 0.999_999);
    }

    #[test]
    fn samples_completed_jobs_but_never_a_failure() {
        let mut settings = test_settings();
        settings.job_sample_rate = 0.0;

        let records = fold(settings.clone(), fixture());
        assert!(
            records
                .iter()
                .all(|record| record.get("job_class").is_none())
        );

        let (telemetry, receiver) = for_tests(settings);
        telemetry.note_job_outcome(
            "01a2571b-1218-7bce-b1d3-75bded5a6f37",
            1,
            JobOutcome::Failed,
        );
        let records = fold_with(&telemetry, &receiver, fixture());
        let job = records
            .iter()
            .find(|record| record.get("job_class").is_some());
        assert_eq!(job.unwrap()["sample_rate"], 1.0);
    }

    #[test]
    fn sends_only_the_streams_that_are_on() {
        let mut settings = test_settings();
        settings.requests = false;
        settings.jobs = false;
        settings.commands = false;

        assert!(fold(settings, fixture()).is_empty());
    }

    #[test]
    fn keeps_each_list_to_its_cap_and_counts_on() {
        let mut settings = test_settings();
        settings.caps.queries = 2;
        settings.caps.outgoing = 1;
        let records = fold(settings, fixture());
        let orders = request(&records, "/orders");

        assert_eq!(orders["queries"], 8);
        assert_eq!(orders["sql"].as_array().unwrap().len(), 2);
        assert_eq!(orders["outgoing_requests"], 4);
        assert_eq!(orders["outgoing"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn leaves_out_the_scheduler_the_worker_and_commands_inside_other_work() {
        let spans = fixture();
        let report = spans
            .iter()
            .find(|span| span.name == "report")
            .unwrap()
            .clone();

        let mut scheduler = report.clone();
        scheduler.attributes = vec![
            KeyValue::new("target", "laravel::console"),
            KeyValue::new("command", "schedule:run"),
        ];
        let mut inside_a_task = report.clone();
        inside_a_task.parent_span_id = SpanId::from_bytes((7_u64).to_be_bytes());

        assert_eq!(fold(test_settings(), vec![report]).len(), 1);
        assert!(fold(test_settings(), vec![scheduler]).is_empty());
        assert!(fold(test_settings(), vec![inside_a_task]).is_empty());
    }

    #[test]
    fn folds_a_query_inside_a_cache_call_into_the_request() {
        let spans = fixture();
        let request_span = spans
            .iter()
            .find(|span| span.name == "GET /fails")
            .unwrap()
            .clone();
        let query = spans
            .iter()
            .find(|span| span.name == "SELECT")
            .unwrap()
            .clone();
        let mut cache = spans
            .iter()
            .find(|span| span.name == "cache.put")
            .unwrap()
            .clone();

        // A query run by a database cache store, inside the cache call.
        cache.span_context = SpanContext::new(
            request_span.span_context.trace_id(),
            SpanId::from_bytes((99_u64).to_be_bytes()),
            TraceFlags::SAMPLED,
            false,
            TraceState::default(),
        );
        cache.parent_span_id = request_span.span_context.span_id();
        let mut nested = query;
        nested.parent_span_id = SpanId::from_bytes((99_u64).to_be_bytes());

        let records = fold(test_settings(), vec![nested, cache, request_span]);
        let fails = request(&records, "/fails");
        assert_eq!(fails["queries"], 1);
        assert_eq!(fails["cache"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn forgets_children_whose_parent_never_ends() {
        let spans = fixture();
        let mut orphan = spans
            .iter()
            .find(|span| span.name == "SELECT")
            .unwrap()
            .clone();
        orphan.parent_span_id = SpanId::from_bytes((12345_u64).to_be_bytes());

        let (telemetry, receiver) = for_tests(test_settings());
        let processor = FoldingProcessor::new(telemetry);
        processor.on_end(orphan);
        assert!(receiver.try_iter().next().is_none());

        let waiting: usize = processor
            .waiting
            .iter()
            .map(|shard| shard.lock().unwrap().len())
            .sum();
        assert_eq!(waiting, 1);

        // Once they waited too long, a sweep forgets them.
        for shard in &processor.waiting {
            for waiting in shard.lock().unwrap().values_mut() {
                waiting.since = Instant::now() - LONGEST_WAIT - Duration::from_secs(1);
            }
        }
        for _ in 0..SWEEP_EVERY * SHARDS {
            processor.sweep_now_and_then();
        }
        let waiting: usize = processor
            .waiting
            .iter()
            .map(|shard| shard.lock().unwrap().len())
            .sum();
        assert_eq!(waiting, 0);
    }
}

#[cfg(test)]
mod shutdown {
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    use opentelemetry_sdk::trace::SpanProcessor;

    use super::FoldingProcessor;
    use crate::telemetry::records::{Record, TaskRun, TaskStatus};
    use crate::telemetry::sender::Sender;
    use crate::telemetry::{Telemetry, test_identity, test_settings};

    #[test]
    fn shutting_down_waits_for_larabug_no_longer_than_its_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/log", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming().flatten() {
                held.push(stream);
            }
        });

        let settings = test_settings();
        let sender = Sender::start(test_identity(&url), settings.batch.clone());
        let telemetry = Telemetry::with_sender(settings, sender);
        telemetry.send(Record::ScheduledTask(Box::new(TaskRun {
            ids: Default::default(),
            name: "cleanup".to_string(),
            expression: "* * * * *".to_string(),
            status: TaskStatus::Ran,
            duration: Duration::from_millis(1),
            ran_at: std::time::SystemTime::now(),
        })));

        let processor = FoldingProcessor::new(telemetry);
        let started = Instant::now();
        let _ = processor.shutdown_with_timeout(Duration::from_millis(300));

        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
