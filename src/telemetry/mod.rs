//! Telemetry for Laravel Rust: requests with their queries, cache calls,
//! outgoing requests and mail, queue jobs, commands, scheduled tasks and
//! logs, sent to LaraBug in the batches the PHP SDK sends.
//!
//! Behind the `telemetry` Cargo feature, which `laravel` turns on, and on
//! until `LB_TELEMETRY=false`.
//!
//! Where each stream comes from:
//!
//! - Requests, jobs and commands: the framework's own OpenTelemetry spans.
//!   The SDK installs a tracer provider with the framework and a span
//!   processor on it (`spans.rs`), which folds each request's queries, cache
//!   calls, outgoing requests and mail into one record.
//! - A job's outcome (released, retrying, failed for good) and scheduled
//!   tasks: the framework's events (`events.rs`), since the spans only say
//!   failed or not, and a skipped task has no span at all.
//! - Logs: a `tracing` layer (`logs.rs`), since the framework exports no
//!   OpenTelemetry logs.
//!
//! Every record goes into a bounded queue, and the SDK's telemetry thread
//! (`sender.rs`) builds the JSON and posts the batches. The application never
//! waits on LaraBug, and a full queue drops records rather than growing.

mod events;
mod exporter;
mod logs;
mod normalise;
mod records;
mod sender;
mod spans;
mod time;
pub(crate) mod trace;

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use opentelemetry::trace::SpanId;
use opentelemetry_sdk::trace::SdkTracerProvider;

pub(crate) use events::listen;
pub(crate) use logs::LogLayer;
use records::Record;
pub(crate) use records::{Caps, RequestDetails};
use sender::Sender;

/// Which streams are sent, and how much of each.
#[derive(Debug, Clone)]
pub(crate) struct Settings {
    pub requests: bool,
    /// The share of requests sent, decided per trace before its children are
    /// kept, so an unsampled request costs only its counts.
    pub request_sample_rate: f64,
    /// The share of the unsampled requests that are sent anyway when they
    /// end in a `5xx`.
    pub request_exception_sample_rate: f64,
    pub caps: Caps,
    pub jobs: bool,
    /// The share of completed first attempts sent. Retries, released and
    /// failed attempts are always sent.
    pub job_sample_rate: f64,
    pub commands: bool,
    pub scheduled_tasks: bool,
    pub batch: BatchSettings,
}

/// How records are batched.
#[derive(Debug, Clone)]
pub(crate) struct BatchSettings {
    pub request_batch_size: usize,
    pub job_batch_size: usize,
    pub command_batch_size: usize,
    pub scheduled_task_batch_size: usize,
    pub log_batch_size: usize,
    /// How long a record waits for its batch to fill before the batch is
    /// posted anyway.
    pub interval: Duration,
    /// How many records may wait for the thread. More are dropped.
    pub queue_size: usize,
    /// How long one post may take.
    pub timeout: Duration,
}

impl BatchSettings {
    fn size(&self, stream: records::Stream) -> usize {
        use records::Stream;

        let size = match stream {
            Stream::Requests => self.request_batch_size,
            Stream::Jobs => self.job_batch_size,
            Stream::Commands => self.command_batch_size,
            Stream::ScheduledTasks => self.scheduled_task_batch_size,
            Stream::Logs => self.log_batch_size,
        };

        size.clamp(1, stream.most_per_batch())
    }
}

/// Where batches go, and what every record says about the application.
#[derive(Debug, Clone)]
pub(crate) struct Identity {
    pub url: String,
    pub login_key: String,
    pub project_key: String,
    pub environment: String,
    pub release: Option<String>,
    pub host: String,
}

/// The paths whose requests are never sent: the PHP SDK's defaults that
/// apply to a Laravel Rust application. The framework's health route has no
/// span at all.
const IGNORED_PATHS: [&str; 2] = ["/up", "/health"];

/// The commands that are never sent, the PHP SDK's list: long running
/// workers, the scheduler itself, and the SDK's own commands.
const IGNORED_COMMANDS: [&str; 9] = [
    "schedule:run",
    "schedule:finish",
    "schedule:work",
    "queue:work",
    "queue:listen",
    "serve",
    "list",
    "tinker",
    "help",
];

