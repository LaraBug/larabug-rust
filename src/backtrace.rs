//! Turning a stack trace into frames.
//!
//! Rust's standard library can take a stack trace (`std::backtrace`), but its
//! only stable way to read one is to print it. The printed form looks like
//! this, one numbered entry per function, with the file and line on the next
//! line when the binary has debug info:
//!
//! ```text
//!    0: std::backtrace::Backtrace::force_capture
//!              at /rustc/1a2b3c/library/std/src/backtrace.rs:312:9
//!    1: app::orders::ship
//!              at ./src/orders.rs:42:13
//!    2: <unknown>
//! ```
//!
//! So that is what is parsed here. The format is not promised to stay the
//! same, which is why everything that does not match is skipped rather than
//! treated as an error.

/// The most frames a report carries. A runaway recursion is thousands of
/// frames deep, and the first hundred say all there is to say.
const MAX_FRAMES: usize = 100;

/// One function call on the stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Frame {
    /// The function's name, such as `app::orders::ship`.
    pub function: Option<String>,
    /// The file as it is shown: relative to the application's directory for
    /// its own code, and starting at the crate's directory for a dependency.
    pub file: Option<String>,
    /// The file as it is on disk, for reading the source around the line.
    pub path: Option<String>,
    pub line: Option<u32>,
    pub column: Option<u32>,
}

impl Frame {
    /// Whether this is the application's own code, as opposed to the standard
    /// library's or a dependency's.
    pub fn is_application(&self) -> bool {
        let Some(path) = &self.path else {
            return false;
        };

        !path.starts_with("/rustc/")
            && !path.contains("/.cargo/registry/")
            && !path.contains("/.cargo/git/")
            && !path.contains("/rustlib/")
            && !path.contains("/target/")
    }
}

/// The frames of a stack trace printed by `std::backtrace::Backtrace`, without
/// the frames of the machinery that took it: the panic handler, the SDK and
/// the backtrace itself.
pub(crate) fn parse(text: &str) -> Vec<Frame> {
    let mut frames: Vec<Frame> = Vec::new();

    for line in text.lines() {
        let line = line.trim();

        if let Some(location) = line.strip_prefix("at ") {
            // The location belongs to the function on the line above it.
            if let Some(frame) = frames.last_mut()
                && frame.path.is_none()
            {
                set_location(frame, location);
            }
        } else if let Some(function) = numbered_entry(line) {
            frames.push(Frame {
                function: function_name(function),
                file: None,
                path: None,
                line: None,
                column: None,
            });
        }
    }

    let first_frame_of_interest = frames
        .iter()
        .position(|frame| !is_machinery(frame))
        .unwrap_or(0);

    frames
        .into_iter()
        .skip(first_frame_of_interest)
        .take(MAX_FRAMES)
        .collect()
}

/// The function of a numbered entry such as `12: app::main`.
fn numbered_entry(line: &str) -> Option<&str> {
    let (number, function) = line.split_once(": ")?;

    if number.is_empty() || !number.chars().all(|character| character.is_ascii_digit()) {
        return None;
    }

    Some(function.trim())
}

/// The name without the hash a symbol may end in (`::h0123456789abcdef`), and
/// nothing when the name is unknown.
fn function_name(name: &str) -> Option<String> {
    if name.is_empty() || name == "<unknown>" {
        return None;
    }

    let without_hash = match name.rsplit_once("::h") {
        Some((before, hash))
            if hash.len() == 16 && hash.chars().all(|character| character.is_ascii_hexdigit()) =>
        {
            before
        }
        _ => name,
    };

    Some(without_hash.to_string())
}

/// Reads `path:line:column` (or `path:line`) into the frame. The path is read
/// from the right, since a Windows path holds a colon of its own.
fn set_location(frame: &mut Frame, location: &str) {
    let mut parts = location.rsplitn(3, ':');
    let last = parts.next();
    let middle = parts.next();
    let rest = parts.next();

    let (path, line, column) = match (rest, middle, last) {
        (Some(path), Some(line), Some(column)) if line.parse::<u32>().is_ok() => {
            (path, line.parse().ok(), column.parse().ok())
        }
        // Only `path:line`: what was taken for the line is part of the path.
        (Some(start), Some(end), Some(line)) => (
            &location[..start.len() + 1 + end.len()],
            line.parse().ok(),
            None,
        ),
        (None, Some(path), Some(line)) => (path, line.parse().ok(), None),
        _ => (location, None, None),
    };

    frame.path = Some(path.to_string());
    frame.file = Some(display_path(path));
    frame.line = line;
    frame.column = column;
}

/// A path as it is worth reading in a stack trace: a dependency's from its
/// crate's directory, as Laravel Rust shows them too, and the application's
/// own relative to where it runs.
pub(crate) fn display_path(path: &str) -> String {
    for marker in ["/.cargo/registry/src/", "/.cargo/git/checkouts/"] {
        if let Some((_, rest)) = path.split_once(marker) {
            // Past the registry's own directory, such as `index.crates.io-1949cf8c6b5b557f/`.
            return rest
                .split_once('/')
                .map_or(rest, |(_, crate_path)| crate_path)
                .to_string();
        }
    }

    if let Some(relative) = path.strip_prefix("./") {
        return relative.to_string();
    }

    if let Ok(directory) = std::env::current_dir()
        && let Some(directory) = directory.to_str()
        && let Some(relative) = path.strip_prefix(directory)
        && let Some(relative) = relative.strip_prefix('/')
    {
        return relative.to_string();
    }

    path.to_string()
}

