//! Turning a captured error into the JSON that is posted to LaraBug.
//!
//! The shape is the one the PHP SDK posts to `/api/log` today, so the server
//! accepts it as it is: the keys under `exception` are the PHP SDK's, with
//! their PHP names (`exception` is the message, `error` is the stack trace as
//! text, `executor` is the source around the line). What the server and the
//! panel do with Rust data in this shape, and the shape Rust would rather
//! have, is written down in SPIKE.md.
//!
//! This runs on the SDK's own thread, so the slow parts are here: resolving
//! the stack trace, reading source files, and masking.

use std::collections::HashMap;
use std::time::UNIX_EPOCH;

use serde_json::{Map, Value, json};

use crate::backtrace::{self, Frame};
use crate::capture::{Captured, Location, Origin, Trace};
use crate::mask;

/// What the server calls this kind of report. The server knows `php`,
/// `javascript` and a few frameworks, and shows anything else as an unknown
/// kind until it learns about Rust.
const FILE_TYPE: &str = "rust";

/// The longest class name the server stores. Its column is 255 characters,
/// and a longer name makes the server drop the whole report.
const MAX_CLASS_LENGTH: usize = 255;

/// The longest message the server keeps. It cuts longer ones itself, so
/// there is no point sending more.
const MAX_MESSAGE_LENGTH: usize = 10_000;

/// How many lines of source are sent above and below the line that failed,
/// and around each frame of the stack trace. The PHP SDK's defaults.
const EXECUTOR_LINES: u32 = 12;
const FRAME_LINES: u32 = 5;

/// How many frames carry source code. Deeper frames keep their function, file
/// and line. The PHP SDK's default.
const MAX_FRAMES_WITH_CODE: usize = 20;

/// Source files larger than this are not read for their lines.
const MAX_SOURCE_FILE_SIZE: u64 = 2 * 1024 * 1024;

/// What every report from this application says about it.
#[derive(Debug, Clone)]
pub(crate) struct Settings {
    pub project_key: String,
    pub environment: String,
    pub release: Option<String>,
    pub host: String,
}

/// The JSON body for one captured error.
pub(crate) fn build(mut captured: Captured, settings: &Settings) -> Value {
    let mut sources = Sources::default();

    let trace = std::mem::replace(&mut captured.trace, Trace::None).into_text();
    let frames = frames(&captured, trace);
    let (file, line) = top_of_the_stack(&captured, &frames);
    let executor = file
        .as_ref()
        .and_then(|_| frames.first())
        .and_then(|frame| sources.around(frame.path.as_deref()?, frame.line?, EXECUTOR_LINES))
        .unwrap_or_default();

    let (method, url) = match &captured.origin {
        Origin::Request { method, path, .. } => (method.clone(), path.clone()),
        _ => (None, None),
    };

    let message = message(&captured);
    let class = truncate(&captured.class, MAX_CLASS_LENGTH);

    json!({
        "project": settings.project_key,
        "additional": [],
        "occurred_at": captured.occurred_at.duration_since(UNIX_EPOCH).map(|time| time.as_secs_f64()).ok(),
        "exception": {
            "class": class,
            "exception": message,
            "error": trace_as_text(&frames),
            "file": file,
            "line": line.unwrap_or(0),
            "frames": frames_as_json(&frames, &mut sources),
            "executor": executor,
            "file_type": FILE_TYPE,
            "environment": settings.environment,
            "host": settings.host,
            "method": method,
            "fullUrl": url,
            "release": settings.release,
            "project_version": settings.release,
            "storage": storage(&captured),
            "custom_data": custom_data(&captured),
        },
        "user": captured.user,
    })
}

/// The frames of the stack trace, led by the exact location when it is known
/// and the stack trace does not already start there.
fn frames(captured: &Captured, trace: Option<String>) -> Vec<Frame> {
    let mut frames = trace
        .map(|text| backtrace::parse(&text))
        .unwrap_or_default();

    if let Some(location) = &captured.location {
        let already_first = frames.first().is_some_and(|frame| {
            frame.line == Some(location.line)
                && frame.file.as_deref() == Some(&*backtrace::display_path(&location.file))
        });

        if !already_first {
            frames.insert(0, location_frame(location));
        }
    }

    frames
}

