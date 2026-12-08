//! What each stream records, and its JSON in the shape the PHP SDK posts.
//!
//! The structs are filled on the application's thread, from spans, events
//! and log lines, and only hold what was read there. Everything else (the
//! JSON, the normalised SQL and its hash, the templated cache keys, the
//! masking, the times as text) happens in [`to_json`], on the telemetry
//! thread.
//!
//! The field names, their formats and the caps are the PHP SDK's (`src/Requests`,
//! `src/Queue`, `src/Console` and `src/Logger` in `larabug/larabug`), so the
//! server reads Rust's records exactly as it reads PHP's. Where Laravel Rust
//! does not know a value, the field is sent empty or zero, as the PHP SDK
//! sends a value it does not have.

use std::time::{Duration, SystemTime};

use opentelemetry::trace::SpanId;
use serde_json::{Map, Value, json};
use tracing::Level;

use super::normalise::{self, truncate};
use super::trace::Ids;
use super::{Identity, time};
use crate::mask;

/// The kinds of batch, each posted on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stream {
    Requests,
    Jobs,
    Commands,
    ScheduledTasks,
    Logs,
}

impl Stream {
    pub(crate) const ALL: [Stream; 5] = [
        Stream::Requests,
        Stream::Jobs,
        Stream::Commands,
        Stream::ScheduledTasks,
        Stream::Logs,
    ];

    pub(crate) fn batch_type(self) -> &'static str {
        match self {
            Stream::Requests => "requests_batch",
            Stream::Jobs => "queue_jobs_batch",
            Stream::Commands => "commands_batch",
            Stream::ScheduledTasks => "scheduled_tasks_batch",
            Stream::Logs => "logs_batch",
        }
    }

    fn records_key(self) -> &'static str {
        match self {
            Stream::Requests => "requests",
            Stream::Jobs => "jobs",
            Stream::Commands => "commands",
            Stream::ScheduledTasks => "scheduled_tasks",
            Stream::Logs => "logs",
        }
    }

    /// The most records the server takes in one batch.
    pub(crate) fn most_per_batch(self) -> usize {
        match self {
            Stream::Requests | Stream::Commands | Stream::ScheduledTasks => 500,
            Stream::Jobs | Stream::Logs => 1000,
        }
    }
}

/// One finished piece of work, or one log line, on its way to a batch.
#[derive(Debug)]
pub(crate) enum Record {
    Request(Box<RequestRun>),
    Job(Box<JobRun>),
    Command(Box<CommandRun>),
    ScheduledTask(Box<TaskRun>),
    Log(Box<LogLine>),
}

impl Record {
    pub(crate) fn stream(&self) -> Stream {
        match self {
            Record::Request(_) => Stream::Requests,
            Record::Job(_) => Stream::Jobs,
            Record::Command(_) => Stream::Commands,
            Record::ScheduledTask(_) => Stream::ScheduledTasks,
            Record::Log(_) => Stream::Logs,
        }
    }
}

/// Where a span of work sits in its trace: its OpenTelemetry trace and span,
/// for sampling and for the middleware's details, and LaraBug's ids.
#[derive(Debug, Clone)]
pub(crate) struct TraceSpot {
    /// The piece of work's sampling roll, between 0 and 1.
    pub roll: f64,
    pub span: SpanId,
    pub ids: Ids,
}

impl TraceSpot {
    fn ids(self) -> Ids {
        self.ids
    }
}

/// How many children of each kind a request keeps. The counters on the
/// request keep counting past them. The PHP SDK's defaults, changed with the
/// same `LB_REQUEST_MAX_*` settings.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Caps {
    pub queries: usize,
    pub cache_events: usize,
    pub outgoing: usize,
    pub mail: usize,
}

impl Default for Caps {
    fn default() -> Self {
        Self {
            queries: 100,
            cache_events: 100,
            outgoing: 50,
            mail: 50,
        }
    }
}

/// The queries, cache calls, outgoing requests and mail of a request, job or
/// command. Each list keeps up to its cap; the counts are true totals.
#[derive(Debug, Default)]
pub(crate) struct Children {
    pub queries: Vec<Query>,
    pub query_count: u64,
    pub cache: Vec<CacheCall>,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub outgoing: Vec<OutgoingRequest>,
    pub outgoing_count: u64,
    pub mail: Vec<Mail>,
    pub mail_sent: u64,
}

