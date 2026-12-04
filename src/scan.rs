//! Sending the application's dependencies to LaraBug, which checks them for
//! known vulnerabilities.
//!
//! A deployed Rust application is one binary, and the `Cargo.lock` it was
//! built from is usually not on the server. So the application builds its
//! lockfile into the binary with [`cargo_lock!`](crate::cargo_lock), and the
//! SDK's thread sends the packages in it: once when the application starts,
//! and once a day while it runs. A small file in the temporary directory
//! remembers when LaraBug last answered for this lockfile, so a program that
//! starts every minute, such as `schedule:run` under cron, still sends it once
//! a day rather than once a minute.
//!
//! Only names, versions and where each package comes from leave the
//! application, with any credentials in a git or registry URL removed.

use std::borrow::Cow;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use crate::lockfile::{self, Package};

/// How often the dependencies are sent while the application runs, and how
/// long an answer from LaraBug counts for. LaraBug skips the same lockfile
/// within a day, and scans it again against new advisories after that.
pub(crate) const SCAN_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// The most packages LaraBug takes in one scan. It refuses the whole scan
/// above this, so a larger lockfile is cut, which no real one is.
const MOST_PACKAGES: usize = 20_000;

/// The longest package name LaraBug takes. crates.io allows 64 characters.
const LONGEST_NAME: usize = 214;

/// The longest source LaraBug takes. Only a git URL with a long path comes
/// near it.
const LONGEST_SOURCE: usize = 500;

/// An application's `Cargo.lock`, built into its binary by
/// [`cargo_lock!`](crate::cargo_lock).
///
/// Give it to the SDK in [`Config::cargo_lock`](crate::Config::cargo_lock),
/// or with Laravel Rust in `LaraBugConfig::cargo_lock`.
#[derive(Clone)]
pub struct CargoLock {
    text: Cow<'static, str>,
    /// Whether the application was built with debug assertions, which is what
    /// a debug build is. Read where the macro expands, in the application's
    /// own crate, so the SDK's own build profile does not decide it.
    debug_build: bool,
}

impl CargoLock {
    /// Used by [`cargo_lock!`](crate::cargo_lock). Not part of the API.
    #[doc(hidden)]
    pub const fn __embedded(text: &'static str, debug_build: bool) -> Self {
        Self {
            text: Cow::Borrowed(text),
            debug_build,
        }
    }

    /// A lockfile read from disk, for the `larabug:scan` command.
    #[cfg_attr(not(feature = "laravel"), allow(dead_code))]
    pub(crate) fn read(path: &Path) -> std::io::Result<Self> {
        Ok(Self {
            text: Cow::Owned(std::fs::read_to_string(path)?),
            debug_build: false,
        })
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    pub(crate) fn debug_build(&self) -> bool {
        self.debug_build
    }
}

/// The lockfile is the size of a small book, so it is never printed.
impl fmt::Debug for CargoLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CargoLock")
            .field("bytes", &self.text.len())
            .field("debug_build", &self.debug_build)
            .finish()
    }
}

/// Builds the application's `Cargo.lock` into its binary, so the SDK can send
/// LaraBug the dependencies the application was built with.
///
/// Without an argument it is the `Cargo.lock` next to the crate's
/// `Cargo.toml`. In a workspace the lockfile is at the workspace's root
/// instead, so give its path relative to the crate's `Cargo.toml`:
///
/// ```ignore
/// // crates/app/src/main.rs, in a workspace whose root is two levels up
/// config.cargo_lock = Some(larabug::cargo_lock!("../../Cargo.lock"));
/// ```
///
/// A missing lockfile fails the build, rather than a scan that never comes.
/// A changed lockfile rebuilds the crate, so the binary always carries the
/// lockfile it was built with. It adds the lockfile's size to the binary,
/// usually 50 to 200 KB.
///
/// ```
/// let mut config = larabug::Config::new("https://a:b@www.larabug.com/api/log".parse().unwrap());
/// config.cargo_lock = Some(larabug::cargo_lock!());
/// ```
#[macro_export]
macro_rules! cargo_lock {
    () => {
        $crate::CargoLock::__embedded(
            ::core::include_str!(::core::concat!(
                ::core::env!("CARGO_MANIFEST_DIR"),
                "/Cargo.lock"
            )),
            ::core::cfg!(debug_assertions),
        )
    };
    ($path:literal) => {
        $crate::CargoLock::__embedded(
            ::core::include_str!(::core::concat!(
                ::core::env!("CARGO_MANIFEST_DIR"),
                "/",
                $path
            )),
            ::core::cfg!(debug_assertions),
        )
    };
}

