//! The service provider for Laravel Rust, behind the `laravel` feature.
//!
//! Register it in `src/app.rs`:
//!
//! ```ignore
//! Application::configure()
//!     .with_providers(|providers| {
//!         providers.add(larabug::laravel::LaraBugServiceProvider);
//!     })
//! ```
//!
//! and set the DSN in `.env`, the same one the PHP SDK reads:
//!
//! ```ini
//! LB_DSN=https://login-key:project-key@www.larabug.com/api/log
//! ```
//!
//! From then on, every failure the framework reports arrives in LaraBug: an
//! error a handler returns with a `5xx` status, a panic in a handler, a job
//! that failed for good, a scheduled task that failed, and anything passed to
//! `laravel::report`. Each says what it came from: the request's method,
//! path, route and id, the job's name, queue and attempt, or the task.
//!
//! Like the PHP SDK, it only reports in the environments listed in
//! `LB_ENVIRONMENTS` (comma separated), which defaults to `production`.
//!
//! To check the setup, run the application's `larabug:test` command. It sends
//! a test report and says whether LaraBug accepted it.
//!
//! # Dependencies
//!
//! LaraBug checks the application's dependencies for known vulnerabilities
//! when it has them. Build the application's `Cargo.lock` into its binary in
//! `src/app.rs`:
//!
//! ```ignore
//! .with_config(|config, _| {
//!     config.section_mut::<larabug::laravel::LaraBugConfig>().cargo_lock = Some(larabug::cargo_lock!());
//! })
//! ```
//!
//! The SDK then sends the packages in it once when the application starts and
//! once a day while it runs, from its own thread, but only from a release
//! build outside the `local` environment. `LB_CVE_ENABLED=false` turns it off,
//! `LB_CVE_ENABLED=true` sends from any build. The `larabug:scan` command
//! sends them right away and says what LaraBug made of them.
//!
//! # Settings
//!
//! | Variable | What it sets | Default |
//! | --- | --- | --- |
//! | `LB_DSN` | Where to report. Nothing is reported without it. | none |
//! | `LB_ENVIRONMENTS` | The environments (`APP_ENV`) to report in, comma separated. | `production` |
//! | `LB_RELEASE` | The application's version, shown with each report. | none |
//! | `LB_CAPTURE_PANICS` | Whether the SDK installs its panic hook. | `true` |
//! | `LB_TELEMETRY` | Whether requests, with their queries, cache calls and outgoing requests, are sent as telemetry. | `false` |
//! | `LB_CVE_ENABLED` | Whether the dependencies are sent: `false` never, `true` from any build. | release builds outside `local` |
//!
//! To keep an error type out of LaraBug, use the framework's own
//! `errors.dont_report::<E>()`, which keeps it from every reporter.
//!
//! # How it finds out what an error came from
//!
//! Laravel runs each request, job, scheduled task and command inside a
//! `tracing` span that names it. The provider adds a small `tracing` layer
//! that keeps those names for the thread that is working on them, and the
//! reporter and the panic hook read them from there. A middleware of the
//! provider, [`record_request`], adds the request's URL, address and headers.
//! Secret headers, query parameters and route parameters are masked before
//! anything is sent.
//!
//! # Panics
//!
//! Laravel catches a panic in a handler, a job or a task and reports it as an
//! error, but by then the stack of where it happened is gone. So the SDK
//! installs a panic hook, which reports the panic with its stack, and skips
//! the copy the framework reports a moment later. With `LB_CAPTURE_PANICS=false`
//! the hook is not installed, and a panic is reported with only its file and
//! line.
//!
//! # The user
//!
//! The framework does not tell a reporter who is signed in. Add the user to
//! the context in a middleware of the `web` group, and the SDK sends it as the
//! report's user:
//!
//! ```ignore
//! #[middleware]
//! pub async fn identify_user(auth: Auth<User>, request: Request, next: Next) -> laravel::Result<Response> {
//!     if let Some(user) = auth.user().await? {
//!         laravel::context::add("user", serde_json::json!({ "id": user.id, "email": user.email }));
//!     }
//!
//!     Ok(next.run(request).await)
//! }
//! ```

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use laravel::config::{Config as AppConfig, Env, Section};
use laravel::console::{Console, clap};
use laravel::container::{Container, Registrar};
use laravel::context::Context;
use laravel::foundation::ServiceProvider;
use laravel::http::{HeaderMap, Next, Request, Response, middleware};
use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::{Context as LayerContext, Layer};
use tracing_subscriber::registry::LookupSpan;

