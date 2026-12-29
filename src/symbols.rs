//! Read-only GDScript candidates. Never launch an editor or evaluate project code.
use crate::graph;
use regex::Regex;
use serde_json::{json, Value};
use std::{path::Path, sync::LazyLock};

static DECL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:@\w+(?:\([^\n]*?\))?\s+)*(?:static\s+)?(class_name|class|func|signal|const|enum|var)\s+(\w+)").unwrap()
});
static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b[\p{L}_]\w*").unwrap());

pub(super) struct Symbol {
    pub name: String,
    pub kind: &'static str,
    pub start: usize,
    pub end: usize,
    path: String,
}

pub(super) struct Script {
    pub symbols: Vec<Symbol>,
    pub uses: Vec<(usize, String, bool)>,
}

// Keep line numbers stable, suppress strings, docstrings and comments.
fn code(line: &str, triple: &mut Option<u8>) -> String {
    let bytes = line.as_bytes();
    let mut result = bytes.to_vec();
    let mut quote = *triple;
    let mut i = 0;
    while i < bytes.len() {
        let ch = bytes[i];
        if quote.is_none() && ch == b'#' {
            result.truncate(i);
            break;
        }
        let mut n = 1;
        if quote.is_some() && ch == b'\\' {
            n = (bytes.len() - i).min(2);
        } else if matches!(ch, b'"' | b'\'') && (quote.is_none() || quote == Some(ch)) {
            let three = bytes[i..].starts_with(&[ch; 3]);
            if quote.is_none() {
                quote = Some(ch);
                if three {
                    *triple = Some(ch);
                    n = 3;
                }
            } else if triple.is_none() || three {
                if triple.is_some() {
                    n = 3;
                    *triple = None;
                }
                quote = None;
            }
        } else if quote.is_none() {
            i += 1;
            continue;
        }
        result[i..i + n].fill(b' ');
        i += n;
    }
    String::from_utf8(result).expect("only complete quoted spans were masked")
}

pub(super) fn parse(text: &str) -> Script {
    let mut symbols: Vec<Symbol> = Vec::new();
    let mut uses = Vec::new();
    let mut triple = None;
    let mut class = String::new();
    let mut scopes: Vec<(usize, usize)> = Vec::new();
    let mut lines = 0;
    for (line, raw) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        lines = line + 1;
        let clean = code(raw, &mut triple);
        let body = clean.trim_start();
        if body.is_empty() {
            continue;
        }
        let indent = clean.len() - body.len();
        while let Some(&(depth, index)) = scopes.last() {
            if indent > depth {
                break;
            }
            symbols[index].end = line - 1;
            scopes.pop();
        }
        let mut declared = None;
        if let Some(caps) = DECL.captures(body) {
            let name = caps.get(2).unwrap();
            declared = Some(name.start());
            let kind = match &caps[1] {
                "class" | "class_name" => "Class",
                "func" => "Method",
                "const" => "Constant",
                "enum" => "Enum",
                "signal" => "Event",
                _ => "Variable",
            };
            if !scopes.iter().any(|&(_, i)| symbols[i].kind == "Method") {
                let parent = scopes
                    .last()
                    .map_or(class.as_str(), |&(_, i)| &symbols[i].path);
                let path = if parent.is_empty() {
                    name.as_str().to_owned()
                } else {
                    format!("{parent}/{}", name.as_str())
                };
                if &caps[1] == "class_name" {
                    class = path.clone();
                } else if matches!(&caps[1], "func" | "class") {
                    scopes.push((indent, symbols.len()));
                }
                symbols.push(Symbol {
                    name: name.as_str().to_owned(),
                    kind,
                    start: line,
                    end: line,
                    path,
                });
            }
        }
        for word in WORD.find_iter(body) {
            if declared != Some(word.start()) {
                let call = body[word.end()..].trim_start().starts_with('(');
                uses.push((line, word.as_str().to_owned(), call));
            }
        }
    }
    for (_, i) in scopes {
        symbols[i].end = lines.saturating_sub(1);
    }
    Script { symbols, uses }
}

