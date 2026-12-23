//! search.rs
//!
//! 对主程序数据库查询的高层封装 —— 把异步 event_proc 模型包成同步等待。
//!
//! 核心思路（与 etp_server 的 RETR 阶段一致）：
//!   1. 创建一个 os_event；
//!   2. 把它的句柄存到 thread-local 槽位，作为 event_proc 的隐式 user_data；
//!   3. 调用 db_query_search —— 异步立即返回；
//!   4. WaitForSingleObject(event, timeout) —— 主线程完成查询后调用 event_proc，
//!      event_proc 在 QUERY_COMPLETE 时 SetEvent；
//!   5. 调用者从结果接口读出已就绪的数据。
//!
//! **线程模型**：
//!   - event_proc 由 Everything 主线程调用（即 db_query_search 触发的工作线程回调）；
//!   - MCP HTTP 工作线程调用 wait_for_results 等待事件；
//!   - 二者通过 os_event 同步，无需额外加锁。
//!
//! **互斥**：调用 db_query_search 之前必须持有 HOST_LOCK，
//! 因为 query 对象是全局唯一的 —— 不能并发提交两次查询。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

// windows-sys 0.59 中：
//   - HANDLE 是 *mut c_void
//   - WAIT_OBJECT_0 / WAIT_TIMEOUT / CloseHandle 在 Win32::Foundation
//   - CreateEventW / SetEvent / WaitForSingleObject 在 Win32::System::Threading
use core::ffi::c_void;
use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

/// Win32 HANDLE —— 在 windows-sys 0.59 里是 `*mut c_void`。
/// 通过 `usize` 存入 AtomicUsize；转换时保持位模式不变。
type Handle = *mut c_void;

use super::ffi_types::*;
use super::host::Host;

/// 事件回调的归属标记 —— 创建 query 对象时作为 `user_data` 传给宿主，
/// 宿主在回调里原样回传。
///
/// 2026-10 审计遗留项（事件归属无法区分）的**埋点**方案：当前只在
/// `query_event_proc` 里把 `user_data` 与等待状态一起落盘到 plugin.log。
/// 等实机数据确认「外来事件的 user_data 确实不等于本标记」后，再把它
/// 升级成过滤器（`user_data != TAG` 直接忽略）—— 在那之前直接过滤有
/// 让所有搜索超时的风险（宿主行为与 SDK 契约不符时），所以只观测。
pub const QUERY_USER_DATA_TAG: usize = 0xE7C0_5CA1;

/// 主程序查询事件的 Rust 入口 —— 由主程序在查询完成时回调。
///
/// **注意**：这个 event_proc 会收到*所有*查询的完成事件，包括主程序 UI 自己
/// 发起的查询（它们共用同一套事件回调路径）。因此必须用 `QUERY_SUBMITTED`
/// 守卫过滤 —— 只有我们自己提交过查询、正在等待结果时才允许 SetEvent，
/// 否则会被无关事件提前唤醒、读到空结果（etp_server.c 用 `c->is_query`
/// 做同样的过滤）。
///
/// **埋点**（不影响行为）：只在两类「可能影响正确性」的事件上写日志 ——
/// 等待窗口内到达的事件（可能是外来事件，会误唤醒）与我们自己的迟到事件
/// （`user_data` 命中标记但已不在等待，可能污染下一次等待）。日志形态：
/// `query_event: evtype=... user_data=0x... ours=true|false submitted=true|false`
/// 收集一段时间后即可判断能否用 user_data 做归属过滤。
///
/// # Safety
/// `user_data` 由宿主原样回传，只做数值比较；事件句柄通过 `EVENT_SLOT` 传递。
pub unsafe extern "system" fn query_event_proc(user_data: *mut core::ffi::c_void, evtype: i32) {
    if evtype != db_event::QUERY_COMPLETE && evtype != db_event::SORT_COMPLETE {
        return;
    }
    // 注意：不要在这里加 `user_data != QUERY_USER_DATA_TAG` 过滤。
    // 标记目前只是埋点（见 QUERY_USER_DATA_TAG 文档）：宿主是否在所有
    // 回调里都原样回传 user_data 还没有实机数据证实，贸然过滤可能让
    // 所有搜索都等不到完成事件而超时。等日志数据确认后再启用。
    let submitted = QUERY_SUBMITTED.load(Ordering::SeqCst);
    let ours = user_data as usize == QUERY_USER_DATA_TAG;
    if submitted || ours {
        super::diag::write(&format!(
            "query_event: evtype={} user_data=0x{:x} ours={} submitted={}",
            if evtype == db_event::QUERY_COMPLETE {
                "QUERY_COMPLETE"
            } else {
                "SORT_COMPLETE"
            },
            user_data as usize,
            ours,
            submitted
        ));
    }
    // SORT_COMPLETE 只记日志、不唤醒：排序完成不等于查询结果就绪，
    // 提前唤醒会读到未完成的结果集。只有 QUERY_COMPLETE 才算完成。
    if evtype != db_event::QUERY_COMPLETE {
        return;
    }
    // 只有「我们已提交查询且正在等待」时才响应。
    if !submitted {
        return;
    }
    // 通知等待方：查询完成。锁内读句柄并 SetEvent —— 与等待方的
    // 「取走 + 关闭」互斥，见 EventSlot 文档。
    EventSlot::signal();
}

/// 「当前有一次由本插件提交、尚未读完结果的查询」标志。
///
/// 在提交 db_query_search2 前置位、读完结果（或放弃）后清零。
/// event_proc 只在该标志为 true 时触发等待方。
static QUERY_SUBMITTED: AtomicBool = AtomicBool::new(false);

/// 全局事件句柄槽位。
///
/// 约定：在持有 HOST_LOCK 的情况下设置 → 触发 search → 等待 → 清空。
///
/// 用 `Mutex<Option<Handle>>` 而不是裸 AtomicUsize（2026-10 审计补漏）：
/// event_proc 在 Everything 主线程上跑、等待方在工作线程上跑，两者围绕
/// 「读槽位 → SetEvent」与「清槽位 → CloseHandle」是四次独立操作 ——
/// 原子槽位下 event_proc 可能先读到句柄、随后等待方关闭它，SetEvent
/// 落在已关闭（甚至被系统复用给别的对象）的句柄上。互斥后 event_proc
/// 的「读 + SetEvent」与等待方的「取走 + 关闭」不会交错：取值方把
/// Option 掏空的动作排在 SetEvent 之后，关闭永远不会早于信号。
struct EventSlot;
/// 句柄按 `usize` 存：裸指针不实现 Send，`Mutex<Option<Handle>>` 不能作
/// static；锁内转换，语义不变（位模式保留，见 [`Handle`] 的别名注释）。
static EVENT_SLOT: Mutex<Option<usize>> = Mutex::new(None);

impl EventSlot {
    fn store(handle: Handle) {
        *EVENT_SLOT.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle as usize);
    }
    /// event_proc 用：在锁内对当前句柄 SetEvent（没有句柄时 no-op）。
    fn signal() {
        let guard = EVENT_SLOT.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(h) = *guard {
            unsafe { SetEvent(h as Handle) };
        }
    }
    /// 等待方用：先掏空槽位（锁内），再关闭句柄 —— 关闭必然发生在任何
    /// 可能拿着该句柄的 signal() 之后。
    fn take_and_close() {
        let h = EVENT_SLOT.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(h) = h {
            unsafe { CloseHandle(h as Handle) };
        }
    }
}

/// 一条搜索结果。
#[derive(Debug, Clone, serde::Serialize)]
pub struct SearchResult {
    pub name: String,
    pub path: String,
    pub is_folder: bool,
    pub size: u64,
    /// 修改时间，ISO 8601 UTC（`2026-09-23T11:18:31Z`）。索引项没有该时间时为 None。
    pub modified: Option<String>,
    /// 创建时间，同上。
    pub created: Option<String>,
}

/// 搜索范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchScope {
    /// 只搜直接子项 —— Everything 的 `parent:"<folder>"` 语义。
    /// list_folder 用这个。
    Children,
    /// 递归搜整棵子树 —— 路径前缀 `"<folder>\"` 语义。
    /// search_in_folder / count 用这个。
    Recursive,
    /// 整个索引（不加任何路径前缀）。search_everywhere 用这个 ——
    /// 受 `mcp_global_search` 三档开关约束，见 tools.rs 的模式闸门。
    Global,
}

/// 结果排序键。映射到 `property_get_builtin_type` 的内置属性类型 ID。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Name,
    Path,
    Size,
    Extension,
    DateModified,
    DateCreated,
    DateAccessed,
}

impl SortKey {
    /// 该排序键对应的内置属性类型 ID（见 ffi_types 的 PROPERTY_TYPE_*）。
    pub fn property_type(self) -> i32 {
        match self {
            SortKey::Name => PROPERTY_TYPE_NAME,
            SortKey::Path => PROPERTY_TYPE_PATH,
            SortKey::Size => PROPERTY_TYPE_SIZE,
            SortKey::Extension => PROPERTY_TYPE_EXTENSION,
            SortKey::DateModified => PROPERTY_TYPE_DATE_MODIFIED,
            SortKey::DateCreated => PROPERTY_TYPE_DATE_CREATED,
            SortKey::DateAccessed => PROPERTY_TYPE_DATE_ACCESSED,
        }
    }

    /// 是否需要关闭 Everything 的 fast_sort_only（传 0 走完整排序）。
    ///
    /// 实测（Everything 1.5）：fast_sort_only=1 时只有 name/path/size/
    /// modified 这类快速排序键按指定方向生效，extension/created/accessed
    /// 会忽略 descending 或退回自然序；这三者必须传 0 才能得到正确顺序。
    pub fn requires_full_sort(self) -> bool {
        matches!(
            self,
            SortKey::Extension | SortKey::DateCreated | SortKey::DateAccessed
        )
    }