/// Whether the SDK sends the application's dependencies to LaraBug.
///
/// Read from `LB_CVE_ENABLED`, the PHP SDK's setting: not set is
/// [`CveScan::Auto`], `true` is [`CveScan::Always`] and `false` is
/// [`CveScan::Off`]. Nothing is sent without a lockfile, whatever this says.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum CveScan {
    /// From a release build, in any environment but `local`. The default, so
    /// `cargo run` on a laptop never sends anything.
    #[default]
    Auto,
    /// From any build in any environment, a debug build and `local` too.
    Always,
    /// Never.
    Off,
}

impl CveScan {
    /// The setting for `LB_CVE_ENABLED`'s value, when it has one.
    pub(crate) fn from_setting(enabled: Option<bool>) -> Self {
        match enabled {
            None => Self::Auto,
            Some(true) => Self::Always,
            Some(false) => Self::Off,
        }
    }

    /// Reads `true` or `false` the way `.env` files write them.
    pub(crate) fn parse_setting(value: &str) -> Option<bool> {
        match value.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Some(true),
            "false" | "0" | "no" | "off" => Some(false),
            _ => None,
        }
    }

    /// Whether this lockfile is sent by itself, in this environment.
    pub(crate) fn allows(self, lockfile: &CargoLock, environment: &str) -> bool {
        match self {
            Self::Off => false,
            Self::Always => true,
            Self::Auto => !lockfile.debug_build() && environment != "local",
        }
    }
}

/// A scan, ready to post.
#[derive(Debug)]
pub(crate) struct Scan {
    pub body: Value,
    pub content_hash: String,
    #[cfg_attr(not(feature = "laravel"), allow(dead_code))]
    pub package_count: usize,
}

/// The lockfile's SHA-256, in hex, which LaraBug uses to tell whether it
/// changed. Taken with `ring`, which the TLS stack already compiles.
pub(crate) fn content_hash(text: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, text.as_bytes())
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The body that is posted for a lockfile: `type` is `cve_scan`, and
/// `cargo_lock` has the same shape as the `npm_lock` other SDKs send, with
/// each package's source. `None` when the lockfile has no packages.
pub(crate) fn build(text: &str, project_key: &str, environment: &str) -> Option<Scan> {
    let lockfile = lockfile::read(text);
    let mut seen = std::collections::HashSet::new();

    let packages: Vec<Value> = lockfile
        .packages
        .iter()
        .filter(|package| package.name.len() <= LONGEST_NAME)
        // The same package twice is a lockfile edited by hand.
        .filter(|package| seen.insert((&package.name, &package.version, &package.source)))
        .take(MOST_PACKAGES)
        .map(package_as_json)
        .collect();

    if packages.is_empty() {
        return None;
    }

    let content_hash = content_hash(text);
    let package_count = packages.len();

    let body = json!({
        "type": "cve_scan",
        "project": project_key,
        "cargo_lock": {
            "content_hash": content_hash,
            "lockfile": "Cargo.lock",
            "environment": environment,
            "source": "rust-sdk",
            "packages": packages,
        },
    });

    Some(Scan {
        body,
        content_hash,
        package_count,
    })
}

/// One package as it is sent, with its source as Cargo wrote it. A package
/// without one is one of the application's own crates, or another crate it
/// reads from a path, and is sent without one too. That is how LaraBug tells
/// them apart and does not look them up: a crate called `app` on crates.io
/// says nothing about the application's own `app`. LaraBug only looks up
/// crates from crates.io, and lists the rest with where they came from.
fn package_as_json(package: &Package) -> Value {
    match &package.source {
        Some(source) => json!({
            "name": package.name,
            "version": package.version,
            "source": truncate(&without_credentials(source), LONGEST_SOURCE),
        }),
        None => json!({
            "name": package.name,
            "version": package.version,
        }),
    }
}

/// At most `length` bytes of `text`, cut at a character's edge. A source is
/// read by its start (`registry+`, `git+`), so the end is what can go.
fn truncate(text: &str, length: usize) -> String {
    let mut end = text.len().min(length);

    while !text.is_char_boundary(end) {
        end -= 1;
    }

    text[..end].to_string()
}