use crate::capture::{Captured, Location, Origin, Trace};
use crate::client::{self, TestOutcome};
use crate::telemetry::{self, TraceId};
use crate::scan::{self, ScanOutcome};
use crate::{CargoLock, CveScan, Dsn};

/// Registers LaraBug with a Laravel Rust application. See the [module](self).
#[derive(Debug)]
pub struct LaraBugServiceProvider;

/// The provider's configuration section, read from the environment. An
/// application may change it in `with_config`:
///
/// ```ignore
/// .with_config(|config, _| {
///     config.section_mut::<larabug::laravel::LaraBugConfig>().release = Some("1.4.2".into());
/// })
/// ```
#[derive(Debug, Clone)]
pub struct LaraBugConfig {
    /// Where to report, from `LB_DSN`. Nothing is reported without one.
    pub dsn: Option<Dsn>,
    /// The environments (`APP_ENV`) to report in, from `LB_ENVIRONMENTS`.
    /// Defaults to `production`.
    pub environments: Vec<String>,
    /// The application's version, from `LB_RELEASE`.
    pub release: Option<String>,
    /// Whether the SDK installs its panic hook, from `LB_CAPTURE_PANICS`. On
    /// by default. Without the hook, a panic the framework catches is still
    /// reported, with its file and line but without its stack.
    pub capture_panics: bool,
    /// Whether requests are sent as telemetry, from `LB_TELEMETRY`. Off by
    /// default while LaraBug's side of it is a spike.
    pub telemetry: bool,
    /// The application's `Cargo.lock`, built into the binary with
    /// [`cargo_lock!`](crate::cargo_lock) in `with_config`. When it is set,
    /// the SDK sends the packages in it to LaraBug, which checks them for
    /// known vulnerabilities. None by default.
    pub cargo_lock: Option<CargoLock>,
    /// Whether the packages are sent by themselves, from `LB_CVE_ENABLED`.
    /// See [`CveScan`].
    pub cve_scan: CveScan,
    /// Whether `LB_DSN` was set to something that is not a DSN, so the
    /// provider can say so once the log is there to say it in.
    invalid_dsn: bool,
}

impl ServiceProvider for LaraBugServiceProvider {
    fn config(&self, config: &mut AppConfig, env: &Env) {
        // Read as text and parsed here, rather than by `env.get::<Dsn>`: the
        // framework quotes an invalid value in its startup error, and a DSN
        // holds the keys.
        let raw_dsn = env.get::<String>("LB_DSN");
        let dsn = raw_dsn.as_deref().and_then(|dsn| dsn.parse::<Dsn>().ok());

        let environments = env
            .get::<String>("LB_ENVIRONMENTS")
            .map(|list| {
                list.split(',')
                    .map(|name| name.trim().to_string())
                    .filter(|name| !name.is_empty())
                    .collect()
            })
            .unwrap_or_else(|| vec!["production".to_string()]);

        config.set(LaraBugConfig {
            invalid_dsn: raw_dsn.is_some() && dsn.is_none(),
            dsn,
            environments,
            release: env.get::<String>("LB_RELEASE"),
            capture_panics: env.get::<bool>("LB_CAPTURE_PANICS").unwrap_or(true),
            telemetry: env.get::<bool>("LB_TELEMETRY").unwrap_or(false),
            cargo_lock: None,
            cve_scan: CveScan::from_setting(env.get::<bool>("LB_CVE_ENABLED")),
        });
    }

