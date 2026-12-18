//! Bounded, opt-in local diagnostics. No disk I/O on render or audio paths.
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

#[derive(Default)]
struct Data {
    counters: BTreeMap<&'static str, u64>,
    samples: BTreeMap<&'static str, Vec<f64>>,
}
static DATA: OnceLock<Mutex<Data>> = OnceLock::new();
static START: OnceLock<Instant> = OnceLock::new();
pub fn init() {
    let _ = START.set(Instant::now());
}
fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::args().any(|a| {
            matches!(
                a.as_str(),
                "--snapshot" | "--exercise-ui" | "--performance-check"
            )
        })
    })
}
pub fn count(name: &'static str) {
    if enabled() {
        *DATA
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .counters
            .entry(name)
            .or_default() += 1;
    }
}
pub fn elapsed(name: &'static str, started: Instant) {
    duration(name, started.elapsed());
}
pub fn duration(name: &'static str, duration: Duration) {
    if !enabled() {
        return;
    }
    let mut data = DATA.get_or_init(Default::default).lock().unwrap();
    let samples = data.samples.entry(name).or_default();
    if samples.len() < 512 {
        samples.push(duration.as_secs_f64() * 1000.);
    }
}
pub fn since_start(name: &'static str) {
    if let Some(start) = START.get() {
        elapsed(name, *start);
    }
}
pub fn report() -> Value {
    let data = DATA.get_or_init(Default::default).lock().unwrap();
    let samples = data
        .samples
        .iter()
        .map(|(name, values)| {
            let mut sorted = values.clone();
            sorted.sort_by(f64::total_cmp);
            let p = |percent: f64| {
                sorted
                    .get(((sorted.len() as f64 * percent).ceil() as usize).saturating_sub(1))
                    .copied()
                    .unwrap_or(0.)
            };
            (
                (*name).to_string(),
                json!({"count":sorted.len(),"p50Ms":p(0.5),"p95Ms":p(0.95),"p99Ms":p(0.99)}),
            )
        })
        .collect::<serde_json::Map<String, Value>>();
    json!({"counters":data.counters,"timings":samples})
}