    /// 规范名（回显给调用方用）。
    pub fn as_str(self) -> &'static str {
        match self {
            SortKey::Name => "name",
            SortKey::Path => "path",
            SortKey::Size => "size",
            SortKey::Extension => "extension",
            SortKey::DateModified => "modified",
            SortKey::DateCreated => "created",
            SortKey::DateAccessed => "accessed",
        }
    }

    /// 解析排序键。大小写不敏感，并收几个 LLM 常写的同义字。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "name" | "filename" => Some(SortKey::Name),
            "path" => Some(SortKey::Path),
            "size" | "filesize" => Some(SortKey::Size),
            "ext" | "extension" => Some(SortKey::Extension),
            "modified" | "date_modified" | "datemodified" | "mtime" | "date" => {
                Some(SortKey::DateModified)
            }
            "created" | "date_created" | "datecreated" | "ctime" => Some(SortKey::DateCreated),
            "accessed" | "date_accessed" | "dateaccessed" | "atime" => Some(SortKey::DateAccessed),
            _ => None,
        }
    }
}

/// 一次搜索的完整选项（范围 + 匹配开关 + 排序）。
///
/// 打包成一个结构体，避免 `search_in_folder` 的形参长到失控，也便于
/// `count` 这类只需要范围的调用方用 [`SearchOptions::for_scope`] 取默认值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchOptions {
    pub scope: SearchScope,
    /// 区分大小写（`db_query_search2` 的 match_case）。
    pub match_case: bool,
    /// 全字匹配（match_whole_word）。
    pub match_whole_word: bool,
    pub sort: SortKey,
    /// 是否降序。默认升序（按名字 A→Z）。
    pub descending: bool,
}

impl SearchOptions {
    /// 只指定范围的默认选项：不区分大小写、按名字升序。
    pub fn for_scope(scope: SearchScope) -> Self {
        Self {
            scope,
            match_case: false,
            match_whole_word: false,
            sort: SortKey::Name,
            descending: false,
        }
    }
}

/// 值带比较运算符（`size:>1mb`、`dm:>=2024-01-01`）的搜索函数名。
///
/// [`validate_scoped_pattern`] 靠它区分「函数值的比较符」与「分组的
/// `<`/`>`」：`content:<abc|123>` 里的 `<` 是分组，`size:>large` 里的
/// `>` 是比较符。值以数字或 `=` 开头时不查这张表也能判（见
/// `is_comparison_operator`），表里只列值可能是命名档位（large /
/// yesterday 之类）的函数。漏列的函数若写了命名值比较，校验会
/// fail-closed 拒绝并给出改法 —— 宁可误拒，不可放行逃逸。
const COMPARISON_FUNCTIONS: &[&str] = &[
    "size",
    "len",
    "length",
    "dm",
    "dc",
    "da",
    "dr",
    "datemodified",
    "datecreated",
    "dateaccessed",
    "daterun",
    "width",
    "height",
    "duration",
    "bitrate",
    "samplerate",
    "framerate",
    "runcount",
];

/// `chars[i]`（`<` 或 `>`）是不是搜索函数值的比较运算符。
///
/// 判定：紧跟在 `:` 后面，且值以数字/`=` 开头（`size:>1mb`、
/// `len:<=20`），或函数名在 [`COMPARISON_FUNCTIONS`] 里
/// （`size:>large`）。其余情况一律按分组符号处理 ——
/// `content:<abc>` 的 `<` 是分组，`regex:a>b` 的 `>` 是未配对的
/// 分组结束符（拒绝，见 [`validate_scoped_pattern`]）。
fn is_comparison_operator(chars: &[char], i: usize) -> bool {
    if i == 0 || chars[i - 1] != ':' {
        return false;
    }
    if matches!(chars.get(i + 1), Some(n) if n.is_ascii_digit() || *n == '=') {
        return true;
    }
    // 取冒号前的函数名（函数链 `case:size:>large` 取最后一段）。
    let mut start = i - 1;
    while start > 0
        && (chars[start - 1].is_ascii_alphanumeric()
            || chars[start - 1] == '-'
            || chars[start - 1] == '_')
    {
        start -= 1;
    }
    let name: String = chars[start..i - 1]
        .iter()
        .collect::<String>()
        .to_ascii_lowercase();
    COMPARISON_FUNCTIONS.contains(&name.as_str())
}

/// 校验 folder 范围内 pattern 能否安全地包进 `<...>` 分组。
///
/// 背景：Everything 的运算符优先级可由用户在选项里改（默认 OR 先于
/// AND，此时 `"folder\\" x | *.pdf` 恰好仍是 folder AND (x OR pdf)；
/// 改成 AND 先于 OR 后就变成 (folder AND x) OR pdf —— 结果逃出
/// folder）。把 pattern 包进分组后，两种优先级下都是
/// folder AND <pattern>。但分组本身可以被 pattern 里的符号击穿，
/// 因此包之前先校验（fail-closed，拒绝而不是转义 —— Everything 没有
/// 可靠的通用转义，`&gt:` 之类实体在 regex:/content: 里语义不明）：
///   - 未配对的 `>`（引号外、非比较运算符）会提前闭合我们的分组，
///     其后的 `| ...` 就逃出 folder —— 拒绝；
///   - 未闭合的引号会吞掉我们的闭合 `>`，语义静默变形 —— 拒绝；
///   - 未配对的 `<` 同样让分组结构与用户所写不一致 —— 拒绝；
///   - 引号内的 `>`/`<` 是字面文本（官方语法：引号内运算符按普通
///     文本处理），放行；比较运算符（`size:>1mb`）放行，见
///     [`is_comparison_operator`]。
///
/// 这道校验之外还有结果后过滤（[`ScopeFilter`]）兜底：即便宿主的
/// 解析与这里的假设不符，逃出 folder 的结果也不会被返回。
fn validate_scoped_pattern(pattern: &str) -> Result<(), String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut depth: i32 = 0;
    let mut in_quote = false;
    for (i, &c) in chars.iter().enumerate() {
        match c {
            '"' => in_quote = !in_quote,
            '<' | '>' if !in_quote => {
                if is_comparison_operator(&chars, i) {
                    continue;
                }
                if c == '<' {
                    depth += 1;
                } else if depth == 0 {
                    return Err(format!(
                        "pattern contains an unmatched '>' which would break out of the folder scope; quote it (e.g. content:\">\") or use a comparison function like 'size:>1mb'; received {pattern:?}"
                    ));
                } else {
                    depth -= 1;
                }
            }
            _ => {}
        }
    }
    if in_quote {
        return Err(format!(
            "pattern contains an unclosed double quote; close the quote or remove it; received {pattern:?}"
        ));
    }
    if depth != 0 {
        return Err(format!(
            "pattern contains an unbalanced '<' grouping; close it with '>' or remove it; received {pattern:?}"
        ));
    }
    Ok(())
}

/// 拼 Everything 搜索字符串。纯函数，单独单测。
///
/// Children：`parent:"<folder>" <<pattern>>` —— 只命中直接父文件夹。
/// Recursive：`"<folder>\" <<pattern>>` —— 引号内路径尾部带反斜杠：
///   - 反斜杠让匹配递归进子目录（Everything 对完整路径做子串匹配）；
///   - 同时避免误伤同前缀的兄弟目录 —— `everything-mcp` 不会命中
///     `everything-mcp-old` 里的文件；
///   - 文件夹自身的路径没有尾反斜杠，因此不会把文件夹本身搜出来。
///
/// pattern 一律包进 `<...>` 分组再与 folder 项 AND：Everything 的
/// 运算符优先级是用户可改的选项，不分组时 `x | *.pdf` 在
/// 「AND 先于 OR」的设置下会逃出 folder（见
/// [`validate_scoped_pattern`]）。pattern 为空时不包（空分组 `<>`
/// 语义不明），只留 folder 项。
///
/// Global：`<pattern>` 原样 —— 不加任何路径前缀、不分组、不校验，
/// 搜整个索引（范围闸门在 tools 层）。
fn build_search_string(folder: &str, pattern: &str, scope: SearchScope) -> Result<String, String> {
    if scope == SearchScope::Global {
        return Ok(pattern.to_string());
    }
    validate_scoped_pattern(pattern)?;
    // Everything 路径里几乎不会有双引号，但安全起见去掉，避免破坏引号包裹。
    let folder = folder.replace('"', "");
    let mut s = String::new();
    match scope {
        SearchScope::Children => {
            s.push_str("parent:\"");
            s.push_str(&folder);
            s.push('"');
        }
        SearchScope::Recursive => {
            let mut f = folder;
            if !f.ends_with('\\') {
                f.push('\\');
            }
            s.push('"');
            s.push_str(&f);
            s.push('"');
        }
        // Global 已在函数开头返回，这里只是让 match 穷尽 —— 不用
        // unreachable!()：panic=abort 下任何 panic 都会带走宿主进程。
        SearchScope::Global => {}
    }
    let pattern = pattern.trim();
    if !pattern.is_empty() {
        s.push_str(" <");
        s.push_str(pattern);
        s.push('>');
    }
    Ok(s)
}

/// 大小写不敏感相等。ASCII 走零分配比对；非 ASCII 退回小写化
/// （Windows 路径大小写不敏感是 Unicode 语义，只比 ASCII 会把
/// `D:\\Änderung` 与 `D:\\änderung` 判成不同目录、误杀合法结果）。
fn eq_ci(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(b)
    } else {
        a.to_lowercase() == b.to_lowercase()
    }
}

/// 大小写不敏感前缀判定，规则同 [`eq_ci`]。
fn starts_with_ci(s: &str, prefix: &str) -> bool {
    if s.is_ascii() && prefix.is_ascii() {
        s.len() >= prefix.len()
            && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
    } else {
        s.to_lowercase().starts_with(&prefix.to_lowercase())
    }
}

