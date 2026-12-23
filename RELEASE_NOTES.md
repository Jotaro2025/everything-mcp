# v1.6.1 更新说明 / Release Notes

## 中文

- **MCP 协议与安全增强**：支持 `notifications/cancelled` 协同取消在途工具请求；新增可选的 `mcp_auth_token`（`Plugins.ini`）Bearer 鉴权（返回 `401 Unauthorized` + `WWW-Authenticate: Bearer`，`server_diagnostics` 回显 `auth_enabled`）；拒绝查询与读取路径中的 ADS / 设备命名空间 / UNC 直读拼写，token 改为哈希存储。
- **工具能力扩展**：新增 `folder_summary` 工具（按扩展名、文件/目录数、总大小与最新修改时间汇总目录）；`read_file` 新增 `char_offset` 支持超长单行分段读取；`search_in_folder` / `search_everywhere` 新增 `extension` 与 `accessed` 排序键。
- **排序修复**：`db_query_search2` 的 `fast_sort_only` 改为 `0`，修复 `extension` / `created` / `accessed` 排序忽略 `descending` 方向的问题。
- **性能与传输优化**：包含 `read_file_tail` 环形缓冲、`grep` 并行预取与 HTTP chunked / `Expect: 100-continue` 支持，并补充轻量性能回归测试。
- **文档同步**：更新 `README.md` 与 `README.en.md` 中关于 HTTP Keep-Alive、chunked、5 个 MCP 协议版本与鉴权边界的说明。

## English

- **MCP Protocol & Security**: Added `notifications/cancelled` cooperative cancellation for in-flight tool calls and optional `mcp_auth_token` (`Plugins.ini`) Bearer authentication (`401 Unauthorized` + `WWW-Authenticate: Bearer`, reflected as `auth_enabled` in `server_diagnostics`); rejected ADS / device-namespace / direct-UNC spellings in query and read paths, and stored tokens as hashes.
- **Tool Enhancements**: Added `folder_summary` (directory overview by extension, counts, total bytes, and newest modified time); added `char_offset` to `read_file` for paging overlong lines; added `extension` and `accessed` sort keys to `search_in_folder` / `search_everywhere`.
- **Sort fix**: Set `fast_sort_only` to `0` in `db_query_search2`, fixing `extension` / `created` / `accessed` sorts ignoring the `descending` direction.
- **Performance & Transport**: Includes `read_file_tail` ring buffer, `grep` parallel prefetch, HTTP chunked / `Expect: 100-continue`, and performance regression tests.
- **Docs**: Synced `README.md` and `README.en.md` with HTTP Keep-Alive, chunked encoding, all 5 MCP protocol versions, and auth configuration.

**Full Changelog**: https://github.com/Jotaro2025/everything-mcp/compare/v1.6.0...v1.6.1

---

# v1.6.0 更新说明 / Release Notes

## 中文

1.6.0 重点扩展 MCP 协议版本兼容性、结构化工具输出、传输层并发与连接复用能力，并新增 `read_file` 末尾行读取与 `grep` 扫描性能优化。完全向后兼容 1.4.x / 1.5.x 的配置与端口语义。

### 新增特性与优化

- **扩展 MCP 握手时代协议版本并支持 `structuredContent`。** 新增支持 `2025-03-26`、`2025-06-18` 与 `2025-11-25` 协议版本（连同 `2024-11-05` 与 `2026-07-28`，`server/discover` 共宣告 5 个受支持版本）。自 `2025-06-18` 起，`tools/call` 成功响应会在保留原 `content` 文本块的同时自动附带 `structuredContent` 对象，便于现代 MCP 客户端直接结构化消费。
- **支持 JSON-RPC 2.0 批量请求。** `POST /` 现可接收 JSON-RPC 2.0 批量请求数组（最多 64 条），逐条分发并合并返回响应数组；若批量中全为通知（notification），则按规范返回 `202 Accepted` 空体。
- **HTTP/1.1 Keep-Alive 与工作线程池。** 服务端改用可复用的连接工作线程池处理请求，支持 HTTP/1.1 Keep-Alive 连接复用（空闲等待上限 15 秒），减少高频工具调用时的 TCP 建连与线程创建开销。
- **`read_file` 新增 `tail_lines` 参数与读取预分配优化。** 新增可选参数 `tail_lines`（范围 `1..=4000`，受 128 KiB 输出预算限制），可直接读取文件末尾 N 行，且校验与 `start_line` 互斥；同时基于文件大小提示预分配读取缓冲区并避免额外整块拷贝。
- **`grep` 无上下文快速路径与字节级预过滤。** 当 `context_lines == 0` 时流式扫描文本行，无须构建行切片数组；对无行边界锚点（`^` / `$`）的正则启用整文件/原始字节预检，显著加快大目录低命中率搜索。

### 验证与交付

- 全量单元测试与 MCP 集成测试（含 96 项集成测试）全部通过。
- `cargo clippy --locked --all-targets -- -D warnings` 零告警通过。
- `cargo fmt --all -- --check` 格式检查通过。

### 安装

运行对应架构的 `everything-mcp-1.6.0-{x64,x86}-setup.exe`。安装器通过 Everything 官方 `-setup-plugin` 入口完成安装；卸载位于 Everything → 选项 → 插件。

---

## English

1.6.0 expands MCP protocol version compatibility, structured tool outputs, and HTTP transport concurrency/reuse, while adding tail reading in `read_file` and fast-path optimizations in `grep`. Fully backward-compatible with 1.4.x / 1.5.x configuration and port semantics.

### Features and Improvements

- **Expanded MCP protocol versions and `structuredContent` support.** Added support for `2025-03-26`, `2025-06-18`, and `2025-11-25` alongside `2024-11-05` and `2026-07-28` (all 5 advertised in `server/discover`). For `2025-06-18` and newer, successful `tools/call` responses include `structuredContent` while preserving `content` for backward compatibility.
- **JSON-RPC 2.0 batch requests.** `POST /` now handles JSON-RPC 2.0 request arrays (up to 64 items) and returns `202 Accepted` with an empty body when all items in a batch are notifications.
- **HTTP/1.1 Keep-Alive and worker thread pool.** Connections are served by a reusable worker pool with HTTP/1.1 Keep-Alive support (15s idle timeout), reducing TCP handshake and thread spawn overhead during rapid tool calls.
- **`tail_lines` in `read_file` and buffered pre-allocation.** Added `tail_lines` (`1..=4000`, bounded by the 128 KiB window budget, mutually exclusive with `start_line`) to read the last N lines directly, plus `size_hint`-based buffer pre-allocation.
- **`grep` fast paths.** Added a streaming zero-context scan path (`context_lines == 0`) and whole-buffer / raw-byte prefiltering for patterns without `^`/`$` anchors to skip non-matching files faster.

### Validation and Delivery

- All automated unit tests and 96 MCP integration tests passed (`cargo test --locked`).
- Formatting check (`cargo fmt --all -- --check`) and Clippy (`cargo clippy --locked --all-targets -- -D warnings`) clean.

### Install

Run `everything-mcp-1.6.0-{x64,x86}-setup.exe` for your architecture. It uses Everything's official `-setup-plugin` entry point. Uninstall via Everything → Options → Plugins.

**Full Changelog**: https://github.com/Jotaro2025/everything-mcp/compare/v1.5.0...v1.6.0
