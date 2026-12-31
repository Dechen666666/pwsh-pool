//! Requirements are cumulative. Only an explicit pass with evidence counts.
use serde_json::{json, Value};
use std::collections::HashSet;

const STATUSES: [&str; 5] = ["unverified", "implemented", "passed", "failed", "blocked"];

fn text(value: &Value, limit: usize) -> Result<&str, String> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.chars().count() <= limit)
        .map(str::trim)
        .ok_or_else(|| format!("Expected nonempty text up to {limit} characters"))
}

fn proof(value: &Value) -> Result<&str, String> {
    let evidence = text(value, 512)?;
    if matches!(
        evidence.to_lowercase().as_str(),
        "-" | "..."
            | "none"
            | "n/a"
            | "todo"
            | "tbd"
            | "passed"
            | "ok"
            | "unverified"
            | "blocked"
            | "failed"
            | "skipped"
            | "implemented"
            | "通过"
            | "已实现"
            | "未验证"
            | "未执行"
            | "跳过"
            | "无"
    ) {
        return Err("Provide verification evidence beyond a status label".into());
    }
    Ok(evidence)
}

fn requirements(value: &Value) -> Result<&[Value], String> {
    let rows = value.as_array().ok_or("Expected a requirements array")?;
    if rows.len() > 32 {
        return Err("Maximum 32 requirements".into());
    }
    let mut seen = HashSet::new();
    for row in rows {
        if !seen.insert(text(&row["id"], 80)?) {
            return Err("Duplicate requirement id".into());
        }
    }
    Ok(rows)
}

pub(crate) fn invalidate(row: &mut Value) {
    if let Some(fields) = row.as_object_mut() {
        fields.insert("status".into(), json!("unverified"));
        for key in [
            "evidence",
            "implementation",
            "bindings",
            "failed_rounds",
            "lease",
            "previous",
        ] {
            fields.remove(key);
        }
    }
}

fn define(rows: &mut Vec<Value>, data: &Value) -> Result<(), String> {
    let definitions = requirements(&data["requirements"])?;
    if definitions.is_empty() {
        return Err("Define at least one requirement".into());
    }
    for row in definitions {
        let fields = row.as_object().ok_or("Invalid requirement")?;
        if fields.keys().any(|s| {
            !matches!(
                s.as_str(),
                "id" | "title"
                    | "verify"
                    | "depends_on"
                    | "resources"
                    | "inputs"
                    | "artifact"
                    | "expect"
            )
        }) {
            return Err("Unknown field in locked acceptance criterion".into());
        }
        let id = text(&row["id"], 80)?;
        let title = text(&row["title"], 512)?;
        let verify = row.get("verify").map(|v| text(v, 512)).transpose()?;
        let mut next = json!({"id":id,"title":title,"status":"unverified"});
        if let Some(v) = verify {
            next["verify"] = json!(v);
        }
        crate::flow::definition(row, &mut next)?;
        if let Some(old) = rows.iter_mut().find(|r| r["id"] == id) {
            if [
                "title",
                "verify",
                "depends_on",
                "resources",
                "inputs",
                "artifact",
                "expect",
            ]
            .iter()
            .any(|k| old[*k] != next[*k])
            {
                return Err("Locked acceptance criteria cannot be rewritten. Keep the original gap. Use a new task for an explicitly changed scope.".into());
            }
        } else {
            if rows.len() >= 32 {
                return Err("Maximum 32 requirements".into());
            }
            rows.push(next);
        }
    }
    Ok(())
}

/// The caller discards this working copy on any error.
pub(crate) fn apply(
    state: &mut Value,
    action: &str,
    data: &Value,
    bindings: Value,
) -> Result<(), String> {
    if state.get("requirements").is_none() {
        state["requirements"] = json!([]);
    }
    requirements(&state["requirements"])?;
    let rows = state["requirements"]
        .as_array_mut()
        .ok_or("Invalid requirements")?;
    match action {
        "define" => {
            define(rows, data)?;
            crate::flow::validate(rows)?;
        }
        "record" => {
            let id = text(&data["id"], 80)?;
            let status = data["status"]
                .as_str()
                .filter(|s| STATUSES.contains(s))
                .ok_or("Unknown requirement status")?;
            let row = rows
                .iter_mut()
                .find(|r| r["id"] == id)
                .ok_or("Unknown requirement id")?;
            let evidence = if status == "passed" {
                proof(&data["evidence"])?
            } else {
                text(&data["evidence"], 512)?
            };
            if status == "failed" && (row["status"] != status || row["evidence"] != evidence) {
                let rounds = row["failed_rounds"].as_u64().unwrap_or(0);
                row["failed_rounds"] = json!(rounds.saturating_add(1));
            } else if matches!(status, "unverified" | "passed") {
                row.as_object_mut().unwrap().remove("failed_rounds");
            }
            if let Some(fields) = row.as_object_mut() {
                fields.remove("lease");
                fields.remove("previous");
            }
            row["status"] = json!(status);
            row["evidence"] = json!(evidence);
            if status == "implemented" {
                row["implementation"] = json!(evidence);
            }
            if status == "unverified" {
                if let Some(fields) = row.as_object_mut() {
                    fields.remove("bindings");
                }
            } else if bindings.as_object().is_some_and(|b| !b.is_empty()) {
                row["bindings"] = bindings;
            }
        }
        "invalidate" => {
            if rows.is_empty() {
                return Err("Invalidate requires existing requirements".into());
            }
            if let Some(ids) = data.get("ids") {
                let ids = ids
                    .as_array()
                    .filter(|v| (1..=16).contains(&v.len()))
                    .ok_or("Expected 1 to 16 requirement ids")?;
                for value in ids {
                    let id = text(value, 80)?;
                    let row = rows
                        .iter_mut()
                        .find(|r| r["id"] == id)
                        .ok_or("Unknown requirement id")?;
                    invalidate(row);
                }
            } else {
                rows.iter_mut().for_each(invalidate);
            }
        }
        _ => return Err("Unknown acceptance action".into()),
    }
    Ok(())
}