/// 结果的父路径是否落在 folder 范围内 —— 后过滤的判定核心，纯函数。
///
/// `folder` 须已规范化（反斜杠分隔、无尾斜杠，盘符根 `D:\\` 除外，
/// 见 [`ScopeFilter::new`]）。Recursive：父路径等于 folder（直接子项）
/// 或以 `folder\\` 开头（更深后代）—— 兄弟目录 `D:\\proj-old` 的
/// 父路径不以 `D:\\proj\\` 开头，不会误伤；folder 自身的父路径是
/// 它的上级目录，同样被排除，与搜索串的语义一致。Children：父路径
/// 必须恰等于 folder。
fn parent_in_scope(parent: &str, folder: &str, scope: SearchScope) -> bool {
    match scope {
        SearchScope::Global => true,
        SearchScope::Children => eq_ci(parent, folder),
        SearchScope::Recursive => {
            if eq_ci(parent, folder) {
                return true;
            }
            if folder.ends_with('\\') {
                // 盘符根：folder 本身带尾斜杠，前缀判定即边界判定。
                return starts_with_ci(parent, folder);
            }
            if parent.is_ascii() && folder.is_ascii() {
                parent.len() > folder.len()
                    && parent.as_bytes()[..folder.len()].eq_ignore_ascii_case(folder.as_bytes())
                    && parent.as_bytes()[folder.len()] == b'\\'
            } else {
                let p = parent.to_lowercase();
                let f = folder.to_lowercase();
                p.len() > f.len() && p.starts_with(&f) && p.as_bytes()[f.len()] == b'\\'
            }
        }
    }
}

/// 一次 folder 范围搜索的结果后过滤器。
///
/// 分组 + 校验（[`validate_scoped_pattern`]）是第一道防线；后过滤是
/// 第二道：读结果时逐条核对父路径，逃出 folder 的条目直接丢弃，
/// `total` 也按过滤后的数量报 —— 即便宿主的查询解析与假设不符
/// （运算符优先级设置、分组语义差异），返回给调用方的结果与计数
/// 也不会越界。代价是 scoped 搜索要逐条读父路径（只读路径、不读
/// 名字/时间戳的条目仍然便宜），见 `read_all`。
#[derive(Debug, Clone)]
struct ScopeFilter {
    /// 规范化后的 folder：反斜杠分隔、无尾斜杠（盘符根保留）。
    folder: String,
    scope: SearchScope,
}

impl ScopeFilter {
    /// Global 范围不需要过滤，返回 `None`。
    fn new(folder: &str, scope: SearchScope) -> Option<Self> {
        if scope == SearchScope::Global {
            return None;
        }
        let mut f = folder.replace('/', "\\").replace('"', "");
        if f.len() == 2 && f.as_bytes()[1] == b':' {
            f.push('\\'); // "D:" → "D:\\"
        }
        while f.len() > 3 && f.ends_with('\\') {
            f.pop();
        }
        Some(Self { folder: f, scope })
    }

    fn accepts_parent(&self, parent: &str) -> bool {
        parent_in_scope(parent, &self.folder, self.scope)
    }
}

/// 单次响应里结果条目的 JSON 字节预算（512 KiB）。
///
/// 为什么需要它、而不只是 `max_results` 上限：条目字节数随路径长度变化，
/// 275 字节/条只是 `C:\Windows\System32` 那种短路径的实测值；深目录加长文件名
/// 下同样 2000 条可以大出好几倍。**条数上限管的是「结果还有没有用」，
/// 字节预算管的才是「调用方能不能把这份 JSON 读下来」**，两者不能互相替代。
///
/// 为什么是 512 KiB 而不是更小：本服务是本地回环，实测 548 KiB 的响应 53 ms
/// 就传完了 —— 带宽不是约束，唯一的约束是模型的上下文。卡在半兆这个量级，
/// 既容得下约 1900 条常规条目，又不会大到模型读不动。
///
/// 命中预算时**至少保留一条**：否则调用方拿到空结果、`offset` 推不动，
/// 会卡在死循环里。单条路径最长约 32 KiB，远小于预算，这个保底恒可满足。
pub const MAX_RESULT_WINDOW_BYTES: usize = 512 * 1024;

/// 一条结果在响应 JSON 里的固定开销（不含 name / path 本身）。
///
/// 覆盖 kind（"folder"/"file"）、size（最多 20 位）、两个各 20 字符的 ISO 时间戳，
/// 外加键名、引号、逗号与缩进。实测这部分约 173 字节（见 `estimate_entry_bytes`），
/// 取 200 留出余量。
const ENTRY_JSON_OVERHEAD: usize = 200;

/// 一条结果在响应 JSON 里占用的字节数估算 —— **必须是上界**。
///
/// **反斜杠按两倍算**：JSON 里 `\` 要转义成 `\\`，而 Windows 路径几乎全是
/// 反斜杠。只按 `name + path + 常量` 估会低估约 20%，预算就被击穿：
/// 2026-09-24 实测 System32 的 2000 条 `*.dll`，按 `name + path + 160` 估出
/// 218 字节/条，实际 274 字节/条，于是 548 KB 的响应越过 512 KiB 预算却没有触发。
/// name 也一并翻倍，省得为文件名里的引号、控制字符开特例。
///
/// 纯函数，单独单测（`read_all` 需要宿主，CI 里跑不了）。
///
/// 对 `list_folder` 偏保守：它的响应只带 `name`，不带 `path`，但这里照样把
/// 完整路径算进去（实测 System32：1764 条占 345 KB，没填满 512 KiB 预算）。
/// 方向是安全的一侧 —— 预算只承诺「不超过」，不承诺「填满」——所以不值得为
/// 它把「响应是否含 path」这个形状信息从 tools 层穿透到读取层。
fn estimate_entry_bytes(name_len: usize, path_len: usize) -> usize {
    ENTRY_JSON_OVERHEAD.saturating_add(2usize.saturating_mul(name_len.saturating_add(path_len)))
}

/// 一次搜索的结果：已按 `offset`/`max_results` 截断的条目 + 未截断的命中总数。
#[derive(Debug, Clone)]
pub struct SearchOutcome {
    pub results: Vec<SearchResult>,
    /// 命中总条数（截断前的数量）。`results.len()` 小于它即说明还有更多。
    pub total: usize,
    /// 本次结果在完整命中列表中的起始下标（回显给调用方，便于翻页）。
    pub offset: usize,
}

/// 在指定文件夹下执行搜索。
///
/// `folder` 必须是绝对路径（如 `D:\source\repos\Everything-Plugin`）；
/// `pattern` 是 Everything 搜索语法（如 `*.rs`、`"readme"`、`ext:md;txt`）。
/// `offset` / `max_results` 一起圈定返回窗口。`max_results == 0` 在本层仍表示
/// 「读到末尾」，但 tools 层已不再产生 0（那里按 1..=2000 校验），保留该语义
/// 只是防御。真正兜底的是 [`MAX_RESULT_WINDOW_BYTES`]：无论条数上限多大，
/// 响应体都不会超过字节预算。
/// `timeout_ms` 是异步等待查询完成的最大时间（建议 5000–30000）。
/// `options` 决定搜索范围、匹配开关与排序。
///
/// 返回值的 `total` 不受窗口截断影响 —— 调用方据此告诉 LLM
/// 「命中的比返回的多」以及下一批的 `offset` 该取多少。
pub fn search_in_folder(
    folder: &str,
    pattern: &str,
    offset: usize,
    max_results: usize,
    timeout_ms: u32,
    options: SearchOptions,
) -> Result<SearchOutcome, String> {
    let q = submit_query(folder, pattern, options, timeout_ms)?;
    read_results(q.query, offset, max_results, q.filter.clone(), q.deadline)
}

/// 统计文件夹下匹配 `pattern` 的条目数，不读出任何名字。
///
/// 与 search_in_folder 同范围（递归子树）。为与 search 的 `total`
/// 一致（后过滤后的数量），逐条核对父路径计数 —— 不读名字/时间戳，
/// 但不再是只取 `db_query_get_result_count` 的 O(1) 快路径。
pub fn count_in_folder(folder: &str, pattern: &str, timeout_ms: u32) -> Result<usize, String> {
    let q = submit_query(
        folder,
        pattern,
        SearchOptions::for_scope(SearchScope::Recursive),
        timeout_ms,
    )?;
    count_results(q.query, q.filter.clone(), q.deadline)
}

/// 在整个 Everything 索引上按 pattern 搜索（不限文件夹）。
///
/// 与 search_in_folder 的差别只有范围：搜索串不带任何路径前缀，因此会命中
/// 所有已索引位置（本地磁盘 + 网络共享）。**调用前必须过 tools.rs 的
/// `mcp_global_search` 模式闸门** —— 这一层只管搜，不管权限。
/// `options.scope` 在这里被强制为 [`SearchScope::Global`]。
pub fn search_everywhere(
    pattern: &str,
    offset: usize,
    max_results: usize,
    timeout_ms: u32,
    options: SearchOptions,
) -> Result<SearchOutcome, String> {
    let options = SearchOptions {
        scope: SearchScope::Global,
        ..options
    };
    let q = submit_query("", pattern, options, timeout_ms)?;
    read_results(q.query, offset, max_results, q.filter.clone(), q.deadline)
}

/// 一次已提交且已完成的查询。
///
/// 三个字段必须一起活到结果（或计数）读完：
///   - `query`      ：结果读取的目标句柄；
///   - `_keepalive` ：搜索串保活守卫（后台查询线程整个查询期间都可能读它）；
///   - `_host_lock` ：主机互斥锁。read_results / count_results 还要 marshal
///     到主线程并触碰同一个 query 对象，全程不能并发第二次查询。
///
/// 字段声明顺序即 Drop 顺序：先释放缓冲区，最后才解锁。
struct CompletedQuery {
    query: DbQueryHandle,
    deadline: Instant,
    /// 结果后过滤器（Global 为 None）—— 读结果/计数时逐条核对父路径。
    filter: Option<ScopeFilter>,
    _keepalive: LeakedBuf,
    _host_lock: std::sync::MutexGuard<'static, ()>,
}

