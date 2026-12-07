//! 弹幕与互动流量控制：屏蔽词过滤、滑动窗口限流（含丢弃计数）与礼物连击聚合。

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use crate::state::MAX_KOTONE_EVENTS_PER_SEC;

/// 屏蔽词过滤器（支持逗号或换行分隔，大小写不敏感）。
#[derive(Debug, Clone, Default)]
pub struct BannedWordFilter {
    words: Vec<String>,
}

impl BannedWordFilter {
    pub fn from_config_str(raw: &str) -> Self {
        let words = raw
            .split([',', '，', '\n', '\r'])
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        Self { words }
    }

    pub fn is_blocked(&self, text: &str) -> bool {
        if self.words.is_empty() {
            return false;
        }
        let lower = text.to_ascii_lowercase();
        self.words.iter().any(|w| lower.contains(w))
    }
}

/// 1 秒滑动窗口限流器（严格不超过配置的阈值与 Kotone 20 条/秒上限）。
#[derive(Debug)]
pub struct RateLimiter {
    max_per_sec: u32,
    window: VecDeque<Instant>,
    dropped_count: u64,
}

impl RateLimiter {
    pub fn new(max_per_sec: u32) -> Self {
        Self {
            max_per_sec: max_per_sec.clamp(1, MAX_KOTONE_EVENTS_PER_SEC),
            window: VecDeque::new(),
            dropped_count: 0,
        }
    }

    pub fn set_limit(&mut self, max_per_sec: u32) {
        self.max_per_sec = max_per_sec.clamp(1, MAX_KOTONE_EVENTS_PER_SEC);
    }

    pub fn try_acquire(&mut self, now: Instant) -> bool {
        let cutoff = now.checked_sub(Duration::from_secs(1)).unwrap_or(now);
        while let Some(&front) = self.window.front() {
            if front <= cutoff {
                self.window.pop_front();
            } else {
                break;
            }
        }
        if self.window.len() >= self.max_per_sec as usize {
            self.dropped_count += 1;
            false
        } else {
            self.window.push_back(now);
            true
        }
    }

    pub fn dropped_count(&self) -> u64 {
        self.dropped_count
    }

    pub fn reset_dropped(&mut self) {
        self.dropped_count = 0;
        self.window.clear();
    }
}

/// 最近 1 分钟弹幕速率统计器。
#[derive(Debug, Default)]
pub struct DanmakuRateTracker {
    timestamps: VecDeque<Instant>,
}

impl DanmakuRateTracker {
    pub fn record(&mut self, now: Instant) {
        self.prune(now);
        self.timestamps.push_back(now);
    }

    pub fn per_min(&mut self, now: Instant) -> u64 {
        self.prune(now);
        self.timestamps.len() as u64
    }

    pub fn clear(&mut self) {
        self.timestamps.clear();
    }

    fn prune(&mut self, now: Instant) {
        let cutoff = now.checked_sub(Duration::from_secs(60)).unwrap_or(now);
        while let Some(&front) = self.timestamps.front() {
            if front <= cutoff {
                self.timestamps.pop_front();
            } else {
                break;
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ComboKey {
    user: String,
    gift_name: String,
}

#[derive(Debug, Clone)]
struct ComboBucket {
    count: u64,
    total_value_cny: f64,
    last_seen: Instant,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AggregatedGift {
    pub user: String,
    pub gift_name: String,
    pub count: u64,
    pub total_value_cny: f64,
}

/// 礼物连击合并器：把同一观众在短时间窗口（默认 1.5 秒）内连送的同款礼物合并为一条事件。
#[derive(Debug)]
pub struct GiftComboAggregator {
    window: Duration,
    buckets: HashMap<ComboKey, ComboBucket>,
}

impl Default for GiftComboAggregator {
    fn default() -> Self {
        Self::new(Duration::from_millis(1500))
    }
}

impl GiftComboAggregator {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            buckets: HashMap::new(),
        }
    }

    pub fn push(
        &mut self,
        user: String,
        gift_name: String,
        count: u64,
        total_value_cny: f64,
        now: Instant,
    ) {
        let key = ComboKey { user, gift_name };
        self.buckets
            .entry(key)
            .and_modify(|b| {
                b.count = b.count.saturating_add(count);
                b.total_value_cny += total_value_cny;
                b.last_seen = now;
            })
            .or_insert(ComboBucket {
                count,
                total_value_cny,
                last_seen: now,
            });
    }

    pub fn drain_ready(&mut self, now: Instant) -> Vec<AggregatedGift> {
        let mut ready = Vec::new();
        let expired_keys: Vec<ComboKey> = self
            .buckets
            .iter()
            .filter(|(_, b)| now.saturating_duration_since(b.last_seen) >= self.window)
            .map(|(k, _)| k.clone())
            .collect();
        for key in expired_keys {
            if let Some(bucket) = self.buckets.remove(&key) {
                ready.push(AggregatedGift {
                    user: key.user,
                    gift_name: key.gift_name,
                    count: bucket.count,
                    total_value_cny: (bucket.total_value_cny * 1000.0).round() / 1000.0,
                });
            }
        }
        ready
    }

    pub fn flush_all(&mut self) -> Vec<AggregatedGift> {
        self.buckets
            .drain()
            .map(|(key, bucket)| AggregatedGift {
                user: key.user,
                gift_name: key.gift_name,
                count: bucket.count,
                total_value_cny: (bucket.total_value_cny * 1000.0).round() / 1000.0,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn banned_word_filter_matches_comma_and_newline_case_insensitively() {
        let filter = BannedWordFilter::from_config_str("刷屏，广告\nSpamWord");
        assert!(filter.is_blocked("别刷屏了"));
        assert!(filter.is_blocked("this has spamword inside"));
        assert!(filter.is_blocked("广告联系"));
        assert!(!filter.is_blocked("正常加油弹幕"));
    }

    #[test]
    fn rate_limiter_drops_excess_and_recovers_after_window() {
        let mut rl = RateLimiter::new(2);
        let t0 = Instant::now();
        assert!(rl.try_acquire(t0));
        assert!(rl.try_acquire(t0 + Duration::from_millis(100)));
        assert!(!rl.try_acquire(t0 + Duration::from_millis(200)));
        assert_eq!(rl.dropped_count(), 1);
        assert!(rl.try_acquire(t0 + Duration::from_millis(1050)));
        assert_eq!(rl.dropped_count(), 1);
    }

    #[test]
    fn gift_combo_aggregator_combines_rapid_same_user_gifts() {
        let mut agg = GiftComboAggregator::new(Duration::from_millis(1500));
        let t0 = Instant::now();
        agg.push("Alice".into(), "辣条".into(), 1, 0.1, t0);
        agg.push(
            "Alice".into(),
            "辣条".into(),
            2,
            0.2,
            t0 + Duration::from_millis(500),
        );
        agg.push(
            "Bob".into(),
            "小花花".into(),
            1,
            0.1,
            t0 + Duration::from_millis(600),
        );

        assert!(agg.drain_ready(t0 + Duration::from_millis(1800)).is_empty());
        let drained = agg.drain_ready(t0 + Duration::from_millis(2150));
        assert_eq!(drained.len(), 2);
        let alice = drained.iter().find(|g| g.user == "Alice").unwrap();
        assert_eq!(alice.count, 3);
        assert!((alice.total_value_cny - 0.3).abs() < 1e-6);
    }
}
