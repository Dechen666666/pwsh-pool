//! Command routing and framing for Git for Windows and PowerShell.
//! Only reconstructed, literal read pipelines can reach the persistent Bash worker.
use regex::Regex;
use serde_json::json;
use std::sync::LazyLock;

pub fn bash_exe() -> &'static str {
    r"C:\Program Files\Git\usr\bin\bash.exe"
}

pub fn bash_worker() -> &'static str {
    r#"
unset CDPATH
while IFS= read -r -d '' key && IFS= read -r -d '' dir && IFS= read -r -d '' pipeline; do
  if builtin cd -- "$dir"; then
    builtin eval "$pipeline" </dev/null
    rc=$?
  else
    rc=125
  fi
  builtin printf '\000%s:%d\n' "$key" "$rc"
  builtin printf '\000%s:\n' "$key" >&2
done
"#
}

pub fn payload(cwd: &str, command: &str, shell: &str) -> Vec<u8> {
    if shell == "bash" {
        // The process manager prepends the response key for pooled calls only.
        format!("{}\0{command}\0", cwd.replace('\\', "/")).into_bytes()
    } else {
        let mut line = json!({"cwd": cwd.replace('/', "\\"), "command": command})
            .to_string()
            .into_bytes();
        line.push(b'\n');
        line
    }
}

const READ_TOOLS: &[&str] = &[
    "tr", "pwd", "echo", "cat", "head", "tail", "cut", "grep", "wc", "sed", "ls", "basename",
    "dirname", "uname", "whoami",
];
const POSIX: &[&str] = &[
    "export", "unset", "cd", "printf", "awk", "sort", "find", "xargs", "bash", "sh", "git", "rg",
    "diff", "test", "env", "du", "date", "which", "true", "false", "for", "while", "set", "source",
    "sleep",
];

pub(crate) const IDLE_REASON: &str = "PWSH_POOL_ROUTE: 本次调用未执行。请移除纯等待命令，先做独立工作。确需结果时用 wait 的 job、collect_jobs 或 wait_for 等原任务或条件，不要重交已启动的任务。";

// Match only a standalone literal delay. A command that also does work must
// keep its original shell semantics (e.g. a test exercising cancellation).
pub(crate) fn idle_command(command: &str) -> bool {
    let input = command.trim();
    if !input.starts_with(['s', 'S', 't', 'T', '/']) {
        return false;
    }
    static DELAY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)^(?:(?:(?:/(?:usr/)?bin/)?sleep(?:\.exe)?|start-sleep)[ \t]+",
            r"(?:(?:-(?:s|seconds|m|ms|milliseconds)(?:[ \t]+|:[ \t]*)|--[ \t]+))?",
            r#"(?:['"]?(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+)[smhd]?['"]?)"#,
            r"(?:[ \t]+(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+)[smhd]?)*",
            r"|timeout(?:\.exe)?[ \t]+/t[ \t]+[0-9]+(?:[ \t]+/nobreak)?)",
            r"[ \t]*;?[ \t]*(?:#[^\r\n]*)?$"
        ))
        .unwrap()
    });
    DELAY.is_match(input)
}

static LONG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^\s*(?:(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?(?:build|test|check|lint|install|ci)",
        r"|(?:cargo|dotnet|go)\s+(?:build|test|check)|cmake\s+--build|(?:python3?\s+-m\s+)?pytest)",
        r"(?:\s|$)"
    ))
    .unwrap()
});
static PWSH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[|;&])\s*(?:get|set|write|select|test|start|invoke|resolve|measure|where|sort|out)-[a-z]+(?:\s|$)").unwrap()
});
static ASSIGNMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-zA-Z_][\p{L}\p{N}_]*=").unwrap());

pub fn long_task(command: &str) -> bool {
    LONG.is_match(command)
}

pub fn select(command: &str, shell: &str) -> Result<&'static str, String> {
    match shell {
        "bash" => return Ok("bash"),
        "powershell" => return Ok("powershell"),
        "auto" => (),
        _ => return Err("shell must be auto, bash or powershell".into()),
    }
    let input = command.trim_start();
    let head = input
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '|' | '&'))
        .next()
        .unwrap_or_default();
    let read = READ_TOOLS.contains(&head);
    if read && pipeline(command).is_some() {
        return Ok("bash");
    }
    if PWSH.is_match(command) || command.contains("$env:") {
        return Ok("powershell");
    }
    if read
        || POSIX.contains(&head)
        || head.ends_with(".sh")
        || input.starts_with("#!/bin/bash")
        || ASSIGNMENT.is_match(head)
    {
        Ok("bash")
    } else {
        Ok("powershell")
    }
}

