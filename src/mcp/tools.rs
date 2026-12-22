//! tools.rs — 工具实现
//!
//! 把 JSON-RPC 调用分发到具体逻辑，调用插件搜索层。
//! 入参先过 `validate` 规范化/校验：错误消息带范例，LLM 客户端拿到
//! INVALID_PARAMS 就能一次改对，不会带着坏参数盲目重试。

use serde_json::{json, Value};

use crate::mcp::protocol::{GlobalSearchMode, INVALID_PARAMS};
use crate::mcp::validate;
use crate::plugin;

/// 工具调用返回：（content 数组, is_error）
/// MCP 协议要求工具调用结果以 `content` 数组返回，每项是 `{type, text}`。
pub type ToolOutput = (Value, bool);

/// 取 folder 参数：必须存在，且规范化后是合法绝对路径。
fn require_folder(args: &Value) -> Result<String, (i32, String)> {
    let raw = args
        .get("folder")
        .and_then(Value::as_str)
        .ok_or((INVALID_PARAMS, validate::MISSING_FOLDER_MSG.to_string()))?;
    validate::normalize_folder(raw).map_err(|e| (INVALID_PARAMS, e))
}

/// 取 pattern 参数：可缺省（空 = 列出全部），但不能含控制字符。
/// shell  globstar 前缀（`**/`、`**\`、`./`）在这里翻译成 Everything 语义。
fn pattern_arg(args: &Value) -> Result<String, (i32, String)> {
    let raw = match args.get("pattern") {
        None | Some(Value::Null) => "",
        Some(Value::String(s)) => s,
        Some(_) => return Err((INVALID_PARAMS, "'pattern' must be a string".into())),
    };
    let p = validate::validate_pattern(raw).map_err(|e| (INVALID_PARAMS, e))?;
    let p = validate::translate_globstar(&p);
    Ok(validate::translate_syntax_aliases(&p))
}

/// 取 exclude 参数：字符串或字符串数组，每项作为一条 Everything NOT 项。
///
/// 仓库噪声（`.git` / `obj` / `node_modules` / `target`）不该进搜索结果 ——
/// 评测里 `*.cs` 前 50 条被 `obj\...` 占满、count 656 含生成代码，都是这个。
/// 调用方可以逐项写 `!term`（pattern 里），也可以用这个参数显式排除。
///
/// 每项过 [`validate::normalize_exclude_term`]：折叠重复反斜杠，否则
/// `\\target\\` 这种转义失误会静默不生效（见该函数的注释与实测数据）。
///
/// 字符串形式若形如 `[...]`，按字符串化的 JSON 数组就地展开 —— 客户端把
/// 参数块按纯文本转发时，数组写法会整串落进 String 分支（见
/// [`expand_stringified_exclude`] 的注释与实测数据）。
fn exclude_arg(args: &Value) -> Result<Vec<String>, (i32, String)> {
    let mut raw_terms: Vec<String> = Vec::new();
    match args.get("exclude") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) => raw_terms.extend(expand_stringified_exclude(s)?),
        Some(Value::Array(arr)) => {
            for v in arr {
                match v.as_str() {
                    Some(s) => raw_terms.push(s.to_string()),
                    None => {
                        return Err((
                            INVALID_PARAMS,
                            format!("every item of 'exclude' must be a string; received {}", v),
                        ))
                    }
                }
            }
        }
        Some(v) => {
            return Err((
                INVALID_PARAMS,
                format!(
                    "'exclude' must be a string or an array of strings; received {}",
                    v
                ),
            ))
        }
    }

    // DoS 上限：条数、单条长度与总长度都封顶（见
    // validate::MAX_INPUT_BYTES）。exclude 每项都会拼进 Everything
    // 查询串，几百项或几十 KiB 没有合法用途。
    const MAX_EXCLUDE_TERMS: usize = 256;
    if raw_terms.len() > MAX_EXCLUDE_TERMS {
        return Err((
            INVALID_PARAMS,
            format!(
                "'exclude' has too many items: {} (limit {})",
                raw_terms.len(),
                MAX_EXCLUDE_TERMS
            ),
        ));
    }
    let mut terms = Vec::with_capacity(raw_terms.len());
    let mut total_bytes = 0usize;
    for t in &raw_terms {
        let t = t.trim();
        if t.is_empty() {
            continue;
        }
        validate::check_input_len("exclude", t).map_err(|e| (INVALID_PARAMS, e))?;
        total_bytes = total_bytes.saturating_add(t.len());
        if total_bytes > validate::MAX_INPUT_BYTES {
            return Err((
                INVALID_PARAMS,
                format!(
                    "'exclude' is too long in total: over {} bytes — narrow the search instead",
                    validate::MAX_INPUT_BYTES
                ),
            ));
        }
        if t.chars().any(|c| c.is_control()) {
            return Err((
                INVALID_PARAMS,
                format!(
                    "'exclude' must not contain control characters; received {:?}",
                    t
                ),
            ));
        }
        terms.push(validate::normalize_exclude_term(t));
    }
    Ok(terms)
}

/// 字符串形式的 exclude 若形如 `[...]`，按"字符串化的 JSON 数组"就地展开。
///
/// 实测（2026-09）：客户端把 `<parameter>` 块按纯文本转发，`string|array`
/// 联合类型的数组写法不解析成 JSON 数组，整串落进 String 分支。整串当一个
/// NOT 词时，引号/逗号/方括号成了 Everything 查询里的字面量：多项时恒
/// 0 命中（假"无匹配"，open-vetta 会话的 custom-auth 确认搜索就这么废掉
/// 的），单项时排除整个静默失效（candidates 与不传完全相同）。
///
/// 形如 `[...]` 且能解析成字符串数组的就地展开 —— 无歧义的书写错误就地
/// 原谅，与 [`validate::normalize_exclude_term`] 同一哲学；形似数组却解析
/// 失败的显式报错，不再静默放过（静默失效正是要修的病）。
///
/// **弃用计划**：这是给「按纯文本转发参数块」的缺陷客户端的兼容层，
/// 不是长期 API。1.2.4 已把 tools/list 的 schema 收紧为纯数组（新客户端
/// 不会再触发 String 分支），但老会话/旧客户端短期内仍会踩进来 —— 移除
/// 前需要一段观察期：若连续两个 minor 版本（≥1.4）都没有真实复现（搜索
/// 统计与 exclude 相关的报错为零），删掉 [`expand_stringified_exclude`]，
/// String 分支改回单 NOT 词原样传递。
fn expand_stringified_exclude(s: &str) -> Result<Vec<String>, (i32, String)> {
    let t = s.trim();
    if !(t.starts_with('[') && t.ends_with(']')) {
        return Ok(vec![s.to_string()]);
    }
    let items: Vec<Value> = serde_json::from_str(t).map_err(|e| {
        (
            INVALID_PARAMS,
            format!(
                "'exclude' looks like a stringified JSON array but does not parse ({e}); pass an array of strings instead; received {s:?}"
            ),
        )
    })?;
    let mut out = Vec::with_capacity(items.len());
    for v in items {
        match v.as_str() {
            Some(item) => out.push(item.to_string()),
            None => {
                return Err((
                    INVALID_PARAMS,
                    format!("every item of 'exclude' must be a string; received {}", v),
                ))
            }
        }
    }
    Ok(out)
}

/// 把 pattern 包成 Everything 的 `regex:` 搜索函数项。
///
/// 正则不能用 `db_query_search2` 的 match_regex 开关表达：那会把整条搜索串
/// （含我们前置的文件夹路径前缀）当成一个正则编译，路径里的 `\s`、`\.` 之类
/// 让结果恒为 0（实测）。`regex:` 只作用于紧跟其后的这一项，与文件夹前缀天然
/// 共存。空 pattern 或未开正则时原样返回。
fn regex_term(pattern: &str, match_regex: bool) -> String {
    if match_regex && !pattern.is_empty() {
        format!("regex:{}", pattern)
    } else {
        pattern.to_string()
    }
}

/// 把 pattern 与 exclude 项拼成最终 Everything 搜索词。
///
/// exclude 每项变成 NOT 项（`!term`）—— 与评测建议的
/// `ext:cs !\obj\ !\.git\` 同形。pattern 为空时只留排除项。
fn combine_query(pattern: &str, excludes: &[String]) -> String {
    let mut out = String::new();
    if !pattern.is_empty() {
        out.push_str(pattern);
    }
    for e in excludes {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push('!');
        out.push_str(e);
    }
    out
}

/// 取非负整数参数：缺省用默认值；类型不符（负数/小数/字符串）报 INVALID_PARAMS。
fn u64_arg(args: &Value, key: &str, default: u64) -> Result<u64, (i32, String)> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v.as_u64().ok_or((
            INVALID_PARAMS,
            format!("'{}' must be a non-negative integer; received {}", key, v),
        )),
    }
}

/// 取带 usize 上界校验的非负整数参数。
///
/// 与 `u64_arg(...)? as usize` 的区别：发布的是 x86/x64 双架构，x86 的
/// `usize` 是 32 位 —— 传 2^32 会被 `as usize` 静默截断成 0（调用方以为
/// 在翻第 N 页，实际拿到第 0 页）。这里先按 u64 完成范围校验再收窄。
fn usize_arg(args: &Value, key: &str, default: u64, max: u64) -> Result<usize, (i32, String)> {
    let v = u64_arg(args, key, default)?;
    if v > max {
        return Err((
            INVALID_PARAMS,
            format!("'{}' must be between 0 and {}; received {}", key, max, v),
        ));
    }
    Ok(v as usize)
}

/// `timeout_ms` 的服务端上限。
///
/// 一次搜索在等待期间持有全局 `HOST_LOCK` 与共享 query 对象的使用权 ——
/// 客户端传 49 天就能把整个搜索子系统锁到进程重启（默认值只有 10 秒）。
/// 上限 60 秒：本地索引查询正常在秒级完成，60 秒已覆盖慢速/离线
/// 网络共享的等待；再长只会让单个请求长期占住共享查询锁与重型
/// 工具并发名额（见 dispatch 的信号量）。
/// 注意 tools/list 的 schema 描述（protocol.rs）必须同步此值。
pub const MAX_TIMEOUT_MS: u32 = 60_000;

