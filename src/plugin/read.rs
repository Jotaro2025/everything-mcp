//! read.rs
//!
//! `read_file` 工具：读取单个文本文件的内容。
//!
//! 读取用 `std::fs` 直读后自行解码：UTF-16 BOM → UTF-8 BOM → 合法 UTF-8 →
//! 本机 ANSI 代码页 → UTF-8 lossy。响应里的 `encoding` 字段回显判定结果。
//!
//! **为什么不用主程序的 `utf8_basic_string_get_text_plain_file`**（2026-09-23
//! 实机实测，别重复试）：那个接口确实存在、也能调用，但
//!   1. 只按 UTF-8 解码 —— GBK/ANSI 正文经它出来整篇是 U+FFFD 替换字符；
//!   2. 读不了被别的进程独占打开的文件（实测该场景返回 NULL，os error 32）；
//!   3. 也不比我们多覆盖长路径（303 字符的路径直读正常）。
//!
//! 三条加起来它没有一条路比自解码更好，反而要占 Everything 主线程，所以
//! 最终没走它。详情见 docs/PLUGIN_SDK_API_CN.md 的 12.4 节。
//!
//! 三道闸门，顺序是「越早拒绝越省事」：
//!   1. 入参（绝对路径、非通配符）—— 纯形状问题，MCP 层报 INVALID_PARAMS；
//!   2. 敏感路径黑名单（见 [`super::sensitive`]）—— 在 stat 之前就拒，
//!      连文件是否存在都不去碰；
//!   3. 尺寸（8 MiB 文件上限）、二进制（NUL）、行窗口与字节预算。

use super::budget::ScanBudget;
use std::io::Read;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;

use windows_sys::Win32::Globalization::{MultiByteToWideChar, CP_ACP};

use super::sensitive;

// ====================================================================
// 打开句柄后的真实路径复核
// ====================================================================

/// 打开文件句柄并取回它的最终（规范化）路径。
///
/// 黑名单匹配发生在 stat 之前（见三道闸门），但黑名单是对**调用方给的
/// 字符串**判定的 —— 字符串拼写与 Win32 实际打开的文件之间还有符号链接、
/// 挂载点、subst 盘这类重定向。这层复核在句柄已打开之后做：用
/// `GetFinalPathNameByHandleW` 拿到内核解析后的真实路径，再过一遍黑名单。
///
/// 取不到最终路径（句柄在获取途中被关、网络盘不支持等）时返回 None，
/// 调用方按 fail-closed 处理 —— 敏感拦截宁可错杀不可漏放。
fn final_path_of(file: &std::fs::File) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::{
        GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED, VOLUME_NAME_DOS,
    };
    // Grow through bounded buffers up to the Windows extended-path limit.
    for cap in [260usize, 1024, 4096, 32768] {
        let mut buf = vec![0u16; cap];
        let n = unsafe {
            GetFinalPathNameByHandleW(
                std::os::windows::io::AsRawHandle::as_raw_handle(file) as _,
                buf.as_mut_ptr(),
                cap as u32,
                FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
            )
        };
        if n == 0 {
            return None;
        }
        if n < cap as u32 {
            buf.truncate(n as usize);
            return Some(String::from_utf16_lossy(&buf));
        }
    }
    None
}

/// 对已打开句柄的真实路径做黑名单复核；命中时返回统一的拒绝错误。
///
/// `display_path` 是错误信息里回显的原始入参。fail-closed：复核阶段
/// 出任何意外（拿不到最终路径）一律按命中处理。
fn recheck_open_path(file: &std::fs::File, display_path: &str) -> Result<(), ReadError> {
    let final_path = final_path_of(file).ok_or_else(|| {
        ReadError::at(
            ERR_PATH_DENIED,
            sensitive::denied_message(display_path),
            display_path,
        )
    })?;
    if sensitive::is_sensitive_path(&final_path) {
        return Err(ReadError::at(
            ERR_PATH_DENIED,
            sensitive::denied_message(display_path),
            display_path,
        ));
    }
    // 符号链接/挂载点指向备用数据流时，最终路径会带流后缀 ——
    // 流内容不是索引里的那个文件，一律拒绝（与 validate_path 同口径）。
    if has_stream_or_device_syntax(&final_path) {
        return Err(ReadError::at(
            ERR_PATH_DENIED,
            sensitive::denied_message(display_path),
            display_path,
        ));
    }
    Ok(())
}

/// 单次读取的字节上限。超过直接报错。
pub const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// 单次返回的字节上限。窗口按行累加，碰到它就停下 —— 不会从行中间切开。
///
/// 取值与 PI-Desktop 的 `BUDGET_SEARCH.max_bytes` 一致（128 KiB）：它是这个
/// 工具真正的闸门，行数只是粗筛。grep 的输出预算也用它。
pub const MAX_WINDOW_BYTES: usize = 128 * 1024;

/// 单行字符上限。超长行（压缩过的 js、单行 JSON、base64 内联）会被裁到这里，
/// 裁了几行由 `clipped_lines` 上报。取 16384 与主流 agent 客户端一致。
///
/// 注意它换算成字节最坏是 64 KiB（4 字节字符），仍小于 [`MAX_WINDOW_BYTES`]，
/// 所以「裁过的一行一定放得进窗口」这个不变量成立 —— 否则会卡在 0 行死循环。
pub const MAX_LINE_CHARS: usize = 16_384;

/// 默认返回的最大行数。与 PI-Desktop 的 `DEFAULT_READ_LINES` 一致。
pub const DEFAULT_MAX_LINES: usize = 2000;

/// `max_lines` 的上限。与 PI-Desktop 的 `BUDGET_SEARCH.max_lines` 一致。
/// 真正的闸门是 [`MAX_WINDOW_BYTES`]，这个上限只是防止调用方写个天文数字。
pub const MAX_MAX_LINES: usize = 4000;

// ====================================================================
// 错误码 —— 调用方据此决定下一步（换工具 / 换路径 / 缩窗口），
// 不必去解析文案。
// ====================================================================

/// 路径形状不对（相对路径、通配符、控制字符）。
pub const ERR_INVALID_ARGUMENT: &str = "INVALID_ARGUMENT";
/// 文件不存在。
pub const ERR_NOT_FOUND: &str = "NOT_FOUND";
/// 路径是目录。
pub const ERR_PATH_IS_DIRECTORY: &str = "PATH_IS_DIRECTORY";
/// 命中敏感路径黑名单。
pub const ERR_PATH_DENIED: &str = "PATH_DENIED";
/// 是二进制内容（含 NUL）。
pub const ERR_BINARY_CONTENT: &str = "BINARY_CONTENT";
/// 超过文件大小上限。
pub const ERR_TOO_LARGE: &str = "TOO_LARGE";
/// 其它读取失败（被独占锁定、权限不足等）。
pub const ERR_READ_FAILED: &str = "READ_FAILED";

/// 读取失败的结构化错误。
#[derive(Debug)]
pub struct ReadError {
    /// 上面那组常量之一。
    pub code: &'static str,
    pub message: String,
    /// 出错的路径（纯入参问题时为 None）。
    pub path: Option<String>,
}

impl ReadError {
    fn new(code: &'static str, message: String) -> Self {
        Self {
            code,
            message,
            path: None,
        }
    }

