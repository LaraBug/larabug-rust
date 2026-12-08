//! Telemetry in a real Laravel Rust application, built by the framework's
//! own test harness, sending to a local stand-in for LaraBug.
//!
//! The SDK installs the process's tracer provider and logger once, so this
//! file is a test binary of its own, with one test that runs every kind of
//! work and then reads what arrived.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use larabug::laravel::LaraBugServiceProvider;
use laravel::config::queue::{ConnectionConfig, FailedJobs};
use laravel::console::{Console, clap};
use laravel::foundation::ApplicationBuilder;
use laravel::http::client;
use laravel::queue::{Driver, Queueable, Reservation, ReservedJob};
use laravel::testing::prelude::*;
use serde_json::Value;

/// Every body the stand-in received.
static RECEIVED: Mutex<Vec<Value>> = Mutex::new(Vec::new());

/// The trace a caller of the first request sends.
const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const CALLER: &str = "00f067aa0ba902b7";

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
                    && let Ok(body) = serde_json::from_slice(&body)
                {
                    RECEIVED.lock().unwrap().push(body);
                }
                let mut stream = &stream;
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"accepted\":1}",
                );
            }
        });

        format!("http://login-key:project-key@{address}/api/log")
    })
}

/// The secrets the test sends. Put together at run time, so they are not in
/// this file's own source, which an error report quotes around its line.
fn bearer() -> String {
    ["s3", "cr", "3t"].concat()
}

fn api_token() -> String {
    ["abc", "123"].concat()
}

fn query_token() -> String {
    ["q", "t0k3n"].concat()
}

/// A queue in memory, which `queue:work` empties in the test's process.
#[derive(Clone, Default)]
struct MemoryQueue(Arc<Mutex<VecDeque<String>>>);

struct MemoryJob(String);

impl Driver for MemoryQueue {
    type Job = MemoryJob;

    async fn push(&self, _queue: &str, payload: String, _delay: Duration) -> laravel::Result<()> {
        self.0.lock().unwrap().push_back(payload);
        Ok(())
    }

    async fn reserve(&self, _queues: &[String]) -> laravel::Result<Option<MemoryJob>> {
        Ok(self.0.lock().unwrap().pop_front().map(MemoryJob))
    }

    async fn clear(&self, _queue: &str) -> laravel::Result<u64> {
        Ok(0)
    }
}

impl ReservedJob for MemoryJob {
    fn queue(&self) -> &str {
        "receipts"
    }

    fn payload(&self) -> &str {
        &self.0
    }

    fn attempts(&self) -> u32 {
        1
    }

    async fn renew(&self) -> laravel::Result<Reservation> {
        Ok(Reservation::Held)
    }

    async fn delete(&self) -> laravel::Result<Reservation> {
        Ok(Reservation::Held)
    }

    async fn release(&self, _delay: Duration) -> laravel::Result<Reservation> {
        Ok(Reservation::Held)
    }
}

#[derive(Queueable)]
struct SendReceipt;

#[laravel::queue::job(queue = "receipts")]
impl SendReceipt {
    async fn handle(self) -> laravel::Result<()> {
        laravel::cache::put("receipt:7", "sending", Duration::from_secs(60)).await?;
        Err(laravel::Error::msg("the mail server is down"))
    }
}

#[derive(Queueable)]
struct RecordCharge;

#[laravel::queue::job(queue = "receipts")]
impl RecordCharge {
    async fn handle(self) {}
}

/// Generate the monthly report.
#[derive(clap::Parser)]
#[command(name = "report")]
struct Report;

#[laravel::console::command]
impl Report {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        console.info("Reported");
        Ok(())
    }
}

async fn charge() -> laravel::Result<String> {
    laravel::queue::dispatch(SendReceipt).await?;
    laravel::queue::dispatch(RecordCharge).await?;
    laravel::cache::put("order:7", "charging", Duration::from_secs(60)).await?;
    let _: Option<String> = laravel::cache::get("customer:8213").await?;
    laravel::mail::to("taylor@laravel.com")
        .send(
            laravel::mail::Message::new()
                .subject("Receipt")
                .text("Paid"),
        )
        .await?;
    let _http = client::fake().with("payments.test/*", client::sequence().push(201));
    client::post(format!(
        "https://payments.test/charges/42?token={}",
        query_token()
    ))
    .await?;
    tracing::warn!(order = 7, api_token = %api_token(), "the charge needed a second try");

    Ok("charged".to_string())
}

async fn refund() -> laravel::Result<String> {
    Err(laravel::Error::msg("the refund gateway timed out"))
}