/// A source with the credentials in its URL removed. Cargo writes a git URL
/// to the lockfile as the application's `Cargo.toml` gives it, and a private
/// repository's URL often carries a token, as the user name
/// (`https://ghp_…@github.com/…`) as often as the password. So everything
/// before the `@` goes, and secret query parameters are masked.
pub(crate) fn without_credentials(source: &str) -> String {
    let Some(scheme_end) = source.find("://") else {
        return source.to_string();
    };

    let (scheme, rest) = source.split_at(scheme_end + 3);
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(authority_end);

    let host = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };

    crate::mask::mask_query(&format!("{scheme}{host}{path}"))
}

/// What LaraBug made of a scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ScanOutcome {
    /// The SDK is not running.
    #[cfg_attr(not(feature = "laravel"), allow(dead_code))]
    NotRunning,
    /// The lockfile has no packages in it.
    NothingToSend,
    /// LaraBug asked the SDK to pause a moment ago, so it was not sent.
    NotSent,
    /// LaraBug stored the lockfile and is scanning it.
    Queued,
    /// LaraBug had the same lockfile from less than a day ago, so it skipped
    /// it.
    Unchanged,
    /// LaraBug skipped it for another reason, such as a plan without CVE
    /// scanning, with its reason and message.
    Skipped {
        reason: String,
        message: Option<String>,
    },
    /// A success LaraBug did not say more about.
    Accepted,
    /// LaraBug refused it, with this status and its message.
    Refused {
        status: u16,
        message: Option<String>,
    },
    /// No answer came back: the server is unreachable, or too slow.
    NoAnswer,
}

impl ScanOutcome {
    /// Reads LaraBug's answer. The answer to a lockfile alone is either
    /// `{"skipped": "plan"}` for the whole request, or `{"scans": {…}}` with
    /// what became of each lockfile (`queued`, or `skipped: unchanged`). The
    /// first form is what the composer-only scan answers, so both are read.
    pub(crate) fn from_answer(status: u16, body: &str) -> Self {
        let json: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let message = ["message", "error"]
            .iter()
            .find_map(|key| json[*key].as_str())
            .map(str::to_string);

        if !(200..300).contains(&status) {
            return Self::Refused { status, message };
        }

        let mut answers: Vec<&Map<String, Value>> = Vec::new();
        if let Some(answer) = json.as_object() {
            answers.push(answer);
        }
        if let Some(scans) = json["scans"].as_object() {
            answers.extend(scans.values().filter_map(Value::as_object));
        }

        if answers
            .iter()
            .any(|answer| answer.get("queued").and_then(Value::as_bool) == Some(true))
        {
            return Self::Queued;
        }

        match answers
            .iter()
            .find_map(|answer| answer.get("skipped").and_then(Value::as_str))
        {
            Some("unchanged") => Self::Unchanged,
            Some(reason) => Self::Skipped {
                reason: reason.to_string(),
                message,
            },
            None => Self::Accepted,
        }
    }

    /// Whether LaraBug answered, so asking again before a day has passed
    /// would only get the same answer. A server error or no answer at all is
    /// worth trying again at the next start.
    pub(crate) fn is_an_answer(&self) -> bool {
        match self {
            Self::Queued | Self::Unchanged | Self::Skipped { .. } | Self::Accepted => true,
            Self::Refused { status, .. } => *status < 500,
            Self::NotRunning | Self::NothingToSend | Self::NotSent | Self::NoAnswer => false,
        }
    }
}

/// Where the SDK notes when LaraBug last answered a scan of this lockfile, for
/// this application on this server. The name is a hash of all three, so
/// another application, or a new lockfile after a deploy, has its own.
pub(crate) fn stamp_path(
    directory: &Path,
    server: &str,
    project_key: &str,
    content_hash: &str,
) -> PathBuf {
    let key = self::content_hash(&[server, project_key, content_hash].join("\n"));

    directory.join(format!("larabug-cargo-lock-{}", &key[..16]))
}

/// When LaraBug last answered a scan, if a stamp says so.
pub(crate) fn read_stamp(path: &Path) -> Option<SystemTime> {
    let seconds: u64 = std::fs::read_to_string(path).ok()?.trim().parse().ok()?;

    UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
}

