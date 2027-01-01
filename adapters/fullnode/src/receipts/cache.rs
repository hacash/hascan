//! Per-node, byte-bounded LRU. An entry contains only owned response data,
//! never a stable snapshot or a guard on the node's database.
use super::{ReceiptBlock, ReceiptError};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug)]
pub struct ReceiptCacheConfig {
    pub enable: bool,
    pub max_memory_mb: usize,
    pub max_blocks: usize,
    pub ttl_seconds: u64,
    pub max_block_kb: usize,
}

impl Default for ReceiptCacheConfig {
    fn default() -> Self {
        Self {
            enable: true,
            max_memory_mb: 32,
            max_blocks: 200,
            ttl_seconds: 1800,
            max_block_kb: 4096,
        }
    }
}

// The canonical encoding includes the block hash, collection flags, gas and
// every event. A log deletion changes the key even at the same stable height.
type Key = (u64, Arc<[u8]>);
type Loaded = Result<Arc<ReceiptBlock>, ReceiptError>;
type Flight = Arc<OnceLock<Loaded>>;
const MAX_LOADS: usize = 4;

struct Entry {
    block: Arc<ReceiptBlock>,
    bytes: usize,
    inserted: Instant,
    touched: Instant,
}

#[derive(Default)]
struct State {
    bytes: usize,
    entries: BTreeMap<Key, Entry>,
    order: BTreeSet<(Instant, Key)>,
    loading: BTreeMap<Key, Flight>,
}

impl State {
    fn lookup(&mut self, key: &Key, ttl: Duration) -> Option<Arc<ReceiptBlock>> {
        let entry = self.entries.get_mut(key)?;
        self.order.remove(&(entry.touched, key.clone()));
        if !ttl.is_zero() && entry.inserted.elapsed() >= ttl {
            self.bytes -= entry.bytes;
            self.entries.remove(key);
            return None;
        }
        entry.touched = Instant::now();
        self.order.insert((entry.touched, key.clone()));
        Some(entry.block.clone())
    }

    fn insert(&mut self, key: Key, block: Arc<ReceiptBlock>, config: ReceiptCacheConfig) {
        let limit = if config.max_memory_mb == 0 {
            usize::MAX
        } else {
            config.max_memory_mb.saturating_mul(1024 * 1024)
        };
        let bytes = block.bytes() + key.1.len();
        if !config.enable
            || bytes > limit
            || (config.max_block_kb != 0 && bytes > config.max_block_kb.saturating_mul(1024))
        {
            return;
        }
        while (config.max_blocks != 0 && self.entries.len() >= config.max_blocks)
            || limit - self.bytes < bytes
        {
            let (_, old) = self.order.pop_first().expect("nonempty LRU");
            self.bytes -= self.entries.remove(&old).expect("LRU entry").bytes;
        }
        let now = Instant::now();
        self.bytes += bytes;
        self.entries.insert(
            key.clone(),
            Entry {
                block,
                bytes,
                inserted: now,
                touched: now,
            },
        );
        self.order.insert((now, key));
    }
}

pub(super) struct Cache {
    config: ReceiptCacheConfig,
    state: Mutex<State>,
}

impl Cache {
    pub(super) fn new(config: ReceiptCacheConfig) -> Self {
        Self {
            config,
            state: Mutex::default(),
        }
    }

