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
//! | `LB_CVE_ENABLED` | Whether the dependencies are sent: `false` never, `true` from any build. | release builds outside `local` |
//!
//! To keep an error type out of LaraBug, use the framework's own
//! `errors.dont_report::<E>()`, which keeps it from every reporter.
//!
//! # Telemetry
//!
//! The SDK also sends requests (with their queries, cache calls, outgoing
//! requests and mail), queue jobs, commands, scheduled tasks and log lines,
//! as the PHP SDK does and with its defaults: every stream on, 10 % of
//! requests, and logs from `info`. It runs where error reporting runs, so
//! only in the environments in `LB_ENVIRONMENTS`. `LB_TELEMETRY=false` turns
//! it off, and each stream has a switch of its own. See [`TelemetryConfig`]
//! for the settings, and the README for what Laravel Rust does not tell the
//! SDK.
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
    /// The application's `Cargo.lock`, built into the binary with
    /// [`cargo_lock!`](crate::cargo_lock) in `with_config`. When it is set,
    /// the SDK sends the packages in it to LaraBug, which checks them for
    /// known vulnerabilities. None by default.
    pub cargo_lock: Option<CargoLock>,
    /// Whether the packages are sent by themselves, from `LB_CVE_ENABLED`.
    /// See [`CveScan`].
    pub cve_scan: CveScan,
    /// Telemetry: which streams are sent, and how much of each. On unless
    /// `LB_TELEMETRY=false`.
    #[cfg(feature = "telemetry")]
    pub telemetry: TelemetryConfig,
    /// Whether `LB_DSN` was set to something that is not a DSN, so the
    /// provider can say so once the log is there to say it in.
    invalid_dsn: bool,
}

/// The telemetry settings, read from the environment under the PHP SDK's
/// names where it has them, and with its defaults. Telemetry and every
/// stream are on unless they are turned off.
///
/// | Variable | What it sets | Default |
/// | --- | --- | --- |
/// | `LB_TELEMETRY` | Whether telemetry is sent at all. `false` turns it off. | `true` |
/// | `LB_TRACK_REQUESTS` | Requests, with their queries, cache calls, outgoing requests and mail. | `true` |
/// | `LB_REQUEST_SAMPLE_RATE` | The share of requests sent, from 0 to 1. | `0.1` |
/// | `LB_REQUEST_EXCEPTION_SAMPLE_RATE` | The share of the other requests sent anyway when they end in a `5xx`. | `1.0` |
/// | `LB_REQUEST_MAX_QUERIES`, `LB_REQUEST_MAX_CACHE_EVENTS`, `LB_REQUEST_MAX_OUTGOING`, `LB_REQUEST_MAX_MAIL` | How many of each a request keeps. The counts go on. | `100`, `100`, `50`, `50` |
/// | `LB_REQUEST_BATCH_SIZE` | Requests per batch. | `100` |
/// | `LB_TRACK_JOBS` | Queue job attempts. | `true` |
/// | `LB_SAMPLE_RATE` | The share of completed first attempts sent. Retries, releases and failures always go. | `1.0` |
/// | `LB_BATCH_SIZE` | Job attempts per batch. | `50` |
/// | `LB_TRACK_COMMANDS` | Console commands. | `true` |
/// | `LB_COMMAND_BATCH_SIZE` | Commands per batch. | `20` |
/// | `LB_TRACK_SCHEDULED_TASKS` | Scheduled task runs and skips. | `true` |
/// | `LB_SCHEDULED_TASK_BATCH_SIZE` | Task runs per batch. | `20` |
/// | `LB_LOGS_ENABLED` | Log lines. | `true` |
/// | `LB_LOGS_LEVEL` | The lowest level sent: `debug`, `info`, `notice`, `warning`, `error` and up. | `info` |
/// | `LB_LOGS_BATCH_SIZE` | Log lines per batch. | `50` |
/// | `LB_FLUSH_INTERVAL` | The longest, in seconds, a record waits for its batch to fill. | `10` |
///
/// A value that cannot be read keeps its default, so a typo never stops the
/// application from starting.
#[cfg(feature = "telemetry")]
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct TelemetryConfig {
    /// `LB_TELEMETRY`.
    pub enabled: bool,
    /// `LB_TRACK_REQUESTS`.
    pub requests: bool,
    /// `LB_REQUEST_SAMPLE_RATE`.
    pub request_sample_rate: f64,
    /// `LB_REQUEST_EXCEPTION_SAMPLE_RATE`.
    pub request_exception_sample_rate: f64,
    /// `LB_REQUEST_MAX_QUERIES`.
    pub request_max_queries: usize,
    /// `LB_REQUEST_MAX_CACHE_EVENTS`.
    pub request_max_cache_events: usize,
    /// `LB_REQUEST_MAX_OUTGOING`.
    pub request_max_outgoing: usize,
    /// `LB_REQUEST_MAX_MAIL`.
    pub request_max_mail: usize,
    /// `LB_REQUEST_BATCH_SIZE`.
    pub request_batch_size: usize,
    /// `LB_TRACK_JOBS`.
    pub jobs: bool,
    /// `LB_SAMPLE_RATE`.
    pub job_sample_rate: f64,
    /// `LB_BATCH_SIZE`.
    pub job_batch_size: usize,
    /// `LB_TRACK_COMMANDS`.
    pub commands: bool,
    /// `LB_COMMAND_BATCH_SIZE`.
    pub command_batch_size: usize,
    /// `LB_TRACK_SCHEDULED_TASKS`.
    pub scheduled_tasks: bool,
    /// `LB_SCHEDULED_TASK_BATCH_SIZE`.
    pub scheduled_task_batch_size: usize,
    /// `LB_LOGS_ENABLED`.
    pub logs: bool,
    /// `LB_LOGS_LEVEL`.
    pub logs_level: tracing::Level,
    /// `LB_LOGS_BATCH_SIZE`.
    pub log_batch_size: usize,
    /// `LB_FLUSH_INTERVAL`.
    pub flush_interval: Duration,
}

