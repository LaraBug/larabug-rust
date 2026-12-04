//! The service provider in a real Laravel Rust application, built by the
//! framework's own test harness, reporting to a local stand-in for LaraBug.
//!
//! The SDK has one client per process, so every test here reports to the same
//! stand-in, and each looks for its own report by its path.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use larabug::laravel::LaraBugServiceProvider;
use laravel::foundation::ApplicationBuilder;
use laravel::testing::prelude::*;
use serde_json::Value;

/// The reports the stand-in received.
static RECEIVED: Mutex<Vec<Value>> = Mutex::new(Vec::new());

/// Starts the stand-in once, on a free port, and returns its DSN.
fn dsn() -> &'static str {
    static DSN: OnceLock<String> = OnceLock::new();

    DSN.get_or_init(|| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();

        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(&stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).is_ok()
                    && let Ok(report) = serde_json::from_slice(&body)
                {
                    RECEIVED.lock().unwrap().push(report);
                }
                let mut stream = &stream;
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                );
            }
        });

        format!("http://login-key:project-key@{address}/api/log")
    })
}

fn configure() -> ApplicationBuilder {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("LB_DSN", dsn()),
            ("LB_ENVIRONMENTS", "testing"),
            ("LB_RELEASE", "1.4.2"),
        ])
        .with_providers(|providers| {
            providers.add(LaraBugServiceProvider);
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/fails", fails);
                route.get("/panics", panics);
                route.get("/missing", missing);
                route.get("/carries-on", carries_on);
            });
        })
}

/// A secret for a query string.
fn query_token() -> String {
    ["q", "t0k3n", "8f2c"].join("-")
}

fn create() -> Application {
    let app = configure().create();

    // The test harness does not install the application's logger, and the
    // provider's `tracing` layer, which tells the SDK what a report came from,
    // is installed with it. `Application::run` installs it in a real
    // application. It can be installed once per process, and that one layer
    // then serves every application the tests create.
    if let Ok(guard) = app.init_logging() {
        std::mem::forget(guard);
    }

    app
}

async fn fails() -> laravel::Result<String> {
    laravel::context::add("tenant", "acme");
    laravel::context::add("api_token", "abc123");
    laravel::context::add("user", serde_json::json!({ "id": 7 }));

    Err(laravel::Error::msg("the disk is full"))
}

async fn panics() -> String {
    panic!("the report can't be read")
}

async fn missing() -> laravel::Result<String> {
    Err(laravel::abort(404))
}

async fn carries_on() -> String {
    laravel::report(std::io::Error::other("the recommendations are down"));

    "fine".to_string()
}

/// The reports about the request to `path`, once the queue has been sent.
fn reports_for(path: &str) -> Vec<Value> {
    assert!(
        larabug::flush(Duration::from_secs(5)),
        "the queue was not sent in time"
    );

    // Sent is not yet stored by the stand-in, which reads on its own thread.
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        let reports: Vec<Value> = RECEIVED
            .lock()
            .unwrap()
            .iter()
            .filter(|report| report["exception"]["custom_data"]["request"]["path"] == path)
            .cloned()
            .collect();

        if !reports.is_empty() || Instant::now() > deadline {
            return reports;
        }

        std::thread::sleep(Duration::from_millis(10));
    }
}

#[laravel::test(app = create)]
async fn a_failed_request_is_reported_with_where_it_came_from(app: Application) {
    app.get(format!("/fails?page=2&token={}", query_token()))
        .header("authorization", "Bearer s3cr3t")
        .header("user-agent", "the-test-suite")
        .await
        .assert_server_error();

    let reports = reports_for("/fails");
    assert_eq!(reports.len(), 1);

    let report = &reports[0];
    let exception = &report["exception"];
    assert_eq!(report["project"], "project-key");
    assert_eq!(exception["exception"], "the disk is full");
    assert_eq!(exception["method"], "GET");
    // The whole URL, the address and the headers come from the middleware,
    // and the secrets among them are masked.
    let url = exception["fullUrl"].as_str().unwrap();
    assert!(
        url.starts_with("http") && url.ends_with("/fails?page=2&token=***"),
        "{url}"
    );
    assert!(exception["custom_data"]["request"]["ip"].is_string());
    assert_eq!(exception["storage"]["HEADERS"]["authorization"], "***");
    assert_eq!(
        exception["storage"]["HEADERS"]["user-agent"],
        "the-test-suite"
    );
    assert!(!report.to_string().contains("s3cr3t"));
    // The token is put together here, so that it is not in this file's own
    // source, which the report quotes around the failing line.
    assert!(!report.to_string().contains(&query_token()));
    assert_eq!(exception["environment"], "testing");
    assert_eq!(exception["project_version"], "1.4.2");
    assert_eq!(exception["file"], "tests/laravel.rs");
    assert!(exception["line"].as_u64().unwrap() > 0);
    assert!(exception["custom_data"]["request"]["id"].is_string());
    assert_eq!(exception["custom_data"]["context"]["tenant"], "acme");
    assert_eq!(exception["custom_data"]["context"]["api_token"], "***");
    assert_eq!(report["user"]["id"], 7);
}

