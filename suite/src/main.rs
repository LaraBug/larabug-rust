use std::process::ExitCode;

/// Serves the application, or runs the command named on the command line,
/// such as `queue:work` or `schedule:run`.
fn main() -> ExitCode {
    app::configure().run()
}
