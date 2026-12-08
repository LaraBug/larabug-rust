//! The telemetry thread: records in, batches out.
//!
//! The application only ever puts a finished record in a bounded queue, which
//! never waits: when the queue is full, the record is dropped and counted.
//! This thread takes records off the queue, turns each into the JSON the PHP
//! SDK sends (normalising and masking on the way), keeps one batch per stream,
//! and posts a batch when it is full or when it has waited long enough.
//!
//! It listens to LaraBug the way the PHP SDK does:
//!
//! - 402 (the plan's telemetry allowance is used up, or the project is
//!   deactivated): nothing is posted, and nothing is kept, for as long as
//!   `Retry-After` says (five minutes without one, an hour at most). The
//!   refused batch is dropped.
//! - 429 (too many requests): the batch goes back to the front of its queue
//!   and nothing is posted for as long as `Retry-After` says (30 seconds
//!   without one, a minute at most). Records keep being collected.
//! - 403 (the stream is turned off for the project): that stream alone is
//!   dropped for an hour. The others carry on.
//! - No answer, or a 5xx: the batch goes back to the front of its queue, and
//!   the next post waits, twice as long after each failure in a row, from
//!   five seconds up to five minutes, or as long as a 5xx's `Retry-After`
//!   says, up to ten minutes. An answer that took two seconds or more makes
//!   the next post wait 30 seconds, as the PHP SDK does for a slow server.
//! - Any other 4xx: the batch was not understood, and is dropped.
//!
//! While posts wait, each stream keeps at most ten batches' worth of records,
//! and drops its oldest beyond that.
//!
//! Error reports have a thread and a queue of their own, so telemetry never
//! holds them up, and a refusal of telemetry does not stop them.

use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::records::{self, Record, Stream};
use super::{BatchSettings, Identity};

/// The PHP SDK's holds: after a 402, after a 429, and the longest each may
/// be asked for.
const HOLD_WHEN_OVER_THE_LIMIT: Duration = Duration::from_secs(300);
const LONGEST_HOLD_WHEN_OVER_THE_LIMIT: Duration = Duration::from_secs(3600);
const WAIT_WHEN_THROTTLED: Duration = Duration::from_secs(30);
const LONGEST_WAIT_WHEN_THROTTLED: Duration = Duration::from_secs(60);

/// How long a stream is dropped after a 403.
const STOP_WHEN_FORBIDDEN: Duration = Duration::from_secs(3600);

/// The first and the longest wait after a failed post, and the longest a
/// 5xx's `Retry-After` may ask for.
const FIRST_BACK_OFF: Duration = Duration::from_secs(5);
const LONGEST_BACK_OFF: Duration = Duration::from_secs(300);
const LONGEST_WAIT_WHEN_DOWN: Duration = Duration::from_secs(600);

/// An answer this slow makes the next post wait `WAIT_WHEN_SLOW`.
const SLOW_ANSWER: Duration = Duration::from_secs(2);
const WAIT_WHEN_SLOW: Duration = Duration::from_secs(30);

/// How many batches' worth of records a stream keeps while posts wait.
const BATCHES_KEPT_WHILE_WAITING: usize = 10;

/// What the application and the shutdown hand the thread.
#[derive(Debug)]
pub(crate) enum Message {
    Record(Record),
    /// Post everything now, then say so.
    Flush(mpsc::Sender<()>),
}

/// What happened to the records so far. For the tests, and for the debug
/// lines that say how much was dropped.
#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub queued: AtomicU64,
    pub dropped: AtomicU64,
    pub posted_batches: AtomicU64,
    pub posted_records: AtomicU64,
    pub failed_batches: AtomicU64,
    pub posted_bytes: AtomicU64,
}

/// The application's side of the queue.
#[derive(Debug, Clone)]
pub(crate) struct Sender {
    channel: SyncSender<Message>,
    pub(crate) counters: Arc<Counters>,
}

impl Sender {
    /// Starts the thread. When it cannot be started, every record is dropped:
    /// the SDK not working, not the application.
    pub fn start(identity: Identity, settings: BatchSettings) -> Self {
        let (channel, receiver) = mpsc::sync_channel(settings.queue_size.max(1));
        let counters = Arc::new(Counters::default());

        let worker = Worker::new(identity, settings, Arc::clone(&counters));
        let started = std::thread::Builder::new()
            .name("larabug-telemetry".to_string())
            .spawn(move || worker.run(receiver));

        if let Err(error) = started {
            crate::debug!("LaraBug could not start its telemetry thread: {error}");
        }

        Self { channel, counters }
    }

