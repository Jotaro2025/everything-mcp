//! ini_settings.rs — 插件设置的兜底读取（PM_START 时用）
//!
//! 背景：主程序在 PM_START 传入的设置上下文（sorted_list）实测读不到插件
//! 自己的设置项 —— 即使 PM_SAVE_SETTINGS 明明把 `mcp_enabled=1` 写进了
//! `%APPDATA%\Everything\Plugins.ini` 的 `[everything_mcp64.dll]` 段，
//! 下次启动 PM_START 仍然只拿到默认值（enabled=false、port=8285、
//! bind=127.0.0.1）。而选项对话框的 Apply 是即时生效的，于是出现
//! 「启用后重启 Everything 又变回未启用」。
//!
//! 主程序的写入路径（PM_SAVE_SETTINGS → Plugins.ini）是可靠的，所以这里
//! 自己按同样格式解析 Plugins.ini 作为回退：host 读不到未启用时用它。
//! 只读不写，绝不与主程序抢这个文件。

use std::path::PathBuf;

/// 部署后的 DLL 文件名 —— 主程序按它给 Plugins.ini 里的段命名。
#[cfg(target_pointer_width = "64")]
const SECTION: &str = "everything_mcp64.dll";
#[cfg(target_pointer_width = "32")]
const SECTION: &str = "everything_mcp32.dll";

/// 从 Plugins.ini 解析出来的设置。段存在但没有 `mcp_enabled` 键时为 None。
pub struct PersistedSettings {
    pub enabled: bool,
    pub port: Option<u16>,
    pub bind: Option<String>,
    /// `mcp_global_search` 原始整数（0 拒绝 / 1 审核 / 2 允许）。缺键或不是
    /// 数字时为 None；越界值不在这里管，交给 `GlobalSearchMode::from_int`
    /// 归到默认档。
    pub global_search: Option<i32>,
    /// 可选的 HTTP Bearer 鉴权令牌（`mcp_auth_token`），**哈希存储
    /// 形式**（`sha256:<hex>`，见 [`super::sha256`]）。为空或缺失时
    /// 不启用。旧版 INI 里的明文在解析时就地转成哈希形式 —— 本模块
    /// 只读不写（不与主程序抢 Plugins.ini），迁移落盘靠下一次
    /// PM_SAVE_SETTINGS 由 options 以哈希形式写回；在此之前明文仍在
    /// 磁盘上，但内存与校验路径里已无明文。
    pub auth_token: Option<String>,
}

/// 读持久化设置：先 `%APPDATA%\Everything\Plugins.ini`（app_data=1 时主程序
/// 就用这个位置），再退到 Everything.exe 旁边的 Plugins.ini（app_data=0 的
/// 便携安装）。都读不到或没有我们的段时返回 None。
pub fn read_persisted() -> Option<PersistedSettings> {
    for path in candidate_paths() {
        if let Ok(bytes) = std::fs::read(&path) {
            let content = decode_ini(&bytes);
            if let Some(s) = parse_section(&content) {
                super::diag::write(&format!(
                    "ini_settings: loaded from {} (enabled={})",
                    path.display(),
                    s.enabled
                ));
                return Some(s);
            }
        }
    }
    None
}

