//! WebFetch 内容缓存：15 分钟，总量 50MiB，超限时先淘汰最久没用的。对应原 `webfetch-cache.ts`。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const CACHE_MAX_BYTES: usize = 50 * 1024 * 1024;

/// 抓取并提取好的内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedContent {
    pub bytes: usize,
    pub content: String,
    pub content_type: String,
    pub final_url: String,
    pub status: u16,
    pub status_text: String,
}

impl CachedContent {
    fn size_bytes(&self) -> usize {
        self.content.len()
    }
}

struct CacheEntry {
    value: CachedContent,
    expires_at: Instant,
}

#[derive(Default)]
struct CacheInner {
    entries: HashMap<String, CacheEntry>,
    /// 最久没用的在前。
    order: VecDeque<String>,
    total_bytes: usize,
}

impl CacheInner {
    fn remove(&mut self, key: &str) {
        if let Some(entry) = self.entries.remove(key) {
            self.total_bytes -= entry.value.size_bytes();
            self.order.retain(|k| k != key);
        }
    }

    fn touch(&mut self, key: &str) {
        self.order.retain(|k| k != key);
        self.order.push_back(key.to_string());
    }

    fn prune(&mut self, now: Instant) {
        let expired: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.expires_at <= now)
            .map(|(key, _)| key.clone())
            .collect();
        for key in expired {
            self.remove(&key);
        }
        while self.total_bytes > CACHE_MAX_BYTES {
            let Some(oldest) = self.order.front().cloned() else {
                break;
            };
            self.remove(&oldest);
        }
    }
}

/// Clone 共享同一份缓存。
#[derive(Clone, Default)]
pub struct FetchCache {
    inner: Arc<Mutex<CacheInner>>,
}

impl FetchCache {
    fn lock(&self) -> std::sync::MutexGuard<'_, CacheInner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn get(&self, key: &str) -> Option<CachedContent> {
        self.get_at(key, Instant::now())
    }

    fn get_at(&self, key: &str, now: Instant) -> Option<CachedContent> {
        let mut inner = self.lock();
        let entry = inner.entries.get(key)?;
        if entry.expires_at <= now {
            inner.remove(key);
            return None;
        }
        let value = entry.value.clone();
        inner.touch(key);
        Some(value)
    }

    pub fn put(&self, key: &str, value: CachedContent) {
        self.put_at(key, value, Instant::now());
    }

    fn put_at(&self, key: &str, value: CachedContent, now: Instant) {
        if value.size_bytes() > CACHE_MAX_BYTES {
            return;
        }
        let mut inner = self.lock();
        inner.remove(key);
        inner.total_bytes += value.size_bytes();
        inner.entries.insert(
            key.to_string(),
            CacheEntry {
                value,
                expires_at: now + CACHE_TTL,
            },
        );
        inner.touch(key);
        inner.prune(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content(text: String) -> CachedContent {
        CachedContent {
            bytes: text.len(),
            content: text,
            content_type: "text/plain".to_string(),
            final_url: "https://example.com/".to_string(),
            status: 200,
            status_text: "OK".to_string(),
        }
    }

    #[test]
    fn entries_expire_after_fifteen_minutes() {
        let cache = FetchCache::default();
        let now = Instant::now();
        cache.put_at("k", content("v".to_string()), now);
        assert!(cache
            .get_at("k", now + Duration::from_secs(14 * 60))
            .is_some());
        assert!(cache
            .get_at("k", now + Duration::from_secs(15 * 60))
            .is_none());
        assert_eq!(cache.lock().total_bytes, 0);
    }

    #[test]
    fn least_recently_used_goes_first_when_over_budget() {
        let cache = FetchCache::default();
        let now = Instant::now();
        let chunk = || content("x".repeat(20 * 1024 * 1024));
        cache.put_at("a", chunk(), now);
        cache.put_at("b", chunk(), now);
        assert!(cache.get_at("a", now).is_some());
        cache.put_at("c", chunk(), now);
        assert!(cache.get_at("b", now).is_none());
        assert!(cache.get_at("a", now).is_some());
        assert!(cache.get_at("c", now).is_some());
    }

    #[test]
    fn oversized_values_are_not_cached() {
        let cache = FetchCache::default();
        cache.put("k", content("x".repeat(CACHE_MAX_BYTES + 1)));
        assert!(cache.get("k").is_none());
    }

    #[test]
    fn replacing_a_key_keeps_the_byte_count_right() {
        let cache = FetchCache::default();
        cache.put("k", content("long value".to_string()));
        cache.put("k", content("v".to_string()));
        assert_eq!(cache.lock().total_bytes, 1);
    }
}
