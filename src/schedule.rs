//! Dependency scheduling layered on the native planner's input and ownership checks.
use crate::transaction::fold;
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use unicode_normalization::UnicodeNormalization;

const EXTRA: [&str; 3] = ["depends_on", "interfaces", "status"];

pub fn run(a: &Value) -> Result<Value, String> {
    let rows = a["tasks"].as_array().ok_or("tasks required")?;
    if !rows
        .iter()
        .any(|t| EXTRA.iter().any(|k| t.get(*k).is_some()))
    {
        return crate::runtime::base("plan_tasks", a);
    }
    if !(1..=128).contains(&rows.len()) {
        return Err("Expected 1 to 128 tasks".into());
    }
    let mut plain = a.clone();
    for row in plain["tasks"].as_array_mut().unwrap() {
        let obj = row.as_object_mut().ok_or("Expected a task object")?;
        for key in EXTRA {
            obj.remove(key);
        }
    }
    let mut body = crate::runtime::base("plan_tasks", &plain)?;
    if body["ok"] == true {
        let tasks = parse(rows)?;
        let plan = schedule(
            &tasks,
            a["workers"].as_u64().ok_or("workers required")? as usize,
        )?;
        body.as_object_mut()
            .unwrap()
            .extend(plan.as_object().unwrap().clone());
    }
    Ok(body)
}

struct Task<'a> {
    id: &'a str,
    status: &'a str,
    weight: u64,
    deps: Vec<usize>,
    interfaces: Vec<&'a str>,
    files: &'a [Value],
    outputs: &'a [Value],
}

fn name(v: &Value) -> Result<&str, String> {
    v.as_str()
        .filter(|s| {
            !s.trim().is_empty() && s.chars().count() <= 1024 && !s.chars().any(|c| c < ' ')
        })
        .ok_or_else(|| "Expected a nonempty name".into())
}

fn list<'a>(row: &'a Value, key: &str) -> Result<&'a [Value], String> {
    match row.get(key) {
        None => Ok(&[]),
        Some(Value::Array(items)) if items.len() <= 256 => Ok(items),
        _ => Err(format!("Invalid {key}")),
    }
}

fn names<'a>(row: &'a Value, key: &str) -> Result<Vec<&'a str>, String> {
    let mut seen = HashSet::new();
    let mut unique = Vec::new();
    for entry in list(row, key)? {
        let id = name(entry)?;
        if seen.insert(id) {
            unique.push(id);
        }
    }
    Ok(unique)
}

fn file_path(v: &Value) -> &Value {
    v.get("path").unwrap_or(v)
}

// Recheck slice and output collisions after NFC normalization merges native path keys.
fn parse(rows: &[Value]) -> Result<Vec<Task<'_>>, String> {
    let mut ids = HashMap::new();
    for (i, row) in rows.iter().enumerate() {
        if ids.insert(name(&row["id"])?, i).is_some() {
            return Err("Duplicate task ID".into());
        }
    }
    let mut tasks = Vec::new();
    let mut sources = HashMap::new();
    let mut products = HashSet::new();
    for row in rows {
        let weight = match row.get("weight") {
            None => 1,
            Some(v) => v
                .as_u64()
                .filter(|n| (1..=1_000_000).contains(n))
                .ok_or("Invalid weight")?,
        };
        let status = match row.get("status") {
            None => "pending",
            Some(v) => name(v)?,
        };
        if !matches!(
            status,
            "pending" | "running" | "done" | "blocked" | "failed"
        ) {
            return Err("Invalid task status".into());
        }
        let mut deps = Vec::new();
        for id in names(row, "depends_on")? {
            deps.push(
                *ids.get(id)
                    .ok_or_else(|| format!("Unknown prerequisite: {id}"))?,
            );
        }
        let files = list(row, "files")?;
        let outputs = list(row, "outputs")?;
        for v in files {
            let key = path_key(name(file_path(v))?);
            let slice = (v["start"].as_u64().unwrap_or(1), v["end"].as_u64());
            if sources.insert(key, slice).is_some_and(|prev| prev != slice) {
                return Err("Provide one shared slice per path".into());
            }
        }
        for v in outputs {
            products.insert(path_key(name(v)?));
        }
        tasks.push(Task {
            id: name(&row["id"])?,
            status,
            weight,
            deps,
            interfaces: names(row, "interfaces")?,
            files,
            outputs,
        });
    }
    if products.iter().any(|path| sources.contains_key(path)) {
        return Err("Output would replace a source".into());
    }
    Ok(tasks)
}

struct Dependencies<'a> {
    order: Vec<usize>,
    unmet: BTreeMap<&'a str, Vec<&'a str>>,
    blockers: BTreeMap<&'a str, BTreeSet<&'a str>>,
    score: Vec<u64>,
    critical: Vec<&'a str>,
}