/// 取 `timeout_ms`：必须是 1..=MAX_TIMEOUT_MS 的整数。
///
/// 原先三处都是 `u64_arg(...)? as u32` —— 传 4294967296（2^32）截断成 0，
/// 等待循环一次都不跑，调用方拿到 "search timeout after 0 ms" 这种毫无线索的
/// 错误；0 同理（等价于立刻放弃），也按写错处理。这类「坏值静默变形」与
/// exclude 的重复反斜杠是同一类毛病，一律改成带范围的显式校验。
fn timeout_arg(args: &Value, default: u32) -> Result<u32, (i32, String)> {
    let v = u64_arg(args, "timeout_ms", default as u64)?;
    if v == 0 || v > MAX_TIMEOUT_MS as u64 {
        return Err((
            INVALID_PARAMS,
            format!(
                "'timeout_ms' must be between 1 and {}; received {} (the cap keeps one search from holding the shared Everything query lock indefinitely)",
                MAX_TIMEOUT_MS, v
            ),
        ));
    }
    Ok(v as u32)
}

/// 目录可用性软信号：文件夹看起来不对劲时给一句话，正常时 None。
///
/// 为什么是软信号而不是报错：搜不到东西可能是「路径写错」，也可能是「网络共享
/// 没加进 Everything 的索引」或「共享当前离线」—— 后两种是合法用法（本插件的
/// NAS 场景正是它），报错会把它们误判成参数错误。所以结果照常返回，只在响应里
/// 附一句 `folder_warning` 让调用方分得清。
///
/// **只在结果为空时才调用**（调用方负责）：一是正常路径上不做多余的磁盘探测，
/// 二是探测本身对离线共享可能阻塞到 SMB 超时 —— 那种代价只该付在「反正什么
/// 都没搜到」的调用上。
///
/// UNC 文件夹不做 metadata 探测：folder 是调用方拼的任意字符串，
/// 对 `\\evil\share` 做 stat 会触发 SMB 连接与本机凭据协商
/// （NTLM 中继/凭据泄漏面），与 read_file 拒绝 UNC 同一口径。
/// 已索引共享的搜索本身只查索引、不连共享，不受影响；这里只
/// 给一句不触网的通用提示。
fn folder_warning(folder: &str) -> Option<String> {
    if folder.starts_with(r"\\") {
        return Some(format!(
            "{:?} returned no results — a network share returns 0 results until it is added in Everything > Tools > Options > Indexes > Folders, and an offline share looks the same; check the path and the share",
            folder
        ));
    }
    match std::fs::metadata(folder) {
        Ok(m) if m.is_dir() => None,
        Ok(_) => Some(format!(
            "{:?} is a file, not a folder — nothing can be listed or searched under it; use read_file for its contents",
            folder
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(format!(
            "{:?} does not exist on this machine (or its drive/share is offline), so the empty result is expected — check the path. A network share also returns 0 results until it is added in Everything > Tools > Options > Indexes > Folders",
            folder
        )),
        Err(e) => Some(format!(
            "{:?} could not be accessed ({}), so the result may be incomplete — for a network share this usually means it is offline",
            folder, e
        )),
    }
}

/// 取布尔参数：缺省用默认值。
///
/// 只接受真正的 JSON 布尔 —— 字符串 `"false"` 会被 `Value::as_bool` 拒掉并报错。
/// 这样 LLM 把布尔写成字符串时能立刻收到带范例的错误，而不是被当成真值。
fn bool_arg(args: &Value, key: &str, default: bool) -> Result<bool, (i32, String)> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(v) => Err((
            INVALID_PARAMS,
            format!(
                "'{}' must be a boolean (true or false); received {}",
                key, v
            ),
        )),
    }
}

/// 取排序键参数：缺省按名字升序；未知取值报错并列出合法值。
fn sort_arg(args: &Value) -> Result<plugin::search::SortKey, (i32, String)> {
    let raw = match args.get("sort") {
        None | Some(Value::Null) => return Ok(plugin::search::SortKey::Name),
        Some(Value::String(s)) => s.as_str(),
        Some(v) => {
            return Err((
                INVALID_PARAMS,
                format!("'sort' must be a string; received {}", v),
            ))
        }
    };
    plugin::search::SortKey::parse(raw).ok_or((
        INVALID_PARAMS,
        format!(
            "'sort' must be one of name|path|size|modified|created; received {:?}",
            raw
        ),
    ))
}

/// `index_changes` 的默认返回条数。
const INDEX_CHANGES_DEFAULT: u64 = 50;

/// `index_changes` 的返回条数上限。日志一行一条，2000 条已是很长的排查
/// 历史；再加限是为了不让一次调用把整天的日志啃穿。
const INDEX_CHANGES_LIMIT: u64 = 2000;

/// 三个搜索类工具共用的结果窗口上限（1..=2000）。`0` 一律是写错，不是「不限」。
///
/// 为什么开这么宽（原先是 500）：本服务是本地回环，实测一次调用有约 50 ms 的
/// **固定**成本（提交查询 → 等 Everything → marshal 到主线程），而每条结果的
/// 边际成本可以忽略 —— 窗口从 50 条放大到 2000 条，耗时只从 50 ms 涨到 53 ms。
/// 更关键的是翻页要**重新提交一次查询**（每页都走 `submit_query`），所以小窗口
/// 等于把固定成本乘以页数：4419 条按 500 一页翻约 450 ms，一次拿完只要 88 ms。
///
/// 上限取 2000 而不是更大，是因为约束已经从「传输扛不扛得住」变成「模型读不读
/// 得动」：2000 条约合 14 万 token 的 JSON，再往上给出来的结果没人能用。
/// 真正防响应体失控的是 `plugin::search::MAX_RESULT_WINDOW_BYTES` 字节预算。
const RESULT_WINDOW_MAX: usize = 2000;

/// `list_folder` 每页的默认子项数。
///
/// 上限放宽到 [`RESULT_WINDOW_MAX`] 是纯扩展（老调用方行为不变），默认值则刻意
/// 保持 500 不动：默认值的职责是「调用方不指定时别把上下文撑爆」，而 500 条已经
/// 覆盖绝大多数目录。真要看几千项的目录，调用方显式传 `max_results` 即可，
/// 响应里的 `truncated` 也会告诉它还有没有下一页。
const LIST_DEFAULT_MAX_RESULTS: usize = 500;

/// 把 `action` 参数映射成 journal 的动作枚举。
///
/// 接收 `Action::as_str()` 的全部取值外加 `any`（不限）。空串与缺省都视为
/// 不限 —— LLM 常传 `""` 表示「不过滤」。顺手收几个同义字：LLM 偶尔把
/// 动作写成动词原形或 updated/removed。
fn action_arg(args: &Value) -> Result<Option<plugin::journal::Action>, (i32, String)> {
    let raw = match args.get("action") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(s)) => s.as_str(),
        Some(v) => {
            return Err((
                INVALID_PARAMS,
                format!(
                "'action' must be one of created|modified|deleted|renamed|moved|any; received {}",
                v
            ),
            ))
        }
    };
    let raw = raw.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("any") {
        return Ok(None);
    }
    use plugin::journal::Action::*;
    let action = match raw.to_ascii_lowercase().as_str() {
        "created" | "create" | "new" => Created,
        "modified" | "modify" | "updated" | "changed" => Modified,
        "deleted" | "delete" | "removed" => Deleted,
        "renamed" | "rename" => Renamed,
        "moved" | "move" => Moved,
        _ => {
            return Err((
                INVALID_PARAMS,
                format!(
                "'action' must be one of created|modified|deleted|renamed|moved|any; received {:?}",
                raw
            ),
            ))
        }
    };
    Ok(Some(action))
}

/// `index_changes` 的时间参数规范化。缺省/空串都视为不限。
fn timestamp_arg(args: &Value, key: &str) -> Result<Option<String>, (i32, String)> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => plugin::journal::normalize_timestamp(s)
            .map(Some)
            .map_err(|e| (INVALID_PARAMS, format!("'{}': {}", key, e))),
        Some(v) => Err((
            INVALID_PARAMS,
            format!(
                "'{}' must be a timestamp string like '2026-09-23 11:18'; received {}",
                key, v
            ),
        )),
    }
}

/// `index_changes` 的可选字符串子串参数（`path` / `name`）。
fn optional_text_arg(args: &Value, key: &str) -> Result<Option<String>, (i32, String)> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => {
            // filter 等搜索输入与 pattern 同上限（8 KiB）。
            validate::check_input_len(key, s).map_err(|e| (INVALID_PARAMS, e))?;
            if s.chars().any(|c| c.is_control()) {
                return Err((
                    INVALID_PARAMS,
                    format!(
                        "'{}' must not contain control characters; received {:?}",
                        key, s
                    ),
                ));
            }
            Ok(Some(s.trim().to_string()))
        }
        Some(v) => Err((
            INVALID_PARAMS,
            format!("'{}' must be a string; received {}", key, v),
        )),
    }
}

/// 重型工具的全局并发上限。
///
/// 除 server_diagnostics 外，每个工具都触达 Everything 索引或
/// 磁盘（搜索占共享查询锁、grep 批量读文件、read_file 读 8 MiB）。
/// 连接层上限是 64 条 —— 没有这道闸，64 个并发 grep/search 能把
/// 主机 CPU/磁盘与 Everything 主线程一起拖垮。4 个并发对 MCP
/// 客户端（通常串行、偶尔并行几个子任务）足够；超出的排队等待，
/// 不是直接拒绝。
const MAX_CONCURRENT_HEAVY: usize = 4;

/// 排队等待并发名额的上限。超过就报 busy 让调用方重试 —— 无限
/// 排队会让请求在客户端早已超时后还占着工作线程执行。
const HEAVY_WAIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

/// 计数信号量（std 实现）：当前持有名额数 + 条件变量。
static HEAVY_SEMAPHORE: (std::sync::Mutex<usize>, std::sync::Condvar) =
    (std::sync::Mutex::new(0), std::sync::Condvar::new());

/// 并发名额守卫：Drop 时归还并唤醒一个等待者。
struct HeavyGuard;

impl Drop for HeavyGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &HEAVY_SEMAPHORE;
        let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
        *count = count.saturating_sub(1);
        cvar.notify_one();
    }
}

