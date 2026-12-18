//! Cancellation and bounded state for foreground database/media work.
use rusqlite::{Connection, InterruptHandle};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

pub const CANCELLED: &str = "任务已取消";

/// A permit is held until real decoding ends, including cancellation cleanup.
/// Shared by all NativeLibrary instances, not reset when a view changes.
#[derive(Default)]
pub struct DecodeBudget {
    active: Mutex<usize>,
    available: std::sync::Condvar,
    peak: std::sync::atomic::AtomicUsize,
}
impl DecodeBudget {
    pub fn acquire(&self, cancelled: &AtomicBool) -> Result<DecodePermit<'_>, String> {
        let mut active = self.active.lock().map_err(|_| "解码调度锁已损坏")?;
        loop {
            if cancelled.load(Ordering::SeqCst) {
                return Err(CANCELLED.into());
            }
            if *active < 4 {
                break;
            }
            active = self
                .available
                .wait_timeout(active, std::time::Duration::from_millis(20))
                .map_err(|_| "解码调度锁已损坏")?
                .0;
        }
        *active += 1;
        self.peak.fetch_max(*active, Ordering::Relaxed);
        Ok(DecodePermit(self))
    }
    pub fn stats(&self) -> (usize, usize) {
        (
            *self.active.lock().unwrap(),
            self.peak.load(Ordering::Relaxed),
        )
    }
}
pub struct DecodePermit<'a>(&'a DecodeBudget);
impl Drop for DecodePermit<'_> {
    fn drop(&mut self) {
        *self.0.active.lock().unwrap() -= 1;
        self.0.available.notify_one();
    }
}
pub fn decode_budget() -> &'static DecodeBudget {
    static BUDGET: std::sync::OnceLock<DecodeBudget> = std::sync::OnceLock::new();
    BUDGET.get_or_init(Default::default)
}

#[derive(Clone)]
pub struct QueryToken {
    generation: u64,
    cancelled: Arc<AtomicBool>,
}
impl QueryToken {
    pub fn check(&self) -> Result<(), String> {
        if self.cancelled.load(Ordering::SeqCst) {
            Err(CANCELLED.into())
        } else {
            Ok(())
        }
    }
}

#[derive(Default)]
struct LaneState {
    latest: u64,
    cancelled: Option<Arc<AtomicBool>>,
    interrupt: Option<InterruptHandle>,
}
#[derive(Default)]
pub struct QueryLane(Mutex<LaneState>);
impl QueryLane {
    pub fn begin(&self, generation: Option<u64>) -> Result<QueryToken, String> {
        let mut state = self.0.lock().map_err(|_| "查询状态锁已损坏")?;
        let generation = generation.unwrap_or(state.latest + 1);
        if generation <= state.latest {
            return Err(CANCELLED.into());
        }
        if let Some(flag) = &state.cancelled {
            flag.store(true, Ordering::SeqCst);
        }
        if let Some(handle) = state.interrupt.take() {
            handle.interrupt();
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        state.latest = generation;
        state.cancelled = Some(cancelled.clone());
        Ok(QueryToken {
            generation,
            cancelled,
        })
    }

    pub fn cancel(&self, generation: Option<u64>) {
        if let Ok(mut state) = self.0.lock() {
            if generation.is_some_and(|generation| generation < state.latest) {
                return;
            }
            if let Some(generation) = generation {
                state.latest = generation;
            }
            if let Some(flag) = &state.cancelled {
                flag.store(true, Ordering::SeqCst);
            }
            if let Some(handle) = &state.interrupt {
                handle.interrupt();
            }
        }
    }

    pub fn activate<'a>(
        &'a self,
        token: &QueryToken,
        connection: &'a Connection,
    ) -> Result<ActiveQuery<'a>, String> {
        token.check()?;
        let mut state = self.0.lock().map_err(|_| "查询状态锁已损坏")?;
        if state.latest != token.generation {
            return Err(CANCELLED.into());
        }
        state.interrupt = Some(connection.get_interrupt_handle());
        let cancelled = token.cancelled.clone();
        connection
            .progress_handler(1000, Some(move || cancelled.load(Ordering::SeqCst)))
            .map_err(|error| format!("设置查询取消回调失败：{error}"))?;
        Ok(ActiveQuery {
            lane: self,
            connection,
            generation: token.generation,
        })
    }
}
pub struct ActiveQuery<'a> {
    lane: &'a QueryLane,
    connection: &'a Connection,
    generation: u64,
}
impl Drop for ActiveQuery<'_> {
    fn drop(&mut self) {
        let _ = self.connection.progress_handler(0, None::<fn() -> bool>);
        if let Ok(mut state) = self.lane.0.lock() {
            if state.latest == self.generation {
                state.interrupt = None;
            }
        }
    }
}

