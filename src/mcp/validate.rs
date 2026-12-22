//! validate.rs — 工具入参校验与路径规范化
//!
//! MCP 客户端是 LLM，传来的参数常带「人类书写」的痕迹：包裹引号、正斜杠、
//! 双反斜杠、尾部分隔符。Everything 的搜索语法按字面匹配路径，
//! 这些差异会直接导致 0 结果且无从诊断。这里在触达主程序之前统一收拾干净，
//! 收拾不了的给出带范例的错误消息 —— 让 LLM 一次改对，而不是盲目重试。

/// 缺 folder 参数时的错误消息（顺便告诉调用方期望的格式）。
pub const MISSING_FOLDER_MSG: &str = "missing 'folder': expected an absolute path like 'C:\\Users\\me\\project' or a UNC path like '\\\\server\\share'";

/// pattern / filter / exclude 等搜索输入的字节上限。
///
/// Everything 查询与正则编译的成本随输入长度增长，1 MiB 请求体里
/// 塞一条 900 KiB 的 pattern 没有任何合法用途 —— 8 KiB 对最复杂的
/// 手写查询也绰绰有余。超限直接报 INVALID_PARAMS，且错误消息只报
/// 长度不回显原文（回显本身就是响应放大）。
pub const MAX_INPUT_BYTES: usize = 8 * 1024;

/// 校验单个搜索输入的长度。`field` 是参数名（pattern/filter/exclude）。
pub fn check_input_len(field: &str, value: &str) -> Result<(), String> {
    if value.len() > MAX_INPUT_BYTES {
        return Err(format!(
            "'{}' is too long: {} bytes (limit {} bytes) — narrow the search instead of sending a longer expression",
            field,
            value.len(),
            MAX_INPUT_BYTES
        ));
    }
    Ok(())
}