impl Children {
    /// Adds one child. Without `detail`, only the counts grow: a request
    /// that is not sampled keeps no lists, which is most of the cost saved.
    pub(crate) fn add_query(&mut self, query: Query, caps: Caps, detail: bool) {
        self.query_count += 1;
        if detail && self.queries.len() < caps.queries {
            self.queries.push(query);
        }
    }

    pub(crate) fn add_cache_call(&mut self, call: CacheCall, caps: Caps, detail: bool) {
        match call.operation {
            CacheOperation::Hit => self.cache_hits += 1,
            CacheOperation::Miss => self.cache_misses += 1,
            CacheOperation::Write | CacheOperation::Forget => {}
        }
        if detail && self.cache.len() < caps.cache_events {
            self.cache.push(call);
        }
    }

    pub(crate) fn add_outgoing(&mut self, request: OutgoingRequest, caps: Caps, detail: bool) {
        self.outgoing_count += 1;
        if detail && self.outgoing.len() < caps.outgoing {
            self.outgoing.push(request);
        }
    }

    pub(crate) fn add_mail(&mut self, mail: Mail, caps: Caps, detail: bool) {
        if mail.sent {
            self.mail_sent += 1;
        }
        // A render is kept only to name the mailable of its send. The two
        // count against the cap together, which is generous either way.
        if detail && self.mail.len() < caps.mail * 2 {
            self.mail.push(mail);
        }
    }

    /// Adds the children of a span that ended inside this one.
    pub(crate) fn merge(&mut self, other: Children, caps: Caps) {
        self.query_count += other.query_count;
        self.cache_hits += other.cache_hits;
        self.cache_misses += other.cache_misses;
        self.outgoing_count += other.outgoing_count;
        self.mail_sent += other.mail_sent;

        let room = caps.queries.saturating_sub(self.queries.len());
        self.queries.extend(other.queries.into_iter().take(room));
        let room = caps.cache_events.saturating_sub(self.cache.len());
        self.cache.extend(other.cache.into_iter().take(room));
        let room = caps.outgoing.saturating_sub(self.outgoing.len());
        self.outgoing.extend(other.outgoing.into_iter().take(room));
        let room = (caps.mail * 2).saturating_sub(self.mail.len());
        self.mail.extend(other.mail.into_iter().take(room));
    }
}