fn location_frame(location: &Location) -> Frame {
    Frame {
        function: None,
        file: Some(backtrace::display_path(&location.file)),
        path: Some(location.file.clone()),
        line: Some(location.line),
        column: location.column,
    }
}

/// The file and line the report is about: the exact location when there is
/// one, otherwise the application's own frame nearest the top of the stack.
fn top_of_the_stack(captured: &Captured, frames: &[Frame]) -> (Option<String>, Option<u32>) {
    if let Some(location) = &captured.location {
        return (
            Some(backtrace::display_path(&location.file)),
            Some(location.line),
        );
    }

    let frame = frames
        .iter()
        .find(|frame| frame.is_application() && frame.line.is_some())
        .or_else(|| frames.iter().find(|frame| frame.line.is_some()));

    match frame {
        Some(frame) => (frame.file.clone(), frame.line),
        None => (None, None),
    }
}

/// The message, masked and cut to what the server keeps. Never empty: the
/// server refuses a report without one, and some Rust errors print nothing.
fn message(captured: &Captured) -> String {
    let message = mask::mask_text(captured.message.trim());

    if message.is_empty() {
        return captured.class.clone();
    }

    truncate(&message, MAX_MESSAGE_LENGTH)
}

/// The stack trace as text in the form PHP prints one (`#0 file(line): function`),
/// which is the form the panel reads when a report has no structured frames.
fn trace_as_text(frames: &[Frame]) -> String {
    frames
        .iter()
        .enumerate()
        .map(|(index, frame)| {
            let function = frame.function.as_deref().unwrap_or("{unknown}");

            match (&frame.file, frame.line) {
                (Some(file), Some(line)) => format!("#{index} {file}({line}): {function}"),
                _ => format!("#{index} [internal function]: {function}"),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The frames as the PHP SDK sends them, with Rust's function names in
/// `function` and no `class`: a Rust function's name already holds its module
/// and type, and the panel joins `class` and `function` with `::`.
fn frames_as_json(frames: &[Frame], sources: &mut Sources) -> Vec<Value> {
    let mut frames_with_code = 0;

    frames
        .iter()
        .map(|frame| {
            let code = if frames_with_code < MAX_FRAMES_WITH_CODE {
                frame
                    .path
                    .as_deref()
                    .zip(frame.line)
                    .and_then(|(path, line)| sources.around(path, line, FRAME_LINES))
                    .unwrap_or_default()
            } else {
                Vec::new()
            };

            if !code.is_empty() {
                frames_with_code += 1;
            }

            json!({
                "file": frame.file,
                "line": frame.line,
                "column": frame.column,
                "function": frame.function,
                "class": null,
                "type": null,
                "code": code,
                "in_app": frame.is_application(),
            })
        })
        .collect()
}

/// Facts about the process, where the PHP SDK puts the server's.
fn storage(captured: &Captured) -> Value {
    let mut runtime = Map::new();
    runtime.insert(
        "SDK".into(),
        format!("larabug-rust/{}", env!("CARGO_PKG_VERSION")).into(),
    );
    runtime.insert("OS".into(), std::env::consts::OS.into());
    runtime.insert("ARCH".into(), std::env::consts::ARCH.into());

    if let Some(thread) = &captured.thread {
        runtime.insert("THREAD".into(), thread.clone().into());
    }

    json!({ "RUNTIME": runtime })
}

/// What the error came from, the errors that caused it, and the values the
/// application attached, masked.
fn custom_data(captured: &Captured) -> Value {
    let mut data = Map::new();

    match &captured.origin {
        Origin::Unknown => {}
        Origin::Request {
            id,
            method,
            path,
            route,
        } => {
            data.insert(
                "request".into(),
                json!({ "id": id, "method": method, "path": path, "route": route }),
            );
        }
        Origin::Job {
            id,
            name,
            connection,
            queue,
            attempt,
        } => {
            data.insert(
                "job".into(),
                json!({ "id": id, "name": name, "connection": connection, "queue": queue, "attempt": attempt }),
            );
        }
        Origin::ScheduledTask { name } => {
            data.insert("scheduled_task".into(), json!({ "name": name }));
        }
        Origin::Command { name } => {
            data.insert("command".into(), json!({ "name": name }));
        }
    }

    if !captured.causes.is_empty() {
        let causes: Vec<String> = captured
            .causes
            .iter()
            .map(|cause| mask::mask_text(cause))
            .collect();
        data.insert("causes".into(), causes.into());
    }

    if !captured.context.is_empty() {
        data.insert(
            "context".into(),
            mask::mask_value(Value::Object(captured.context.clone())),
        );
    }

    Value::Object(data)
}

/// The text cut to at most `length` characters.
fn truncate(text: &str, length: usize) -> String {
    text.chars().take(length).collect()
}

/// Source files, each read at most once per report.
#[derive(Default)]
struct Sources {
    files: HashMap<String, Option<Vec<String>>>,
}

impl Sources {
    /// The lines around `line`, as `{line_number, line}` pairs, or `None` when
    /// the file cannot be read. In a deployed application the source is
    /// usually not there, and then the report simply has no code in it.
    fn around(&mut self, path: &str, line: u32, lines_around: u32) -> Option<Vec<Value>> {
        let lines = self
            .files
            .entry(path.to_string())
            .or_insert_with(|| read_lines(path))
            .as_ref()?;

        let first = line.saturating_sub(lines_around).max(1);
        let last = line.saturating_add(lines_around);

        let code: Vec<Value> = (first..=last)
            .filter_map(|number| {
                let text = lines.get(usize::try_from(number).ok()?.checked_sub(1)?)?;

                // Each line ends with a newline, which is how the panel joins them.
                Some(json!({ "line_number": number, "line": format!("{text}\n") }))
            })
            .collect();

        (!code.is_empty()).then_some(code)
    }
}

fn read_lines(path: &str) -> Option<Vec<String>> {
    let size = std::fs::metadata(path).ok()?.len();

    if size > MAX_SOURCE_FILE_SIZE {
        return None;
    }

    let contents = std::fs::read_to_string(path).ok()?;

    Some(contents.lines().map(str::to_string).collect())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use serde_json::{Map, json};

    use super::*;

    fn settings() -> Settings {
        Settings {
            project_key: "project-key".to_string(),
            environment: "production".to_string(),
            release: Some("1.4.2".to_string()),
            host: "web-1".to_string(),
        }
    }

    fn captured() -> Captured {
        Captured {
            class: "app::orders::ShippingError".to_string(),
            message: "the order can't be shipped".to_string(),
            causes: vec!["can't reach postgres://app:hunter2@db/app".to_string()],
            location: None,
            trace: Trace::None,
            origin: Origin::Unknown,
            context: Map::new(),
            user: None,
            thread: Some("main".to_string()),
            occurred_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
        }
    }

    #[test]
    fn builds_the_shape_the_php_sdk_posts() {
        let payload = build(captured(), &settings());
        let exception = &payload["exception"];

        assert_eq!(payload["project"], "project-key");
        assert_eq!(payload["additional"], json!([]));
        assert_eq!(payload["occurred_at"], 1_800_000_000.0);
        assert_eq!(payload["user"], Value::Null);
        assert_eq!(exception["class"], "app::orders::ShippingError");
        assert_eq!(exception["exception"], "the order can't be shipped");
        assert_eq!(exception["environment"], "production");
        assert_eq!(exception["host"], "web-1");
        assert_eq!(exception["release"], "1.4.2");
        assert_eq!(exception["project_version"], "1.4.2");
        assert_eq!(exception["file_type"], "rust");
        assert_eq!(exception["storage"]["RUNTIME"]["THREAD"], "main");
        // The server needs a line it can read as a number, even when unknown.
        assert_eq!(exception["line"], 0);
    }

    #[test]
    fn leads_the_stack_with_the_exact_location_and_quotes_the_source() {
        let mut captured = captured();
        captured.location = Some(Location {
            file: "src/payload.rs".to_string(),
            line: 3,
            column: Some(5),
        });
        captured.trace = Trace::Unresolved(std::backtrace::Backtrace::force_capture());

        let payload = build(captured, &settings());
        let exception = &payload["exception"];
        let first = &exception["frames"][0];

        assert_eq!(exception["file"], "src/payload.rs");
        assert_eq!(exception["line"], 3);
        assert_eq!(first["file"], "src/payload.rs");
        assert_eq!(first["line"], 3);
        assert_eq!(first["column"], 5);
        assert_eq!(first["class"], Value::Null);
        assert_eq!(first["in_app"], true);

        // Five lines around line 3 of this very file, the first being line 1.
        assert_eq!(
            first["code"][0],
            json!({ "line_number": 1, "line": "//! Turning a captured error into the JSON that is posted to LaraBug.\n" })
        );
        assert_eq!(first["code"].as_array().unwrap().len(), 8);
        assert_eq!(exception["executor"].as_array().unwrap().len(), 15);

        // The rest of the stack is this test, then the test harness.
        assert!(
            exception["frames"][1]["function"]
                .as_str()
                .unwrap()
                .contains("leads_the_stack")
        );
        assert!(
            exception["error"]
                .as_str()
                .unwrap()
                .starts_with("#0 src/payload.rs(3): {unknown}\n#1 src/payload.rs(")
        );
    }

    #[test]
    fn says_what_the_error_came_from() {
        let mut captured = captured();
        captured.origin = Origin::Request {
            id: Some("4bf92f".to_string()),
            method: Some("POST".to_string()),
            path: Some("/orders/42/ship".to_string()),
            route: Some("/orders/{order}/ship".to_string()),
        };

        let payload = build(captured, &settings());

        assert_eq!(payload["exception"]["method"], "POST");
        assert_eq!(payload["exception"]["fullUrl"], "/orders/42/ship");
        assert_eq!(
            payload["exception"]["custom_data"]["request"]["route"],
            "/orders/{order}/ship"
        );
        assert_eq!(
            payload["exception"]["custom_data"]["request"]["id"],
            "4bf92f"
        );

        let mut captured = self::captured();
        captured.origin = Origin::Job {
            id: Some("0199f3c2".to_string()),
            name: Some("podcasts.process".to_string()),
            connection: Some("database".to_string()),
            queue: Some("default".to_string()),
            attempt: Some(3),
        };

        let payload = build(captured, &settings());

        assert_eq!(payload["exception"]["method"], Value::Null);
        assert_eq!(
            payload["exception"]["custom_data"]["job"]["name"],
            "podcasts.process"
        );
        assert_eq!(payload["exception"]["custom_data"]["job"]["attempt"], 3);
    }

    #[test]
    fn masks_secrets_in_the_message_causes_and_context() {
        let mut captured = captured();
        captured.message = "can't connect to mysql://root:toor@127.0.0.1/app".to_string();
        captured.context.insert("tenant".to_string(), json!("acme"));
        captured
            .context
            .insert("api_token".to_string(), json!("abc123"));
        captured.context.insert(
            "headers".to_string(),
            json!({ "Cookie": "session=abc", "Accept": "text/html" }),
        );

        let payload = build(captured, &settings());
        let custom = &payload["exception"]["custom_data"];

        assert_eq!(
            payload["exception"]["exception"],
            "can't connect to mysql://root:***@127.0.0.1/app"
        );
        assert_eq!(
            custom["causes"],
            json!(["can't reach postgres://app:***@db/app"])
        );
        assert_eq!(custom["context"]["tenant"], "acme");
        assert_eq!(custom["context"]["api_token"], "***");
        assert_eq!(
            custom["context"]["headers"],
            json!({ "Cookie": "***", "Accept": "text/html" })
        );
        assert!(!payload.to_string().contains("toor"));
        assert!(!payload.to_string().contains("hunter2"));
    }

    #[test]
    fn keeps_within_what_the_server_stores() {
        let mut captured = captured();
        captured.class = "a".repeat(300);
        captured.message = "  ".to_string();

        let payload = build(captured, &settings());

        assert_eq!(payload["exception"]["class"].as_str().unwrap().len(), 255);
        // An empty message would be refused, so the type stands in for it.
        assert_eq!(payload["exception"]["exception"], "a".repeat(300));

        let mut long = self::captured();
        long.message = "é".repeat(20_000);

        let payload = build(long, &settings());

        assert_eq!(
            payload["exception"]["exception"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            MAX_MESSAGE_LENGTH
        );
    }

    #[test]
    fn has_no_code_when_the_source_is_not_there() {
        let mut captured = captured();
        captured.location = Some(Location {
            file: "/nowhere/src/main.rs".to_string(),
            line: 10,
            column: None,
        });

        let payload = build(captured, &settings());

        assert_eq!(payload["exception"]["frames"][0]["code"], json!([]));
        assert_eq!(payload["exception"]["executor"], json!([]));
    }
}
