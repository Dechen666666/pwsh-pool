# pwsh-pool

Windows 上的 Rust MCP stdio 服务。R4 的工具编排、权限提示、任务记录和统计都在同一个 Rust 可执行文件中实现，无需 Python 中间进程。服务，提供批量文件查询、PowerShell 与 Git Bash 命令池、带版本校验的源码编辑和并行任务分组。可连接支持 stdio 的 MCP 客户端，例如 Codex 和 Claude Code。

## 编译与测试

在 Windows 上安装 Rust MSVC 工具链和 Visual Studio C++ Build Tools，在仓库根目录执行以下命令。

```powershell
cargo test --locked
cargo build --release --locked
```

输出文件为 `target\release\pwsh-pool.exe`。仓库根目录的 `worker.ps1` 和 `isolated.ps1` 会在编译时嵌入程序，构建后无需单独部署脚本。工具通过标准输入输出交换逐行 JSON-RPC 消息。

## 启动前检查

| 功能 | 依赖或默认位置 |
| --- | --- |
| PowerShell | `C:\Program Files\PowerShell\7\pwsh.exe` |
| Git 与 Bash | `C:\Program Files\Git\cmd\git.exe` 和 `C:\Program Files\Git\usr\bin\bash.exe` |
| 正则搜索 | `%USERPROFILE%\AppData\Local\Microsoft\WinGet\Links\rg.exe` |
| 编辑 Python 源码 | 将环境变量 `PWSH_POOL_PYTHON` 指向可信的 Python 解释器绝对路径，供隔离语法检查使用 |

以下配置以支持 `mcpServers` 的客户端为例。请先将示例路径替换为实际可执行文件地址。

```json
{
  "mcpServers": {
    "pwsh_pool": {
      "command": "C:\\Tools\\pwsh-pool.exe",
      "args": []
    }
  }
}
```

无参数启动默认显示 8 个精简入口，使用 `--classic` 显示下列 21 个原始工具。已有 `codex` 和 `claude` 角色参数保留原始工具名，需要精简时追加 `--compact`。Hook 进程使用精简模式时也要在 `--route claude`、`--route query` 或 `--route source` 后追加 `--compact`，并将客户端匹配器和个人规则同步到实际工具名。安装程序不会修改客户端配置。

## 工具

| 工具 | 用途 |
| --- | --- |
| `read_files` | 按行号批量读取 UTF-8 文件片段 |
| `search_files` | 按字面量或行正则查找文本，返回可选上下文 |
| `inspect_files` | 一次请求组合目录、文件属性、片段和搜索结果 |
| `run_short` | 按命令特征选择直接执行、进程池或独立进程 |
| `run_batch` | 并行提交独立短命令，按输入顺序获取结果 |
| `cancel_job` | 用原连接中的任务 ID 请求取消 |
| `start_long` | 启动非交互后台任务并返回任务 ID |
| `job` | 在同一连接中查看、等待、取消任务或检索日志 |
| `wait_for` | 等待任务结束、文件出现、日志命中或进程退出，任一条件满足即返回 |
| `edit_snapshot` | 记录目标源码和版本，支持一起查询参考文件 |
| `batch_edit` | 使用快照版本批量应用精确替换并验证回读 |
| `plan_tasks` | 按文件归属、共享输出和工作量分组，不启动代理 |
| `graph_lookup` | 查询项目图谱中的符号、同名候选和静态关系 |
| `context_pack` | 获取带行号的源码片段、覆盖和遗漏提示，可选符号概览 |
| `parallel_batch` | 合并独立的只读任务，并发执行与去重 |
| `execute_pipeline` | 按依赖顺序查询，支持从搜索命中提取片段 |
| `edit_and_check` | 在版本校验后提交编辑，再运行一项限定范围的检查 |
| `collect_jobs` | 在给定等待预算内收取多个任务的结果 |
| `session_stats` | 统计本连接调用、耗时、结果状态及合并的请求数 |
| `change_impact` | 估算影响范围和验证缺口，返回候选测试，不执行测试 |
| `task_state` | 跨客户端记录验收条件、已验证事项和短摘要，写入时核对版本 |

例如，在 `inspect_files` 中同时查看构建配置和入口函数，可以传入以下参数。

```json
{
  "cwd": "E:/Workspaces/pwsh-pool",
  "files": [{"path": "Cargo.toml", "start": 1, "end": 8}],
  "patterns": ["fn main("],
  "globs": ["*.rs"],
  "base": "src"
}
```

