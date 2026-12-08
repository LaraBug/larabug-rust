//! Sending reports, on a thread of the SDK's own.
//!
//! The application only ever puts a report in a bounded queue, which takes no
//! time and never waits: when the queue is full, the report is dropped. One
//! background thread takes reports off the queue, turns each into its JSON,
//! and posts it with a short timeout. A slow or unreachable LaraBug only ever
//! holds up that thread.
//!
//! The thread also keeps two habits of the PHP SDK:
//!
//! - The same error (same type, message, file and line) is sent at most once a
//!   minute, so an error in a hot loop does not send thousands of reports.
//! - When LaraBug answers 402 (the plan's limit is reached, or the project is
//!   deactivated) or 429 (too many requests), reports are dropped for as long
//!   as its `Retry-After` says.
//!
//! A report that could not be delivered is not sent again. The PHP SDK does
//! not retry an error report either, and a retry would hold up the reports
//! behind it.
//!
//! The same thread sends the application's dependencies, when it has its
//! `Cargo.lock` (see `scan.rs`): once at start, unless LaraBug answered for the
//! same lockfile less than a day ago, and then once a day. It waits for the
//! next one on the queue itself, with a timeout, so there is no second thread
//! and no timer. A pause LaraBug asked for holds up scans too.

use std::cell::Cell;
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::CargoLock;
use crate::capture::Captured;
use crate::payload::{self, Settings};
use crate::scan::{self, SCAN_EVERY, ScanOutcome};

/// How long the same error is not sent again. The PHP SDK's default `sleep`.
const SAME_ERROR_WINDOW: Duration = Duration::from_secs(60);

/// How long to stop sending after a 402 that does not say how long, and the
/// longest stop an answer may ask for. The PHP SDK's values.
const DEFAULT_PAUSE: Duration = Duration::from_secs(300);
const LONGEST_PAUSE: Duration = Duration::from_secs(3600);

/// How long to stop sending after a 429 that does not say how long. The
/// server's limits are counted per minute.
const DEFAULT_PAUSE_WHEN_THROTTLED: Duration = Duration::from_secs(60);

thread_local! {
    /// Set on the SDK's own thread, so a panic there is never reported, which
    /// would queue a report about the report.
    static ON_SDK_THREAD: Cell<bool> = const { Cell::new(false) };
}

/// Whether the current thread is the SDK's own.
pub(crate) fn on_sdk_thread() -> bool {
    ON_SDK_THREAD.try_with(Cell::get).unwrap_or(false)
}

/// Marks the current thread as one of the SDK's own.
pub(crate) fn mark_sdk_thread() {
    let _ = ON_SDK_THREAD.try_with(|flag| flag.set(true));
}

/// The HTTP client every post of the SDK goes through.
pub(crate) fn agent(timeout: Duration) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        // The whole request, connecting included, never takes longer.
        .timeout_global(Some(timeout))
        // A 4xx or 5xx is an answer to read, not an error.
        .http_status_as_error(false)
        // Redirects are not followed: following one would either drop the
        // key or hand it to another host.
        .max_redirects(0)
        .user_agent(format!("larabug-rust/{}", env!("CARGO_PKG_VERSION")));

    // With the `platform-certs` feature, certificates are checked against
    // the operating system's own store rather than the built in list, so a
    // self hosted LaraBug with a company's own certificate is trusted.
    #[cfg(feature = "platform-certs")]
    let config = config.tls_config(
        ureq::tls::TlsConfig::builder()
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .build(),
    );

    config.build().into()
}

/// Where reports are posted, and the key they are posted with.
#[derive(Clone)]
pub(crate) struct Endpoint {
    pub url: String,
    pub login_key: String,
}

/// The largest answer to a scan that is read. LaraBug's are a few hundred
/// bytes.
const LONGEST_ANSWER: u64 = 64 * 1024;

/// What the application hands the SDK's thread.
///
/// A report is much larger than the other messages, but it is almost every
/// message, and the queue held reports of this size before. Boxing it would
/// cost an allocation per report to save nothing.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Message {
    /// An error or a panic to report.
    Report(Captured),
    /// Time to send the dependencies, if LaraBug has not had them for a day.
    /// Queued once when the SDK starts. After that the thread keeps its own
    /// time.
    ScheduledScan,
    /// Send these dependencies now, whenever LaraBug last had them, and say
    /// what it made of them. For the `larabug:scan` command.
    #[cfg_attr(not(feature = "laravel"), allow(dead_code))]
    ScanNow {
        lockfile: CargoLock,
        answer: Sender<ScanOutcome>,
    },
}

