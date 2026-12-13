//! Shared memory-safety primitives: zero-leak keyed async mutex pools, zero-allocation
//! JSON heap-size estimation, and byte-weighted cache budget helpers.
//!
//! Every variable-size in-process `moka` cache across `open_estate` and host extensions
//! should use these helpers (`.weigher(...)` + explicit byte budget + TTL/TTI) so steady-state
//! RSS stays strictly bounded under container memory limits (512 MiB – 1 GiB).

use dashmap::DashMap;
use serde_json::Value;
use std::mem::size_of;
use std::sync::{Arc, Weak};
use tokio::sync::{Mutex, OwnedMutexGuard};

/// Minimum entry weight returned to `moka::Cache::builder().weigher(...)` so even empty
/// entries consume non-zero budget and cannot accumulate unboundedly.
pub const MIN_CACHE_ENTRY_WEIGHT_BYTES: usize = 64;

/// Maximum JSON recursion depth traversed by [`estimate_json_value_bytes`] so pathological
/// payloads cannot overflow the stack.
const MAX_JSON_ESTIMATE_DEPTH: usize = 64;

/// Clamps a byte estimate into `moka`'s `u32` weight range (`>= 1`).
#[inline]
pub fn weigh_bytes(bytes: usize) -> u32 {
    bytes
        .max(MIN_CACHE_ENTRY_WEIGHT_BYTES)
        .min(u32::MAX as usize) as u32
}

/// Zero-allocation recursive estimate of the in-memory heap footprint of a `serde_json::Value`.
///
/// Accounts for `Value` enum slots, `String` backing buffers, `Vec` slots, and `Map` entry
/// overhead so `moka` byte budgets track actual Rust heap consumption rather than compressed wire size.
pub fn estimate_json_value_bytes(v: &Value) -> usize {
    estimate_json_value_bytes_inner(v, 0)
}

fn estimate_json_value_bytes_inner(v: &Value, depth: usize) -> usize {
    let base = size_of::<Value>();
    if depth >= MAX_JSON_ESTIMATE_DEPTH {
        return base;
    }
    match v {
        Value::Null | Value::Bool(_) | Value::Number(_) => base,
        Value::String(s) => base.saturating_add(s.capacity().max(s.len())),
        Value::Array(arr) => {
            let mut total = base.saturating_add(arr.capacity().saturating_mul(size_of::<Value>()));
            for item in arr {
                total = total.saturating_add(
                    estimate_json_value_bytes_inner(item, depth + 1).saturating_sub(base),
                );
            }
            total
        }
        Value::Object(map) => {
            // BTreeMap / IndexMap node + String key struct + key buffer + Value slot
            let mut total = base.saturating_add(map.len().saturating_mul(48 + size_of::<Value>()));
            for (k, val) in map {
                total = total.saturating_add(k.capacity().max(k.len()));
                total = total.saturating_add(
                    estimate_json_value_bytes_inner(val, depth + 1).saturating_sub(base),
                );
            }
            total
        }
    }
}

/// Reads an optional byte-budget override from the environment (`env_var`), clamping it into
/// `[min_bytes, max_bytes]` and falling back to `default_bytes`.
pub fn cache_budget_bytes(
    env_var: &str,
    default_bytes: u64,
    min_bytes: u64,
    max_bytes: u64,
) -> u64 {
    std::env::var(env_var)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .map(|n| n.clamp(min_bytes, max_bytes))
        .unwrap_or_else(|| default_bytes.clamp(min_bytes, max_bytes))
}

/// Cancellation-safe, zero-leak per-key async mutex pool.
///
/// Stores `Weak<tokio::sync::Mutex<()>>` entries in a `DashMap` and removes each entry via
/// `remove_if(|_, w| w.strong_count() == 0)` as soon as the last waiter/holder for that key
/// finishes (or is cancelled). Guarantees:
/// - **Strict mutual exclusion** for concurrent callers sharing the same key (every live waiter
///   upgrades the same `Weak` while any holder is active).
/// - **O(active concurrent keys) memory** — zero retained entries once locks drop, even across
///   millions of distinct keys.
pub struct KeyedMutexPool {
    locks: DashMap<String, Weak<Mutex<()>>>,
}