#[derive(Debug)]
pub(crate) struct Query {
    /// The statement as the framework exported it, literals already `?`.
    pub sql: String,
    /// The database system (`sqlite`, `postgresql`, `mysql`). The framework
    /// does not name the connection, so this stands in for it.
    pub system: String,
    pub started_at: SystemTime,
    pub duration: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CacheOperation {
    Hit,
    Miss,
    Write,
    Forget,
}

#[derive(Debug)]
pub(crate) struct CacheCall {
    pub operation: CacheOperation,
    pub key: String,
    pub store: String,
    pub started_at: SystemTime,
}

impl CacheCall {
    /// The PHP SDK's operation for a framework cache span: a read is a hit or
    /// a miss, a put or an increment is a write, a remove or a flush is a
    /// forget.
    pub(crate) fn operation(span_name: &str, hit: Option<bool>) -> Option<CacheOperation> {
        match span_name {
            "cache.get" => match hit? {
                true => Some(CacheOperation::Hit),
                false => Some(CacheOperation::Miss),
            },
            "cache.put" | "cache.increment" => Some(CacheOperation::Write),
            "cache.remove" | "cache.flush" => Some(CacheOperation::Forget),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct OutgoingRequest {
    pub method: String,
    pub host: String,
    /// `url.full`: the framework already left the credentials out and
    /// replaced the query's values.
    pub url: String,
    pub status: Option<u16>,
    pub started_at: SystemTime,
    pub duration: Duration,
    pub failed: bool,
    /// Why there was no response: `timeout`, `dns`, `tls`,
    /// `connection_refused`, or the status for an answer that failed.
    pub error_type: Option<String>,
}

#[derive(Debug)]
pub(crate) struct Mail {
    /// A send, rather than a render.
    pub sent: bool,
    pub mailable: Option<String>,
    pub message_id: Option<String>,
    pub recipients: u32,
    pub started_at: SystemTime,
    pub duration: Duration,
    pub failed: bool,
}

/// What the SDK's middleware saw of a request, beyond its span.
#[derive(Debug, Default, Clone)]
pub(crate) struct RequestDetails {
    pub url: String,
    pub ip: String,
    pub user_agent: String,
    /// By name, as they arrived. Masked on the telemetry thread.
    pub headers: Map<String, Value>,
    pub request_size: u64,
    pub response_size: u64,
    pub user_identifier: String,
}

#[derive(Debug)]
pub(crate) struct RequestRun {
    pub spot: TraceSpot,
    pub started_at: SystemTime,
    pub duration: Duration,
    pub method: String,
    pub route: Option<String>,
    pub path: String,
    pub status: u16,
    pub sample_rate: f64,
    pub children: Children,
    pub details: Option<RequestDetails>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JobStatus {
    Completed,
    Released,
    Failed,
}

#[derive(Debug)]
pub(crate) struct JobRun {
    pub spot: TraceSpot,
    pub started_at: SystemTime,
    pub ended_at: SystemTime,
    pub duration: Duration,
    pub name: String,
    pub id: Option<String>,
    pub connection: String,
    pub queue: String,
    pub attempt: u32,
    pub status: JobStatus,
    pub sample_rate: f64,
    pub children: Children,
}

#[derive(Debug)]
pub(crate) struct CommandRun {
    pub spot: TraceSpot,
    pub started_at: SystemTime,
    pub duration: Duration,
    pub name: String,
    pub exit_code: i64,
    pub children: Children,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskStatus {
    Ran,
    Failed,
    Skipped,
}

#[derive(Debug)]
pub(crate) struct TaskRun {
    pub ids: Ids,
    pub name: String,
    pub expression: String,
    pub status: TaskStatus,
    pub duration: Duration,
    pub ran_at: SystemTime,
}

#[derive(Debug)]
pub(crate) struct LogLine {
    pub level: Level,
    pub target: String,
    pub message: String,
    pub context: Map<String, Value>,
    pub ids: Option<Ids>,
    pub occurred_at: SystemTime,
}

/// Milliseconds with three decimals, as the PHP SDK rounds them.
fn milliseconds(duration: Duration) -> f64 {
    (duration.as_secs_f64() * 1_000_000.0).round() / 1000.0
}

/// How long after `start` a child started, in milliseconds, never negative.
fn offset(start: SystemTime, child: SystemTime) -> f64 {
    milliseconds(child.duration_since(start).unwrap_or_default())
}

/// A record as JSON, with what every record of the application says about it.
pub(crate) fn to_json(record: Record, identity: &Identity) -> Value {
    match record {
        Record::Request(run) => request_json(*run, identity),
        Record::Job(run) => job_json(*run, identity),
        Record::Command(run) => command_json(*run, identity),
        Record::ScheduledTask(run) => task_json(*run, identity),
        Record::Log(line) => log_json(*line, identity),
    }
}

/// The body of a batch. Logs and jobs carry `additional`, as the PHP SDK's
/// report envelope adds it to those two.
pub(crate) fn batch_body(stream: Stream, records: Vec<Value>, identity: &Identity) -> Value {
    let count = records.len();
    let mut body = json!({
        "type": stream.batch_type(),
        "project": identity.project_key,
        stream.records_key(): records,
        "count": count,
    });

    if matches!(stream, Stream::Logs | Stream::Jobs) {
        body["additional"] = json!([]);
    }

    body
}

/// The records of a body built by [`batch_body`], taken back out of it.
pub(crate) fn take_records(stream: Stream, body: &mut Value) -> Vec<Value> {
    match body.get_mut(stream.records_key()).map(Value::take) {
        Some(Value::Array(records)) => records,
        _ => Vec::new(),
    }
}

fn request_json(run: RequestRun, identity: &Identity) -> Value {
    let ids = run.spot.ids();
    let start = run.started_at;

    // Laravel Rust writes `/orders/{order}`, as the PHP SDK sends it.
    let route_path = run
        .route
        .as_deref()
        .map(|route| format!("/{}", route.trim_start_matches('/')))
        .unwrap_or_default();
    let path = format!("/{}", run.path.trim_start_matches('/'));
    // A secret route parameter is masked, as it is in an error report.
    let path = match &run.route {
        Some(route) => mask::mask_route_parameters(&path, &route_path_for_masking(route)),
        None => path,
    };

    let details = run.details.unwrap_or_default();
    let headers = if details.headers.is_empty() {
        String::new()
    } else {
        mask::mask_value(Value::Object(details.headers)).to_string()
    };

    let children = run.children;
    let sql: Vec<Value> = children
        .queries
        .iter()
        .map(|query| {
            let normalised = truncate(&normalise::sql(&query.sql), 4000);
            json!({
                "sql": normalised,
                "hash": normalise::sql_hash(&query.system, &normalised),
                "connection": query.system,
                "duration_ms": milliseconds(query.duration),
                "start_ms": offset(start, query.started_at),
            })
        })
        .collect();

    let cache: Vec<Value> = children
        .cache
        .iter()
        .map(|call| {
            json!({
                "op": match call.operation {
                    CacheOperation::Hit => "hit",
                    CacheOperation::Miss => "miss",
                    CacheOperation::Write => "write",
                    CacheOperation::Forget => "forget",
                },
                "key_prefix": normalise::cache_key(&call.key),
                "store": truncate(&call.store, 64),
                // Laravel Rust does not put a write's lifetime on its span.
                "ttl": 0,
                "start_ms": offset(start, call.started_at),
            })
        })
        .collect();

    let outgoing: Vec<Value> = children
        .outgoing
        .iter()
        .map(|request| outgoing_json(request, start))
        .collect();

    let mail = mail_json(&children.mail, start);

    let mut record = json!({
        "timestamp": time::with_milliseconds(start),
        "method": run.method.to_uppercase(),
        "route_path": route_path,
        "route_name": "",
        "route_domain": "",
        "route_action": "",
        "path": path,
        "query_keys": normalise::query_keys(&details.url),
        "status_code": run.status,
        "duration_ms": milliseconds(run.duration),
        "sample_rate": run.sample_rate,
        "trace_id": ids.trace_id,
        "parent_trace_id": ids.parent_trace_id.unwrap_or_default(),
        "exception_id": "",
        "user_agent": truncate(&details.user_agent, 500),
        "host": identity.host,
        "headers": truncate(&headers, 16_000),
        "payload": "",
        "memory_peak_kb": 0,
        "request_size": details.request_size,
        "response_size": details.response_size,
        "environment": identity.environment,
        "release": identity.release.clone().unwrap_or_default(),
        "user_identifier": details.user_identifier,
        "ip": details.ip,
        "sql": sql,
        "outgoing": outgoing,
        "mail": mail,
        "notifications": [],
        "cache": cache,
    });

    // Laravel Rust has no phases to time a request by.
    for stage in [
        "bootstrap_ms",
        "before_middleware_ms",
        "action_ms",
        "render_ms",
        "after_middleware_ms",
        "sending_ms",
        "terminating_ms",
    ] {
        record[stage] = json!(0.0);
    }

    let counts = [
        ("queries", children.query_count),
        ("cache_hits", children.cache_hits),
        ("cache_misses", children.cache_misses),
        ("outgoing_requests", children.outgoing_count),
        ("jobs_queued", 0),
        ("mail_sent", children.mail_sent),
        ("notifications_sent", 0),
        ("exceptions", 0),
        ("logs", 0),
    ];
    for (name, count) in counts {
        record[name] = json!(count);
    }

    record
}

/// The route as the masker reads it, with a leading slash like the path.
fn route_path_for_masking(route: &str) -> String {
    format!("/{}", route.trim_start_matches('/'))
}

fn outgoing_json(request: &OutgoingRequest, start: SystemTime) -> Value {
    let status = request.status.unwrap_or(0);
    // The PHP SDK says `failed` for a request that got no response. One that
    // got an error status has that status, and is not failed.
    let failed = request.failed && status == 0;
    let error = if failed {
        request.error_type.clone().unwrap_or_default()
    } else {
        String::new()
    };

    json!({
        "method": request.method.to_uppercase(),
        "host": request.host,
        "url": normalise::outgoing_url(&request.url),
        "status_code": status,
        "duration_ms": milliseconds(request.duration),
        "failed": u8::from(failed),
        "error": truncate(&error, 255),
        "start_ms": offset(start, request.started_at),
    })
}

/// The sends among the mail children, each named by the mailable of its
/// render. Laravel Rust's spans carry no subject and no addresses, so those
/// fields stay empty.
fn mail_json(mail: &[Mail], start: SystemTime) -> Vec<Value> {
    mail.iter()
        .filter(|mail| mail.sent)
        .map(|send| {
            let mailable = send
                .message_id
                .as_ref()
                .and_then(|id| {
                    mail.iter()
                        .find(|render| !render.sent && render.message_id.as_ref() == Some(id))
                })
                .and_then(|render| render.mailable.clone())
                .unwrap_or_default();

            json!({
                "mailable": truncate(&mailable, 255),
                "subject": "",
                "to_count": send.recipients,
                "cc_count": 0,
                "bcc_count": 0,
                "recipient_domains": "",
                "queued": 0,
                "failed": u8::from(send.failed),
                "duration_ms": milliseconds(send.duration),
                "start_ms": offset(start, send.started_at),
            })
        })
        .collect()
}

fn job_json(run: JobRun, identity: &Identity) -> Value {
    let ids = run.spot.ids();
    let ended = time::iso8601(run.ended_at);

    let mut record = json!({
        "job_id": run.id.unwrap_or_default(),
        "job_class": truncate(&run.name, 252),
        "display_name": truncate(&run.name, 252),
        "connection": run.connection,
        "queue": run.queue,
        "status": match run.status {
            JobStatus::Completed => "completed",
            JobStatus::Released => "released",
            JobStatus::Failed => "failed",
        },
        "attempts": run.attempt,
        "max_tries": null,
        "timeout": null,
        "tags": [],
        "trace_id": ids.trace_id,
        "parent_trace_id": ids.parent_trace_id.unwrap_or_default(),
        "created_at": ended,
        "reserved_at": time::iso8601(run.started_at),
        "duration_ms": run.duration.as_secs_f64() * 1000.0,
        "memory_usage": null,
        "mail": mail_json(&run.children.mail, run.started_at),
        "mail_sent": run.children.mail_sent,
        "sample_rate": run.sample_rate,
        "environment": identity.environment,
    });

    match run.status {
        JobStatus::Completed => record["completed_at"] = ended.into(),
        JobStatus::Failed => record["failed_at"] = ended.into(),
        JobStatus::Released => record["available_at"] = ended.into(),
    }

    record
}

fn command_json(run: CommandRun, identity: &Identity) -> Value {
    let ids = run.spot.ids();

    json!({
        "command": truncate(&run.name, 255),
        "exit_code": run.exit_code.max(0),
        "duration_ms": milliseconds(run.duration),
        "memory_peak_kb": 0,
        "trace_id": ids.trace_id,
        "parent_trace_id": ids.parent_trace_id.unwrap_or_default(),
        // Laravel Rust's command span does not carry the arguments.
        "arguments": "",
        "mail": mail_json(&run.children.mail, run.started_at),
        "mail_sent": run.children.mail_sent,
        "environment": identity.environment,
        "release": identity.release.clone().unwrap_or_default(),
        "host": identity.host,
        "started_at": time::plain(run.started_at),
    })
}

fn task_json(run: TaskRun, identity: &Identity) -> Value {
    json!({
        "task": truncate(&run.name, 255),
        "expression": truncate(&run.expression, 100),
        "status": match run.status {
            TaskStatus::Ran => "ran",
            TaskStatus::Failed => "failed",
            TaskStatus::Skipped => "skipped",
        },
        "duration_ms": milliseconds(run.duration),
        "trace_id": run.ids.trace_id,
        "parent_trace_id": run.ids.parent_trace_id.unwrap_or_default(),
        "without_overlapping": 0,
        "environment": identity.environment,
        "release": identity.release.clone().unwrap_or_default(),
        "host": identity.host,
        "ran_at": time::plain(run.ran_at),
    })
}

fn log_json(line: LogLine, identity: &Identity) -> Value {
    let ids = line.ids.unwrap_or_default();
    // The server drops a line without a message. A line of fields alone
    // (`tracing::warn!(order = 7)`) is named by where it came from.
    let message = match mask::mask_text(line.message.trim()) {
        message if message.is_empty() => line.target.clone(),
        message => message,
    };

    json!({
        "timestamp": time::iso8601_with_milliseconds(line.occurred_at),
        "level": match line.level {
            Level::ERROR => "error",
            Level::WARN => "warning",
            Level::INFO => "info",
            Level::DEBUG | Level::TRACE => "debug",
        },
        // A PHP application's channel is where the line was logged. In Rust
        // that is the line's target, such as `app::http::orders`.
        "channel": truncate(&line.target, 64),
        "message": message,
        "context": mask::mask_value(Value::Object(line.context)),
        "extra": {},
        "trace_id": ids.trace_id,
        "parent_trace_id": ids.parent_trace_id.unwrap_or_default(),
        "exception_id": "",
        "user_identifier": "",
        "environment": identity.environment,
        "release": identity.release.clone().unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use opentelemetry::trace::SpanId;

    use super::*;
    use crate::telemetry::test_identity;

    fn at(milliseconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(1_796_400_000_000 + milliseconds)
    }

    fn spot() -> TraceSpot {
        TraceSpot {
            roll: 0.5,
            span: SpanId::from_bytes([2; 8]),
            ids: Ids {
                trace_id: "0af76519-16cd-43dd-8448-eb211c80319c".to_string(),
                parent_trace_id: Some("4bf92f35-77b3-4da6-a3ce-929d0e0e4736".to_string()),
            },
        }
    }

    fn request(details: Option<RequestDetails>) -> Value {
        let mut children = Children::default();
        children.add_query(
            Query {
                sql: "select * from users where id in (?, ?, ?)".to_string(),
                system: "postgresql".to_string(),
                started_at: at(2),
                duration: Duration::from_micros(1500),
            },
            Caps::default(),
            true,
        );

        to_json(
            Record::Request(Box::new(RequestRun {
                spot: spot(),
                started_at: at(0),
                duration: Duration::from_micros(12_345),
                method: "post".to_string(),
                route: Some("/password/reset/{token}".to_string()),
                path: "/password/reset/8f2c9d".to_string(),
                status: 200,
                sample_rate: 0.1,
                children,
                details,
            })),
            &test_identity("http://larabug.test"),
        )
    }

    #[test]
    fn writes_a_request_as_the_php_sdk_does() {
        let record = request(None);

        assert_eq!(record["timestamp"], "2026-12-04 16:00:00.000");
        assert_eq!(record["method"], "POST");
        assert_eq!(record["route_path"], "/password/reset/{token}");
        assert_eq!(record["duration_ms"], 12.345);
        assert_eq!(record["sample_rate"], 0.1);
        assert_eq!(record["trace_id"], "0af76519-16cd-43dd-8448-eb211c80319c");
        assert_eq!(
            record["parent_trace_id"],
            "4bf92f35-77b3-4da6-a3ce-929d0e0e4736"
        );
        assert_eq!(record["host"], "web-1");
        assert_eq!(record["release"], "1.4.2");
        assert_eq!(record["headers"], "");
        assert_eq!(record["queries"], 1);
        assert_eq!(
            record["sql"][0]["sql"],
            "select * from users where id in (...?)"
        );
        assert_eq!(record["sql"][0]["connection"], "postgresql");
        assert_eq!(record["sql"][0]["start_ms"], 2.0);
        assert_eq!(record["sql"][0]["duration_ms"], 1.5);
        assert_eq!(record["terminating_ms"], 0.0);
        assert_eq!(record["jobs_queued"], 0);
    }

    #[test]
    fn masks_a_request_as_an_error_report_is_masked() {
        let mut headers = Map::new();
        headers.insert("authorization".into(), "Bearer s3cr3t".into());
        headers.insert("cookie".into(), "session=abc".into());
        headers.insert("x-csrf-token".into(), "def".into());
        headers.insert("accept".into(), "application/json".into());

        let record = request(Some(RequestDetails {
            url: "https://shop.test/password/reset/8f2c9d?email=ada%40example.com&page=2"
                .to_string(),
            ip: "10.0.0.7".to_string(),
            user_agent: "curl/8".to_string(),
            headers,
            request_size: 12,
            response_size: 34,
            user_identifier: "7".to_string(),
        }));

        // A secret route parameter, as in an error report's URL.
        assert_eq!(record["path"], "/password/reset/***");
        // Only the names of the query parameters, never their values.
        assert_eq!(record["query_keys"], "email,page");
        let headers: Value = serde_json::from_str(record["headers"].as_str().unwrap()).unwrap();
        assert_eq!(headers["authorization"], "***");
        assert_eq!(headers["cookie"], "***");
        assert_eq!(headers["x-csrf-token"], "***");
        assert_eq!(headers["accept"], "application/json");
        assert_eq!(record["ip"], "10.0.0.7");
        assert_eq!(record["user_identifier"], "7");
        assert_eq!(record["request_size"], 12);
        assert!(!record.to_string().contains("s3cr3t"));
        assert!(!record.to_string().contains("8f2c9d"));
        assert!(!record.to_string().contains("ada%40"));
    }

    #[test]
    fn masks_a_log_line_s_message_and_fields() {
        let mut context = Map::new();
        context.insert("password".into(), "hunter2".into());
        context.insert(
            "nested".into(),
            serde_json::json!({ "api_key": "k", "order": 7 }),
        );

        let record = to_json(
            Record::Log(Box::new(LogLine {
                level: Level::ERROR,
                target: "app::billing".to_string(),
                message: "could not reach postgres://app:pa55@db/app with token=abc".to_string(),
                context,
                ids: Some(spot().ids),
                occurred_at: at(123),
            })),
            &test_identity("http://larabug.test"),
        );

        assert_eq!(record["timestamp"], "2026-12-04T16:00:00.123+00:00");
        assert_eq!(record["level"], "error");
        assert_eq!(record["channel"], "app::billing");
        assert_eq!(
            record["message"],
            "could not reach postgres://app:***@db/app with token=***"
        );
        assert_eq!(record["context"]["password"], "***");
        assert_eq!(record["context"]["nested"]["api_key"], "***");
        assert_eq!(record["context"]["nested"]["order"], 7);
        assert_eq!(record["trace_id"], "0af76519-16cd-43dd-8448-eb211c80319c");
    }

    #[test]
    fn names_a_log_line_without_a_message_by_its_target() {
        let record = to_json(
            Record::Log(Box::new(LogLine {
                level: Level::WARN,
                target: "app::orders".to_string(),
                message: "  ".to_string(),
                context: Map::new(),
                ids: None,
                occurred_at: at(0),
            })),
            &test_identity("http://larabug.test"),
        );

        assert_eq!(record["message"], "app::orders");
        assert_eq!(record["level"], "warning");
        assert_eq!(record["trace_id"], "");
    }

    #[test]
    fn writes_the_times_of_commands_tasks_and_jobs_as_the_php_sdk_does() {
        let identity = test_identity("http://larabug.test");
        let command = to_json(
            Record::Command(Box::new(CommandRun {
                spot: spot(),
                started_at: at(500),
                duration: Duration::from_millis(5),
                name: "orders:prune".to_string(),
                exit_code: -1,
                children: Children::default(),
            })),
            &identity,
        );
        assert_eq!(command["started_at"], "2026-12-04 16:00:00");
        // The server keeps exit codes of 0 and up.
        assert_eq!(command["exit_code"], 0);

        let job = to_json(
            Record::Job(Box::new(JobRun {
                spot: spot(),
                started_at: at(0),
                ended_at: at(1500),
                duration: Duration::from_millis(1500),
                name: "app::jobs::SendReceipt".to_string(),
                id: Some("01a2".to_string()),
                connection: "redis".to_string(),
                queue: "receipts".to_string(),
                attempt: 2,
                status: JobStatus::Released,
                sample_rate: 1.0,
                children: Children::default(),
            })),
            &identity,
        );
        assert_eq!(job["reserved_at"], "2026-12-04T16:00:00+00:00");
        assert_eq!(job["available_at"], "2026-12-04T16:00:01+00:00");
        assert_eq!(job["status"], "released");
        assert_eq!(job["attempts"], 2);
        assert!(job.get("completed_at").is_none());
    }

    #[test]
    fn a_batch_carries_its_type_its_records_and_their_count() {
        let identity = test_identity("http://larabug.test");
        let mut body = batch_body(Stream::Requests, vec![serde_json::json!({})], &identity);

        assert_eq!(body["type"], "requests_batch");
        assert_eq!(body["count"], 1);
        assert!(body.get("additional").is_none());
        assert_eq!(take_records(Stream::Requests, &mut body).len(), 1);
    }
}
