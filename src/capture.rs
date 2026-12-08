//! What is collected at the moment an error or panic happens.
//!
//! This runs on the application's own thread, often in the middle of a
//! request, so it only collects what cannot be collected later and nothing
//! that takes time: the message, where it happened, and an unresolved stack
//! trace. Turning the stack trace into file names and lines, reading source
//! code and masking secrets all happen later, on the SDK's own thread, when
//! the report is turned into a payload.

use std::backtrace::Backtrace;
use std::time::SystemTime;

use serde_json::{Map, Value};

/// One error or panic, waiting in the queue to be sent.
pub(crate) struct Captured {
    /// The error's type, such as `std::io::error::Error`, or `panic`.
    pub class: String,

    /// The error's own message.
    pub message: String,

    /// The messages of the errors that caused it, outermost first.
    pub causes: Vec<String>,

    /// Where it happened, when that is known exactly: a panic's location, or
    /// where a Laravel error was created.
    pub location: Option<Location>,

    /// The stack trace, if one was taken.
    pub trace: Trace,

    /// The request, job, scheduled task or command it happened in.
    pub origin: Origin,

    /// Values the application attached to the work at hand, such as the
    /// tenant. Masked before they are sent.
    pub context: Map<String, Value>,

    /// The user it happened to, when the application said so.
    pub user: Option<Value>,

    /// The name of the thread, which tells a worker thread from `main`.
    pub thread: Option<String>,

    /// When it happened, so a report that waited in the queue is not dated by
    /// when it was sent.
    pub occurred_at: SystemTime,

    /// The trace of the request, job, task or command it happened in, which
    /// that work's telemetry carries too. That is what links the two in
    /// LaraBug. Only known with telemetry on.
    pub trace_id: Option<String>,
}

/// A place in the source code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Location {
    pub file: String,
    pub line: u32,
    pub column: Option<u32>,
}

/// A stack trace, in whichever form it could be taken without slowing the
/// application down.
pub(crate) enum Trace {
    /// No stack trace.
    None,
    /// Taken by the SDK. Its frames are only resolved to names and files on
    /// the SDK's thread, which is where the cost of a stack trace is.
    Unresolved(Backtrace),
    /// Taken by someone else, such as the error itself, and only reachable by
    /// formatting it. The formatting is postponed to the SDK's thread too.
    #[cfg_attr(not(feature = "laravel"), allow(dead_code))]
    Deferred(Box<dyn FnOnce() -> Option<String> + Send>),
}

impl Trace {
    /// The stack trace as text, in the form std prints a backtrace in.
    pub fn into_text(self) -> Option<String> {
        match self {
            Self::None => None,
            Self::Unresolved(backtrace) => Some(backtrace.to_string()),
            Self::Deferred(format) => format(),
        }
    }
}

/// The work an error or panic happened in. Only the Laravel integration can
/// tell, so a plain Rust application's reports are all `Unknown`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(not(feature = "laravel"), allow(dead_code))]
pub(crate) enum Origin {
    /// Unknown, as in a plain Rust application.
    #[default]
    Unknown,
    /// An HTTP request. The URL, the address and the headers are only there
    /// when the SDK's middleware saw the request.
    Request {
        id: Option<String>,
        method: Option<String>,
        path: Option<String>,
        route: Option<String>,
        /// The whole URL, with its query string.
        url: Option<String>,
        /// The address the request came from.
        ip: Option<String>,
        /// The request's headers, as they arrived. Masked before they are sent.
        headers: Map<String, Value>,
    },
    /// An attempt of a queued job.
    Job {
        id: Option<String>,
        name: Option<String>,
        connection: Option<String>,
        queue: Option<String>,
        attempt: Option<u64>,
    },
    /// A scheduled task, named by its description.
    ScheduledTask { name: Option<String> },
    /// A console command.
    Command { name: Option<String> },
}