fn dependencies<'a>(tasks: &[Task<'a>]) -> Result<Dependencies<'a>, String> {
    let mut children = vec![Vec::new(); tasks.len()];
    let mut degree = Vec::new();
    let mut order = Vec::new();
    for (i, task) in tasks.iter().enumerate() {
        degree.push(task.deps.len());
        for &dep in &task.deps {
            children[dep].push(i);
        }
        if task.deps.is_empty() {
            order.push(i);
        }
    }
    let mut cursor = 0;
    while cursor < order.len() {
        for &child in &children[order[cursor]] {
            degree[child] -= 1;
            if degree[child] == 0 {
                order.push(child);
            }
        }
        cursor += 1;
    }
    if order.len() != tasks.len() {
        return Err("Dependency cycle".into());
    }

    let mut unmet = BTreeMap::new();
    let mut blockers = BTreeMap::<_, BTreeSet<_>>::new();
    for &i in &order {
        let t = &tasks[i];
        let missing: Vec<_> = t
            .deps
            .iter()
            .map(|&d| &tasks[d])
            .filter(|d| d.status != "done")
            .map(|d| d.id)
            .collect();
        let mut causes = BTreeSet::new();
        if !missing.is_empty() {
            if matches!(t.status, "running" | "done") {
                return Err(format!(
                    "Unfinished prerequisite for active or completed task {}",
                    t.id
                ));
            }
            for &id in &missing {
                if let Some(origins) = blockers.get(id) {
                    causes.extend(origins.iter().copied());
                }
            }
            unmet.insert(t.id, missing);
        }
        if matches!(t.status, "failed" | "blocked") {
            causes.insert(t.id);
        }
        if !causes.is_empty() {
            blockers.insert(t.id, causes);
        }
    }

    // Strictly positive weights let zero stand for completed or blocked branches.
    let mut score = vec![0; tasks.len()];
    let mut next = vec![None; tasks.len()];
    for &i in order.iter().rev() {
        let t = &tasks[i];
        if t.status == "done" || blockers.contains_key(t.id) {
            continue;
        }
        next[i] = children[i]
            .iter()
            .copied()
            .filter(|&c| score[c] > 0)
            .min_by_key(|&c| Reverse(score[c]));
        score[i] = t.weight + next[i].map_or(0, |c| score[c]);
    }
    let start = order
        .iter()
        .copied()
        .filter(|&i| score[i] > 0)
        .min_by_key(|&i| Reverse(score[i]));
    let critical = std::iter::successors(start, |&i| next[i])
        .map(|i| tasks[i].id)
        .collect();
    Ok(Dependencies {
        order,
        unmet,
        blockers,
        score,
        critical,
    })
}

fn path_key(path: &str) -> String {
    fold(&path.replace('\\', "/").nfc().collect::<String>())
}

struct Ownership<'a> {
    groups: Vec<Vec<usize>>,
    collisions: BTreeMap<String, Vec<&'a str>>,
    checks: Vec<Value>,
}

fn ownership<'a>(tasks: &[Task<'a>], order: &[usize]) -> Ownership<'a> {
    let mut owners = BTreeMap::<String, Vec<usize>>::new();
    let mut interfaces = HashMap::<_, Vec<_>>::new();
    let mut names = Vec::new();
    for &i in order {
        let t = &tasks[i];
        for file in t.files.iter().chain(t.outputs) {
            let ids = owners
                .entry(path_key(file_path(file).as_str().unwrap()))
                .or_default();
            if ids.last() != Some(&i) {
                ids.push(i);
            }
        }
        for &key in &t.interfaces {
            let ids = interfaces.entry(key).or_default();
            if ids.is_empty() {
                names.push(key);
            }
            ids.push(t.id);
        }
    }
    let checks = names
        .into_iter()
        .filter(|key| interfaces[*key].len() > 1)
        .map(|key| json!({"interface":key,"ids":interfaces[key]}))
        .collect();

    // A writer of a directory owns its descendants. Merge the entire component
    // each time two labels meet; the extended scheduler accepts at most 128 tasks.
    let mut labels: Vec<_> = (0..tasks.len()).collect();
    let mut collisions = BTreeMap::new();
    for (path, writers) in &owners {
        let mut related = writers.clone();
        for (i, _) in path.match_indices('/') {
            if let Some(parents) = owners.get(&path[..i]) {
                related.extend_from_slice(parents);
            }
        }
        let mut seen = HashSet::new();
        related.retain(|i| seen.insert(*i));
        if related.len() > 1 {
            let keep = labels[related[0]];
            for &i in &related[1..] {
                let old = labels[i];
                if old != keep {
                    for label in &mut labels {
                        if *label == old {
                            *label = keep;
                        }
                    }
                }
            }
            collisions.insert(path.clone(), related.iter().map(|&i| tasks[i].id).collect());
        }
    }
    let mut groups = Vec::<Vec<usize>>::new();
    let mut index = HashMap::new();
    for &i in order {
        let n = *index.entry(labels[i]).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[n].push(i);
    }
    Ownership {
        groups,
        collisions,
        checks,
    }
}