    fn at(code: &'static str, message: String, path: &str) -> Self {
        Self {
            code,
            message,
            path: Some(path.to_string()),
        }
    }
}

/// 一次文件读取的结果（文本已按行窗口与字节上限截断）。
#[derive(Debug)]
pub struct FileContent {
    /// 规范化后的绝对路径。
    pub path: String,
    /// 磁盘上的文件大小（字节）。
    pub size: u64,
    /// 文件总行数（不受窗口影响）。
    pub total_lines: usize,
    /// 本次窗口的起始行号（1 起）。
    pub start_line: usize,
    /// 窗口内实际返回的行数。
    pub lines_returned: usize,
    /// 还有更多行没返回（行数上限或字节预算拦下的）。
    pub truncated: bool,
    /// 被 [`MAX_LINE_CHARS`] 裁短的行数。
    pub clipped_lines: usize,
    /// 接着读时的 `start_line`（没有更多内容时为 None）。
    pub next_start_line: Option<usize>,
    /// 判定出的编码：`utf-8` / `utf-16le` / `utf-16be` / `ansi` / `utf-8-lossy`。
    /// 回显给调用方，便于判断正文可信度（`ansi` 与 `utf-8-lossy` 属于猜测）。
    pub encoding: &'static str,
    /// 是否在正文中带行号前缀（`line_numbers`）。
    pub line_numbers: bool,
    /// 窗口内的正文。
    pub text: String,
}

/// 路径是否带备用数据流（ADS）或设备命名空间语法。
///
/// 盘符冒号（`C:`，含 `\\?\C:` 长路径前缀之后的那一个）是唯一合法
/// 冒号；其余任何 `:` 都是流语法（`id_rsa::$DATA`、`.env:hidden`）
/// —— 黑名单按本体名判定能拦住敏感文件，但普通文件的附属流同样
/// 不是索引里的正文，且流拼写是绕过一切按名检查的通用手法，
/// 因此整体拒绝。`\\.\`（及 `//./`）是 Win32 设备命名空间
/// （`\\.\pipe\...`、`\\.\PhysicalDrive0`），不是文件，一律拒绝。
///
/// UNC 本身不在此列：grep 读已索引网络共享上的候选文件走
/// [`read_raw`]，路径来自索引而非调用方拼写；调用方直接给的
/// UNC 由 [`validate_path`] 拒绝。
pub(crate) fn has_stream_or_device_syntax(path: &str) -> bool {
    let unified = path.replace('/', "\\");
    if unified.starts_with(r"\\.\") {
        return true;
    }
    let rest = unified.strip_prefix(r"\\?\").unwrap_or(unified.as_str());
    rest.bytes()
        .enumerate()
        .any(|(i, b)| b == b':' && !(i == 1 && rest.as_bytes()[0].is_ascii_alphabetic()))
}

/// 校验路径：必须是绝对的单个文件路径。
///
/// `pub` 是为了让 MCP 层在调用 [`read_file`] 之前先跑一遍，把「相对路径 /
/// 通配符 / 控制字符」这类纯入参问题报成 INVALID_PARAMS —— 与 folder 参数的
/// 处理一致。`read_file` 内部也会再校验一次（幂等）。
///
/// 拒绝的拼写（fail-closed）：
///   - 备用数据流 `file:stream` / `file::$DATA` 与 `\\.\` 设备路径
///     （见 [`has_stream_or_device_syntax`]）；
///   - UNC 路径（`\\server\share\...`、`//server/share/...`、
///     `\\?\UNC\...`）：调用方拼出的任意 UNC 会触发 SMB 连接与
///     本机凭据协商（NTLM 中继/凭据泄漏面），且 `\\localhost\c$\...`
///     这类管理共享绕过了「本地盘路径」的直觉。已索引共享上的文件
///     仍可经 search/grep（路径来自索引）触达；直接 read_file 请用
///     映射盘符或本地路径；
///   - 保留设备名（`CON`/`NUL`/`COM1` 等，含带扩展名拼写）。
///
/// 放行长路径前缀 `\\?\C:\...`（超长路径的唯一读法；前缀内的 `?`
/// 不是通配符）。`\\?\Volume{GUID}\...` 不放行 —— 卷 GUID 路径
/// 绕开盘符直觉且极少是合法入参。
///
/// 不做「必须在索引里」的检查 —— 官方 http_server 发文件前会用
/// `db_file_exists` 过滤，但那是面向可远程访问的 HTTP 服务的保守策略；
/// 本服务默认只监听 127.0.0.1（options.rs 的 DEFAULT_BIND），且未索引卷
/// （非 NTFS）上的文件也该能读，故不设该限制。
pub fn validate_path(path: &str) -> Result<String, String> {
    let p = path.trim();
    if p.is_empty() {
        return Err("'path' must not be empty".into());
    }
    if p.chars().any(|c| c.is_control()) {
        return Err("'path' must not contain control characters".into());
    }

    // 长路径前缀单独处理：只认 \\?\X:\ 形态，其余（UNC/卷 GUID）
    // 一律拒绝。前缀剥掉后剩下的部分再走通配符/流语法检查 ——
    // 否则前缀里的 '?' 会被误判成通配符。
    let body = if let Some(rest) = p.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        let drive_form = bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\';
        if !drive_form {
            return Err(format!(
                "'path' must be a local drive path like D:\\\\source\\\\repos\\\\myproject\\\\README.md \
                 (UNC, device and volume-GUID paths are not accepted); received {:?}",
                p
            ));
        }
        rest
    } else {
        // UNC / 设备命名空间：\\、// 与混合拼写 \/、/\ 都算。
        let unified = p.replace('/', "\\");
        if unified.starts_with(r"\\") {
            return Err(format!(
                "'path' must be a local drive path like D:\\\\source\\\\repos\\\\myproject\\\\README.md \
                 (UNC and device paths are not accepted — use a mapped drive letter for network shares); \
                 received {:?}",
                p
            ));
        }
        p
    };

    if body.contains('*') || body.contains('?') {
        return Err(format!(
            "'path' must be a single file, not a pattern (received {:?}); \
             use search_in_folder to locate files first",
            p
        ));
    }
    if has_stream_or_device_syntax(p) {
        return Err(format!(
            "'path' must not contain NTFS alternate-data-stream or device syntax \
             (':' beyond the drive letter); received {:?}",
            p
        ));
    }
    // 保留设备名：任意目录下的 CON/NUL/COM1... 打开的都是设备而非
    // 文件（带扩展名也一样，con.txt 仍是 CON）。长路径前缀下它们
    // 是普通文件名，不拦。
    if !p.starts_with(r"\\?\") {
        let name = body.rsplit(['\\', '/']).next().unwrap_or(body);
        let stem = name
            .split('.')
            .next()
            .unwrap_or(name)
            .trim_end_matches(['.', ' '])
            .to_ascii_uppercase();
        let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.as_bytes()[3].is_ascii_digit()
                && stem.as_bytes()[3] != b'0');
        if reserved {
            return Err(format!(
                "'path' names a reserved Windows device, not a file; received {:?}",
                p
            ));
        }
    }
    if !Path::new(p).is_absolute() {
        return Err(format!(
            "'path' must be an absolute path like D:\\\\source\\\\repos\\\\myproject\\\\README.md; \
             received {:?}",
            p
        ));
    }
    Ok(p.to_string())
}