/// 是否重型工具（需要并发名额）。server_diagnostics 只读内存
/// 状态与少量元数据，不占名额 —— 排障工具在系统忙时更要可用。
fn is_heavy_tool(name: &str) -> bool {
    matches!(
        name,
        "search_in_folder"
            | "list_folder"
            | "count"
            | "index_changes"
            | "read_file"
            | "grep"
            | "search_everywhere"
            | "folder_summary"
    )
}

/// 非阻塞尝试获取名额（测试与 acquire_heavy 共用计数逻辑）。
fn try_acquire_heavy() -> Option<HeavyGuard> {
    let (lock, _) = &HEAVY_SEMAPHORE;
    let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
    if *count >= MAX_CONCURRENT_HEAVY {
        return None;
    }
    *count += 1;
    Some(HeavyGuard)
}

/// 获取重型工具并发名额：满了排队等待（上限
/// [`HEAVY_WAIT_LIMIT`]），等待期间响应请求取消与停机 ——
/// stop() join 工作线程时，排队者必须能及时退出而不是等满时限。
fn acquire_heavy() -> Result<HeavyGuard, String> {
    let deadline = std::time::Instant::now() + HEAVY_WAIT_LIMIT;
    loop {
        if let Some(guard) = try_acquire_heavy() {
            return Ok(guard);
        }
        if crate::mcp::server::request_cancelled() || crate::mcp::server::shutting_down() {
            return Err("cancelled while waiting for a concurrency slot".into());
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "server busy: {} heavy tool calls already running and the queue wait exceeded {}s — retry shortly",
                MAX_CONCURRENT_HEAVY,
                HEAVY_WAIT_LIMIT.as_secs()
            ));
        }
        // 条件等待而非自旋：名额归还时 notify_one 立即唤醒；
        // 100ms 超时只是为了周期性复查取消/停机标志。
        let (lock, cvar) = &HEAVY_SEMAPHORE;
        let count = lock.lock().unwrap_or_else(|p| p.into_inner());
        if *count < MAX_CONCURRENT_HEAVY {
            continue;
        }
        let _ = cvar
            .wait_timeout(count, std::time::Duration::from_millis(100))
            .unwrap_or_else(|p| p.into_inner());
    }
}

/// 分发工具调用。`name` 是工具名，`args` 是参数对象。
///
/// 每个工具的执行体独立成下方同名函数；这里只做名字分发，坏参数在触达
/// 搜索层/磁盘前就报 INVALID_PARAMS（各函数内部保证这一顺序）。
/// 重型工具先取全局并发名额（见 [`MAX_CONCURRENT_HEAVY`]），
/// 名额持有到工具返回为止。
pub fn dispatch(name: &str, args: &Value) -> Result<ToolOutput, (i32, String)> {
    let _heavy_guard = if is_heavy_tool(name) {
        match acquire_heavy() {
            Ok(guard) => Some(guard),
            Err(msg) => {
                let text = serde_json::to_string_pretty(&json!({
                    "error": msg,
                    "code": "SERVER_BUSY",
                }))
                .unwrap_or_else(|_| "{\"error\":\"server busy\"}".into());
                return Ok((content_text(&text), true));
            }
        }
    } else {
        None
    };
    match name {
        "search_in_folder" => tool_search_in_folder(args),
        "list_folder" => tool_list_folder(args),
        "count" => tool_count(args),
        "index_changes" => tool_index_changes(args),
        "read_file" => tool_read_file(args),
        "grep" => tool_grep(args),
        "search_everywhere" => tool_search_everywhere(args),
        "server_diagnostics" => tool_server_diagnostics(args),
        "folder_summary" => tool_folder_summary(args),
        other => Err((
            INVALID_PARAMS,
            format!(
                "unknown tool: {} — call tools/list for the available tool names",
                other
            ),
        )),
    }
}

/// 把路径里的用户目录前缀替换成环境变量占位符。
///
/// 诊断输出会进 LLM 上下文（也可能被转发/记录）：完整路径里的
/// `C:\Users\<用户名>\...` 泄漏本机用户名与目录结构，而排障只需要
/// 知道「在 %LOCALAPPDATA% 下」这一层。按最长前缀优先匹配
/// LOCALAPPDATA / APPDATA / USERPROFILE（大小写不敏感、须在
/// 路径段边界上）。
fn redact_path(path: &str) -> String {
    let vars: Vec<(&str, String)> = ["LOCALAPPDATA", "APPDATA", "USERPROFILE"]
        .iter()
        .filter_map(|name| std::env::var(name).ok().map(|v| (*name, v)))
        .collect();
    redact_path_with(path, &vars)
}

fn redact_path_with(path: &str, vars: &[(&str, String)]) -> String {
    let lower = path.to_ascii_lowercase();
    let mut best: Option<(&str, usize)> = None;
    for (name, value) in vars {
        let prefix = value.trim_end_matches(['\\', '/']);
        if prefix.is_empty() {
            continue;
        }
        let prefix_lower = prefix.to_ascii_lowercase();
        // 前缀命中且其后是分隔符或恰好结束 —— 避免把
        // C:\Users\me2 误认成 C:\Users\me 的子路径。
        let boundary = lower.len() == prefix_lower.len()
            || lower
                .as_bytes()
                .get(prefix_lower.len())
                .is_some_and(|b| *b == b'\\' || *b == b'/');
        if lower.starts_with(&prefix_lower)
            && boundary
            && best.is_none_or(|(_, len)| prefix.len() > len)
        {
            best = Some((name, prefix.len()));
        }
    }
    match best {
        Some((name, len)) => format!("%{}%{}", name, &path[len..]),
        None => path.to_string(),
    }
}

/// bind 地址的脱敏分类：只报暴露范围，不报具体 IP。
///
/// 调用方能连上服务就已经知道端口与可达地址；具体 bind IP
/// （尤其局域网拓扑）对排障没有增量价值，不进诊断输出。
fn bind_scope(bind: &str) -> &'static str {
    match bind.trim().parse::<std::net::IpAddr>() {
        Ok(ip) if ip.is_loopback() => "loopback",
        Ok(ip) if ip.is_unspecified() => "all-interfaces",
        Ok(_) => "specific-address",
        Err(_) => "hostname",
    }
}

/// `server_diagnostics`：服务自诊断 —— 只读、零参数、不触达 Everything DB。
///
/// 聚合的都是现成状态：配置（options）、监听（server）、全局搜索档位、
/// journal 日志目录存在性（index_changes 的前提）、诊断日志路径、统计。
/// 目的是让 LLM 在工具行为异常时先自查，再决定是重试、换工具还是请用户
/// 去设置页处理。
///
/// 脱敏（本工具在未启用鉴权时无鉴权可达，默认行为不变的前提下
/// 能做的收敛）：bind 只报范围分类不报具体 IP；journal/诊断日志
/// 路径剥掉用户目录前缀（见 [`redact_path`]）。auth_enabled 保留：
/// 鉴权启用时无令牌根本调不到这里，能调到即已证明鉴权状态，
/// 这个布尔不泄漏增量信息。
fn tool_server_diagnostics(_args: &Value) -> Result<ToolOutput, (i32, String)> {
    let (content_pending, content_error) = crate::content_indexing::status();
    let (enabled, bind, configured_port) = crate::options::settings_snapshot();
    let mode = crate::options::global_search_mode();
    // 实际监听端口：None = 服务没在跑（未启用，或 Apply 失败）。
    let bound_port = crate::mcp::server::bound_port();

    // journal 日志目录：index_changes 的前提。目录不存在通常意味着
    // journal_log 没开 —— 这正是 index_changes 空结果最常见的原因。
    let journal_dir = plugin::journal::log_directory();
    let journal_dir_str = redact_path(&journal_dir.to_string_lossy());
    let journal_dir_exists = journal_dir.is_dir();

    // 诊断日志：排查「插件为什么没起来」的第一入口（路径脱敏，
    // 只保留 %LOCALAPPDATA% 相对形态）。
    let diag_path = redact_path(plugin::diag::path());
    let diag_exists = std::fs::metadata(plugin::diag::path()).is_ok();

    // 终身统计：哪个工具一直在错，一眼可见。
    let snap = plugin::stats::snapshot();
    // total_calls 对全部 9 个槽位求和 —— tools 明细也必须列出全部 9 行
    // （最后一行是未知工具兜底），否则总数与行之和对不上。stats_page 的
    // 渲染不变式（stats_page.rs：兜底行要显示）对诊断输出同样成立。
    let total_calls: u64 = snap.tools.iter().map(|t| t.calls).sum();
    let mut tool_names: Vec<&str> = plugin::stats::TOOL_NAMES.to_vec();
    tool_names.push("(unknown)");
    let tools: Vec<Value> = tool_names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let t = &snap.tools[i];
            json!({
                "name": name,
                "calls": t.calls,
                "ok": t.ok,
                "err": t.err,
                // avg_ms 是整数，累计越大反推单次耗时越糊（可达秒级误差）；
                // total_ms 是精确值，两者一起给才能算出「最近这几次」的真实耗时。
                "avg_ms": t.avg_ms(),
                "total_ms": t.total_ms,
            })
        })
        .collect();

    let payload = json!({
        "server": {
            "name": "everything-mcp",
            "version": env!("CARGO_PKG_VERSION"),
            "protocol_versions": crate::mcp::protocol::SUPPORTED_PROTOCOL_VERSIONS,
            "listening": bound_port.is_some(),
            "bound_port": bound_port,
            "active_connections": bound_port.map(|_| crate::mcp::server::inflight_count()),
            "peak_connections": bound_port.map(|_| crate::mcp::server::peak_inflight_count()),
            "enabled": enabled,
            // 脱敏：只报暴露范围（loopback/all-interfaces/...），
            // 不报具体 bind IP。见 bind_scope。
            "bind_scope": bind_scope(&bind),
            "configured_port": configured_port,
            "auth_enabled": crate::options::auth_enabled(),
        },
        "global_search": {
            "mode": mode.as_str(),
            "note": if mode == GlobalSearchMode::Deny {
                "search_everywhere rejects every call with GLOBAL_SEARCH_DISABLED; set Everything > Options > Plugins > MCP > global search to 'review' or 'allow' to change this"
            } else {
                "search_everywhere is served; 'review' additionally relies on the client honoring the tool annotations"
            },
        },
        "content_indexing": {
            // 只读回显：设置页的「启用内容索引」开关读写的就是这个核心设置。
            // 读不到（ini 缺失/键缺失）时为 null —— 设置页会按未勾选显示。
            "enabled": crate::options::content_indexing_enabled(),
            "pending_enabled": content_pending,
            "apply_error": content_error,
            "setting": "content_indexing_enabled",
            // content: 的覆盖范围由这个白名单决定；不在名单里的格式（代码、
            // .md/.json 等）content: 一律返回 0，要用 grep。
            "formats": crate::options::content_indexing_formats(),
            "formats_setting": "content_indexing_include_only_files",
            "note": "Everything core setting (Advanced page in newer builds). Only folders with 'Index file content' enabled are covered; 'formats' limits which extensions content: can find — use grep for anything outside it.",
        },
        "index_changes_prerequisite": {
            "journal_log_directory": journal_dir_str,
            "journal_log_directory_exists": journal_dir_exists,
            "note": if journal_dir_exists {
                "journal log directory found; index_changes is usable (a change made moments ago may still lag behind by 8-70 s)"
            } else {
                "journal log directory not found — index_changes returns empty results until journal_log is enabled in Everything > Tools > Options > Index > Journal > Log changes"
            },
        },
        "diagnostic_log": {
            "path": diag_path,
            "exists": diag_exists,
        },
        "stats": {
            "total_calls": total_calls,
            "requests_total": snap.global.requests_total,
            "connections": snap.global.connections,
            "tools": tools,
        },
    });
    let text = serde_json::to_string_pretty(&payload)
        .unwrap_or_else(|_| "{\"error\":\"serialization failed\"}".into());
    Ok((content_text(&text), false))
}