/// 规范化并校验 folder 参数。
///
/// 依次处理：去首尾空白与成对包裹引号 → 拒空/控制字符/内部引号/通配符 →
/// 正斜杠转反斜杠 → UNC 与普通路径分别折叠连续反斜杠 → 去尾斜杠
/// （保留 `C:\` 盘符根与 `\\server\share` 形态）→ 校验盘符绝对路径。
///
/// 返回值即可直接拼进 Everything 搜索语法的字面路径。
pub fn normalize_folder(input: &str) -> Result<String, String> {
    let mut s = input.trim();
    // LLM 常把路径带引号传来 —— 去掉成对的包裹引号。
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        s = s[1..s.len() - 1].trim();
    }
    if s.is_empty() {
        return Err(MISSING_FOLDER_MSG.to_string());
    }
    if s.chars().any(|c| c.is_control()) {
        return Err(format!(
            "folder must not contain control characters; received {:?}",
            input
        ));
    }
    // 长路径前缀归一化：\\?\C:\proj → C:\proj、\\?\UNC\srv\share →
    // \\srv\share。Everything 索引里存的是普通形态，前缀原样拼进
    // 搜索语法只会 0 命中；剥掉既兼容 LLM 的拼写，又让后面的
    // 通配符检查不被前缀里的 '?' 误伤。\\?\Volume{GUID}\ 与
    // \\?\ 后跟其它形态一律拒绝（fail-closed）。
    let owned: String;
    let s = if let Some(rest) = s.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        // get() 切片：rest 以多字节字符开头时按字节切会 panic。
        if rest
            .get(..4)
            .is_some_and(|head| head.eq_ignore_ascii_case(r"UNC\"))
        {
            owned = format!(r"\\{}", &rest[4..]);
        } else if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/')
        {
            owned = rest.to_string();
        } else {
            return Err(format!(
                "folder must be an absolute path like 'C:\\Users\\me\\project' or a UNC path like '\\\\server\\share'; received {:?}",
                input
            ));
        }
        owned.as_str()
    } else {
        s
    };
    if s.contains('"') {
        return Err(format!(
            "folder must not contain double quotes (they would break the search syntax); received {:?}",
            input
        ));
    }
    if s.contains('*') || s.contains('?') {
        return Err(format!(
            "folder must be a literal path without wildcards (* or ?); put wildcards in 'pattern' instead; received {:?}",
            input
        ));
    }

    // 统一分隔符：Windows 接受正斜杠，Everything 的路径语法用反斜杠。
    let unified = s.replace('/', "\\");

    // 设备命名空间不是文件夹：\\.\pipe\... 在 UNC 分支里会被当成
    // server="." 的共享，必须先拦。
    if unified.starts_with(r"\\.\") {
        return Err(format!(
            "folder must be an absolute path like 'C:\\Users\\me\\project' or a UNC path like '\\\\server\\share' (device paths are not folders); received {:?}",
            input
        ));
    }
    // 备用数据流语法：盘符冒号之外出现 ':' 即流拼写
    // （C:\proj::$DATA、\\srv\share:stream）。folder 是字面路径，
    // 流名拼进搜索语法只会静默 0 命中或指向非索引内容，拒绝。
    // 非盘符/UNC 形态（如相对路径）不在此拦，交给后面的绝对路径
    // 校验给出更贴切的报错。
    let bytes = unified.as_bytes();
    let stream_colon = if unified.starts_with(r"\\") {
        unified.contains(':')
    } else if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        unified[2..].contains(':')
    } else {
        false
    };
    if stream_colon {
        return Err(format!(
            "folder must not contain NTFS alternate-data-stream syntax (':' beyond the drive letter); received {:?}",
            input
        ));
    }

    if let Some(rest) = unified.strip_prefix("\\\\") {
        // UNC：保留前导双反斜杠，折叠其余连续反斜杠。
        let mut out = String::from("\\\\");
        let mut prev_bs = true;
        for c in rest.chars() {
            if c == '\\' {
                if !prev_bs {
                    out.push('\\');
                }
                prev_bs = true;
            } else {
                out.push(c);
                prev_bs = false;
            }
        }
        // 去尾斜杠，但至少保留 \\server\share 两段。
        while out.ends_with('\\') && out.len() > 2 {
            out.pop();
        }
        if out.matches('\\').count() < 3 {
            return Err(format!(
                "folder must be a full UNC path like '\\\\server\\share'; received {:?}",
                input
            ));
        }
        return Ok(out);
    }

    // 普通路径：折叠连续反斜杠（LLM 常见的转义失误）。
    let mut out = String::with_capacity(unified.len());
    let mut prev_bs = false;
    for c in unified.chars() {
        if c == '\\' {
            if !prev_bs {
                out.push('\\');
            }
            prev_bs = true;
        } else {
            out.push(c);
            prev_bs = false;
        }
    }
    // 盘符校验：X: 开头。
    let bytes = out.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return Err(format!(
            "folder must be an absolute path like 'C:\\Users\\me\\project' or a UNC path like '\\\\server\\share'; received {:?}",
            input
        ));
    }
    if out.len() == 2 {
        out.push('\\'); // "C:" → "C:\"
    }
    // X: 后必须紧跟反斜杠 —— 拒绝 "C:foo" 这类相对盘符路径。
    if out.as_bytes().get(2) != Some(&b'\\') {
        return Err(format!(
            "folder must start with a drive letter and backslash like 'C:\\Users\\me\\project'; received {:?}",
            input
        ));
    }
    // 去尾斜杠，但保留盘符根 C:\。
    while out.ends_with('\\') && out.len() > 3 {
        out.pop();
    }
    Ok(out)
}

/// 校验 pattern（Everything 搜索语法）并去掉首尾空白。
///
/// 空 pattern 合法 —— 表示列出文件夹下全部条目。这里挡控制字符与
/// 超长输入（[`MAX_INPUT_BYTES`]）。
pub fn validate_pattern(input: &str) -> Result<String, String> {
    check_input_len("pattern", input)?;
    let p = input.trim();
    if p.chars().any(|c| c.is_control()) {
        return Err(format!(
            "pattern must not contain control characters; received {:?}",
            input
        ));
    }
    Ok(p.to_string())
}

/// 把 shell/ripgrep 风格的 globstar 与 `./` 前缀翻译成 Everything 语义。
///
/// LLM 常直接写 `**/*.cs` —— Everything 没有 globstar 语法，原样传会得到
/// 0 条且无从诊断（评测里正是这么踩坑的）。本插件的搜索以 folder 为根递归
/// （`"<folder>\"` 路径前缀），`**/` 想表达的「整棵子树」恰是默认语义，
/// 所以剥掉开头的 globstar 即可，其余部分原样保留。
///
/// 只处理**开头**的 globstar：`src/**/*.cs` 这类中间 globstar 无法忠实
/// 翻译（Everything 无对应概念），原样返回 —— 客户端会看到 0 条和
/// `total: 0`，比悄悄改错语义好。
pub fn translate_globstar(pattern: &str) -> String {
    let mut p = pattern.trim();
    loop {
        if let Some(rest) = p.strip_prefix("**/").or_else(|| p.strip_prefix("**\\")) {
            p = rest.trim_start();
            continue;
        }
        if let Some(rest) = p.strip_prefix("./").or_else(|| p.strip_prefix(".\\")) {
            p = rest;
            continue;
        }
        break;
    }
    p.to_string()
}