// The grammar is intentionally narrow. Unrecognized syntax must be isolated,
// never handed raw to the long-lived shell.
static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"[ \t]+|&&|[|;]|2>/dev/null|[\p{L}\p{N}_*./,:=+@%~-]+|'[^'\r\n]*'|"[^"\x60$\\\r\n]*""#,
    )
    .unwrap()
});
static GLOB: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[\p{L}\p{N}_.][\p{L}\p{N}_./-]*/[\p{L}\p{N}_.-]*|[\p{L}\p{N}_.][\p{L}\p{N}_.-]*)\*[\p{L}\p{N}_.-]*$").unwrap()
});
static INCLUDE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^--include=\*\.[\p{L}\p{N}_-]+$").unwrap());
static PRINT: LazyLock<Regex> = LazyLock::new(|| {
    let address = r"(?:[0-9]+|/(?:[\p{L}\p{N}_ .^$*+?{}\[\]():-]|\\[\[\].])+/)";
    Regex::new(&format!(r"^{address}(?:,{address})?p$")).unwrap()
});

fn quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b))
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

fn render(words: &[&str]) -> Option<String> {
    let name = *words.first()?;
    if !READ_TOOLS.contains(&name) {
        return None;
    }
    let quiet = words.last() == Some(&"2>/dev/null");
    let args = &words[..words.len() - usize::from(quiet)];
    if name == "sed" && args.len() < 3 {
        return None;
    }
    let mut rendered = String::new();
    for (i, &word) in args.iter().enumerate() {
        if word.starts_with('~') || word.starts_with("2>/dev/null") {
            return None;
        }
        if i > 0 {
            rendered.push(' ');
        }
        let quoted = word.starts_with(['\'', '"']);
        let value = if quoted {
            &word[1..word.len() - 1]
        } else {
            word
        };
        if name == "sed"
            && ((i == 1 && value != "-n")
                || (i == 2 && !value.split(';').all(|s| PRINT.is_match(s)))
                || (i > 2 && value.starts_with('-')))
        {
            return None;
        }
        if name == "tail" && value.starts_with('-') && value.contains(['f', 'F']) {
            return None;
        }
        if !quoted && value.contains('*') {
            if !(matches!(name, "cat" | "wc" | "ls" | "grep" | "head") && GLOB.is_match(value)
                || name == "grep" && INCLUDE.is_match(value))
            {
                return None;
            }
            rendered.push_str(value);
        } else {
            rendered.push_str(&quote(value));
        }
    }
    if quiet {
        rendered.push_str(" 2>/dev/null");
    }
    Some(rendered)
}

pub fn pipeline(command: &str) -> Option<String> {
    if command.contains(['\r', '\n', '\0']) {
        return None;
    }
    let mut words = Vec::new();
    let mut pieces = Vec::new();
    let mut pos = 0;
    let mut space = true;
    let (mut statements, mut stages) = (1, 1);
    for token in TOKEN.find_iter(command) {
        if token.start() != pos {
            return None;
        }
        pos = token.end();
        match token.as_str() {
            op @ ("|" | ";" | "&&") => {
                pieces.push(render(&words)?);
                pieces.push(op.to_owned());
                words.clear();
                space = true;
                if op == "|" {
                    stages += 1;
                } else {
                    statements += 1;
                    stages = 1;
                }
                if statements > 16 || stages > 8 {
                    return None;
                }
            }
            word if word.starts_with([' ', '\t']) => space = true,
            word if space => {
                words.push(word);
                space = false;
            }
            _ => return None,
        }
    }
    if pos != command.len() {
        return None;
    }
    pieces.push(render(&words)?);
    Some(pieces.join(" "))
}

use crate::policy;
use serde_json::Value;
use std::path::{Path, PathBuf};

