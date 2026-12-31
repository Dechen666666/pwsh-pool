//! Scheduling and evidence for a declared task. Commands only enter through run_batch.
use crate::ledger::{fingerprint, relative};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{LazyLock, Mutex},
};
type Res<T> = Result<T, String>;
fn rows(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}
fn labels<'a>(r: &'a Value, k: &str) -> impl Iterator<Item = &'a str> {
    rows(&r[k]).iter().filter_map(Value::as_str)
}
fn ready(r: &Value, all: &[Value]) -> bool {
    labels(r, "depends_on").all(|d| all.iter().any(|s| s["id"] == d && s["status"] == "passed"))
}

pub fn definition(r: &Value, n: &mut Value) -> Res<()> {
    for k in ["depends_on", "resources", "inputs"] {
        if let Some(v) = r.get(k) {
            let items = v
                .as_array()
                .filter(|list| list.len() <= 16)
                .ok_or("Invalid requirement list")?;
            let mut seen = HashSet::new();
            for s in items {
                let raw = s
                    .as_str()
                    .filter(|s| !s.is_empty() && s.trim() == *s && s.len() <= 256)
                    .ok_or("Invalid entry")?;
                if !seen.insert(raw.to_lowercase()) {
                    return Err("Duplicate entry".into());
                }
                if k == "inputs" {
                    relative(raw)?;
                }
            }
            n[k] = v.clone();
        }
    }
    for k in ["expect", "artifact"] {
        if let Some(v) = r.get(k) {
            let raw = v
                .as_str()
                .filter(|s| !s.trim().is_empty() && s.trim() == *s && s.len() <= 256)
                .ok_or("Invalid evidence criterion")?;
            if k == "artifact" {
                if rows(&n["inputs"]).is_empty() {
                    return Err("Prebuild requires source inputs".into());
                }
                artifact(raw)?;
            }
            n[k] = v.clone();
        }
    }
    Ok(())
}

fn artifact(path: &str) -> Res<()> {
    relative(path)?;
    if !matches!(
        path.rsplit('.').next(),
        Some("zip" | "exe" | "pck" | "apk" | "msi" | "aab" | "tar" | "gz" | "wasm")
    ) {
        return Err("Expected a package path".into());
    }
    Ok(())
}

pub fn validate(all: &[Value]) -> Res<()> {
    let mut done = HashSet::new();
    for _ in 0..all.len() {
        for r in all {
            if labels(r, "depends_on").all(|d| done.contains(d)) {
                done.insert(r["id"].as_str().ok_or("Requirement id")?);
            }
        }
    }
    if done.len() != all.len() {
        return Err("Missing dependency or cycle in acceptance criteria".into());
    }
    Ok(())
}

pub fn cascade(state: &mut Value, stale: &mut Vec<Value>) {
    let Some(all) = state.get_mut("requirements").and_then(Value::as_array_mut) else {
        return;
    };
    for _ in 0..all.len() {
        let affected: Vec<_> = all
            .iter()
            .enumerate()
            .filter(|(_, r)| (r["status"] == "passed" || r["lease"].is_string()) && !ready(r, all))
            .map(|(i, _)| i)
            .collect();
        if affected.is_empty() {
            break;
        }
        for i in affected {
            stale.push(all[i]["id"].clone());
            crate::acceptance::invalidate(&mut all[i]);
        }
    }
}

fn resources(r: &Value) -> HashSet<String> {
    labels(r, "resources")
        .chain(r["artifact"].as_str())
        .map(|s| s.replace('\\', "/").to_lowercase())
        .collect()
}
fn locate<'a>(all: &'a [Value], id: &Value) -> Res<&'a Value> {
    all.iter()
        .find(|r| r["id"] == *id)
        .ok_or_else(|| "Unknown requirement id".into())
}