/// Plugins.ini 的宽容解码：UTF-16 LE/BE BOM → UTF-8（含 UTF-8 BOM 剥除）→
/// 本机 ANSI → UTF-8 lossy。
///
/// 与 journal.rs 对 Everything.ini 的处理对齐：Windows 的 ini 写入器可能
/// 按系统区域写出 UTF-16，按 UTF-8 硬解会得到 NUL 交错的乱码、段名匹配
/// 全部落空 —— 「重启后变回未启用」的兜底就无声失效了。
fn decode_ini(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        let little = bytes[0] == 0xFF;
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                if little {
                    u16::from_le_bytes(*c)
                } else {
                    u16::from_be_bytes(*c)
                }
            })
            .collect();
        return String::from_utf16_lossy(&units);
    }
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    if let Ok(s) = core::str::from_utf8(body) {
        return s.to_string();
    }
    // 不是合法 UTF-8 且无 BOM —— 按本机 ANSI 代码页解（read.rs 对文件正文
    // 同样如此；中文 Windows 即 GBK）。
    #[cfg(windows)]
    {
        use windows_sys::Win32::Globalization::{MultiByteToWideChar, CP_ACP};
        if !body.is_empty() && body.len() <= i32::MAX as usize {
            let units = unsafe {
                MultiByteToWideChar(
                    CP_ACP,
                    0,
                    body.as_ptr(),
                    body.len() as i32,
                    core::ptr::null_mut(),
                    0,
                )
            };
            if units > 0 {
                let mut buf = vec![0u16; units as usize];
                let written = unsafe {
                    MultiByteToWideChar(
                        CP_ACP,
                        0,
                        body.as_ptr(),
                        body.len() as i32,
                        buf.as_mut_ptr(),
                        units,
                    )
                };
                if written > 0 {
                    buf.truncate(written as usize);
                    return String::from_utf16_lossy(&buf);
                }
            }
        }
    }
    String::from_utf8_lossy(body).into_owned()
}

fn candidate_paths() -> Vec<PathBuf> {
    let name = crate::host_context::HostContext::current().ini_name("Plugins");
    let mut paths = Vec::new();
    if let Ok(appdata) = std::env::var("APPDATA") {
        paths.push(PathBuf::from(appdata).join("Everything").join(&name));
    }
    // current_exe() 是宿主进程的 Everything.exe；便携安装时 Plugins.ini 在它旁边。
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            paths.push(dir.join(&name));
        }
    }
    paths
}