    fn register(&self, app: &mut Registrar) {
        // Always there, also when LaraBug is off, since saying why it is off
        // is half of what the command is for.
        app.commands().add::<TestCommand>();
        app.commands().add::<ScanCommand>();

        let settings = app.config().section::<LaraBugConfig>().clone();
        let environment = app.config().app.env.to_string();

        let Some(dsn) = settings.dsn else {
            return;
        };

        if !settings.environments.contains(&environment) {
            return;
        }

        let batch_settings = telemetry::BatchSettings {
            url: dsn.server().to_string(),
            login_key: dsn.login_key().to_string(),
            project_key: dsn.project_key().to_string(),
            environment: environment.clone(),
            release: settings.release.clone(),
            host: client::host_name(),
            batch_size: 100,
            interval: Duration::from_secs(5),
            queue_size: 10_000,
        };

        let mut config = crate::Config::new(dsn);
        config.environment = environment;
        config.release = settings.release;
        config.capture_panics = settings.capture_panics;
        config.cargo_lock = settings.cargo_lock;
        config.cve_scan = settings.cve_scan;

        // Starts the queue's thread and, unless it is turned off, the panic
        // hook. The framework
        // installed its own panic hook before any provider ran, so the SDK's
        // runs first and sees every panic, including the ones the framework
        // catches.
        client::start(config);

        // Only the framework's spans, at the levels it opens them at. Without
        // a filter a layer asks for every span and event of every library at
        // every level, and `tracing` then builds each of them for nothing.
        app.logging()
            .layer(WorkLayer.with_filter(filter_fn(|metadata| {
                metadata.is_span() && metadata.target().starts_with("laravel")
            })));

        if settings.telemetry {
            app.logging()
                .layer(
                    telemetry::start(batch_settings).with_filter(filter_fn(|metadata| {
                        metadata.is_span()
                            && metadata.target().starts_with("laravel")
                            && *metadata.level() <= tracing::Level::DEBUG
                    })),
                );
        }
        app.errors().report_all(report);
        app.middleware().append(record_request);

        // Dropped when the application shuts down, which gives the reports of
        // a short command, such as `schedule:run`, the time to go out.
        app.singleton(async |_| Ok(FlushOnExit));
    }

    async fn boot(&self, app: &Container) -> laravel::Result<()> {
        if app.config().section::<LaraBugConfig>().invalid_dsn {
            tracing::warn!(target: "larabug", "LB_DSN is not a valid DSN, so LaraBug is not reporting");
        }

        if client::get().is_some() {
            // Built now, so it exists to be dropped at shutdown. Not being
            // able to build it only costs the flush.
            let _ = app.resolve::<FlushOnExit>().await;
        }

        Ok(())
    }
}

/// Waits for the queue when the application shuts down.
struct FlushOnExit;

impl Drop for FlushOnExit {
    fn drop(&mut self) {
        client::flush(Duration::from_secs(2));
    }
}

/// The `larabug:test` command.
///
/// Send a test report to LaraBug, to check that this application is set up.
#[derive(Debug, clap::Parser)]
#[command(name = "larabug:test")]
pub struct TestCommand;

#[laravel::console::command]
impl TestCommand {
    async fn handle(self, console: &mut Console, settings: Section<LaraBugConfig>) -> u8 {
        let environment = laravel::config().app.env.to_string();

        if settings.invalid_dsn {
            console.error("LB_DSN is set, but it is not a valid DSN.");
            console.line("It looks like https://login-key:project-key@www.larabug.com/api/log.");
            return 1;
        }

        let Some(dsn) = &settings.dsn else {
            console.error("LB_DSN is not set, so LaraBug is not reporting.");
            console.line("Copy the DSN of your application from LaraBug into your .env file.");
            return 1;
        };

        if !settings.environments.contains(&environment) {
            console.error(format!(
                "LaraBug does not report in the `{environment}` environment."
            ));
            console.line(format!(
                "It reports in: {}. Add `{environment}` to LB_ENVIRONMENTS to report here too.",
                settings.environments.join(", ")
            ));
            return 1;
        }

        console.line(format!("Sending a test report to {}...", dsn.server()));

        match client::send_test_report(Duration::from_secs(10)) {
            TestOutcome::Accepted => {
                console.success(
                    "LaraBug accepted the test report. It is in your application's issues.",
                );
                0
            }
            TestOutcome::Refused(status) => {
                console.error(format!("LaraBug answered with status {status}."));
                console.line(match status {
                    401 => "The keys in LB_DSN are not accepted. Copy the DSN from LaraBug again.",
                    403 => {
                        "The Rust SDK is in beta and is not enabled for this account yet, or this application does not accept errors."
                    }
                    402 => "The plan's limit is reached, or the application is deactivated.",
                    404 => "The DSN's address is not a LaraBug endpoint. It ends in /api/log.",
                    422 => "The account is not verified, or the report was not understood.",
                    429 => "Too many requests. Wait a minute and run the command again.",
                    _ => "See the status for what went wrong.",
                });
                1
            }
            TestOutcome::NoAnswer => {
                console.error("LaraBug did not answer.");
                console.line("Check that this machine can reach the address in LB_DSN.");
                1
            }
            TestOutcome::NotSent => {
                console.error("The test report was not sent.");
                console.line(
                    "LaraBug asked the SDK to pause a moment ago. Wait a minute and try again.",
                );
                1
            }
            TestOutcome::NotRunning => {
                console.error("LaraBug is not running in this application.");
                1
            }
        }
    }
}

