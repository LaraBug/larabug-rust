//! The routes the request scenarios call, under `/api/suite/{run}`. Each one
//! fails in its own way, and carries the run's id in its message so the
//! runner can find the report in LaraBug.

use laravel::prelude::*;
use serde_json::json;

use crate::jobs::{FailingJob, PanickingJob};

pub fn routes(route: &mut Router) {
    route.get("/", health);
    route.get("/suite/{run}/returned", returned);
    route.get("/suite/{run}/panic", panic);
    route.get("/suite/{run}/nested", nested);
    route.get("/suite/{run}/reported", reported);
    route.get("/suite/{run}/expected", expected);
    route.get("/suite/{run}/ignored", ignored);
    route.get("/suite/{run}/secret", secret);
    route.get("/suite/{run}/context", context);
    route.get("/suite/{run}/background-panic", background_panic);
    route.post("/suite/{run}/jobs/failing", dispatch_failing_job);
    route.post("/suite/{run}/jobs/panicking", dispatch_panicking_job);
}

/// The suite's own error, so a check can tell its report from anyone else's.
#[derive(Debug, thiserror::Error)]
pub enum SuiteError {
    #[error("Suite returned error [{0}]")]
    Returned(String),

    #[error("Suite nested error [{0}]")]
    Nested(String, #[source] ConfigError),
}

/// The middle of a chain of causes.
#[derive(Debug, thiserror::Error)]
#[error("the settings can't be loaded")]
pub struct ConfigError(#[source] std::io::Error);

/// An error the application told the framework not to report.
#[derive(Debug, thiserror::Error)]
#[error("Suite ignored error [{0}]")]
pub struct IgnoredError(String);

/// `GET /api`: says the application is up.
pub async fn health() -> &'static str {
    "The LaraBug suite for Rust is running."
}

/// A handler returns an error, which the framework answers with a `500`.
pub async fn returned(Params(run): Params<String>) -> laravel::Result<String> {
    Err(SuiteError::Returned(run))?
}

/// A handler panics.
pub async fn panic(Params(run): Params<String>) -> String {
    panic!("Suite panic [{run}]")
}

/// An error with two causes underneath it.
pub async fn nested(Params(run): Params<String>) -> laravel::Result<String> {
    let missing = std::fs::read_to_string("storage/app/settings.toml").map_err(ConfigError);

    match missing {
        Ok(settings) => Ok(settings),
        Err(cause) => Err(SuiteError::Nested(run, cause))?,
    }
}

/// The handler reports an error and carries on, answering `200`.
pub async fn reported(Params(run): Params<String>) -> String {
    laravel::report(laravel::Error::msg(format!("Suite reported error [{run}]")));

    "Carried on.".to_string()
}

/// An expected outcome: a `404` is not a failure, so nothing is reported.
pub async fn expected(Params(run): Params<String>) -> laravel::Result<String> {
    Err(laravel::abort_with(
        404,
        format!("Suite expected outcome [{run}]"),
    ))
}

/// An error of a type the application excluded with `dont_report`.
pub async fn ignored(Params(run): Params<String>) -> laravel::Result<String> {
    Err(IgnoredError(run))?
}

/// An error whose message quotes secrets, the way a careless application
/// leaks them. The request the runner sends carries more of them, in a
/// header, a cookie and the query string.
pub async fn secret(Params(run): Params<String>) -> laravel::Result<String> {
    laravel::context::add("api_token", "ctx-s3cret-value");

    Err(laravel::Error::msg(format!(
        "Suite secret leak [{run}] password=hunter2 api_key=sk_live_4242 \
         while connecting to postgres://suite:pg-s3cret@db.internal/suite \
         with Authorization: Bearer msg-s3cret-token"
    )))
}

/// An error with the context and the user an application would attach.
pub async fn context(Params(run): Params<String>) -> laravel::Result<String> {
    laravel::context::add("tenant", "acme");
    laravel::context::add("user", json!({ "id": 7, "plan": "pro" }));

    Err(laravel::Error::msg(format!(
        "Suite error with context [{run}]"
    )))
}

/// A panic in a task the framework does not watch. Only the SDK's panic hook
/// sees it, and the request itself answers `200`.
pub async fn background_panic(Params(run): Params<String>) -> String {
    tokio::spawn(async move {
        panic!("Suite background panic [{run}]");
    });

    "Started.".to_string()
}

/// Queues a job that fails.
pub async fn dispatch_failing_job(Params(run): Params<String>) -> laravel::Result<String> {
    let id = FailingJob { run }.dispatch().await?;

    Ok(format!("Queued as {id}"))
}

/// Queues a job that panics.
pub async fn dispatch_panicking_job(Params(run): Params<String>) -> laravel::Result<String> {
    let id = PanickingJob { run }.dispatch().await?;

    Ok(format!("Queued as {id}"))
}
