//! Limit evidence in session transcripts (ported from the legacy
//! `limits.rs`, `limit_entry`).
//!
//! The CLI records a usage limit as an API-error entry: `error:
//! "rate_limit"`, or a `prompt_too_long` assistant entry whose text is the
//! failed compaction on the weekly limit. Subagent transcripts
//! (`<session>/subagents/agent-*.jsonl`, workflow agents one level
//! deeper) hold entries of the same shape, and count the same: finding and
//! tailing those files is the supervisor's. Only entries stamped at or
//! after `since` (the launch) count: a resumed transcript carries old ones.
use super::limit::{compaction_limit, normalize};
use aswap_core::{LimitSource, RunEvent};
use serde_json::Value;
use std::time::{Duration, SystemTime};

/// The limit one transcript entry records at or after `since`, if any.
pub(super) fn event(entry: &Value, since: SystemTime) -> Option<RunEvent> {
    limit_entry(entry, since).then_some(RunEvent::limit(LimitSource::Transcript))
}

fn limit_entry(entry: &Value, since: SystemTime) -> bool {
    if entry.get("isApiErrorMessage").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    let Some(at) = entry
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
    else {
        return false;
    };
    // Entries carry milliseconds; `since` may carry more precision.
    let since = since.checked_sub(Duration::from_millis(1)).unwrap_or(since);
    at >= chrono::DateTime::<chrono::Utc>::from(since)
        && match entry.get("error").and_then(Value::as_str) {
            Some("rate_limit") => true,
            Some("prompt_too_long") if entry["type"] == "assistant" => entry
                .pointer("/message/content")
                .and_then(Value::as_array)
                .is_some_and(|blocks| {
                    blocks.iter().any(|block| {
                        block["type"] == "text"
                            && block["text"]
                                .as_str()
                                .is_some_and(|text| compaction_limit(&normalize(text)))
                    })
                }),
            _ => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LIMIT: Option<RunEvent> = Some(RunEvent::Limit {
        source: LimitSource::Transcript,
        id: None,
    });

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }
    /// 2099-01-10T04:00:00Z
    const T: u64 = 4_071_700_800;

    fn entry(stamp: &str, error: &str) -> Value {
        json!({"type": "assistant", "isApiErrorMessage": true, "timestamp": stamp,
            "error": error, "message": {"content": [{"type": "text",
            "text": "API Error: synthetic"}]}})
    }

    #[test]
    fn a_rate_limit_entry_since_launch_counts() {
        assert_eq!(
            event(&entry("2099-01-10T04:00:00.000Z", "rate_limit"), at(T)),
            LIMIT
        );
        assert_eq!(
            event(&entry("2099-01-10T05:00:00+01:00", "rate_limit"), at(T)),
            LIMIT
        );
        // From before the launch: a resumed transcript's old entry.
        assert_eq!(
            event(&entry("2099-01-10T03:59:59.998Z", "rate_limit"), at(T)),
            None
        );
        // Not an API error, no stamp, another error.
        let mut plain = entry("2099-01-10T04:00:01Z", "rate_limit");
        plain["isApiErrorMessage"] = json!(false);
        assert_eq!(event(&plain, at(T)), None);
        assert_eq!(event(&entry("soon", "rate_limit"), at(T)), None);
        assert_eq!(
            event(&entry("2099-01-10T04:00:01Z", "overloaded"), at(T)),
            None
        );
    }

    #[test]
    fn a_subagent_entry_counts_alike() {
        let mut sub = entry("2099-01-10T04:00:01Z", "rate_limit");
        sub["isSidechain"] = json!(true);
        sub["agentId"] = json!("synthetic-agent");
        assert_eq!(event(&sub, at(T)), LIMIT);
    }

    #[test]
    fn only_a_compaction_failed_on_the_weekly_limit_counts_as_prompt_too_long() {
        let mut e = entry("2099-01-10T04:00:01Z", "prompt_too_long");
        e["message"]["content"][0]["text"] = json!(
            "Prompt is too long · automatic compaction failed: You\u{2019}ve hit your weekly limit · resets Jan 12, 9am"
        );
        // Transcript evidence, so trusted (spec section 8), unlike the same
        // failure seen only on screen.
        assert_eq!(event(&e, at(T)), LIMIT);
        assert!(LimitSource::Transcript.trusted() && !LimitSource::Compaction.trusted());
        let mut user = e.clone();
        user["type"] = json!("user");
        assert_eq!(event(&user, at(T)), None);
        e["message"]["content"][0]["text"] = json!("Prompt is too long");
        assert_eq!(event(&e, at(T)), None);
    }
}