/// `search_in_folder`：递归子树内按 pattern 搜索文件与文件夹。
fn tool_search_in_folder(args: &Value) -> Result<ToolOutput, (i32, String)> {
    let folder = require_folder(args)?;
    let pattern = pattern_arg(args)?;
    let excludes = exclude_arg(args)?;
    let match_regex = bool_arg(args, "match_regex", false)?;
    // 正则改用 `regex:` 搜索函数（见 regex_term 注释），只包 pattern，
    // 排除项 `!term` 保持独立。
    let query = combine_query(&regex_term(&pattern, match_regex), &excludes);
    // offset 无上界（超大值按空页处理，见 page_window 的钳制）；max_results
    // 走带范围的显式校验。x86 下 usize 是 32 位，必须先校验再收窄。
    let offset = usize_arg(args, "offset", 0, usize::MAX as u64)?;
    let max_results = u64_arg(args, "max_results", 50)?;
    // 窗口上限与另外两个搜索工具一致；0 是写错而不是「不限」。
    if max_results == 0 || max_results > RESULT_WINDOW_MAX as u64 {
        return Err((
            INVALID_PARAMS,
            format!(
                "'max_results' must be between 1 and {}; received {}. Page through the rest with \
                 'offset' — but prefer narrowing 'pattern'/'exclude' first, because every page re-runs the search.",
                RESULT_WINDOW_MAX, max_results
            ),
        ));
    }
    let max_results = max_results as usize;
    let timeout_ms = timeout_arg(args, 10_000)?;
    let sort = sort_arg(args)?;
    let descending = bool_arg(args, "descending", false)?;
    let options = plugin::search::SearchOptions {
        scope: plugin::search::SearchScope::Recursive,
        match_case: bool_arg(args, "match_case", false)?,
        match_whole_word: bool_arg(args, "match_whole_word", false)?,
        sort,
        descending,
    };

    match plugin::search::search_in_folder(
        &folder,
        &query,
        offset,
        max_results,
        timeout_ms,
        options,
    ) {
        Ok(outcome) => {
            let entries: Vec<Value> = outcome
                .results
                .iter()
                .map(|r| {
                    json!({
                        "name": r.name,
                        "path": r.path,
                        "kind": if r.is_folder { "folder" } else { "file" },
                        "size": r.size,
                        "modified": r.modified,
                        "created": r.created,
                    })
                })
                .collect();
            let returned = entries.len();
            let mut payload = json!({
                "folder": folder,
                "pattern": pattern,
                "exclude": excludes,
                "sort": sort.as_str(),
                "descending": descending,
                "offset": outcome.offset,
                "count": returned,
                "total": outcome.total,
                // 还有命中没返回 —— 用 offset 翻下一页（与 list_folder 同形）。
                // 窗口被 max_results 或字节预算任一处截断都会是 true。
                "truncated": outcome.offset + returned < outcome.total,
                "results": entries,
            });
            // 一条都没搜到时才去探目录 —— 分得清「空目录」与「路径不对」。
            if outcome.total == 0 {
                if let Some(w) = folder_warning(&folder) {
                    payload["folder_warning"] = json!(w);
                }
            }
            let text = serde_json::to_string_pretty(&payload)
                .unwrap_or_else(|_| "{\"error\":\"serialization failed\"}".into());

            Ok((content_text(&text), false))
        }
        Err(e) => Ok((content_text(&format!("search error: {}", e)), true)),
    }
}

/// `list_folder`：列出目录的直接子项（不递归）。
fn tool_list_folder(args: &Value) -> Result<ToolOutput, (i32, String)> {
    let folder = require_folder(args)?;
    let excludes = exclude_arg(args)?;
    let query = combine_query("", &excludes);
    let offset = usize_arg(args, "offset", 0, usize::MAX as u64)?;
    // 窗口必须能翻页：大目录的直接子项可以上千（实测 C:\Windows\System32
    // 有 4889 个），旧实现写死 500 条且没有 offset，第 501 项之后拿不到。
    let max_results = u64_arg(args, "max_results", LIST_DEFAULT_MAX_RESULTS as u64)?;
    if max_results == 0 || max_results > RESULT_WINDOW_MAX as u64 {
        return Err((
            INVALID_PARAMS,
            format!(
                "'max_results' must be between 1 and {}; received {}",
                RESULT_WINDOW_MAX, max_results
            ),
        ));
    }
    // 用「直接子项」范围（SearchScope::Children → parent:"<folder>"）：
    // 无排除项时 query 为空串，等价于列出该目录全部直接子项，不递归。
    // 超时同样可调：一个挂着离线共享的目录要等多久，调用方说了算
    // （原先写死 10 秒，与另外三个搜索类工具不对称）。
    let max_results = max_results as usize;
    let timeout_ms = timeout_arg(args, 10_000)?;
    match plugin::search::search_in_folder(
        &folder,
        &query,
        offset,
        max_results,
        timeout_ms,
        plugin::search::SearchOptions::for_scope(plugin::search::SearchScope::Children),
    ) {
        Ok(outcome) => {
            let entries: Vec<Value> = outcome
                .results
                .iter()
                .map(|r| {
                    json!({
                        "name": r.name,
                        "kind": if r.is_folder { "folder" } else { "file" },
                        "size": r.size,
                        "modified": r.modified,
                        "created": r.created,
                    })
                })
                .collect();
            let returned = entries.len();
            let mut payload = json!({
                "folder": folder,
                "exclude": excludes,
                "offset": outcome.offset,
                "count": returned,
                "total": outcome.total,
                // 还有子项没返回 —— 用 offset 翻下一页（与 search_in_folder 同形）。
                "truncated": outcome.offset + returned < outcome.total,
                "items": entries,
            });
            if outcome.total == 0 {
                if let Some(w) = folder_warning(&folder) {
                    payload["folder_warning"] = json!(w);
                }
            }
            let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".into());
            Ok((content_text(&text), false))
        }
        Err(e) => Ok((content_text(&format!("list error: {}", e)), true)),
    }
}

/// `count`：快速路径计数，不为每条结果拼 name/path。
fn tool_count(args: &Value) -> Result<ToolOutput, (i32, String)> {
    let folder = require_folder(args)?;
    let pattern = pattern_arg(args)?;
    let excludes = exclude_arg(args)?;
    let query = combine_query(&pattern, &excludes);
    // 快速路径：只取 db_query_get_result_count 的计数值，
    // 不为每条结果拼 name/path 字符串。计数与 search_in_folder
    // 同范围（递归子树）。
    match plugin::search::count_in_folder(&folder, &query, 10_000) {
        Ok(n) => {
            // 用 json! 而不是手拼 format! —— 手拼的 `{:?}` 走的是 Rust
            // Debug 转义（非 JSON 转义），只是个巧合才对得上。
            let mut payload = json!({
                "folder": folder,
                "pattern": pattern,
                "exclude": excludes,
                "count": n,
            });
            if n == 0 {
                if let Some(w) = folder_warning(&folder) {
                    payload["folder_warning"] = json!(w);
                }
            }
            let text = serde_json::to_string(&payload)
                .unwrap_or_else(|_| "{\"error\":\"serialization failed\"}".into());
            Ok((content_text(&text), false))
        }
        Err(e) => Ok((content_text(&format!("count error: {}", e)), true)),
    }
}

