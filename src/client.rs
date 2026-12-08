//! The one client of the process: its queue, and capturing errors and panics
//! into it.

use std::backtrace::Backtrace;
use std::panic::PanicHookInfo;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Map, Value};

use crate::capture::{Captured, Location, Origin, Trace};
use crate::payload::Settings;
use crate::scan::ScanOutcome;
use crate::transport::{self, Endpoint, ScheduledScans, Transport};
use crate::{CargoLock, Config};

/// The client, once `init` has run.
static CLIENT: OnceLock<Client> = OnceLock::new();

/// How long the panic hook waits for its report when the process may be about
/// to end. Long enough for one request, short enough not to hold up a crash.
const WAIT_WHEN_THE_PROCESS_MAY_END: Duration = Duration::from_secs(2);

/// How long a panic the hook reported counts as already reported, when the
/// framework reports the same panic again as an error.
#[cfg_attr(not(feature = "laravel"), allow(dead_code))]
const SAME_PANIC_WINDOW: Duration = Duration::from_secs(10);

pub(crate) struct Client {
    transport: Transport,
    /// The panics the hook reported lately, by where they happened.
    #[cfg_attr(not(feature = "laravel"), allow(dead_code))]
    recent_panics: Mutex<Vec<(String, u32, Instant)>>,
}

/// Starts the client, unless it is already running.
pub(crate) fn start(config: Config) {
    let capture_panics = config.capture_panics;
    let mut started_now = false;

    CLIENT.get_or_init(|| {
        started_now = true;
        Client::new(config)
    });

    if started_now && capture_panics {
        crate::panic::install();
    }
}

pub(crate) fn get() -> Option<&'static Client> {
    CLIENT.get()
}

impl Client {
    fn new(config: Config) -> Self {
        let endpoint = Endpoint {
            url: config.dsn.server().to_string(),
            login_key: config.dsn.login_key().to_string(),
        };
        // The dependencies go out by themselves only from a release build
        // outside `local`, unless the application asked for them anyway.
        let scans = config
            .cargo_lock
            .filter(|lockfile| config.cve_scan.allows(lockfile, &config.environment))
            .map(ScheduledScans::daily);

        let settings = Settings {
            project_key: config.dsn.project_key().to_string(),
            environment: config.environment,
            release: config.release,
            host: config.host.unwrap_or_else(host_name),
        };

        Self {
            transport: Transport::start(
                endpoint,
                settings,
                config.queue_size,
                config.timeout,
                scans,
            ),
            recent_panics: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn send(&self, captured: Captured) {
        self.transport.enqueue(captured);
    }

    /// Notes that the hook reported a panic at this file and line.
    fn remember_panic(&self, location: &Location) {
        // `try_lock`: a panic hook must never wait.
        if let Ok(mut recent) = self.recent_panics.try_lock() {
            recent.retain(|(_, _, at)| at.elapsed() < SAME_PANIC_WINDOW);
            recent.push((location.file.clone(), location.line, Instant::now()));
        }
    }

    /// Whether the hook already reported a panic at this file and line, a
    /// moment ago. Forgets it, so the next panic there is reported again.
    #[cfg(feature = "laravel")]
    pub(crate) fn panic_was_reported(&self, file: &str, line: u32) -> bool {
        let Ok(mut recent) = self.recent_panics.lock() else {
            return false;
        };

        let found = recent
            .iter()
            .position(|(reported_file, reported_line, at)| {
                at.elapsed() < SAME_PANIC_WINDOW
                    && *reported_line == line
                    && crate::backtrace::display_path(reported_file)
                        == crate::backtrace::display_path(file)
            });

        match found {
            Some(index) => {
                recent.remove(index);
                true
            }
            None => false,
        }
    }
}

/// Reports an error, with the stack of the code that reports it.
pub(crate) fn report_error<E>(error: &E)
where
    E: std::error::Error + ?Sized,
{
    let Some(client) = get() else {
        return;
    };

    let (context, user) = current_context();

    client.send(Captured {
        class: std::any::type_name::<E>().to_string(),
        message: error.to_string(),
        causes: causes_of(error),
        location: None,
        trace: Trace::Unresolved(Backtrace::force_capture()),
        origin: current_origin(),
        context,
        user,
        thread: current_thread_name(),
        occurred_at: SystemTime::now(),
        trace_id: current_trace_id(),
    });
}

/// Reports a panic, from the panic hook. Runs while the thread is panicking,
/// so it must not panic itself (that would abort the process) and must not
/// wait on anything.
pub(crate) fn report_panic(info: &PanicHookInfo<'_>) {
    let Some(client) = get() else {
        return;
    };

    // A panic on the SDK's own thread is a bug in the SDK. Reporting it would
    // queue a report about the report.
    if transport::on_sdk_thread() {
        return;
    }

    let location = info.location().map(|location| Location {
        file: location.file().to_string(),
        line: location.line(),
        column: Some(location.column()),
    });

    if let Some(location) = &location {
        client.remember_panic(location);
    }

    client.send(Captured {
        class: "panic".to_string(),
        message: panic_message(info),
        causes: Vec::new(),
        location,
        trace: Trace::Unresolved(Backtrace::force_capture()),
        // The work it happened in is read from the SDK's own record of it,
        // which never waits on a lock. The application's context values are
        // not read here: the panic may have happened while they were locked.
        origin: current_origin(),
        context: Map::new(),
        user: None,
        thread: current_thread_name(),
        occurred_at: SystemTime::now(),
        trace_id: current_trace_id(),
    });

    // Usually the report is sent in the background while the application
    // carries on. But a panic on the main thread that nothing catches ends the
    // program, and with `panic = "abort"` every panic does, before the SDK's
    // thread gets to send anything. So in those two cases the hook waits for
    // the report, for a moment at most.
    if cfg!(panic = "abort") || on_the_main_thread() {
        client.transport.flush(WAIT_WHEN_THE_PROCESS_MAY_END);
    }
}

/// Whether this is the thread `main` runs on, which Rust names `main`.
fn on_the_main_thread() -> bool {
    std::thread::current().name() == Some("main")
}

/// What became of a test report.
#[cfg_attr(not(feature = "laravel"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TestOutcome {
    /// The SDK is not running, so there is nothing to test.
    NotRunning,
    /// LaraBug accepted the report.
    Accepted,
    /// LaraBug answered with this status instead of accepting it.
    Refused(u16),
    /// No answer came back: the server is unreachable, or too slow.
    NoAnswer,
    /// The report was never sent, because the queue is full or LaraBug asked
    /// the SDK to pause a moment ago.
    NotSent,
}

/// Sends a test report and waits to see what LaraBug makes of it.
#[cfg_attr(not(feature = "laravel"), allow(dead_code))]
pub(crate) fn send_test_report(wait: Duration) -> TestOutcome {
    use std::sync::atomic::Ordering;

    let Some(client) = get() else {
        return TestOutcome::NotRunning;
    };

    let counters = client.transport.counters();
    let sent_before = counters.sent.load(Ordering::SeqCst);
    let failed_before = counters.failed.load(Ordering::SeqCst);

    // The time makes each test report its own, or the second one within a
    // minute would be held back as a repeat of the first.
    let now = SystemTime::now();
    let seconds = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|time| time.as_secs())
        .unwrap_or_default();