/// Notes that LaraBug answered a scan at `at`. Written to a file of its own
/// and then renamed over the stamp, so a reader never sees half of it and a
/// symbolic link planted at the stamp's name is replaced, not followed. A
/// stamp that cannot be written costs one scan at the next start.
pub(crate) fn write_stamp(path: &Path, at: SystemTime) {
    use std::io::Write;

    let seconds = at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let unique = format!(
        "{}.{}.tmp",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos()
    );
    let temporary = path.with_extension(unique);

    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .and_then(|mut file| file.write_all(seconds.to_string().as_bytes()))
        .and_then(|()| std::fs::rename(&temporary, path));

    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);
        crate::debug!("LaraBug could not note when it last sent the dependencies: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rules LaraBug checks `cargo_lock` against (larabug-app's
    /// `docs/cve-scan-payload.md`): a 64 character hex hash, `Cargo.lock`,
    /// `rust-sdk`, an environment of at most 100 characters, and a list of at
    /// most 20,000 packages, each with a name of at most 214 characters, a
    /// version, and a source of at most 500 characters or none.
    fn assert_valid_for_the_server(body: &Value) {
        assert_eq!(body["type"], "cve_scan");
        assert!(body["project"].is_string());

        let lock = body["cargo_lock"]
            .as_object()
            .expect("cargo_lock is an object");
        let hash = lock["content_hash"].as_str().unwrap();
        assert_eq!(hash.len(), 64);
        assert!(hash.chars().all(|character| character.is_ascii_hexdigit()));
        assert_eq!(lock["lockfile"], "Cargo.lock");
        assert_eq!(lock["source"], "rust-sdk");
        assert!(lock["environment"].as_str().unwrap().len() <= 100);

        let packages = lock["packages"].as_array().expect("packages is a list");
        assert!(!packages.is_empty() && packages.len() <= MOST_PACKAGES);

        for package in packages {
            let name = package["name"].as_str().unwrap();
            assert!(!name.is_empty() && name.len() <= LONGEST_NAME, "{package}");
            assert!(
                !package["version"].as_str().unwrap().is_empty(),
                "{package}"
            );
            if let Some(source) = package.get("source") {
                let source = source.as_str().expect("a source is text");
                assert!(
                    !source.is_empty() && source.len() <= LONGEST_SOURCE,
                    "{package}"
                );
            }
        }
    }

    #[test]
    fn builds_a_scan_the_server_accepts() {
        let text = include_str!("../tests/lockfiles/workspace-v4.lock");
        let scan = build(text, "project-key", "production").unwrap();

        assert_valid_for_the_server(&scan.body);
        assert_eq!(scan.package_count, 6);
        assert_eq!(scan.content_hash, content_hash(text));
        assert_eq!(scan.body["project"], "project-key");
        assert_eq!(scan.body["cargo_lock"]["environment"], "production");
    }

    #[test]
    fn sends_each_package_with_its_source_and_the_applications_own_without() {
        let text = include_str!("../tests/lockfiles/workspace-v4.lock");
        let scan = build(text, "project-key", "production").unwrap();
        let packages = scan.body["cargo_lock"]["packages"].as_array().unwrap();

        assert_eq!(packages[0], json!({ "name": "app", "version": "0.1.0" }));
        assert_eq!(
            packages[1],
            json!({
                "name": "itoa",
                "version": "0.4.8",
                "source": "registry+https://github.com/rust-lang/crates.io-index",
            })
        );
        assert_eq!(
            packages[2],
            json!({
                "name": "itoa",
                "version": "1.0.15",
                "source": "git+https://github.com/dtolnay/itoa?tag=1.0.15#e2766b868e4ac1ae2bf5bea1ac43d4c0da23b899",
            })
        );
        assert_eq!(packages[5], json!({ "name": "shared", "version": "0.1.0" }));
    }

    #[test]
    fn strips_credentials_from_git_and_registry_urls() {
        let text = r#"version = 4

[[package]]
name = "billing"
version = "0.3.0"
source = "git+https://deploy:ghp_s3cr3tT0k3n@github.com/acme/billing?branch=main#4a5b6c7d"

[[package]]
name = "invoices"
version = "1.2.0"
source = "git+https://ghp_0nlyAT0k3n@github.com/acme/invoices#8e9f0a1b"

[[package]]
name = "internal-http"
version = "2.0.0"
source = "sparse+https://ci:hunter2@crates.acme.dev/index/"

[[package]]
name = "metrics"
version = "0.1.0"
source = "git+ssh://git@github.com/acme/metrics?rev=abc#abcdef"
"#;
        let scan = build(text, "project-key", "production").unwrap();
        let sent = scan.body.to_string();

        assert_valid_for_the_server(&scan.body);
        for secret in [
            "ghp_s3cr3tT0k3n",
            "ghp_0nlyAT0k3n",
            "deploy",
            "hunter2",
            "ci:",
        ] {
            assert!(!sent.contains(secret), "{secret} was sent");
        }

        let sources: Vec<&str> = scan.body["cargo_lock"]["packages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|package| package["source"].as_str().unwrap())
            .collect();
        assert_eq!(
            sources,
            vec![
                "git+https://github.com/acme/billing?branch=main#4a5b6c7d",
                "git+https://github.com/acme/invoices#8e9f0a1b",
                "sparse+https://crates.acme.dev/index/",
                "git+ssh://github.com/acme/metrics?rev=abc#abcdef",
            ]
        );
    }

    #[test]
    fn cuts_a_source_longer_than_the_server_takes() {
        let long = format!("git+https://github.com/acme/{}#4a5b", "é".repeat(400));
        let text =
            format!("[[package]]\nname = \"deep\"\nversion = \"1.0.0\"\nsource = \"{long}\"\n");
        let scan = build(&text, "project-key", "production").unwrap();

        assert_valid_for_the_server(&scan.body);
        let source = scan.body["cargo_lock"]["packages"][0]["source"]
            .as_str()
            .unwrap();
        assert!(source.starts_with("git+https://github.com/acme/"));
    }

    #[test]
    fn masks_a_secret_in_a_source_query() {
        assert_eq!(
            without_credentials(
                "git+https://git.acme.dev/billing?branch=main&access_token=abc#4a5b"
            ),
            "git+https://git.acme.dev/billing?branch=main&access_token=***#4a5b"
        );
        assert_eq!(without_credentials("path"), "path");
    }

    #[test]
    fn keeps_the_same_crate_at_two_versions_and_drops_exact_repeats() {
        let text = r#"
[[package]]
name = "hashbrown"
version = "0.14.5"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "hashbrown"
version = "0.15.2"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "hashbrown"
version = "0.15.2"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;
        let scan = build(text, "project-key", "production").unwrap();
        let versions: Vec<&str> = scan.body["cargo_lock"]["packages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|package| package["version"].as_str().unwrap())
            .collect();

        assert_eq!(versions, vec!["0.14.5", "0.15.2"]);
    }

    #[test]
    fn stays_within_the_servers_limits() {
        let mut text = String::new();
        for number in 0..MOST_PACKAGES + 5 {
            text.push_str(&format!(
                "[[package]]\nname = \"crate-{number}\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n"
            ));
        }
        text.push_str(&format!(
            "[[package]]\nname = \"{}\"\nversion = \"1.0.0\"\n",
            "a".repeat(LONGEST_NAME + 1)
        ));

        let scan = build(&text, "project-key", "production").unwrap();

        assert_valid_for_the_server(&scan.body);
        assert_eq!(scan.package_count, MOST_PACKAGES);
    }

    #[test]
    fn builds_nothing_from_a_lockfile_without_packages() {
        assert!(build("", "project-key", "production").is_none());
        assert!(build("version = 4\n", "project-key", "production").is_none());
    }

    #[test]
    fn the_macro_embeds_the_lockfile_of_the_crate_that_calls_it() {
        let own = crate::cargo_lock!();
        assert_eq!(own.text(), include_str!("../Cargo.lock"));
        assert_eq!(own.debug_build(), cfg!(debug_assertions));

        let other = crate::cargo_lock!("tests/lockfiles/single-v3.lock");
        assert!(other.text().contains("name = \"worker\""));
        assert!(!format!("{other:?}").contains("worker"));
    }

    #[test]
    fn sends_by_itself_only_from_a_release_build_outside_local() {
        let release = CargoLock::__embedded("", false);
        let debug = CargoLock::__embedded("", true);

        assert!(CveScan::Auto.allows(&release, "production"));
        assert!(CveScan::Auto.allows(&release, "staging"));
        assert!(!CveScan::Auto.allows(&release, "local"));
        assert!(!CveScan::Auto.allows(&debug, "production"));
        assert!(CveScan::Always.allows(&debug, "local"));
        assert!(!CveScan::Off.allows(&release, "production"));

        assert_eq!(CveScan::from_setting(None), CveScan::Auto);
        assert_eq!(CveScan::from_setting(Some(true)), CveScan::Always);
        assert_eq!(CveScan::from_setting(Some(false)), CveScan::Off);
        assert_eq!(CveScan::parse_setting(" FALSE "), Some(false));
        assert_eq!(CveScan::parse_setting("1"), Some(true));
        assert_eq!(CveScan::parse_setting("maybe"), None);
    }

    #[test]
    fn reads_what_larabug_answered() {
        assert_eq!(
            ScanOutcome::from_answer(
                202,
                r#"{"scans":{"cargo":{"snapshot_id":"a1","queued":true}}}"#
            ),
            ScanOutcome::Queued
        );
        assert_eq!(
            ScanOutcome::from_answer(
                200,
                r#"{"scans":{"cargo":{"skipped":"unchanged","snapshot_id":"a1"}}}"#
            ),
            ScanOutcome::Unchanged
        );
        assert_eq!(
            ScanOutcome::from_answer(200, r#"{"skipped":"unchanged","snapshot_id":"a1"}"#),
            ScanOutcome::Unchanged
        );
        assert_eq!(
            ScanOutcome::from_answer(202, r#"{"snapshot_id":"a1","queued":true}"#),
            ScanOutcome::Queued
        );
        assert_eq!(
            ScanOutcome::from_answer(
                200,
                r#"{"skipped":"plan","message":"CVE scanning is not included in the Free plan."}"#
            ),
            ScanOutcome::Skipped {
                reason: "plan".to_string(),
                message: Some("CVE scanning is not included in the Free plan.".to_string()),
            }
        );
        assert_eq!(
            ScanOutcome::from_answer(
                403,
                r#"{"error":"feature_disabled","feature":"rust","message":"The Rust SDK is in beta and is not enabled for this account."}"#
            ),
            ScanOutcome::Refused {
                status: 403,
                message: Some(
                    "The Rust SDK is in beta and is not enabled for this account.".to_string()
                ),
            }
        );
        assert_eq!(
            ScanOutcome::from_answer(
                422,
                r#"{"error":"Did not receive a valid composer_lock payload"}"#
            ),
            ScanOutcome::Refused {
                status: 422,
                message: Some("Did not receive a valid composer_lock payload".to_string()),
            }
        );
        assert_eq!(
            ScanOutcome::from_answer(200, "not json"),
            ScanOutcome::Accepted
        );
        assert_eq!(
            ScanOutcome::from_answer(502, "<html>"),
            ScanOutcome::Refused {
                status: 502,
                message: None
            }
        );
    }

    #[test]
    fn only_an_answer_counts_for_a_day() {
        assert!(ScanOutcome::Unchanged.is_an_answer());
        assert!(
            ScanOutcome::Refused {
                status: 403,
                message: None
            }
            .is_an_answer()
        );
        assert!(
            ScanOutcome::Refused {
                status: 402,
                message: None
            }
            .is_an_answer()
        );
        assert!(
            !ScanOutcome::Refused {
                status: 503,
                message: None
            }
            .is_an_answer()
        );
        assert!(!ScanOutcome::NoAnswer.is_an_answer());
        assert!(!ScanOutcome::NotSent.is_an_answer());
    }

    #[test]
    fn notes_when_larabug_last_answered() {
        let directory =
            std::env::temp_dir().join(format!("larabug-stamp-test-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();

        let path = stamp_path(&directory, "https://www.larabug.com/api/log", "key", "hash");
        let at = UNIX_EPOCH + Duration::from_secs(1_796_213_355);

        assert_eq!(read_stamp(&path), None);
        write_stamp(&path, at);
        assert_eq!(read_stamp(&path), Some(at));
        write_stamp(&path, at + SCAN_EVERY);
        assert_eq!(read_stamp(&path), Some(at + SCAN_EVERY));

        // Another lockfile or another application has a stamp of its own.
        assert_ne!(
            path,
            stamp_path(
                &directory,
                "https://www.larabug.com/api/log",
                "key",
                "other"
            )
        );
        assert_ne!(
            path,
            stamp_path(
                &directory,
                "https://www.larabug.com/api/log",
                "other",
                "hash"
            )
        );

        // Nothing but the stamp is left behind.
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&directory);
    }
}