/// `index_changes`：Everything 索引变更日志查询。
fn tool_index_changes(args: &Value) -> Result<ToolOutput, (i32, String)> {
    // 所有入参先规范化完再触达插件：坏 action / 坏时间格式在这里就
    // 报 INVALID_PARAMS，消息里带范例，LLM 一次就能改对。
    let action = action_arg(args)?;
    let path = optional_text_arg(args, "path")?;
    let name = optional_text_arg(args, "name")?;
    let since = timestamp_arg(args, "since")?;
    let until = timestamp_arg(args, "until")?;
    let max_results = u64_arg(args, "max_results", INDEX_CHANGES_DEFAULT)?;

    if max_results == 0 {
        return Err((
            INVALID_PARAMS,
            format!(
                "'max_results' must be at least 1 (and at most {}); received 0",
                INDEX_CHANGES_LIMIT
            ),
        ));
    }
    if max_results > INDEX_CHANGES_LIMIT {
        return Err((
            INVALID_PARAMS,
            format!(
                "'max_results' must not exceed {}; received {}. \
                 Narrow the query with 'action', 'path', 'name' or a 'since'/'until' window instead.",
                INDEX_CHANGES_LIMIT, max_results
            ),
        ));
    }
    let max_results = max_results as usize;
    // since 晚于 until 是最容易犯的错：放过它只会得到 0 条且无从诊断。
    if let (Some(s), Some(u)) = (&since, &until) {
        if s > u {
            return Err((
                INVALID_PARAMS,
                format!("'since' ({}) must not be later than 'until' ({})", s, u),
            ));
        }
    }

    let filter = plugin::journal::Filter {
        action,
        path,
        name,
        since,
        until,
        max_results,
    };

    match plugin::journal::query(&filter) {
        Ok(outcome) => {
            let changes: Vec<Value> = outcome
                .changes
                .iter()
                .map(|c| {
                    json!({
                        "journal_id": c.journal_id,
                        "change_id": c.change_id,
                        "date": c.date,
                        "action": c.action.as_str(),
                        "action_text": c.action_text,
                        "kind": if c.is_folder { "folder" } else { "file" },
                        "path": c.path,
                        "name": c.name(),
                        "new_path": c.new_path,
                    })
                })
                .collect();
            let text = serde_json::to_string_pretty(&json!({
                "action": filter.action.map(|a| a.as_str()),
                "path": filter.path,
                "name": filter.name,
                "since": filter.since,
                "until": filter.until,
                "count": outcome.count,
                "truncated": outcome.truncated,
                "truncation_reason": outcome.truncation_reason,
                "days_searched": outcome.days_searched,
                "skipped_lines": outcome.skipped_lines,
                "log_directory": outcome.log_directory,
                "changes": changes,
            }))
            .unwrap_or_else(|_| "{\"error\":\"serialization failed\"}".into());

            Ok((content_text(&text), false))
        }
        Err(e) => Ok((content_text(&format!("index_changes error: {}", e)), true)),
    }
}

/// `read_file`：分窗口读文本文件（含敏感路径拒绝与编码探测）。
fn tool_read_file(args: &Value) -> Result<ToolOutput, (i32, String)> {
    // 纯入参问题（缺参数 / 相对路径 / 通配符）在触达磁盘之前就报
    // INVALID_PARAMS —— 与 folder 参数的处理一致，CI 上无主程序也能跑。
    let path =
        match args.get("path").and_then(Value::as_str) {
            Some(p) => plugin::read::validate_path(p).map_err(|e| (INVALID_PARAMS, e))?,
            None => return Err((
                INVALID_PARAMS,
                "'path' is required and must be a string: the absolute path of the file to read"
                    .into(),
            )),
        };
    let has_start_line = args.get("start_line").is_some_and(|v| !v.is_null());
    let tail_lines = match args.get("tail_lines") {
        None | Some(Value::Null) => None,
        Some(_) => {
            if has_start_line {
                return Err((
                    INVALID_PARAMS,
                    "'tail_lines' cannot be combined with 'start_line'".into(),
                ));
            }
            let n = usize_arg(
                args,
                "tail_lines",
                plugin::read::DEFAULT_MAX_LINES as u64,
                plugin::read::MAX_MAX_LINES as u64,
            )?;
            if n == 0 || n > plugin::read::MAX_MAX_LINES {
                return Err((
                    INVALID_PARAMS,
                    format!(
                        "'tail_lines' must be between 1 and {}; received {}",
                        plugin::read::MAX_MAX_LINES,
                        n
                    ),
                ));
            }
            Some(n)
        }
    };

    let start_line = usize_arg(args, "start_line", 1, usize::MAX as u64)?;
    let max_lines = usize_arg(
        args,
        "max_lines",
        plugin::read::DEFAULT_MAX_LINES as u64,
        plugin::read::MAX_MAX_LINES as u64,
    )?;
    if start_line == 0 {
        return Err((
            INVALID_PARAMS,
            "'start_line' is 1-based; use 1 for the first line".into(),
        ));
    }
    // 与 PI-Desktop 的 schema 对齐：min 1 / max 4000（范围由 usize_arg 校验，
    // 这里只拦 0 —— schema 上 0 不是「不限」而是写错）。
    if max_lines == 0 || max_lines > plugin::read::MAX_MAX_LINES {
        return Err((
            INVALID_PARAMS,
            format!(
                "'max_lines' must be between 1 and {}; received {}",
                plugin::read::MAX_MAX_LINES,
                max_lines
            ),
        ));
    }

    let line_numbers = bool_arg(args, "line_numbers", false)?;
    let char_offset = usize_arg(args, "char_offset", 0, usize::MAX as u64)?;
    if tail_lines.is_some() && char_offset > 0 {
        return Err((
            INVALID_PARAMS,
            "'char_offset' cannot be combined with 'tail_lines'".into(),
        ));
    }

    let read_result = match tail_lines {
        Some(n) => plugin::read::read_file_tail(&path, n, line_numbers),
        None => {
            plugin::read::read_file_window(&path, start_line, max_lines, line_numbers, char_offset)
        }
    };
    match read_result {
        Ok(c) => {
            let mut meta_val = json!({
                "path": c.path,
                "size": c.size,
                "total_lines": c.total_lines,
                "start_line": c.start_line,
                "lines_returned": c.lines_returned,
                "next_start_line": c.next_start_line,
                "truncated": c.truncated,
                "clipped_lines": c.clipped_lines,
                "encoding": c.encoding,
                "line_numbers": c.line_numbers,
            });
            if char_offset > 0 {
                meta_val["char_offset"] = json!(char_offset);
            }
            let meta = serde_json::to_string_pretty(&meta_val)
                .unwrap_or_else(|_| "{\"error\":\"serialization failed\"}".into());
            Ok((content_meta_and_body(&meta, &c.text), false))
        }
        Err(e) => {
            // 结构化错误：给机器可读的 code，调用方据此决定换工具还是
            // 改参数，不必解析文案。
            let plugin::read::ReadError {
                code,
                message,
                path,
            } = e;
            let mut payload = json!({ "error": message, "code": code });
            // 目录是唯一有明确替代品的情况 —— 直接把建议的调用参数
            // 一并给出，省掉一轮试错。
            if code == plugin::read::ERR_PATH_IS_DIRECTORY {
                payload["suggested_tool"] = json!("list_folder");
                payload["suggested_args"] = json!({ "folder": path });
            }
            let text = serde_json::to_string_pretty(&payload)
                .unwrap_or_else(|_| format!("read_file error: {}", code));
            Ok((content_text(&text), true))
        }
    }
}

/// `grep`：候选文件集内按行正则匹配。
fn tool_grep(args: &Value) -> Result<ToolOutput, (i32, String)> {
    // 入参校验先行：这些都在触达 Everything 之前完成（CI 无主程序也能跑）。
    let folder = require_folder(args)?;
    let pattern = match args.get("pattern").and_then(Value::as_str) {
        Some(p) if !p.trim().is_empty() => p.to_string(),
        Some(_) => {
            return Err((
                INVALID_PARAMS,
                "'pattern' must not be empty: it is a regular expression matched per line".into(),
            ))
        }
        None => {
            return Err((
                INVALID_PARAMS,
                "'pattern' is required and must be a string: a regular expression matched per line"
                    .into(),
            ))
        }
    };
    // 正则 pattern 同样封顶 8 KiB：编译成本与自动机大小随长度
    // 增长，超长正则没有合法用途。控制字符只放行字面 tab（合法
    // 正则）；NUL/换行等按行匹配永远命中不了，只会让日志与
    // 响应回显变形，拒绝。
    validate::check_input_len("pattern", &pattern).map_err(|e| (INVALID_PARAMS, e))?;
    if pattern.chars().any(|c| c.is_control() && c != '\t') {
        return Err((
            INVALID_PARAMS,
            "'pattern' must not contain control characters (it is matched per line; use \\t for a tab)".into(),
        ));
    }
    // 'filter' 是交给 Everything 的候选筛选串，不是正则 —— 与 pattern 分工不同。
    let filter = optional_text_arg(args, "filter")?.unwrap_or_default();
    let excludes = exclude_arg(args)?;
    let candidate_filter = combine_query(&filter, &excludes);

    // 正则能不能编译属于纯入参问题 —— 在触达 Everything 之前就报。
    plugin::grep::validate_regex(&pattern).map_err(|e| (INVALID_PARAMS, e))?;

    let mode = match args.get("output_mode") {
        None | Some(Value::Null) => plugin::grep::OutputMode::Content,
        Some(Value::String(s)) => plugin::grep::OutputMode::parse(s).ok_or_else(|| {
            (
                INVALID_PARAMS,
                format!(
                    "'output_mode' must be one of content|filesWithMatches|count; received {:?}",
                    s
                ),
            )
        })?,
        Some(v) => {
            return Err((
                INVALID_PARAMS,
                format!("'output_mode' must be a string; received {}", v),
            ))
        }
    };

    let head_limit = usize_arg(
        args,
        "head_limit",
        plugin::grep::DEFAULT_HEAD_LIMIT as u64,
        plugin::grep::MAX_HEAD_LIMIT as u64,
    )?;
    if head_limit == 0 || head_limit > plugin::grep::MAX_HEAD_LIMIT {
        return Err((
            INVALID_PARAMS,
            format!(
                "'head_limit' must be between 1 and {}; received {}",
                plugin::grep::MAX_HEAD_LIMIT,
                head_limit
            ),
        ));
    }
    let context_lines = usize_arg(
        args,
        "context_lines",
        0,
        plugin::grep::MAX_CONTEXT_LINES as u64,
    )?;
    let case_insensitive = bool_arg(args, "case_insensitive", false)?;
    let timeout_ms = timeout_arg(args, plugin::grep::DEFAULT_TIMEOUT_MS)?;

    match plugin::grep::grep(
        &folder,
        &pattern,
        &candidate_filter,
        mode,
        head_limit,
        context_lines,
        case_insensitive,
        timeout_ms,
    ) {
        Ok(o) => {
            let mut out = json!({
                "folder": folder,
                "pattern": pattern,
                "filter": candidate_filter,
                "exclude": excludes,
                "output_mode": o.mode.as_str(),
                "head_limit": o.head_limit,
                "context_lines": o.context_lines,
                "candidates": o.candidates,
                "candidates_truncated": o.candidates_truncated,
                "files_scanned": o.files_scanned,
                "bytes_scanned": o.bytes_scanned,
                "binary_skipped": o.binary_skipped,
                "files_with_matches": o.files_with_matches,
                "clipped_lines": o.clipped_lines,
                "count": o.payload.len(),
                "truncated": o.truncated,
                "truncation_reason": o.truncation_reason,
                "files_skipped": o.files_skipped,
            });
            // 载荷键随模式变：matches / files / counts。
            match &o.payload {
                plugin::grep::GrepPayload::Content(hits) => {
                    out["matches"] = json!(hits
                        .iter()
                        .map(|h| {
                            let mut item = json!({
                                "path": h.path,
                                "line": h.line,
                                "text": h.text,
                            });
                            if !h.before.is_empty() {
                                item["before"] = json!(h.before);
                            }
                            if !h.after.is_empty() {
                                item["after"] = json!(h.after);
                            }
                            item
                        })
                        .collect::<Vec<_>>());
                }
                plugin::grep::GrepPayload::Files(files) => {
                    out["files"] = json!(files);
                }
                plugin::grep::GrepPayload::Counts(counts) => {
                    out["counts"] = json!(counts
                        .iter()
                        .map(|(path, count)| json!({ "path": path, "count": count }))
                        .collect::<Vec<_>>());
                }
            }
            // 一个命中都没有时才探目录 —— 分得清「确实没有」与「路径不对」。
            if o.files_with_matches == 0 {
                if let Some(w) = folder_warning(&folder) {
                    out["folder_warning"] = json!(w);
                }
            }
            let text = serde_json::to_string_pretty(&out)
                .unwrap_or_else(|_| "{\"error\":\"serialization failed\"}".into());
            Ok((content_text(&text), false))
        }
        Err(e) => Ok((content_text(&format!("grep error: {}", e)), true)),
    }
}