/// The `larabug:scan` command.
///
/// Send this application's dependencies to LaraBug, to check them for known
/// vulnerabilities.
#[derive(Debug, clap::Parser)]
#[command(name = "larabug:scan")]
pub struct ScanCommand {
    /// The Cargo.lock to send. Defaults to the one built into the
    /// application, or else Cargo.lock in the current directory.
    #[arg(long, value_name = "PATH")]
    lock: Option<PathBuf>,
}

#[laravel::console::command]
impl ScanCommand {
    async fn handle(self, console: &mut Console, settings: Section<LaraBugConfig>) -> u8 {
        if settings.cve_scan == CveScan::Off {
            console.error("Sending the dependencies is turned off with LB_CVE_ENABLED=false.");
            return 1;
        }

        if client::get().is_none() {
            console
                .error("LaraBug is not running in this application. Run larabug:test to see why.");
            return 1;
        }

        // The one built into the application, which is what it was built
        // with, unless another is asked for. Without either, the one in the
        // current directory, as in CI or a deploy script.
        let lockfile = match (&self.lock, &settings.cargo_lock) {
            (None, Some(embedded)) => embedded.clone(),
            (path, _) => {
                let path = path.clone().unwrap_or_else(|| PathBuf::from("Cargo.lock"));

                match CargoLock::read(&path) {
                    Ok(lockfile) => lockfile,
                    Err(error) => {
                        console.error(format!("{} can't be read: {error}", path.display()));
                        if self.lock.is_none() {
                            console.line(
                                "Build it into the application with larabug::cargo_lock!(), or pass --lock.",
                            );
                        }
                        return 1;
                    }
                }
            }
        };

        let packages = scan::build(lockfile.text(), "", "")
            .map(|scan| scan.package_count)
            .unwrap_or_default();

        console.line(format!("Sending {packages} packages to LaraBug..."));

        match client::scan_now(lockfile, Duration::from_secs(30)) {
            ScanOutcome::Queued => {
                console.success(
                    "LaraBug is checking them. Vulnerabilities appear in your application's issues.",
                );
                0
            }
            ScanOutcome::Unchanged => {
                console.success(
                    "LaraBug had the same Cargo.lock less than a day ago, so it skipped this one.",
                );
                0
            }
            ScanOutcome::Accepted => {
                console.success("LaraBug accepted them.");
                0
            }
            ScanOutcome::Skipped { reason, message } => {
                console
                    .warn(message.unwrap_or_else(|| format!("LaraBug skipped them ({reason}).")));
                0
            }
            ScanOutcome::Refused { status, message } => {
                console.error(format!("LaraBug answered with status {status}."));
                console.line(match status {
                    // LaraBug says which: the application's setting, or the
                    // account's Rust beta.
                    403 => message.unwrap_or_else(|| {
                        "CVE scanning is not enabled for this application, or Rust is not enabled for this account yet.".to_string()
                    }),
                    402 => "The plan's limit is reached, or the application is deactivated.".to_string(),
                    422 => format!(
                        "LaraBug did not take the payload: {}. A LaraBug that does not know Cargo.lock yet answers this.",
                        message.as_deref().unwrap_or("no reason given")
                    ),
                    _ => message.unwrap_or_else(|| "See the status for what went wrong.".to_string()),
                });
                1
            }
            ScanOutcome::NothingToSend => {
                console.error("The Cargo.lock has no packages in it.");
                1
            }
            ScanOutcome::NoAnswer => {
                console.error("LaraBug did not answer.");
                console.line("Check that this machine can reach the address in LB_DSN.");
                1
            }
            ScanOutcome::NotSent => {
                console.error("The dependencies were not sent.");
                console.line(
                    "LaraBug asked the SDK to pause a moment ago. Wait a minute and try again.",
                );
                1
            }
            ScanOutcome::NotRunning => {
                console.error(
                    "LaraBug is not running in this application. Run larabug:test to see why.",
                );
                1
            }
        }
    }
}