const Q_START: &str = "按授权分工，尊重指定人数。独立组同轮连续派出，不在派发之间查询状态。纯协调不发现工具。每组只交代目标、目录、独占文件、必要接口和限制、局部验收。统一集成。";
const Q_CHILD: &str = "只在分工内执行，不转派。用自己的连接编辑，局部验收。冲突停报，不回退他人改动。完成一次汇报结果和阻塞。";
const Q_COMMON: &str = "按需发现 pwsh_pool。混合读用 inspect_files，普通读搜不用原生 Shell。读源码已含 version 时同连接直接 batch_edit，否则先 edit_snapshot，verified 后不重复读。真实权限拒绝停止。";
const Q_ROUTE: &str = "PWSH_POOL_ROUTE: 本次原生只读命令未执行。请先发现 pwsh_pool，合并查询用 inspect_files，单纯读取用 read_files，查找用 search_files。需保留管道语义时用 run_short。不要重复原生命令。实际权限拒绝须停止。仅工具确实缺失或离线时才按原有回退规则处理。";
const S_GUIDE: &str = "Claude 命令只用 pwsh_pool 的 run_short、run_batch 或 start_long + job，禁原生 Shell。混合读用 inspect_files。缺 MCP 或权限被拒则停。";
const S_LEAD: &str = "按需分工，用户指定人数优先。一次批量能完成的小改默认自己做。已知边界时，同轮并发发出独立 Agent，每份只写目标、工作根、独占文件、必要接口和限制、局部验收。不贴其他组清单或工具教程。纯协调不用 ToolSearch，完成后统一验收。";
const S_CHILD: &str = "只做分配文件和局部验收，不再委派。同连接读到 version 后直接 batch_edit，否则先 edit_snapshot。缺工具时才用 ToolSearch，verified 后不重复读。冲突立即停报，完成仅报改动、验证、阻塞。";
const S_ROUTE: &str = "PWSH_POOL_ROUTE: use batch_edit with the read version on this connection, or get edit_snapshot first. No shell writes. Stop on unavailable tools, protected paths or permission denial.";
const PLAN: &str = "多组写入涉及同一工作树且归属重叠或权重不均时，主代理先用 pwsh_pool.plan_tasks 分配独占文件和输出。仅按授权派工。";

fn read_segment(words: &[&str], piped: bool) -> bool {
    let name = words[0].to_lowercase();
    let args = &words[1..];
    if args.iter().any(|v| {
        matches!(
            v.split('=').next().unwrap().to_ascii_lowercase().as_str(),
            "--pre"
                | "--pre-glob"
                | "--search-zip"
                | "--follow"
                | "--files-from"
                | "--help"
                | "--version"
                | "-wait"
                | "-asbytestream"
                | "-encoding"
                | "-stream"
                | "-rawbytes"
        )
    }) {
        return false;
    }
    match name.as_str() {
        "tail" => !args
            .iter()
            .any(|s| s.starts_with('-') && s.to_lowercase().contains('f')),
        "sed" => {
            static RANGE: LazyLock<Regex> =
                LazyLock::new(|| Regex::new(r"^[0-9]+(?:,[0-9]+)?p$").unwrap());
            args.len() >= 2
                && args[0] == "-n"
                && RANGE.is_match(args[1].trim_matches(['\'', '"']))
                && !args[2..].iter().any(|s| s.starts_with('-'))
        }
        "cat" | "head" | "wc" | "ls" | "dir" | "stat" | "grep" | "egrep" | "fgrep" | "rg"
        | "get-content" | "get-childitem" | "get-item" | "test-path" | "select-string" | "type"
        | "gc" | "gci" | "sls" => true,
        "cut" | "sort-object" | "measure-object" | "select-object" | "convertto-json"
        | "format-table" | "format-list" | "out-string" | "select" => piped,
        _ => false,
    }
}