#[derive(Default)]
struct Lane {
    ids: Vec<usize>,
    running: Option<usize>,
    ready: Option<usize>,
    weight: u64,
}

impl Lane {
    fn occupied(&self) -> bool {
        self.running.is_some() || self.ready.is_some()
    }

    fn render(&self, worker: usize, tasks: &[Task<'_>]) -> Value {
        let mut seen = HashSet::new();
        let mut files = Vec::new();
        let mut outputs = Vec::new();
        let mut ids = Vec::new();
        for &i in &self.ids {
            let t = &tasks[i];
            ids.push(t.id);
            for f in t.files {
                let p = file_path(f).as_str().unwrap().replace('\\', "/");
                if seen.insert(path_key(&p)) {
                    let mut desc = if f.is_string() { json!({}) } else { f.clone() };
                    desc["path"] = json!(p);
                    files.push(desc);
                }
            }
            for output in t.outputs {
                let p = output.as_str().unwrap().replace('\\', "/");
                if seen.insert(path_key(&p)) {
                    outputs.push(p);
                }
            }
        }
        let snapshots: Vec<_> = files.chunks(5).collect();
        let running: Vec<_> = self.running.iter().map(|&i| tasks[i].id).collect();
        let ready: Vec<_> = self.ready.iter().map(|&i| tasks[i].id).collect();
        json!({"worker":worker, "ids":ids, "weight":self.weight, "running":running,
               "ready":ready, "outputs":outputs, "snapshots":snapshots})
    }
}

fn schedule(tasks: &[Task<'_>], workers: usize) -> Result<Value, String> {
    let d = dependencies(tasks)?;
    let owned = ownership(tasks, &d.order);
    let mut rank = vec![0; tasks.len()];
    let mut running = Vec::new();
    let mut eligible = Vec::new();
    for (rank_index, &i) in d.order.iter().enumerate() {
        rank[i] = rank_index;
        let t = &tasks[i];
        if t.status == "running" {
            running.push(t.id);
        } else if t.status == "pending" && !d.unmet.contains_key(t.id) {
            eligible.push(i);
        }
    }
    if running.len() > workers {
        return Err("Running tasks exceed worker capacity".into());
    }
    eligible.sort_by_key(|&i| Reverse(d.score[i]));
    let mut groups = Vec::new();
    for group in owned.groups {
        let busy: Vec<_> = group
            .iter()
            .copied()
            .filter(|&i| tasks[i].status == "running")
            .collect();
        if busy.len() > 1 {
            return Err("Conflicting running owners".into());
        }
        let head = eligible.iter().copied().find(|i| group.contains(i));
        let weight = group
            .iter()
            .filter(|&&i| d.score[i] > 0)
            .map(|&i| tasks[i].weight)
            .sum::<u64>();
        groups.push((group, busy.first().copied(), head, weight));
    }
    groups.sort_by_key(|&(_, busy, head, weight)| {
        (
            busy.is_none(),
            head.is_none(),
            Reverse(head.map_or(0, |i| d.score[i])),
            Reverse(weight),
        )
    });
    let mut lanes: Vec<_> = (0..workers.min(groups.len()))
        .map(|_| Lane::default())
        .collect();
    for (group, busy, head, weight) in groups {
        let lane = lanes
            .iter_mut()
            .min_by_key(|l| {
                (
                    (busy.is_some() || head.is_some()) && l.occupied(),
                    l.weight,
                    l.ids.len(),
                )
            })
            .ok_or("No workers available")?;
        if !lane.occupied() {
            lane.running = busy;
            if busy.is_none() {
                lane.ready = head;
            }
        }
        lane.ids.extend(group);
        lane.weight += weight;
    }
    let picked: HashSet<_> = lanes.iter().filter_map(|l| l.ready).collect();
    let ready: Vec<_> = eligible
        .iter()
        .filter(|i| picked.contains(*i))
        .map(|&i| tasks[i].id)
        .collect();
    let waiting: Vec<_> = d
        .order
        .iter()
        .copied()
        .filter(|i| tasks[*i].status == "pending" && !picked.contains(i))
        .map(|i| tasks[i].id)
        .collect();
    let lanes: Vec<_> = lanes
        .iter_mut()
        .enumerate()
        .map(|(i, lane)| {
            lane.ids.sort_by_key(|&k| rank[k]);
            lane.render(i + 1, tasks)
        })
        .collect();
    Ok(json!({
        "lanes":lanes, "ready":ready, "running":running, "waiting":waiting,
        "waiting_on":d.unmet, "blockers":d.blockers, "critical_path":d.critical,
        "critical_weight":d.score.iter().max().copied().unwrap_or(0),
        "ownership_collisions":owned.collisions, "interface_checks":owned.checks
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(tasks: Value, workers: usize) -> Result<Value, String> {
        let cwd = std::env::current_dir().unwrap();
        run(&json!({"cwd":cwd, "workers":workers, "tasks":tasks}))
    }

    #[test]
    fn native_and_diamond() {
        assert!(check(json!([{"id":"x"}]), 1)
            .unwrap()
            .get("ready")
            .is_none());
        let mut rows = json!([
            {"id":"base"}, {"id":"a","weight":7,"depends_on":["base","base"]},
            {"id":"b","weight":4,"depends_on":["base"]}, {"id":"end","depends_on":["a","b"]}
        ]);
        let r = check(rows.clone(), 2).unwrap();
        assert_eq!(r["critical_path"], json!(["base", "a", "end"]));
        assert_eq!(r["critical_weight"], 9);
        assert_eq!(r["ready"], json!(["base"]));
        rows[0]["status"] = json!("done");
        assert_eq!(check(rows.clone(), 2).unwrap()["ready"], json!(["a", "b"]));
        rows[1]["status"] = json!("running");
        assert_eq!(check(rows, 2).unwrap()["ready"], json!(["b"]));
    }

    #[test]
    fn transitive_ownership_and_interfaces() {
        let mut rows = json!([
            {"id":"a","files":[{"path":"src/é.rs","start":2}],"interfaces":["save"]},
            {"id":"b","files":[{"path":"SRC\\e\u{0301}.rs","start":2}],"outputs":["out"]},
            {"id":"c","outputs":["out/log"]}, {"id":"d","interfaces":["save"]}
        ]);
        let r = check(rows.clone(), 4).unwrap();
        assert_eq!(r["lanes"][0]["ids"], json!(["a", "b", "c"]));
        assert_eq!(
            r["lanes"][0]["snapshots"],
            json!([[{"path":"src/é.rs","start":2}]])
        );
        assert_eq!(r["ready"], json!(["a", "d"]));
        assert_eq!(r["interface_checks"][0]["ids"], json!(["a", "d"]));
        rows[0]["status"] = json!("running");
        rows[2]["status"] = json!("running");
        assert!(check(rows, 2).is_err());
    }

    #[test]
    fn normalized_aliases_require_one_shared_slice() {
        let mut rows = json!([
            {"id":"a","files":["src/é.rs"],"status":"pending"},
            {"id":"b","files":[{"path":"SRC\\e\u{0301}.rs","start":1}]}
        ]);
        let r = check(rows.clone(), 2).unwrap();
        assert_eq!(r["lanes"][0]["snapshots"], json!([[{"path":"src/é.rs"}]]));
        for field in ["start", "end"] {
            let mut conflict = rows.clone();
            conflict[1]["files"][0][field] = json!(3);
            assert_eq!(
                check(conflict, 2).unwrap_err(),
                "Provide one shared slice per path"
            );
        }
        rows[1]["files"] = json!([]);
        rows[1]["outputs"] = json!(["src/e\u{0301}.rs"]);
        assert_eq!(check(rows, 2).unwrap_err(), "Output would replace a source");
    }

    #[test]
    fn failures_and_rejections() {
        let rows = json!([
            {"id":"a","status":"failed"}, {"id":"b","depends_on":["a"]},
            {"id":"c","depends_on":["b"]}, {"id":"free"}, {"id":"busy","status":"running"}
        ]);
        let r = check(rows.clone(), 2).unwrap();
        assert_eq!(r["blockers"]["c"], json!(["a"]));
        assert_eq!(r["ready"], json!(["free"]));
        assert_eq!(check(rows, 1).unwrap()["ready"], json!([]));
        for invalid in [
            json!([{"id":"a","depends_on":["a"]}]),
            json!([{"id":"a","depends_on":["unknown"]}]),
            json!([{"id":"a","status":"running","depends_on":["b"]},{"id":"b"}]),
            json!([{"id":"a","status":"running"},{"id":"b","status":"running"}]),
            json!([{"id":"a","status":"pending","files":["../private"]}]),
            json!([{"id":"a","interfaces":[],"weight":0}]),
        ] {
            assert!(check(invalid, 1).is_err());
        }
    }
}
