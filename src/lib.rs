//! The LaraBug SDK for Rust.
//!
//! Reports errors and panics to LaraBug without ever slowing down or breaking
//! the application that uses it:
//!
//! - Reporting only puts the report in a small queue in memory. A background
//!   thread of the SDK's own sends it, with a short timeout. When the queue is
//!   full, the report is dropped. When LaraBug is unreachable, the application
//!   does not notice.
//! - After [`init`], nothing in the SDK returns an error or panics. Its own
//!   failures are swallowed.
//! - Passwords, tokens, cookies and authorization headers are masked before a
//!   report leaves the process.
//!
//! A plain Rust application starts it once, at the top of `main`:
//!
//! ```no_run
//! let _larabug = larabug::Config::from_env().map(larabug::init);
//!
//! if let Err(error) = std::fs::read_to_string("settings.toml") {
//!     larabug::report(&error);
//! }
//! ```
//!
//! To have LaraBug check the application's dependencies for known
//! vulnerabilities, build its `Cargo.lock` into the binary:
//!
//! ```no_run
//! let _larabug = larabug::Config::from_env().map(|mut config| {
//!     config.cargo_lock = Some(larabug::cargo_lock!());
//!     larabug::init(config)
//! });
//! ```
//!
//! A Laravel Rust application registers the service provider instead, behind
//! the `laravel` feature. See [`laravel`]. With the `telemetry` feature too,
//! and `LB_TELEMETRY=true`, it also sends requests, queue jobs, commands,
//! scheduled tasks and logs to LaraBug, as the PHP SDK does.

#![forbid(unsafe_code)]

/// Notes one of the SDK's own failures. With the `laravel` feature it is a
/// `debug` line in the application's log, under the `larabug` target. Without
/// it, there is no log to write to, so the failure is only swallowed.
macro_rules! debug {
    ($($argument:tt)*) => {{
        #[cfg(feature = "laravel")]
        tracing::debug!(target: "larabug", $($argument)*);

        #[cfg(not(feature = "laravel"))]
        let _ = format_args!($($argument)*);
    }};
}

pub(crate) use debug;

mod backtrace;
mod capture;
mod client;
mod config;
mod dsn;
mod lockfile;
mod mask;
mod panic;
mod payload;
mod scan;
#[cfg(feature = "telemetry")]
mod telemetry;
mod transport;

#[cfg(feature = "laravel")]
pub mod laravel;

use std::time::Duration;

pub use config::Config;
pub use dsn::{Dsn, DsnError};
pub use scan::{CargoLock, CveScan};

/// Starts the SDK: the background thread that sends reports, and the panic
/// hook (unless [`Config::capture_panics`] is off).
///
/// Call it once. A second call changes nothing and returns another guard.
///
/// Keep the returned guard alive for as long as the application runs, for
/// example in a variable in `main`. When it is dropped, it waits up to two
/// seconds for the reports still in the queue, so a command that fails right
/// before it exits still gets its report out.
#[must_use = "dropping the guard right away waits for the queue immediately; keep it in a variable in main"]
pub fn init(config: Config) -> Guard {
    client::start(config);

    Guard { _private: () }
}

/// Reports an error, with the chain of errors that caused it.
///
/// Returns immediately: the report is queued and sent in the background. The
/// stack trace is the one of the code that calls `report`, since a Rust error
/// does not carry the stack of where it was created.
///
/// Does nothing before [`init`].
pub fn report<E>(error: &E)
where
    E: std::error::Error + ?Sized,
{
    client::report_error(error);
}

/// Waits until every queued report has been sent, or until `timeout` has
/// passed. Returns whether the queue is empty. With telemetry on, the
/// telemetry waiting for its batch is posted too, within the same time.
///
/// Only worth calling right before a process exits on purpose. The [`Guard`]
/// does it for you when it is dropped.
pub fn flush(timeout: Duration) -> bool {
    #[cfg(feature = "telemetry")]
    return telemetry::flush_with_reports(std::time::Instant::now() + timeout);

    #[cfg(not(feature = "telemetry"))]
    client::flush(timeout)
}

/// Keeps the SDK's queue from being thrown away when the application exits.
/// See [`init`].
#[derive(Debug)]
pub struct Guard {
    _private: (),
}

impl Drop for Guard {
    fn drop(&mut self) {
        flush(Duration::from_secs(2));
    }
}