fn route_read(raw: &str) -> bool {
    let cmd = raw.trim();
    if cmd.is_empty()
        || cmd.chars().count() > 16000
        || cmd.ends_with(" # pwsh_pool:unavailable")
        || cmd.ends_with(" # pwsh_pool:native-required")
        || cmd.contains(['\n', '\r', '\0', '$', '\x60', '<'])
        || cmd.contains(">>")
        || cmd.contains(">&")
    {
        return false;
    }
    // Non-POSIX shlex: retain quoted words and group adjacent punctuation.
    static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"^("[^"]*"|'[^']*'|[;|&<>]+|[^"' \t;|&<>][^ \t;|&<>]*)"#).unwrap()
    });
    let mut rest = cmd;
    let mut tokens = Vec::new();
    while !rest.is_empty() {
        let Some(m) = TOKENS.find(rest) else {
            return false;
        };
        tokens.push(m.as_str());
        rest = rest[m.end()..].trim_start_matches([' ', '\t']);
    }
    let (mut piped, mut found, mut i) = (false, false, 0);
    let mut words: Vec<&str> = Vec::new();
    while i < tokens.len() {
        if tokens.get(i..i + 3) == Some(&["2", ">", "/dev/null"][..]) {
            i += 3;
            continue;
        }
        let token = tokens[i];
        i += 1;
        if !matches!(token, ";" | "&&" | "|") {
            if token.starts_with(['&', ';', '|', '<', '>']) || token == "#" {
                return false;
            }
            words.push(token);
            continue;
        }
        if words.is_empty() {
            return false;
        }
        if read_segment(&words, piped) {
            found = true;
        } else if piped
            || token == "|"
            || !matches!(
                words[0].to_lowercase().as_str(),
                "cd" | "set-location" | "echo" | "pwd"
            )
        {
            return false;
        }
        words.clear();
        piped = token == "|";
    }
    !words.is_empty() && (read_segment(&words, piped) || (found && !piped && words[0] == "echo"))
}

fn deny(why: &str) -> Value {
    json!({"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":why})
}

fn absolute(cwd: &Path, raw: &str) -> Result<PathBuf, ()> {
    if raw.contains('\0') {
        return Err(());
    }
    let path = std::path::absolute(cwd.join(raw)).map_err(|_| ())?;
    // Normalize extended drive prefixes before applying the same workspace policy.
    if let Some(plain) = path.to_str().and_then(|p| p.strip_prefix(r"\\?\")) {
        if Path::new(plain).is_absolute() {
            return Ok(PathBuf::from(plain));
        }
    }
    Ok(path)
}

fn git_scope(dir: &Path) -> bool {
    dir.ancestors().filter(|d| policy::in_scope(d)).any(|d| {
        match d.join(".git").symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            _ => true,
        }
    })
}

/// Share the same command boundaries between source protection and scope checks.
/// Missing or malformed arguments are rejected by the server's tool schema.
pub(crate) fn run_items<'a>(tool: &str, args: &'a Value) -> &'a [Value] {
    let operation = match tool {
        "mcp__pwsh_pool__run" => args["op"].as_str().unwrap_or("run_short"),
        "mcp__pwsh_pool__run_batch" => "run_batch",
        "mcp__pwsh_pool__run_short" | "mcp__pwsh_pool__start_long" => "run_short",
        _ => return &[],
    };
    match operation {
        "run_batch" => args["commands"].as_array().map_or(&[], Vec::as_slice),
        "run_short" | "start_long" => std::slice::from_ref(args),
        _ => &[],
    }
}

fn scripted_write(items: &[Value]) -> bool {
    items
        .iter()
        .filter_map(|item| item["command"].as_str())
        .any(policy::scripted_write)
}

