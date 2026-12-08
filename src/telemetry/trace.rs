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
//! names the trace it was started from. The two meet like this:
//!
//! - Work that starts a trace (a request without `traceparent`, a command run
//!   by hand) has the OpenTelemetry trace id as its trace id, so it is the id
//!   the application's own tracing tool shows. It has no parent.
//! - Work that continues a trace from elsewhere (a job, a request from
//!   another service) gets an id of its own, made from the trace id and its
//!   own span id, and its parent is the trace it continues. A job's parent is
//!   therefore the trace id of the request that queued it, which is what the
//!   PHP SDK sends.
//!
//! The ids are written as the PHP SDK writes them: 32 lowercase hex
//! characters in the groups 8-4-4-4-12. A job queued by another job has the
//! first request's trace as its parent, not the other job's, since the
//! trace context it carries does not say which job queued it.

use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};

use opentelemetry::trace::{SpanId, TraceId};

/// LaraBug's trace id of a span of work, and the trace it was started from.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Ids {
    pub trace_id: String,
    pub parent_trace_id: Option<String>,
}

/// The ids of a span of work: its trace, its own span, and whether its parent
/// is in another process.
pub(crate) fn ids(trace: TraceId, span: SpanId, continues_remote_trace: bool) -> Ids {
    if !continues_remote_trace {
        return Ids {
            trace_id: dashed(trace.to_bytes()),
            parent_trace_id: None,
        };
    }

    // The trace's first half and the span's id: unique within the trace,
    // since span ids are, and as random as the trace id across traces.
    let mut own = [0_u8; 16];
    own[..8].copy_from_slice(&trace.to_bytes()[..8]);
    own[8..].copy_from_slice(&span.to_bytes());

    Ids {
        trace_id: dashed(own),
        parent_trace_id: Some(dashed(trace.to_bytes())),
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

/// The spans that continue a trace from another process, noted when they
/// start. The OpenTelemetry span says so only once it ends, and an error
/// report needs the ids while the work is still running.
pub(crate) struct Continued {
    spans: Mutex<Option<HashSet<SpanId>>>,
}

/// The most spans noted at once. Only requests with `traceparent`, jobs and
/// scheduled processes are noted, and each is forgotten when it ends, so this
/// is only reached when spans never end.
const MOST_CONTINUED: usize = 10_000;

impl Continued {
    pub(crate) const fn new() -> Self {
        Self {
            spans: Mutex::new(None),
        }
    }

    pub(crate) fn note(&self, span: SpanId) {
        let mut spans = self.spans.lock().unwrap_or_else(PoisonError::into_inner);
        let spans = spans.get_or_insert_with(HashSet::new);
        if spans.len() >= MOST_CONTINUED {
            spans.clear();
        }
        spans.insert(span);
    }

    pub(crate) fn contains(&self, span: SpanId) -> bool {
        self.spans
            .try_lock()
            .map(|spans| spans.as_ref().is_some_and(|spans| spans.contains(&span)))
            .unwrap_or(false)
    }

    pub(crate) fn forget(&self, span: SpanId) {
        self.spans
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .map(|spans| spans.remove(&span));
    }
}

impl std::fmt::Debug for Continued {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Continued").finish_non_exhaustive()
    }
}

/// The spans that continue a trace from another process, for this process.
pub(crate) static CONTINUED: Continued = Continued::new();

/// A number between 0 and 1 from a trace id, for sampling: the same for
/// every span of a trace, and as random as the id.
pub(crate) fn roll(trace: TraceId) -> f64 {
    let bytes = trace.to_bytes();
    let mut low = [0_u8; 8];
    low.copy_from_slice(&bytes[8..]);

    // The top 53 bits, which an f64 holds exactly.
    (u64::from_be_bytes(low) >> 11) as f64 / (1_u64 << 53) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trace() -> TraceId {
        TraceId::from_hex("4bf92f3577b34da6a3ce929d0e0e4736").unwrap()
    }

    fn span() -> SpanId {
        SpanId::from_hex("00f067aa0ba902b7").unwrap()
    }

    #[test]
    fn work_that_starts_a_trace_has_the_trace_id_dashed_like_the_php_sdk() {
        assert_eq!(
            ids(trace(), span(), false),
            Ids {
                trace_id: "4bf92f35-77b3-4da6-a3ce-929d0e0e4736".to_string(),
                parent_trace_id: None,
            }
        );
    }

    #[test]
    fn work_that_continues_a_trace_has_its_own_id_and_the_trace_as_parent() {
        let ids = ids(trace(), span(), true);

        assert_eq!(ids.trace_id, "4bf92f35-77b3-4da6-00f0-67aa0ba902b7");
        assert_eq!(
            ids.parent_trace_id.as_deref(),
            Some("4bf92f35-77b3-4da6-a3ce-929d0e0e4736")
        );
    }

    #[test]
    fn a_roll_is_between_zero_and_one_and_the_same_for_a_trace() {
        let first = roll(trace());
        assert!((0.0..1.0).contains(&first));
        assert_eq!(first, roll(trace()));
        assert_eq!(roll(TraceId::from_bytes([0; 16])), 0.0);
        assert!(roll(TraceId::from_bytes([0xff; 16])) < 1.0);
    }

    #[test]
    fn remembers_and_forgets_continued_spans() {
        let continued = Continued::new();
        continued.note(span());
        assert!(continued.contains(span()));
        continued.forget(span());
        assert!(!continued.contains(span()));
    }
}