/// The running telemetry, shared by the processor, the log layer, the event
/// listeners and the middleware.
#[derive(Debug, Clone)]
pub(crate) struct Telemetry {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    settings: Settings,
    sender: Sender,
    /// How each job attempt ended, from the framework's `JobProcessed`
    /// event, by the job's id and attempt, until the attempt's span ends.
    outcomes: Mutex<HashMap<String, JobOutcome>>,
    /// What the middleware saw of each request, by the request span's id,
    /// until the span ends.
    details: Mutex<HashMap<SpanId, RequestDetails>>,
}

/// How a job attempt ended, as far as the SDK needs to know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JobOutcome {
    Completed,
    /// Released by the job itself, or failed and to be retried.
    Released,
    Failed,
    /// Replaced by a later dispatch without running. Not sent.
    Skipped,
}

/// The most outcomes and request details kept waiting for their span. Only
/// reached when spans never end; then the oldest are not worth keeping.
const MOST_WAITING: usize = 10_000;

/// The telemetry of this process, once it started.
static TELEMETRY: OnceLock<Telemetry> = OnceLock::new();

/// The running telemetry, if it is on.
pub(crate) fn get() -> Option<&'static Telemetry> {
    TELEMETRY.get()
}

/// Starts the telemetry thread and returns the tracer provider to give the
/// framework, with the SDK's processor on it, and the application's own
/// exporter too when it configured one.
pub(crate) fn start(
    settings: Settings,
    identity: Identity,
    app_config: &laravel::config::Config,
) -> SdkTracerProvider {
    let telemetry = TELEMETRY
        .get_or_init(|| {
            let sender = Sender::start(identity, settings.batch.clone());
            Telemetry {
                inner: Arc::new(Inner {
                    settings,
                    sender,
                    outcomes: Mutex::new(HashMap::new()),
                    details: Mutex::new(HashMap::new()),
                }),
            }
        })
        .clone();

    exporter::provider(spans::FoldingProcessor::new(telemetry), app_config)
}

/// A telemetry for tests, whose records come out of the returned receiver.
#[cfg(test)]
pub(crate) fn for_tests(
    settings: Settings,
) -> (Telemetry, std::sync::mpsc::Receiver<sender::Message>) {
    let (sender, receiver) = Sender::capture(10_000);
    let telemetry = Telemetry {
        inner: Arc::new(Inner {
            settings,
            sender,
            outcomes: Mutex::new(HashMap::new()),
            details: Mutex::new(HashMap::new()),
        }),
    };

    (telemetry, receiver)
}

/// Settings for tests: every stream on, everything kept.
#[cfg(test)]
pub(crate) fn test_settings() -> Settings {
    Settings {
        requests: true,
        request_sample_rate: 1.0,
        request_exception_sample_rate: 1.0,
        caps: Caps::default(),
        jobs: true,
        job_sample_rate: 1.0,
        commands: true,
        scheduled_tasks: true,
        batch: BatchSettings {
            request_batch_size: 100,
            job_batch_size: 50,
            command_batch_size: 20,
            scheduled_task_batch_size: 20,
            log_batch_size: 50,
            interval: Duration::from_secs(10),
            queue_size: 10_000,
            timeout: Duration::from_secs(5),
        },
    }
}

/// The identity of the test application.
#[cfg(test)]
pub(crate) fn test_identity(url: &str) -> Identity {
    Identity {
        url: url.to_string(),
        login_key: "login-key".to_string(),
        project_key: "project-key".to_string(),
        environment: "testing".to_string(),
        release: Some("1.4.2".to_string()),
        host: "web-1".to_string(),
    }
}

/// Posts the telemetry and the error reports that are waiting, both at once,
/// until `deadline`. Returns whether everything went out in time.
pub(crate) fn flush_with_reports(deadline: std::time::Instant) -> bool {
    let telemetry = get().map(|telemetry| telemetry.inner.sender.start_flush(deadline));
    let reports =
        crate::client::flush(deadline.saturating_duration_since(std::time::Instant::now()));

    let telemetry = telemetry.is_none_or(|flushing| flushing.wait(deadline));

    reports && telemetry
}

