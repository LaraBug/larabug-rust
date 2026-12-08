//! Trace ids, the way LaraBug links a request, the jobs it queues and the
//! errors inside any of them.
//!
//! The framework's spans carry W3C trace context: a 128 bit trace id shared
//! by everything in one trace, across processes. A request continues the
//! trace of an incoming `traceparent` header, a job continues the trace of
//! the request that queued it, a scheduled process continues the scheduler's.
//!
//! LaraBug's records follow the PHP SDK instead: every request, job attempt,
//! command and task run has a trace id of its own, and `parent_trace_id`
//! names the one it was started from. The two meet through W3C `tracestate`,
//! which the framework carries along with the trace into jobs, outgoing
//! requests and scheduled processes:
//!
//! - When a request, a job attempt, a command or a scheduled task starts, the
//!   SDK's sampler gives it LaraBug's id and writes it into the span's
//!   `tracestate` as a `larabug` entry. Work that starts a trace takes the
//!   OpenTelemetry trace id itself, so it is the id the application's own
//!   tracing tool shows. Work that continues a trace takes a new random id.
//! - Everything inside it inherits the entry, so a query or an error knows
//!   which work it belongs to, and so does a job it queues: the job's parent
//!   is the `larabug` entry it arrived with. A request from a service without
//!   the entry, such as a PHP application or a browser, has that trace id as
//!   its parent, which is the id the PHP SDK sent for its own request.
//! - Work inside a span of the same process that is not work itself (the
//!   server's own span around every request under `serve`) starts a trace of
//!   its own for LaraBug, without a parent, though OpenTelemetry sees one
//!   long trace.
//!
//! The ids are written as the PHP SDK writes them: 32 lowercase hex
//! characters in the groups 8-4-4-4-12.

use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(test)]
use opentelemetry::trace::TraceState;
use opentelemetry::trace::{Link, SpanContext, SpanId, SpanKind, TraceContextExt, TraceId};
use opentelemetry::{Context, KeyValue};
use opentelemetry_sdk::trace::{SamplingDecision, SamplingResult, ShouldSample};

/// The `tracestate` key LaraBug's id travels under.
const KEY: &str = "larabug";

/// LaraBug's trace id of a span of work, and the one it was started from.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Ids {
    pub trace_id: String,
    pub parent_trace_id: Option<String>,
}

/// The sampler of the SDK's tracer provider. It keeps every span (the SDK
/// samples records itself, once it knows how the work ended), and gives each
/// new piece of work its LaraBug id.
#[derive(Debug, Clone)]
pub(crate) struct Sampler;

impl ShouldSample for Sampler {
    fn should_sample(
        &self,
        parent: Option<&Context>,
        trace: TraceId,
        _name: &str,
        kind: &SpanKind,
        attributes: &[KeyValue],
        _links: &[Link],
    ) -> SamplingResult {
        let parent_span = parent
            .map(|context| context.span().span_context().clone())
            .filter(SpanContext::is_valid);
        let inherited = parent_span
            .as_ref()
            .map(|span| span.trace_state().clone())
            .unwrap_or_default();

        let trace_state = if starts_work(kind, attributes) {
            // Starting a trace: the trace id. Continuing one: an id of its
            // own, as the PHP SDK starts one per piece of work.
            let own = match parent_span {
                None => trace.to_bytes(),
                Some(_) => random_id(),
            };
            inherited
                .insert(KEY, super::normalise::hex(&own))
                .unwrap_or(inherited)
        } else {
            inherited
        };

        SamplingResult {
            decision: SamplingDecision::RecordAndSample,
            attributes: Vec::new(),
            trace_state,
        }
    }
}

/// Whether a span starting now is a request, a job attempt, a command or a
/// scheduled task, from the target the framework opens it under.
fn starts_work(kind: &SpanKind, attributes: &[KeyValue]) -> bool {
    let target = attributes
        .iter()
        .find(|attribute| attribute.key.as_str() == "target")
        .map(|attribute| attribute.value.as_str());

    match target.as_deref() {
        Some("laravel::request" | "laravel::schedule") => true,
        Some("laravel::queue") => *kind == SpanKind::Consumer,
        Some("laravel::console") => attributes
            .iter()
            .any(|attribute| attribute.key.as_str() == "command"),
        _ => false,
    }
}

/// The parents of the pieces of work running now, by span, noted when each
/// starts: the parent's `tracestate` is only in the context the span starts
/// in, and an error report needs it while the work still runs.
static PARENTS: Mutex<Option<HashMap<SpanId, String>>> = Mutex::new(None);

/// The most parents noted at once. Each is forgotten when its span ends, so
/// this is only reached when spans never end.
const MOST_PARENTS: usize = 10_000;