#[laravel::test(app = create)]
async fn a_panic_is_reported_once_with_the_stack_where_it_happened(app: Application) {
    app.get("/panics").await.assert_server_error();

    let reports = reports_for("/panics");
    assert_eq!(
        reports.len(),
        1,
        "the hook and the reporter both reported the panic"
    );

    let exception = &reports[0]["exception"];
    assert_eq!(exception["class"], "panic");
    assert_eq!(exception["exception"], "the report can't be read");
    assert_eq!(exception["file"], "tests/laravel.rs");

    // The stack is the one of the panicking handler, not of the reporter.
    let functions: Vec<&str> = exception["frames"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|frame| frame["function"].as_str())
        .collect();
    assert!(
        functions.iter().any(|function| function.contains("panics")),
        "{functions:?}"
    );
}

#[laravel::test(app = create)]
async fn an_expected_outcome_is_not_reported(app: Application) {
    app.get("/missing").await.assert_not_found();

    assert!(reports_for("/missing").is_empty());
}

#[laravel::test(app = create)]
async fn an_error_reported_while_carrying_on_is_reported(app: Application) {
    app.get("/carries-on").await.assert_ok();

    let reports = reports_for("/carries-on");
    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0]["exception"]["exception"],
        "the recommendations are down"
    );
    // Rust's own name for `std::io::Error`, which says `core` since io moved there.
    assert!(
        reports[0]["exception"]["class"]
            .as_str()
            .unwrap()
            .ends_with("io::error::Error")
    );
}

#[laravel::test(app = create)]
async fn the_test_command_sends_a_report_and_says_it_arrived(app: Application) {
    app.command("larabug:test").await.assert_successful();

    let arrived = RECEIVED
        .lock()
        .unwrap()
        .iter()
        .any(|report| report["exception"]["class"] == "larabug::TestReport");
    assert!(arrived);
}

#[laravel::test]
async fn the_test_command_says_why_larabug_is_off() {
    // No DSN, so the provider reports nothing, and the command says so.
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_providers(|providers| {
            providers.add(LaraBugServiceProvider);
        })
        .create();

    app.command("larabug:test")
        .await
        .assert_failed()
        .assert_error_output_contains("LB_DSN is not set");
}

/// The scans the stand-in received, once the queue has been sent.
fn scans_received() -> Vec<Value> {
    assert!(
        larabug::flush(Duration::from_secs(5)),
        "the queue was not sent in time"
    );

    RECEIVED
        .lock()
        .unwrap()
        .iter()
        .filter(|report| report["type"] == "cve_scan")
        .cloned()
        .collect()
}

#[laravel::test(app = create)]
async fn the_scan_command_sends_a_lockfile_from_disk(app: Application) {
    app.command("larabug:scan --lock tests/lockfiles/single-v3.lock")
        .await
        .assert_successful()
        .assert_output_contains("Sending 2 packages");

    let scans = scans_received();
    let scan = scans
        .iter()
        .find(|scan| scan["cargo_lock"]["packages"].as_array().unwrap().len() == 2)
        .expect("the scan arrived");

    assert_eq!(scan["project"], "project-key");
    assert_eq!(scan["cargo_lock"]["lockfile"], "Cargo.lock");
    assert_eq!(scan["cargo_lock"]["environment"], "testing");
    assert_eq!(
        scan["cargo_lock"]["packages"][1],
        serde_json::json!({ "name": "worker", "version": "0.1.0" })
    );
}

#[laravel::test]
async fn the_scan_command_sends_the_lockfile_built_into_the_application() {
    let app = configure()
        .with_config(|config, _| {
            config
                .section_mut::<larabug::laravel::LaraBugConfig>()
                .cargo_lock = Some(larabug::cargo_lock!("tests/lockfiles/workspace-v4.lock"));
        })
        .create();

    app.command("larabug:scan")
        .await
        .assert_successful()
        .assert_output_contains("Sending 6 packages");

    assert!(scans_received().iter().any(|scan| {
        scan["cargo_lock"]["packages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|package| package["version"] == "1.0.15")
    }));
}

#[laravel::test]
async fn the_scan_command_says_when_scanning_is_off() {
    let app = configure()
        .with_envs([("LB_CVE_ENABLED", "false")])
        .create();

    app.command("larabug:scan --lock tests/lockfiles/single-v3.lock")
        .await
        .assert_failed()
        .assert_error_output_contains("LB_CVE_ENABLED=false");
}

#[laravel::test(app = create)]
async fn the_scan_command_says_when_there_is_no_lockfile(app: Application) {
    app.command("larabug:scan --lock tests/lockfiles/missing.lock")
        .await
        .assert_failed()
        .assert_error_output_contains("missing.lock can't be read");
}
