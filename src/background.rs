//! Connection-local read-only waits. A watch never owns or cancels the command.
use crate::{error, reply, runtime, shell};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, MutexGuard, OnceLock,
};
use std::time::{Duration, Instant};
use uuid::Uuid;

const REV: &str = "2026-07-28";
const CAP: &str = "io.modelcontextprotocol/tasks";
const TTL: u64 = 600_000;
const LIMIT: usize = 96;

pub fn enabled() -> bool {
    static YES: OnceLock<bool> = OnceLock::new();
    *YES.get_or_init(|| crate::compact_mode() && std::env::args_os().any(|v| v == "claude"))
}

pub fn modern(p: &Value) -> bool {
    p["_meta"]["io.modelcontextprotocol/protocolVersion"] == REV
}

pub fn supports(p: &Value) -> bool {
    modern(p)
        && p["_meta"]["io.modelcontextprotocol/clientCapabilities"]["extensions"][CAP].is_object()
}

pub fn complete(mut response: Value, modern: bool) -> Value {
    if modern && response.get("resultType").is_none() {
        response["resultType"] = json!("complete");
    }
    response
}

pub fn content(body: Value, failed: bool) -> Value {
    json!({"content":[{"type":"text","text":body.to_string()}],"isError":failed})
}

fn timestamp() -> String {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetSystemTime(value: *mut SYSTEMTIME);
    }
    let mut t = SYSTEMTIME::default();
    // SAFETY: GetSystemTime fills the writable SYSTEMTIME with current UTC.
    unsafe { GetSystemTime(&mut t) };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}

pub fn owner(meta: &Value) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let agent = meta["agentId"]
        .as_str()
        .or_else(|| meta["agent_id"].as_str())?;
    if agent.is_empty() || agent.len() > 128 {
        return None;
    }
    Some(Sha256::digest(json!([meta["sessionId"], meta["session_id"], agent]).to_string()).into())
}

struct Watch {
    owner: Option<[u8; 32]>,
    id: String,
    key: String,
    ended: Option<Instant>,
    created: String,
    updated: String,
    stop: Arc<AtomicBool>,
    native: bool,
    result: Option<(Value, bool)>,
    notified: bool,
    bell: Option<crate::bell::Bell>,
    hint: String,
}

impl Watch {
    fn active(&self) -> bool {
        self.result.is_none() && !self.stop.load(Ordering::Acquire)
    }

    fn wire(&self, creating: bool) -> Value {
        let mut r = json!({"taskId":self.id,"status":"working","statusMessage":self.hint,
            "createdAt":self.created,"lastUpdatedAt":self.updated,"ttlMs":if self.active(){2_400_000}else{TTL},"pollIntervalMs":500,
            "resultType":if creating {"task"} else {"complete"}});
        if self.stop.load(Ordering::Acquire) {
            r["status"] = json!("cancelled");
            r["statusMessage"] = json!("仅取消等待，原任务未被终止。");
        } else if let Some((body, failed)) = &self.result {
            r["status"] = json!("completed");
            r["statusMessage"] = json!(if *failed {
                "等待已结束，请先处理失败。"
            } else {
                "等待已结束，核对结果及未完成项。"
            });
            r["result"] = complete(content(body.clone(), *failed), true);
        }
        r
    }

    fn pending(&self, duplicate: bool) -> Value {
        json!({"background":true,"running":true,"verified":false,
            "wait_id":self.id,"duplicate":duplicate,"completion_hook":self.bell.is_some(),
            "wait_hint":self.hint,"retrieve":"wait op=job job_id=wait_id. Set wait_ms=120000 to join once after independent work. Do not resubmit."})
    }
}

static WATCHES: Mutex<Vec<Watch>> = Mutex::new(Vec::new());

fn retained(end: Option<Instant>, now: Instant) -> bool {
    end.is_none_or(|t| now.saturating_duration_since(t) < Duration::from_millis(TTL))
}

fn table() -> MutexGuard<'static, Vec<Watch>> {
    let mut rows = WATCHES.lock().unwrap_or_else(|e| e.into_inner());
    rows.retain(|w| retained(w.ended, Instant::now()));
    rows
}

