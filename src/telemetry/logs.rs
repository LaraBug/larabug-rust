//! The application's log lines, sent to LaraBug as the `logs_batch` the PHP
//! SDK sends.
//!
//! Laravel Rust logs through `tracing`, and exports no OpenTelemetry logs, so
//! this is a `tracing` layer of its own rather than part of the span
//! processor. It sees every event at the configured level and above, keeps
//! its message and fields, and the trace of the request, job or command it
//! happened in, and hands it to the telemetry thread. Masking happens there.
//!
//! Which lines go, as the framework decides for its own OpenTelemetry export:
//!
//! 1. The application's own lines, with every field.
//! 2. The framework's lines (`laravel::…`), with only the fields the
//!    framework itself exports, so a line never sends more than the
//!    framework would. A line meant to show a message's content, such as the
//!    `log` mailer's preview of an email, is not sent at all.
//! 3. Other libraries' lines are not sent. The framework leaves them out of
//!    its export because it cannot vouch for what they quote: SQLx's
//!    statement lines quote the SQL with its values.
//! 4. The SDK's own lines and OpenTelemetry's are not sent, which would loop.

use std::time::SystemTime;

use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::layer::{Context as LayerContext, Layer};
use tracing_subscriber::registry::LookupSpan;

use super::Telemetry;
use super::records::{LogLine, Record};

/// The most fields a line keeps, and the longest text a field or a message
/// keeps. A line is a line, not a dump.
const MOST_FIELDS: usize = 50;
const LONGEST_TEXT: usize = 10_000;

/// The only fields a framework line sends, the framework's own list for its
/// OpenTelemetry export (`EXPORTED_FIELDS` in `laravel-rust`).
const FRAMEWORK_FIELDS: [&str; 34] = [
    "action",
    "asset",
    "attachments",
    "attempt",
    "batch",
    "callback",
    "channel",
    "channels",
    "dialect",
    "duration_ms",
    "error",
    "event",
    "exit_code",
    "id",
    "job",
    "key",
    "location",
    "mailable",
    "mailer",
    "method",
    "path",
    "program",
    "queue",
    "reason",
    "route",
    "sender",
    "socket",
    "socket_id",
    "spans",
    "sql",
    "stack",
    "status",
    "step",
    "store",
];

/// The fields of a line whose purpose is to show a message's content. Such a
/// line is not sent. The framework's own list (`CONTENT_FIELDS`).
const CONTENT_FIELDS: [&str; 7] = ["to", "from", "cc", "bcc", "subject", "html", "text"];

/// The layer, with the level it starts at.
#[derive(Debug)]
pub(crate) struct LogLayer {
    pub telemetry: Telemetry,
    pub level: Level,
}

impl LogLayer {
    /// Whether a line is one to send, from what is known before its fields
    /// are read. Also the layer's filter, so `tracing` does not build the
    /// lines below the level for this layer at all.
    pub(crate) fn wants(level: Level, metadata: &Metadata<'_>) -> bool {
        metadata.is_event()
            && *metadata.level() <= level
            && !metadata.target().starts_with("larabug")
            && !metadata.target().starts_with("opentelemetry")
            && (is_framework(metadata.target()) || !is_library(metadata))
    }
}

impl<S> Layer<S> for LogLayer
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_event(&self, event: &Event<'_>, _context: LayerContext<'_, S>) {
        let metadata = event.metadata();
        if !Self::wants(self.level, metadata) {
            return;
        }

        let framework = is_framework(metadata.target());
        let field_named = |names: &[&str]| {
            metadata
                .fields()
                .iter()
                .any(|field| names.contains(&field.name()))
        };
        if framework && field_named(&CONTENT_FIELDS) {
            return;
        }
        // The framework's line for each request (`GET /orders 200 3ms`) says
        // what the request's own record says, once per request.
        if metadata.target() == "laravel::request" && field_named(&["duration_ms"]) {
            return;
        }

        let mut fields = Fields {
            message: String::new(),
            values: Map::new(),
            only_framework_fields: framework,
        };
        event.record(&mut fields);

        let line = LogLine {
            level: *metadata.level(),
            target: metadata.target().to_string(),
            message: fields.message,
            context: fields.values,
            ids: crate::laravel::current_trace_ids(),
            occurred_at: SystemTime::now(),
        };

        self.telemetry.send(Record::Log(Box::new(line)));
    }
}

/// Whether a target is the framework's own.
fn is_framework(target: &str) -> bool {
    target == "laravel" || target.starts_with("laravel::")
}

/// Whether a line comes from a library: Cargo builds registry and git
/// dependencies from its own directories, which `file!()` names by absolute
/// path, and the `log` bridge's lines all come from libraries. The
/// framework's own test.
fn is_library(metadata: &Metadata<'_>) -> bool {
    metadata.target() == "log"
        || metadata.file().is_some_and(|file| {
            let file = file.replace('\\', "/");
            file.contains("/registry/src/")
                || file.contains("/git/checkouts/")
                || file.starts_with("/rustc/")
        })
}

/// Reads a line's message and fields.
struct Fields {
    message: String,
    values: Map<String, Value>,
    only_framework_fields: bool,
}

impl Fields {
    fn keep(&mut self, field: &Field, value: Value) {
        let name = field.name();

        if self.only_framework_fields && !FRAMEWORK_FIELDS.contains(&name) {
            return;
        }

        // `log.target` and the like are the `log` bridge's own bookkeeping.
        if name.starts_with("log.") || self.values.len() >= MOST_FIELDS {
            return;
        }

        self.values.insert(name.to_string(), value);
    }
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = super::normalise::truncate(value, LONGEST_TEXT);
        } else {
            self.keep(
                field,
                super::normalise::truncate(value, LONGEST_TEXT).into(),
            );
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.keep(field, value.into());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.keep(field, value.into());
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.keep(field, value.into());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.keep(field, value.into());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        // A field recorded with `%` arrives here as its `Display`, unquoted,
        // and the message is always recorded this way.
        let text = super::normalise::truncate(&format!("{value:?}"), LONGEST_TEXT);

        if field.name() == "message" {
            self.message = text;
        } else {
            self.keep(field, text.into());
        }
    }
}