## 读后编辑与并行执行

同一连接中，直接调用 `read_files` 或 `inspect_files` 并指定 `files` 时，若根目录是允许编辑的 Git 工作树，且文件均符合编辑策略，结果可附带顶层 `version`。核对片段后可把它传给 `batch_edit` 或 `edit_and_check`。只有 `files` 的目标受版本保护，目录、搜索命中和其他参考项不在其中。每批最多 24 个不同的文件，每个最多 512 KiB，合计最多 4 MiB。版本最长保留 15 分钟，可能因容量回收提前失效。切片外的改动也会使提交失败。创建文件、缺少版本或需要重新核实时使用 `edit_snapshot`。

对同一工作目录下已经授权的独立命令，一次提交最多四项。先校验参数，再由各工作线程按原有资源名额执行，结果的 `results` 按输入顺序排列。单项运行失败不会撤销其他任务。检查每项的状态、退出码和日志，仅对未完成项使用原 `job_id` 等待。不要重交整批。

```json
{"op":"run_batch","cwd":"E:/Workspaces/demo","commands":[{"command":"git status --short"},{"command":"Get-Location","shell":"powershell","timeout_ms":5000}]}
```

安装策略的可选 `memory_roots` 仅接受明确指定、末级名为 `memory` 或 `memories` 的绝对路径。使用该目录或其子目录作为 `cwd`，在直接读取请求中用 `files` 指定普通 Markdown 文件。此例外不授予目录枚举、搜索和编辑权限。默认列表为空。单文件直接预览最多 32,768 个字符。截断后检查 `next_start`、`next_file_index` 和提示信息，参数错误按字段路径修正。

## 任务、等待和日志

1. **提交一次**。短命令用 `run_short`。原有 `timeout_ms` 现在限制前台等待时间，到点返回 `job_id` 和 `promoted:true`，命令继续执行。需要硬超时时请指定 `background_timeout_s`。已知长任务直接用 `start_long` 和 `timeout_s`。两者默认运行上限 600 秒，最多 3600 秒，从获得名额开始计算。具有长任务特征且未传 `timeout_ms` 的命令仍可直接后台执行。
2. **按 ID 等待**。每连接默认有两个短命令名额和两个后台名额。全机默认有四个交互、四个轻任务和两个重任务名额。命令分类检查可执行程序及常见包装器，动态脚本可能无法识别。Godot 任务按 `cwd` 所属 Git 工作树互斥，未找到 Git 根目录时按 `cwd` 互斥。执行目标由其他参数指定时请将 `cwd` 设为目标工作树。运行中转后台会在取得后台名额后释放交互名额，期间保持原名额，不重启命令。排队时 `running:true`、`queued:true`，`queue_position` 仅表示本连接同类同资源队列中的位置。排队时间不计入运行上限。表内最多 64 项，满时优先回收已完成记录，完成记录最多保留约 10 分钟。
3. **等待条件**。`job`、`collect_jobs`、`wait_for` 的 `wait_ms` 上限为 120000 毫秒。请确保客户端请求超时留有余量。多个条件共享同一截止时间。传 `cwd` 和相对 `file` 可等待文件出现，传 `pid` 可等待进程退出。示例同时等待任务结束和日志出现关键字。

```json
{"job_id":"<id>","log":{"job_id":"<id>","stream":"stdout","search":"ready"},"wait_ms":60000}
```

4. **检查证据**。条件满足后检查 `event` 和退出码。等待到期不会结束任务。取消仅针对自己的任务，精简模式使用 `run` 和 `{"op":"cancel_job","job_id":"<id>"}`。原始 `job` 继续兼容 `action:"cancel"`。退出码为零但预览截断时，`collect_jobs` 会区分 `ok` 和 `verified`，请按需补读。每个输出流预览最多 16 KiB，超长保留首尾。更长的内容写入独占临时文件，关闭自动删除。每流最多保存前 8 MiB，超限仍更新预览尾部。PowerShell 池另有 65536 行和每流 8388608 个 UTF-16 码元的上限。池中命令可在返回结果后检索，需实时看日志时用 `start_long`。

```json
{"job_id":"<id>","action":"log","stream":"stderr","offset":0,"length":4096,"search":"error"}
```

