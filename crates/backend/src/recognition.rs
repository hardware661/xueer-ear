//! Per-process, per-provider health. Never persist speech or identifiers.
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct Health {
    last_failure: Option<Instant>,
    until: Option<Instant>,
}
impl Health {
    pub fn cooling(&self, now: Instant) -> bool {
        self.until.is_some_and(|end| now < end)
    }
    pub fn record(&mut self, success: bool, now: Instant) {
        if success {
            *self = Self::default();
            return;
        }
        if self
            .last_failure
            .is_some_and(|last| now.saturating_duration_since(last) < Duration::from_secs(30))
        {
            self.until = Some(now + Duration::from_secs(30));
        }
        self.last_failure = Some(now);
    }
}

// 有音频持续上传却没有首字，不能等整段长听写结束才发现连接挂住。
pub fn stalled(elapsed: Duration, visible: &str, retried: bool) -> bool {
    !retried && visible.is_empty() && elapsed >= Duration::from_millis(2500)
}

pub fn budget(frames: u64) -> Duration {
    Duration::from_millis(1300 + frames.min(1350) * 2)
}

#[derive(Debug, PartialEq)]
pub enum Decision {
    Accept,
    Keep,
    Retry,
}
pub fn decision(text: &str, visible: &str, failed: bool) -> Decision {
    if !failed && !text.trim().is_empty() {
        Decision::Accept
    } else if !visible.trim().is_empty() {
        Decision::Keep
    } else {
        Decision::Retry
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cooldown_survives_rounds_and_expires() {
        let now = Instant::now();
        let mut h = Health::default();
        h.record(false, now);
        assert!(!h.cooling(now));
        h.record(false, now);
        assert!(h.cooling(now));
        assert!(!h.cooling(now + Duration::from_secs(31)));
        h.record(true, now);
        assert!(!h.cooling(now));
    }
    #[test]
    fn empty_final_preserves_visible_partial_and_never_replays_it() {
        assert_eq!(decision("  ", "测试", false), Decision::Keep);
        assert_eq!(decision("", "测试", true), Decision::Keep);
        assert_eq!(decision("定稿", "测试", false), Decision::Accept);
        assert_eq!(decision("", "", true), Decision::Retry);
        assert_eq!(decision("", "", false), Decision::Retry);
    }
    #[test]
    fn stalled_stream_switches_only_once_before_first_text() {
        let late = Duration::from_secs(3);
        assert!(stalled(late, "", false));
        assert!(!stalled(late, "", true));
        assert!(!stalled(late, "测试", false));
        assert!(!stalled(Duration::from_secs(1), "", false));
    }
    #[test]
    fn bounded_tail() {
        assert!(budget(300) < Duration::from_secs(2));
        assert!(budget(u64::MAX) <= Duration::from_secs(4));
    }
}

// A recognizer returning no words does not imply the service failed.
pub fn empty_notice(sustained: bool, failed: bool) -> Option<&'static str> {
    if failed {
        Some("channel_failure")
    } else {
        sustained.then_some("no_result")
    }
}

#[test]
fn a_short_empty_turn_is_not_an_outage_or_a_missed_sentence() {
    assert_eq!(empty_notice(false, false), None);
    assert_eq!(empty_notice(true, false), Some("no_result"));
    assert_eq!(empty_notice(true, true), Some("channel_failure"));
    assert_eq!(empty_notice(false, true), Some("channel_failure"));
}