/// 提交一次查询并阻塞等待其完成。成功时返回 [`CompletedQuery`]（调用方持有
/// 它直到读完结果/计数）；超时会取消查询并返回错误。
///
/// 实现细节：
///   - 按 options.scope 拼 Everything 搜索字符串限定文件夹（见 build_search_string）；
///   - 主程序异步执行查询，我们用 Win32 事件等待 QUERY_COMPLETE 回调；
///   - 完成后 query 即可读结果（读取仍需 marshal 到主线程，由调用方负责）。
fn submit_query(
    folder: &str,
    pattern: &str,
    options: SearchOptions,
    timeout_ms: u32,
) -> Result<CompletedQuery, String> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
    let host = Host::get().ok_or("host not initialized (PM_INIT not received)")?;

    // 安全护栏：阻止搜索空目录或异常短路径导致的全部磁盘扫描。
    // Global 范围本来就没有 folder（空串是唯一合法值），不受此限。
    if folder.is_empty() && options.scope != SearchScope::Global {
        return Err("folder must not be empty".into());
    }

    // 1. 拼接 Everything 搜索字符串（限定范围 + 分组后的用户 pattern）。
    //    pattern 含未配对 '>'/未闭合引号时在这里 fail-closed 拒绝，
    //    不进宿主查询（见 validate_scoped_pattern）。
    let search_string = build_search_string(folder, pattern, options.scope)?;
    let filter = ScopeFilter::new(folder, options.scope);

    // 泄漏上限：历次超时已泄漏的搜索串累计到上限后拒绝新搜索。
    // 每次超时泄一条串（几个 KB）本身无害，但无上限时反复超时
    // （如 content: 扫大树）能把宿主进程内存慢慢吃光。
    let leaked_count = LEAKED_SEARCH_BUFFERS.load(Ordering::Relaxed);
    if leak_cap_reached(leaked_count) {
        return Err(format!(
            "too many timed-out searches ({leaked_count} search buffers leaked to protect the host process); restart Everything to reset, and narrow future searches (ext:, exclude, subfolder) so they finish within timeout_ms"
        ));
    }

    // 2. 加锁、创建事件、设置槽位、提交查询、等待。
    let guard = loop {
        if crate::mcp::server::shutting_down() || Instant::now() >= deadline {
            return Err("search cancelled or timed out while queued".into());
        }
        match super::host::HOST_LOCK.try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::Poisoned(p)) => break p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(5))
            }
        }
    };
    let search = host.db_query_search.ok_or("db_query_search2 null")?;

    // 把 UTF-8 字符串末尾补 null，供主程序读取。
    let mut search_bytes = search_string.into_bytes();
    search_bytes.push(0);

    // 创建一个自动重置事件 —— 主程序 SetEvent 后状态自动变回 non-signaled。
    // windows-sys 0.59 的 CreateEventW 第一个参数是 *const SECURITY_ATTRIBUTES，
    // 因此需要 Win32_Security feature；这里传 null 表示默认属性。
    let event = unsafe {
        CreateEventW(
            core::ptr::null(), // lpEventAttributes
            0,                 // bManualReset = FALSE（自动重置）
            0,                 // bInitialState = FALSE
            core::ptr::null(), // lpName
        )
    };
    if event.is_null() {
        return Err("CreateEventW failed".into());
    }

    // 提交搜索。
    // 参数表严格按 etp_server.c 中 everything_plugin_db_query_search2 的调用形式：
    // 大量参数传 0/NULL，仅保留 force/allow_*/clear_* 这些必要开关。
    if super::diag::verbose_enabled() {
        super::diag::verbose(&format!(
            "submit_query: search_bytes_len={} search={:?}",
            search_bytes.len(),
            std::str::from_utf8(&search_bytes).unwrap_or("<utf8err>")
        ));
    }

    // 把事件放进槽位，以便 event_proc 找到它。
    // 放在所有可能提前返回的检查之后，避免槽位残留失效句柄。
    EventSlot::store(event);

    // 关键：db_query_search2 必须从 Everything 主线程上发起，否则会崩溃
    // （主程序的 TLS / 线程状态只在主线程上有效）。
    // 通过 main_thread::invoke_c 把这次调用 marshal 到主线程的 wndproc 里。
    // db_query_search2 本身是异步的：提交后立即返回，真正的查询在主程序后台线程
    // 上跑，完成时通过 event_proc 触发我们这里 SetEvent 的事件。
    //
    // query 对象的懒创建也放在同一个主线程任务里完成（db_query_create 同样有
    // 主线程亲和性），句柄通过 ctx.query 写回给本函数后续使用。
    // SearchCtx 必须活到主线程完成调用为止 —— invoke_c 阻塞返回后才释放。
    //
    // search_bytes 必须保活到结果读出之后：异步查询在后台线程执行期间
    // 仍可能读取 search_string。因此移到堆上由 LeakedBuf 在 CompletedQuery
    // 析构时回收，不能像栈上 Vec 那样在提交后就释放。
    let leaked = LeakedBuf(search_bytes.into_boxed_slice());
    let ctx = Box::new(SearchCtx {
        search_fn: search,
        query: core::ptr::null_mut(),
        search_bytes: leaked.0.as_ptr(),
        options,
        error: None,
    });
    // 提交前置位守卫：只有这次提交触发的完成事件才允许唤醒等待方，
    // 挡住主程序 UI 自己的查询完成事件。
    // 注意：db_query_search2 是异步的 —— 提交返回后查询仍在后台跑，
    // 因此守卫必须保持到等待结束，不能在提交后就撤（etp_server.c 的
    // c->is_query 同样是在 event_proc 收到完成事件后才清零）。
    QUERY_SUBMITTED.store(true, Ordering::SeqCst);
    let raw_ctx = Box::into_raw(ctx) as *mut core::ffi::c_void;
    let r = super::main_thread::invoke_until(run_search_on_main, raw_ctx, deadline);
    // 无论成败都回收 ctx —— run_search_on_main 不持有它超过调用期。
    let mut ctx = unsafe { Box::from_raw(raw_ctx as *mut SearchCtx) };
    let query = ctx.query;
    let setup_err = match r {
        Ok(()) => ctx.error.take(),
        Err(e) => Some(format!("db_query_search2 invoke failed: {}", e)),
    };
    drop(ctx);
    if let Some(e) = setup_err {
        // 查询未提交成功 —— 此时撤守卫是安全的。
        QUERY_SUBMITTED.store(false, Ordering::SeqCst);
        EventSlot::take_and_close();
        return Err(e);
    }

    // WaitForSingleObject 第一个参数是 HANDLE (isize)。
    let mut signaled = false;
    while !crate::mcp::server::shutting_down() {
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            break;
        }
        let step = remain.as_millis().clamp(1, 200) as u32;
        let r = unsafe { WaitForSingleObject(event, step) };
        if r == WAIT_OBJECT_0 {
            signaled = true;
            break;
        }
        if r != WAIT_TIMEOUT {
            break;
        }
    }

    // 等待结束（无论是否等到）即撤守卫 —— 之后再来完成事件都与本次无关。
    QUERY_SUBMITTED.store(false, Ordering::SeqCst);
    if super::diag::verbose_enabled() {
        super::diag::verbose(&format!(
            "submit_query: wait done signaled={} waited={}ms",
            signaled,
            timeout_ms.saturating_sub(
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u32
            )
        ));
    }
    EventSlot::take_and_close();

    if !signaled {
        // 取消查询以免后续调用受影响 —— 主程序文档建议在放弃时调用。
        // db_query_cancel 与 search2/结果读取一样有主线程亲和性（query
        // 对象归主线程所有），因此同样 marshal 过去，不能在本线程直接调。
        // 此刻仍持有 HOST_LOCK —— 主线程 wndproc 不取该锁，不会死锁。
        cancel_query(query, deadline);
        // 关键：后台查询可能仍在读 search_string（cancel 可能不存在、
        // 也无法证明已生效），缓冲区绝不能在这里 free —— 泄漏它。
        // 见 LeakedBuf 的文档。查询对象本身由全局槽位复用，不动。
        leaked.leak_forever();
        return Err(format!(
            "search timeout after {} ms — narrow the scope (ext:, exclude, subfolder) or raise timeout_ms \
             (content:/utf8content: over a large tree need far more than the 10 s default)",
            timeout_ms
        ));
    }

    // 查询已完成 —— 句柄、保活守卫、主机锁一并交还给调用方，
    // 直到它读完结果（或计数）才释放。
    Ok(CompletedQuery {
        query,
        deadline,
        filter,
        _keepalive: leaked,
        _host_lock: guard,
    })
}

/// 堆上搜索字符串的保活守卫。
///
/// db_query_search2 是异步的 —— 后台查询线程在整个查询期间都可能读取
/// search_string 指针，因此提交方不能在调用返回后就释放它。这个守卫
/// 直接持有 `Box<[u8]>` 保活到 CompletedQuery 析构（那时查询已完成、
/// 结果已复制），由 Box 的 Drop 统一回收。
///
/// （旧实现存 `&'static mut [u8]` 并在 Drop 里
/// `Box::from_raw(ptr.as_mut_ptr())` —— 那是 `Box<u8>` 的布局，
/// 与 `Box<[u8]>` 的胖指针不一致，属于 UB。直接存 Box 消除整类问题。）
///
/// **放弃路径（超时/取消）绝不能走 Drop**：`db_query_cancel` 可能不存在
/// （宿主未导出），即便存在，返回也无法证明后台线程已停止读取指针。
/// 提前 free 就是宿主进程内的 use-after-free。因此放弃时调用
/// [`LeakedBuf::leak_forever`] 刻意泄漏 —— 每次超时最多泄一条搜索串
/// （几个 KB），确定性的安全永远优先于理论上的回收。累计泄漏有上限
/// （[`MAX_LEAKED_SEARCH_BUFFERS`]），超限后拒绝新搜索，防反复超时
/// 把宿主内存吃光。
struct LeakedBuf(Box<[u8]>);