/// Notes a span's parent when the span starts a new piece of work inside
/// another one. Called by the span processor as each span starts.
pub(crate) fn note_start(span: &SpanContext, parent: &Context) {
    let parent = parent.span();
    let parent = parent.span_context();
    if !parent.is_valid() {
        return;
    }

    let own = span.trace_state().get(KEY);
    let parents = parent.trace_state().get(KEY);
    if own.is_none() || own == parents {
        return;
    }

    // Work queued or called by other work: that work. Called from another
    // service without LaraBug's entry: that service's trace. Inside a span of
    // this process that is not work: nothing.
    let parent_id = match parents {
        Some(parents) => from_hex(parents),
        None if parent.is_remote() => dashed(parent.trace_id().to_bytes()),
        None => return,
    };

    let mut noted = PARENTS.lock().unwrap_or_else(PoisonError::into_inner);
    let noted = noted.get_or_insert_with(HashMap::new);
    if noted.len() >= MOST_PARENTS {
        noted.clear();
    }
    noted.insert(span.span_id(), parent_id);
}

/// Forgets a span's parent once the span ended, and returns it.
pub(crate) fn take_parent(span: SpanId) -> Option<String> {
    PARENTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_mut()?
        .remove(&span)
}

/// A span's parent while it runs. Read when the work is first entered, and
/// kept with it, so the panic hook never reads it from here.
pub(crate) fn parent_of(span: SpanId) -> Option<String> {
    PARENTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()?
        .get(&span)
        .cloned()
}

/// LaraBug's id of the work a span belongs to: the `larabug` entry of its
/// `tracestate`, or its trace id when it has none.
pub(crate) fn own_id(span: &SpanContext) -> String {
    span.trace_state()
        .get(KEY)
        .map_or_else(|| dashed(span.trace_id().to_bytes()), from_hex)
}

/// The ids of a running span of work.
pub(crate) fn ids_of(span: &SpanContext) -> Ids {
    Ids {
        trace_id: own_id(span),
        parent_trace_id: parent_of(span.span_id()),
    }
}

/// 32 hex characters, dashed. Anything else is passed on as it is, cut to
/// the 64 characters the server keeps.
fn from_hex(hex: &str) -> String {
    match bytes_of(hex) {
        Some(bytes) => dashed(bytes),
        None => super::normalise::truncate(hex, 64),
    }
}

/// 16 bytes as `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`.
pub(crate) fn dashed(bytes: [u8; 16]) -> String {
    let hex = super::normalise::hex(&bytes);

    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// A new id: unique rather than secret, so the process's random hasher seed
/// over a counter and the clock, without a dependency for randomness.
fn random_id() -> [u8; 16] {
    static SEED: OnceLock<RandomState> = OnceLock::new();
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let seed = SEED.get_or_init(RandomState::new);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();

    let mut high = seed.build_hasher();
    high.write_u64(count);
    high.write_u128(nanos);
    let high = high.finish();
    let mut low = seed.build_hasher();
    low.write_u64(high);
    low.write_u64(count.rotate_left(17));

    let mut id = [0_u8; 16];
    id[..8].copy_from_slice(&high.to_be_bytes());
    id[8..].copy_from_slice(&low.finish().to_be_bytes());
    id
}

/// A number between 0 and 1 for sampling a piece of work: the same for every
/// span of it, and as random as its id. From LaraBug's id rather than the
/// trace id, since under `serve` every request shares one trace.
pub(crate) fn roll_of(span: &SpanContext) -> f64 {
    let bytes = span
        .trace_state()
        .get(KEY)
        .and_then(bytes_of)
        .unwrap_or_else(|| span.trace_id().to_bytes());

    roll(bytes)
}

/// The same roll, from LaraBug's id as it is written, for the middleware,
/// which knows the work by its ids.
pub(crate) fn roll_of_id(trace_id: &str) -> Option<f64> {
    bytes_of(&trace_id.replace('-', "")).map(roll)
}

fn roll(bytes: [u8; 16]) -> f64 {
    let mut low = [0_u8; 8];
    low.copy_from_slice(&bytes[8..]);

    // The top 53 bits, which an f64 holds exactly.
    (u64::from_be_bytes(low) >> 11) as f64 / (1_u64 << 53) as f64
}

fn bytes_of(hex: &str) -> Option<[u8; 16]> {
    let mut bytes = [0_u8; 16];
    if hex.len() != 32 {
        return None;
    }
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }

    Some(bytes)
}

