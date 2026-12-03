//! Everything the suite can fire, in one list.
//!
//! A scenario is what to do (its steps), and how to tell whether it worked
//! (what is expected to arrive in LaraBug). Every report the suite causes
//! carries the id of its run in its message, like `Suite panic [rs18c2…]`,
//! which is how the runner finds it again.

use serde_json::Value;

/// One thing the suite can do, and how to tell whether it worked.
pub struct Scenario {
    /// The name to run it by, like `exception.panic`.
    pub key: &'static str,
    /// The feature it belongs to, like `exceptions`.
    pub feature: &'static str,
    /// What it is, in a few words.
    pub name: &'static str,
    /// What should be true in LaraBug afterwards.
    pub expectation: &'static str,
    /// What the runner does, in order.
    pub steps: &'static [Step],
    /// What the runner checks.
    pub expect: Expect,
    /// What the runner cannot check, and a person has to look at in the
    /// panel. LaraBug's read API returns an issue's type, message, file,
    /// line, URL, headers and stack, but not its custom data or its user.
    pub by_eye: &'static str,
}

/// One thing the runner does to fire a scenario.
pub enum Step {
    /// A request to this application, which has to be running. `{run}` in
    /// the path is replaced with the run's id.
    Request {
        method: &'static str,
        path: &'static str,
    },
    /// One of this application's own commands, run as a new process with the
    /// run's id in `SUITE_RUN_ID`.
    Command(&'static [&'static str]),
}

/// What should have happened once the steps are done.
pub enum Expect {
    /// A report carrying the run's id arrives, and passes the check.
    Arrives(Check),
    /// No report carrying the run's id arrives.
    NothingArrives,
    /// The steps themselves succeed. For what no report can show.
    StepsSucceed,
}

/// Looks at the reports that arrived for a run, newest first, and says what
/// is wrong with them, if anything.
pub type Check = fn(&[Value]) -> Result<(), String>;