/// 已泄漏的搜索串计数（进程级，只增不减）。
static LEAKED_SEARCH_BUFFERS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// 累计泄漏上限。单条搜索串受入参长度上限约束（pattern/exclude 各
/// 8 KiB 量级），256 条最坏约数 MiB —— 对宿主进程可忽略；到这个量级
/// 说明搜索在系统性超时，继续放行只会继续泄漏，拒绝并提示重启更诚实。
const MAX_LEAKED_SEARCH_BUFFERS: usize = 256;

/// 累计泄漏是否已达上限。纯函数，单独单测。
fn leak_cap_reached(count: usize) -> bool {
    count >= MAX_LEAKED_SEARCH_BUFFERS
}

impl LeakedBuf {
    /// 放弃查询时调用：让缓冲区活到进程结束，绝不归还分配器。
    fn leak_forever(self) {
        LEAKED_SEARCH_BUFFERS.fetch_add(1, Ordering::Relaxed);
        core::mem::forget(self);
    }
}

/// db_query_search2 的主线程调用上下文。
///
/// search_bytes 指向的数据由调用方（search_in_folder 栈帧上的 Vec）保活，
/// 直到 invoke_c 返回。
/// query 由 run_search_on_main 通过 ensure_query 懒创建后写回；
/// error 在 query 创建失败时写入。
struct SearchCtx {
    search_fn: super::host::DbQuerySearchFn,
    query: DbQueryHandle,
    search_bytes: *const u8,
    /// 匹配开关与排序键 —— 由 run_search_on_main 透传给 db_query_search2。
    options: SearchOptions,
    error: Option<String>,
}

/// read_results 的主线程调用上下文。结果与命中总数写回本结构体字段。
struct ReadCtx {
    query: DbQueryHandle,
    offset: usize,
    max_results: usize,
    /// 后过滤器（Global 为 None）与读结果的 deadline —— scoped 搜索
    /// 要逐条核对父路径，扫描在主线程上跑，必须能按 deadline 中止。
    filter: Option<ScopeFilter>,
    deadline: Instant,
    result: Vec<SearchResult>,
    total: usize,
    error: Option<String>,
}

/// count_results 的主线程调用上下文。
struct CountCtx {
    query: DbQueryHandle,
    filter: Option<ScopeFilter>,
    deadline: Instant,
    total: usize,
    error: Option<String>,
}

/// 在主线程 wndproc 里执行 db_query_search2。
///
/// # Safety
/// `ctx` 必须指向一个有效的、由调用方保活的 `SearchCtx`。
unsafe extern "system" fn run_search_on_main(ctx: *mut core::ffi::c_void) {
    if ctx.is_null() {
        super::diag::write("run_search_on_main: NULL ctx");
        return;
    }
    let c = &mut *(ctx as *mut SearchCtx);
    let null_str: *const u8 = c"".to_bytes().as_ptr();

    // 懒创建 db 引用与 query 对象（首次搜索时）。
    // db_query_create 与 db_query_search2 一样有主线程亲和性，因此放在这里。
    let query = match super::state::ensure_query() {
        Ok(q) => q,
        Err(e) => {
            super::diag::write(&format!("run_search_on_main: ensure_query failed: {}", e));
            c.error = Some(e);
            return;
        }
    };
    c.query = query;

    let opts = c.options;
    // 排序属性：必须取内置属性指针（NAME/SIZE/DATE_MODIFIED…）。etp_server.c 同样
    // 传有效指针而不是 NULL —— 传 NULL 会让主程序在排序阶段解引用空指针崩溃。
    let sort_type = opts.sort.property_type();
    // host 表缺失时把错误写回 ctx 由调用方返回，绝不 panic
    // （本函数是宿主回调栈帧，panic=abort 会带走宿主进程）。
    let Some(host) = Host::get() else {
        c.error = Some("host not initialized (PM_INIT not received)".into());
        return;
    };
    let sort_property = match host.property_get_builtin_type {
        Some(f) => unsafe { f(sort_type) },
        None => core::ptr::null(),
    };
    if sort_property.is_null() {
        super::diag::write(&format!(
            "run_search_on_main: property_get_builtin_type({}) returned NULL",
            sort_type
        ));
        c.error = Some("sort property unavailable".into());
        return;
    }
    // db_query_search2 的 sort_ascending：1 = 升序，0 = 降序。
    let sort_ascending = if opts.descending { 0 } else { 1 };
    // 非快速排序键必须关闭 fast_sort_only，否则 descending 方向被忽略。
    let fast_sort_only = i32::from(!opts.sort.requires_full_sort());

    if super::diag::verbose_enabled() {
        super::diag::verbose(&format!(
            "run_search_on_main: calling db_query_search2 query={:p} sort={:p} asc={} case={} ww={}...",
            query, sort_property, sort_ascending, opts.match_case, opts.match_whole_word
        ));
    }
    // 搜索函数权限位。映射来自官方 http_server 插件的注释
    // （reference/http_server-1.0.5.6/src/http_server.c:408-410）：
    //   allow_query_access → is-open: / online: / runcount: / is-running:
    //   allow_read_access  → content:（正文检索）
    //   allow_disk_access  → include-filelist:
    // 全部置 1。etp_server 传 0 是面向远程客户端的保守选择；本服务默认只监听
    // 127.0.0.1（options.rs 的 DEFAULT_BIND），且 SDK 文档
    // （docs/PLUGIN_SDK_API_CN.md:582）明确建议 MCP 场景放开这些权限位。
    // 置 0 的后果：content: 一类函数直接返回 0 条 —— 评测里「content: 搜索
    // 不可用」正是这三个 0 造成的，与 Everything 自身能力无关。
    //
    // 前 10 个 match_* / ignore_* 开关：只放开用户显式要的 case / whole word。
    // 其余保持 0。特别注意 match_regex 必须传 0 —— 实测它会把这整条搜索串
    // （含我们前置的文件夹路径）当成一个正则编译，路径里的 `\s` 之类让结果
    // 恒为 0。正则改由搜索串里的 `regex:` 搜索函数表达（见 tools.rs）。
    unsafe {
        (c.search_fn)(
            c.query,
            opts.match_case as i32,
            opts.match_whole_word as i32,
            0, // match_path
            0, // match_diacritics
            0, // match_prefix
            0, // match_suffix
            0, // ignore_punctuation
            0, // ignore_whitespace
            0, // match_regex —— 见上方注释，永远 0
            0, // hide_empty_search_results
            1, // clear_selection
            1, // clear_item_refs
            c.search_bytes,
            0, // filter_flags
            null_str,
            null_str, // filter / filter_columns
            core::ptr::null(),
            0,
            -1,
            fast_sort_only, // fast_sort_only：快速键用 1，extension/created/accessed 用 0
            sort_property,
            sort_ascending, // sort_property_type / ascending（不能是 NULL）
            core::ptr::null(),
            0, // sort 2 —— etp 同样传 NULL
            core::ptr::null(),
            0, // sort 3 —— etp 同样传 NULL
            0,
            0,
            0,
            0,
            0, // folders_first / dialog_center_x / y / track_size / track_folder
            0,
            1,
            1,
            1, // force / allow_query / allow_read / allow_disk
            0,
            SIZE_STANDARD_JEDEC,
            0,
            1,
            0,
        );
    }
    super::diag::verbose("run_search_on_main: db_query_search2 returned");
}

/// 在主线程 wndproc 里读取查询结果，写回 ctx 字段。
///
/// # Safety
/// `ctx` 必须指向一个有效的、由调用方保活的 `ReadCtx`。
unsafe extern "system" fn run_read_on_main(ctx: *mut core::ffi::c_void) {
    if ctx.is_null() {
        return;
    }
    let c = &mut *(ctx as *mut ReadCtx);
    match read_all(
        c.query,
        c.offset,
        c.max_results,
        c.filter.as_ref(),
        c.deadline,
    ) {
        Ok((v, total)) => {
            c.result = v;
            c.total = total;
        }
        Err(e) => c.error = Some(e),
    }
}

/// 在主线程 wndproc 里只读查询命中总数，写回 ctx 字段。
///
/// # Safety
/// `ctx` 必须指向一个有效的、由调用方保活的 `CountCtx`。
unsafe extern "system" fn run_count_on_main(ctx: *mut core::ffi::c_void) {
    if ctx.is_null() {
        return;
    }
    let c = &mut *(ctx as *mut CountCtx);
    // scoped 计数逐条核对父路径，与 search 的 total 同口径；
    // Global（count 不走 Global，这里只是穷尽）取宿主计数。
    let counted = match &c.filter {
        Some(filter) => count_filtered(c.query, filter, c.deadline),
        None => read_result_count(c.query),
    };
    match counted {
        Ok(n) => c.total = n,
        Err(e) => c.error = Some(e),
    }
}

/// 取消查询的主线程调用上下文。
struct CancelCtx {
    cancel: super::host::DbCancelQueryFn,
    query: DbQueryHandle,
}

/// 在主线程 wndproc 里取消一次查询。
///
/// # Safety
/// `ctx` 必须指向一个有效的、由调用方保活的 `CancelCtx`。
unsafe extern "system" fn run_cancel_on_main(ctx: *mut core::ffi::c_void) {
    if ctx.is_null() {
        return;
    }
    let c = &*(ctx as *const CancelCtx);
    unsafe { (c.cancel)(c.query) };
}

/// 放弃一次查询时调用：把 db_query_cancel marshal 到主线程执行。
///
/// 主程序没有导出该函数时静默返回（查询本体最终也会超时收场）。
/// marshal 失败也只记诊断 —— 取消是尽力而为，不该把原始错误盖掉。
fn cancel_query(query: DbQueryHandle, deadline: Instant) {
    let Some(host) = Host::get() else {
        super::diag::write("cancel_query: host not initialized");
        return;
    };
    let Some(cancel) = host.db_query_cancel else {
        super::diag::write("cancel_query: db_query_cancel not available");
        return;
    };
    let ctx = Box::new(CancelCtx { cancel, query });
    let raw = Box::into_raw(ctx) as *mut core::ffi::c_void;
    let r = super::main_thread::invoke_until(
        run_cancel_on_main,
        raw,
        deadline + Duration::from_millis(200),
    );
    // invoke_c 返回即代表主线程已执行完（或确认未执行），ctx 可以回收。
    drop(unsafe { Box::from_raw(raw as *mut CancelCtx) });
    if let Err(e) = r {
        super::diag::write(&format!("cancel_query: invoke failed: {}", e));
    }
}