/// The `tracestate` with LaraBug's id in it, for tests.
#[cfg(test)]
pub(crate) fn state_with(id: &str) -> TraceState {
    TraceState::from_key_value([(KEY, id)]).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use opentelemetry::trace::{TraceContextExt, TraceFlags};

    use super::*;

    const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

    fn trace() -> TraceId {
        TraceId::from_hex(TRACE).unwrap()
    }

    fn request_attributes() -> Vec<KeyValue> {
        vec![KeyValue::new("target", "laravel::request")]
    }

    fn sample(parent: Option<&Context>, kind: SpanKind, attributes: &[KeyValue]) -> TraceState {
        let result = Sampler.should_sample(parent, trace(), "GET /", &kind, attributes, &[]);
        assert_eq!(result.decision, SamplingDecision::RecordAndSample);
        result.trace_state
    }

    fn remote(state: TraceState) -> Context {
        Context::new().with_remote_span_context(SpanContext::new(
            trace(),
            SpanId::from_hex("00f067aa0ba902b7").unwrap(),
            TraceFlags::SAMPLED,
            true,
            state,
        ))
    }

    #[test]
    fn work_that_starts_a_trace_has_the_trace_id_dashed_like_the_php_sdk() {
        let state = sample(None, SpanKind::Server, &request_attributes());
        assert_eq!(state.get(KEY), Some(TRACE));

        let span = SpanContext::new(
            trace(),
            SpanId::from_bytes((1_u64).to_be_bytes()),
            TraceFlags::SAMPLED,
            false,
            state,
        );
        assert_eq!(
            ids_of(&span),
            Ids {
                trace_id: "4bf92f35-77b3-4da6-a3ce-929d0e0e4736".to_string(),
                parent_trace_id: None,
            }
        );
    }

    #[test]
    fn work_that_continues_a_trace_has_an_id_of_its_own_and_the_trace_as_parent() {
        let caller = remote(TraceState::default());
        let state = sample(Some(&caller), SpanKind::Server, &request_attributes());
        let own = state.get(KEY).unwrap().to_string();
        assert_ne!(own, TRACE);

        let span = SpanContext::new(
            trace(),
            SpanId::from_bytes((2_u64).to_be_bytes()),
            TraceFlags::SAMPLED,
            false,
            state,
        );
        note_start(&span, &caller);
        assert_eq!(
            ids_of(&span).parent_trace_id.as_deref(),
            Some("4bf92f35-77b3-4da6-a3ce-929d0e0e4736")
        );
        assert_eq!(ids_of(&span).trace_id, from_hex(&own));
        assert!(take_parent(span.span_id()).is_some());
        assert!(take_parent(span.span_id()).is_none());
    }

    #[test]
    fn a_job_has_the_request_that_queued_it_as_its_parent() {
        let request_id = "0af7651916cd43dd8448eb211c80319c";
        let queued_by = remote(state_with(request_id));
        let attributes = [KeyValue::new("target", "laravel::queue")];
        let state = sample(Some(&queued_by), SpanKind::Consumer, &attributes);

        let span = SpanContext::new(
            trace(),
            SpanId::from_bytes((3_u64).to_be_bytes()),
            TraceFlags::SAMPLED,
            false,
            state,
        );
        note_start(&span, &queued_by);
        assert_eq!(
            ids_of(&span).parent_trace_id.as_deref(),
            Some("0af76519-16cd-43dd-8448-eb211c80319c")
        );
        take_parent(span.span_id());
    }

    #[test]
    fn a_span_inside_work_belongs_to_that_work() {
        let request = remote(state_with(TRACE));
        let attributes = [KeyValue::new("target", "laravel::db")];
        let state = sample(Some(&request), SpanKind::Client, &attributes);
        assert_eq!(state.get(KEY), Some(TRACE));

        let span = SpanContext::new(
            trace(),
            SpanId::from_bytes((4_u64).to_be_bytes()),
            TraceFlags::SAMPLED,
            false,
            state,
        );
        note_start(&span, &request);
        assert_eq!(parent_of(span.span_id()), None);
    }

    #[test]
    fn work_inside_a_local_span_that_is_not_work_starts_a_trace_of_its_own() {
        // The server's span around every request under `serve`.
        let server = Context::new().with_remote_span_context(SpanContext::new(
            trace(),
            SpanId::from_bytes((5_u64).to_be_bytes()),
            TraceFlags::SAMPLED,
            false,
            TraceState::default(),
        ));
        let first = sample(Some(&server), SpanKind::Server, &request_attributes());
        let second = sample(Some(&server), SpanKind::Server, &request_attributes());
        assert_ne!(first.get(KEY), second.get(KEY));
        assert_ne!(first.get(KEY), Some(TRACE));

        let span = SpanContext::new(
            trace(),
            SpanId::from_bytes((6_u64).to_be_bytes()),
            TraceFlags::SAMPLED,
            false,
            first.clone(),
        );
        note_start(&span, &server);
        assert_eq!(ids_of(&span).parent_trace_id, None);

        // And they are sampled each on their own, not by the shared trace.
        let other = SpanContext::new(
            trace(),
            SpanId::from_bytes((7_u64).to_be_bytes()),
            TraceFlags::SAMPLED,
            false,
            second,
        );
        assert_ne!(roll_of(&span), roll_of(&other));
    }

    #[test]
    fn a_roll_is_between_zero_and_one_and_the_same_for_a_piece_of_work() {
        let span = |state| {
            SpanContext::new(
                trace(),
                SpanId::from_bytes((8_u64).to_be_bytes()),
                TraceFlags::SAMPLED,
                false,
                state,
            )
        };
        let first = roll_of(&span(state_with(TRACE)));
        assert!((0.0..1.0).contains(&first));
        assert_eq!(first, roll_of(&span(state_with(TRACE))));
        assert_eq!(roll([0; 16]), 0.0);
        assert!(roll([0xff; 16]) < 1.0);
    }

    #[test]
    fn new_ids_differ() {
        assert_ne!(random_id(), random_id());
    }
}