/// The middleware that notes a request's URL, address and headers, so a
/// report about the request can carry them. The provider adds it to the
/// global middleware. Nothing is sent from here, and secrets are masked when a
/// report is built.
#[middleware]
pub async fn record_request(request: Request, next: Next) -> Response {
    note_request(&request);

    next.run(request).await
}

/// Keeps the request's details with the request's span.
fn note_request(request: &Request) {
    let Some(work) = innermost_work() else {
        return;
    };

    // `try_lock`, as everywhere a request is being served: never wait.
    if let Ok(mut work) = work.try_lock() {
        work.request = Some(RequestDetails {
            url: request.full_url(),
            ip: request.ip().to_string(),
            headers: request.headers().clone(),
        });
    }
}

/// What the middleware saw of a request.
#[derive(Debug)]
struct RequestDetails {
    url: String,
    ip: String,
    headers: HeaderMap,
}

impl RequestDetails {
    /// The headers by name. A header that came several times is joined, the
    /// way HTTP reads it.
    fn headers_as_json(&self) -> Map<String, Value> {
        let most_headers = 100;
        let longest_value = 2000;
        let mut headers: Map<String, Value> = Map::new();

        for (name, value) in self.headers.iter().take(most_headers) {
            let value: String = value
                .to_str()
                .unwrap_or("(not text)")
                .chars()
                .take(longest_value)
                .collect();

            match headers.get_mut(name.as_str()) {
                Some(Value::String(existing)) => {
                    existing.push_str(", ");
                    existing.push_str(&value);
                }
                _ => {
                    headers.insert(name.as_str().to_string(), value.into());
                }
            }
        }

        headers
    }
}

/// The reporter the framework calls with every failure. Runs inside the
/// request, job or task that failed, on its thread.
fn report(error: &laravel::Error) {
    let Some(client) = client::get() else {
        return;
    };

    let is_panic = error.type_name().ends_with("errors::panic::Panic");

    // A caught panic: the SDK's panic hook reported it already, with the
    // stack of where it happened, which this error no longer has.
    if is_panic
        && let Some(location) = panic_location(error)
        && client.panic_was_reported(&location.file, location.line)
    {
        return;
    }

    let mut chain = error.chain().map(|cause| cause.to_string());
    let message = chain.next().unwrap_or_default();
    let (context, user) = current_context();

    // The stack where the error was created, which Laravel only keeps when
    // `RUST_BACKTRACE` or `RUST_LIB_BACKTRACE` is set. Formatting it is slow,
    // so the error is handed to the SDK's thread to do it there.
    let trace = if error.backtrace().is_some() {
        let error = error.clone();
        Trace::Deferred(Box::new(move || error.backtrace().map(ToString::to_string)))
    } else {
        Trace::None
    };

    client.send(Captured {
        class: if is_panic {
            "panic".to_string()
        } else {
            error.type_name().to_string()
        },
        message,
        causes: chain.collect(),
        location: if is_panic {
            panic_location(error)
        } else {
            error.location().map(|location| Location {
                file: location.file().to_string(),
                line: location.line(),
                column: Some(location.column()),
            })
        },
        trace,
        origin: current_origin(),
        context,
        user,
        thread: client::current_thread_name(),
        occurred_at: SystemTime::now(),
        trace_id: current_trace_id(),
    });
}

/// Where a caught panic happened. The framework's `Panic` type is not part of
/// its public API, so this is read from its message, which is
/// `panic at src/file.rs:42:9: the message`.
fn panic_location(error: &laravel::Error) -> Option<Location> {
    let text = error.to_string();
    let rest = text.strip_prefix("panic at ")?;
    let (location, _message) = rest.split_once(": ")?;

    let mut parts = location.rsplitn(3, ':');
    let column = parts.next()?.parse().ok();
    let line = parts.next()?.parse().ok()?;
    let file = parts.next()?.to_string();

    Some(Location { file, line, column })
}

