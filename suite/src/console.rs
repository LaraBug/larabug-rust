//! The suite's commands and its schedule.

use laravel::config::Section;
use laravel::console::{Console, command};
use laravel::schedule::{self, Schedule};

use crate::config::Suite;
use crate::readback::Readback;
use crate::runner::{self, Verdict};
use crate::scenarios;

/// List every scenario the suite can fire.
#[command("suite:list")]
pub async fn list(console: &mut Console) {
    let mut feature = "";

    for scenario in scenarios::all() {
        if scenario.feature != feature {
            feature = scenario.feature;
            console.line("");
            console.info(feature);
        }

        let checked = match scenario.expect {
            scenarios::Expect::Arrives(_) | scenarios::Expect::NothingArrives => {
                "checked in LaraBug"
            }
            scenarios::Expect::StepsSucceed => "checked by its exit code",
        };

        console.line(format!(
            "  {:<28} {} ({checked})",
            scenario.key, scenario.name
        ));
        console.line(format!("  {:<28} {}", "", scenario.expectation));

        if !scenario.by_eye.is_empty() {
            console.line(format!("  {:<28} By eye: {}", "", scenario.by_eye));
        }
    }
}

/// Fire the suite's scenarios and check what arrived in LaraBug.
#[command("suite:run")]
pub async fn run(
    /// Only the scenarios of this feature, like `exceptions`.
    #[arg(long)]
    feature: Option<String>,
    /// Only this scenario, like `exception.panic`.
    #[arg(long)]
    scenario: Option<String>,
    console: &mut Console,
    suite: Section<Suite>,
) -> u8 {
    let selected: Vec<_> = scenarios::all()
        .into_iter()
        .filter(|candidate| {
            feature
                .as_deref()
                .is_none_or(|feature| candidate.feature == feature)
        })
        .filter(|candidate| scenario.as_deref().is_none_or(|key| candidate.key == key))
        .collect();

    if selected.is_empty() {
        console.error("No scenario matches. Run suite:list to see what there is.");
        return 1;
    }

    let readback = Readback::from(&suite);

    if readback.is_none() {
        console.warn("SUITE_API_TOKEN or SUITE_PROJECT_ID is not set, so nothing can be checked. Every scenario only fires.");
    }

    let mut failed = 0;

    for scenario in &selected {
        let outcome = runner::run(scenario, &suite, readback.as_ref()).await;

        let verdict = match outcome.verdict {
            Verdict::Passed => "pass",
            Verdict::Failed => "FAIL",
            Verdict::Ran => "ran ",
        };

        console.line(format!(
            "{verdict}  {:<28} {}  [{}]",
            scenario.key, outcome.message, outcome.run
        ));

        if matches!(outcome.verdict, Verdict::Failed) {
            failed += 1;
        }
    }

    console.line("");

    if failed == 0 {
        console.success(format!("{} scenario(s), none failed.", selected.len()));
        0
    } else {
        console.error(format!(
            "{failed} of {} scenario(s) failed.",
            selected.len()
        ));
        1
    }
}

/// Fail, the way a broken command of an application would.
#[command("suite:fail")]
pub async fn fail() -> laravel::Result<()> {
    Err(laravel::Error::msg(format!(
        "Suite failing command [{}]",
        run_id()
    )))
}

#[schedule::tasks]
fn schedule(schedule: &mut Schedule) {
    schedule.call(scheduled_task).every_minute();
}

/// A scheduled task that fails when the suite asks it to. On a server whose
/// cron runs the schedule every minute, it does nothing.
async fn scheduled_task() -> laravel::Result<()> {
    match std::env::var("SUITE_RUN_ID") {
        Ok(run) => Err(laravel::Error::msg(format!(
            "Suite failing scheduled task [{run}]"
        ))),
        Err(_) => Ok(()),
    }
}

/// The id of the run that started this process, which the runner passes in
/// the environment.
fn run_id() -> String {
    std::env::var("SUITE_RUN_ID").unwrap_or_else(|_| "no run".to_string())
}