/// 扩展名硬表：即使内容嗅探看不出问题也拒绝。
///
/// 存在的理由：短压缩头、小 PDF 这类文件可能整份都是可打印 ASCII，嗅探会放过
/// 它们 —— 实测一个 37 字节的 `%PDF-1.4` 文件被当成正文返回过。名单只收
/// **本身就是二进制容器**的格式；`.json`/`.xml`/`.svg`/`.log`/`.csv`/`.ipynb`
/// 这些是文本，一个都不收（`.dat` 也故意不收：它两种都有，交给嗅探判断）。
const BINARY_EXTENSIONS: &[&str] = &[
    // 文档 / 电子表格 / 演示
    "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "pdf", "rtf", "epub",
    // 压缩包 / 镜像
    "zip", "7z", "rar", "gz", "tgz", "bz2", "xz", "zst", "tar", "cab", "iso", "jar", "war", "apk",
    "nupkg", "whl", "egg", "pyz", // 可执行 / 目标文件 / 库
    "exe", "dll", "so", "dylib", "lib", "a", "o", "obj", "bin", "class", "pyc", "pyo", "wasm",
    "msi", "sys", "ocx", "com", "scr", "pdb", // 图片 / 音视频 / 字体
    "png", "jpg", "jpeg", "gif", "bmp", "ico", "webp", "tif", "tiff", "heic", "psd", "mp3", "mp4",
    "avi", "mkv", "mov", "wav", "flac", "ogg", "webm", "wmv", "ttf", "otf", "woff", "woff2", "eot",
    // 数据库
    "db", "sqlite", "sqlite3", "mdb", "pak",
];

/// 内容嗅探的采样窗口。
const SNIFF_BYTES: usize = 4096;

/// 采样里非可打印字节的占比阈值（百分数）。
const SNIFF_NON_PRINTABLE_PERCENT: usize = 30;

/// 单个字节是否「不可打印」。
///
/// `>= 0x80` 一律算可打印 —— 那是 UTF-8 多字节序列和 GBK 双字节的组成部分，
/// 按字节判会把所有中文正文误判成二进制。
fn is_non_printable(byte: u8) -> bool {
    !(byte == b'\t'
        || byte == b'\n'
        || byte == b'\r'
        || (0x20..0x7F).contains(&byte)
        || byte >= 0x80)
}

/// 内容嗅探：前 4 KiB 里有 NUL，或非可打印字节超过 30%。
fn looks_binary(raw: &[u8]) -> bool {
    let sample = &raw[..raw.len().min(SNIFF_BYTES)];
    if sample.is_empty() {
        return false;
    }
    if sample.contains(&0) {
        return true;
    }
    let non_printable = sample.iter().filter(|b| is_non_printable(**b)).count();
    non_printable * 100 > sample.len() * SNIFF_NON_PRINTABLE_PERCENT
}

/// 判定是否为二进制，返回原因（`"extension"` / `"content"`）。
///
/// 顺序有讲究：**扩展名先判**，然后是 BOM 豁免，最后才是内容嗅探。
/// BOM 豁免是必须的 —— 带 BOM 的 UTF-16 正文原始字节里全是 NUL，不豁免就会被
/// 嗅探判成二进制，而我们特意支持 UTF-16。
fn binary_reason(raw: &[u8], path: &str) -> Option<&'static str> {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    if let Some(ext) = ext {
        if BINARY_EXTENSIONS.contains(&ext.as_str()) {
            return Some("extension");
        }
    }
    if raw.starts_with(&[0xFF, 0xFE]) || raw.starts_with(&[0xFE, 0xFF]) {
        // BOM 豁免本是为了放过真正的 UTF-16 文本（其单元里天然有 NUL）。
        // 乱码率复查：把 BOM 后字节按**BOM 指定的字节序**解开，若大量
        // 单元不可打印，说明它只是恰好以 FFFE/FEFF 开头的二进制
        // （如 UTF-32/加密 blob），不能豁免。字节序必须跟着 BOM 走 ——
        // 一律按 LE 解会把大端文本解成字节交换后的乱码，嗅探结果失真。
        let little_endian = raw[0] == 0xFF;
        let iter = raw[2..].as_chunks::<2>().0.iter().map(|&[b0, b1]| {
            if little_endian {
                u16::from_le_bytes([b0, b1])
            } else {
                u16::from_be_bytes([b0, b1])
            }
        });
        let decoded: String = char::decode_utf16(iter)
            .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
        if looks_binary(decoded.as_bytes()) {
            return Some("content");
        }
        return None;
    }
    looks_binary(raw).then_some("content")
}

/// 二进制的统一错误文案。
fn binary_message(path: &str, reason: &str) -> String {
    match reason {
        "extension" => {
            let ext = Path::new(path)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            format!(
                "{:?} is a binary file (.{}) and has no text to read; read_file only returns text",
                path, ext
            )
        }
        _ => format!(
            "{:?} looks like binary content (a NUL byte or over {}% non-printable bytes in the first {} bytes); read_file only returns text",
            path, SNIFF_NON_PRINTABLE_PERCENT, SNIFF_BYTES
        ),
    }
}

/// 把磁盘字节解码成文本，并回显判定出的编码。
///
/// 顺序：UTF-16 BOM → UTF-8 BOM → 合法 UTF-8 → 本机 ANSI 代码页 → UTF-8 lossy。
///
/// 第 4 步是中文 Windows 上读 GBK 老文档 / 日志的关键：没有它，GBK 正文会
/// 整篇变成替换字符（实测主程序自己的 `utf8_basic_string_get_text_plain_file`
/// 就是这个行为，所以没用它）。
#[cfg(test)]
fn decode_bytes(raw: &[u8]) -> (String, &'static str) {
    decode_bytes_owned(raw.to_vec())
}

pub(crate) fn decode_bytes_owned(mut raw: Vec<u8>) -> (String, &'static str) {
    if raw.starts_with(&[0xFF, 0xFE]) {
        let iter = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c));
        let s: String = char::decode_utf16(iter)
            .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
        return (s, "utf-16le");
    }
    if raw.starts_with(&[0xFE, 0xFF]) {
        let iter = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_be_bytes(c));
        let s: String = char::decode_utf16(iter)
            .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
        return (s, "utf-16be");
    }
    // UTF-8 BOM 交给下面的分支处理（会作为 \u{feff} 留在串首），这里显式剥掉。
    if raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
        if core::str::from_utf8(&raw[3..]).is_ok() {
            raw.drain(..3);
            // SAFETY/invariant: raw[3..] was just validated as UTF-8.
            if let Ok(s) = String::from_utf8(raw) {
                return (s, "utf-8");
            }
            return (String::new(), "utf-8");
        }
        let body = &raw[3..];
        if let Some(s) = decode_ansi(body, CP_ACP) {
            return (s, "ansi");
        }
        return (String::from_utf8_lossy(body).into_owned(), "utf-8-lossy");
    }
    raw = match String::from_utf8(raw) {
        Ok(s) => return (s, "utf-8"),
        Err(e) => e.into_bytes(),
    };
    // 不是合法 UTF-8 且无 BOM —— 按本机 ANSI 代码页解（中文 Windows 即 GBK）。
    if let Some(s) = decode_ansi(&raw, CP_ACP) {
        return (s, "ansi");
    }
    (String::from_utf8_lossy(&raw).into_owned(), "utf-8-lossy")
}