/// The values the application added to the context, and the user among them.
/// Empty outside the application, such as in a task spawned with
/// `tokio::spawn`.
pub(crate) fn current_context() -> (Map<String, Value>, Option<Value>) {
    if Context::current().is_none() {
        return (Map::new(), None);
    }

    let values = laravel::context::all();
    let user = values.get("user").cloned().or_else(|| {
        values
            .get("user_id")
            .map(|id| serde_json::json!({ "id": id }))
    });

    (values, user)
}

thread_local! {
    /// The requests, jobs, tasks and commands this thread is working on right
    /// now, innermost last. Kept by `WorkLayer` as their spans are entered and
    /// exited.
    static WORK: RefCell<Vec<Arc<Mutex<Work>>>> = const { RefCell::new(Vec::new()) };
}

/// The work being done on this thread, read without ever waiting: this also
/// runs inside the panic hook.
pub(crate) fn current_origin() -> Origin {
    innermost_work()
        .and_then(|work| Some(work.try_lock().ok()?.origin()))
        .unwrap_or_default()
}

/// The trace of the work this thread is working on, read without waiting.
pub(crate) fn current_trace_id() -> Option<String> {
    innermost_work()
        .and_then(|work| Some(work.try_lock().ok()?.trace_id.clone()))
        .filter(|trace_id| !trace_id.is_empty())
}

/// The innermost request, job, task or command this thread is working on.
fn innermost_work() -> Option<Arc<Mutex<Work>>> {
    WORK.try_with(|work| work.try_borrow().ok()?.last().cloned())
        .ok()
        .flatten()
}

/// What a framework span says about the work it runs.
#[derive(Debug, Default)]
struct Work {
    kind: WorkKind,
    /// The trace this work belongs to: its own, or the one of the work it
    /// runs inside, such as the scheduled task a command was started by.
    trace_id: String,
    fields: Map<String, Value>,
    /// What the SDK's middleware saw of the request, once it ran.
    request: Option<RequestDetails>,
}

#[derive(Debug, Default, Clone, Copy)]
enum WorkKind {
    #[default]
    Request,
    Job,
    ScheduledTask,
    Command,
}

impl Work {
    fn text(&self, field: &str) -> Option<String> {
        match self.fields.get(field)? {
            Value::String(text) => Some(text.clone()),
            other => Some(other.to_string()),
        }
    }

    fn origin(&self) -> Origin {
        match self.kind {
            WorkKind::Request => Origin::Request {
                id: self.text("id"),
                method: self.text("method"),
                path: self.text("path"),
                route: self.text("route"),
                url: self.request.as_ref().map(|request| request.url.clone()),
                ip: self.request.as_ref().map(|request| request.ip.clone()),
                headers: self
                    .request
                    .as_ref()
                    .map(RequestDetails::headers_as_json)
                    .unwrap_or_default(),
            },
            WorkKind::Job => Origin::Job {
                id: self.text("id"),
                name: self.text("job"),
                connection: self.text("connection"),
                queue: self.text("queue"),
                attempt: self.fields.get("attempt").and_then(Value::as_u64),
            },
            WorkKind::ScheduledTask => Origin::ScheduledTask {
                name: self.text("task"),
            },
            WorkKind::Command => Origin::Command {
                name: self.text("command"),
            },
        }
    }
}

impl Visit for Work {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.fields.insert(field.name().to_string(), value.into());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields.insert(field.name().to_string(), value.into());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.fields.insert(field.name().to_string(), value.into());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        // The framework records most fields with `%`, which arrive here as
        // their `Display`, unquoted.
        self.fields
            .insert(field.name().to_string(), format!("{value:?}").into());
    }
}

/// The `tracing` layer that keeps track of which request, job, task or
/// command each thread is working on.
struct WorkLayer;