pub(super) fn arguments<'a>(tool: &str, a: &'a Value) -> Result<(String, Option<&'a str>), String> {
    let count = match tool {
        "get_symbols_overview" => 1,
        "find_symbol" | "find_referencing_symbols" => 2,
        _ => return Err("unsupported symbol tool".into()),
    };
    let args = a
        .as_object()
        .filter(|m| m.len() == count)
        .ok_or("invalid symbol arguments")?;
    let field = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty() && s.chars().count() <= 512 && !s.contains('\0'))
            .ok_or("invalid symbol argument")
    };
    let path = field("relative_path")?.replace('\\', "/");
    let rel = path.strip_prefix("game/").unwrap_or(&path);
    if !matches!(
        rel.split('/').next(),
        Some("systems" | "tests" | "autoload" | "scenes" | "ui" | "tools" | "resources")
    ) || !rel.ends_with(".gd")
        || !graph::safe_relative(rel)
    {
        return Err("expected relative game script path".into());
    }
    Ok((
        rel.to_owned(),
        if count == 2 {
            Some(field("name_path")?)
        } else {
            None
        },
    ))
}

fn details(path: &str, s: &Symbol) -> Value {
    json!({"name_path":s.path, "kind":s.kind, "relative_path":path,
        "body_location":{"start_line":s.start,"end_line":s.end}, "engine":"rust-static"})
}

fn matches_path(s: &Symbol, name: &str) -> bool {
    s.path == name.trim_start_matches('/')
        || (!name.starts_with('/') && s.path.strip_suffix(name).is_some_and(|p| p.ends_with('/')))
}

fn query(game: &Path, tool: &str, rel: &str, name: Option<&str>) -> Result<Value, String> {
    let folder = rel.rsplit_once('/').ok_or("missing script directory")?.0;
    let files = graph::scripts(game, folder)?;
    if !files.contains_key(rel) {
        return Err("only existing project .gd files".into());
    }
    let target = parse(&graph::read_script(&game.join(rel))?);
    let result = if let Some(name) = name {
        let defs: Vec<_> = target
            .symbols
            .iter()
            .filter(|s| matches_path(s, name))
            .collect();
        let mut hits = Vec::new();
        if tool == "find_symbol" {
            hits.extend(defs.iter().map(|s| details(rel, s)));
        } else if let Some(def) = defs.first() {
            for path in files.keys() {
                let other;
                let script = if path == rel {
                    &target
                } else {
                    other = parse(&graph::read_script(&game.join(path))?);
                    &other
                };
                for (line, word, _) in &script.uses {
                    if word != &def.name {
                        continue;
                    }
                    let parent = script
                        .symbols
                        .iter()
                        .rev()
                        .find(|s| s.start <= *line && *line <= s.end);
                    hits.push(json!({"relative_path":path, "line":line,
                        "name_path":parent.map(|s| &s.path), "engine":"rust-static", "confidence":"INFERRED"}));
                    if hits.len() > 200 {
                        return Err("too many static references; use bounded search".into());
                    }
                }
            }
        }
        Value::Array(hits)
    } else {
        let mut overview = json!({});
        for s in &target.symbols {
            if overview[s.kind].is_null() {
                overview[s.kind] = json!([]);
            }
            overview[s.kind].as_array_mut().unwrap().push(json!(s.name));
        }
        overview
    };
    if graph::scripts(game, folder)? != files {
        return Err("source changed during symbol lookup".into());
    }
    Ok(result)
}

pub fn call(tool: &str, a: &Value) -> Result<Value, String> {
    let (rel, name) = arguments(tool, a)?;
    query(&graph::game()?, tool, &rel, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_ignore_literals_and_locals() {
        let src = "class_name Ship\n@export var speed = 1\nstatic func sail():\n    var local = 'sail()'\n    \"\"\"doc\n    sail()\"\"\"\n    self.sail() # sail()\n";
        let script = parse(src);
        assert_eq!(script.symbols.len(), 3);
        assert_eq!(script.symbols[2].path, "Ship/sail");
        assert!(matches_path(&script.symbols[2], "sail"));
        assert!(!matches_path(&script.symbols[2], "ail"));
        assert_eq!(
            script
                .uses
                .iter()
                .filter(|(_, word, _)| word == "sail")
                .count(),
            1
        );
    }

    #[test]
    fn restricts_arguments() {
        for path in [
            "systems/../x.gd",
            "C:/x.gd",
            "systems/.dir/x.gd",
            "addons/x.gd",
        ] {
            assert!(arguments("get_symbols_overview", &json!({"relative_path":path})).is_err());
        }
        assert!(arguments("find_symbol", &json!({"relative_path":"systems/x.gd"})).is_err());
    }
}