const FOLDER_SUMMARY_SAMPLE_MAX: usize = 10_000;
const FOLDER_SUMMARY_DEFAULT_TOP_EXT: usize = 15;
const FOLDER_SUMMARY_MAX_TOP_EXT: usize = 50;

fn summarize_items(
    results: &[plugin::search::SearchResult],
    top_extensions: usize,
) -> (usize, usize, u64, Option<String>, Vec<Value>) {
    use std::collections::HashMap;
    let mut files_count = 0usize;
    let mut folders_count = 0usize;
    let mut total_file_bytes = 0u64;
    let mut newest_modified: Option<&str> = None;
    let mut ext_stats: HashMap<String, (usize, u64)> = HashMap::new();

    for item in results {
        if let Some(m) = item.modified.as_deref() {
            if newest_modified.is_none_or(|cur| m > cur) {
                newest_modified = Some(m);
            }
        }
        if item.is_folder {
            folders_count += 1;
            continue;
        }
        files_count += 1;
        total_file_bytes = total_file_bytes.saturating_add(item.size);
        let ext = item
            .name
            .rsplit_once('.')
            .filter(|(stem, ext)| !stem.is_empty() && !ext.is_empty())
            .map(|(_, ext)| format!(".{}", ext.to_ascii_lowercase()))
            .unwrap_or_else(|| "(no ext)".to_string());
        let entry = ext_stats.entry(ext).or_insert((0, 0));
        entry.0 += 1;
        entry.1 = entry.1.saturating_add(item.size);
    }

    let mut ext_list: Vec<(String, usize, u64)> = ext_stats
        .into_iter()
        .map(|(ext, (cnt, bytes))| (ext, cnt, bytes))
        .collect();
    ext_list.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.cmp(&b.0))
    });
    ext_list.truncate(top_extensions);
    let top_exts = ext_list
        .into_iter()
        .map(|(ext, count, bytes)| {
            json!({
                "extension": ext,
                "count": count,
                "total_bytes": bytes,
            })
        })
        .collect();

    (
        files_count,
        folders_count,
        total_file_bytes,
        newest_modified.map(str::to_string),
        top_exts,
    )
}

/// `folder_summary`：按扩展名、文件/文件夹数与总大小汇总目录概览。
fn tool_folder_summary(args: &Value) -> Result<ToolOutput, (i32, String)> {
    let folder = require_folder(args)?;
    let excludes = exclude_arg(args)?;
    let top_extensions = usize_arg(
        args,
        "top_extensions",
        FOLDER_SUMMARY_DEFAULT_TOP_EXT as u64,
        FOLDER_SUMMARY_MAX_TOP_EXT as u64,
    )?;
    if top_extensions == 0 || top_extensions > FOLDER_SUMMARY_MAX_TOP_EXT {
        return Err((
            INVALID_PARAMS,
            format!(
                "'top_extensions' must be between 1 and {}; received {}",
                FOLDER_SUMMARY_MAX_TOP_EXT, top_extensions
            ),
        ));
    }
    let timeout_ms = timeout_arg(args, 10_000)?;
    let query = combine_query("", &excludes);
    let options = plugin::search::SearchOptions {
        scope: plugin::search::SearchScope::Recursive,
        match_case: false,
        match_whole_word: false,
        sort: plugin::search::SortKey::DateModified,
        descending: true,
    };

    match plugin::search::search_in_folder(
        &folder,
        &query,
        0,
        FOLDER_SUMMARY_SAMPLE_MAX,
        timeout_ms,
        options,
    ) {
        Ok(outcome) => {
            let sampled = outcome.results.len();
            let (files_count, folders_count, total_file_bytes, newest_modified, top_exts) =
                summarize_items(&outcome.results, top_extensions);
            let mut payload = json!({
                "folder": folder,
                "exclude": excludes,
                "total_items": outcome.total,
                "sampled_items": sampled,
                "truncated": outcome.total > sampled,
                "files_count": files_count,
                "folders_count": folders_count,
                "total_file_bytes": total_file_bytes,
                "newest_modified": newest_modified,
                "top_extensions": top_exts,
            });
            if outcome.total == 0 {
                if let Some(w) = folder_warning(&folder) {
                    payload["folder_warning"] = json!(w);
                }
            }
            let text = serde_json::to_string_pretty(&payload)
                .unwrap_or_else(|_| "{\"error\":\"serialization failed\"}".into());
            Ok((content_text(&text), false))
        }
        Err(e) => Ok((content_text(&format!("folder_summary error: {}", e)), true)),
    }
}

/// `search_everywhere`：整个索引的全局按名搜索（受 mcp_global_search 闸门管）。
fn tool_search_everywhere(args: &Value) -> Result<ToolOutput, (i32, String)> {
    // 全局按名搜索：整个索引（所有本地盘 + 已索引网络共享），不限文件夹。
    // 顺序刻意如此：入参校验先行（纯入参问题，无主程序环境的 CI 也能跑），
    // 再过 mcp_global_search 模式闸门，最后才触达搜索层。
    let pattern = pattern_arg(args)?;
    let pattern = validate::validate_global_pattern(&pattern).map_err(|e| (INVALID_PARAMS, e))?;
    let excludes = exclude_arg(args)?;
    // exclude 项会拼进同一条查询，content: 闸门必须两边都查 ——
    // 只查 pattern 的话 `exclude: ["content:…"]` 就绕过去了。
    validate::validate_global_excludes(&excludes).map_err(|e| (INVALID_PARAMS, e))?;
    let match_regex = bool_arg(args, "match_regex", false)?;
    let query = combine_query(&regex_term(&pattern, match_regex), &excludes);
    let offset = usize_arg(args, "offset", 0, usize::MAX as u64)?;
    // 全局窗口与另外两个搜索工具同一套上限：0 不是「不限」而是写错
    // （与 read_file 的 max_lines 同一形态）。
    let max_results = u64_arg(args, "max_results", 50)?;
    if max_results == 0 || max_results > RESULT_WINDOW_MAX as u64 {
        return Err((
            INVALID_PARAMS,
            format!(
                "'max_results' must be between 1 and {}; received {}",
                RESULT_WINDOW_MAX, max_results
            ),
        ));
    }
    let timeout_ms = timeout_arg(args, 10_000)?;
    let sort = sort_arg(args)?;
    let descending = bool_arg(args, "descending", false)?;

    // 模式闸门：只有 Deny 档在这里硬拒（结构化错误 + 开启指引）。
    // Review / Allow 都放行到搜索层 —— Review 档的把关是客户端的
    // 确认弹窗（工具注解驱动），服务端不重复设卡。
    let mode = crate::options::global_search_mode();
    if mode == GlobalSearchMode::Deny {
        let payload = serde_json::to_string_pretty(&json!({
            "error": "global search is disabled on this server (global search mode = 'deny')",
            "code": "GLOBAL_SEARCH_DISABLED",
            "mode": mode.as_str(),
            "how_to_enable": "set Everything > Options > Plugins > MCP > global search to 'review' or 'allow' and click Apply; until then use search_in_folder with a folder",
        }))
        .unwrap_or_else(|_| "{\"error\":\"serialization failed\"}".into());
        return Ok((content_text(&payload), true));
    }

    let options = plugin::search::SearchOptions {
        scope: plugin::search::SearchScope::Global,
        match_case: bool_arg(args, "match_case", false)?,
        match_whole_word: bool_arg(args, "match_whole_word", false)?,
        sort,
        descending,
    };

    match plugin::search::search_everywhere(
        &query,
        offset,
        max_results as usize,
        timeout_ms,
        options,
    ) {
        Ok(outcome) => {
            let entries: Vec<Value> = outcome
                .results
                .iter()
                .map(|r| {
                    json!({
                        "name": r.name,
                        "path": r.path,
                        "kind": if r.is_folder { "folder" } else { "file" },
                        "size": r.size,
                        "modified": r.modified,
                        "created": r.created,
                    })
                })
                .collect();
            let returned = entries.len();
            let text = serde_json::to_string_pretty(&json!({
                "mode": mode.as_str(),
                "pattern": pattern,
                "exclude": excludes,
                "sort": sort.as_str(),
                "descending": descending,
                "offset": outcome.offset,
                "count": returned,
                "total": outcome.total,
                // 与 search_in_folder / list_folder 同形：max_results 或
                // 字节预算任一处截断都为 true —— 工具描述承诺了
                // 「truncated 时用 offset 翻页」，响应里没有这个键调用方
                // 就分不清「本页被预算截短」与「正常取完」。
                "truncated": outcome.offset + returned < outcome.total,
                "results": entries,
            }))
            .unwrap_or_else(|_| "{\"error\":\"serialization failed\"}".into());

            Ok((content_text(&text), false))
        }
        Err(e) => Ok((content_text(&format!("search error: {}", e)), true)),
    }
}