/// 用 Windows 的 `MultiByteToWideChar` 按指定代码页解码。
///
/// 失败返回 None（调用方退回 UTF-8 lossy）。代码页作为参数传入是为了可测 ——
/// 直接写死 CP_ACP 的话，单元测试的结果会随机器区域设置变化。
fn decode_ansi(raw: &[u8], code_page: u32) -> Option<String> {
    if raw.is_empty() {
        return Some(String::new());
    }
    if raw.len() > i32::MAX as usize {
        return None;
    }
    // 先问需要多少 UTF-16 单元。
    let units = unsafe {
        MultiByteToWideChar(
            code_page,
            0,
            raw.as_ptr(),
            raw.len() as i32,
            core::ptr::null_mut(),
            0,
        )
    };
    if units <= 0 {
        return None;
    }
    let mut buf: Vec<u16> = vec![0; units as usize];
    let written = unsafe {
        MultiByteToWideChar(
            code_page,
            0,
            raw.as_ptr(),
            raw.len() as i32,
            buf.as_mut_ptr(),
            units,
        )
    };
    if written <= 0 {
        return None;
    }
    buf.truncate(written as usize);
    Some(String::from_utf16_lossy(&buf))
}

/// 一行按字符裁到 [`MAX_LINE_CHARS`]（走字符边界，不切多字节序列）。
///
/// grep 也要用，所以是 `pub(crate)`。
pub(crate) fn clip_line(line: &str) -> (String, bool) {
    slice_line(line, 0)
}

/// 从 `char_offset`（0 起字符偏移）起取最多 [`MAX_LINE_CHARS`] 个字符。
pub(crate) fn slice_line(line: &str, char_offset: usize) -> (String, bool) {
    let start_byte = if char_offset == 0 {
        0
    } else {
        match line.char_indices().nth(char_offset) {
            Some((idx, _)) => idx,
            None => return (String::new(), false),
        }
    };
    let rest = &line[start_byte..];
    match rest.char_indices().nth(MAX_LINE_CHARS) {
        Some((idx, _)) => (rest[..idx].to_string(), true),
        None => (rest.to_string(), false),
    }
}

/// Open, validate and read through ONE handle. No path is reopened after checking.
pub(crate) fn read_raw(path: &str, budget: &mut ScanBudget) -> Result<Vec<u8>, ReadError> {
    let fail = |code, message| ReadError::at(code, message, path);
    if sensitive::is_sensitive_path(path) {
        return Err(fail(ERR_PATH_DENIED, sensitive::denied_message(path)));
    }
    // grep 候选路径来自索引、不经 validate_path —— 流/设备语法在
    // 这里再拦一遍，索引里不该出现这种拼写，出现即异常。
    if has_stream_or_device_syntax(path) {
        return Err(fail(ERR_PATH_DENIED, sensitive::denied_message(path)));
    }
    if !budget.check() {
        return Err(fail(ERR_READ_FAILED, "read cancelled or timed out".into()));
    }
    // BACKUP_SEMANTICS lets us open directories to report their type using the
    // same handle. It does not bypass ACLs or enable backup privileges.
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_err(|e| {
            let code = if e.kind() == std::io::ErrorKind::NotFound {
                ERR_NOT_FOUND
            } else {
                ERR_READ_FAILED
            };
            fail(code, format!("cannot read {path:?}: {e}"))
        })?;
    read_opened(&mut file, path, budget)
}

fn read_opened(
    file: &mut std::fs::File,
    path: &str,
    budget: &mut ScanBudget,
) -> Result<Vec<u8>, ReadError> {
    let fail = |code, message| ReadError::at(code, message, path);
    recheck_open_path(file, path)?;
    let meta = file
        .metadata()
        .map_err(|e| fail(ERR_READ_FAILED, e.to_string()))?;
    if meta.is_dir() {
        return Err(fail(
            ERR_PATH_IS_DIRECTORY,
            format!("{path:?} is a folder; use list_folder to list its contents"),
        ));
    }
    if !meta.is_file() {
        return Err(fail(ERR_READ_FAILED, "path is not a regular file".into()));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(fail(
            ERR_TOO_LARGE,
            format!("{path:?} exceeds read_file's {MAX_FILE_BYTES} byte limit"),
        ));
    }
    if let Some(reason) = binary_reason(&[], path) {
        return Err(fail(ERR_BINARY_CONTENT, binary_message(path, reason)));
    }
    let raw = read_limited_with_hint(file, path, budget, meta.len() as usize)?;
    Ok(raw)
}

/// At most MAX_FILE_BYTES + 1 bytes are allocated/read, even if a file grows.
/// The first 4 KiB is sampled before reading the rest; failed reads remain charged.
#[cfg(test)]
fn read_limited(
    reader: &mut impl Read,
    path: &str,
    budget: &mut ScanBudget,
) -> Result<Vec<u8>, ReadError> {
    read_limited_with_hint(reader, path, budget, 0)
}

fn read_limited_with_hint(
    reader: &mut impl Read,
    path: &str,
    budget: &mut ScanBudget,
    size_hint: usize,
) -> Result<Vec<u8>, ReadError> {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    let mut sniffed = false;
    loop {
        let cap = if !sniffed {
            SNIFF_BYTES - raw.len()
        } else {
            ((MAX_FILE_BYTES + 1) as usize - raw.len()).min(chunk.len())
        };
        let n = budget.read(reader, &mut chunk[..cap]).map_err(|e| {
            ReadError::at(ERR_READ_FAILED, format!("cannot read {path:?}: {e}"), path)
        })?;
        if raw.len() + n > raw.capacity() {
            let capacity = (raw.capacity().max(SNIFF_BYTES) * 2)
                .max(raw.len() + n)
                .min((MAX_FILE_BYTES + 1) as usize);
            raw.reserve_exact(capacity - raw.len());
        }
        raw.extend_from_slice(&chunk[..n]);
        if !sniffed && (raw.len() >= SNIFF_BYTES || n == 0) {
            if let Some(reason) = binary_reason(&raw, path) {
                return Err(ReadError::at(
                    ERR_BINARY_CONTENT,
                    binary_message(path, reason),
                    path,
                ));
            }
            sniffed = true;
            if n > 0 && size_hint > raw.len() {
                let target = size_hint.min(MAX_FILE_BYTES as usize);
                if target > raw.capacity() {
                    raw.reserve_exact(target - raw.len());
                }
            }
        }
        if raw.len() as u64 > MAX_FILE_BYTES {
            return Err(ReadError::at(
                ERR_TOO_LARGE,
                format!("{path:?} grew past read_file's {MAX_FILE_BYTES} byte limit"),
                path,
            ));
        }
        if n == 0 {
            return Ok(raw);
        }
    }
}

/// grep shares its request budget with every file, including rejected files.
#[cfg(test)]
pub(crate) fn read_text_budgeted(path: &str, budget: &mut ScanBudget) -> Result<String, ReadError> {
    read_raw(path, budget).map(|raw| decode_bytes_owned(raw).0)
}

#[cfg(test)]
fn read_text_for_matching(path: &str) -> Result<(String, u64), ReadError> {
    let mut budget = ScanBudget::new(MAX_FILE_BYTES + 1, Duration::from_secs(30));
    let text = read_text_budgeted(path, &mut budget)?;
    Ok((text, budget.bytes))
}

