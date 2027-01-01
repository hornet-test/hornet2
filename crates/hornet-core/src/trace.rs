//! Trace ids for requests, so that what a service recorded about a request
//! can be found from the step that sent it.
//!
//! A workflow run is one trace and every request in it a span of its own,
//! which the service sees as the parent of its spans through the W3C Trace
//! Context header `traceparent`.

use std::fmt;
use std::hash::{BuildHasher, RandomState};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Serialize, Serializer};

/// Shown as 32 hexadecimal digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TraceId(u128);

/// Shown as 16 hexadecimal digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SpanId(u64);

/// The span a request is sent in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpanContext {
    pub trace_id: TraceId,
    pub span_id: SpanId,
}

impl TraceId {
    pub(crate) fn random() -> Self {
        // All zeros is the one value that is not valid.
        TraceId((u128::from(random()) << 64 | u128::from(random())).max(1))
    }
}

impl SpanId {
    pub(crate) fn random() -> Self {
        SpanId(random().max(1))
    }
}

impl SpanContext {
    /// A new span in a trace.
    pub(crate) fn new(trace_id: TraceId) -> Self {
        SpanContext {
            trace_id,
            span_id: SpanId::random(),
        }
    }

    /// The `traceparent` value. It asks the service to record the trace: the
    /// usual samplers follow the caller's decision.
    pub(crate) fn traceparent(&self) -> String {
        format!("00-{}-{}-01", self.trace_id, self.span_id)
    }

    /// Reads a `traceparent` value, also of versions to come, which may only
    /// add fields at the end.
    pub(crate) fn parse(traceparent: &str) -> Option<Self> {
        let hex = |s: &str, len: usize| {
            let lower = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
            (s.len() == len && s.bytes().all(lower)).then(|| u128::from_str_radix(s, 16).ok())?
        };
        let mut parts = traceparent.trim().split('-');
        let version = hex(parts.next()?, 2).filter(|v| *v != 0xff)?;
        let trace = hex(parts.next()?, 32).filter(|id| *id != 0)?;
        let span = hex(parts.next()?, 16).filter(|id| *id != 0)?;
        hex(parts.next()?, 2)?;
        if version == 0 && parts.next().is_some() {
            return None;
        }
        Some(SpanContext {
            trace_id: TraceId(trace),
            span_id: SpanId(span as u64),
        })
    }
}

impl fmt::Display for TraceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}

impl fmt::Display for SpanId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

impl Serialize for TraceId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl Serialize for SpanId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

/// Says yes to a share of calls, in no order that could match others'.
pub(crate) fn in_share(share: f64) -> bool {
    // `as` keeps within the range, so 1.0 and more always pick.
    share > 0.0 && random() <= (share * u64::MAX as f64) as u64
}

/// Numbers that differ within a run and between runs. They need not be hard
/// to guess: hashing a counter with keys from the operating system is enough.
fn random() -> u64 {
    static KEYS: OnceLock<RandomState> = OnceLock::new();
    static NEXT: AtomicU64 = AtomicU64::new(0);
    KEYS.get_or_init(RandomState::new)
        .hash_one(NEXT.fetch_add(1, Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_what_it_reads() {
        // The example of the Trace Context recommendation.
        let text = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let span = SpanContext::parse(text).unwrap();
        assert_eq!(span.traceparent(), text);
        assert_eq!(
            serde_json::to_value(span).unwrap(),
            serde_json::json!({
                "traceId": "4bf92f3577b34da6a3ce929d0e0e4736",
                "spanId": "00f067aa0ba902b7",
            })
        );
        let later = text.replacen("00", "cc", 1) + "-what-else";
        assert_eq!(SpanContext::parse(&later), Some(span));
    }

    #[test]
    fn rejects_invalid_values() {
        for bad in [
            "",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-x",
            "ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
            "00-+bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        ] {
            assert_eq!(SpanContext::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn picks_a_share() {
        let count = |share| (0..10_000).filter(|_| in_share(share)).count();
        assert_eq!((count(0.0), count(1.0)), (0, 10_000));
        assert!((800..1200).contains(&count(0.1)));
    }

    #[test]
    fn ids_differ() {
        let ids: std::collections::HashSet<_> = (0..10_000).map(|_| TraceId::random()).collect();
        assert_eq!(ids.len(), 10_000);
    }
}