    /// Queues a record. Never waits.
    pub fn send(&self, record: Record) {
        match self.channel.try_send(Message::Record(record)) {
            Ok(()) => {
                self.counters.queued.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.counters.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Posts what is waiting, and waits up to `timeout` for it. Returns
    /// whether it was all handled in time.
    pub fn flush(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let (done, handled) = mpsc::channel();
        let mut message = Message::Flush(done);

        // The queue may be full a moment; the thread empties it quickly.
        loop {
            match self.channel.try_send(message) {
                Ok(()) => break,
                Err(TrySendError::Full(returned)) if Instant::now() < deadline => {
                    message = returned;
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return false,
            }
        }

        handled
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .is_ok()
    }
}

/// The telemetry thread.
struct Worker {
    agent: ureq::Agent,
    identity: Identity,
    settings: BatchSettings,
    counters: Arc<Counters>,
    queues: Vec<Queue>,
    /// When the oldest record waiting in any queue arrived.
    oldest: Option<Instant>,
    /// Until when nothing is posted or kept: LaraBug answered 402.
    held_until: Option<Instant>,
    /// Until when nothing is posted, while records are kept: a 429, a 5xx,
    /// no answer, or a slow one.
    waiting_until: Option<Instant>,
    failures_in_a_row: u32,
}

/// One stream's records waiting to be posted.
struct Queue {
    stream: Stream,
    records: VecDeque<Value>,
    /// Until when this stream is dropped: LaraBug answered 403 for it.
    stopped_until: Option<Instant>,
}

/// What became of one post.
enum Answer {
    Accepted {
        took: Duration,
    },
    Refused {
        status: u16,
        retry_after: Option<Duration>,
    },
    None,
}

fn is_before(until: Option<Instant>) -> bool {
    until.is_some_and(|until| Instant::now() < until)
}

impl Worker {
    fn new(identity: Identity, settings: BatchSettings, counters: Arc<Counters>) -> Self {
        Self {
            agent: crate::transport::agent(settings.timeout),
            identity,
            settings,
            counters,
            queues: Stream::ALL
                .iter()
                .map(|stream| Queue {
                    stream: *stream,
                    records: VecDeque::new(),
                    stopped_until: None,
                })
                .collect(),
            oldest: None,
            held_until: None,
            waiting_until: None,
            failures_in_a_row: 0,
        }
    }

    fn run(mut self, receiver: Receiver<Message>) {
        crate::transport::mark_sdk_thread();

        loop {
            let message = match self.oldest {
                Some(oldest) => {
                    // When the oldest record has waited long enough, or when a
                    // wait LaraBug asked for is over, whichever is later.
                    let mut due = oldest + self.settings.interval;
                    if let Some(until) = self.waiting_until {
                        due = due.max(until);
                    }
                    match receiver.recv_timeout(due.saturating_duration_since(Instant::now())) {
                        Ok(message) => Some(message),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => {
                            self.guarded(Self::post_all);
                            return;
                        }
                    }
                }
                None => match receiver.recv() {
                    Ok(message) => Some(message),
                    Err(_) => return,
                },
            };

            match message {
                Some(Message::Record(record)) => self.guarded(|worker| worker.add(record)),
                Some(Message::Flush(done)) => {
                    self.guarded(Self::post_all);
                    let _ = done.send(());
                }
                None => self.guarded(Self::post_all),
            }
        }
    }

    /// Runs a step so that a bug in it loses what it was working on, not the
    /// thread.
    fn guarded(&mut self, step: impl FnOnce(&mut Self)) {
        let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| step(self)));

        if outcome.is_err() {
            for queue in &mut self.queues {
                queue.records.clear();
            }
            self.oldest = None;
            self.counters.failed_batches.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn drop_records(&self, count: usize) {
        self.counters
            .dropped
            .fetch_add(count as u64, Ordering::Relaxed);
    }

    fn add(&mut self, record: Record) {
        let stream = record.stream();
        let held = is_before(self.held_until);
        let size = self.settings.size(stream);

        let Some(index) = self.queues.iter().position(|queue| queue.stream == stream) else {
            return;
        };
        if held || is_before(self.queues[index].stopped_until) {
            self.drop_records(1);
            return;
        }

        let value = records::to_json(record, &self.identity);
        let queue = &mut self.queues[index];
        queue.records.push_back(value);
        let over = queue.records.len() > size * BATCHES_KEPT_WHILE_WAITING;
        if over {
            queue.records.pop_front();
        }
        let full = queue.records.len() >= size;
        if over {
            self.drop_records(1);
        }

        self.oldest.get_or_insert_with(Instant::now);

        if full && !is_before(self.waiting_until) {
            self.post(index, size);
        }
    }

    /// Posts every queue, a batch at a time, unless LaraBug asked to wait.
    fn post_all(&mut self) {
        for index in 0..self.queues.len() {
            let size = self.settings.size(self.queues[index].stream);
            while !self.queues[index].records.is_empty()
                && !is_before(self.waiting_until)
                && !is_before(self.held_until)
            {
                self.post(index, size);
            }
            // Held: what waits is dropped rather than kept for later.
            if is_before(self.held_until) {
                let count = self.queues[index].records.len();
                self.queues[index].records.clear();
                self.drop_records(count);
            }
        }

        self.oldest = self
            .queues
            .iter()
            .any(|queue| !queue.records.is_empty())
            .then(Instant::now);
    }

    /// Posts up to `size` records from the front of one queue.
    fn post(&mut self, index: usize, size: usize) {
        let queue = &mut self.queues[index];
        let stream = queue.stream;
        let take = size.min(queue.records.len());
        if take == 0 {
            return;
        }
        let batch: Vec<Value> = queue.records.drain(..take).collect();
        let count = batch.len();

        // The records are lent to the body and taken back after it is
        // written, so a batch that must go again is not copied.
        let mut body = records::batch_body(stream, batch, &self.identity);
        let text = body.to_string();
        let batch = records::take_records(stream, &mut body);
        let bytes = text.len() as u64;

        match self.send(text) {
            Answer::Accepted { took } => {
                self.failures_in_a_row = 0;
                self.counters.posted_batches.fetch_add(1, Ordering::Relaxed);
                self.counters
                    .posted_records
                    .fetch_add(count as u64, Ordering::Relaxed);
                self.counters
                    .posted_bytes
                    .fetch_add(bytes, Ordering::Relaxed);
                if took >= SLOW_ANSWER {
                    self.waiting_until = Some(Instant::now() + WAIT_WHEN_SLOW);
                }
            }
            Answer::Refused {
                status,
                retry_after,
            } => {
                self.counters.failed_batches.fetch_add(1, Ordering::Relaxed);
                crate::debug!(
                    "LaraBug did not take a {} of {count} records (status {status})",
                    stream.batch_type()
                );
                self.refused(index, status, retry_after, batch);
            }
            Answer::None => {
                self.counters.failed_batches.fetch_add(1, Ordering::Relaxed);
                let wait = self.back_off();
                self.waiting_until = Some(Instant::now() + wait);
                self.put_back(index, batch);
            }
        }
    }

    fn send(&self, body: String) -> Answer {
        let started = Instant::now();
        let response = self
            .agent
            .post(&self.identity.url)
            .header(
                "Authorization",
                format!("Bearer {}", self.identity.login_key),
            )
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .header("X-LaraBug-Sdk", crate::transport::sdk_identity())
            .send(body);

        let response = match response {
            Ok(response) => response,
            Err(error) => {
                crate::debug!("LaraBug could not be reached for telemetry: {error}");
                return Answer::None;
            }
        };

        let status = response.status().as_u16();
        if (200..300).contains(&status) {
            return Answer::Accepted {
                took: started.elapsed(),
            };
        }

        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
        };
        // `X-RateLimit-Reset` is a time, when it is that large, rather than
        // a number of seconds.
        let reset = header("x-ratelimit-reset").map(|reset| {
            if reset >= 1_000_000_000 {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|now| now.as_secs())
                    .unwrap_or_default();
                reset.saturating_sub(now)
            } else {
                reset
            }
        });
        let retry_after = header("retry-after")
            .or(if status == 429 { reset } else { None })
            .map(Duration::from_secs);

        Answer::Refused {
            status,
            retry_after,
        }
    }

    fn refused(
        &mut self,
        index: usize,
        status: u16,
        retry_after: Option<Duration>,
        batch: Vec<Value>,
    ) {
        let now = Instant::now();

        match status {
            402 => {
                let hold = retry_after
                    .unwrap_or(HOLD_WHEN_OVER_THE_LIMIT)
                    .min(LONGEST_HOLD_WHEN_OVER_THE_LIMIT);
                self.held_until = Some(now + hold);
                self.drop_records(batch.len());
            }
            429 => {
                let wait = retry_after
                    .unwrap_or(WAIT_WHEN_THROTTLED)
                    .clamp(Duration::from_secs(1), LONGEST_WAIT_WHEN_THROTTLED);
                self.waiting_until = Some(now + wait);
                self.put_back(index, batch);
            }
            403 => {
                let queue = &mut self.queues[index];
                queue.stopped_until = Some(now + STOP_WHEN_FORBIDDEN);
                let count = batch.len() + queue.records.len();
                queue.records.clear();
                self.drop_records(count);
            }
            500.. => {
                let wait = match retry_after {
                    Some(wait) => {
                        self.failures_in_a_row = self.failures_in_a_row.saturating_add(1);
                        wait.min(LONGEST_WAIT_WHEN_DOWN)
                    }
                    None => self.back_off(),
                };
                self.waiting_until = Some(now + wait);
                self.put_back(index, batch);
            }
            _ => self.drop_records(batch.len()),
        }
    }

    /// Puts a batch that was not taken back at the front of its queue, to go
    /// again once the wait is over.
    fn put_back(&mut self, index: usize, batch: Vec<Value>) {
        let size = self.settings.size(self.queues[index].stream);
        let queue = &mut self.queues[index];

        for record in batch.into_iter().rev() {
            queue.records.push_front(record);
        }

        let most = size * BATCHES_KEPT_WHILE_WAITING;
        let over = queue.records.len().saturating_sub(most);
        queue.records.drain(..over);
        self.drop_records(over);
    }

    /// How long to wait after another failure in a row: five seconds, then
    /// twice as long each time, up to five minutes.
    fn back_off(&mut self) -> Duration {
        let wait = FIRST_BACK_OFF
            .saturating_mul(2_u32.saturating_pow(self.failures_in_a_row.min(16)))
            .min(LONGEST_BACK_OFF);
        self.failures_in_a_row = self.failures_in_a_row.saturating_add(1);

        wait
    }
}