/// 构造 MCP 协议要求的 `content` 数组（单条文本项）。
fn content_text(text: &str) -> Value {
    json!({
        "content": [
            { "type": "text", "text": text }
        ]
    })
}

/// 构造两段式 `content` 数组：先是元信息，再是正文原文。
///
/// 正文单独成项而不是塞进 JSON —— 否则换行会变成 `\n` 转义，
/// 读代码时既难读也容易在后续引用时出错。
fn content_meta_and_body(meta: &str, body: &str) -> Value {
    json!({
        "content": [
            { "type": "text", "text": meta },
            { "type": "text", "text": body }
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn combine_without_excludes_is_pattern_verbatim() {
        assert_eq!(combine_query("ext:rs", &[]), "ext:rs");
        assert_eq!(combine_query("", &[]), "");
    }

    #[test]
    fn combine_appends_not_terms() {
        assert_eq!(
            combine_query("ext:cs", &v(&[r"\obj\", r"\.git\"])),
            r#"ext:cs !\obj\ !\.git\"#
        );
    }

    #[test]
    fn combine_with_empty_pattern_keeps_only_excludes() {
        assert_eq!(combine_query("", &v(&[r"\obj\"])), r#"!\obj\"#);
    }

    #[test]
    fn regex_term_wraps_only_when_enabled_and_nonempty() {
        assert_eq!(regex_term("^README", true), "regex:^README");
        assert_eq!(regex_term("^README", false), "^README");
        // 空 pattern 不包 —— `regex:` 后面没东西会变成无效项。
        assert_eq!(regex_term("", true), "");
        assert_eq!(regex_term("", false), "");
        // 与 exclude 组合时只有 pattern 带前缀。
        assert_eq!(
            combine_query(&regex_term(r"^.*\.rs$", true), &v(&[r"\obj\"])),
            r#"regex:^.*\.rs$ !\obj\"#
        );
    }

    #[test]
    fn exclude_arg_accepts_string_and_array() {
        let one = json!({ "exclude": r"\obj\" });
        assert_eq!(exclude_arg(&one).unwrap(), v(&[r"\obj\"]));
        let many = json!({ "exclude": [r"\obj\", "  ", r"\target\"] });
        assert_eq!(
            exclude_arg(&many).unwrap(),
            v(&[r"\obj\", r"\target\"]),
            "空串项应被忽略"
        );
        assert!(exclude_arg(&json!({})).unwrap().is_empty());
        assert!(exclude_arg(&json!({ "exclude": null })).unwrap().is_empty());
    }

    #[test]
    fn exclude_stringified_array_is_expanded() {
        // 客户端文本化传输的实锤形态：`["\\.git\\", "\\.vs\\"]` 整串落进
        // String 分支。不展开的话它就是一个 NOT 词，查询被引号/逗号毒化。
        let stringified = json!({ "exclude": "[\"\\\\.git\\\\\", \"\\\\.vs\\\\\"]" });
        assert_eq!(
            exclude_arg(&stringified).unwrap(),
            v(&[r"\.git\", r"\.vs\"])
        );
    }

    #[test]
    fn exclude_stringified_array_with_non_string_item_is_invalid() {
        let err = exclude_arg(&json!({ "exclude": "[\"a\", 1]" })).unwrap_err();
        assert!(err.1.contains("every item of 'exclude'"), "{}", err.1);
    }

    #[test]
    fn exclude_bracket_shaped_but_unparseable_is_invalid() {
        // `\.` 不是合法 JSON 转义 —— 模型按路径直觉写单反斜杠就会到这里。
        // 宁可报错也不静默放过：静默失效正是这次要修的病。
        let err = exclude_arg(&json!({ "exclude": "[\"\\.git\\\"]" })).unwrap_err();
        assert!(err.1.contains("stringified"), "{}", err.1);
    }

    #[test]
    fn exclude_bare_string_without_brackets_stays_single_term() {
        let bare = json!({ "exclude": r"\.git\" });
        assert_eq!(exclude_arg(&bare).unwrap(), v(&[r"\.git\"]));
    }

    #[test]
    fn exclude_arg_collapses_doubled_backslashes() {
        // 1.1.4 实机实测：`\\target\\` 一条都没排除掉且不报错（30 条 vs 22 条），
        // 因为 Everything 拿它当字面路径片段匹配。这里确认参数层已经折叠。
        let doubled = json!({ "exclude": [r"\\target\\", r"\\obj\\"] });
        assert_eq!(
            exclude_arg(&doubled).unwrap(),
            v(&[r"\target\", r"\obj\"]),
            "重复反斜杠要折叠成单个"
        );
        // UNC 排除项（排除整个共享）同样只留单个反斜杠：Everything 对完整路径
        // 做子串匹配，`\NAS\old\` 与 `\\NAS\old\` 命中同一批文件。
        assert_eq!(
            exclude_arg(&json!({ "exclude": r"\\NAS\old\" })).unwrap(),
            v(&[r"\NAS\old\"])
        );
        // 没有重复反斜杠的项原样保留（含搜索函数与普通名字）。
        for ok in [r"\obj\", "ext:tmp", "node_modules", r"dm:lastweek"] {
            assert_eq!(
                exclude_arg(&json!({ "exclude": ok })).unwrap(),
                v(&[ok]),
                "{ok} 不该被改动"
            );
        }
    }

    #[test]
    fn timeout_arg_rejects_values_that_used_to_truncate_silently() {
        // 缺省走默认值。
        assert_eq!(timeout_arg(&json!({}), 10_000).unwrap(), 10_000);
        assert_eq!(timeout_arg(&json!({ "timeout_ms": null }), 7).unwrap(), 7);
        // 正常值原样通过；服务端上限本身可用。
        assert_eq!(
            timeout_arg(&json!({ "timeout_ms": 30_000 }), 1).unwrap(),
            30_000
        );
        assert_eq!(
            timeout_arg(&json!({ "timeout_ms": MAX_TIMEOUT_MS }), 1).unwrap(),
            MAX_TIMEOUT_MS
        );
        // 2^32 原先 `as u32` 截成 0 → 等待循环一次不跑 → "search timeout after 0 ms"。
        // 0 等价于立刻放弃，同样按写错处理；超过服务端上限同样拒绝
        // （防止单次搜索长期占住共享查询锁）。
        for bad in [
            0u64,
            MAX_TIMEOUT_MS as u64 + 1,
            u32::MAX as u64,
            1u64 << 32,
            u64::MAX,
        ] {
            let e = timeout_arg(&json!({ "timeout_ms": bad }), 1).unwrap_err();
            assert_eq!(e.0, INVALID_PARAMS, "timeout_ms={bad}");
            assert!(e.1.contains("timeout_ms"), "{}", e.1);
            assert!(e.1.contains("between 1 and"), "{}", e.1);
        }
    }

    #[test]
    fn folder_warning_distinguishes_empty_from_wrong_path() {
        // 真实存在的目录：没有话要说。
        let dir = std::env::temp_dir();
        assert_eq!(folder_warning(&dir.to_string_lossy()), None);

        // 真实存在的文件：提醒改用 read_file。
        let file = dir.join("everything_mcp_folder_warning_probe.txt");
        std::fs::write(&file, b"x").unwrap();
        let w = folder_warning(&file.to_string_lossy()).expect("文件应给提示");
        assert!(w.contains("is a file"), "{w}");
        assert!(w.contains("read_file"), "{w}");
        let _ = std::fs::remove_file(&file);

        // 不存在的路径：说清「空结果是必然的」，并点出网络共享未索引这一可能。
        let missing = dir.join("everything_mcp_no_such_dir_probe");
        let w = folder_warning(&missing.to_string_lossy()).expect("缺失路径应给提示");
        assert!(w.contains("does not exist"), "{w}");
        assert!(w.contains("Indexes"), "{w}");

        // UNC 不做 metadata 探测（防 SMB 凭据协商），只给通用提示。
        let w = folder_warning(r"\\evil.example\share\docs").expect("UNC 应给提示");
        assert!(w.contains("Indexes"), "{w}");
    }

    #[test]
    fn exclude_arg_rejects_bad_shapes_and_control_chars() {
        let e = exclude_arg(&json!({ "exclude": 42 })).unwrap_err();
        assert_eq!(e.0, INVALID_PARAMS);
        let e = exclude_arg(&json!({ "exclude": [1, "ok"] })).unwrap_err();
        assert_eq!(e.0, INVALID_PARAMS);
        assert!(e.1.contains("every item"));
        let e = exclude_arg(&json!({ "exclude": "a\tb" })).unwrap_err();
        assert_eq!(e.0, INVALID_PARAMS);
    }

    #[test]
    fn search_inputs_are_length_capped() {
        let too_long = "a".repeat(validate::MAX_INPUT_BYTES + 1);
        // pattern / filter / exclude 单条超限。
        assert!(pattern_arg(&json!({ "pattern": too_long })).is_err());
        assert!(optional_text_arg(&json!({ "filter": too_long }), "filter").is_err());
        assert!(exclude_arg(&json!({ "exclude": [too_long] })).is_err());
        // exclude 总量超限（每条都不超、合计超）。
        let chunk = "b".repeat(validate::MAX_INPUT_BYTES / 2);
        assert!(exclude_arg(&json!({ "exclude": [chunk.clone(), chunk.clone(), chunk] })).is_err());
        // exclude 条数超限。
        let many: Vec<String> = (0..300).map(|i| format!("x{i}")).collect();
        assert!(exclude_arg(&json!({ "exclude": many })).is_err());
        // 正常量级不受影响。
        assert!(exclude_arg(&json!({ "exclude": [r"\obj\", r"\target\"] })).is_ok());
        assert!(pattern_arg(&json!({ "pattern": "ext:rs" })).is_ok());
        // grep 正则 pattern 的控制字符（tab 除外）在触达搜索层前拒绝。
        let e = dispatch("grep", &json!({ "folder": r"C:\", "pattern": "a\u{0}b" })).unwrap_err();
        assert_eq!(e.0, INVALID_PARAMS);
        assert!(e.1.contains("control"), "{}", e.1);
    }

    #[test]
    fn heavy_semaphore_bounds_concurrency() {
        assert!(is_heavy_tool("grep"));
        assert!(is_heavy_tool("search_everywhere"));
        assert!(!is_heavy_tool("server_diagnostics"));
        assert!(!is_heavy_tool("unknown_tool"));
        // 取满名额后 try 失败，归还一个后恢复。
        // 注意：其它并行测试可能同时持有名额（dispatch 重型工具），
        // 因此只断言「取满到上限为止」这一不变量，不断言绝对计数。
        let mut guards = Vec::new();
        while let Some(g) = try_acquire_heavy() {
            guards.push(g);
            assert!(guards.len() <= MAX_CONCURRENT_HEAVY);
        }
        assert!(try_acquire_heavy().is_none());
        guards.pop();
        // 归还后至少能再取一个（除非恰有并行测试抢走 —— 那同样
        // 说明信号量在工作；为免假失败，只在取不到时不强断言）。
        let _ = try_acquire_heavy();
    }

    #[test]
    fn diagnostics_redaction_hides_user_paths_and_bind_ip() {
        let vars = vec![
            ("LOCALAPPDATA", r"C:\Users\alice\AppData\Local".to_string()),
            ("USERPROFILE", r"C:\Users\alice".to_string()),
        ];
        assert_eq!(
            redact_path_with(
                r"C:\Users\alice\AppData\Local\everything-mcp\plugin.log",
                &vars
            ),
            r"%LOCALAPPDATA%\everything-mcp\plugin.log"
        );
        assert_eq!(
            redact_path_with(r"c:\users\ALICE\Documents\x.txt", &vars),
            r"%USERPROFILE%\Documents\x.txt"
        );
        // 前缀边界：alice2 不是 alice 的子路径。
        assert_eq!(
            redact_path_with(r"C:\Users\alice2\x.txt", &vars),
            r"C:\Users\alice2\x.txt"
        );
        assert_eq!(redact_path_with(r"D:\proj\x.txt", &vars), r"D:\proj\x.txt");

        assert_eq!(bind_scope("127.0.0.1"), "loopback");
        assert_eq!(bind_scope("::1"), "loopback");
        assert_eq!(bind_scope("0.0.0.0"), "all-interfaces");
        assert_eq!(bind_scope("192.168.1.5"), "specific-address");
    }

    #[test]
    fn pattern_arg_translates_globstar_prefix() {
        assert_eq!(
            pattern_arg(&json!({ "pattern": "**/*.cs" })).unwrap(),
            "*.cs"
        );
        assert_eq!(
            pattern_arg(&json!({ "pattern": "  **\\*.cs  " })).unwrap(),
            "*.cs"
        );
        // 中间的 globstar 无法忠实翻译，原样保留。
        assert_eq!(
            pattern_arg(&json!({ "pattern": "src/**/*.cs" })).unwrap(),
            "src/**/*.cs"
        );
    }

    #[test]
    fn action_arg_maps_synonyms_and_rejects_junk() {
        use plugin::journal::Action::*;
        // 缺省 / 空串 / any 都表示不限。
        assert_eq!(action_arg(&json!({})).unwrap(), None);
        assert_eq!(action_arg(&json!({ "action": null })).unwrap(), None);
        assert_eq!(action_arg(&json!({ "action": "" })).unwrap(), None);
        assert_eq!(action_arg(&json!({ "action": "any" })).unwrap(), None);
        assert_eq!(action_arg(&json!({ "action": "ANY" })).unwrap(), None);

        // 大小写不敏感；顺手收几个 LLM 常写的同义字与动词原形。
        assert_eq!(
            action_arg(&json!({ "action": "created" })).unwrap(),
            Some(Created)
        );
        assert_eq!(
            action_arg(&json!({ "action": "Deleted" })).unwrap(),
            Some(Deleted)
        );
        assert_eq!(
            action_arg(&json!({ "action": "modified" })).unwrap(),
            Some(Modified)
        );
        assert_eq!(
            action_arg(&json!({ "action": "updated" })).unwrap(),
            Some(Modified)
        );
        assert_eq!(
            action_arg(&json!({ "action": "removed" })).unwrap(),
            Some(Deleted)
        );
        assert_eq!(
            action_arg(&json!({ "action": "rename" })).unwrap(),
            Some(Renamed)
        );
        assert_eq!(
            action_arg(&json!({ "action": "move" })).unwrap(),
            Some(Moved)
        );

        // 消息必须列出合法值，让 LLM 一次改对。
        let e = action_arg(&json!({ "action": "destoryed" })).unwrap_err();
        assert_eq!(e.0, INVALID_PARAMS);
        assert!(
            e.1.contains("created") && e.1.contains("renamed"),
            "{}",
            e.1
        );
        let e = action_arg(&json!({ "action": ["created"] })).unwrap_err();
        assert_eq!(e.0, INVALID_PARAMS);
    }

    #[test]
    fn timestamp_arg_normalizes_and_rejects_bad_types() {
        assert_eq!(timestamp_arg(&json!({}), "since").unwrap(), None);
        assert_eq!(
            timestamp_arg(&json!({ "since": "  " }), "since").unwrap(),
            None
        );
        assert_eq!(
            timestamp_arg(&json!({ "since": "2026-09-23" }), "since").unwrap(),
            Some("2026-09-23 00:00:00".to_string())
        );

        let e = timestamp_arg(&json!({ "until": "昨天" }), "until").unwrap_err();
        assert_eq!(e.0, INVALID_PARAMS);
        assert!(e.1.contains("until"), "{}", e.1);
        // 数字会被 literal 的 normalize_timestamp 当 unix 秒收下，所以类型
        // 错误用小数来试。
        let e = timestamp_arg(&json!({ "since": 3.5 }), "since").unwrap_err();
        assert_eq!(e.0, INVALID_PARAMS);
    }

    #[test]
    fn optional_text_arg_trims_and_rejects_control_chars() {
        assert_eq!(optional_text_arg(&json!({}), "path").unwrap(), None);
        assert_eq!(
            optional_text_arg(&json!({ "name": "   " }), "name").unwrap(),
            None
        );
        assert_eq!(
            optional_text_arg(&json!({ "name": "  readme  " }), "name").unwrap(),
            Some("readme".to_string())
        );
        let e = optional_text_arg(&json!({ "path": "a\tb" }), "path").unwrap_err();
        assert_eq!(e.0, INVALID_PARAMS);
        assert!(e.1.contains("path"), "{}", e.1);
        let e = optional_text_arg(&json!({ "path": 42 }), "path").unwrap_err();
        assert_eq!(e.0, INVALID_PARAMS);
    }

    #[test]
    fn bool_arg_accepts_only_json_bools() {
        assert!(!bool_arg(&json!({}), "match_case", false).unwrap());
        assert!(bool_arg(&json!({}), "match_case", true).unwrap());
        assert!(bool_arg(&json!({ "match_case": true }), "match_case", false).unwrap());
        // null 走默认值。
        assert!(bool_arg(&json!({ "match_case": null }), "match_case", true).unwrap());
        // 字符串 "false" 不是布尔 —— 必须报错，否则会被当成真值。
        let e = bool_arg(&json!({ "match_case": "false" }), "match_case", false).unwrap_err();
        assert_eq!(e.0, INVALID_PARAMS);
        assert!(e.1.contains("match_case"), "{}", e.1);
    }

    #[test]
    fn sort_arg_defaults_and_rejects_junk() {
        use plugin::search::SortKey;
        assert_eq!(sort_arg(&json!({})).unwrap(), SortKey::Name);
        assert_eq!(sort_arg(&json!({ "sort": null })).unwrap(), SortKey::Name);
        assert_eq!(sort_arg(&json!({ "sort": "size" })).unwrap(), SortKey::Size);
        assert_eq!(
            sort_arg(&json!({ "sort": "modified" })).unwrap(),
            SortKey::DateModified
        );
        // 错误消息必须列出合法值，让 LLM 一次改对。
        let e = sort_arg(&json!({ "sort": "bogus" })).unwrap_err();
        assert_eq!(e.0, INVALID_PARAMS);
        assert!(e.1.contains("modified"), "{}", e.1);
        let e = sort_arg(&json!({ "sort": 3 })).unwrap_err();
        assert_eq!(e.0, INVALID_PARAMS);
    }

    #[test]
    fn summarize_items_aggregates_counts_bytes_and_top_extensions() {
        let results = vec![
            plugin::search::SearchResult {
                name: "src".into(),
                path: "D:\\repo\\src".into(),
                is_folder: true,
                size: 0,
                modified: Some("2026-12-01T00:00:00Z".into()),
                created: None,
            },
            plugin::search::SearchResult {
                name: "main.rs".into(),
                path: "D:\\repo\\src\\main.rs".into(),
                is_folder: false,
                size: 1000,
                modified: Some("2026-12-05T12:00:00Z".into()),
                created: None,
            },
            plugin::search::SearchResult {
                name: "lib.rs".into(),
                path: "D:\\repo\\src\\lib.rs".into(),
                is_folder: false,
                size: 2000,
                modified: Some("2026-12-03T00:00:00Z".into()),
                created: None,
            },
            plugin::search::SearchResult {
                name: "README.md".into(),
                path: "D:\\repo\\README.md".into(),
                is_folder: false,
                size: 500,
                modified: None,
                created: None,
            },
        ];
        let (files, folders, bytes, newest, top_exts) = summarize_items(&results, 2);
        assert_eq!(files, 3);
        assert_eq!(folders, 1);
        assert_eq!(bytes, 3500);
        assert_eq!(newest.as_deref(), Some("2026-12-05T12:00:00Z"));
        assert_eq!(top_exts.len(), 2);
        assert_eq!(top_exts[0]["extension"], ".rs");
        assert_eq!(top_exts[0]["count"], 2);
        assert_eq!(top_exts[0]["total_bytes"], 3000);
        assert_eq!(top_exts[1]["extension"], ".md");
        assert_eq!(top_exts[1]["count"], 1);
    }
}