/// 把常见的大模型语法习惯转换为 Everything 1.5 原生搜索语法。
///
/// 大模型常常按照习惯书写参数，如：
///   - `extension:rs` 或 `extension:rs;toml` -> `ext:rs` 或 `ext:rs;toml`
///   - `modified:today` -> `dm:today`
///   - `created:today` -> `dc:today`
///   - `filename:readme` -> `name:readme`
///   - `*.{rs,toml}` -> `ext:rs;toml`
pub fn translate_syntax_aliases(pattern: &str) -> String {
    let p = pattern.trim();
    if p.is_empty() {
        return String::new();
    }
    let mut out_tokens = Vec::new();
    for token in p.split_whitespace() {
        if let Some(rest) = token
            .strip_prefix("extension:")
            .or_else(|| token.strip_prefix("Extension:"))
        {
            out_tokens.push(format!("ext:{}", rest));
        } else if let Some(rest) = token
            .strip_prefix("modified:")
            .or_else(|| token.strip_prefix("Modified:"))
        {
            out_tokens.push(format!("dm:{}", rest));
        } else if let Some(rest) = token
            .strip_prefix("created:")
            .or_else(|| token.strip_prefix("Created:"))
        {
            out_tokens.push(format!("dc:{}", rest));
        } else if let Some(rest) = token
            .strip_prefix("filename:")
            .or_else(|| token.strip_prefix("Filename:"))
        {
            out_tokens.push(format!("name:{}", rest));
        } else if token.starts_with("*.{") && token.ends_with('}') {
            let inner = &token[3..token.len() - 1];
            let exts = inner.replace(',', ";");
            out_tokens.push(format!("ext:{}", exts));
        } else {
            out_tokens.push(token.to_string());
        }
    }
    out_tokens.join(" ")
}

/// 一个搜索项里是否用了 `content:` 搜索函数。
///
/// 统一小写查子串即可：Windows 文件名里不允许冒号，`content:` 出现在搜索串里
/// 只可能是搜索函数 —— 连 `case:content:"…"` 这种函数链写法也一并挡住。
fn uses_content_function(term: &str) -> bool {
    term.to_ascii_lowercase().contains("content:")
}

/// 校验全局搜索（search_everywhere）的 pattern —— 文件夹范围之外的额外护栏。
///
/// 全局搜索的暴露面是整个索引，pattern 再放任下去就是「列出全盘」：
///   - 去掉空白后至少 2 个字符 —— 空 / 单字符 pattern 的命中量是灾难级的，
///     全局场景下没有「列出全部」的合法需求（那属于 list_folder）；
///   - 禁止 `content:` —— 正文检索必须收窄到文件夹（search_in_folder），
///     全局 `content:` 等于读遍所有已索引磁盘上的所有文件，慢且危险。
///
/// 注意第一条只挡「空/单字符」，**不是范围控制**：`*.`、`a*`、`dm:thisyear`
/// 都合法且命中量巨大。真正的范围控制是模式闸门（拒绝档）与 `max_results`
/// 窗口（500 封顶），别把这条护栏当成防全盘枚举。
///
/// 入参应当已经过 [`validate_pattern`] + [`translate_globstar`]。
pub fn validate_global_pattern(pattern: &str) -> Result<String, String> {
    let p = pattern.trim();
    if p.chars().count() < 2 {
        return Err(format!(
            "global 'pattern' must be at least 2 characters — a global search needs a name to look for (e.g. '*.vhd', '\"quarterly report\"'); received {:?}",
            pattern
        ));
    }
    if uses_content_function(p) {
        return Err(format!(
            "global 'pattern' must not use 'content:' — a full-disk content scan is too slow and too broad; use search_in_folder with a folder to narrow the scope; received {:?}",
            pattern
        ));
    }
    Ok(p.to_string())
}