pub(crate) fn summary(state: &Value) -> Result<Value, String> {
    let rows = state
        .get("requirements")
        .map(requirements)
        .transpose()?
        .unwrap_or_default();
    let mut counts = json!({});
    for key in STATUSES {
        counts[key] = json!(0);
    }
    let mut gaps = Vec::new();
    for row in rows {
        let mut status = row["status"]
            .as_str()
            .filter(|s| STATUSES.contains(s))
            .unwrap_or("unverified");
        if status == "passed"
            && (text(&row["title"], 512).is_err() || proof(&row["evidence"]).is_err())
        {
            status = "unverified";
        }
        counts[status] = json!(counts[status].as_u64().unwrap_or_default() + 1);
        if status != "passed" {
            gaps.push(json!({
                "id":row["id"], "status":status,
                "failed_rounds":row["failed_rounds"].as_u64().unwrap_or(0),
                "title":row["title"].as_str().unwrap_or_default(),
                "verify":row["verify"].as_str().unwrap_or_default()
            }));
        }
    }
    if rows.is_empty() {
        gaps.push(json!({"status":"undefined","reason":"define requirements before acceptance"}));
    }
    Ok(json!({"ready":gaps.is_empty(),"total":rows.len(),"counts":counts,"gaps":gaps}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_pass_and_redefinition() {
        let mut state = json!({});
        assert_eq!(summary(&state).unwrap()["ready"], false);
        let def = json!({"requirements":[{"id":"a","title":"显示结果","verify":"核对截图"},{"id":"b","title":"API"}]});
        apply(&mut state, "define", &def, json!({})).unwrap();
        for (id, status, evidence) in [("a", "implemented", "UI L20"), ("b", "passed", "API 3/3")] {
            apply(
                &mut state,
                "record",
                &json!({"id":id,"status":status,"evidence":evidence}),
                json!({}),
            )
            .unwrap();
        }
        let result = summary(&state).unwrap();
        assert_eq!(result["ready"], false);
        assert_eq!(result["counts"]["implemented"], 1);
        assert_eq!(result["gaps"][0]["verify"], "核对截图");
        apply(
            &mut state,
            "record",
            &json!({"id":"a","status":"passed","evidence":"截图 7 已核对"}),
            json!({}),
        )
        .unwrap();
        apply(&mut state, "define", &def, json!({})).unwrap();
        assert_eq!(summary(&state).unwrap()["ready"], true);
        assert_eq!(state["requirements"][0]["implementation"], "UI L20");
        apply(
            &mut state,
            "define",
            &json!({"requirements":[{"id":"a","title":"真机"}]}),
            json!({}),
        )
        .unwrap_err();
        assert_eq!(summary(&state).unwrap()["counts"]["passed"], 2);
        assert_eq!(state["requirements"][0]["implementation"], "UI L20");
        apply(&mut state, "invalidate", &json!({}), json!({})).unwrap();
        assert_eq!(summary(&state).unwrap()["counts"]["unverified"], 2);
    }

    #[test]
    fn reject_label_only_proof_and_injected_status() {
        for evidence in ["", " OK ", "通过", "passed", "TBD"] {
            let row = json!({"id":"a","title":"check","status":"passed","evidence":evidence});
            let data = json!({"requirements":[row]});
            assert_eq!(summary(&data).unwrap()["ready"], false);
            assert!(apply(&mut json!({}), "define", &data, json!({})).is_err());
            assert!(apply(&mut data.clone(), "record", &row, json!({})).is_err());
        }
        let duplicate = json!({"requirements":[{"id":"a","title":"1"},{"id":" a ","title":"2"}]});
        assert!(apply(&mut json!({}), "define", &duplicate, json!({})).is_err());
    }
}