/// 从已完成的 query 对象中读出结果列表与命中总数。
///
/// db_query_get_result_* 有主线程亲和性（共享同一个 query 对象的主线程
/// 所有权语义），因此 marshal 到主线程执行。
fn read_results(
    query: DbQueryHandle,
    offset: usize,
    max_results: usize,
    filter: Option<ScopeFilter>,
    deadline: Instant,
) -> Result<SearchOutcome, String> {
    let ctx = Box::new(ReadCtx {
        query,
        offset,
        max_results,
        filter,
        deadline,
        result: Vec::new(),
        total: 0,
        error: None,
    });
    let raw_ctx = Box::into_raw(ctx) as *mut core::ffi::c_void;
    let r = super::main_thread::invoke_until(run_read_on_main, raw_ctx, deadline);
    // 取回 ctx（主线程已把结果与总数写进它的字段）。
    let mut ctx = unsafe { Box::from_raw(raw_ctx as *mut ReadCtx) };
    r.map_err(|e| format!("read_results invoke failed: {}", e))?;
    match ctx.error.take() {
        Some(e) => Err(e),
        None => Ok(SearchOutcome {
            results: core::mem::take(&mut ctx.result),
            total: ctx.total,
            offset: ctx.offset,
        }),
    }
}

/// 只读查询命中总数（不碰任何条目的 name/path）。同样 marshal 到主线程。
fn count_results(
    query: DbQueryHandle,
    filter: Option<ScopeFilter>,
    deadline: Instant,
) -> Result<usize, String> {
    let ctx = Box::new(CountCtx {
        query,
        filter,
        deadline,
        total: 0,
        error: None,
    });
    let raw_ctx = Box::into_raw(ctx) as *mut core::ffi::c_void;
    let r = super::main_thread::invoke_until(run_count_on_main, raw_ctx, deadline);
    let mut ctx = unsafe { Box::from_raw(raw_ctx as *mut CountCtx) };
    r.map_err(|e| format!("count_results invoke failed: {}", e))?;
    match ctx.error.take() {
        Some(e) => Err(e),
        None => Ok(ctx.total),
    }
}

/// 读查询命中的总条数（不受 max_results 截断影响）。主线程亲和。
///
/// # Safety
/// 调用者必须持有 `host::HOST_LOCK` 且运行在 Everything 主线程上。
unsafe fn read_result_count(query: DbQueryHandle) -> Result<usize, String> {
    let host = Host::get().ok_or("host not initialized (PM_INIT not received)")?;
    let total = unsafe {
        (host
            .db_query_get_result_count
            .ok_or("get_result_count null")?)(query)
    };
    Ok(total)
}

/// 由总数、`offset`、`max_results` 算出实际要读的下标窗口 `(start, take)`。
///
/// `max_results == 0` 表示读到末尾（tools 层已不产生 0，见 `search_in_folder`
/// 文档）；`offset` 超出总数时返回空窗口（take=0）。
/// 纯函数，单独单测。
///
/// 注意这里算出的 `take` 只是**上界**：`read_all` 还会按
/// [`MAX_RESULT_WINDOW_BYTES`] 提前收尾，所以实际返回条数可能更少。
fn page_window(total: usize, offset: usize, max_results: usize) -> (usize, usize) {
    let start = offset.min(total);
    let remaining = total - start;
    let take = if max_results == 0 {
        remaining
    } else {
        remaining.min(max_results)
    };
    (start, take)
}

/// 字节预算判定：`used` 是已累计的条目字节，`entry` 是这一条的估算字节。
/// 返回 true 表示预算还容得下这一条。
///
/// `used == 0` 时恒 true —— **至少收一条**。否则调用方会拿到空结果、`offset`
/// 推不动，卡在死循环里。单条路径最长约 32 KiB，远小于预算，这个保底恒可满足。
/// 纯函数，单独单测（`read_all` 需要宿主，CI 里跑不了）。
fn fits_budget(used: usize, entry: usize) -> bool {
    used == 0 || used.saturating_add(entry) <= MAX_RESULT_WINDOW_BYTES
}

/// scoped 扫描时每隔多少条查一次 deadline。
///
/// 扫描在 Everything 主线程上跑（结果读取有主线程亲和性），逐条查
/// `Instant::now()` 太贵，完全不查又可能把主线程钉死在一次超大结果集
/// 上。1024 条读父路径是微秒到毫秒量级，这个粒度足够。
const SCAN_DEADLINE_CHECK_EVERY: usize = 1024;

/// 从已完成的 query 对象中读出窗口 `[offset, offset+max_results)` 的结果与命中总数。
/// 在主线程上运行；缓冲区生命周期自行管理。
///
/// `filter` 为 Some（Children/Recursive）时逐条核对父路径：**全部**
/// 宿主结果都要扫一遍（只读父路径），`total` 是过滤后的数量，窗口
/// 也在过滤后的序列上取 —— 这样 total 与 results 永远同口径，逃出
/// folder 的条目既不返回也不计数。窗口外的条目不读名字/时间戳。
/// `filter` 为 None（Global）时没有范围要核对，只读窗口内的条目，
/// total 直接取宿主计数。
unsafe fn read_all(
    query: DbQueryHandle,
    offset: usize,
    max_results: usize,
    filter: Option<&ScopeFilter>,
    deadline: Instant,
) -> Result<(Vec<SearchResult>, usize), String> {
    let host = Host::get().ok_or("host not initialized (PM_INIT not received)")?;
    let host_total = unsafe { read_result_count(query)? };
    // 函数指针先全部取齐再 init 缓冲区：缺任何一个都在分配前报错，
    // 不留半初始化的 utf8_buf。
    let buf_init = host.utf8_buf_init.ok_or("utf8_buf_init null")?;
    let get_name = host
        .db_query_get_result_name
        .ok_or("get_result_name null")?;
    let get_path = host
        .db_query_get_result_path
        .ok_or("get_result_path null")?;
    let is_folder_fn = host
        .db_query_is_folder_result
        .ok_or("is_folder_result null")?;
    let get_fd = host
        .db_query_get_result_indexed_fd
        .ok_or("get_indexed_fd null")?;

    // 扫描范围：scoped 扫全部（要过滤+计数），Global 只扫窗口。
    let (scan_start, scan_take) = if filter.is_some() {
        (0, host_total)
    } else {
        page_window(host_total, offset, max_results)
    };
    if super::diag::verbose_enabled() {
        super::diag::verbose(&format!(
            "read_all: host_total={} scan=[{}, {}) scoped={}",
            host_total,
            scan_start,
            scan_start + scan_take,
            filter.is_some()
        ));
    }

    let mut out: Vec<SearchResult> = Vec::new();
    let mut filtered_total = 0usize;
    let mut used_bytes = 0usize;
    let mut budget_exhausted = false;
    let mut name_buf = Utf8Buf::default();
    let mut path_buf = Utf8Buf::default();
    let mut fd = FileInfoFd::default();

    unsafe {
        buf_init(&mut name_buf);
        buf_init(&mut path_buf);
    }

    // 读出结果。包在闭包里是为了无论中途哪个 host 调用缺失、以 `?` 提前
    // 返回，下面的 utf8_buf_kill 都一定执行 —— 否则泄漏主程序分配的缓冲区。
    let read = || -> Result<(), String> {
        for i in scan_start..scan_start + scan_take {
            if i > scan_start && i % SCAN_DEADLINE_CHECK_EVERY == 0 && Instant::now() >= deadline {
                return Err(
                    "search timed out while reading results — narrow the scope (ext:, exclude, subfolder) or raise timeout_ms"
                        .into(),
                );
            }
            let parent = unsafe {
                get_path(query, i, &mut path_buf);
                path_buf.to_string()
            };
            // 后过滤：父路径不在 folder 范围内的条目直接丢弃，不计数。
            if let Some(filter) = filter {
                if !filter.accepts_parent(&parent) {
                    continue;
                }
            }
            let filtered_idx = filtered_total;
            filtered_total += 1;

            // 是否收进返回窗口：Global 时扫描范围本身就是窗口；
            // scoped 时窗口在过滤后序列上按 offset/max_results 取。
            let in_window = filter.is_none()
                || (filtered_idx >= offset && (max_results == 0 || out.len() < max_results));
            if !in_window || budget_exhausted {
                continue;
            }

            let name = unsafe {
                get_name(query, i, &mut name_buf);
                name_buf.to_string()
            };
            // db_query_get_result_path 只返回父路径（SDK 语义：不含文件名），
            // 完整路径要自己拼；盘符根（C:\）结尾时不再补分隔符。
            let mut path = parent;
            if !path.ends_with('\\') {
                path.push('\\');
            }
            path.push_str(&name);

            // 字节预算：条数上限之外的第二道闸。命中后不再收条目，
            // 但 scoped 扫描还要继续把 total 数完（至少留一条，
            // 见 fits_budget）。
            let entry_bytes = estimate_entry_bytes(name.len(), path.len());
            if !fits_budget(used_bytes, entry_bytes) {
                if super::diag::verbose_enabled() {
                    super::diag::verbose(&format!(
                        "read_all: byte budget hit at {} window entries ({} bytes)",
                        out.len(),
                        used_bytes
                    ));
                }
                budget_exhausted = true;
                if filter.is_none() {
                    // Global 的 total 已是宿主计数，不必再扫；
                    // max_results=0 时扫描范围是全部结果，继续扫
                    // 只会把预算截断拖成超时。
                    break;
                }
                continue;
            }
            used_bytes += entry_bytes;

            let is_folder = unsafe { is_folder_fn(query, i) != 0 };
            let size = unsafe {
                get_fd(query, i, &mut fd);
                if is_folder {
                    0
                } else {
                    fd.file_size()
                }
            };
            // fd 里同时带时间戳（同一结构体，读出即免费）。转成 ISO 便于 LLM 读。
            let modified = super::timefmt::filetime_to_iso(fd.date_modified);
            let created = super::timefmt::filetime_to_iso(fd.date_created);

            out.push(SearchResult {
                name,
                path,
                is_folder,
                size,
                modified,
                created,
            });
        }
        Ok(())
    }();

    // 清理 UTF-8 缓冲区。init/kill 在 PM_INIT 时都是强制依赖项，必然存在。
    if let Some(kill) = host.utf8_buf_kill {
        unsafe {
            kill(&mut name_buf);
            kill(&mut path_buf);
        }
    }

    read?;
    // Global 的 total 是宿主计数；scoped 的 total 是过滤后计数。
    let total = if filter.is_some() {
        filtered_total
    } else {
        host_total
    };
    Ok((out, total))
}

