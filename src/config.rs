use std::time::Duration;

use crate::Dsn;

/// How the SDK reports: where to, and what it says about the application.
///
/// Build one with [`Config::new`] or [`Config::from_env`], change the fields
/// you need, and pass it to [`crate::init`]:
///
/// ```no_run
/// let dsn = "https://login-key:project-key@www.larabug.com/api/log".parse().unwrap();
///
/// let mut config = larabug::Config::new(dsn);
/// config.release = Some("1.4.2".to_string());
///
/// let _larabug = larabug::init(config);
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Config {
    /// Where reports go, and the keys they are sent with.
    pub dsn: Dsn,

    /// The environment the application runs in, such as `production`.
    /// Defaults to `APP_ENV`, or `production` when that is not set.
    pub environment: String,

    /// The version of the application, such as a tag or a commit hash. LaraBug
    /// shows which release an error happened in. Defaults to `LB_RELEASE`.
    pub release: Option<String>,

    /// The name of the machine, shown with each report. Defaults to the
    /// machine's host name.
    pub host: Option<String>,

    /// Whether panics are reported. On by default.
    pub capture_panics: bool,

    /// How many reports may wait to be sent. A report that arrives when the
    /// queue is full is dropped, so a burst of errors never uses more memory
    /// than this. Defaults to 100.
    pub queue_size: usize,

    /// How long sending one report may take before it is given up. Defaults
    /// to five seconds.
    pub timeout: Duration,
}

impl Config {
    /// A configuration that reports to `dsn`, with the defaults described on
    /// each field.
    pub fn new(dsn: Dsn) -> Self {
        Self {
            dsn,
            environment: non_empty_env("APP_ENV").unwrap_or_else(|| "production".to_string()),
            release: non_empty_env("LB_RELEASE"),
            host: None,
            capture_panics: true,
            queue_size: 100,
            timeout: Duration::from_secs(5),
        }
    }

    /// A configuration read from the environment: the DSN from `LB_DSN`, the
    /// same variable the PHP SDK reads. `None` when `LB_DSN` is not set or is
    /// not a valid DSN, so an application without one simply does not report.
    pub fn from_env() -> Option<Self> {
        let dsn = non_empty_env("LB_DSN")?.parse().ok()?;

        Some(Self::new(dsn))
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}