#[cfg(feature = "telemetry")]
impl TelemetryConfig {
    /// The settings in `env`, each with its default when it is not set or
    /// cannot be read.
    fn from_env(env: &Env) -> Self {
        // Read as text and parsed here: `Env::get` records a value it cannot
        // parse as a problem, and the framework then refuses to start.
        let text = |name: &str| env.get::<String>(name);
        let flag = |name: &str, default: bool| {
            text(name)
                .and_then(|value| parse_flag(&value))
                .unwrap_or(default)
        };
        let rate = |name: &str, default: f64| {
            text(name)
                .and_then(|value| value.trim().parse::<f64>().ok())
                .filter(|rate| rate.is_finite())
                .map_or(default, |rate| rate.clamp(0.0, 1.0))
        };
        let count = |name: &str, default: usize| {
            text(name)
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(default)
        };

        Self {
            enabled: flag("LB_TELEMETRY", true),
            requests: flag("LB_TRACK_REQUESTS", true),
            request_sample_rate: rate("LB_REQUEST_SAMPLE_RATE", 0.1),
            request_exception_sample_rate: rate("LB_REQUEST_EXCEPTION_SAMPLE_RATE", 1.0),
            request_max_queries: count("LB_REQUEST_MAX_QUERIES", 100),
            request_max_cache_events: count("LB_REQUEST_MAX_CACHE_EVENTS", 100),
            request_max_outgoing: count("LB_REQUEST_MAX_OUTGOING", 50),
            request_max_mail: count("LB_REQUEST_MAX_MAIL", 50),
            request_batch_size: count("LB_REQUEST_BATCH_SIZE", 100),
            jobs: flag("LB_TRACK_JOBS", true),
            job_sample_rate: rate("LB_SAMPLE_RATE", 1.0),
            job_batch_size: count("LB_BATCH_SIZE", 50),
            commands: flag("LB_TRACK_COMMANDS", true),
            command_batch_size: count("LB_COMMAND_BATCH_SIZE", 20),
            scheduled_tasks: flag("LB_TRACK_SCHEDULED_TASKS", true),
            scheduled_task_batch_size: count("LB_SCHEDULED_TASK_BATCH_SIZE", 20),
            logs: flag("LB_LOGS_ENABLED", true),
            logs_level: text("LB_LOGS_LEVEL")
                .and_then(|level| parse_level(&level))
                .unwrap_or(tracing::Level::INFO),
            log_batch_size: count("LB_LOGS_BATCH_SIZE", 50),
            flush_interval: Duration::from_secs(
                count("LB_FLUSH_INTERVAL", 10).clamp(1, 3600) as u64
            ),
        }
    }
}