/// 折叠一个 exclude 项里重复的反斜杠。
///
/// 为什么必须做：`normalize_folder` 早就为 folder 参数折叠重复反斜杠
/// （LLM 把 Windows 路径写成 `\\target\\` 是常见失误），而 exclude 项原先
/// 原样透传 —— 同一个书写错误在 folder 上被原谅、在 exclude 上**静默失效**。
/// 1.1.4 实机实测同一查询：不排除 30 条、`\target\` 22 条、
/// `\\target\\` 又是 30 条 —— 后者一条都没排除，也不报错，调用方只会看到
/// 结果里多出一堆本该排除的噪声。
///
/// 折叠是安全的，不需要给 UNC 开特例：Everything 对完整路径做**子串**匹配，
/// `\\NAS\old\` 与 `\NAS\old\` 命中同一批文件（后者是 `\\NAS\old\x` 的子串，
/// 前者也是），所以「排除整个共享」这种用法折叠后照样生效。
///
/// 只作用于 exclude，**不碰 pattern**：pattern 在 `match_regex` 下可能是正则，
/// 把 `\\.` 折叠成 `\.` 会改变语义。
pub fn normalize_exclude_term(term: &str) -> String {
    let mut out = String::with_capacity(term.len());
    let mut prev_bs = false;
    for c in term.trim().chars() {
        if c == '\\' {
            if !prev_bs {
                out.push('\\');
            }
            prev_bs = true;
        } else {
            out.push(c);
            prev_bs = false;
        }
    }
    out
}

/// 校验全局搜索的 `exclude` 项 —— `content:` 闸门的第二半。
///
/// 为什么必须单独查一遍：`exclude` 的每一项都会被拼成 `!term` 进**同一条**
/// 全局查询（见 tools.rs 的 combine_query）。只查 pattern 的话，
/// `exclude: ["content:\"x\""]` 就能从旁边绕过去，造出一条带 `content:` 的
/// 全索引查询 —— 而否定的正文项照样要 Everything 逐文件评估内容，正是护栏
/// 要拦的那种全盘扫描。文件夹范围内不设此限（`search_in_folder` 的
/// `exclude` 不受影响）：那里范围已经收窄，正文检索是合法用法。
pub fn validate_global_excludes(terms: &[String]) -> Result<(), String> {
    for t in terms {
        if uses_content_function(t) {
            return Err(format!(
                "global 'exclude' must not use 'content:' — a full-disk content scan is too slow and too broad; use search_in_folder with a folder to narrow the scope; received {:?}",
                t
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_folder_rejects_ads_and_device_paths() {
        for bad in [
            r"C:\proj::$DATA",
            r"C:\proj\sub:hidden",
            r"\\server\share:stream",
            r"\\.\pipe\evil",
            r"\\.\C:\proj",
            "//./pipe/evil",
            r"\\?\Volume{12345678-1234-1234-1234-123456789abc}\proj",
        ] {
            assert!(normalize_folder(bad).is_err(), "{bad} 应被拒绝");
        }
    }

    #[test]
    fn normalize_folder_keeps_normal_and_unc_paths() {
        // 正常盘符路径、UNC 文件夹（已索引共享是合法场景）不误伤。
        assert_eq!(
            normalize_folder(r"C:\Users\me\project").unwrap(),
            r"C:\Users\me\project"
        );
        assert_eq!(
            normalize_folder(r"\\server\share\docs").unwrap(),
            r"\\server\share\docs"
        );
        assert_eq!(
            normalize_folder("//server/share").unwrap(),
            r"\\server\share"
        );
        // 长路径前缀归一化成索引里的普通形态。
        assert_eq!(
            normalize_folder(r"\\?\C:\Users\me\project").unwrap(),
            r"C:\Users\me\project"
        );
        assert_eq!(
            normalize_folder(r"\\?\UNC\server\share\docs").unwrap(),
            r"\\server\share\docs"
        );
    }

    #[test]
    fn pattern_length_is_capped() {
        let ok = "a".repeat(MAX_INPUT_BYTES);
        assert!(validate_pattern(&ok).is_ok());
        let too_long = "a".repeat(MAX_INPUT_BYTES + 1);
        let err = validate_pattern(&too_long).unwrap_err();
        assert!(err.contains("too long"), "{err}");
        // 错误消息不回显超长原文。
        assert!(err.len() < 300, "{}", err.len());
        assert!(check_input_len("filter", &too_long).is_err());
        assert!(check_input_len("exclude", &ok).is_ok());
    }
}