/// The dependencies the SDK sends by itself, once at start and once a day.
#[derive(Debug, Clone)]
pub(crate) struct ScheduledScans {
    pub lockfile: CargoLock,
    /// The directory where the stamps of LaraBug's last answers are kept.
    pub stamps: PathBuf,
    /// How often they are sent, and how long an answer counts for.
    pub every: Duration,
}

impl ScheduledScans {
    /// Once a day, with the stamps in the temporary directory.
    pub fn daily(lockfile: CargoLock) -> Self {
        Self {
            lockfile,
            stamps: std::env::temp_dir(),
            every: SCAN_EVERY,
        }
    }
}

/// The application's side of the queue.
pub(crate) struct Transport {
    sender: SyncSender<Message>,
    counters: Arc<Counters>,
}

/// What happened to the reports so far, for `flush` and for the tests.
#[derive(Debug, Default)]
pub(crate) struct Counters {
    /// Reports in the queue or being sent right now.
    pub pending: AtomicUsize,
    /// Reports LaraBug accepted.
    pub sent: AtomicU64,
    /// Reports dropped: the queue was full, LaraBug asked to pause, or the
    /// same error was sent less than a minute ago.
    pub dropped: AtomicU64,
    /// Reports that could not be delivered: a timeout, a refused connection,
    /// or an answer other than success.
    pub failed: AtomicU64,
    /// The status of the last answer, or 0 when the last report got none.
    pub last_status: AtomicU16,
}

impl Transport {
    /// Starts the thread that sends reports and returns the queue to it.
    /// With `scans`, the thread also sends the dependencies, starting now.
    ///
    /// When the thread cannot be started, every report is dropped, which is
    /// the SDK not working rather than the application not working.
    pub fn start(
        endpoint: Endpoint,
        settings: Settings,
        queue_size: usize,
        timeout: Duration,
        scans: Option<ScheduledScans>,
    ) -> Self {
        let (sender, receiver) = mpsc::sync_channel(queue_size.max(1));
        let counters = Arc::new(Counters::default());
        let scans_at_start = scans.is_some();

        let worker = Worker::new(endpoint, settings, timeout, Arc::clone(&counters), scans);
        let started = std::thread::Builder::new()
            .name("larabug".to_string())
            .spawn(move || worker.run(receiver));

        if let Err(error) = started {
            crate::debug!("LaraBug could not start its thread and will not report: {error}");
        }

        let transport = Self { sender, counters };

        // Queued like a report, so the guard's flush gives a short program
        // the moment it needs to send it before it exits.
        if scans_at_start {
            transport.send(Message::ScheduledScan);
        }

        transport
    }

    /// Queues a report. Never waits: when the queue is full, the report is
    /// dropped and `false` is returned.
    pub fn enqueue(&self, captured: Captured) -> bool {
        self.send(Message::Report(captured))
    }

    /// Sends this lockfile now and waits up to `wait` for what LaraBug made
    /// of it. For the `larabug:scan` command, never for the application's own
    /// work.
    #[cfg_attr(not(feature = "laravel"), allow(dead_code))]
    pub fn scan_now(&self, lockfile: CargoLock, wait: Duration) -> ScanOutcome {
        let (answer, outcome) = mpsc::channel();

        if !self.send(Message::ScanNow { lockfile, answer }) {
            return ScanOutcome::NotSent;
        }

        outcome.recv_timeout(wait).unwrap_or(ScanOutcome::NoAnswer)
    }

    /// Queues a message for the thread, without waiting.
    fn send(&self, message: Message) -> bool {
        self.counters.pending.fetch_add(1, Ordering::SeqCst);

        if self.sender.try_send(message).is_ok() {
            return true;
        }

        self.counters.pending.fetch_sub(1, Ordering::SeqCst);
        self.counters.dropped.fetch_add(1, Ordering::Relaxed);

        false
    }

