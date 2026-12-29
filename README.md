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

接入后可先运行 `tools/list` 核对下面 18 个工具。安装 MCP 服务不会自动修改客户端的 Hook 或个人规则。

## 工具

| 工具 | 用途 |
| --- | --- |
| `read_files` | 按行号批量读取 UTF-8 文件片段 |
| `search_files` | 按字面量或行正则查找文本，返回可选上下文 |
| `inspect_files` | 一次请求组合目录、文件属性、片段和搜索结果 |
| `run_short` | 按命令特征选择直接执行、进程池或独立进程 |
| `start_long` | 启动非交互后台任务并返回任务 ID |
| `job` | 在同一连接中查看、等待或取消后台任务 |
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

- 源码编辑策略位于 [src/policy.rs](src/policy.rs)。发布版使用示例根目录 `E:/Workspaces/` 和 `D:/Workspaces/`，排除 `E:/Workspaces/tools`。示例项目 `E:/Workspaces/panel` 只允许符合规则的关联 PR 工作树。部署到其他目录时，请核对策略、工具描述和路径测试后重新编译。
- 命令工具使用启动服务的 Windows 账号权限。文件编辑策略不能限制任意 Shell 命令的全部效果。只连接可信客户端，保留客户端的权限控制。
- 快照版本和后台任务 ID 属于创建它们的连接。发现版本冲突时，先核对并发变更。若已提交但清理失败，保留回执并检查实际文件。
- 本仓库只提供原生 Rust 服务及其构建依赖。个人配置、业务项目和机器专用性能报告均不随仓库发布。