impl Default for KeyedMutexPool {
    fn default() -> Self {
        Self::new()
    }
}

struct KeyedCleanupOnDrop<'a> {
    pool: &'a KeyedMutexPool,
    key: String,
}

impl Drop for KeyedCleanupOnDrop<'_> {
    fn drop(&mut self) {
        self.pool
            .locks
            .remove_if(&self.key, |_, w| w.strong_count() == 0);
    }
}

/// RAII guard returned by [`KeyedMutexPool::lock`].
///
/// Field declaration order is critical: `_guard` drops BEFORE `_cleanup`, decrementing the
/// `Arc<Mutex<()>>` strong count before `remove_if` checks `strong_count() == 0`.
pub struct KeyedMutexGuard<'a> {
    _guard: OwnedMutexGuard<()>,
    _cleanup: KeyedCleanupOnDrop<'a>,
}

impl KeyedMutexPool {
    pub fn new() -> Self {
        Self {
            locks: DashMap::new(),
        }
    }

    /// Acquires exclusive async access for `key`, automatically reclaiming the map slot when
    /// no tasks hold or await `key` (including if this future is cancelled mid-await).
    pub async fn lock(&self, key: impl Into<String>) -> KeyedMutexGuard<'_> {
        let key = key.into();
        // Declared BEFORE `mutex` so reverse local drop order drops `mutex` (decrementing
        // strong_count) before `_cleanup` runs `remove_if` if this future is cancelled.
        let cleanup = KeyedCleanupOnDrop {
            pool: self,
            key: key.clone(),
        };
        let mutex = {
            let mut entry = self.locks.entry(key).or_insert_with(Weak::new);
            if let Some(existing) = entry.value().upgrade() {
                existing
            } else {
                let fresh = Arc::new(Mutex::new(()));
                *entry.value_mut() = Arc::downgrade(&fresh);
                fresh
            }
        };
        let guard = mutex.lock_owned().await;
        KeyedMutexGuard {
            _guard: guard,
            _cleanup: cleanup,
        }
    }

    /// Current number of keys tracked in the pool (equals 0 when idle).
    pub fn len(&self) -> usize {
        self.locks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.locks.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn unit_estimate_json_value_bytes_scales_with_payload() {
        let small = json!({"a": 1});
        let big = json!({"blob": "x".repeat(64 * 1024), "arr": vec![1, 2, 3, 4]});
        let small_b = estimate_json_value_bytes(&small);
        let big_b = estimate_json_value_bytes(&big);
        assert!(small_b > 0);
        assert!(big_b >= 64 * 1024);
        assert!(big_b > small_b * 100);
        assert!(weigh_bytes(0) >= MIN_CACHE_ENTRY_WEIGHT_BYTES as u32);
    }

    #[tokio::test]
    async fn unit_keyed_mutex_pool_serializes_same_key_and_reclaims_all_keys() {
        let pool = Arc::new(KeyedMutexPool::new());
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));

        // 32 concurrent tasks hammering the same key must strictly serialize (max_active == 1).
        let mut handles = Vec::new();
        for _ in 0..32 {
            let p = Arc::clone(&pool);
            let a = Arc::clone(&active);
            let m = Arc::clone(&max_active);
            handles.push(tokio::spawn(async move {
                let _g = p.lock("hot-key").await;
                let cur = a.fetch_add(1, Ordering::SeqCst) + 1;
                m.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(2)).await;
                a.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(max_active.load(Ordering::SeqCst), 1);
        assert_eq!(pool.len(), 0, "pool must reclaim key once all guards drop");

        // 5,000 distinct keys must leave 0 entries retained.
        for i in 0..5_000 {
            let _g = pool.lock(format!("unique-key-{i}")).await;
        }
        assert_eq!(pool.len(), 0);

        // Cancelled waiter must also leave 0 entries retained after holder drops.
        let holder = pool.lock("cancel-key").await;
        let p2 = Arc::clone(&pool);
        let waiter = tokio::spawn(async move {
            let _g = p2.lock("cancel-key").await;
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        waiter.abort();
        let _ = waiter.await;
        drop(holder);
        assert_eq!(pool.len(), 0, "cancelled waiter must not leak map slot");
    }
}
