//! Telling a refusal because the conversation does not fit the context window apart from other failures.

use crate::provider::ProviderError;

/// A refusal because the conversation does not fit the context window: the tokens the request had and the window the
/// server has, when its message says them ("115485 tokens exceeds the 95232-token context window").
pub fn context_overflow(error: &ProviderError) -> Option<(Option<u64>, Option<u64>)> {
    let (status, message) = match error {
        ProviderError::Http { status, message } => (*status, message.as_str()),
        ProviderError::Other(message) => (0, message.as_str()),
        ProviderError::Cancelled => return None,
    };
    if status == 429 || status >= 500 {
        return None;
    }
    let lower = message.to_lowercase();
    // A rate limit can also ask for a shorter request; compacting the history would not help it.
    if ["rate limit", "rate_limit", "ratelimit", "too many requests", "tokens per min"].iter().any(|k| lower.contains(k)) {
        return None;
    }
    let says = ["message too long", "prompt is too long", "context length", "context_length", "context window", "context size", "maximum context", "too many tokens", "exceeds the available context", "input is too long", "reduce the length"].iter().any(|k| lower.contains(k));
    if !says {
        return None;
    }
    let mut numbers: Vec<u64> = regex::Regex::new(r"\d[\d,]{3,}").unwrap().find_iter(message).filter_map(|m| m.as_str().replace(',', "").parse().ok()).collect();
    numbers.retain(|n| *n >= 1000);
    numbers.dedup();
    Some(match numbers.as_slice() {
        [a, b, ..] => (Some(*a.max(b)), Some(*a.min(b))),
        [a] => (None, Some(*a)),
        [] => (None, None),
    })
}