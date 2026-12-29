# Automatic Graphify integration

Both Codex and Claude Code can use the same Windows MCP executable. No client-specific database or access token is needed by this feature. Install the Graphify command-line tool locally (tested with graphifyy 0.9.137). The Rust service looks for the uv installation or a user-local installation. To select another installation, set `PWSH_POOL_GRAPHIFY` to a trusted absolute path to graphify.exe in the MCP server environment.

## Query a workspace

Pass an absolute `cwd` and a symbol to `graph_lookup`. For example:

```json
{"cwd":"D:/Workspaces/example","query":"discover","scope":"src"}
```

When cwd is omitted, the configured project or the directory where the process started is used. Pass the workspace explicitly when a desktop client launches MCP servers in unrelated directories. A scoped `context_pack` confirms candidates against source lines. Use `change_impact` from the project root. Static edges can be incomplete, especially for generated and dynamic code.

The nearest Git worktree takes precedence. Without Git, common markers such as Cargo.toml, package.json, pyproject.toml and project.godot identify a project. An explicitly configured game workspace retains the dedicated Godot path. The generic integration does not require a new project entry in a personal config file.

For optional prewarming or troubleshooting, run the following from a trusted workspace:

```powershell
pwsh-pool.exe --index
pwsh-pool.exe --index D:\Workspaces\example
```

The command prints counts only. It waits for extraction. Normal MCP calls use bounded waits, so an initial context query can fall back to textual search. A subsequent query can use the finished graph.

## Refresh and privacy

- On graph access, the service checks source names, sizes, creation times and modification times. A verified edit requests background refresh. External edits are detected on demand, without a permanent watcher. A change that preserves every metadata field can escape detection.
- A single writer per workspace publishes via atomic rename. Concurrent processes reuse the published graph. Each worktree has a separate local cache. A build interrupted by a source change does not replace the last published result.
- The temporary input mirror contains allowlisted source types. Hidden entries, sensitive names, reparse points, dependency trees and build outputs are excluded. Git filters ignored untracked files. Existing tracked sources may contain private content. Only use trusted workspaces and a trusted extractor.
- Graphify runs in local code-only mode with a persistent per-workspace extraction cache. The mirror is rebuilt for a changed workspace. Graphify decides which files require AST extraction. No model prompt, API key or remote upload is needed. Do not commit, sync or share the cache. Cached data can contain local identifiers and code.
- `PWSH_POOL_GRAPH_CACHE` can point to a private local directory outside repositories. The default is under the current user's Local AppData. Set `PWSH_POOL_AUTO_GRAPH=0` to disable automatic discovery. Existing explicit Godot integration has its own configuration.
- Test the optional integration with `cargo test --locked --release --test graphify_cli -- --ignored`. This starts separate processes and uses disposable synthetic Rust and Python projects.