/// scoped 计数：逐条核对父路径，只数落在 folder 范围内的条目。
/// 与 [`read_all`] 的 total 同口径。在主线程上运行。
unsafe fn count_filtered(
    query: DbQueryHandle,
    filter: &ScopeFilter,
    deadline: Instant,
) -> Result<usize, String> {
    let host = Host::get().ok_or("host not initialized (PM_INIT not received)")?;
    let host_total = unsafe { read_result_count(query)? };
    let buf_init = host.utf8_buf_init.ok_or("utf8_buf_init null")?;
    let get_path = host
        .db_query_get_result_path
        .ok_or("get_result_path null")?;

    let mut path_buf = Utf8Buf::default();
    unsafe { buf_init(&mut path_buf) };
    let counted = || -> Result<usize, String> {
        let mut n = 0usize;
        for i in 0..host_total {
            if i > 0 && i % SCAN_DEADLINE_CHECK_EVERY == 0 && Instant::now() >= deadline {
                return Err(
                    "count timed out while reading results — narrow the scope (ext:, exclude, subfolder)"
                        .into(),
                );
            }
            let parent = unsafe {
                get_path(query, i, &mut path_buf);
                path_buf.to_string()
            };
            if filter.accepts_parent(&parent) {
                n += 1;
            }
        }
        Ok(n)
    }();
    if let Some(kill) = host.utf8_buf_kill {
        unsafe { kill(&mut path_buf) };
    }
    counted
}

impl Host {
    /// 所有 host 函数调用前需要持有的全局互斥锁的便捷封装。
    pub fn lock_host() -> std::sync::MutexGuard<'static, ()> {
        super::host::HOST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn children_scope_uses_parent_syntax() {
        assert_eq!(
            build_search_string(r"D:\proj", "ext:rs", SearchScope::Children).unwrap(),
            r#"parent:"D:\proj" <ext:rs>"#
        );
    }

    #[test]
    fn recursive_scope_appends_trailing_backslash() {
        assert_eq!(
            build_search_string(r"D:\proj", "ext:rs", SearchScope::Recursive).unwrap(),
            r#""D:\proj\" <ext:rs>"#
        );
    }