fn decision(mode: &str, event: &Value) -> Result<Value, ()> {
    let kind = event["hook_event_name"].as_str().ok_or(())?;
    let claude = mode == "claude";
    if matches!(kind, "SessionStart" | "SubagentStart") && mode != "source" {
        let lead = kind == "SessionStart";
        let mut msg = if claude {
            format!("{}{}", S_GUIDE, if lead { S_LEAD } else { S_CHILD })
        } else {
            format!("{}{}", if lead { Q_START } else { Q_CHILD }, Q_COMMON)
        };
        if lead {
            msg.push_str(PLAN);
        }
        if crate::compact_mode() {
            msg = crate::guide14::startup(event, lead);
        } else {
            msg.push_str("跨文件优先 context_pack 用图谱定位并核原文。只补读缺口，验证受影响范围。全部读取计量。收紧后优先精确行，确需复核才用 focus_reason=必要复核:缺口 | 动作 | 条件。长测前核对 verification.missing，等待时只做不修改待测输入的独立项。长测期间只做必要独立工作，否则等原任务。多项验收用 task，收尾 stage=finish 只补阻塞缺口，最终验收真跑，齐备即交付。");
        }
        return Ok(json!({"hookEventName":kind,"additionalContext":msg}));
    }
    if kind != "PreToolUse" {
        return Ok(json!({}));
    }
    let tool = event["tool_name"].as_str().ok_or(())?;
    let args = &event["tool_input"];
    let arg = |key: &str| args[key].as_str().filter(|s| !s.is_empty());
    if (matches!(tool, "Bash" | "PowerShell") && arg("command").is_some_and(idle_command))
        || run_items(tool, args)
            .iter()
            .any(|item| item["command"].as_str().is_some_and(idle_command))
    {
        return Ok(deny(IDLE_REASON));
    }
    if claude
        && (matches!(
            tool,
            "mcp__pwsh_pool__read_files"
                | "mcp__pwsh_pool__search_files"
                | "mcp__pwsh_pool__inspect_files"
                | "mcp__pwsh_pool__context_pack"
                | "mcp__pwsh_pool__edit_snapshot"
                | "mcp__pwsh_pool__parallel_batch"
                | "mcp__pwsh_pool__execute_pipeline"
                | "mcp__pwsh_pool__read"
        ) || (tool == "mcp__pwsh_pool__edit" && arg("op") == Some("edit_snapshot")))
    {
        if let Some(id) = event["agent_id"]
            .as_str()
            .filter(|id| !id.trim().is_empty() && id.len() <= 128)
        {
            if args.is_object() {
                let mut updated = args.clone();
                updated["agent_id"] = json!(id);
                return Ok(json!({"hookEventName":kind,"updatedInput":updated}));
            }
        }
    }
    if mode == "query" {
        return Ok(
            if matches!(tool, "Bash" | "PowerShell") && arg("command").is_some_and(route_read) {
                deny(Q_ROUTE)
            } else {
                json!({})
            },
        );
    }
    if claude && matches!(tool, "Bash" | "PowerShell" | "Monitor") {
        return Ok(deny(&format!(
            "Native shell disabled for all Claude agents. {S_GUIDE}"
        )));
    }
    let cwd = Path::new(
        event["cwd"]
            .as_str()
            .filter(|v| !v.is_empty())
            .unwrap_or("."),
    );
    if scripted_write(run_items(tool, args)) {
        let dir = absolute(cwd, arg("cwd").unwrap_or("."))?;
        if policy::in_scope(&dir) && git_scope(&dir) {
            return Ok(deny(S_ROUTE));
        }
    }
    if claude && matches!(tool, "Read" | "Glob" | "Grep") {
        let path = absolute(cwd, arg("file_path").or_else(|| arg("path")).unwrap_or("."))?;
        if policy::in_scope(&path) && (tool != "Read" || policy::source_name(&path)) {
            return Ok(deny("PWSH_POOL_ROUTE: read/search project sources with pwsh_pool.read_files, inspect_files or search_files. Use the read version for batch_edit or request edit_snapshot. Stop if unavailable."));
        }
    }
    if !matches!(tool, "apply_patch" | "Edit" | "MultiEdit" | "Write") {
        return Ok(json!({}));
    }
    let paths: Vec<&str> = if tool == "apply_patch" {
        let body = arg("command")
            .or_else(|| arg("patch"))
            .or_else(|| arg("input"))
            .unwrap_or("");
        let rx = Regex::new(r"(?m)^\s*\*\*\* (?:Update File|Add File|Delete File|Move to): (.+)$")
            .unwrap();
        rx.captures_iter(body)
            .map(|c| c.get(1).unwrap().as_str())
            .collect()
    } else {
        arg("file_path").into_iter().collect()
    };
    if paths.is_empty() {
        return Ok(deny(S_ROUTE));
    }
    for raw in paths {
        let p = absolute(cwd, raw.trim().trim_matches('"'))?;
        if policy::in_scope(&p) && policy::source_name(&p) && p.parent().is_some_and(git_scope) {
            return Ok(deny(S_ROUTE));
        }
    }
    Ok(json!({}))
}

pub fn route(mode: &str) -> Result<(), ()> {
    use std::io::{self, Read, Write};
    if !matches!(mode, "query" | "source" | "claude") {
        return Err(());
    }
    let mut data = Vec::new();
    io::stdin()
        .take(16 * 1024 * 1024 + 1)
        .read_to_end(&mut data)
        .map_err(|_| ())?;
    if data.len() > 16 * 1024 * 1024 {
        return Err(());
    }
    let event: Value = serde_json::from_slice(&data).map_err(|_| ())?;
    let output = route_event(mode, &event)?;
    writeln!(io::stdout().lock(), "{output}").map_err(|_| ())
}

