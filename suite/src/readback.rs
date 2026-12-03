//! Reading reports back from LaraBug, through its API, to check that what
//! the suite fired arrived.

use std::time::Duration;

use laravel::http::client;
use serde_json::Value;

use crate::config::Suite;

/// How often LaraBug is asked again while a report has not arrived yet.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(2);

/// The LaraBug application the suite's reports arrive in.
pub struct Readback {
    url: String,
    project: String,
    token: String,
    wait: Duration,
}

impl Readback {
    /// `None` without a project id and an API token, in which case the suite
    /// fires everything and checks nothing.
    pub fn from(suite: &Suite) -> Option<Self> {
        Some(Self {
            url: suite.larabug_url.trim_end_matches('/').to_string(),
            project: suite.project_id.clone()?,
            token: suite.api_token.clone()?,
            wait: Duration::from_secs(suite.assert_timeout),
        })
    }

    /// The reports carrying the run's id, waiting for the first one to
    /// arrive. Empty when none arrived in time.
    pub async fn await_reports(&self, run: &str) -> laravel::Result<Vec<Value>> {
        let deadline = tokio::time::Instant::now() + self.wait;

        loop {
            let reports = self.reports(run).await?;

            if !reports.is_empty() || tokio::time::Instant::now() >= deadline {
                return Ok(reports);
            }

            tokio::time::sleep(ASK_AGAIN_AFTER).await;
        }
    }

    /// The reports carrying the run's id, as they are right now.
    pub async fn reports(&self, run: &str) -> laravel::Result<Vec<Value>> {
        let address = format!("{}/api/projects/{}/exceptions", self.url, self.project);

        let body: Value = client::get(address)
            .token(&self.token)
            .accept_json()
            .query([("search", run)])
            .ensure_successful()
            .await?
            .json()?;

        Ok(body["data"].as_array().cloned().unwrap_or_default())
    }
}