pub fn begin(root: &Path, state: &mut Value, a: &Value) -> Res<()> {
    let ids = rows(&a["ids"]);
    if !(1..=4).contains(&ids.len()) {
        return Err("Expected one to four independent IDs".into());
    }
    let all = state["requirements"]
        .as_array_mut()
        .ok_or("Define requirements first")?;
    if all.iter().filter(|r| r["lease"].is_string()).count() + ids.len() > 4 {
        return Err("Finish outstanding claims before launching more than four tasks".into());
    }
    let mut busy: HashSet<_> = all
        .iter()
        .filter(|r| r["lease"].is_string())
        .flat_map(resources)
        .collect();
    for id in ids {
        let r = locate(all, id)?;
        if !ready(r, all)
            || r["lease"].is_string()
            || !matches!(r["status"].as_str(), Some("unverified" | "implemented"))
        {
            return Err("Dependency pending, already claimed, passed or blocked. Reassess failures before invalidating.".into());
        }
        for resource in resources(r) {
            if !busy.insert(resource) {
                return Err("Conflicting resources or output".into());
            }
        }
        let mut bound = json!({});
        for path in labels(r, "inputs") {
            bound[path] = json!(fingerprint(root, path)?);
        }
        let r = all.iter_mut().find(|r| r["id"] == *id).unwrap();
        if let Some(path) = r["artifact"].as_str() {
            let prior = if root
                .join(path)
                .try_exists()
                .map_err(|_| "Artifact inaccessible")?
            {
                Some(fingerprint(root, path)?)
            } else {
                None
            };
            r["previous"] = json!(prior);
        }
        r["bindings"] = bound;
        r["lease"] = json!(uuid::Uuid::new_v4().simple().to_string());
    }
    Ok(())
}

enum Evidence {
    Job(String),
    Complete(bool),
}
static PROOFS: LazyLock<Mutex<HashMap<String, Evidence>>> = LazyLock::new(Default::default);
fn matches(r: &Value, expect: &Value) -> bool {
    crate::guard::successful(r)
        && r["recovered"] != true
        && expect.as_str().is_none_or(|wanted| {
            r["stdout"]
                .as_str()
                .is_some_and(|out| out.lines().any(|s| s.trim() == wanted))
        })
}

pub fn link(ticket: &Value, result: &mut Value) {
    let Some(key) = ticket["lease"].as_str() else {
        return;
    };
    let jobs = result["job_id"]
        .as_str()
        .filter(|_| result["running"] == true);
    let evidence = if let Some(id) = jobs {
        Evidence::Job(id.into())
    } else {
        Evidence::Complete(matches(result, &ticket["expect"]))
    };
    let mut proofs = PROOFS.lock().unwrap_or_else(|e| e.into_inner());
    if proofs.len() >= 1024 {
        result["binding_error"] = json!("Proof table full. Verify effects.");
        return;
    }
    proofs.insert(key.into(), evidence);
    result["requirement_id"] = ticket["id"].clone();
}

fn proven(r: &Value) -> bool {
    let Some(key) = r["lease"].as_str() else {
        return false;
    };
    let proofs = PROOFS.lock().unwrap_or_else(|e| e.into_inner());
    match proofs.get(key) {
        Some(Evidence::Complete(ok)) => *ok,
        Some(Evidence::Job(id)) => crate::call("job", &json!({"job_id":id,"wait_ms":0}))
            .is_ok_and(|b| matches(&b, &r["expect"])),
        None => false,
    }
}

pub fn record(root: &Path, state: &Value, a: &Value, bound: &mut Value) -> Res<()> {
    let all = rows(&state["requirements"]);
    let r = locate(all, &a["id"])?;
    if a["status"] != "passed" {
        return Ok(());
    }
    if matches!(r["status"].as_str(), Some("failed" | "blocked")) {
        return Err("Review the failed goal, invalidate that ID and obtain fresh evidence. Do not reinterpret a failure as a pass.".into());
    }
    if !ready(r, all) {
        return Err("Required dependency not yet passed".into());
    }
    if (r["lease"].is_string()
        || r["expect"].is_string()
        || r["artifact"].is_string()
        || !rows(&r["inputs"]).is_empty())
        && !proven(r)
    {
        return Err("Missing clean result for the locked run or expected exact output line. Inspect original job and inputs.".into());
    }
    if let Some(original) = r["bindings"].as_object().filter(|_| r["lease"].is_string()) {
        for (p, h) in original {
            if fingerprint(root, p)? != h.as_str().unwrap_or_default() {
                return Err("Inputs changed during run".into());
            }
            bound[p] = h.clone();
        }
    }
    if let Some(path) = r["artifact"].as_str() {
        let current = fingerprint(root, path)?;
        if r["previous"] == current
            || std::fs::metadata(root.join(path))
                .map_err(|_| "Missing artifact")?
                .len()
                == 0
        {
            return Err("Missing, empty or unchanged candidate package".into());
        }
        bound[path] = json!(current);
    }
    Ok(())
}

