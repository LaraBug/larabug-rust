//! The one client of the process: its queue, and capturing errors and panics
//! into it.

use std::backtrace::Backtrace;
use std::panic::PanicHookInfo;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Map, Value};

use crate::Config;
use crate::capture::{Captured, Location, Origin, Trace};
use crate::payload::Settings;
use crate::transport::{self, Endpoint, Transport};

/// The client, once `init` has run.
static CLIENT: OnceLock<Client> = OnceLock::new();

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
        let settings = Settings {
            project_key: config.dsn.project_key().to_string(),
            environment: config.environment,
            release: config.release,
            host: config.host.unwrap_or_else(host_name),
        };

        Self {
            transport: Transport::start(endpoint, settings, config.queue_size, config.timeout),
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
    });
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
fn host_name() -> String {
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