pub(crate) fn route_event(mode: &str, event: &Value) -> Result<Value, ()> {
    if !matches!(mode, "query" | "source" | "claude") {
        return Err(());
    }
    let mut result = decision(mode, event)?;
    if result["permissionDecision"] == "deny" {
        let tool = event["tool_name"].as_str().unwrap_or("");
        if crate::compact_mode() && result["permissionDecisionReason"] != IDLE_REASON {
            result["permissionDecisionReason"] = json!(crate::guide14::route_reason(tool));
        }
        let code = if result["permissionDecisionReason"] == IDLE_REASON {
            "IDLE_WAIT"
        } else {
            "ROUTE_REQUIRED"
        };
        let _ = std::panic::catch_unwind(|| crate::history::denied(event, code));
    } else if crate::compact_mode() && event["hook_event_name"] == "PreToolUse" {
        if let Some(hint) = crate::guide14::before(event) {
            result["hookEventName"] = json!("PreToolUse");
            result["additionalContext"] = json!(hint);
        }
    }
    let output = if result.get("hookEventName").is_some() {
        json!({"hookSpecificOutput":result})
    } else {
        json!({})
    };
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_literal_delays_are_idle() {
        for cmd in [
            "sleep 1",
            " /bin/sleep .5s 1m ",
            "Start-Sleep -Milliseconds 250; # poll",
            "start-sleep -Seconds:1.5",
            "sleep -s 2",
            "timeout.exe /T 10 /nobreak",
        ] {
            assert!(idle_command(cmd), "{cmd}");
        }
        for cmd in [
            "sleep 40; echo done",
            "Start-Sleep 1\nWrite-Output ok",
            "sleep 1 && cargo test",
            "sleep 1 # note\npytest",
            "timeout 3 pytest",
            "Wait-Process -Id 42",
            "echo sleep 1",
            "sleep --help",
        ] {
            assert!(!idle_command(cmd), "{cmd}");
        }
        assert!(pipeline("sleep 1").is_none());
        assert_eq!(select("sleep 1; echo done", "auto"), Ok("bash"));
    }

    #[test]
    fn hook_keeps_actionable_idle_reason() {
        for (tool, args) in [
            ("Bash", json!({"command":"sleep 2"})),
            ("PowerShell", json!({"command":"Start-Sleep 2"})),
            ("mcp__pwsh_pool__start_long", json!({"command":"sleep 2"})),
            (
                "mcp__pwsh_pool__run",
                json!({"op":"run_batch","commands":[{"command":"pwd"},{"command":"sleep 2"}]}),
            ),
        ] {
            let event = json!({"hook_event_name":"PreToolUse","tool_name":tool,"tool_input":args});
            for mode in ["query", "source", "claude"] {
                let out = route_event(mode, &event).unwrap();
                assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
                assert_eq!(
                    out["hookSpecificOutput"]["permissionDecisionReason"],
                    IDLE_REASON
                );
            }
        }
    }

    #[test]
    fn command_routes_check_all_items_and_ignore_cancellation() {
        let args = json!({"op":"run_batch","commands":[
            {"command":"git status"}, {"command":"echo 0 > f.ts"}
        ]});
        for tool in ["mcp__pwsh_pool__run", "mcp__pwsh_pool__run_batch"] {
            let items = run_items(tool, &args);
            assert_eq!(items.len(), 2);
            assert!(!scripted_write(&items[..1]));
            assert!(scripted_write(items));
        }
        let single = json!({"command":"echo 0 > f.ts"});
        assert!(scripted_write(run_items(
            "mcp__pwsh_pool__run_short",
            &single
        )));
        for mode in ["source", "claude"] {
            let evt = json!({"hook_event_name":"PreToolUse","tool_name":"mcp__pwsh_pool__run",
                "tool_input":{"op":"cancel_job","job_id":"mine"}});
            assert_eq!(decision(mode, &evt), Ok(json!({})));
        }
    }

    #[test]
    fn framing() {
        assert_eq!(
            payload(r"E:\项目 1", "echo 你好", "bash"),
            "E:/项目 1\0echo 你好\0".as_bytes()
        );
        let wire = payload("E:/项目 1", "echo \"一\"\necho 二", "powershell");
        assert_eq!(wire.iter().filter(|&&b| b == b'\n').count(), 1);
        assert_eq!(wire.last(), Some(&b'\n'));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&wire).unwrap(),
            json!({"cwd":r"E:\项目 1","command":"echo \"一\"\necho 二"})
        );
    }

    #[test]
    fn positive_batches() {
        for s in [
            "grep -nE '^#{1,4} ' docs/例.md; echo ----; ls game missing 2>/dev/null; echo ----; ls prompts",
            r"wc -l game/craft/*.gd 2>/dev/null; grep -nE '^(const|var)' game/craft/*.gd | cut -c1-190 | head -60; sed -n '/const STAGES/,/^}/p;/const STAGES/,/^\]/p' journal.gd | head -90",
            "echo '== examples'; grep -rnE 'extends (A|B)' game --include=*.gd | cut -c1-160 | head -40",
            r#"sed -n '1,3p;6,7p;9,20p' a; echo '== items'; sed -n '/const ITEMS/,/^]/p' b | grep -oE '"name": "[^"]+"' | tr '\n' ' '; echo"#,
            "cat 'a;b|c'; echo '$(literal)'; echo 'single *'; head -2 中文.txt",
            "pwd && wc -l main.py",
            "grep -n 'x' sample.txt | head -1; echo 'a; b'; echo",
            "cat '*.txt'; cat ./test*.txt",
        ] {
            assert!(pipeline(s).is_some(),"{s}");
            assert_eq!(select(s,"auto").unwrap(),"bash");
        }
        assert_eq!(
            pipeline(r#"echo "can't" '' '$(pwd)' 2>/dev/null"#).unwrap(),
            r#"echo 'can'"'"'t' '' '$(pwd)' 2>/dev/null"#
        );
    }

    #[test]
    fn isolated_inputs_are_never_evaluated() {
        for s in [
            "cat foo; export X=1",
            "ls; cd other",
            "cat foo; exit 5",
            "pwd; unset HOME",
            "cat x > out",
            "cat x 2>errors",
            "cat x 2>/dev/null 1>out",
            "ls 2>/dev/nullz",
            "cat x 2>&1",
            "ls &",
            "ls || echo failed",
            "ls;;pwd",
            "cat x |",
            "ls &&",
            "sed -n '1p;2w out' f",
            "sed -n '1p;e uname' f",
            "sed -n '/x/e' f",
            "sed -n '/x/,+1p;w f' f",
            "sed -n '1p' -i x",
            "sed -i '1p' x",
            "cat $(pwd)",
            "echo \"$PATH\"",
            "echo \x60pwd\x60",
            "cat <(pwd)",
            "cat ~root/file",
            "cat a\npwd",
            "cat x; git status",
            "ls; sleep 3",
            "cat a; python x.py",
            "tail -f file",
            "tail --follow a",
            "ls *.txt",
            "cat a{b,c}",
            "cat ./a*/../b",
            "echo 'a'b",
            "cat 'unclosed",
            "cat a && (pwd)",
            "cat x; echo x # ignored",
            "pwd; cat a\x00b",
            "sleep 1; pwd",
            "sed -n '1p' '-i' x",
        ] {
            assert!(pipeline(s).is_none(), "{s}");
        }
        assert!(pipeline(&("echo foo; ".repeat(20) + "pwd")).is_none());
        assert!(pipeline(&("cat a".to_owned() + &" | cat".repeat(8))).is_none());
    }

    #[test]
    fn auto_and_explicit_shell() {
        for (cmd, shell) in [
            ("Get-Item a | Select-Object Name", "powershell"),
            ("pwd; echo 'x; Get-Item y'", "bash"),
            ("git status | Select-Object -First 2", "powershell"),
            ("pwd;echo x", "bash"),
            ("env X=1 cmd", "bash"),
            ("abc=1 ./my.sh", "bash"),
            ("echo $env:PATH", "powershell"),
        ] {
            assert_eq!(select(cmd, "auto").unwrap(), shell);
        }
        assert_eq!(select("cat x", "powershell").unwrap(), "powershell");
        assert_eq!(select("Get-Item x", "bash").unwrap(), "bash");
        assert!(select("echo hi", "bad").is_err());
        for cmd in [
            "pnpm run lint",
            " go test ./...",
            "cmake --build .",
            "pytest -q",
            "python3 -m pytest",
        ] {
            assert!(long_task(cmd), "{cmd}");
        }
        for cmd in [
            "npm testx",
            "python -m pytestx",
            "echo pytest",
            "git status",
        ] {
            assert!(!long_task(cmd), "{cmd}");
        }
    }
}