pub fn report(state: &Value, out: &mut Value, action: &str) {
    let all = rows(&state["requirements"]);
    if all.is_empty() {
        return;
    }
    let mut running = vec![];
    let mut busy = HashSet::new();
    let mut results = vec![];
    let mut done = vec![];
    let mut failed = vec![];
    let mut waiting = vec![];
    let mut next = vec![];
    let mut packages = vec![];
    for r in all {
        if r["lease"].is_string() {
            running.push(r["id"].clone());
            if action == "get" && proven(r) {
                results.push(r["id"].clone());
            }
            busy.extend(resources(r));
        }
        if r["status"] == "passed" {
            done.push(r["id"].clone());
            if r["artifact"].is_string() {
                packages.push(r["artifact"].clone())
            }
        } else if r["status"] == "failed" || r["status"] == "blocked" {
            failed.push(r["id"].clone());
        }
    }
    for r in all {
        if r["lease"].is_string()
            || !matches!(r["status"].as_str(), Some("unverified" | "implemented"))
        {
            continue;
        }
        let rs = resources(r);
        if !ready(r, all) || !rs.is_disjoint(&busy) || next.len() + running.len() >= 4 {
            waiting.push(r["id"].clone());
        } else {
            busy.extend(rs);
            next.push(r["id"].clone());
        }
    }
    out["closeout"] = json!({"locked":true,"accepted":done,"failed_or_blocked":failed,"claimed":running,"clean_results_to_review":results,"ready_parallel":next,"deferred":waiting,"candidate_packages":packages,
        "criteria_met":out["ready"],"next":if out["ready"]==true{"核对必验、候选包版本与授权后收尾。"}else if !failed.is_empty(){"优先诊断失败。不能降低原验收标准或将候选包标为终验通过。"}else if !next.is_empty(){"按资源和依赖选择必要的独立项。预打包仅生成候选。"}else{"收取原任务，不重复运行。"}});
    if action == "begin" {
        out["tickets"] = Value::Array(
            all.iter()
                .filter(|r| r["lease"].is_string())
                .map(|r| json!({"id":r["id"],"lease":r["lease"],"expect":r["expect"]}))
                .collect(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn graph_cycle_conflict_and_invalidation() {
        let all = json!([{"id":"a","depends_on":["b"]},{"id":"b","depends_on":["a"]}]);
        assert!(validate(rows(&all)).is_err());
        let mut state = json!({"requirements":[
            {"id":"a","status":"unverified","resources":["GPU"]},
            {"id":"b","status":"unverified","resources":["gpu"]},
            {"id":"ship","depends_on":["a"],"status":"passed"}]});
        let mut stale = vec![];
        cascade(&mut state, &mut stale);
        assert_eq!(stale, vec![json!("ship")]);
        let mut out = json!({});
        report(&state, &mut out, "get");
        assert_eq!(out["closeout"]["ready_parallel"], json!(["a"]));
        assert!(begin(Path::new("."), &mut state, &json!({"ids":["a","b"]})).is_err());
    }

    #[test]
    fn clean_exit_does_not_satisfy_missing_goal() {
        let mut result = json!({"exit_code":0,"stdout":"home\nescaped\n","stderr":""});
        assert!(!matches(&result, &json!("captured")));
        result["stdout"] = json!("captured\nhome\n");
        assert!(matches(&result, &json!("captured")));
        result["truncated"] = json!(true);
        assert!(!matches(&result, &json!("captured")));
    }
}
