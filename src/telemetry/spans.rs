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
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use opentelemetry::trace::{Span as _, SpanId, SpanKind, Status, TraceContextExt};
use opentelemetry::{Context, KeyValue, Value};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{Span, SpanData, SpanProcessor};

use super::records::{
    CacheCall, Children, CommandRun, JobRun, JobStatus, Mail, OutgoingRequest, Query, Record,
    RequestRun, TraceSpot,
};
use super::trace::CONTINUED;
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
    hasher: RandomState,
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
            hasher: RandomState::new(),
        }
    }

    fn shard(&self, span: SpanId) -> &Mutex<HashMap<SpanId, Waiting>> {
        let mut hasher = self.hasher.build_hasher();
        hasher.write(&span.to_bytes());
        let index = usize::try_from(hasher.finish() % SHARDS as u64).unwrap_or(0);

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
        if span.parent_span_is_remote {
            CONTINUED.forget(span_id);
        }
        // A parent in another process (the browser's, or the request that
        // queued this job) is not one this processor will see end.
        let parent_is_local = parent != SpanId::INVALID && !span.parent_span_is_remote;

        let ended = Ended::read(span);
        let settings = self.telemetry.settings();
        let detail = self.telemetry.keeps_detail(ended.spot.trace);

        match ended.kind {
            Kind::Request => {
                let children = self.take_children(span_id).unwrap_or_default();
                if settings.requests
                    && let Some(run) = self.request(ended, children)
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
    fn request(&self, ended: Ended, children: Children) -> Option<RequestRun> {
        let settings = self.telemetry.settings();
        let details = self.telemetry.take_request_details(ended.spot.span);
        let run = ended.into_request(children, details);

        if is_ignored_path(&run.path) {
            return None;
        }

        let head = settings.request_sample_rate;
        let sampled = kept(super::trace::roll(run.spot.trace), head);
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
    /// Notes the spans that continue a trace from another process, which
    /// only the parent's context says, so a job's error report can carry the
    /// job's own trace id while it runs.
    fn on_start(&self, span: &mut Span, context: &Context) {
        if context.span().span_context().is_remote() {
            CONTINUED.note(span.span_context().span_id());
        }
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
    /// after the last span ended, so this is where a short command's records
    /// get out.
    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.telemetry.flush(timeout.min(Duration::from_secs(2)));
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
                trace: span.span_context.trace_id(),
                span: span.span_context.span_id(),
                continues_remote_trace: span.parent_span_is_remote,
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
            spot: self.spot,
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
            spot: self.spot,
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
            spot: self.spot,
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