/// A flag the way the framework reads one.
#[cfg(feature = "telemetry")]
fn parse_flag(value: &str) -> Option<bool> {
    match value
        .trim()
        .trim_matches(['(', ')'])
        .to_ascii_lowercase()
        .as_str()
    {
        "true" | "1" | "on" | "yes" => Some(true),
        "false" | "0" | "off" | "no" => Some(false),
        _ => None,
    }
}

/// A level by its PHP name, which LaraBug shows, or by its `tracing` name.
#[cfg(feature = "telemetry")]
fn parse_level(value: &str) -> Option<tracing::Level> {
    use tracing::Level;

    match value.trim().to_ascii_lowercase().as_str() {
        "trace" => Some(Level::TRACE),
        "debug" => Some(Level::DEBUG),
        "info" | "notice" => Some(Level::INFO),
        "warn" | "warning" => Some(Level::WARN),
        "error" | "critical" | "alert" | "emergency" => Some(Level::ERROR),
        _ => None,
    }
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
            cargo_lock: None,
            cve_scan: CveScan::from_setting(env.get::<bool>("LB_CVE_ENABLED")),
            #[cfg(feature = "telemetry")]
            telemetry: TelemetryConfig::from_env(env),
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

        #[cfg(feature = "telemetry")]
        let telemetry_identity = crate::telemetry::Identity {
            url: dsn.server().to_string(),
            login_key: dsn.login_key().to_string(),
            project_key: dsn.project_key().to_string(),
            environment: environment.clone(),
            release: settings.release.clone(),
            host: client::host_name(),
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

        // Only the framework's spans of work. Without a filter a layer asks
        // for every span and event of every library at every level, and
        // `tracing` then builds each of them for nothing; and a query's span is
        // entered and left at every poll.
        app.logging()
            .layer(WorkLayer.with_filter(filter_fn(|metadata| {
                metadata.is_span()
                    && metadata.target().starts_with("laravel")
                    && matches!(
                        metadata.name(),
                        "request" | "job" | "scheduled_task" | "command"
                    )
            })));
        app.errors().report_all(report);
        app.middleware().append(record_request);

        #[cfg(feature = "telemetry")]
        if settings.telemetry.enabled {
            start_telemetry(app, &settings.telemetry, telemetry_identity);
        }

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

/// Starts telemetry: the tracer provider with the SDK's span processor, the
/// log layer, and the listeners for what the spans do not say.
#[cfg(feature = "telemetry")]
fn start_telemetry(
    app: &mut Registrar,
    config: &TelemetryConfig,
    identity: crate::telemetry::Identity,
) {
    use crate::telemetry;

    let settings = telemetry::Settings {
        requests: config.requests,
        request_sample_rate: config.request_sample_rate,
        request_exception_sample_rate: config.request_exception_sample_rate,
        caps: telemetry::Caps {
            queries: config.request_max_queries,
            cache_events: config.request_max_cache_events,
            outgoing: config.request_max_outgoing,
            mail: config.request_max_mail,
        },
        jobs: config.jobs,
        job_sample_rate: config.job_sample_rate,
        commands: config.commands,
        scheduled_tasks: config.scheduled_tasks,
        batch: telemetry::BatchSettings {
            request_batch_size: config.request_batch_size,
            job_batch_size: config.job_batch_size,
            command_batch_size: config.command_batch_size,
            scheduled_task_batch_size: config.scheduled_task_batch_size,
            log_batch_size: config.log_batch_size,
            interval: config.flush_interval,
            queue_size: 10_000,
            timeout: Duration::from_secs(5),
        },
    };

    let provider = telemetry::start(settings, identity, app.config());
    app.logging().tracer_provider(provider);

    if config.logs {
        let level = config.logs_level;
        if let Some(telemetry) = telemetry::get() {
            app.logging().layer(
                telemetry::LogLayer {
                    telemetry: telemetry.clone(),
                    level,
                }
                .with_filter(filter_fn(move |metadata| {
                    telemetry::LogLayer::wants(level, metadata)
                })),
            );
        }
    }

    telemetry::listen(app.events());
}

/// Waits for the queues when the application shuts down: the error reports
/// and the telemetry, posted at the same time, for up to five seconds in all.
/// That is one post's timeout, so a short command, such as `schedule:run`,
/// gets its records out even when LaraBug is slow to answer.
struct FlushOnExit;

impl Drop for FlushOnExit {
    fn drop(&mut self) {
        crate::flush(SHUTDOWN_DEADLINE);
    }
}

/// How long the application waits for LaraBug when it shuts down.
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(5);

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

    #[cfg(feature = "telemetry")]
    let telemetry = crate::telemetry::get()
        .filter(|telemetry| {
            current_trace_id().is_some_and(|trace_id| telemetry.samples_request(&trace_id))
        })
        .map(|_| TelemetryDetails::of(&request));

    let response = next.run(request).await;

    #[cfg(feature = "telemetry")]
    if let Some(details) = telemetry {
        details.note(&response);
    }

    response
}

/// What a request's telemetry record carries beyond its span: what the
/// middleware sees of the request on the way in, and of the response and
/// the user on the way out. Kept for the request's span, which ends once the
/// body is sent.
#[cfg(feature = "telemetry")]
struct TelemetryDetails {
    span: Option<opentelemetry::trace::SpanId>,
    details: crate::telemetry::RequestDetails,
}

#[cfg(feature = "telemetry")]
impl TelemetryDetails {
    fn of(request: &Request) -> Self {
        let span = innermost_work().and_then(|work| work.try_lock().ok()?.otel_span);
        let headers = request.headers();
        let content_length = |headers: &HeaderMap| {
            headers
                .get("content-length")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0)
        };

        Self {
            span,
            details: crate::telemetry::RequestDetails {
                url: request.full_url(),
                ip: request.ip().to_string(),
                user_agent: headers
                    .get("user-agent")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_string(),
                headers: RequestDetails::headers_of(headers),
                request_size: content_length(headers),
                response_size: 0,
                user_identifier: String::new(),
            },
        }
    }

    fn note(mut self, response: &Response) {
        let (Some(span), Some(telemetry)) = (self.span, crate::telemetry::get()) else {
            return;
        };

        self.details.response_size = response
            .headers()
            .get("content-length")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);

        // The user the application added to the context while the request
        // ran, as in an error report.
        if let (_, Some(user)) = current_context() {
            self.details.user_identifier = match user.get("id").unwrap_or(&user) {
                Value::String(id) => id.clone(),
                Value::Number(id) => id.to_string(),
                _ => String::new(),
            };
        }

        telemetry.note_request_details(span, self.details);
    }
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
        Self::headers_of(&self.headers)
    }

    /// The headers by name, at most a hundred, each at most 2000 characters.
    fn headers_of(all: &HeaderMap) -> Map<String, Value> {
        let most_headers = 100;
        let longest_value = 2000;
        let mut headers: Map<String, Value> = Map::new();

        for (name, value) in all.iter().take(most_headers) {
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
/// Only known with telemetry on, since the trace is the framework's
/// OpenTelemetry trace, which only exists once the SDK's tracer provider is
/// installed.
pub(crate) fn current_trace_id() -> Option<String> {
    innermost_work().and_then(|work| work.try_lock().ok()?.trace_id.clone())
}

/// The trace of the work this thread is working on, and the trace it was
/// started from, as LaraBug's records carry them.
#[cfg(feature = "telemetry")]
pub(crate) fn current_trace_ids() -> Option<crate::telemetry::trace::Ids> {
    let work = innermost_work()?;
    let work = work.try_lock().ok()?;

    Some(crate::telemetry::trace::Ids {
        trace_id: work.trace_id.clone()?,
        parent_trace_id: work.parent_trace_id.clone(),
    })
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
    /// The span's OpenTelemetry trace id, read the first time the span is
    /// entered. With telemetry on, the request, the jobs it queues and the
    /// errors inside any of them share it.
    trace_id: Option<String>,
    /// The trace this work continues, when it was started from elsewhere,
    /// such as the request that queued a job.
    #[cfg(feature = "telemetry")]
    parent_trace_id: Option<String>,
    /// The span's OpenTelemetry id, which the SDK keeps a request's details
    /// under for its telemetry.
    #[cfg(feature = "telemetry")]
    otel_span: Option<opentelemetry::trace::SpanId>,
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

        let mut work = Work {
            kind,
            trace_id: None,
            #[cfg(feature = "telemetry")]
            parent_trace_id: None,
            #[cfg(feature = "telemetry")]
            otel_span: None,
            fields: Map::new(),
            request: None,
        };
        attributes.record(&mut work);

        if let Some(span) = context.span(id) {
            span.extensions_mut().insert(Arc::new(Mutex::new(work)));
        }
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
            #[cfg(feature = "telemetry")]
            note_trace_id(id, &work);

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

/// Notes the trace of a span of work, the first time it is entered. The
/// OpenTelemetry layer, which the framework adds after the SDK's layers, has
/// not entered it yet, so the trace is asked of it by the span's id.
#[cfg(feature = "telemetry")]
fn note_trace_id(id: &Id, work: &Arc<Mutex<Work>>) {
    use opentelemetry::trace::TraceContextExt;

    let known = work.try_lock().map(|work| work.trace_id.is_some());
    if known.unwrap_or(true) {
        return;
    }

    // Asked without holding the lock, since asking starts the span's
    // OpenTelemetry side, which runs the framework's and the SDK's code.
    let spot = tracing::dispatcher::get_default(|dispatch| {
        let context = tracing_opentelemetry::get_otel_context(id, dispatch)?;
        let span = context.span();
        let span_context = span.span_context();

        span_context.is_valid().then(|| span_context.clone())
    });

    if let (Some(span), Ok(mut work)) = (spot, work.try_lock()) {
        let ids = crate::telemetry::trace::ids_of(&span);
        work.trace_id = Some(ids.trace_id);
        work.parent_trace_id = ids.parent_trace_id;
        work.otel_span = Some(span.span_id());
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

    /// The PHP SDK's defaults (`config/larabug.php` in LaraBug 4.1), so an
    /// application that sets nothing gets what a Laravel application gets.
    #[cfg(feature = "telemetry")]
    #[test]
    fn telemetry_is_on_by_default_with_the_php_sdks_defaults() {
        let config = TelemetryConfig::from_env(&Env::default());

        assert!(config.enabled);
        assert!(config.requests);
        assert!(config.jobs);
        assert!(config.commands);
        assert!(config.scheduled_tasks);
        assert!(config.logs);
        assert_eq!(config.request_sample_rate, 0.1);
        assert_eq!(config.request_exception_sample_rate, 1.0);
        assert_eq!(config.job_sample_rate, 1.0);
        assert_eq!(config.logs_level, tracing::Level::INFO);
        assert_eq!(config.flush_interval, Duration::from_secs(10));
    }

    #[cfg(feature = "telemetry")]
    #[test]
    fn telemetry_and_each_stream_turn_off_on_their_own() {
        let config = TelemetryConfig::from_env(&Env::from_iter([
            ("LB_TELEMETRY", "false"),
            ("LB_TRACK_REQUESTS", "off"),
            ("LB_TRACK_JOBS", "0"),
            ("LB_TRACK_COMMANDS", "no"),
            ("LB_TRACK_SCHEDULED_TASKS", "(false)"),
            ("LB_LOGS_ENABLED", "FALSE"),
            ("LB_LOGS_LEVEL", "warning"),
        ]));

        assert!(!config.enabled);
        assert!(!config.requests);
        assert!(!config.jobs);
        assert!(!config.commands);
        assert!(!config.scheduled_tasks);
        assert!(!config.logs);
        assert_eq!(config.logs_level, tracing::Level::WARN);

        // A value that cannot be read keeps the default, which is on.
        let config = TelemetryConfig::from_env(&Env::from_iter([("LB_TELEMETRY", "maybe")]));
        assert!(config.enabled);
    }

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
