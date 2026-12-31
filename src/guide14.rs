//! One contract for both MCP handshakes, startup, compact, and worker prompts.
use serde_json::{json, Value};

pub const RULES: &str = concat!(
    "POOL14｜读、测、改之前先判断：还缺什么证据？结果会改变哪项决定？已有有效证据就复用，只做能解决缺口的最小操作。风险、输入或依赖变化须复验；保留项目必测项，达标即停。无需逐步汇报。",
    "\n项目查找用 pwsh_pool read op=search_files，批读用 read_files，混合用 inspect_files。Markdown (.md) 也是源码，不对受管源码使用原生 Read/Glob/Grep、Edit/Write 或命令代写。",
    "\n在 Git 根用相对路径和 /。先看 files[].editability；未知或混批风险才用 edit op=preflight files=[{path}]，仅检查，不授权。package.json、.gitignore 不进源码编辑批次。保护配置停改；混合换行单列。不能跳过相互依赖的必改项。",
    "\n同连接读取 version 覆盖全部目标就 batch_edit，否则先 edit_snapshot。参数不确定可用 read op=check_call target=工具组 arguments=参数对象。只修错误项，未改变条件不重复失败。权限拒绝即停，不绕过。"
);

pub const OPERATIONS: &str = concat!(
    "\nread/run/wait/edit/graph 用 op，plan/task/stats 不用。跨文件先 context_pack，图谱仅定位。预算收紧时精确取段，必要复核用 focus_reason='final:gap | action | criterion'。",
    "独立短命令 run_batch，每项含 command。长命令 start_long 仅提交一次，wait 查原 job_id；有独立工作用 background=true 后按 wait_id 收取。取消仅 run cancel_job。",
    "长测前核对 verification.missing，独立验证按 task.closeout.ready_parallel 调度。收尾 stage=finish，核对退出码、截断和所有必要结果。"
);

pub fn instructions() -> String {
    format!("{RULES}{OPERATIONS}")
}

pub fn startup(event: &Value, lead: bool) -> String {
    let mut msg = instructions();
    msg.push_str(if lead {
        "\n按授权分工，小改自行完成。多组写入先 plan，划分独占文件和验收范围，独立组同轮派出，统一验收。"
    } else {
        "\n仅处理分配范围和局部验收，不转派，不改他人文件。"
    });
    let recap = crate::history::recap(event);
    if !recap.is_empty() {
        msg.push('\n');
        msg.push_str(&recap);
    }
    msg
}

pub fn route_reason(tool: &str) -> &'static str {
    match tool {
        "Read" => "PWSH_POOL_ROUTE: ROUTE_REQUIRED 未执行。包括 .md 在内的受管源码请合并到 pwsh_pool read op=read_files，cwd 为根目录，files 为相对路径对象数组。真实拒绝须停止。",
        "Glob" | "Grep" => "PWSH_POOL_ROUTE: ROUTE_REQUIRED 未执行。列目录用 read op=inspect_files 配 dirs、globs，搜索用 search_files 配 paths、patterns。真实拒绝须停止。",
        "Bash" | "PowerShell" | "Monitor" => "PWSH_POOL_ROUTE: ROUTE_REQUIRED 未执行。查询用 read，非写入命令用 run。受管源码只用版本化编辑。权限拒绝即停。",
        _ => "PWSH_POOL_ROUTE: ROUTE_REQUIRED 未执行。目标不明先 edit op=preflight；受管源码用同连接 version → batch_edit，禁止脚本代写。保护配置或真实权限拒绝即停。",
    }
}

fn prepare(group: &str, input: &Value) -> Result<(String, Value), String> {
    let (tool, mut args) = crate::compact::expand(group, input)?;
    if tool == "check_call" {
        return Err("Nested check_call is not supported".into());
    }
    let watch = group == "wait" && (crate::background::enabled() || args["background"] == true);
    crate::compat::normalize(&tool, &mut args, watch);
    crate::runtime::validate(&tool, &args)?;
    crate::runtime::check_idle(&tool, &args)?;
    Ok((tool, args))
}

// No tool dispatch, file reads, task reservation, or permission grants.
pub fn check(a: &Value) -> Value {
    let target = a["target"].as_str().unwrap_or("");
    match prepare(target, &a["arguments"]) {
        Ok((tool, args)) => json!({"ok":true,"valid":true,"executed":false,
            "scope":"schema_and_idle_only","operation":tool,
            "consider":crate::advice::before(&tool, &args)}),
        Err(e) => json!({"ok":true,"valid":false,"executed":false,
            "diagnosis":{"code":if e.starts_with("PWSH_POOL_ROUTE") {"IDLE_WAIT"} else {"INVALID_ARGUMENT"},
            "next":e}}),
    }
}

pub fn before(event: &Value) -> Option<String> {
    let name = event["tool_name"]
        .as_str()?
        .strip_prefix("mcp__pwsh_pool__")?;
    if !matches!(name, "read" | "edit" | "run") {
        return None;
    }
    let input = &event["tool_input"];
    if matches!(input["op"].as_str(), Some("preflight" | "check_call")) {
        return None;
    }
    match prepare(name, input) {
        Ok((tool, args)) => crate::advice::before(&tool, &args),
        Err(e) => Some(format!(
            "POOL14 参数预检：{e}。只修正错项，不重交已执行的工作。"
        )),
    }
}
