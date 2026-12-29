//! Planning is pure. No lookups, execution, or implicit permission to spawn.
use crate::transaction::fold;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

pub fn schema() -> Value {
    json!({
        "name":"plan_tasks",
        "description":"Plan authorized parallel writes in one Windows worktree. Coalesce tasks with shared file or output paths. Returns weighted lanes with snapshot batches. Does not spawn agents or access files. Supply canonical relative names and optional per-slice chars upper bounds.",
        "annotations":{"readOnlyHint":true,"openWorldHint":false,"destructiveHint":false},
        "inputSchema":{"type":"object","additionalProperties":false,"required":["cwd","tasks","workers"],"properties":{
            "cwd":{"type":"string"},"workers":{"type":"integer","minimum":1,"maximum":10},
            "tasks":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["id"],"properties":{
                "id":{"type":"string","minLength":1,"maxLength":128},
                "weight":{"type":"integer","minimum":1,"maximum":1000000},
                "outputs":{"type":"array","items":{"type":"string"}},
                "files":{"type":"array","items":{"anyOf":[{"type":"string"},{"type":"object","additionalProperties":false,"required":["path"],"properties":{
                    "path":{"type":"string"},"start":{"type":"integer","minimum":1},"end":{"type":"integer","minimum":1},"chars":{"type":"integer","minimum":0,"maximum":48000}
                }}]}}
            }}}
        }}
    })
}
fn canonical(raw: &str) -> Result<String, String> {
    let path = raw.replace('\\', "/");
    if path.len() > 2048
        || path.chars().any(|c| c < ' ' || "<>:\"|?*".contains(c))
        || path
            .split('/')
            .any(|p| p.is_empty() || p.ends_with([' ', '.']))
    {
        return Err("Use canonical, relative file paths".into());
    }
    Ok(path)
}
fn root(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
        parent[i] = parent[parent[i]];
        i = parent[i];
    }
    i
}
struct Entry {
    owner: usize,
    desc: Value,
    size: Option<u64>,
}
#[derive(Default)]
struct Group {
    ids: Vec<String>,
    weight: u64,
}
#[derive(Default)]
struct Lane {
    group: Group,
    files: Vec<(u64, Value)>,
    outputs: Vec<Value>,
}
impl Lane {
    fn render(mut self, index: usize) -> Value {
        self.files.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
        let mut batches: Vec<(u64, Vec<Value>)> = Vec::new();
        for (n, v) in self.files {
            if let Some((total, items)) = batches
                .iter_mut()
                .find(|(total, items)| items.len() < 24 && *total + n <= 48000)
            {
                *total += n;
                items.push(v);
            } else {
                batches.push((n, vec![v]));
            }
        }
        let snapshots: Vec<_> = batches.into_iter().map(|(_, items)| items).collect();
        json!({"worker":index+1,"ids":self.group.ids,"weight":self.group.weight,"outputs":self.outputs,"snapshots":snapshots})
    }
}
pub fn plan(input: &Value) -> Result<Value, String> {
    let tasks = input["tasks"].as_array().ok_or("tasks required")?;
    let workers = input["workers"].as_u64().ok_or("workers required")? as usize;
    if !Path::new(input["cwd"].as_str().ok_or("cwd required")?).is_absolute()
        || !(1..=10).contains(&workers)
        || !(1..=512).contains(&tasks.len())
    {
        return Err("Expected absolute cwd, 1..10 workers and 1..512 tasks".into());
    }
    let mut parent: Vec<usize> = (0..tasks.len()).collect();
    let mut ids = HashSet::new();
    let mut entries: Vec<Entry> = Vec::new();
    let mut known: HashMap<String, usize> = HashMap::new();
    let mut count = 0;
    for (i, t) in tasks.iter().enumerate() {
        let id = t["id"].as_str().ok_or("Missing id")?;
        if id.trim().is_empty() || !ids.insert(id) {
            return Err("Invalid or duplicate id".into());
        }
        for field in ["files", "outputs"] {
            for v in t[field].as_array().into_iter().flatten() {
                count += 1;
                if count > 2048 {
                    return Err("Too many paths".into());
                }
                let path = canonical(
                    v.as_str()
                        .or_else(|| v["path"].as_str())
                        .ok_or("Missing path")?,
                )?;
                let key = fold(&path);
                let (desc, size) = if field == "files" {
                    let mut desc = json!({"path":path});
                    let start = v["start"].as_u64().unwrap_or(1);
                    if start != 1 {
                        desc["start"] = json!(start);
                    }
                    if let Some(end) = v["end"].as_u64() {
                        if end < start {
                            return Err("Reversed range".into());
                        }
                        desc["end"] = json!(end);
                    }
                    (desc, Some(v["chars"].as_u64().unwrap_or(48000)))
                } else {
                    (json!(path), None)
                };
                if let Some(&j) = known.get(&key) {
                    let previous = &mut entries[j];
                    if previous.size.is_some() != size.is_some() {
                        return Err("Output would replace a source".into());
                    }
                    if previous.desc["start"] != desc["start"]
                        || previous.desc["end"] != desc["end"]
                    {
                        return Err("Provide one shared slice per path".into());
                    }
                    previous.size = previous.size.max(size);
                    let a = root(&mut parent, i);
                    parent[a] = root(&mut parent, previous.owner);
                } else {
                    known.insert(key, entries.len());
                    entries.push(Entry {
                        owner: i,
                        desc,
                        size,
                    });
                }
            }
        }
    }
    let mut groups = HashMap::<usize, Group>::new();
    let mut order = Vec::new();
    for (i, t) in tasks.iter().enumerate() {
        let k = root(&mut parent, i);
        let group = groups.entry(k).or_insert_with(|| {
            order.push(k);
            Group::default()
        });
        group.ids.push(t["id"].as_str().unwrap().to_owned());
        group.weight += t["weight"].as_u64().unwrap_or(1);
    }
    order.sort_by_key(|k| std::cmp::Reverse(groups[k].weight));
    let mut lanes: Vec<_> = (0..workers.min(order.len()))
        .map(|_| Lane::default())
        .collect();
    let mut assigned = vec![0; tasks.len()];
    for k in order {
        let (n, lane) = lanes
            .iter_mut()
            .enumerate()
            .min_by_key(|(_, l)| l.group.weight)
            .unwrap();
        assigned[k] = n;
        let mut group = groups.remove(&k).unwrap();
        lane.group.weight += group.weight;
        lane.group.ids.append(&mut group.ids);
    }
    for entry in entries {
        let lane = &mut lanes[assigned[root(&mut parent, entry.owner)]];
        if let Some(n) = entry.size {
            lane.files.push((n, entry.desc));
        } else {
            lane.outputs.push(entry.desc);
        }
    }
    let result: Vec<_> = lanes
        .into_iter()
        .enumerate()
        .map(|(i, l)| l.render(i))
        .collect();
    Ok(
        json!({"cwd":input["cwd"],"lanes":result,"ok":true,"exit_code":0,"stderr":"","truncated":false}),
    )
}