impl<S> Layer<S> for WorkLayer
where
    S: tracing::Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_new_span(&self, attributes: &Attributes<'_>, id: &Id, context: LayerContext<'_, S>) {
        let metadata = attributes.metadata();

        // Only the framework's own spans. An application may name a span of
        // its own `request`.
        if !metadata.target().starts_with("laravel") {
            return;
        }

        let kind = match metadata.name() {
            "request" => WorkKind::Request,
            "job" => WorkKind::Job,
            "scheduled_task" => WorkKind::ScheduledTask,
            "command" => WorkKind::Command,
            _ => return,
        };

        let Some(span) = context.span(id) else {
            return;
        };

        let trace_id = span
            .scope()
            .skip(1)
            .find_map(|ancestor| ancestor.extensions().get::<TraceId>().cloned())
            .map_or_else(telemetry::new_trace_id, |trace| trace.0);

        let mut work = Work {
            kind,
            trace_id: trace_id.clone(),
            fields: Map::new(),
            request: None,
        };
        attributes.record(&mut work);

        let mut extensions = span.extensions_mut();
        extensions.insert(TraceId(trace_id));
        extensions.insert(Arc::new(Mutex::new(work)));
    }

    /// The route is only known once the router has matched the request, so
    /// the framework records it on the span later.
    fn on_record(&self, id: &Id, values: &Record<'_>, context: LayerContext<'_, S>) {
        if let Some(work) = work_of(id, &context)
            && let Ok(mut work) = work.lock()
        {
            values.record(&mut *work);
        }
    }

    fn on_enter(&self, id: &Id, context: LayerContext<'_, S>) {
        if let Some(work) = work_of(id, &context) {
            let _ = WORK.try_with(|stack| {
                if let Ok(mut stack) = stack.try_borrow_mut() {
                    stack.push(work);
                }
            });
        }
    }

    fn on_exit(&self, id: &Id, context: LayerContext<'_, S>) {
        if let Some(work) = work_of(id, &context) {
            let _ = WORK.try_with(|stack| {
                if let Ok(mut stack) = stack.try_borrow_mut()
                    && let Some(position) = stack
                        .iter()
                        .rposition(|entered| Arc::ptr_eq(entered, &work))
                {
                    stack.remove(position);
                }
            });
        }
    }
}

fn work_of<S>(id: &Id, context: &LayerContext<'_, S>) -> Option<Arc<Mutex<Work>>>
where
    S: tracing::Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    context
        .span(id)?
        .extensions()
        .get::<Arc<Mutex<Work>>>()
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_where_a_caught_panic_happened() {
        let error = laravel::Error::msg(
            "panic at src/http/handlers/reports.rs:42:9: the disk is full: really",
        );

        assert_eq!(
            panic_location(&error),
            Some(Location {
                file: "src/http/handlers/reports.rs".to_string(),
                line: 42,
                column: Some(9)
            })
        );
        assert_eq!(
            panic_location(&laravel::Error::msg("panic: no location")),
            None
        );
        assert_eq!(
            panic_location(&laravel::Error::msg("the disk is full")),
            None
        );
    }

    #[test]
    fn keeps_the_work_of_the_span_that_is_entered() {
        use tracing_subscriber::layer::SubscriberExt;

        let subscriber = tracing_subscriber::registry().with(WorkLayer);

        tracing::subscriber::with_default(subscriber, || {
            assert_eq!(current_origin(), Origin::Unknown);

            let request = tracing::info_span!(
                target: "laravel::request",
                "request",
                id = "4bf92f",
                method = %"POST",
                path = %"/orders/42/ship",
                route = tracing::field::Empty,
            );
            request.record("route", "/orders/{order}/ship");

            // Someone else's span of the same name is not the framework's.
            let _theirs = tracing::info_span!("request", id = "not-ours").entered();

            request.in_scope(|| {
                assert_eq!(
                    current_origin(),
                    Origin::Request {
                        id: Some("4bf92f".to_string()),
                        method: Some("POST".to_string()),
                        path: Some("/orders/42/ship".to_string()),
                        route: Some("/orders/{order}/ship".to_string()),
                        // Only the middleware knows these, and none ran here.
                        url: None,
                        ip: None,
                        headers: Map::new(),
                    }
                );

                let job = tracing::info_span!(target: "laravel::queue", "job", job = %"podcasts.process", attempt = 2u64);
                job.in_scope(|| {
                    assert!(matches!(
                        current_origin(),
                        Origin::Job { name: Some(name), attempt: Some(2), .. } if name == "podcasts.process"
                    ));
                });
            });

            assert_eq!(current_origin(), Origin::Unknown);
        });
    }
}