pub fn control(id: &Value, method: &str, params: &Value) -> bool {
    if let Some(v) = params["_meta"]["io.modelcontextprotocol/protocolVersion"].as_str() {
        if v != REV {
            crate::send(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32022,
                "message":"Unsupported protocol version","data":{"requested":v,"supported":[REV,"2025-11-25"]}}}));
            return true;
        }
    }
    if method == "server/discover" {
        reply(
            id,
            json!({"resultType":"complete","supportedVersions":[REV,"2025-11-25","2025-06-18","2025-03-26","2024-11-05"],
            "_meta":{"io.modelcontextprotocol/serverInfo":{"name":"pwsh_pool","version":"13"}},
            "capabilities":{"tools":{"listChanged":false},"extensions":{(CAP):{}}},
            "instructions":"Define locked task criteria first. Use closeout.ready_parallel with run_batch task_id, revision, ids for disjoint checks and candidate packages. Never downgrade failed goals. Start long checks once. Pending waits run in background. Check verification.missing and verification.next before waiting. Only do independent required work that leaves test inputs unchanged. Otherwise await notification. Use task stage=finish to focus on remaining acceptance gaps. Process failures first, then collect only pending_job_ids. Never infer success from background acceptance."}),
        );
        return true;
    }
    if !matches!(method, "tasks/get" | "tasks/cancel" | "tasks/update") || !modern(params) {
        return false;
    }
    let mut rows = table();
    let Some(w) = rows
        .iter_mut()
        .find(|w| w.native && params["taskId"] == w.id)
    else {
        drop(rows);
        error(id, -32602, "Unknown or expired wait task");
        return true;
    };
    let out = match method {
        "tasks/get" => w.wire(false),
        "tasks/cancel" => {
            if w.active() {
                w.stop.store(true, Ordering::Release);
                w.ended = Some(Instant::now());
                w.updated = timestamp();
                shell::wake_waiters();
            }
            json!({"resultType":"complete"})
        }
        _ => {
            drop(rows);
            error(id, -32602, "This wait has no pending input");
            return true;
        }
    };
    drop(rows);
    reply(id, out);
    true
}

fn classify(tool: &str, body: &mut Value) -> bool {
    if body.get("error").is_some() || body["executed"] == false {
        return false;
    }
    match tool {
        "job" => body["running"] == true,
        "wait_for" => body["matched"] == false && body["timed_out"] == true,
        "collect_jobs" => {
            let Some(rows) = body["jobs"].as_array() else {
                return false;
            };
            let ids = |kind: &str| {
                rows.iter()
                    .filter(|r| r["status"] == kind)
                    .map(|r| r["job_id"].clone())
                    .collect::<Vec<_>>()
            };
            let pending = ids("running");
            let all = !pending.is_empty() && pending.len() == rows.len();
            let failed = ids("failed");
            let review = rows
                .iter()
                .filter(|r| matches!(r["status"].as_str(), Some("partial" | "unknown")))
                .map(|r| r["job_id"].clone())
                .collect::<Vec<_>>();
            let hint = if !failed.is_empty() {
                "先定位失败项，保留未完成任务。只补测受影响部分。"
            } else if !review.is_empty() {
                "先核对异常或截断的结果，不要视为通过。"
            } else if !pending.is_empty() {
                "处理已完成的结果，仅收取 pending_job_ids。"
            } else {
                "全部已返回，核对退出码和覆盖范围。"
            };
            body["failed_job_ids"] = json!(failed);
            body["review_job_ids"] = json!(review);
            body["pending_job_ids"] = json!(pending);
            body["wait_hint"] = json!(hint);
            all
        }
        _ => false,
    }
}

fn snapshot(tool: &str, a: &Value) -> (Value, bool, bool) {
    let mut req = a.clone();
    if let Some(o) = req.as_object_mut() {
        o.remove("auto_renew");
        o.remove("background");
    }
    req["wait_ms"] = json!(0);
    let (mut body, failed) = runtime::execute(tool, &req);
    let pending = classify(tool, &mut body);
    (body, failed, pending)
}