/// 解析 `[everything_mcp64.dll]` 段里的 `mcp_*` 键。段名大小写不敏感、
/// 允许空白；其他段的同名键一律忽略。
fn parse_section(content: &str) -> Option<PersistedSettings> {
    let mut in_section = false;
    let mut enabled: Option<bool> = None;
    let mut port: Option<u16> = None;
    let mut bind: Option<String> = None;
    let mut global_search: Option<i32> = None;
    let mut auth_token: Option<String> = None;

    for line in content.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix('[') {
            // strip_prefix 对 ASCII 前缀按字节切，不存在「索引切在字符中间」的问题。
            in_section = rest
                .trim_end_matches(']')
                .trim()
                .eq_ignore_ascii_case(SECTION);
            continue;
        }
        if !in_section {
            continue;
        }
        let (key, value) = match line.split_once('=') {
            Some(kv) => kv,
            None => continue,
        };
        let (key, value) = (key.trim(), value.trim());
        match key {
            "mcp_enabled" => enabled = Some(value.parse::<i64>().map(|v| v != 0).unwrap_or(false)),
            "mcp_port" => port = value.parse::<u16>().ok().filter(|p| *p != 0),
            "mcp_bind" => {
                if !value.is_empty() {
                    bind = Some(value.to_string());
                }
            }
            "mcp_global_search" => global_search = value.parse::<i32>().ok(),
            "mcp_auth_token" => {
                // 明文（旧版）与哈希形式都接受，统一规范化为哈希
                // 形式；空值 = 未启用。
                auth_token = super::sha256::normalize_stored(value);
            }
            _ => {}
        }
    }

    let enabled = enabled?;
    Some(PersistedSettings {
        enabled,
        port,
        bind,
        global_search,
        auth_token,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // The same persistence cases must cover the installed DLL name on x86.
    fn parse_section(content: &str) -> Option<PersistedSettings> {
        let content = content
            .replace("everything_mcp64.dll", SECTION)
            .replace("Everything_MCP64.DLL", &SECTION.to_uppercase());
        super::parse_section(&content)
    }

    #[test]
    fn parses_our_section_with_all_keys() {
        let content = "; comment\r\n[etp_server64.dll]\r\nenabled=0\r\n\r\n[everything_mcp64.dll]\r\nmcp_enabled=1\r\nmcp_port=8285\r\nmcp_bind=127.0.0.1\r\nmcp_global_search=1\r\n\r\n[http_server64.dll]\r\nport=80\r\n";
        let s = parse_section(content).expect("section present");
        assert!(s.enabled);
        assert_eq!(s.port, Some(8285));
        assert_eq!(s.bind.as_deref(), Some("127.0.0.1"));
        assert_eq!(s.global_search, Some(1));
    }

    #[test]
    fn missing_section_returns_none() {
        assert!(parse_section("[etp_server64.dll]\nenabled=1\n").is_none());
    }

    #[test]
    fn disabled_value_is_preserved() {
        let content = "[everything_mcp64.dll]\nmcp_enabled=0\n";
        let s = parse_section(content).expect("section present");
        assert!(!s.enabled);
        assert_eq!(s.port, None);
    }

    #[test]
    fn keys_outside_our_section_are_ignored() {
        // mcp_enabled 出现在别的段里，不应被误读。
        let content = "[other]\nmcp_enabled=1\n[everything_mcp64.dll]\nmcp_port=9000\n";
        assert!(parse_section(content).is_none());
    }

    #[test]
    fn invalid_port_and_empty_bind_are_dropped() {
        let content = "[everything_mcp64.dll]\nmcp_enabled=1\nmcp_port=99999\nmcp_bind=\n";
        let s = parse_section(content).unwrap();
        assert_eq!(s.port, None);
        assert_eq!(s.bind, None);
        assert_eq!(s.global_search, None);
    }

    #[test]
    fn missing_or_non_numeric_global_search_is_none() {
        // 缺键 → None；非数字 → None（交给 from_int/默认档兜底）。
        let content = "[everything_mcp64.dll]\nmcp_enabled=1\n";
        assert_eq!(parse_section(content).unwrap().global_search, None);
        let content = "[everything_mcp64.dll]\nmcp_enabled=1\nmcp_global_search=abc\n";
        assert_eq!(parse_section(content).unwrap().global_search, None);
        // 0（拒绝）是合法值，不能被当成「没设」。
        let content = "[everything_mcp64.dll]\nmcp_enabled=1\nmcp_global_search=0\n";
        assert_eq!(parse_section(content).unwrap().global_search, Some(0));
    }

    #[test]
    fn section_match_is_case_insensitive_and_trims() {
        let content = "[ Everything_MCP64.DLL ]\nmcp_enabled=1\n";
        assert!(parse_section(content).is_some());
    }

    #[test]
    fn auth_token_plaintext_is_migrated_to_hash_form() {
        // 旧版明文：解析后只剩哈希形式，同一令牌仍可校验。
        let content = "[everything_mcp64.dll]\nmcp_enabled=1\nmcp_auth_token=secret-token-123\n";
        let s = parse_section(content).unwrap();
        let stored = s.auth_token.expect("token present");
        assert!(stored.starts_with("sha256:"), "{stored}");
        assert!(!stored.contains("secret"));
        assert!(super::super::sha256::verify_token(
            "secret-token-123",
            &stored
        ));
        // 已哈希形式原样保留（幂等迁移）。
        let content = format!("[everything_mcp64.dll]\nmcp_enabled=1\nmcp_auth_token={stored}\n");
        assert_eq!(
            parse_section(&content).unwrap().auth_token.as_deref(),
            Some(stored.as_str())
        );
        // 空值 = 未启用。
        let content = "[everything_mcp64.dll]\nmcp_enabled=1\nmcp_auth_token=\n";
        assert_eq!(parse_section(content).unwrap().auth_token, None);
    }

    #[test]
    fn decodes_utf16_le_ini_with_bom() {
        // Windows ini 写入器可能按 UTF-16 写出 —— 硬按 UTF-8 解会得到
        // NUL 交错的乱码，段匹配全落空，兜底无声失效。
        let mut bytes = vec![0xFF, 0xFE];
        for unit in "[everything_mcp64.dll]\nmcp_enabled=1\n".encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let s = parse_section(&decode_ini(&bytes)).expect("utf16 ini must parse");
        assert!(s.enabled);
    }

    #[test]
    fn decodes_utf8_bom_ini() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(b"[everything_mcp64.dll]\nmcp_enabled=1\n");
        assert!(parse_section(&decode_ini(&bytes)).is_some());
    }
}