    /// Waits until nothing is queued or being sent, or until `timeout` has
    /// passed. Returns whether everything was handled.
    pub fn flush(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;

        loop {
            if self.counters.pending.load(Ordering::SeqCst) == 0 {
                return true;
            }

            if Instant::now() >= deadline {
                return false;
            }

            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn counters(&self) -> &Counters {
        &self.counters
    }
}

/// The SDK's thread.
struct Worker {
    agent: ureq::Agent,
    endpoint: Endpoint,
    settings: Settings,
    counters: Arc<Counters>,
    /// When each error was last sent, by its fingerprint.
    last_sent: HashMap<u64, Instant>,
    /// Until when LaraBug asked not to be sent anything.
    paused_until: Option<Instant>,
    /// The dependencies to send by themselves, if any.
    scans: Option<ScheduledScans>,
    /// When the next scheduled scan is due, once the first has run.
    next_scan: Option<Instant>,
}

impl Worker {
    fn new(
        endpoint: Endpoint,
        settings: Settings,
        timeout: Duration,
        counters: Arc<Counters>,
        scans: Option<ScheduledScans>,
    ) -> Self {
        Self {
            agent: agent(timeout),
            endpoint,
            settings,
            counters,
            last_sent: HashMap::new(),
            paused_until: None,
            next_scan: None,
            scans,
        }
    }

    fn run(mut self, receiver: Receiver<Message>) {
        mark_sdk_thread();

        // Ends when the application exits and the queue's sender is gone.
        loop {
            let message = match self.next_scan {
                Some(due) => {
                    match receiver.recv_timeout(due.saturating_duration_since(Instant::now())) {
                        Ok(message) => Some(message),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
                None => match receiver.recv() {
                    Ok(message) => Some(message),
                    Err(_) => return,
                },
            };

            // Only a message was counted as pending. A timeout is the thread's
            // own time for the next scan.
            let was_queued = message.is_some();

            // A bug in the SDK must not end the thread, or every later report
            // would be lost with it.
            let handled = std::panic::catch_unwind(AssertUnwindSafe(|| match message {
                Some(message) => self.handle(message),
                None => self.scheduled_scan(),
            }));

            if handled.is_err() {
                self.counters.failed.fetch_add(1, Ordering::Relaxed);
            }

            if was_queued {
                self.counters.pending.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    fn handle(&mut self, message: Message) {
        match message {
            Message::Report(captured) => self.report(captured),
            Message::ScheduledScan => self.scheduled_scan(),
            Message::ScanNow { lockfile, answer } => {
                let outcome = self.scan(&lockfile);
                let _ = answer.send(outcome);
            }
        }
    }

    fn is_paused(&self) -> bool {
        self.paused_until
            .is_some_and(|until| Instant::now() < until)
    }

    fn report(&mut self, captured: Captured) {
        if self.is_paused() {
            self.counters.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }

        let payload = payload::build(captured, &self.settings);

        if self.was_sent_recently(&payload) {
            self.counters.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }

        self.post(&payload);
    }

    /// Whether the same error was sent less than a minute ago. Remembers that
    /// it is being sent now when it was not.
    fn was_sent_recently(&mut self, payload: &Value) -> bool {
        let now = Instant::now();
        let fingerprint = fingerprint(payload);

        if self.last_sent.len() > 1000 {
            self.last_sent
                .retain(|_, sent_at| now.duration_since(*sent_at) < SAME_ERROR_WINDOW);
        }

        if let Some(sent_at) = self.last_sent.get(&fingerprint)
            && now.duration_since(*sent_at) < SAME_ERROR_WINDOW
        {
            return true;
        }

        self.last_sent.insert(fingerprint, now);

        false
    }

    /// Posts a body to LaraBug.
    fn request(&self, payload: &Value) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
        self.agent
            .post(&self.endpoint.url)
            // The same headers the PHP SDK sends, so the server authenticates
            // the login key the same way.
            .header(
                "Authorization",
                format!("Bearer {}", self.endpoint.login_key),
            )
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .header("X-LaraBug-Sdk", sdk_identity())
            .send(payload.to_string())
    }

    fn post(&mut self, payload: &Value) {
        let response = match self.request(payload) {
            Ok(response) => response,
            Err(error) => {
                self.counters.last_status.store(0, Ordering::Relaxed);
                self.counters.failed.fetch_add(1, Ordering::Relaxed);
                crate::debug!("LaraBug could not send a report: {error}");
                return;
            }
        };

        let status = response.status().as_u16();
        self.counters.last_status.store(status, Ordering::Relaxed);

        if (200..300).contains(&status) {
            self.counters.sent.fetch_add(1, Ordering::Relaxed);
            return;
        }

        self.counters.failed.fetch_add(1, Ordering::Relaxed);
        crate::debug!("LaraBug refused a report with status {status}");

        self.pause_if_asked(&response);
    }

    /// Pauses sending when LaraBug's answer asks for it. 402: the plan's
    /// limit is reached. 429: too many requests. Either way, sending more
    /// right now only costs the server and the network.
    fn pause_if_asked(&mut self, response: &ureq::http::Response<ureq::Body>) {
        let default_pause = match response.status().as_u16() {
            402 => DEFAULT_PAUSE,
            429 => DEFAULT_PAUSE_WHEN_THROTTLED,
            _ => return,
        };

        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok());

        self.paused_until = Some(Instant::now() + pause_for(retry_after, default_pause));
    }

    /// Sends the dependencies, unless LaraBug answered for the same lockfile
    /// less than a day ago, here or in an earlier run of the application.
    /// Whatever happens, the next try is a day from now, or when a pause
    /// LaraBug asked for ends.
    fn scheduled_scan(&mut self) {
        let Some(scans) = &self.scans else {
            return;
        };

        // Set first, so that even a bug below cannot make the thread try
        // again right away.
        let now = Instant::now();
        let every = scans.every;
        self.next_scan = Some(now + every);

        let lockfile = scans.lockfile.clone();
        let stamp = scan::stamp_path(
            &scans.stamps,
            &self.endpoint.url,
            &self.settings.project_key,
            &scan::content_hash(lockfile.text()),
        );

        // A stamp from the future, after the clock was set back, is ignored.
        // Counting it as recent would hold the scans off until the clock
        // catches up with it.
        if let Some(answered_at) = scan::read_stamp(&stamp)
            && let Ok(since) = SystemTime::now().duration_since(answered_at)
            && since < every
        {
            self.next_scan = Some(now + (every - since));
            return;
        }

        let outcome = self.scan(&lockfile);

        if outcome == ScanOutcome::NotSent
            && let Some(until) = self.paused_until
        {
            self.next_scan = Some(until);
        }

        crate::debug!("LaraBug's answer to the dependencies: {outcome:?}");
    }

    /// Sends the dependencies in this lockfile and reads LaraBug's answer.
    /// An answer is noted in the lockfile's stamp, so the scheduled scans do
    /// not ask again for a day.
    fn scan(&mut self, lockfile: &CargoLock) -> ScanOutcome {
        if self.is_paused() {
            return ScanOutcome::NotSent;
        }

        let Some(scan) = scan::build(
            lockfile.text(),
            &self.settings.project_key,
            &self.settings.environment,
        ) else {
            return ScanOutcome::NothingToSend;
        };

        let outcome = match self.request(&scan.body) {
            Ok(mut response) => {
                self.pause_if_asked(&response);

                let status = response.status().as_u16();
                let body = response
                    .body_mut()
                    .with_config()
                    .limit(LONGEST_ANSWER)
                    .read_to_string()
                    .unwrap_or_default();

                ScanOutcome::from_answer(status, &body)
            }
            Err(error) => {
                crate::debug!("LaraBug could not send the dependencies: {error}");
                ScanOutcome::NoAnswer
            }
        };

        // Only the scheduled scans read the stamp, so without them there is
        // nothing to note.
        if outcome.is_an_answer()
            && let Some(scans) = &self.scans
        {
            let stamp = scan::stamp_path(
                &scans.stamps,
                &self.endpoint.url,
                &self.settings.project_key,
                &scan.content_hash,
            );
            scan::write_stamp(&stamp, SystemTime::now());
        }

        outcome
    }
}

/// How long to pause for an answer's `Retry-After`: a number of seconds,
/// between one second and an hour. A date, or nothing, pauses for the default.
fn pause_for(retry_after: Option<&str>, default: Duration) -> Duration {
    match retry_after.and_then(|value| value.trim().parse::<u64>().ok()) {
        Some(seconds) => Duration::from_secs(seconds.max(1)).min(LONGEST_PAUSE),
        None => default,
    }
}

/// Which SDK this is, in the form every LaraBug SDK sends: the SDK and its
/// version first, then what it runs on.
pub(crate) fn sdk_identity() -> String {
    let sdk = format!("larabug-rust/{}", env!("CARGO_PKG_VERSION"));

    if cfg!(feature = "laravel") {
        format!("{sdk} laravel-rust")
    } else {
        sdk
    }
}

/// What makes two reports the same error: its type, message, file and line.
fn fingerprint(payload: &Value) -> u64 {
    let exception = &payload["exception"];
    let mut hasher = DefaultHasher::new();

    for key in ["class", "exception", "file", "line"] {
        exception[key].to_string().hash(&mut hasher);
    }

    hasher.finish()
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc::Receiver;
    use std::time::SystemTime;

    use serde_json::Map;

    use std::path::Path;

    use super::*;
    use crate::capture::{Origin, Trace};

    fn settings() -> Settings {
        Settings {
            project_key: "project-key".to_string(),
            environment: "testing".to_string(),
            release: None,
            host: "test-host".to_string(),
        }
    }

    fn captured(message: &str) -> Captured {
        Captured {
            class: "std::io::error::Error".to_string(),
            message: message.to_string(),
            causes: Vec::new(),
            location: None,
            trace: Trace::None,
            origin: Origin::Unknown,
            context: Map::new(),
            user: None,
            thread: None,
            occurred_at: SystemTime::now(),
            trace_id: None,
        }
    }

    fn transport_to(url: String, queue_size: usize, timeout: Duration) -> Transport {
        let endpoint = Endpoint {
            url,
            login_key: "login-key".to_string(),
        };

        Transport::start(endpoint, settings(), queue_size, timeout, None)
    }

    /// A request as a local server received it.
    struct Received {
        head: String,
        body: Value,
    }

    /// A server on a free local port that answers every request with
    /// `status`, and hands over each request it received.
    fn server_answering(status: u16, headers: &'static str) -> (String, Receiver<Received>) {
        server_answering_with(status, headers, "{}")
    }

    /// A server that answers every request with `status` and `body`.
    fn server_answering_with(
        status: u16,
        headers: &'static str,
        body: &'static str,
    ) -> (String, Receiver<Received>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/log", listener.local_addr().unwrap());
        let (sender, receiver) = mpsc::channel();

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                if let Some(received) = read_request(&stream) {
                    // Handed over before the answer, so a test that waited for
                    // the answer finds the request.
                    let _ = sender.send(received);
                    let mut stream = stream;
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} Answer\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            }
        });

        (url, receiver)
    }

    fn read_request(stream: &TcpStream) -> Option<Received> {
        let mut reader = BufReader::new(stream);
        let mut head = String::new();
        let mut length = 0;

        loop {
            let mut line = String::new();
            reader.read_line(&mut line).ok()?;
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().ok()?;
            }
            head.push_str(&line);
        }

        let mut body = vec![0; length];
        reader.read_exact(&mut body).ok()?;

        Some(Received {
            head,
            body: serde_json::from_slice(&body).ok()?,
        })
    }

    /// A server that accepts connections and never answers, like a LaraBug
    /// that hangs.
    fn server_that_never_answers() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/log", listener.local_addr().unwrap());

        std::thread::spawn(move || {
            let mut open = Vec::new();
            for stream in listener.incoming() {
                open.push(stream);
            }
        });

        url
    }

