//! Fires one scenario and checks what arrived.

use std::time::{Duration, SystemTime};

use laravel::http::client;
use laravel::prelude::*;
use laravel::process::Process;

use crate::config::Suite;
use crate::readback::Readback;
use crate::scenarios::{Expect, Scenario, Step};

/// How long the runner waits before it concludes that nothing arrived, and
/// how long it gives a second report of the same failure to show up.
const QUIET_PERIOD: Duration = Duration::from_secs(6);
const SECOND_REPORT_PERIOD: Duration = Duration::from_secs(3);

/// How a scenario ended.
pub enum Verdict {
    /// What was expected happened.
    Passed,
    /// It did not.
    Failed,
    /// The scenario fired, and nothing could be checked, because the suite
    /// has no API token to read LaraBug with.
    Ran,
}

pub struct Outcome {
    pub verdict: Verdict,
    pub message: String,
    /// The id every report of this run carries in its message.
    pub run: String,
}

/// Fires the scenario's steps, then checks what it expects.
pub async fn run(scenario: &Scenario, suite: &Suite, readback: Option<&Readback>) -> Outcome {
    let run = new_run_id();
    let outcome = |verdict, message: String| Outcome {
        verdict,
        message,
        run: run.clone(),
    };

    let mut commands_succeeded = true;

    for step in scenario.steps {
        match step {
            Step::Request { method, path } => {
                if let Err(problem) = request(suite, method, &path.replace("{run}", &run)).await {
                    return outcome(Verdict::Failed, problem);
                }
            }
            Step::Command(arguments) => match command(arguments, &run).await {
                Ok(succeeded) => commands_succeeded &= succeeded,
                Err(problem) => return outcome(Verdict::Failed, problem),
            },
        }
    }

    match (&scenario.expect, readback) {
        (Expect::StepsSucceed, _) if commands_succeeded => {
            outcome(Verdict::Passed, "The steps succeeded.".into())
        }
        (Expect::StepsSucceed, _) => {
            outcome(Verdict::Failed, "A command exited with an error.".into())
        }

        (_, None) => outcome(
            Verdict::Ran,
            "Fired. Not checked, without SUITE_API_TOKEN and SUITE_PROJECT_ID.".into(),
        ),

        (Expect::Arrives(check), Some(readback)) => {
            let reports = match readback.await_reports(&run).await {
                Ok(reports) if reports.is_empty() => {
                    return outcome(Verdict::Failed, "No report arrived.".into());
                }
                Ok(_) => {
                    // The first one is in. Give a second report of the same
                    // failure the time to arrive before counting them.
                    tokio::time::sleep(SECOND_REPORT_PERIOD).await;
                    readback.reports(&run).await
                }
                Err(error) => Err(error),
            };

            match reports.map(|reports| check(&reports)) {
                Ok(Ok(())) => outcome(Verdict::Passed, "The report arrived as expected.".into()),
                Ok(Err(problem)) => outcome(Verdict::Failed, problem),
                Err(error) => outcome(
                    Verdict::Failed,
                    format!("LaraBug could not be read: {error}"),
                ),
            }
        }

        (Expect::NothingArrives, Some(readback)) => {
            tokio::time::sleep(QUIET_PERIOD).await;

            match readback.reports(&run).await {
                Ok(reports) if reports.is_empty() => {
                    outcome(Verdict::Passed, "Nothing arrived, as expected.".into())
                }
                Ok(reports) => outcome(
                    Verdict::Failed,
                    format!("{} report(s) arrived, and none should have.", reports.len()),
                ),
                Err(error) => outcome(
                    Verdict::Failed,
                    format!("LaraBug could not be read: {error}"),
                ),
            }
        }
    }
}

/// An id no other run has, short enough to read in an issue's title.
fn new_run_id() -> String {
    let nanoseconds = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|time| time.as_nanos())
        .unwrap_or_default();

    format!("rs{nanoseconds:x}")
}

/// Calls this application, the way a visitor would. Every request carries a
/// secret in a header and in a cookie, which no report may show.
async fn request(suite: &Suite, method: &str, path: &str) -> Result<(), String> {
    let address = format!("{}{path}", suite.app_url.trim_end_matches('/'));

    let pending = match method {
        "POST" => client::post(&address),
        _ => client::get(&address),
    };

    pending
        .accept_json()
        .header("authorization", "Bearer hdr-s3cret-token")
        .header("cookie", "suite_session=cki-s3cret-value")
        .header("user-agent", "larabug-suite")
        .timeout(30.seconds())
        .await
        // Any answer will do: most scenarios are supposed to answer 500.
        .map(|_| ())
        .map_err(|error| format!("The application at {address} did not answer ({error}). Is it running? Set SUITE_APP_URL to where it is."))
}

/// Runs one of this application's own commands as a new process, the way
/// cron or a deploy script would. Returns whether it exited with 0.
async fn command(arguments: &[&str], run: &str) -> Result<bool, String> {
    let program = std::env::current_exe()
        .map_err(|error| format!("The suite could not find its own binary: {error}"))?;

    let mut line = vec![program.to_string_lossy().into_owned()];
    line.extend(arguments.iter().map(|argument| argument.to_string()));

    Process::new(line)
        .env("SUITE_RUN_ID", run)
        .timeout(2.minutes())
        .run()
        .await
        .map(|result| result.successful())
        .map_err(|error| format!("`{}` could not be run: {error}", arguments.join(" ")))
}
