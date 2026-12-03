//! The suite's own settings, read from the environment.

use laravel::config::Section;

#[derive(Debug, Clone, Section)]
pub struct Suite {
    /// The LaraBug the suite reads results back from. The SDK itself reports
    /// to the address in `LB_DSN`.
    #[env("SUITE_LARABUG_URL", default = "http://127.0.0.1:8765")]
    pub larabug_url: String,

    /// The id of the LaraBug application the reports arrive in, as it is in
    /// the address of its page in the panel.
    #[env("SUITE_PROJECT_ID")]
    pub project_id: Option<String>,

    /// A LaraBug API token, so `suite:run` can read reports back and check
    /// them. Without it every scenario still fires, and nothing is checked.
    #[env("SUITE_API_TOKEN")]
    pub api_token: Option<String>,

    /// Where this application is running, for the scenarios that are a
    /// request.
    #[env("SUITE_APP_URL", default = "http://127.0.0.1:8000")]
    pub app_url: String,

    /// How many seconds a check waits for a report to arrive.
    #[env("SUITE_ASSERT_TIMEOUT", default = 30)]
    pub assert_timeout: u64,
}