    #[test]
    fn recursive_scope_keeps_single_trailing_backslash() {
        // 空 pattern 不包分组，只留 folder 项。
        assert_eq!(
            build_search_string(r"D:\proj\", "", SearchScope::Recursive).unwrap(),
            r#""D:\proj\""#
        );
    }

    #[test]
    fn recursive_scope_drive_root_stays_root() {
        assert_eq!(
            build_search_string(r"D:\", "ext:rs", SearchScope::Recursive).unwrap(),
            r#""D:\" <ext:rs>"#
        );
    }

    #[test]
    fn global_scope_has_no_folder_prefix() {
        // Global 原样传 pattern —— 不加路径前缀、不分组、不校验，
        // folder 参数直接忽略。
        assert_eq!(
            build_search_string("", "*.vhd", SearchScope::Global).unwrap(),
            "*.vhd"
        );
        assert_eq!(
            build_search_string(r"C:\ignored", r"ext:pdf !\old\", SearchScope::Global).unwrap(),
            r"ext:pdf !\old\"
        );
    }

    #[test]
    fn inner_quotes_are_stripped() {
        assert_eq!(
            build_search_string("D:\\pr\"oj", "x", SearchScope::Recursive).unwrap(),
            r#""D:\proj\" <x>"#
        );
    }

    #[test]
    fn or_pattern_is_grouped_inside_folder_scope() {
        // 核心注入场景：不分组时 `x | *.pdf` 在「AND 先于 OR」的
        // Everything 设置下会变成 (folder AND x) OR *.pdf 逃出 folder；
        // 分组后两种优先级下都是 folder AND (x OR *.pdf)。
        assert_eq!(
            build_search_string(r"D:\proj", "x | *.pdf", SearchScope::Recursive).unwrap(),
            r#""D:\proj\" <x | *.pdf>"#
        );
        assert_eq!(
            build_search_string(r"D:\proj", "x | *.pdf", SearchScope::Children).unwrap(),
            r#"parent:"D:\proj" <x | *.pdf>"#
        );
        // 以 | 开头的 pattern 同样被分组关住。
        assert_eq!(
            build_search_string(r"D:\proj", "| *.pdf", SearchScope::Recursive).unwrap(),
            r#""D:\proj\" <| *.pdf>"#
        );
        // grep 的 filter/exclude 组合（combine_query 产物）走同一条路径：
        // filter 含 OR、exclude 以 !term 追加，整串一起进分组。
        assert_eq!(
            build_search_string(
                r"D:\proj",
                r"ext:rs | ext:toml !\target\",
                SearchScope::Recursive
            )
            .unwrap(),
            r#""D:\proj\" <ext:rs | ext:toml !\target\>"#
        );
        // 只有 exclude 时同样分组。
        assert_eq!(
            build_search_string(r"D:\proj", r"!\obj\", SearchScope::Children).unwrap(),
            r#"parent:"D:\proj" <!\obj\>"#
        );
    }

    #[test]
    fn comparison_and_grouped_functions_survive_validation() {
        // 比较运算符不是分组符号，不能误拒文档化的合法语法。
        for pattern in [
            "size:>1mb",
            "size:>=1mb len:<20",
            "dm:>=2024-01-01",
            "size:>large",
            "content:<abc|123>",
            "!<abc 123>",
            r#"content:">""#,
            r#""a > b" ext:md"#,
        ] {
            assert!(
                build_search_string(r"D:\proj", pattern, SearchScope::Recursive).is_ok(),
                "pattern={pattern:?}"
            );
        }
        assert_eq!(
            build_search_string(r"D:\proj", "size:>1mb", SearchScope::Recursive).unwrap(),
            r#""D:\proj\" <size:>1mb>"#
        );
    }

    #[test]
    fn scope_breaking_patterns_are_rejected() {
        // 未配对 '>' 会提前闭合分组、让其后的 OR 逃出 folder。
        for pattern in [
            "x> | *.pdf",
            "size:>1mb > | *.pdf",
            ">",
            // 未闭合引号会吞掉分组的闭合 '>'。
            "\"abc",
            "content:\"abc",
            // 未配对 '<' 让分组结构与所写不一致。
            "<abc",
            "x <y",
        ] {
            let err = build_search_string(r"D:\proj", pattern, SearchScope::Recursive)
                .expect_err("应 fail-closed 拒绝");
            assert!(!err.is_empty(), "pattern={pattern:?}");
        }
        // Children 同样拒绝；Global 不校验（范围闸门在 tools 层）。
        assert!(build_search_string(r"D:\proj", "x>", SearchScope::Children).is_err());
        assert!(build_search_string("", "x> | *.pdf", SearchScope::Global).is_ok());
    }

    #[test]
    fn parent_in_scope_recursive_rejects_siblings_and_folder_itself() {
        let f = r"D:\proj";
        // 直接子项与更深后代的父路径。
        assert!(parent_in_scope(r"D:\proj", f, SearchScope::Recursive));
        assert!(parent_in_scope(r"D:\proj\src", f, SearchScope::Recursive));
        assert!(parent_in_scope(r"D:\PROJ\Src", f, SearchScope::Recursive));
        // 兄弟目录不误伤；folder 自身（父路径是上级）不算范围内。
        assert!(!parent_in_scope(r"D:\proj-old", f, SearchScope::Recursive));
        assert!(!parent_in_scope(r"D:\proj2\src", f, SearchScope::Recursive));
        assert!(!parent_in_scope(r"D:\", f, SearchScope::Recursive));
        assert!(!parent_in_scope(r"E:\proj", f, SearchScope::Recursive));
    }

    #[test]
    fn parent_in_scope_children_requires_exact_parent() {
        let f = r"D:\proj";
        assert!(parent_in_scope(r"D:\proj", f, SearchScope::Children));
        assert!(parent_in_scope(r"d:\PROJ", f, SearchScope::Children));
        assert!(!parent_in_scope(r"D:\proj\src", f, SearchScope::Children));
        assert!(!parent_in_scope(r"D:\proj-old", f, SearchScope::Children));
    }

    #[test]
    fn parent_in_scope_drive_root_and_unc() {
        // 盘符根：整个盘都在范围内，别的盘不在。
        assert!(parent_in_scope(r"D:\", r"D:\", SearchScope::Recursive));
        assert!(parent_in_scope(
            r"D:\anything\deep",
            r"D:\",
            SearchScope::Recursive
        ));
        assert!(!parent_in_scope(
            r"E:\anything",
            r"D:\",
            SearchScope::Recursive
        ));
        assert!(parent_in_scope(r"D:\", r"D:\", SearchScope::Children));
        assert!(!parent_in_scope(r"D:\sub", r"D:\", SearchScope::Children));
        // UNC 共享下的子目录。
        let unc = r"\\server\share\proj";
        assert!(parent_in_scope(
            r"\\server\share\proj\src",
            unc,
            SearchScope::Recursive
        ));
        assert!(!parent_in_scope(
            r"\\server\share\proj-old",
            unc,
            SearchScope::Recursive
        ));
        assert!(!parent_in_scope(
            r"\\server\share",
            unc,
            SearchScope::Recursive
        ));
    }

    #[test]
    fn scope_filter_normalizes_folder() {
        let filter = ScopeFilter::new("D:/proj/", SearchScope::Recursive).unwrap();
        assert!(filter.accepts_parent(r"D:\proj\src"));
        assert!(!filter.accepts_parent(r"D:\proj-old"));
        // Global 不需要过滤器。
        assert!(ScopeFilter::new("", SearchScope::Global).is_none());
    }

    #[test]
    fn leak_cap_boundary() {
        assert!(!leak_cap_reached(0));
        assert!(!leak_cap_reached(MAX_LEAKED_SEARCH_BUFFERS - 1));
        assert!(leak_cap_reached(MAX_LEAKED_SEARCH_BUFFERS));
        assert!(leak_cap_reached(MAX_LEAKED_SEARCH_BUFFERS + 1));
    }

    #[test]
    fn page_window_clamps_offset_and_limit() {
        // 常规翻页。
        assert_eq!(page_window(100, 0, 50), (0, 50));
        assert_eq!(page_window(100, 50, 50), (50, 50));
        assert_eq!(page_window(100, 90, 50), (90, 10)); // 最后一批不足一页
                                                        // max_results == 0 表示读到末尾。
        assert_eq!(page_window(100, 40, 0), (40, 60));
        assert_eq!(page_window(100, 0, 0), (0, 100));
        // offset 越界 → 空窗口，不 panic。
        assert_eq!(page_window(100, 100, 50), (100, 0));
        assert_eq!(page_window(100, 999, 50), (100, 0));
        // 空结果集。
        assert_eq!(page_window(0, 0, 50), (0, 0));
    }

    #[test]
    fn byte_budget_always_admits_the_first_entry() {
        // 保底：无论这一条多大，预算为空时必须收下 —— 否则调用方拿到空结果、
        // offset 推不动，会卡死。单条路径最长约 32 KiB，实际到不了预算。
        assert!(fits_budget(0, MAX_RESULT_WINDOW_BYTES));
        assert!(fits_budget(0, MAX_RESULT_WINDOW_BYTES * 10));
        assert!(fits_budget(0, usize::MAX));
    }

    #[test]
    fn byte_budget_capacity_is_the_same_ballpark_as_the_entry_cap() {
        // 边界是闭区间：正好用满预算收下，超一个字节就停。
        assert!(fits_budget(MAX_RESULT_WINDOW_BYTES - 100, 100));
        assert!(!fits_budget(MAX_RESULT_WINDOW_BYTES - 100, 101));
        assert!(!fits_budget(MAX_RESULT_WINDOW_BYTES, 1));

        // 按实测条目尺寸算，512 KiB 能装约 1600 条 —— 与 RESULT_WINDOW_MAX
        // （2000 条）同一档。两道闸管的是不同东西（字节 vs 条数），但正常路径
        // 长度下不该差一个数量级，否则其中一道就成了摆设。
        let per_entry = estimate_entry_bytes(16, 43);
        let capacity = MAX_RESULT_WINDOW_BYTES / per_entry;
        assert!(fits_budget((capacity - 1) * per_entry, per_entry));
        assert!(!fits_budget(capacity * per_entry, per_entry));
        assert!((1000..2500).contains(&capacity), "capacity={capacity}");
    }

    #[test]
    fn entry_estimate_is_an_upper_bound_on_the_measured_entry() {
        // 2026-09-24 实测：System32 的 2000 条 *.dll，平均 name 16 字符、
        // path 43 字符，序列化后 274 字节/条。估算必须 ≥ 实测，否则预算被击穿
        // —— 这正是上一版（`name + path + 160` = 218）犯的错：548 KB 的响应
        // 越过了 512 KiB 预算却没有触发。
        let (name, path, measured) = (16usize, 43usize, 274usize);
        let est = estimate_entry_bytes(name, path);
        assert!(est >= measured, "est={est} measured={measured}");
        // 反斜杠按两倍算是这条公式的关键，别被「优化」掉。
        assert!(est > name + path + ENTRY_JSON_OVERHEAD, "est={est}");
        // 长路径随长度线性增长：深目录不会因为条数少就撑爆预算。
        assert!(estimate_entry_bytes(16, 200) > estimate_entry_bytes(16, 43));
        const { assert!(MAX_RESULT_WINDOW_BYTES == 512 * 1024) };
    }

    #[test]
    fn sort_key_maps_to_builtin_property_ids() {
        assert_eq!(SortKey::Name.property_type(), PROPERTY_TYPE_NAME);
        assert_eq!(SortKey::Path.property_type(), PROPERTY_TYPE_PATH);
        assert_eq!(SortKey::Size.property_type(), PROPERTY_TYPE_SIZE);
        assert_eq!(
            SortKey::DateModified.property_type(),
            PROPERTY_TYPE_DATE_MODIFIED
        );
        assert_eq!(
            SortKey::DateCreated.property_type(),
            PROPERTY_TYPE_DATE_CREATED
        );
    }

    #[test]
    fn sort_key_parses_names_and_synonyms() {
        assert_eq!(SortKey::parse(""), Some(SortKey::Name));
        assert_eq!(SortKey::parse("name"), Some(SortKey::Name));
        assert_eq!(SortKey::parse("SIZE"), Some(SortKey::Size));
        assert_eq!(SortKey::parse(" modified "), Some(SortKey::DateModified));
        assert_eq!(SortKey::parse("date"), Some(SortKey::DateModified));
        assert_eq!(SortKey::parse("created"), Some(SortKey::DateCreated));
        assert_eq!(SortKey::parse("path"), Some(SortKey::Path));
        assert_eq!(SortKey::parse("bogus"), None);
    }

    #[test]
    fn default_options_are_name_ascending_without_modifiers() {
        let o = SearchOptions::for_scope(SearchScope::Recursive);
        assert_eq!(o.scope, SearchScope::Recursive);
        assert_eq!(o.sort, SortKey::Name);
        assert!(!o.descending);
        assert!(!o.match_case && !o.match_whole_word);
    }

    /// EventSlot 的互斥语义：signal 在锁内置位、take_and_close 先掏空再
    /// 关闭，两次操作之间不存在「句柄已关闭但仍被 SetEvent」的窗口。
    /// 这里验证行为契约（置位 → 取走关闭 → 之后 signal 是 no-op）。
    #[test]
    fn event_slot_signals_then_closes_without_stale_handle() {
        let ev = unsafe {
            CreateEventW(
                core::ptr::null(),
                1, // bManualReset = TRUE，便于用 0 超时观察是否已置位
                0,
                core::ptr::null(),
            )
        };
        assert!(!ev.is_null(), "CreateEventW failed");

        EventSlot::store(ev);
        EventSlot::signal();
        assert_eq!(
            unsafe { WaitForSingleObject(ev, 0) },
            WAIT_OBJECT_0,
            "signal 应置位事件"
        );

        EventSlot::take_and_close();
        // 槽位已空：再来信号是 no-op（不会去碰已关闭的句柄）。
        EventSlot::signal();

        // SORT_COMPLETE 只记日志、不唤醒；QUERY_COMPLETE 才唤醒。
        // （与上面共用一个测试函数：EVENT_SLOT/QUERY_SUBMITTED 是
        // 全局状态，拆成两个测试并行跑会互踩。）
        let ev2 = unsafe { CreateEventW(core::ptr::null(), 1, 0, core::ptr::null()) };
        assert!(!ev2.is_null(), "CreateEventW failed");
        EventSlot::store(ev2);
        QUERY_SUBMITTED.store(true, Ordering::SeqCst);
        unsafe {
            query_event_proc(
                QUERY_USER_DATA_TAG as *mut core::ffi::c_void,
                db_event::SORT_COMPLETE,
            );
        }
        assert_eq!(
            unsafe { WaitForSingleObject(ev2, 0) },
            WAIT_TIMEOUT,
            "SORT_COMPLETE 不应唤醒等待方"
        );
        unsafe {
            query_event_proc(
                QUERY_USER_DATA_TAG as *mut core::ffi::c_void,
                db_event::QUERY_COMPLETE,
            );
        }
        assert_eq!(
            unsafe { WaitForSingleObject(ev2, 0) },
            WAIT_OBJECT_0,
            "QUERY_COMPLETE 应唤醒等待方"
        );
        QUERY_SUBMITTED.store(false, Ordering::SeqCst);
        EventSlot::take_and_close();
    }

    #[test]
    fn sort_keys_accept_extension_and_date_accessed() {
        assert_eq!(SortKey::parse("extension"), Some(SortKey::Extension));
        assert_eq!(SortKey::parse("ext"), Some(SortKey::Extension));
        assert_eq!(SortKey::parse("accessed"), Some(SortKey::DateAccessed));
        assert_eq!(SortKey::parse("date_accessed"), Some(SortKey::DateAccessed));
        assert_eq!(SortKey::Extension.property_type(), PROPERTY_TYPE_EXTENSION);
        assert_eq!(
            SortKey::DateAccessed.property_type(),
            PROPERTY_TYPE_DATE_ACCESSED
        );
        // fast_sort_only 只能对快速排序键开；非快速键必须走完整排序。
        for fast in [
            SortKey::Name,
            SortKey::Path,
            SortKey::Size,
            SortKey::DateModified,
        ] {
            assert!(!fast.requires_full_sort(), "{fast:?}");
        }
        for slow in [
            SortKey::Extension,
            SortKey::DateCreated,
            SortKey::DateAccessed,
        ] {
            assert!(slow.requires_full_sort(), "{slow:?}");
        }
    }
}
