# Everything 实机验收

`tests/live_host.py` 使用 Python 标准库，通过 localhost HTTP 调用真实 Everything
进程内的 MCP 插件。默认要求已安装的版本与 `Cargo.toml` 一致，版本不符时直接失败，避免把
旧插件的结果误算为新版本通过。

```powershell
python tests/live_host.py
```

要求 Everything 已完成索引，MCP 在 `127.0.0.1:8285` 启用；全局搜索检查需要当前
配置允许全局搜索。默认脚本不会更改 Everything 设置；`--auth-token-test` 会在
测试期间临时改动 `Plugins.ini` 并重启 UI 进程，结束时在 `finally` 中恢复原始文件。
可以通过 `--port` 修改端口，通过 `--expected-version 1.3.1` 对旧版执行同样的基线
检查。`--fixture-parent <目录>` 可把测试文件放进隔离实例已索引的专用目录。
`--journal-timeout <秒>` 控制日志事件等待时间（默认 75 秒，0 跳过），
`--everything-exe <路径>` 供鉴权用例定位 `Everything.exe`（默认
`C:\Program Files\Everything\Everything.exe`）。
大型正文索引建议使用独立实例验收设置开关，避免反复重建日常数据库。

脚本在仓库 `target/mcp-live-<随机标识>/fixtures` 下创建合成文件，默认最多等待 120 秒
让索引出现（大型数据库启动可用 `--index-timeout 300` 调整），再验证：

- 递归搜索、直接子项、计数、排除、排序及分页；
- UTF-8 中文/emoji、UTF-16 和行窗口读取；
- 合成敏感文件名、二进制、超大文件及目录的结构化拒绝；
- grep 三种输出模式、跳过统计和实际读取字节记账；
- 使用唯一目录标识限定范围的全局搜索；
- 24 次并发搜索、短超时后恢复及回调结果对应关系；
- legacy/modern 协议、JSON-RPC 信封、CORS 与冲突 HTTP 帧；
- HTTP/1.1 Keep-Alive 连接复用、chunked 请求体与 `Expect: 100-continue`；
- 变更日志未启用时的前置条件提示，或等待合成文件产生
  create/modify/rename/delete 日志事件（`--journal-timeout` 控制等待上限）；
- 显式 `--auth-token-test`：临时写入 `Plugins.ini` 的 `mcp_auth_token` 哈希并重启
  Everything UI，验证无令牌/错令牌 401 + `WWW-Authenticate: Bearer`、正确令牌 200 与
  `server_diagnostics.server.auth_enabled=true`、磁盘只留哈希，最后恢复原配置并重启。

内容索引设置专项：从插件设置页切换开关并保存，确认 `pending_enabled` 为目标值；
关闭选项窗口后等待 `pending_enabled=null`、`apply_error=null`，检查 INI 和
诊断的 `enabled` 一致，并重新执行搜索。测试结束必须恢复原开关值。（此流程依赖
选项窗口 UI，仍为手工验收，未纳入 `live_host.py`。）

结果保存在该目录的 `report.json`；`--output <路径>` 可指定报告路径。报告中的
`actual_version` 是真实握手结果。失败时退出码为 1，成功为 0。合成文件保留供复查。

这组检查不修改日志开关，不验证所有变更事件，也不自动退出 Everything。
安装后还应单独验证：开启日志时的创建/修改/重命名/删除事件、部分 HTTP 请求
仍连接时的卸载或退出、随后重新启动并查询成功。退出总耗时包含 Everything
数据库保存耗时，不能直接当成插件停止耗时。

多实例测试需使用 `-instance <名称> -config <独立 INI>`，独立端口、插件配置、
数据库和日志目录；仅索引测试目录。英文日志标签以真实宿主输出为准，
文件夹索引的移动可能表现为删除+创建。日志落盘有延迟，须等待后再判断。