impl Telemetry {
    /// A telemetry with this sender, for tests that post for real.
    #[cfg(test)]
    pub(crate) fn with_sender(settings: Settings, sender: Sender) -> Self {
        Self {
            inner: Arc::new(Inner {
                settings,
                sender,
                outcomes: Mutex::new(HashMap::new()),
                details: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub(crate) fn settings(&self) -> &Settings {
        &self.inner.settings
    }

    pub(crate) fn send(&self, record: Record) {
        self.inner.sender.send(record);
    }

    pub(crate) fn note_dropped(&self, count: u64) {
        self.inner
            .sender
            .counters
            .dropped
            .fetch_add(count, Ordering::Relaxed);
    }

    pub(crate) fn flush(&self, timeout: Duration) -> bool {
        self.inner.sender.flush(timeout)
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn counters(&self) -> &sender::Counters {
        &self.inner.sender.counters
    }

    /// Notes how a job attempt ended, until its span ends.
    pub(crate) fn note_job_outcome(&self, job_id: &str, attempt: u32, outcome: JobOutcome) {
        let mut outcomes = self
            .inner
            .outcomes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if outcomes.len() >= MOST_WAITING {
            outcomes.clear();
        }
        outcomes.insert(format!("{job_id}:{attempt}"), outcome);
    }

    fn take_job_outcome(&self, job_id: &str, attempt: u32) -> Option<JobOutcome> {
        self.inner
            .outcomes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&format!("{job_id}:{attempt}"))
    }

    /// Keeps what the middleware saw of a request until its span ends.
    pub(crate) fn note_request_details(&self, span: SpanId, details: RequestDetails) {
        let mut waiting = self
            .inner
            .details
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if waiting.len() >= MOST_WAITING {
            waiting.clear();
        }
        waiting.insert(span, details);
    }

    fn take_request_details(&self, span: SpanId) -> Option<RequestDetails> {
        self.inner
            .details
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&span)
    }

    /// Whether the request with this LaraBug trace id is sampled, as the
    /// processor will decide it, so the middleware only collects the details
    /// of a request that will be sent.
    pub(crate) fn samples_request(&self, trace_id: &str) -> bool {
        let settings = self.settings();
        settings.requests
            && trace::roll_of_id(trace_id)
                .is_none_or(|roll| kept(roll, settings.request_sample_rate))
    }

    /// Whether the queries, cache calls and outgoing requests of a piece of
    /// work are kept in detail, decided by its roll, the same way for every
    /// span of it. Mail is always kept: it is rare, and jobs and
    /// commands send it too.
    fn keeps_detail(&self, roll: f64) -> bool {
        let settings = self.settings();
        settings.requests && kept(roll, settings.request_sample_rate)
    }
}

/// Whether a value chosen evenly between 0 and 1 is kept at this rate.
fn kept(roll: f64, rate: f64) -> bool {
    rate >= 1.0 || (rate > 0.0 && roll < rate)
}

/// A rate as the PHP SDK sends it: anything outside (0, 1] counts as 1.
fn reported_rate(rate: f64) -> f64 {
    if rate > 0.0 && rate <= 1.0 { rate } else { 1.0 }
}

/// Whether a path is one whose requests are never sent.
fn is_ignored_path(path: &str) -> bool {
    IGNORED_PATHS.iter().any(|ignored| {
        path == *ignored
            || path
                .strip_prefix(ignored)
                .is_some_and(|rest| rest.starts_with('/') || *ignored == "/health")
    })
}

/// Whether a command is one that is never sent.
fn is_ignored_command(name: &str) -> bool {
    IGNORED_COMMANDS.contains(&name) || name.starts_with("larabug:") || name.starts_with("horizon")
}

/// When a time is, as now, for records built from events.
fn now() -> SystemTime {
    SystemTime::now()
}