/// 按行窗口取出的正文。
#[derive(Debug, PartialEq)]
struct Window {
    text: String,
    total_lines: usize,
    lines_returned: usize,
    /// 还有更多行没进窗口。
    truncated: bool,
    /// 被裁短的行数。
    clipped_lines: usize,
}

/// 从 `start_line`（1 起）开始取最多 `max_lines` 行，同时受
/// [`MAX_WINDOW_BYTES`] 与 [`MAX_LINE_CHARS`] 约束。
///
/// 逐行累加字节数而不是先拼好再截断：这样字节预算只会拦下**整行**，
/// 不会从一行中间切开（旧实现用 `String::truncate` 会切在半行上，
/// 调用方拿到残行却没有任何标记）。
///
/// `max_lines` 必须 ≥ 1 —— 调用方（[`read_file`] / MCP 层）负责校验，
/// 这里不做「0 = 不限」这种第二含义。
fn build_window(text: &str, start_line: usize, max_lines: usize, line_numbers: bool) -> Window {
    build_window_with_offset(text, start_line, max_lines, line_numbers, 0)
}

fn build_window_with_offset(
    text: &str,
    start_line: usize,
    max_lines: usize,
    line_numbers: bool,
    char_offset: usize,
) -> Window {
    let start = start_line.saturating_sub(1);
    let mut out = String::new();
    let mut count = 0;
    let mut clipped = 0;
    let mut total = 0;
    let mut truncated = false;
    for (idx, line) in text.lines().enumerate() {
        total += 1;
        if idx < start {
            continue;
        }
        if truncated || count >= max_lines {
            truncated = true;
            continue;
        }
        let (piece, was_clipped) = slice_line(line, char_offset);
        let prefix = if line_numbers {
            format!("{} | ", idx + 1)
        } else {
            String::new()
        };
        let extra = prefix.len() + piece.len() + usize::from(count > 0);
        if out.len() + extra > MAX_WINDOW_BYTES {
            truncated = true;
            continue;
        }
        if count > 0 {
            out.push('\n');
        }
        out.push_str(&prefix);
        out.push_str(&piece);
        clipped += usize::from(was_clipped);
        count += 1;
    }
    Window {
        text: out,
        total_lines: total,
        lines_returned: count,
        truncated,
        clipped_lines: clipped,
    }
}

/// 读取文件内容（`read_file` 工具的入口）。
///
/// `start_line` 是 1 起的起始行号；`max_lines` 必须在
/// `1..=`[`MAX_MAX_LINES`] 之间（仍受 [`MAX_WINDOW_BYTES`] 约束）。
/// `line_numbers` 为 true 时在每行行首增加 `行号 | ` 前缀。
pub fn read_file(
    path: &str,
    start_line: usize,
    max_lines: usize,
    line_numbers: bool,
) -> Result<FileContent, ReadError> {
    read_file_window(path, start_line, max_lines, line_numbers, 0)
}

/// 读取文件内容并支持每行按字符偏移切片（用于超长单行/压缩文件分段读取）。
pub fn read_file_window(
    path: &str,
    start_line: usize,
    max_lines: usize,
    line_numbers: bool,
    char_offset: usize,
) -> Result<FileContent, ReadError> {
    let path = validate_path(path).map_err(|m| ReadError::new(ERR_INVALID_ARGUMENT, m))?;
    if max_lines == 0 || max_lines > MAX_MAX_LINES {
        return Err(ReadError::new(
            ERR_INVALID_ARGUMENT,
            format!(
                "'max_lines' must be between 1 and {}; received {}",
                MAX_MAX_LINES, max_lines
            ),
        ));
    }

    if start_line == 0 {
        return Err(ReadError::new(
            ERR_INVALID_ARGUMENT,
            "start_line must be at least 1".into(),
        ));
    }
    let mut budget = ScanBudget::new(MAX_FILE_BYTES + 1, Duration::from_secs(30));
    let raw = read_raw(&path, &mut budget)?;
    let size = raw.len() as u64;
    let (text, encoding) = decode_bytes_owned(raw);

    let window = build_window_with_offset(&text, start_line, max_lines, line_numbers, char_offset);
    Ok(FileContent {
        path,
        size,
        total_lines: window.total_lines,
        start_line,
        lines_returned: window.lines_returned,
        truncated: window.truncated,
        clipped_lines: window.clipped_lines,
        next_start_line: window
            .truncated
            .then_some(start_line + window.lines_returned),
        encoding,
        line_numbers,
        text: window.text,
    })
}