日志按去除控制序列后的 UTF-8 字节计数，续读传 `next_offset` 并省略 `search`。`has_more` 表示还有下一页，日志页的 `truncated` 表示内容存在缺失。日志可能含有业务数据，避免输出凭据。普通 stdio 连接断开会清理子进程树。

`wait_for` 等文件时可传 `newer_than_ms`（Unix 毫秒时间戳，文件修改时间必须严格晚于该值）与 `stable_ms`（大小和修改时间保持不变的毫秒数）。观察到期返回 `matched:false`、`timed_out:true`，请求本身成功。任务完成事件附带每流最后 1024 个字符。要避免轮询重复输出，首次 `job` 传 `cursor:{}`，下次原样带回响应中的 `cursor`。每个读取者独立使用游标，检查 `has_more` 分流续读。

## 精简调用

- `--compact` 通过 `op` 选择原工具，其他字段与原参数同级。例如向 `run` 传入 `{"op":"run_short","cwd":"E:/Workspaces/demo","command":"git status --short"}`。每个入口只允许本组操作，展开后仍校验完整参数。
- `read` 包含读搜、上下文和组合查询，`run` 包含单条命令、批量命令和取消操作，只读的 `wait` 包含任务、日志和条件等待，`edit` 包含快照、编辑和编辑后检查，`graph` 包含图谱和影响分析。`plan`、`task`、`stats` 直接使用原有参数。
- 多个代理共用连接时，用稳定的 `agent_id` 或 MCP 的 `params._meta.agent_id` 区分读取记录。Claude 的 PreToolUse 路由会在事件提供代理 ID 时返回 `updatedInput`，不改变授权决定。客户端需为读取工具匹配该 Hook。无身份的重复读取只提示，明确身份的重复读取仍需提供 `focus_reason`。测试预约跨代理共享。
- `inspect_files` 传 `compact:true` 时目录仅列路径，目录名以斜线结尾。缺少目录、元数据路径或搜索起点时可保留其他结果。检查 `partial`、`errors` 和退出码。越权路径仍拒绝。
- Git 只读快捷路径保留系统、全局和仓库配置，包括换行、忽略和 LFS 规则。本次进程关闭 fsmonitor、未跟踪缓存、Hook、外部 diff 和 textconv，使用 `core.quotePath=false`。仓库过滤器可能执行外部程序，请只在已信任的仓库运行。
- 受保护的编辑流程支持普通复合业务名及 `.gdshaderinc`、`.tscn`、`.tres`、`.md`。敏感配置和代理指令文件仍受限。文件名检查无法识别普通文件中的敏感内容。

## 可选的本地常驻模式

默认关闭。使用 `--broker-client codex` 或 `--broker-client claude` 按需启动，也可以用 `--broker` 在前台单独运行。客户端通过环境变量 `PWSH_POOL_BROKER_SESSION` 提供每个会话独有的随机 UUID v4。重连需保留相同值、角色、程序路径、工作目录、登录身份和允许的运行环境。不要把该值写入仓库。使用 `--broker-close codex` 或 `--broker-close claude` 关闭相应的空闲会话。

仅限本机同一用户，管道双向核验对端进程。每个实例最多保留十二个隔离的原生 worker，每个会话按 JSON-RPC ID 并发转发最多 32 个请求，断开后最多保留 70 分钟。自动实例在无会话约 5 秒后退出。存活的 worker 可以在重连后继续查询任务，丢失的回复不会自动重放。若实例或 worker 已退出，新连接会提示 `fresh`，旧任务和编辑版本无法恢复。依赖客户端进程树的宿主可能在关闭时一并终止常驻实例。该模式不会安装系统服务，也不会跨版本迁移运行中的任务。

## R4 可选功能

### 通用自动图谱

Codex 和 Claude Code 连接同一个版本的 MCP 服务后，可以直接给 `graph_lookup` 传绝对 `cwd` 和 `query`。服务优先识别 Git 工作树，也能识别 Cargo、Node.js、Python、Godot 等项目标记。通过本机 Graphify CLI 的 `extract --code-only` 构图，供 `context_pack`、`change_impact` 和组合查询复用。

需要本机安装 Graphify。若未自动发现，设置 `PWSH_POOL_GRAPHIFY` 为可信的可执行文件绝对路径。首次查询可在后台构图，也可用 `pwsh-pool.exe --index` 预热。验证成功的批量编辑会触发后台刷新，外部编辑在下一次访问图谱时检查。各工作树的本地缓存相互隔离，同一工作树由多进程共享。缓存可能包含源码信息，不应上传。设置 `PWSH_POOL_AUTO_GRAPH=0` 可关闭通用自动图谱。