/// Whether a frame belongs to the code that took the stack trace rather than
/// to the code that failed.
fn is_machinery(frame: &Frame) -> bool {
    let Some(function) = &frame.function else {
        return true;
    };

    // The SDK's own tests are the failing code when they take a stack trace.
    if function.contains("::tests::") {
        return false;
    }

    // The SDK's own code. An inlined function is named without its module in
    // a release build with line tables (`report_error<E>` rather than
    // `larabug::client::report_error<E>`), so it is also recognised by the
    // file it is in. The standard library's files are all under `/rustc/`.
    let is_the_sdk = function.starts_with("larabug::") || function.starts_with("<larabug::");
    let in_machinery_file = frame
        .path
        .as_deref()
        .is_some_and(|path| path.starts_with("/rustc/") || is_an_sdk_file(path));
    if is_the_sdk || in_machinery_file {
        return true;
    }

    // The `<` forms are trait implementations, such as the panic hook being
    // called through `<Box<F> as Fn>::call`.
    let machinery = [
        "std::",
        "core::",
        "alloc::",
        "<std::",
        "<core::",
        "<alloc::",
        "backtrace::",
        "laravel_core::errors::panic",
        "rust_begin_unwind",
        "__rust",
        "__rustc::",
    ];

    machinery.iter().any(|prefix| function.starts_with(prefix))
}

/// Whether the file is one of the SDK's files that run while a stack trace is
/// taken. Compared the way the files are shown, since the compiler names them
/// the same way in the stack trace as in `file!()`, relative or absolute.
fn is_an_sdk_file(path: &str) -> bool {
    let this_file = file!();
    let directory = this_file.strip_suffix("backtrace.rs").unwrap_or(this_file);
    let shown = display_path(path);

    ["client.rs", "lib.rs", "panic.rs", "laravel.rs"]
        .iter()
        .any(|file| shown == display_path(&format!("{directory}{file}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRINTED: &str = "   0: std::backtrace_rs::backtrace::libunwind::trace
             at /rustc/abc123/library/std/src/../../backtrace/src/backtrace/libunwind.rs:117:9
   1: std::backtrace::Backtrace::force_capture
             at /rustc/abc123/library/std/src/backtrace.rs:312:13
   2: larabug::client::report_error
             at ./src/client.rs:80:20
   3: core::panicking::panic_fmt
             at /rustc/abc123/library/core/src/panicking.rs:75:14
   4: app::orders::ship::h0123456789abcdef
             at ./src/orders.rs:42:13
   5: tokio::runtime::task::harness::poll
             at /home/taylor/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/tokio-1.48.0/src/runtime/task/harness.rs:473:19
   6: <unknown>
   7: app::main
             at C:\\Users\\taylor\\app\\src\\main.rs:9
";

    #[test]
    fn reads_each_function_with_its_file_and_line() {
        let frames = parse(PRINTED);

        assert_eq!(frames[0].function.as_deref(), Some("app::orders::ship"));
        assert_eq!(frames[0].file.as_deref(), Some("src/orders.rs"));
        assert_eq!(frames[0].line, Some(42));
        assert_eq!(frames[0].column, Some(13));
        assert!(frames[0].is_application());
    }

    #[test]
    fn leaves_out_the_frames_that_took_the_trace() {
        let frames = parse(PRINTED);

        assert_eq!(frames.len(), 4);
        assert!(
            frames.iter().all(|frame| !frame
                .function
                .as_deref()
                .unwrap_or("")
                .starts_with("std::"))
        );
    }

    #[test]
    fn shows_a_dependency_from_its_crate() {
        let tokio = &parse(PRINTED)[1];

        assert_eq!(
            tokio.file.as_deref(),
            Some("tokio-1.48.0/src/runtime/task/harness.rs")
        );
        assert!(!tokio.is_application());
    }

    #[test]
    fn keeps_a_frame_without_debug_info_and_a_path_with_a_drive_letter() {
        let frames = parse(PRINTED);

        assert_eq!(frames[2].function, None);
        assert_eq!(frames[2].line, None);
        assert_eq!(
            frames[3].file.as_deref(),
            Some("C:\\Users\\taylor\\app\\src\\main.rs")
        );
        assert_eq!(frames[3].line, Some(9));
        assert_eq!(frames[3].column, None);
    }

    #[test]
    fn leaves_out_the_sdk_when_inlining_shortened_its_names() {
        // What a release build with `debug = "line-tables-only"` prints: the
        // inlined functions lose their module.
        let printed = format!(
            "   0: report_error<plain::SettingsError>
             at {sdk}client.rs:125:31
   1: index<u32>
             at /rustc/abc123/library/core/src/slice/index.rs:238:10
   2: main
             at ./examples/plain.rs:21:9
",
            sdk = file!().strip_suffix("backtrace.rs").unwrap()
        );

        let frames = parse(&printed);

        assert_eq!(frames[0].function.as_deref(), Some("main"));
        assert_eq!(frames[0].file.as_deref(), Some("examples/plain.rs"));
    }

    #[test]
    fn ignores_what_it_does_not_understand() {
        assert!(parse("").is_empty());
        assert!(parse("disabled backtrace").is_empty());
        assert!(parse("unsupported backtrace\n  at nowhere").is_empty());
    }

    #[test]
    fn reads_a_real_backtrace() {
        let frames = parse(&std::backtrace::Backtrace::force_capture().to_string());

        // Test binaries are built with debug info, so this very function is
        // the first frame after the machinery, with its file and line.
        let first = &frames[0];
        assert!(
            first
                .function
                .as_deref()
                .unwrap_or("")
                .contains("reads_a_real_backtrace")
        );
        assert_eq!(first.file.as_deref(), Some("src/backtrace.rs"));
        assert!(first.line.is_some());
    }
}