fn configure() -> ApplicationBuilder {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("LB_DSN", dsn()),
            ("LB_ENVIRONMENTS", "testing"),
            ("LB_RELEASE", "1.4.2"),
            ("LB_TELEMETRY", "true"),
            ("LB_REQUEST_SAMPLE_RATE", "1"),
            ("LB_LOGS_LEVEL", "warning"),
        ])
        .with_providers(|providers| {
            providers.add(LaraBugServiceProvider);
        })
        .with_config(|config, _| {
            config.queue.add_connection(
                "memory",
                ConnectionConfig::custom("memory").queue("receipts"),
            );
            config.queue.default = "memory".to_owned();
            config.queue.failed = FailedJobs::Discard;
        })
        .with_services(|app| {
            let jobs = MemoryQueue::default();
            app.queue().extend("memory", move |_, _| {
                let jobs = jobs.clone();
                async move { Ok(jobs) }
            });
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.post("/orders/{order}/charge", charge);
                route.post("/orders/{order}/refund", refund);
            });
        })
        .with_commands(|commands, _| {
            commands.add::<Report>();
        })
        .with_schedule(|schedule, _| {
            schedule
                .call(|| async { Err::<(), _>(laravel::Error::msg("cleanup failed")) })
                .name("cleanup")
                .cron("*/1 * * * *");
            schedule
                .call(|| async { Ok(()) })
                .name("skipped-task")
                .when(|| async { false });
            schedule.call(|| async { Ok(()) }).name("audited");
        })
}

fn create() -> Application {
    let app = configure().create();

    // The harness does not install the logger, which is where the SDK's
    // tracer provider and layers go in. Once per process; the one test here
    // keeps it for its whole run.
    if let Ok(guard) = app.init_logging() {
        std::mem::forget(guard);
    }

    app
}

/// The records of every batch of this type, once the SDK sent them.
fn records(batch_type: &str, key: &str) -> Vec<Value> {
    RECEIVED
        .lock()
        .unwrap()
        .iter()
        .filter(|body| body["type"] == batch_type)
        .flat_map(|body| body[key].as_array().cloned().unwrap_or_default())
        .collect()
}

fn errors() -> Vec<Value> {
    RECEIVED
        .lock()
        .unwrap()
        .iter()
        .filter(|body| body.get("exception").is_some())
        .cloned()
        .collect()
}