#[derive(Default)]
pub struct CountCache {
    version: Option<i64>,
    values: HashMap<String, i64>,
}
impl CountCache {
    pub fn sync_version(&mut self, version: i64) {
        if self.version != Some(version) {
            self.values.clear();
            self.version = Some(version);
        }
    }
    pub fn get(&self, key: &str) -> Option<i64> {
        self.values.get(key).copied()
    }
    pub fn insert(&mut self, key: String, count: i64) {
        if self.values.len() >= 128 {
            self.values.clear();
        }
        self.values.insert(key, count);
    }
}

#[derive(Default)]
struct DecodeState {
    active: HashMap<u64, Arc<AtomicBool>>,
    cancelled: HashSet<u64>,
}
#[derive(Default)]
pub struct DecodeRegistry(Mutex<DecodeState>);
impl DecodeRegistry {
    pub fn begin(&self, id: Option<u64>) -> Result<DecodeTask<'_>, String> {
        let mut state = self.0.lock().map_err(|_| "解码状态锁已损坏")?;
        let cancelled = Arc::new(AtomicBool::new(
            id.is_some_and(|id| state.cancelled.remove(&id)),
        ));
        if let Some(id) = id {
            state.active.insert(id, cancelled.clone());
        }
        Ok(DecodeTask {
            registry: self,
            id,
            cancelled,
        })
    }
    pub fn cancel(&self, id: u64) {
        if let Ok(mut state) = self.0.lock() {
            if let Some(flag) = state.active.get(&id) {
                flag.store(true, Ordering::SeqCst);
            } else {
                state.cancelled.insert(id);
                if state.cancelled.len() > 1024 {
                    if let Some(oldest) = state.cancelled.iter().min().copied() {
                        state.cancelled.remove(&oldest);
                    }
                }
            }
        }
    }
}
pub struct DecodeTask<'a> {
    registry: &'a DecodeRegistry,
    id: Option<u64>,
    pub cancelled: Arc<AtomicBool>,
}
impl Drop for DecodeTask<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            if let Ok(mut state) = self.registry.0.lock() {
                state.active.remove(&id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancelled_waiter_does_not_steal_or_release_a_live_decode_permit() {
        let budget = Arc::new(DecodeBudget::default());
        let live = AtomicBool::new(false);
        let permits = (0..4)
            .map(|_| budget.acquire(&live).unwrap())
            .collect::<Vec<_>>();
        let cancelled = Arc::new(AtomicBool::new(false));
        let waiting_budget = budget.clone();
        let waiting_cancel = cancelled.clone();
        let waiter = std::thread::spawn(move || waiting_budget.acquire(&waiting_cancel).is_err());
        cancelled.store(true, Ordering::SeqCst);
        assert!(waiter.join().unwrap());
        assert_eq!(budget.stats(), (4, 4));
        drop(permits);
        assert_eq!(budget.stats(), (0, 4));
    }

    #[test]
    fn concurrent_decoders_share_a_process_budget() {
        let budget = Arc::new(DecodeBudget::default());
        let workers = (0..20)
            .map(|_| {
                let budget = budget.clone();
                std::thread::spawn(move || {
                    let flag = AtomicBool::new(false);
                    let _permit = budget.acquire(&flag).unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(5));
                })
            })
            .collect::<Vec<_>>();
        for worker in workers {
            worker.join().unwrap();
        }
        let (active, peak) = budget.stats();
        assert_eq!(active, 0);
        assert!(peak > 0 && peak <= 4);
    }
    #[test]
    fn newer_queries_interrupt_old_sql_and_reject_out_of_order_requests() {
        let lane = QueryLane::default();
        let old = lane.begin(Some(1)).unwrap();
        let connection = Connection::open_in_memory().unwrap();
        let _active = lane.activate(&old, &connection).unwrap();
        let new = lane.begin(Some(3)).unwrap();
        assert!(old.check().is_err());
        assert!(lane.begin(Some(2)).is_err());
        assert!(connection.query_row("WITH RECURSIVE n(x) AS (VALUES(0) UNION ALL SELECT x+1 FROM n WHERE x<100000) SELECT sum(x) FROM n", [], |row| row.get::<_, i64>(0)).is_err());
        lane.cancel(Some(2));
        assert!(new.check().is_ok());
    }
    #[test]
    fn cancellation_that_arrives_before_a_decode_is_retained() {
        let registry = DecodeRegistry::default();
        registry.cancel(1);
        let task = registry.begin(Some(1)).unwrap();
        assert!(task.cancelled.load(Ordering::SeqCst));
        let other = registry.begin(Some(2)).unwrap();
        assert!(!other.cancelled.load(Ordering::SeqCst));
        registry.cancel(2);
        assert!(other.cancelled.load(Ordering::SeqCst));
    }
    #[test]
    fn exact_count_cache_is_invalidated_by_database_version() {
        let mut cache = CountCache::default();
        cache.sync_version(1);
        cache.insert("query".into(), 7);
        cache.sync_version(1);
        assert_eq!(cache.get("query"), Some(7));
        cache.sync_version(2);
        assert_eq!(cache.get("query"), None);
    }
}
