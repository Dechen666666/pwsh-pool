//! Connection counters. Do not retain commands, project paths or tool payloads.
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, LazyLock, Mutex,
};
use std::time::Instant;

pub type Token = Arc<AtomicUsize>;
thread_local! {static COUNT: RefCell<Token> = RefCell::new(Token::default());}
pub struct Scope(Token);
impl Drop for Scope {
    fn drop(&mut self) {
        COUNT.with(|v| {
            v.replace(self.0.clone());
        });
    }
}
pub fn enter(t: Token) -> Scope {
    Scope(COUNT.with(|v| v.replace(t)))
}
pub fn capture() -> Token {
    COUNT.with(|v| v.borrow().clone())
}
pub fn sent() {
    capture().fetch_add(1, Ordering::Relaxed);
}

#[derive(Default)]
struct Totals {
    calls: u64,
    failed: u64,
    duplicates: u64,
    elapsed: f64,
    max: f64,
}
impl Totals {
    fn add(&mut self, ms: f64, failed: bool, dup: bool) {
        self.calls += 1;
        self.failed += failed as u64;
        self.duplicates += dup as u64;
        self.elapsed += ms;
        self.max = self.max.max(ms);
    }
    fn export(&self) -> Value {
        json!({"calls":self.calls,"failures":self.failed,"duplicates":self.duplicates,
            "total_ms":self.elapsed,"max_ms":self.max,
            "mean_ms":(self.calls>0).then(||self.elapsed/self.calls as f64)})
    }
}
#[derive(Default)]
struct Group {
    total: Totals,
    tools: BTreeMap<String, Totals>,
    last: Option<Instant>,
    intervals: Totals,
}
impl Group {
    fn record(&mut self, name: &str, ms: f64, fail: bool, dup: bool) {
        self.total.add(ms, fail, dup);
        self.tools
            .entry(name.to_owned())
            .or_default()
            .add(ms, fail, dup);
        if let Some(last) = self.last.replace(Instant::now()) {
            self.intervals
                .add(last.elapsed().as_secs_f64() * 1000., false, false);
        }
    }
    fn export(&self) -> Value {
        let mut v = self.total.export();
        v["by_tool"] = Value::Object(
            self.tools
                .iter()
                .map(|(k, t)| (k.clone(), t.export()))
                .collect(),
        );
        v["completion_intervals"] = json!({"count":self.intervals.calls,"mean_ms":self.intervals.export()["mean_ms"],"max_ms":(self.intervals.calls>0).then_some(self.intervals.max)});
        v
    }
}
#[derive(Default)]
struct Stats {
    external: Group,
    internal: Group,
    combined: usize,
    primitives: usize,
    coalesced: usize,
    outcomes: BTreeMap<String, u64>,
}
static STATS: LazyLock<Mutex<Stats>> = LazyLock::new(Mutex::default);
pub fn record(name: &str, start: Instant, status: &str, body: &Value, internal: bool) {
    let ms = start.elapsed().as_secs_f64() * 1000.;
    let mut s = STATS.lock().unwrap_or_else(|e| e.into_inner());
    let dup = body.get("focus").is_some() && body["executed"] == false;
    let failed = matches!(status, "failed" | "blocked" | "unknown");
    if internal {
        s.internal.record(name, ms, failed, dup);
        return;
    }
    *s.outcomes.entry(status.to_owned()).or_default() += 1;
    s.external.record(name, ms, failed, dup);
    let count = capture().load(Ordering::Relaxed);
    if count > 0 {
        s.combined += 1;
        s.primitives += count;
    }
    if name == "parallel_batch" {
        if let Some(rows) = body["results"].as_array() {
            s.coalesced += rows
                .iter()
                .filter(|r| r.get("duplicate_of").is_some())
                .count();
        }
    }
}
pub fn snapshot() -> Value {
    let s = STATS.lock().unwrap_or_else(|e| e.into_inner());
    json!({"ok":true,"scope":"connection","outcomes":s.outcomes,"external":s.external.export(),"internal":s.internal.export(),
        "combined_requests":s.combined,"combined_primitive_calls":s.primitives,
        "coalesced_batch_items":s.coalesced,"estimated_mcp_requests_saved":s.primitives-s.combined,
        "basis":"Actual inner primitives less one per nonempty aggregate. Times may overlap. No model latency measured."})
}
