# pwsh-pool

Windows 上的 Rust MCP stdio 服务，提供批量文件查询、PowerShell 与 Git Bash 命令池、带版本校验的源码编辑和并行任务分组。可连接支持 stdio 的 MCP 客户端，例如 Codex 和 Claude Code。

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

接入后可先运行 `tools/list` 核对下面 9 个工具。安装 MCP 服务不会自动修改客户端的 Hook 或个人规则。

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

## 工作区与权限

- 源码编辑策略位于 [src/policy.rs](src/policy.rs)。发布版使用示例根目录 `E:/Workspaces/` 和 `D:/Workspaces/`，排除 `E:/Workspaces/tools`。示例项目 `E:/Workspaces/panel` 只允许符合规则的关联 PR 工作树。部署到其他目录时，请核对策略、工具描述和路径测试后重新编译。
- 命令工具使用启动服务的 Windows 账号权限。文件编辑策略不能限制任意 Shell 命令的全部效果。只连接可信客户端，保留客户端的权限控制。
- 快照版本和后台任务 ID 属于创建它们的连接。发现版本冲突时，先核对并发变更。若已提交但清理失败，保留回执并检查实际文件。
- 本仓库只提供原生 Rust 服务及其构建依赖。上层 Python 编排、个人配置、业务项目和机器专用性能报告均不随仓库发布。