/// Waits for what the SDK queued to arrive at the stand-in.
fn settle() {
    assert!(
        larabug::flush(Duration::from_secs(5)),
        "the queues were not sent in time"
    );
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut seen = 0;
    while Instant::now() < deadline {
        let now = RECEIVED.lock().unwrap().len();
        if now == seen && now > 0 {
            break;
        }
        seen = now;
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `4bf92f3577b34da6…` as LaraBug writes trace ids, 8-4-4-4-12.
fn dashed(hex: &str) -> String {
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

#[laravel::test(app = create)]
async fn every_stream_arrives_as_the_php_sdk_sends_it(app: Application) {
    app.post("/orders/7/charge")
        .header("traceparent", format!("00-{TRACE}-{CALLER}-01"))
        .header("authorization", format!("Bearer {}", bearer()))
        .header("user-agent", "the-test-suite")
        .await
        .assert_ok();
    app.post("/orders/7/refund").await.assert_server_error();
    // Under `serve`, every request runs inside the server's own span, so
    // OpenTelemetry sees one long trace. Each request is still its own.
    {
        use tracing::Instrument;

        let server = tracing::info_span!("server");
        for _ in 0..2 {
            async { app.post("/orders/8/refund").await }
                .instrument(server.clone())
                .await
                .assert_server_error();
        }
    }
    app.command("report").await.assert_successful();
    let _ = app.command("schedule:run").await;
    app.command("queue:work --stop-when-empty")
        .await
        .assert_successful();

    settle();

    // Requests, with their children folded in.
    let requests = records("requests_batch", "requests");
    let charge = requests
        .iter()
        .find(|request| request["path"] == "/orders/7/charge")
        .expect("the charge was sent");
    assert_eq!(charge["method"], "POST");
    assert_eq!(charge["route_path"], "/orders/{order}/charge");
    assert_eq!(charge["status_code"], 200);
    assert!(charge["duration_ms"].as_f64().unwrap() > 0.0);
    assert_eq!(charge["sample_rate"], 1.0);
    assert_eq!(charge["environment"], "testing");
    assert_eq!(charge["release"], "1.4.2");
    assert_eq!(charge["user_agent"], "the-test-suite");
    assert!(
        charge["timestamp"].as_str().unwrap().len() == "2026-12-08 10:00:00.123".len(),
        "{}",
        charge["timestamp"]
    );
    // A request continuing a caller's trace has a trace of its own, with the
    // caller's as its parent, as the PHP SDK does with `traceparent`.
    assert_eq!(charge["parent_trace_id"], dashed(TRACE));
    let charge_trace = charge["trace_id"].as_str().unwrap().to_string();
    assert_ne!(charge_trace, dashed(TRACE));
    assert_eq!(charge_trace.len(), 36);

    assert_eq!(charge["cache_misses"], 1);
    let operations: Vec<&str> = charge["cache"]
        .as_array()
        .unwrap()
        .iter()
        .map(|call| call["op"].as_str().unwrap())
        .collect();
    assert!(
        operations.contains(&"write") && operations.contains(&"miss"),
        "{operations:?}"
    );
    let prefixes: Vec<&str> = charge["cache"]
        .as_array()
        .unwrap()
        .iter()
        .map(|call| call["key_prefix"].as_str().unwrap())
        .collect();
    assert!(prefixes.contains(&"customer:{int}"), "{prefixes:?}");

    assert_eq!(charge["mail_sent"], 1);
    assert_eq!(charge["mail"][0]["to_count"], 1);

    assert_eq!(charge["outgoing_requests"], 1);
    let outgoing = &charge["outgoing"][0];
    assert_eq!(outgoing["host"], "payments.test");
    assert_eq!(outgoing["status_code"], 201);
    assert_eq!(
        outgoing["url"],
        "https://payments.test/charges/{int}?token="
    );

    // Secrets never leave, in any stream.
    for body in RECEIVED.lock().unwrap().iter() {
        let text = body.to_string();
        for secret in [bearer(), api_token(), query_token()] {
            assert!(!text.contains(&secret), "{secret} was sent in {text}");
        }
    }
    let headers: Value = serde_json::from_str(charge["headers"].as_str().unwrap()).unwrap();
    assert_eq!(headers["authorization"], "***");

    let refund = requests
        .iter()
        .find(|request| request["path"] == "/orders/7/refund")
        .expect("the refund was sent");
    assert_eq!(refund["status_code"], 500);
    assert_eq!(refund["parent_trace_id"], "");

    let served: Vec<&Value> = requests
        .iter()
        .filter(|request| request["path"] == "/orders/8/refund")
        .collect();
    assert_eq!(served.len(), 2);
    assert_eq!(served[0]["parent_trace_id"], "");
    assert_eq!(served[1]["parent_trace_id"], "");
    assert_ne!(served[0]["trace_id"], served[1]["trace_id"]);

    // The refund's error carries the refund's trace, which links the two.
    let refund_error = errors()
        .into_iter()
        .find(|report| report["exception"]["exception"] == "the refund gateway timed out")
        .expect("the refund's error was reported");
    assert_eq!(refund_error["exception"]["trace_id"], refund["trace_id"]);

    // Jobs, from the queue worker, linked to the request that queued them.
    let jobs = records("queue_jobs_batch", "jobs");
    let failed = jobs
        .iter()
        .find(|job| {
            job["job_class"].as_str().unwrap().contains("SendReceipt") || job["status"] == "failed"
        })
        .expect("the failing job was sent");
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["queue"], "receipts");
    assert_eq!(failed["connection"], "memory");
    assert_eq!(failed["attempts"], 1);
    assert_eq!(failed["parent_trace_id"], charge_trace);
    assert_ne!(failed["trace_id"], charge_trace);
    let completed = jobs
        .iter()
        .find(|job| job["status"] == "completed")
        .expect("the completed job was sent");
    assert_eq!(completed["parent_trace_id"], charge_trace);

    // The job's error carries the job's own trace.
    let job_error = errors()
        .into_iter()
        .find(|report| report["exception"]["exception"] == "the mail server is down")
        .expect("the job's error was reported");
    assert_eq!(job_error["exception"]["trace_id"], failed["trace_id"]);

    // Commands: the application's, not the scheduler or the worker.
    let commands = records("commands_batch", "commands");
    let names: Vec<&str> = commands
        .iter()
        .map(|command| command["command"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"report"), "{names:?}");
    assert!(
        !names.contains(&"schedule:run") && !names.contains(&"queue:work"),
        "{names:?}"
    );
    let report = commands
        .iter()
        .find(|command| command["command"] == "report")
        .unwrap();
    assert_eq!(report["exit_code"], 0);

    // Scheduled tasks, from the scheduler's events: runs, failures and skips.
    let tasks = records("scheduled_tasks_batch", "scheduled_tasks");
    let status_of = |name: &str| {
        tasks
            .iter()
            .find(|task| task["task"] == name)
            .map(|task| task["status"].as_str().unwrap().to_string())
    };
    assert_eq!(status_of("cleanup").as_deref(), Some("failed"), "{tasks:?}");
    assert_eq!(
        status_of("skipped-task").as_deref(),
        Some("skipped"),
        "{tasks:?}"
    );
    assert_eq!(status_of("audited").as_deref(), Some("ran"), "{tasks:?}");
    let cleanup = tasks.iter().find(|task| task["task"] == "cleanup").unwrap();
    assert_eq!(cleanup["expression"], "*/1 * * * *");
    assert_eq!(
        tasks
            .iter()
            .filter(|task| task["task"] == "cleanup")
            .count(),
        1,
        "a failed run is one record"
    );

    // Logs at the configured level, with their trace and masked fields.
    let logs = records("logs_batch", "logs");
    let warning = logs
        .iter()
        .find(|line| line["message"] == "the charge needed a second try")
        .expect("the warning was sent");
    assert_eq!(warning["level"], "warning");
    assert_eq!(warning["context"]["order"], 7);
    assert_eq!(warning["context"]["api_token"], "***");
    assert_eq!(warning["trace_id"], charge_trace);
    assert!(
        logs.iter()
            .all(|line| line["level"] != "info" && line["level"] != "debug"),
        "lines below the level were sent"
    );
}