详见 [Graphify 使用说明与隐私边界](GRAPHIFY.md)。静态关系仅供定位，关键行为仍需核对源码。

### 专用 Godot 模式与其他工具

- 在启动服务前设置 `PWSH_POOL_PROJECT_ROOT` 为项目根目录的绝对路径。Godot 源码目录为 `game/`，默认读取 `build/graphify-out/graph.json`。可通过 `PWSH_POOL_GRAPH_PATH` 指定图文件绝对路径。没有可用图时采用内置静态解析。静态候选可能漏掉动态调用，必须核对关键代码。
- 需要外部索引时，将 `PWSH_POOL_GRAPHIFY` 指向可信的 Graphify 可执行文件。服务在临时副本上使用 `update --no-cluster`，校验后只更新内存缓存。保留项目原图。外部提供程序的安装和运行环境由使用者管理。
- `--symbols` 启动单独的只读符号 MCP 服务，提供 `get_symbols_overview`、`find_symbol` 和 `find_referencing_symbols`。默认使用同目录静态候选。设置 `PWSH_POOL_SERENA`、`PWSH_POOL_GODOT` 两个可信可执行文件的绝对路径可启用外部 Serena 与无界面 Godot 语言服务。查询使用同目录脚本的隔离副本，不加载用户工程的编辑器配置。主服务也能通过 `context_pack` 的 `symbols` 选项调用该能力。
- `--assist` 从标准输入接收单个 Hook 事件，返回可选的技能建议和验证范围提示。技能本身不随仓库分发。主服务可使用 `codex` 参数切换任务记录中的技能命名。客户端需要单独选择是否接入 Hook。
- `task_state` 在本地应用数据目录的 `pwsh-pool/tasks.sqlite3` 保存任务摘要。相同工作目录和任务标识可跨进程读取。首次定义传 `revision=0`，后续修改沿用当前版本。最后一次写入七天后过期，访问时清理。仅保存非敏感的简短事实，不传命令、对话、源码或凭据。记录反映调用方提供的证据，环境变化时应显式失效。
- `plan_tasks` 支持 `depends_on`、`interfaces` 和 `status`。有依赖时只分派 `ready` 中的任务。对 `running` 结果使用原有任务 ID 等待，对 `partial` 查看缺口。诊断建议不自动重放写入。

## 工作区与权限

- 源码编辑策略位于 [src/policy.rs](src/policy.rs)。未配置时使用示例工作根。部署前为服务和各 Hook 指定同一份可信的 `PWSH_POOL_POLICY_FILE`。文件必须位于 Git 工作树之外，使用本机 JSON 文件绝对路径，不会从项目自动加载。格式或字段错误会终止启动。修改后新进程生效。
- 命令工具使用启动服务的 Windows 账号权限。文件编辑策略不能限制任意 Shell 命令的全部效果。只连接可信客户端，保留客户端的权限控制。
- 快照版本和后台任务 ID 属于创建它们的连接。发现版本冲突时，先核对并发变更。若已提交但清理失败，保留回执并检查实际文件。
- 本仓库只提供原生 Rust 服务及其构建依赖。个人配置、业务项目和机器专用性能报告均不随仓库发布。

### 本机策略示例

```json
{
  "roots": ["E:/Workspaces", "D:/Workspaces"],
  "exclude": ["E:/Workspaces/tools"],
  "linked_worktrees": ["E:/Workspaces/panel"],
  "deny_files": ["generated.gd"],
  "heavy": 2, "light": 4, "interactive": 4, "local": 2
}
```

策略中的目录列表替换示例值。仅允许编辑 `roots` 下的 Git 工作树。`exclude` 排除指定目录和子目录，`linked_worktrees` 仅允许合规的关联 PR 工作树，`deny_files` 追加禁止编辑的文件名。内置敏感路径、指令、扩展名与路径检查继续生效。四类数值范围 1 至 16，建议同一台机器使用相同名额。旧进程不会参与新版本的全部调度限制。

### Windows 负载验收

单独运行 `cargo test --locked --test protocol foreground_latency_under_saturation -- --ignored --nocapture`。三个已预热的服务连接共享四个长任务，分别发起 30 条短查询。测试要求 90 个结果均成功，按最近秩计算的 P95 不超过 300 毫秒。该测试依赖机器负载，默认单测不启用。