    pub(super) fn get(
        &self,
        height: u64,
        encoded: Vec<u8>,
        load: impl FnOnce() -> Loaded,
    ) -> Loaded {
        let key = (height, Arc::<[u8]>::from(encoded));
        let flight = {
            let mut state = self.state.lock().map_err(|_| ReceiptError::Read)?;
            if let Some(hit) = state.lookup(&key, Duration::from_secs(self.config.ttl_seconds)) {
                return Ok(hit);
            }
            // A loader that unwound without waiters leaves only the map's
            // reference. Reclaim its slot before deciding whether to reject.
            state.loading.retain(|_, f| Arc::strong_count(f) > 1);
            if state.loading.len() >= MAX_LOADS && !state.loading.contains_key(&key) {
                return Err(ReceiptError::Busy);
            }
            state.loading.entry(key.clone()).or_default().clone()
        };
        // Share even an oversized result with current waiters, then release it.
        let result = flight.get_or_init(load).clone();
        let mut state = self.state.lock().map_err(|_| ReceiptError::Read)?;
        if state
            .loading
            .get(&key)
            .is_some_and(|f| Arc::ptr_eq(f, &flight))
        {
            state.loading.remove(&key);
            if let Ok(block) = &result {
                state.insert(key, block.clone(), self.config);
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hascan::Checkpoint;
    use serde_json::json;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn key(n: u8) -> Key {
        (n as u64, Arc::from([n; 32]))
    }
    fn row(n: u8, bytes: usize) -> Loaded {
        let (height, hash) = (n as u64, [n; 32]);
        Ok(Arc::new(ReceiptBlock::new(
            Checkpoint { height, hash },
            &json!({"events":"x".repeat(bytes)}),
            vec![],
        )))
    }

    #[test]
    fn zero_limits_keep_entries_until_explicitly_disabled() {
        for enable in [false, true] {
            let cache = Cache::new(ReceiptCacheConfig {
                enable,
                max_blocks: 0,
                max_memory_mb: 0,
                max_block_kb: 0,
                ttl_seconds: 0,
            });
            let read = || cache.get(1, vec![1; 32], || row(1, 1024)).unwrap();
            let first = read();
            assert_eq!(Arc::ptr_eq(&first, &read()), enable);
        }
    }

    #[test]
    fn ttl_lru_memory_and_per_block_limits() {
        let cache = Cache::new(ReceiptCacheConfig {
            max_blocks: 2,
            max_memory_mb: 1,
            max_block_kb: 800,
            ..Default::default()
        });
        let read = |n: u8| cache.get(n as u64, vec![n; 32], || row(n, 10)).unwrap();
        let first = read(1);
        let second = read(2);
        assert!(Arc::ptr_eq(&first, &read(1)));
        read(3);
        assert!(!Arc::ptr_eq(&second, &read(2)));
        cache
            .state
            .lock()
            .unwrap()
            .entries
            .get_mut(&key(2))
            .unwrap()
            .inserted -= Duration::from_secs(1801);
        let before = cache.state.lock().unwrap().entries[&key(2)].block.clone();
        assert!(!Arc::ptr_eq(&before, &read(2)));
        for n in 4..=5 {
            cache
                .get(n as u64, vec![n; 32], || row(n, 600_000))
                .unwrap();
        }
        assert_eq!(cache.state.lock().unwrap().entries.len(), 1);
        let big = cache.get(6, vec![6; 32], || row(6, 900_000)).unwrap();
        assert!(!Arc::ptr_eq(&big, &read(6)));
        let disabled = Cache::new(ReceiptCacheConfig {
            enable: false,
            ..Default::default()
        });
        disabled.get(1, vec![1; 32], || row(1, 0)).unwrap();
        assert_eq!(disabled.state.lock().unwrap().bytes, 0);
    }

    #[test]
    fn errors_and_mutations_never_reuse_old_results() {
        let cache = Cache::new(Default::default());
        assert!(matches!(
            cache.get(1, vec![1; 32], || Err(ReceiptError::Missing)),
            Err(ReceiptError::Missing)
        ));
        let first = cache.get(1, vec![1; 32], || row(1, 1)).unwrap();
        let mut changed = vec![1; 32];
        changed.push(2);
        let fresh = cache.get(1, changed.clone(), || row(1, 2)).unwrap();
        assert_ne!(first.data, fresh.data);
        let hit = cache
            .get(1, changed, || panic!("lost changed receipt"))
            .unwrap();
        assert!(Arc::ptr_eq(&fresh, &hit));
    }

    #[test]
    fn abandoned_loads_do_not_exhaust_capacity() {
        let cache = Cache::new(Default::default());
        for n in 1..=MAX_LOADS as u8 {
            assert!(
                std::panic::catch_unwind(|| {
                    cache.get(n as u64, vec![n; 32], || panic!("interrupted loader"))
                })
                .is_err()
            );
        }
        assert!(cache.get(9, vec![9; 32], || row(9, 0)).is_ok());
    }

    #[test]
    fn concurrent_misses_join_one_loader_and_enforce_admission() {
        let cache = Cache::new(Default::default());
        let calls = AtomicUsize::new(0);
        let start = Barrier::new(9);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    cache
                        .get(1, vec![1; 32], || {
                            calls.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(20));
                            row(1, 0)
                        })
                        .unwrap();
                });
            }
            start.wait();
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let barrier = Barrier::new(MAX_LOADS + 1);
        std::thread::scope(|scope| {
            for n in 2..2 + MAX_LOADS as u8 {
                let (barrier, cache) = (&barrier, &cache);
                scope.spawn(move || {
                    cache
                        .get(n as u64, vec![n; 32], || {
                            barrier.wait();
                            barrier.wait();
                            row(n, 0)
                        })
                        .unwrap()
                });
            }
            barrier.wait();
            let busy = cache.get(8, vec![8; 32], || row(8, 0));
            let hit = cache.get(1, vec![1; 32], || panic!("lost hot entry"));
            barrier.wait();
            assert!(matches!(busy, Err(ReceiptError::Busy)));
            assert!(hit.is_ok());
        });
    }
}