/// 读取文件末尾最多 `tail_lines` 行（仍受 [`MAX_WINDOW_BYTES`] 与 [`MAX_LINE_CHARS`] 约束）。
pub fn read_file_tail(
    path: &str,
    tail_lines: usize,
    line_numbers: bool,
) -> Result<FileContent, ReadError> {
    let path = validate_path(path).map_err(|m| ReadError::new(ERR_INVALID_ARGUMENT, m))?;
    if tail_lines == 0 || tail_lines > MAX_MAX_LINES {
        return Err(ReadError::new(
            ERR_INVALID_ARGUMENT,
            format!(
                "'tail_lines' must be between 1 and {}; received {}",
                MAX_MAX_LINES, tail_lines
            ),
        ));
    }
    let mut budget = ScanBudget::new(MAX_FILE_BYTES + 1, Duration::from_secs(30));
    let raw = read_raw(&path, &mut budget)?;
    let size = raw.len() as u64;
    let (text, encoding) = decode_bytes_owned(raw);

    let mut ring: std::collections::VecDeque<(usize, &str)> =
        std::collections::VecDeque::with_capacity(tail_lines.min(256));
    let mut total = 0usize;
    for (idx, line) in text.lines().enumerate() {
        total = idx + 1;
        if ring.len() == tail_lines {
            ring.pop_front();
        }
        ring.push_back((total, line));
    }

    let mut kept: Vec<(usize, String)> = Vec::with_capacity(ring.len());
    let mut used_bytes = 0usize;
    let mut clipped = 0usize;
    let mut truncated = false;

    for (line_no, line) in ring.into_iter().rev() {
        let (piece, was_clipped) = clip_line(line);
        let formatted = if line_numbers {
            format!("{} | {}", line_no, piece)
        } else {
            piece
        };
        let extra = formatted.len() + usize::from(!kept.is_empty());
        if used_bytes + extra > MAX_WINDOW_BYTES {
            truncated = true;
            break;
        }
        used_bytes += extra;
        clipped += usize::from(was_clipped);
        kept.push((line_no, formatted));
    }
    kept.reverse();

    let start_line = kept.first().map_or(total + 1, |(n, _)| *n);
    let lines_returned = kept.len();
    let mut out = String::with_capacity(used_bytes);
    for (i, (_, line)) in kept.into_iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&line);
    }

    Ok(FileContent {
        path,
        size,
        total_lines: total,
        start_line,
        lines_returned,
        truncated,
        clipped_lines: clipped,
        next_start_line: None,
        encoding,
        line_numbers,
        text: out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_handle_is_the_handle_read_even_if_path_is_replaced() {
        let root = std::env::temp_dir().join(format!("emcp_same_handle_{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("input.txt");
        std::fs::write(&path, "original").unwrap();
        let mut original = std::fs::File::open(&path).unwrap();
        std::fs::rename(&path, root.join("moved.txt")).unwrap();
        std::fs::write(&path, "replacement").unwrap();
        let mut budget = ScanBudget::new(MAX_FILE_BYTES + 1, Duration::from_secs(5));
        let raw = read_opened(&mut original, &path.to_string_lossy(), &mut budget).unwrap();
        assert_eq!(raw, b"original");
        drop(original);

        // An innocuous display path must not authorize a sensitive handle.
        let key = root.join("id_rsa");
        std::fs::write(&key, "synthetic test marker").unwrap();
        let mut sensitive = std::fs::File::open(&key).unwrap();
        let mut budget = ScanBudget::new(MAX_FILE_BYTES + 1, Duration::from_secs(5));
        assert_eq!(
            read_opened(&mut sensitive, &path.to_string_lossy(), &mut budget)
                .unwrap_err()
                .code,
            ERR_PATH_DENIED
        );
        assert_eq!(budget.bytes, 0);
        drop(sensitive);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bounded_read_stops_growth_and_charges_rejected_binary_bytes() {
        let mut endless = std::io::repeat(b'a');
        let mut budget = ScanBudget::new(MAX_FILE_BYTES + 100, Duration::from_secs(5));
        assert_eq!(
            read_limited(&mut endless, "growing.txt", &mut budget)
                .unwrap_err()
                .code,
            ERR_TOO_LARGE
        );
        assert_eq!(budget.bytes, MAX_FILE_BYTES + 1);

        let mut binary = std::io::repeat(0);
        let mut budget = ScanBudget::new(MAX_FILE_BYTES, Duration::from_secs(5));
        assert_eq!(
            read_limited(&mut binary, "unknown.dat", &mut budget)
                .unwrap_err()
                .code,
            ERR_BINARY_CONTENT
        );
        assert_eq!(budget.bytes, SNIFF_BYTES as u64);

        let mut budget = ScanBudget::new(100, Duration::from_secs(5));
        assert!(read_limited(&mut endless, "text.txt", &mut budget).is_err());
        assert_eq!(budget.bytes, 100);
        assert_eq!(budget.stop_reason, Some("byte_budget"));
    }

    #[test]
    fn window_handles_millions_of_empty_lines_with_small_output() {
        let text = "\n".repeat(MAX_FILE_BYTES as usize);
        let window = build_window(&text, 2, 3, false);
        assert_eq!(window.total_lines, MAX_FILE_BYTES as usize);
        assert_eq!(window.lines_returned, 3);
        assert_eq!(window.text, "\n\n");
        assert!(window.truncated);
    }

    #[test]
    fn validate_path_rejects_relative_and_patterns() {
        assert!(validate_path("").unwrap_err().contains("empty"));
        assert!(validate_path("   ").unwrap_err().contains("empty"));
        assert!(validate_path("src\\lib.rs")
            .unwrap_err()
            .contains("absolute"));
        assert!(validate_path("D:\\a\\*.rs")
            .unwrap_err()
            .contains("pattern"));
        assert!(validate_path("D:\\a\\b?c").unwrap_err().contains("pattern"));
        assert!(validate_path("D:\\a\\b\tc")
            .unwrap_err()
            .contains("control"));
        assert_eq!(validate_path("  D:\\a\\b.rs  ").unwrap(), "D:\\a\\b.rs");
    }

    #[test]
    fn validate_path_rejects_ads_device_and_unc() {
        // 备用数据流：本体是敏感文件或普通文件都拒绝。
        for bad in [
            r"C:\Users\me\.ssh\id_rsa::$DATA",
            r"D:\proj\.env::$DATA",
            r"D:\proj\notes.txt:hidden",
            r"C:\x\file.txt:stream:$DATA",
        ] {
            let err = validate_path(bad).unwrap_err();
            assert!(err.contains("alternate-data-stream"), "{bad}: {err}");
        }
        // 设备命名空间。
        for bad in [r"\\.\pipe\evil", r"\\.\PhysicalDrive0", "//./pipe/evil"] {
            assert!(validate_path(bad).is_err(), "{bad} 应被拒绝");
        }
        // UNC（含正斜杠、混合拼写与长路径 UNC 形态）默认拒绝。
        for bad in [
            r"\\server\share\file.txt",
            "//server/share/file.txt",
            r"\/server/share/file.txt",
            r"\\localhost\c$\Users\me\.ssh\id_rsa",
            r"\\?\UNC\server\share\file.txt",
            r"\\?\Volume{12345678-1234-1234-1234-123456789abc}\file.txt",
        ] {
            assert!(validate_path(bad).is_err(), "{bad} 应被拒绝");
        }
        // 保留设备名。
        for bad in [r"C:\x\CON", r"C:\x\nul.txt", r"C:\x\COM1", r"D:\lpt9.log"] {
            assert!(validate_path(bad).is_err(), "{bad} 应被拒绝");
        }
        // 正常路径不误伤：盘符、正斜杠、长路径前缀、名字里带
        // con/com 字样的普通文件。
        for ok in [
            r"C:\Users\me\project\README.md",
            "C:/Users/me/project/README.md",
            r"\\?\C:\Users\me\project\README.md",
            r"C:\x\console.txt",
            r"C:\x\com10.txt",
            r"D:\a\b.rs",
        ] {
            assert!(
                validate_path(ok).is_ok(),
                "{ok} 应可读: {:?}",
                validate_path(ok)
            );
        }
    }

    #[test]
    fn build_window_slices_by_one_based_line_number() {
        let text = "a\nb\nc\nd\ne";
        // 全部
        let w = build_window(text, 1, 100, false);
        assert_eq!(w.text, "a\nb\nc\nd\ne");
        assert_eq!(
            (w.total_lines, w.lines_returned, w.truncated),
            (5, 5, false)
        );
        // 中间一段
        let w = build_window(text, 2, 2, false);
        assert_eq!(w.text, "b\nc");
        assert_eq!((w.total_lines, w.lines_returned, w.truncated), (5, 2, true));
        // 尾部
        let w = build_window(text, 5, 10, false);
        assert_eq!(
            (w.text.as_str(), w.lines_returned, w.truncated),
            ("e", 1, false)
        );
        // 起点超出末尾 —— 空窗口而不是报错
        let w = build_window(text, 99, 10, false);
        assert_eq!(
            (w.text.as_str(), w.total_lines, w.lines_returned),
            ("", 5, 0)
        );
        assert!(!w.truncated);
    }

    #[test]
    fn build_window_tolerates_crlf_and_missing_trailing_newline() {
        let w = build_window("a\r\nb\r\n", 1, 100, false);
        assert_eq!(
            (w.text.as_str(), w.total_lines, w.lines_returned),
            ("a\nb", 2, 2)
        );
    }

    #[test]
    fn build_window_clips_long_lines_and_counts_them() {
        let long = "x".repeat(MAX_LINE_CHARS + 500);
        let text = format!("short\n{long}\nshort2");
        let w = build_window(&text, 1, MAX_MAX_LINES, false);
        assert_eq!(w.clipped_lines, 1);
        assert_eq!(w.lines_returned, 3, "裁短的行仍然算一行");
        let mid = w.text.lines().nth(1).unwrap();
        assert_eq!(mid.chars().count(), MAX_LINE_CHARS);
    }

    #[test]
    fn build_window_clip_is_char_boundary_safe() {
        // 每个字符 3 字节：裁剪点必然落在字符中间，必须回退到边界而不是 panic
        let long = "中".repeat(MAX_LINE_CHARS + 10);
        let w = build_window(&long, 1, 100, false);
        assert_eq!(w.clipped_lines, 1);
        assert_eq!(w.text.chars().count(), MAX_LINE_CHARS);
        assert!(w.text.chars().all(|c| c == '中'));
    }

    #[test]
    fn build_window_stops_on_byte_budget_without_cutting_a_line() {
        // 每行 100 字节，预算 128 KiB → 只能放进约 1300 行，且必须是整行
        let line = "y".repeat(99);
        let text = vec![line.clone(); 6000].join("\n");
        let w = build_window(&text, 1, MAX_MAX_LINES, false);
        assert!(w.truncated, "预算拦下时 truncated 应为真");
        assert!(w.text.len() <= MAX_WINDOW_BYTES);
        assert_eq!(w.lines_returned, w.text.lines().count());
        // 没有半行：每行都完整
        assert!(w.text.lines().all(|l| l == line));
    }

    #[test]
    fn clip_line_leaves_short_lines_untouched() {
        assert_eq!(clip_line("hello"), ("hello".to_string(), false));
        assert_eq!(clip_line(""), (String::new(), false));
        let exact = "z".repeat(MAX_LINE_CHARS);
        assert_eq!(
            clip_line(&exact),
            (exact.clone(), false),
            "正好到上限不算裁"
        );
    }

    #[test]
    fn decode_bytes_handles_boms() {
        assert_eq!(decode_bytes(b"hello"), ("hello".to_string(), "utf-8"));
        assert_eq!(
            decode_bytes(&[0xEF, 0xBB, 0xBF, b'h', b'i']),
            ("hi".to_string(), "utf-8")
        );
        // UTF-16 LE / BE BOM
        assert_eq!(
            decode_bytes(&[0xFF, 0xFE, b'h', 0x00, b'i', 0x00]),
            ("hi".to_string(), "utf-16le")
        );
        assert_eq!(
            decode_bytes(&[0xFE, 0xFF, 0x00, b'h', 0x00, b'i']),
            ("hi".to_string(), "utf-16be")
        );
    }

    #[test]
    fn decode_ansi_decodes_gbk_bytes() {
        // 代码页写死 936 才可测 —— decode_bytes 用的 CP_ACP 随机器区域设置变。
        // 「中文」的 GBK 字节是 D6 D0 CE C4。
        assert_eq!(decode_ansi(&[0xD6, 0xD0, 0xCE, 0xC4], 936).unwrap(), "中文");
        assert_eq!(decode_ansi(&[], 936).unwrap(), "");
        // 完整的 GBK 句子（含全角标点）
        let raw = [
            0xD6, 0xD0, 0xCE, 0xC4, 0xB1, 0xE0, 0xC2, 0xEB, 0xB2, 0xE2, 0xCA, 0xD4, 0xA3, 0xBA,
            0xD5, 0xE2, 0xCA, 0xC7, 0xD2, 0xBB, 0xB6, 0xCE, 0x20, 0x47, 0x42, 0x4B, 0x20, 0xD5,
            0xFD, 0xCE, 0xC4, 0xA1, 0xA3,
        ];
        assert_eq!(
            decode_ansi(&raw, 936).unwrap(),
            "中文编码测试：这是一段 GBK 正文。"
        );
    }

    #[test]
    fn decode_bytes_prefers_utf8_then_ansi() {
        // 合法 UTF-8 原样返回
        assert_eq!(
            decode_bytes("中文".as_bytes()),
            ("中文".to_string(), "utf-8")
        );
        assert_eq!(
            decode_bytes(b"plain ascii"),
            ("plain ascii".to_string(), "utf-8")
        );
        // 非法 UTF-8 交给 ANSI 兜底：不该留下替换字符（具体字符随本机代码页，
        // 所以只断言「没有乱码」，精确解码由 decode_ansi 的 936 用例覆盖）
        let (gbk, encoding) = decode_bytes(&[0xD6, 0xD0, 0xCE, 0xC4]);
        assert_eq!(encoding, "ansi");
        assert!(!gbk.contains('\u{FFFD}'), "{gbk}");
        // 对照：这正是主程序读取器会给的结果（UTF-8 lossy）
        assert!(String::from_utf8_lossy(&[0xD6, 0xD0, 0xCE, 0xC4]).contains('\u{FFFD}'));
    }

    #[test]
    fn read_file_rejects_out_of_range_max_lines() {
        // 0 不再有「不限」的第二含义，超上限也直接拒 —— 与 PI-Desktop 的
        // schema（minimum 1 / max 4000）对齐。
        let path = std::env::temp_dir().join("everything_mcp_maxlines_probe.txt");
        std::fs::write(&path, "a\nb\n").unwrap();
        let p = path.to_string_lossy().to_string();

        for bad in [0usize, MAX_MAX_LINES + 1] {
            let err = read_file(&p, 1, bad, false).unwrap_err();
            assert_eq!(err.code, ERR_INVALID_ARGUMENT, "max_lines={bad}");
            assert!(err.message.contains("max_lines"), "{}", err.message);
        }
        // 边界值可用
        assert!(read_file(&p, 1, 1, false).is_ok());
        assert!(read_file(&p, 1, MAX_MAX_LINES, false).is_ok());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn binary_reason_rejects_binary_extensions_even_when_ascii() {
        // 关键用例：内容全是可打印 ASCII，嗅探看不出问题，只能靠扩展名拦。
        let ascii_pdf = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\n%%EOF\n";
        assert!(!looks_binary(ascii_pdf), "这份 PDF 的字节确实不像二进制");
        assert_eq!(
            binary_reason(ascii_pdf, r"D:\a\report.pdf"),
            Some("extension")
        );
        // 大小写与多级后缀都要认
        assert_eq!(binary_reason(b"x", r"D:\a\IMG.PNG"), Some("extension"));
        assert_eq!(binary_reason(b"x", r"D:\a\book.docx"), Some("extension"));
        assert_eq!(binary_reason(b"x", r"D:\a\pkg.tar.gz"), Some("extension"));
        for name in [
            "a.zip", "a.exe", "a.dll", "a.xlsx", "a.mp4", "a.ttf", "a.sqlite",
        ] {
            assert_eq!(binary_reason(b"x", name), Some("extension"), "{name}");
        }
    }

    #[test]
    fn binary_reason_keeps_text_formats_readable() {
        // 这些是文本，一个都不该被扩展名表拦住
        for name in [
            "a.json",
            "a.xml",
            "a.svg",
            "a.log",
            "a.csv",
            "a.tsv",
            "a.ipynb",
            "a.dat",
            "a.yml",
            "a.toml",
            "a.rs",
            "a.py",
            "a.md",
            "a.sql",
            "a.ini",
            "a.env.example",
        ] {
            assert_eq!(
                binary_reason(b"hello\nworld\n", name),
                None,
                "{name} 应可读"
            );
        }
    }

    #[test]
    fn binary_reason_sniffs_nul_and_control_heavy_content() {
        // NUL → 二进制
        assert_eq!(binary_reason(b"ab\0cd", "a.txt"), Some("content"));
        // 无 NUL 但控制字符占 40% → 二进制（PI 那条 30% 阈值的用例）
        let mut ctrl = Vec::new();
        for _ in 0..200 {
            ctrl.extend_from_slice(&[0x01, 0x02, b'a', b'b', b'c']);
        }
        assert!(!ctrl.contains(&0), "这份样本没有 NUL");
        assert_eq!(binary_reason(&ctrl, "a.txt"), Some("content"));
        // 少量控制字符（正常正文里的制表/换行）不算
        assert_eq!(binary_reason(b"col1\tcol2\r\nv1\tv2\r\n", "a.tsv"), None);
    }

    #[test]
    fn binary_reason_keeps_multibyte_text_readable() {
        // 中文 UTF-8：每个汉字 3 个 >= 0x80 的字节，按字节判必须算可打印
        assert_eq!(
            binary_reason("中文正文，含全角标点。".as_bytes(), "a.txt"),
            None
        );
        // GBK 双字节
        assert_eq!(binary_reason(&[0xD6, 0xD0, 0xCE, 0xC4], "a.txt"), None);
        // 大段中文 + 少量 ASCII 混排
        let mixed = format!("{}fn main() {{}}\n", "中文注释".repeat(200));
        assert_eq!(binary_reason(mixed.as_bytes(), "a.rs"), None);
    }

    #[test]
    fn binary_reason_exempts_utf16_with_bom() {
        // UTF-16 正文原始字节里全是 NUL —— 不豁免就会被自己的嗅探判成二进制
        let utf16 = [0xFF, 0xFE, b'h', 0x00, b'i', 0x00, b'!', 0x00];
        assert!(looks_binary(&utf16), "原始字节确实有 NUL");
        assert_eq!(binary_reason(&utf16, "a.txt"), None, "带 BOM 要放行");
        assert_eq!(binary_reason(&[0xFE, 0xFF, 0x00, b'h'], "a.txt"), None);
    }

    #[test]
    fn binary_reason_sniffs_utf16_be_with_correct_endianness() {
        // FE FF + 重复 U+0001：按 BOM 指定的大端解码是控制字符（二进制）；
        // 若误按小端解码，字节对 00 01 会变成 U+0100（可打印的 Ā），
        // 嗅探就会把这份二进制放行 —— 字节序必须跟着 BOM 走。
        let mut raw = vec![0xFE, 0xFF];
        for _ in 0..100 {
            raw.extend_from_slice(&[0x00, 0x01]);
        }
        assert_eq!(binary_reason(&raw, "a.txt"), Some("content"));
        // 对照：同样的码位按可打印字符编码时嗅探必须放行 —— 证明上面的
        // Some("content") 来自「控制字符」而非误判。
        assert!(!looks_binary("\u{0100}".repeat(100).as_bytes()));
    }

    #[test]
    fn binary_message_names_the_reason() {
        let by_ext = binary_message(r"D:\a\report.pdf", "extension");
        assert!(by_ext.contains(".pdf"), "{by_ext}");
        assert!(by_ext.contains("binary"), "{by_ext}");
        let by_content = binary_message(r"D:\a\x.txt", "content");
        assert!(by_content.contains("binary content"), "{by_content}");
        assert!(by_content.contains("30%"), "{by_content}");
    }

    #[test]
    fn read_file_rejects_ascii_only_pdf_by_extension() {
        // 端到端：这份文件在改动前会被当正文返回（实测过）
        let path = std::env::temp_dir().join("everything_mcp_ascii_probe.pdf");
        std::fs::write(
            &path,
            b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\n%%EOF\n",
        )
        .unwrap();
        let err = read_file(&path.to_string_lossy(), 1, 10, false).unwrap_err();
        assert_eq!(err.code, ERR_BINARY_CONTENT);
        assert!(err.message.contains(".pdf"), "{}", err.message);
        // 同一份内容换个文本后缀就能读 —— 证明拦的是扩展名不是内容
        let txt = std::env::temp_dir().join("everything_mcp_ascii_probe.txt");
        std::fs::write(
            &txt,
            b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\n%%EOF\n",
        )
        .unwrap();
        assert!(read_file(&txt.to_string_lossy(), 1, 10, false).is_ok());
        // grep 那条路同样跳过二进制，并且要给出 Binary 这个原因
        assert_eq!(
            read_text_for_matching(&path.to_string_lossy())
                .unwrap_err()
                .code,
            ERR_BINARY_CONTENT
        );
        assert!(read_text_for_matching(&txt.to_string_lossy()).is_ok());

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&txt);
    }

    #[test]
    fn read_file_denies_sensitive_paths_before_touching_them() {
        // 黑名单在 stat 之前生效：不存在的敏感路径也报 PATH_DENIED 而不是 NOT_FOUND
        let err = read_file(r"C:\definitely\missing\.ssh\id_rsa", 1, 10, false).unwrap_err();
        assert_eq!(err.code, ERR_PATH_DENIED);
        assert_eq!(
            err.path.as_deref(),
            Some(r"C:\definitely\missing\.ssh\id_rsa")
        );

        let err = read_file(r"D:\proj\.env", 1, 10, false).unwrap_err();
        assert_eq!(err.code, ERR_PATH_DENIED);

        let err = read_file(r"D:\repo\.git\objects\ab\cd", 1, 10, false).unwrap_err();
        assert_eq!(err.code, ERR_PATH_DENIED);
    }

    #[test]
    fn read_file_reports_missing_files_with_their_own_code() {
        let missing = r"C:\definitely\missing\plain-file-that-is-not-there.txt";
        let err = read_file(missing, 1, 10, false).unwrap_err();
        assert_eq!(err.code, ERR_NOT_FOUND);
        assert_eq!(err.path.as_deref(), Some(missing));
    }

    #[test]
    fn read_file_formats_line_numbers_when_requested() {
        let root = std::env::temp_dir().join(format!("emcp_ln_probe_{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("numbered.txt");
        std::fs::write(&path, "first line\nsecond line\nthird line\n").unwrap();
        let p = path.to_string_lossy();

        let unnumbered = read_file(&p, 1, 10, false).unwrap();
        assert!(!unnumbered.line_numbers);
        assert_eq!(unnumbered.text, "first line\nsecond line\nthird line");

        let numbered = read_file(&p, 1, 10, true).unwrap();
        assert!(numbered.line_numbers);
        assert_eq!(
            numbered.text,
            "1 | first line\n2 | second line\n3 | third line"
        );

        let sub_window = read_file(&p, 2, 2, true).unwrap();
        assert_eq!(sub_window.text, "2 | second line\n3 | third line");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn perf_read_file_tail_ring_buffer_scales_cleanly() {
        let root = std::env::temp_dir().join(format!("emcp-perf-tail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let p = root.join("large.log");
        let mut buf = String::with_capacity(2_200_000);
        for i in 0..40_000 {
            buf.push_str(&format!(
                "2026-12-07T10:00:00Z INFO worker line={i} payload=abcdef0123456789\n"
            ));
        }
        std::fs::write(&p, &buf).unwrap();

        let t0 = std::time::Instant::now();
        let res = read_file_tail(p.to_str().unwrap(), 200, true).unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(res.total_lines, 40_000);
        assert_eq!(res.lines_returned, 200);
        assert!(
            elapsed.as_secs_f64() < 2.0,
            "read_file_tail took too long: {elapsed:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