    #[test]
    fn posts_the_report_with_the_keys_where_the_server_expects_them() {
        let (url, received) = server_answering(200, "");
        let transport = transport_to(url, 10, Duration::from_secs(5));

        assert!(transport.enqueue(captured("the disk is full")));
        assert!(transport.flush(Duration::from_secs(5)));

        let request = received.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(request.head.starts_with("POST /api/log "));
        assert!(
            request
                .head
                .to_lowercase()
                .contains("authorization: bearer login-key")
        );
        assert!(
            request
                .head
                .to_lowercase()
                .contains("x-larabug-sdk: larabug-rust/")
        );
        assert_eq!(request.body["project"], "project-key");
        assert_eq!(request.body["exception"]["exception"], "the disk is full");
        assert_eq!(transport.counters().sent.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn sends_the_same_error_only_once_a_minute() {
        let (url, received) = server_answering(200, "");
        let transport = transport_to(url, 10, Duration::from_secs(5));

        transport.enqueue(captured("the same"));
        transport.enqueue(captured("the same"));
        transport.enqueue(captured("another"));
        assert!(transport.flush(Duration::from_secs(5)));

        assert_eq!(transport.counters().sent.load(Ordering::SeqCst), 2);
        assert_eq!(transport.counters().dropped.load(Ordering::SeqCst), 1);
        assert_eq!(received.try_iter().count(), 2);
    }

    #[test]
    fn drops_reports_when_the_queue_is_full_without_waiting() {
        // The thread is stuck on the first report, so the queue fills up.
        let transport = transport_to(server_that_never_answers(), 2, Duration::from_secs(2));

        let started = Instant::now();
        let queued: Vec<bool> = (0..10)
            .map(|number| transport.enqueue(captured(&format!("error {number}"))))
            .collect();
        let took = started.elapsed();

        assert!(took < Duration::from_millis(100), "queueing took {took:?}");
        // One being sent and two in the queue at most; the rest are dropped.
        assert!(queued.iter().filter(|queued| **queued).count() <= 3);
        assert!(transport.counters().dropped.load(Ordering::SeqCst) >= 7);
    }

    #[test]
    fn gives_up_on_a_server_that_never_answers() {
        let transport = transport_to(server_that_never_answers(), 10, Duration::from_millis(300));

        let started = Instant::now();
        transport.enqueue(captured("the server hangs"));
        assert!(started.elapsed() < Duration::from_millis(50));

        // Not done before the timeout, done right after it.
        assert!(!transport.flush(Duration::from_millis(100)));
        assert!(transport.flush(Duration::from_secs(2)));
        assert_eq!(transport.counters().failed.load(Ordering::SeqCst), 1);
        assert_eq!(transport.counters().sent.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn swallows_a_server_that_is_not_there() {
        // Bound and released, so nothing listens on this port.
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let transport = transport_to(
            format!("http://127.0.0.1:{port}/api/log"),
            10,
            Duration::from_secs(1),
        );

        transport.enqueue(captured("nobody is listening"));

        assert!(transport.flush(Duration::from_secs(3)));
        assert_eq!(transport.counters().failed.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn pauses_when_the_plan_limit_is_reached() {
        let (url, received) = server_answering(402, "Retry-After: 120\r\n");
        let transport = transport_to(url, 10, Duration::from_secs(5));

        transport.enqueue(captured("first"));
        assert!(transport.flush(Duration::from_secs(5)));
        transport.enqueue(captured("second"));
        assert!(transport.flush(Duration::from_secs(5)));

        // Only the first one reached the server.
        assert_eq!(received.try_iter().count(), 1);
        assert_eq!(transport.counters().dropped.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn pauses_when_the_server_says_too_many_requests() {
        let (url, received) = server_answering(429, "");
        let transport = transport_to(url, 10, Duration::from_secs(5));

        transport.enqueue(captured("first"));
        assert!(transport.flush(Duration::from_secs(5)));
        transport.enqueue(captured("second"));
        assert!(transport.flush(Duration::from_secs(5)));

        assert_eq!(received.try_iter().count(), 1);
        assert_eq!(transport.counters().last_status.load(Ordering::SeqCst), 429);
        assert_eq!(transport.counters().dropped.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn reads_how_long_to_pause() {
        assert_eq!(
            pause_for(Some("120"), DEFAULT_PAUSE),
            Duration::from_secs(120)
        );
        assert_eq!(pause_for(Some("0"), DEFAULT_PAUSE), Duration::from_secs(1));
        assert_eq!(pause_for(Some("999999"), DEFAULT_PAUSE), LONGEST_PAUSE);
        assert_eq!(
            pause_for(Some("Wed, 21 Oct 2026 07:28:00 GMT"), DEFAULT_PAUSE),
            DEFAULT_PAUSE
        );
        assert_eq!(
            pause_for(None, DEFAULT_PAUSE_WHEN_THROTTLED),
            DEFAULT_PAUSE_WHEN_THROTTLED
        );
    }

    /// The lockfile of a small workspace, as Cargo wrote it.
    fn lockfile() -> CargoLock {
        CargoLock::__embedded(include_str!("../tests/lockfiles/workspace-v4.lock"), false)
    }

    /// An empty directory of its own for a test's stamps, removed when the
    /// test ends.
    struct Stamps(PathBuf);

    impl std::ops::Deref for Stamps {
        type Target = Path;

        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Stamps {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn stamps_for(test: &str) -> Stamps {
        let directory =
            std::env::temp_dir().join(format!("larabug-transport-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        Stamps(directory)
    }

    /// A transport that sends the dependencies by itself, like an application
    /// starting with its lockfile built in.
    fn start_scanning(url: &str, stamps: &Path, every: Duration) -> Transport {
        let endpoint = Endpoint {
            url: url.to_string(),
            login_key: "login-key".to_string(),
        };
        let scans = ScheduledScans {
            lockfile: lockfile(),
            stamps: stamps.to_path_buf(),
            every,
        };

        Transport::start(
            endpoint,
            settings(),
            10,
            Duration::from_secs(5),
            Some(scans),
        )
    }

    /// The scans a server received so far.
    fn scans_received(received: &Receiver<Received>) -> Vec<Received> {
        received
            .try_iter()
            .filter(|request| request.body["type"] == "cve_scan")
            .collect()
    }

    const UNCHANGED: &str = r#"{"scans":{"cargo":{"skipped":"unchanged","snapshot_id":"a1"}}}"#;
    const QUEUED: &str = r#"{"scans":{"cargo":{"snapshot_id":"a1","queued":true}}}"#;

    #[test]
    fn sends_the_dependencies_when_the_application_starts() {
        let (url, received) = server_answering_with(202, "", QUEUED);
        let stamps = stamps_for("start");

        let transport = start_scanning(&url, &stamps, SCAN_EVERY);
        // The guard's flush waits for it, so a short program sends it too.
        assert!(transport.flush(Duration::from_secs(5)));

        let scans = scans_received(&received);
        assert_eq!(scans.len(), 1);
        let scan = &scans[0];
        assert!(scan.head.starts_with("POST /api/log "));
        assert!(
            scan.head
                .to_lowercase()
                .contains("authorization: bearer login-key")
        );
        assert_eq!(scan.body["project"], "project-key");
        assert_eq!(scan.body["cargo_lock"]["lockfile"], "Cargo.lock");
        assert_eq!(scan.body["cargo_lock"]["environment"], "testing");
        assert_eq!(
            scan.body["cargo_lock"]["packages"]
                .as_array()
                .unwrap()
                .len(),
            6
        );
        // A scan is not an error report, so it does not count as one.
        assert_eq!(transport.counters().sent.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn sends_them_once_a_day_however_often_the_application_starts() {
        let (url, received) = server_answering_with(202, "", QUEUED);
        let stamps = stamps_for("once-a-day");

        // Like `schedule:run` under cron: one start after another.
        for _ in 0..3 {
            let transport = start_scanning(&url, &stamps, SCAN_EVERY);
            assert!(transport.flush(Duration::from_secs(5)));
        }

        assert_eq!(scans_received(&received).len(), 1);
    }

    #[test]
    fn sends_them_again_once_the_last_answer_is_a_day_old() {
        let (url, received) = server_answering_with(202, "", QUEUED);
        let stamps = stamps_for("a-day-old");
        let stamp = scan::stamp_path(
            &stamps,
            &url,
            "project-key",
            &scan::content_hash(lockfile().text()),
        );
        scan::write_stamp(
            &stamp,
            SystemTime::now() - SCAN_EVERY - Duration::from_secs(60),
        );

        let transport = start_scanning(&url, &stamps, SCAN_EVERY);
        assert!(transport.flush(Duration::from_secs(5)));

        assert_eq!(scans_received(&received).len(), 1);
        // And the stamp says it was just now.
        let answered_at = scan::read_stamp(&stamp).unwrap();
        assert!(answered_at.elapsed().unwrap() < Duration::from_secs(60));
    }

    #[test]
    fn ignores_a_stamp_from_the_future() {
        let (url, received) = server_answering_with(202, "", QUEUED);
        let stamps = stamps_for("future");
        let stamp = scan::stamp_path(
            &stamps,
            &url,
            "project-key",
            &scan::content_hash(lockfile().text()),
        );
        scan::write_stamp(&stamp, SystemTime::now() + 30 * SCAN_EVERY);

        let transport = start_scanning(&url, &stamps, SCAN_EVERY);
        assert!(transport.flush(Duration::from_secs(5)));

        assert_eq!(scans_received(&received).len(), 1);
    }

    #[test]
    fn sends_them_again_each_day_while_it_runs_and_no_more() {
        let (url, received) = server_answering_with(202, "", QUEUED);
        let stamps = stamps_for("each-day");

        // A day of 300 milliseconds.
        let _transport = start_scanning(&url, &stamps, Duration::from_millis(300));
        std::thread::sleep(Duration::from_millis(1_000));

        let count = scans_received(&received).len();
        assert!(
            (2..=6).contains(&count),
            "{count} scans in a little over three days"
        );
    }

    #[test]
    fn takes_unchanged_as_an_answer_for_the_day() {
        let (url, received) = server_answering_with(200, "", UNCHANGED);
        let stamps = stamps_for("unchanged");

        let transport = start_scanning(&url, &stamps, SCAN_EVERY);
        assert!(transport.flush(Duration::from_secs(5)));
        let again = start_scanning(&url, &stamps, SCAN_EVERY);
        assert!(again.flush(Duration::from_secs(5)));

        assert_eq!(scans_received(&received).len(), 1);
        assert_eq!(
            transport.scan_now(lockfile(), Duration::from_secs(5)),
            ScanOutcome::Unchanged
        );
    }

    #[test]
    fn does_not_ask_again_for_a_day_after_a_refusal() {
        let (url, received) = server_answering_with(
            403,
            "",
            r#"{"error":"feature_disabled","feature":"cve","message":"The cve feature is not enabled for this project."}"#,
        );
        let stamps = stamps_for("refused");

        let transport = start_scanning(&url, &stamps, SCAN_EVERY);
        assert!(transport.flush(Duration::from_secs(5)));
        // Neither while it runs, nor at the next start.
        std::thread::sleep(Duration::from_millis(200));
        let again = start_scanning(&url, &stamps, SCAN_EVERY);
        assert!(again.flush(Duration::from_secs(5)));

        assert_eq!(scans_received(&received).len(), 1);
        // Nor does it hold up error reports.
        assert!(transport.enqueue(captured("after the refusal")));
        assert!(transport.flush(Duration::from_secs(5)));
        assert_eq!(received.try_iter().count(), 1);
    }

    #[test]
    fn tries_again_at_the_next_start_after_a_server_error() {
        let (url, received) = server_answering_with(503, "", "{}");
        let stamps = stamps_for("server-error");

        for _ in 0..2 {
            let transport = start_scanning(&url, &stamps, SCAN_EVERY);
            assert!(transport.flush(Duration::from_secs(5)));
        }

        assert_eq!(scans_received(&received).len(), 2);
    }

    #[test]
    fn a_limit_reached_while_scanning_pauses_the_reports_too() {
        let (url, received) = server_answering_with(402, "Retry-After: 120\r\n", "{}");
        let stamps = stamps_for("limit");

        let transport = start_scanning(&url, &stamps, SCAN_EVERY);
        assert!(transport.flush(Duration::from_secs(5)));
        transport.enqueue(captured("during the pause"));
        assert!(transport.flush(Duration::from_secs(5)));

        assert_eq!(received.try_iter().count(), 1);
        assert_eq!(transport.counters().dropped.load(Ordering::SeqCst), 1);
        assert_eq!(
            transport.scan_now(lockfile(), Duration::from_secs(5)),
            ScanOutcome::NotSent
        );
    }

    #[test]
    fn the_command_sends_them_whenever_they_were_last_sent() {
        let (url, received) = server_answering_with(202, "", QUEUED);
        let stamps = stamps_for("command");

        let transport = start_scanning(&url, &stamps, SCAN_EVERY);
        assert!(transport.flush(Duration::from_secs(5)));

        assert_eq!(
            transport.scan_now(lockfile(), Duration::from_secs(5)),
            ScanOutcome::Queued
        );
        assert_eq!(scans_received(&received).len(), 2);
    }

    #[test]
    fn says_when_there_is_no_answer() {
        let transport = transport_to(server_that_never_answers(), 10, Duration::from_millis(200));

        assert_eq!(
            transport.scan_now(lockfile(), Duration::from_secs(5)),
            ScanOutcome::NoAnswer
        );
    }
}