fn hint(tool: &str, b: &Value) -> String {
    if let Some(next) = b["verification"]["next"].as_str() {
        let missing = b["verification"]["missing"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .take(3)
            .collect::<Vec<_>>()
            .join(", ");
        if !missing.is_empty() {
            return format!(
                "已转后台。先核对未覆盖项 {missing}。不要改待测输入或启动互斥任务。{next}"
            );
        }
        return format!("已转后台。{next}");
    }
    match tool {
        "collect_jobs" => {
            let count = b["pending_job_ids"].as_array().map_or(0, Vec::len);
            let queued = b["jobs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|r| r["queued"] == true)
                .count();
            format!("{count} 项待完成，{queued} 项排队。只做必要的独立工作，否则等通知，不要重复启动。首项结束即返回。")
        }
        "job" if b["queued"] == true => {
            "任务在排队，勿抢占同一资源。有必要的独立工作才做，否则等通知。".into()
        }
        "wait_for" => "条件尚未满足。只处理必要且不依赖该结果的事项，否则等通知。".into(),
        _ => "等待已转后台。只做必要的独立工作，否则等通知，不要重复提交或短轮询。".into(),
    }
}

thread_local! {
    static CANCEL: std::cell::OnceCell<Arc<AtomicBool>> = const { std::cell::OnceCell::new() };
}

// Each background wait has a dedicated worker. Other callers retain their
// normal deadline and do not incur periodic wakeups.
pub fn interrupt() -> Option<bool> {
    CANCEL.with(|flag| flag.get().map(|v| v.load(Ordering::Acquire)))
}

fn work(tool: &str, a: &Value, stop: &Arc<AtomicBool>) -> (Value, bool) {
    if tool == "wait_for" {
        CANCEL.with(|flag| {
            let _ = flag.set(stop.clone());
        });
        return runtime::execute(tool, a);
    }
    let limit = Duration::from_millis(a["wait_ms"].as_u64().unwrap_or(10_000));
    let ids = if tool == "job" {
        vec![a["job_id"].as_str().unwrap()]
    } else {
        a["job_ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect()
    };
    let start = Instant::now();
    let renew = a["auto_renew"]
        .as_bool()
        .unwrap_or(limit >= Duration::from_secs(120));
    let ceiling = if renew {
        Duration::from_secs(1800)
    } else {
        limit
    };
    let mut renewals = 0;
    let mut body;
    let mut failed;
    let mut pending;
    loop {
        let left = ceiling.saturating_sub(start.elapsed());
        let slice = if renewals == 0 {
            limit
        } else {
            Duration::from_secs(120)
        };
        shell::wait_any(&ids, left.min(slice), stop);
        (body, failed, pending) = snapshot(tool, a);
        if !renew
            || !pending
            || failed
            || stop.load(Ordering::Acquire)
            || start.elapsed() >= ceiling
        {
            break;
        }
        renewals += 1;
    }
    body["renewals"] = json!(renewals);
    if tool == "collect_jobs" {
        body["elapsed_ms"] = json!(start.elapsed().as_millis());
    }
    if pending {
        body["wait_expired"] = json!(true);
        body["wait_hint"] = json!(format!(
            "等待窗口已结束，原任务继续。{} 仍需结果时只收取原任务。",
            hint(tool, &body)
        ));
    }
    (body, failed)
}

fn finish(id: &str, result: (Value, bool)) {
    if let Some(w) = table().iter_mut().find(|w| w.id == id && w.active()) {
        w.updated = timestamp();
        w.ended = Some(Instant::now());
        w.result = Some(result);
        if let Some(b) = &w.bell {
            b.ring();
        }
    }
}

fn rejected(msg: &str) -> Value {
    content(json!({"ok":false,"executed":false,"error":msg}), true)
}

pub fn submit(tool: &str, a: &Value, native: bool, owner: Option<[u8; 32]>) -> Value {
    if tool == "job" && a["action"] != "log" {
        if let Some(id) = a["job_id"].as_str().filter(|s| s.starts_with("wait-")) {
            // A worker with nothing else to do may join its original ticket once.
            // Never hold WATCHES while the completion callback needs it.
            let ms = a["wait_ms"].as_u64().unwrap_or_default().min(120_000);
            if ms > 0
                && table()
                    .iter()
                    .any(|w| !w.native && w.id == id && w.active())
            {
                if let Some(bell) = crate::bell::Bell::new(id, false) {
                    crate::bell::wait_any(&[&bell], ms as u32);
                }
            }
            let mut rows = table();
            let Some(w) = rows.iter_mut().find(|w| !w.native && w.id == id) else {
                drop(rows);
                return crate::receipts::recover(id).map(|r|content(r,false)).unwrap_or_else(||rejected("Unknown or expired wait_id. Check original job IDs before resubmitting."));
            };
            return if let Some((body, failed)) = &w.result {
                w.notified = true;
                if let Some(b) = &w.bell {
                    b.claim();
                }
                content(body.clone(), *failed)
            } else {
                content(w.pending(true), false)
            };
        }
    }
    let ms = a["wait_ms"]
        .as_u64()
        .unwrap_or(if tool == "job" { 0 } else { 10_000 });
    if a["action"] == "log"
        || ms > 600_000
        || (a.get("wait_ms").is_some() && !a["wait_ms"].is_u64())
    {
        let (body, failed) = runtime::execute(tool, a);
        return content(body, failed);
    }
    let (body, failed, pending) = snapshot(tool, a);
    if failed || !pending || ms == 0 {
        return content(body, failed);
    }
    let mut normalized = a.clone();
    if let Some(ids) = normalized["job_ids"].as_array_mut() {
        ids.sort_by(|x, y| x.as_str().cmp(&y.as_str()));
    }
    normalized["wait_ms"] = json!(ms);
    let key = json!([owner, native, tool, normalized]).to_string();
    let mut rows = table();
    if let Some(w) = rows.iter().find(|w| w.active() && w.key == key) {
        return if native {
            w.wire(true)
        } else {
            content(w.pending(true), false)
        };
    }
    if rows.len() >= LIMIT || rows.iter().filter(|w| w.active()).count() >= 32 {
        return rejected(
            "Wait table busy. Existing commands continue. Retrieve their status with wait_ms=0.",
        );
    }
    let id = format!("wait-{}", Uuid::new_v4().simple());
    let stop = Arc::new(AtomicBool::new(false));
    let created = timestamp();
    let watch = Watch {
        owner,
        id: id.clone(),
        key,
        ended: None,
        updated: created.clone(),
        created,
        native,
        stop: stop.clone(),
        bell: if native {
            None
        } else {
            crate::bell::Bell::new(&id, true)
        },
        result: None,
        notified: false,
        hint: hint(tool, &body),
    };
    let answer = if native {
        watch.wire(true)
    } else {
        content(watch.pending(false), false)
    };
    rows.push(watch);
    crate::receipts::save_wait(&id, a);
    let name = tool.to_owned();
    let args = a.clone();
    if std::thread::Builder::new()
        .name("wait-watch".into())
        .spawn(move || {
            let r = std::panic::catch_unwind(|| work(&name, &args, &stop))
                .unwrap_or_else(|_| (json!({"ok":false,"error":"Wait worker failed"}), true));
            finish(&id, r);
        })
        .is_err()
    {
        rows.pop();
        return rejected("Wait worker unavailable. Original jobs continue.");
    }
    answer
}

pub fn remind(body: &mut Value, owner: Option<[u8; 32]>) {
    // The caller limits unscoped retrieval to an explicit legacy stats request.
    if !body.is_object() {
        return;
    }
    let mut rows = table();
    let mut ready: Vec<_> = rows
        .iter_mut()
        .filter(|r| r.owner == owner && !r.native && !r.notified && r.result.is_some())
        .collect();
    ready.sort_by_key(|w| {
        let (b, failed) = w.result.as_ref().unwrap();
        !(*failed || b["exit_code"].as_i64().is_some_and(|c| c != 0))
    });
    let hints:Vec<_>=ready.into_iter().take(4).filter_map(|r|{
        r.notified=true;
        if r.bell.as_ref().is_some_and(|b|!b.claim()) {return None;}
        let (v,failed)=r.result.as_ref().unwrap();
        Some(json!({"wait_id":r.id,"needs_review":*failed || v["verified"]==false || v["timed_out"]==true || v["exit_code"].as_i64().is_some_and(|c| c!=0),
            "next":"wait op=job job_id=wait_id"}))
    }).collect();
    if !hints.is_empty() {
        body["wait_ready"] = json!(hints);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_begins_at_completion() {
        let now = Instant::now();
        let end = now + Duration::from_secs(1200);
        assert!(retained(None, end));
        assert!(retained(Some(end), end + Duration::from_secs(599)));
        assert!(!retained(Some(end), end + Duration::from_secs(600)));
    }

    #[test]
    fn extension_only_per_request() {
        let mut p = json!({"_meta":{"io.modelcontextprotocol/protocolVersion": REV}});
        assert!(!supports(&p));
        p["_meta"]["io.modelcontextprotocol/clientCapabilities"]["extensions"][CAP] = json!({});
        assert!(supports(&p));
        p["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("2025-11-25");
        assert!(!supports(&p));
    }

    #[test]
    fn first_failure_keeps_unfinished_jobs() {
        let mut body = json!({"ok":false,"verified":false,"jobs":[
            {"job_id":"a","status":"running"},{"job_id":"b","status":"failed"},
            {"job_id":"c","status":"partial"}]});
        assert!(!classify("collect_jobs", &mut body));
        assert_eq!(body["failed_job_ids"], json!(["b"]));
        assert_eq!(body["review_job_ids"], json!(["c"]));
        assert_eq!(body["pending_job_ids"], json!(["a"]));
        assert_eq!(body["verified"], false);
    }

    #[test]
    fn only_all_running_requires_watch() {
        let mut body = json!({"jobs":[{"status":"running","job_id":"a"}]});
        assert!(classify("collect_jobs", &mut body));
        body["jobs"][0]["status"] = json!("completed");
        assert!(!classify("collect_jobs", &mut body));
        assert!(!classify("wait_for", &mut json!({"matched":true})));
    }
}