    let queued = client.transport.enqueue(Captured {
        class: "larabug::TestReport".to_string(),
        message: format!("This is a test report from the LaraBug SDK for Rust ({seconds})"),
        causes: Vec::new(),
        location: None,
        trace: Trace::None,
        origin: current_origin(),
        context: Map::new(),
        user: None,
        thread: current_thread_name(),
        occurred_at: now,
        trace_id: None,
    });

    if !queued {
        return TestOutcome::NotSent;
    }

    client.transport.flush(wait);

    if counters.sent.load(Ordering::SeqCst) > sent_before {
        return TestOutcome::Accepted;
    }

    if counters.failed.load(Ordering::SeqCst) == failed_before {
        return TestOutcome::NotSent;
    }

    match counters.last_status.load(Ordering::SeqCst) {
        0 => TestOutcome::NoAnswer,
        status => TestOutcome::Refused(status),
    }
}

/// Sends the dependencies in this lockfile now, from the SDK's thread, and
/// waits up to `wait` for what LaraBug made of them. For the `larabug:scan`
/// command: it sends whatever the build and the environment, since running
/// the command is asking for it.
#[cfg_attr(not(feature = "laravel"), allow(dead_code))]
pub(crate) fn scan_now(lockfile: CargoLock, wait: Duration) -> ScanOutcome {
    match get() {
        Some(client) => client.transport.scan_now(lockfile, wait),
        None => ScanOutcome::NotRunning,
    }
}

/// The message a panic was raised with. `panic!` with a plain string carries
/// a `&str`, and with arguments a `String`. Anything else, from
/// `std::panic::panic_any`, has no message to read.
fn panic_message(info: &PanicHookInfo<'_>) -> String {
    let payload = info.payload();

    payload
        .downcast_ref::<&str>()
        .map(|message| (*message).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "Box<dyn Any>".to_string())
}

/// Waits for the queue. See [`crate::flush`].
pub(crate) fn flush(timeout: Duration) -> bool {
    match get() {
        Some(client) => client.transport.flush(timeout),
        None => true,
    }
}

/// The messages of the errors that caused this one, outermost first.
pub(crate) fn causes_of<E>(error: &E) -> Vec<String>
where
    E: std::error::Error + ?Sized,
{
    let mut causes = Vec::new();
    let mut source = error.source();

    // Bounded, in case an error is its own cause somewhere down the chain.
    while let Some(cause) = source
        && causes.len() < 20
    {
        causes.push(cause.to_string());
        source = cause.source();
    }

    causes
}

/// The work being done on this thread, as far as the SDK can tell.
pub(crate) fn current_origin() -> Origin {
    #[cfg(feature = "laravel")]
    return crate::laravel::current_origin();

    #[cfg(not(feature = "laravel"))]
    Origin::Unknown
}

/// The trace of the work being done on this thread, as far as the SDK can
/// tell. Read without waiting, since this also runs in the panic hook.
pub(crate) fn current_trace_id() -> Option<String> {
    #[cfg(feature = "laravel")]
    return crate::laravel::current_trace_id();

    #[cfg(not(feature = "laravel"))]
    None
}

/// The values the application attached to the work at hand, and the user,
/// as far as the SDK can tell.
pub(crate) fn current_context() -> (Map<String, Value>, Option<Value>) {
    #[cfg(feature = "laravel")]
    return crate::laravel::current_context();

    #[cfg(not(feature = "laravel"))]
    (Map::new(), None)
}

pub(crate) fn current_thread_name() -> Option<String> {
    std::thread::current().name().map(str::to_string)
}

/// The machine's name. Read once, when the SDK starts.
pub(crate) fn host_name() -> String {
    let from_environment = ["HOSTNAME", "COMPUTERNAME"].iter().find_map(|name| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    });

    let from_file = || {
        std::fs::read_to_string("/etc/hostname")
            .ok()
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
    };

    let from_command = || {
        std::process::Command::new("hostname")
            .output()
            .ok()
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
    };

    from_environment
        .or_else(from_file)
        .or_else(from_command)
        .unwrap_or_else(|| "unknown".to_string())
}