/// Every scenario, in the order they are listed and run.
pub fn all() -> Vec<Scenario> {
    vec![
        Scenario {
            key: "exception.returned",
            feature: "exceptions",
            name: "A handler returns an error",
            expectation: "One issue with the error's own type, where it happened, and the request.",
            steps: &[Step::Request {
                method: "GET",
                path: "/api/suite/{run}/returned",
            }],
            expect: Expect::Arrives(|reports| {
                let report = only(reports)?;
                contains(report, "class", "SuiteError")?;
                contains(report, "file", "src/http.rs")?;
                contains(report, "url", "/returned")?;
                equals(&report["headers"], "user-agent", "larabug-suite")
            }),
            by_eye: "The request's method, route and id, under Custom context.",
        },
        Scenario {
            key: "exception.panic",
            feature: "exceptions",
            name: "A handler panics",
            expectation: "One issue, not two, of the type panic, with the stack of where it panicked.",
            steps: &[Step::Request {
                method: "GET",
                path: "/api/suite/{run}/panic",
            }],
            expect: Expect::Arrives(|reports| {
                let report = only(reports)?;
                equals(report, "class", "panic")?;
                contains(report, "file", "src/http.rs")?;
                contains(report, "url", "/panic")?;
                has_a_stack(report)
            }),
            by_eye: "",
        },
        Scenario {
            key: "exception.nested",
            feature: "exceptions",
            name: "An error with causes",
            expectation: "One issue with the outermost error's type and message.",
            steps: &[Step::Request {
                method: "GET",
                path: "/api/suite/{run}/nested",
            }],
            expect: Expect::Arrives(|reports| {
                let report = only(reports)?;
                contains(report, "class", "SuiteError")?;
                contains(report, "exception", "Suite nested error")
            }),
            by_eye: "The two causes underneath it, under Custom context.",
        },
        Scenario {
            key: "exception.reported",
            feature: "exceptions",
            name: "An error reported while carrying on",
            expectation: "laravel::report sends the error, and the request still answers 200.",
            steps: &[Step::Request {
                method: "GET",
                path: "/api/suite/{run}/reported",
            }],
            expect: Expect::Arrives(|reports| contains(only(reports)?, "url", "/reported")),
            by_eye: "",
        },
        Scenario {
            key: "exception.expected",
            feature: "exceptions",
            name: "An expected outcome",
            expectation: "A 404 is not a failure, so nothing arrives.",
            steps: &[Step::Request {
                method: "GET",
                path: "/api/suite/{run}/expected",
            }],
            expect: Expect::NothingArrives,
            by_eye: "",
        },
        Scenario {
            key: "exception.ignored",
            feature: "exceptions",
            name: "An error type the application ignores",
            expectation: "An error excluded with dont_report does not arrive.",
            steps: &[Step::Request {
                method: "GET",
                path: "/api/suite/{run}/ignored",
            }],
            expect: Expect::NothingArrives,
            by_eye: "",
        },
        Scenario {
            key: "exception.with_secret",
            feature: "exceptions",
            name: "A message and a request carrying secrets",
            expectation: "No password, token, cookie or key reaches LaraBug.",
            steps: &[Step::Request {
                method: "GET",
                path: "/api/suite/{run}/secret?page=2&token=qry-s3cret-token",
            }],
            expect: Expect::Arrives(|reports| {
                let mut report = only(reports)?.clone();

                // The report quotes the source around the failing line, and
                // this scenario's secrets are written in that source. What
                // matters is what the application had at run time.
                if let Some(fields) = report.as_object_mut() {
                    fields.remove("executor");
                    fields.remove("executor_output");
                }

                let everything = report.to_string();

                // In the message, the context, a header, a cookie and the
                // query string. The runner sends the last three.
                for secret in [
                    "hunter2",
                    "sk_live_4242",
                    "pg-s3cret",
                    "msg-s3cret-token",
                    "ctx-s3cret-value",
                    "hdr-s3cret-token",
                    "cki-s3cret-value",
                    "qry-s3cret-token",
                ] {
                    if everything.contains(secret) {
                        return Err(format!("the secret `{secret}` reached LaraBug"));
                    }
                }

                equals(&report["headers"], "authorization", "***")?;
                equals(&report["headers"], "cookie", "***")?;
                contains(&report, "url", "page=2&token=***")
            }),
            by_eye: "The context value api_token shows as ***, under Custom context.",
        },
        Scenario {
            key: "exception.context",
            feature: "exceptions",
            name: "An error with context and a user",
            expectation: "One issue arrives.",
            steps: &[Step::Request {
                method: "GET",
                path: "/api/suite/{run}/context",
            }],
            expect: Expect::Arrives(|reports| contains(only(reports)?, "url", "/context")),
            by_eye: "The tenant acme under Custom context, and the user 7.",
        },
        Scenario {
            key: "exception.background_panic",
            feature: "exceptions",
            name: "A panic the framework does not catch",
            expectation: "A panic in a spawned task arrives through the SDK's panic hook.",
            steps: &[Step::Request {
                method: "GET",
                path: "/api/suite/{run}/background-panic",
            }],
            expect: Expect::Arrives(|reports| equals(only(reports)?, "class", "panic")),
            by_eye: "",
        },
        Scenario {
            key: "job.failing",
            feature: "jobs",
            name: "A queued job fails",
            expectation: "One issue, with where the job failed, that is not a request.",
            steps: &[
                Step::Request {
                    method: "POST",
                    path: "/api/suite/{run}/jobs/failing",
                },
                Step::Command(&["queue:work", "--stop-when-empty"]),
            ],
            expect: Expect::Arrives(|reports| {
                let report = only(reports)?;
                contains(report, "file", "src/jobs.rs")?;
                absent(report, "url")
            }),
            by_eye: "The job's name, queue, connection and attempt, under Custom context.",
        },
        Scenario {
            key: "job.panicking",
            feature: "jobs",
            name: "A queued job panics",
            expectation: "One issue, not two, of the type panic, with its stack.",
            steps: &[
                Step::Request {
                    method: "POST",
                    path: "/api/suite/{run}/jobs/panicking",
                },
                Step::Command(&["queue:work", "--stop-when-empty"]),
            ],
            expect: Expect::Arrives(|reports| {
                let report = only(reports)?;
                equals(report, "class", "panic")?;
                contains(report, "file", "src/jobs.rs")?;
                has_a_stack(report)
            }),
            by_eye: "The job's name, under Custom context.",
        },
        Scenario {
            key: "schedule.failing",
            feature: "schedule",
            name: "A scheduled task fails",
            expectation: "One issue, sent before schedule:run exits.",
            steps: &[Step::Command(&["schedule:run"])],
            expect: Expect::Arrives(|reports| contains(only(reports)?, "file", "src/console.rs")),
            by_eye: "The task's name, under Custom context.",
        },
        Scenario {
            key: "command.failing",
            feature: "commands",
            name: "A console command fails",
            expectation: "One issue, sent before the command exits.",
            steps: &[Step::Command(&["suite:fail"])],
            expect: Expect::Arrives(|reports| contains(only(reports)?, "file", "src/console.rs")),
            by_eye: "The command's name, under Custom context.",
        },
        Scenario {
            key: "sdk.test_command",
            feature: "sdk",
            name: "The larabug:test command",
            expectation: "The command sends a test report and exits with 0.",
            steps: &[Step::Command(&["larabug:test"])],
            expect: Expect::StepsSucceed,
            by_eye: "",
        },
    ]
}

/// The one report of a run. Two reports of one failure is the SDK reporting
/// it twice, which is its own kind of failure.
fn only(reports: &[Value]) -> Result<&Value, String> {
    match reports {
        [report] => Ok(report),
        [] => Err("no report arrived".to_string()),
        several => Err(format!("{} reports arrived for one failure", several.len())),
    }
}

fn equals(value: &Value, key: &str, expected: &str) -> Result<(), String> {
    if value[key] == expected {
        Ok(())
    } else {
        Err(format!(
            "expected `{key}` to be `{expected}`, found {}",
            value[key]
        ))
    }
}

fn contains(value: &Value, key: &str, expected: &str) -> Result<(), String> {
    if value[key]
        .as_str()
        .is_some_and(|text| text.contains(expected))
    {
        Ok(())
    } else {
        Err(format!(
            "expected `{key}` to contain `{expected}`, found {}",
            value[key]
        ))
    }
}

fn absent(value: &Value, key: &str) -> Result<(), String> {
    if value[key].is_null() {
        Ok(())
    } else {
        Err(format!("expected no `{key}`, found {}", value[key]))
    }
}

/// The stack as text has a line per frame. One line is only the place of the
/// failure, which is what a report without a stack has.
fn has_a_stack(report: &Value) -> Result<(), String> {
    let frames = report["error"]
        .as_str()
        .map_or(0, |stack| stack.lines().count());

    if frames > 1 {
        Ok(())
    } else {
        Err(format!("expected a stack, found {frames} frame(s)"))
    }
}
