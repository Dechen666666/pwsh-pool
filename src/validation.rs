//! Validate the subset of JSON Schema used by the tool definitions.
//! Build a field path only on failure. Diagnostics must never include argument values.
use serde_json::Value;

struct Problem {
    path: String,
    detail: String,
}

impl Problem {
    fn new(detail: impl Into<String>) -> Self {
        Self {
            path: String::new(),
            detail: detail.into(),
        }
    }

    fn field(mut self, key: &str) -> Self {
        if !self.path.is_empty() && !self.path.starts_with('[') {
            self.path.insert(0, '.');
        }
        // Unknown keys come from the client. Keep arbitrary text out of diagnostics.
        let key = if (1..=64).contains(&key.len())
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            key
        } else {
            "<field>"
        };
        self.path.insert_str(0, key);
        self
    }
}

fn expected(s: &Value) -> Problem {
    if let Some(choices) = s.get("enum") {
        return Problem::new(format!("expected one of {choices}"));
    }
    let kind = s["type"].as_str().unwrap_or("valid argument");
    let (min, max, unit) = match kind {
        "integer" => ("minimum", "maximum", ""),
        "array" => ("minItems", "maxItems", " items"),
        "string" => ("minLength", "maxLength", " characters"),
        _ => return Problem::new(format!("expected {kind}")),
    };
    let constraint = match (s.get(min), s.get(max)) {
        (Some(a), Some(b)) => format!(" in {a}..={b}{unit}"),
        (Some(a), None) => format!(" >= {a}{unit}"),
        (None, Some(b)) => format!(" <= {b}{unit}"),
        _ => String::new(),
    };
    Problem::new(format!("expected {kind}{constraint}"))
}

fn check(v: &Value, s: &Value, root: &Value) -> Result<(), Problem> {
    if let Some(reference) = s["$ref"].as_str() {
        let shape = reference
            .strip_prefix('#')
            .and_then(|p| root.pointer(p))
            .ok_or_else(|| Problem::new("invalid tool schema reference"))?;
        return check(v, shape, root);
    }
    if let Some(list) = s["anyOf"].as_array() {
        let mut error: Option<Problem> = None;
        for shape in list {
            let Err(next) = check(v, shape, root) else {
                return Ok(());
            };
            match &mut error {
                // Prefer a mismatch inside a matching container over a type mismatch.
                Some(prev) if prev.path == next.path => {
                    prev.detail.push_str(" or ");
                    prev.detail
                        .push_str(next.detail.trim_start_matches("expected "));
                }
                Some(prev) if !prev.path.is_empty() => {}
                _ => error = Some(next),
            }
        }
        return Err(error.unwrap_or_else(|| expected(s)));
    }
    if let Some(list) = s["enum"].as_array() {
        return if list.contains(v) {
            Ok(())
        } else {
            Err(expected(s))
        };
    }
    let valid = match s["type"].as_str() {
        Some("object") => {
            let obj = v.as_object().ok_or_else(|| expected(s))?;
            if let Some(req) = s["required"].as_array() {
                for key in req.iter().filter_map(Value::as_str) {
                    if !obj.contains_key(key) {
                        let mut problem = expected(&s["properties"][key]);
                        problem.detail.insert_str(0, "required field, ");
                        return Err(problem.field(key));
                    }
                }
            }
            if s.get("properties").is_none() && s["additionalProperties"] != false {
                return Ok(());
            }
            for (key, val) in obj {
                let shape = s["properties"]
                    .get(key)
                    .ok_or_else(|| Problem::new("unexpected field").field(key))?;
                check(val, shape, root).map_err(|e| e.field(key))?;
            }
            true
        }
        Some("array") => {
            let a = v.as_array().ok_or_else(|| expected(s))?;
            if a.len() < s["minItems"].as_u64().unwrap_or(0) as usize
                || a.len() > s["maxItems"].as_u64().unwrap_or(u64::MAX) as usize
            {
                return Err(expected(s));
            }
            for (i, item) in a.iter().enumerate() {
                check(item, &s["items"], root).map_err(|mut e| {
                    e.path = if e.path.is_empty() || e.path.starts_with('[') {
                        format!("[{i}]{}", e.path)
                    } else {
                        format!("[{i}].{}", e.path)
                    };
                    e
                })?;
            }
            true
        }
        Some("integer") => v.as_i64().is_some_and(|n| {
            n >= s["minimum"].as_i64().unwrap_or(i64::MIN)
                && n <= s["maximum"].as_i64().unwrap_or(i64::MAX)
        }),
        Some("boolean") => v.is_boolean(),
        Some("string") => v.as_str().is_some_and(|t| {
            let len = t.chars().count() as u64;
            len >= s["minLength"].as_u64().unwrap_or(0)
                && len <= s["maxLength"].as_u64().unwrap_or(u64::MAX)
        }),
        Some("null") => v.is_null(),
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(expected(s))
    }
}

pub(crate) fn valid(v: &Value, s: &Value, root: &Value) -> bool {
    check(v, s, root).is_ok()
}

pub(crate) fn validation_error(v: &Value, s: &Value, root: &Value) -> String {
    let Err(problem) = check(v, s, root) else {
        return String::new();
    };
    let path = if problem.path.is_empty() {
        "arguments"
    } else {
        &problem.path
    };
    format!("Invalid tool arguments at {path}: {}", problem.detail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nested_argument_errors_include_paths_and_constraints_only() {
        let s = json!({
            "type":"object",
            "properties":{"files":{"type":"array","minItems":1,"maxItems":4,
                "items":{"$ref":"#/$defs/slice"}}},
            "$defs":{"slice":{"type":"object","required":["path"],"properties":{
                "path":{"type":"string","minLength":1,"maxLength":6},
                "end":{"anyOf":[{"type":"integer","minimum":1},{"type":"null"}]},
                "mode":{"enum":["a","b"]}
            }}}
        });
        let ok = json!({"files":[{"path":"测试","end":null}]});
        assert!(valid(&ok, &s, &s));
        for (args, path, hint) in [
            (json!({"files":[]}), "files", "1..=4"),
            (json!({"files":[{}]}), "files[0].path", "required"),
            (
                json!({"files":[{"path":"PRIVATE"}]}),
                "files[0].path",
                "1..=6",
            ),
            (
                json!({"files":[{"path":"a","mode":"PRIVATE"}]}),
                "files[0].mode",
                r#"["a","b"]"#,
            ),
            (
                json!({"files":[{"path":"a","typo":"PRIVATE"}]}),
                "files[0].typo",
                "unexpected",
            ),
            (
                json!({"files":[{"path":"a"},{"path":"b","end":"PRIVATE"}]}),
                "files[1].end",
                "integer >= 1 or null",
            ),
        ] {
            assert!(!valid(&args, &s, &s));
            let msg = validation_error(&args, &s, &s);
            assert!(msg.contains(path) && msg.contains(hint), "{msg}");
            assert!(!msg.contains("PRIVATE"));
        }
    }
}
