//! grep.rs
//!
//! `grep` 工具：按正则逐行搜文件内容，返回**命中行与行号**。
//!
//! 与 `search_in_folder` 的分工：后者用 Everything 索引回答「哪些文件的正文里
//! 出现过这个词」，但只到**文件**粒度（返回路径）；本工具在候选文件里逐行
//! 匹配，给出 `行号 + 正文`。候选选择仍然交给 Everything 索引 —— 这是本项目的
//! 差异化优势（跨全盘按名字 / 时间 / 扩展名秒级锁定候选），逐行匹配才自己做。
//!
//! 两道闸门防止「一次 grep 读穿整个盘」：
//!   - 候选文件数上限 [`MAX_CANDIDATE_FILES`]（Everything 一次最多给这么多）；
//!   - 读取字节总量上限 [`MAX_TOTAL_BYTES`]（2000 × 8 MiB 最坏是 16 GB）。
//!
//! 两道闸门都触发时都会把 `truncated` 置真，并如实报出 `candidates` /
//! `files_scanned` / `bytes_scanned`，让调用方知道是卡在哪一道上。

use regex::{Regex, RegexBuilder};
use std::sync::Arc;

use super::budget::ScanBudget;
use super::read;
use super::search::{search_in_folder, SearchOptions, SearchScope, SortKey};
use std::time::{Duration, Instant};

/// 默认最多返回多少条命中（content 模式）或多少个文件（其余模式）。
pub const DEFAULT_HEAD_LIMIT: usize = 200;
/// `head_limit` 上限。
pub const MAX_HEAD_LIMIT: usize = 2000;
/// `context_lines` 上限（前后最多各 5 行）。
pub const MAX_CONTEXT_LINES: usize = 5;
/// 候选文件数上限 —— 超过就只处理前这么多。
pub const MAX_CANDIDATE_FILES: usize = 2000;
/// 单次 grep 读取的字节总量上限。
pub const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// 等待 Everything 完成候选查询的默认超时。
pub const DEFAULT_TIMEOUT_MS: u32 = 10_000;

/// 输出模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    /// 命中行 + 行号（默认）。
    Content,
    /// 只列有命中的文件路径。
    FilesWithMatches,
    /// 每个文件的命中次数。
    Count,
}

impl OutputMode {
    pub fn as_str(self) -> &'static str {
        match self {
            OutputMode::Content => "content",
            OutputMode::FilesWithMatches => "filesWithMatches",
            OutputMode::Count => "count",
        }
    }

    /// 解析输出模式，顺带收几个 LLM 常写的同义字。
    pub fn parse(s: &str) -> Option<Self> {
        match s
            .trim()
            .to_ascii_lowercase()
            .replace(['_', '-'], "")
            .as_str()
        {
            "" | "content" | "lines" | "matches" => Some(OutputMode::Content),
            "fileswithmatches" | "files" | "filenames" => Some(OutputMode::FilesWithMatches),
            "count" | "counts" => Some(OutputMode::Count),
            _ => None,
        }
    }
}

/// 一条命中行。
#[derive(Debug, PartialEq, Clone)]
pub struct Hit {
    /// 同一文件的全部命中共享一份路径，避免每命中一行复制一次完整路径。
    pub path: Arc<str>,
    /// 1 起的行号。
    pub line: usize,
    /// 命中行正文（超长已按 [`read::MAX_LINE_CHARS`] 裁剪）。
    pub text: String,
    /// 上下文行（命中前）。
    pub before: Vec<String>,
    /// 上下文行（命中后）。
    pub after: Vec<String>,
}

/// 结果载荷，形状由 `mode` 决定。
#[derive(Debug)]
pub enum GrepPayload {
    Content(Vec<Hit>),
    Files(Vec<String>),
    Counts(Vec<(String, usize)>),
}

impl GrepPayload {
    pub fn len(&self) -> usize {
        match self {
            GrepPayload::Content(v) => v.len(),
            GrepPayload::Files(v) => v.len(),
            GrepPayload::Counts(v) => v.len(),
        }
    }
}

/// 一次 grep 的结果。
#[derive(Debug)]
pub struct GrepOutcome {
    pub mode: OutputMode,
    pub head_limit: usize,
    pub context_lines: usize,
    /// Everything 选出的候选文件总数（截断前）。
    pub candidates: usize,
    /// 候选超过 [`MAX_CANDIDATE_FILES`]，只处理了前一部分。
    pub candidates_truncated: bool,
    /// 实际读了内容的文件数（跳过二进制 / 超大 / 命中黑名单 / 读不了的）。
    pub files_scanned: usize,
    /// 实际读了的总字节数。
    pub bytes_scanned: u64,
    /// 有命中的文件数。
    pub files_with_matches: usize,
    /// 因二进制（扩展名硬表或内容嗅探）被跳过的候选文件数。
    ///
    /// 单独回报是必要的：按文档格式过滤（如 `filter: ext:pdf`）时 grep
    /// 一个文件都读不了，不区分原因的话调用方只会看到 0 结果而无从判断
    /// 是「没有匹配」还是「这个格式搜不了」。
    pub binary_skipped: usize,
    /// 被裁短的行数。
    pub clipped_lines: usize,
    /// 还有命中没返回（`head_limit` 或字节预算拦下）。
    pub truncated: bool,
    pub truncation_reason: Option<&'static str>,
    pub files_skipped: usize,
    pub payload: GrepPayload,
}

/// 在已解码的文本里逐行匹配。纯函数，便于单测。
///
/// content 模式下把命中追加进 `out`，并从 `budget`（剩余字节）里扣账 ——
/// 预算在**逐条命中**上扣，所以单个文件也炸不了窗口。返回
/// (本文件命中数, 裁短行数, 是否停下)。
#[cfg(test)]
fn scan_text(
    re: &Regex,
    path: &str,
    text: &str,
    mode: OutputMode,
    head_limit: usize,
    out: &mut Vec<Hit>,
    budget: &mut usize,
) -> (usize, usize, bool) {
    let mut scan = ScanBudget::new(MAX_TOTAL_BYTES, Duration::from_secs(30));
    scan_text_budgeted(re, path, text, mode, head_limit, 0, out, budget, &mut scan)
}

#[allow(clippy::too_many_arguments)]
fn scan_text_budgeted(
    re: &Regex,
    path: &str,
    text: &str,
    mode: OutputMode,
    head_limit: usize,
    context_lines: usize,
    out: &mut Vec<Hit>,
    budget: &mut usize,
    scan: &mut ScanBudget,
) -> (usize, usize, bool) {
    // Fast pre-check: when the pattern has no line-boundary anchors ('^'/'$'),
    // a single whole-text scan skips 0-hit files without splitting into lines.
    if !re.as_str().contains(['^', '$']) && !re.is_match(text) {
        return (0, 0, false);
    }
    let mut file_hits = 0usize;
    let mut clipped = 0usize;
    let shared_path: Arc<str> = Arc::from(path);
    if context_lines == 0 {
        for (idx, line) in text.lines().enumerate() {
            if idx % 256 == 0 && !scan.check() {
                return (file_hits, clipped, true);
            }
            if !re.is_match(line) {
                continue;
            }
            file_hits += 1;
            if mode == OutputMode::FilesWithMatches {
                return (1, 0, false);
            }
            if mode != OutputMode::Content {
                continue;
            }
            let (piece, was_clipped) = read::clip_line(line);
            if was_clipped {
                clipped += 1;
            }
            let cost = piece.len() + path.len() + 8;
            if cost > *budget {
                return (file_hits, clipped, true);
            }
            *budget -= cost;
            out.push(Hit {
                path: shared_path.clone(),
                line: idx + 1,
                text: piece,
                before: Vec::new(),
                after: Vec::new(),
            });
            if out.len() >= head_limit {
                return (file_hits, clipped, true);
            }
        }
        return (file_hits, clipped, false);
    }

    let lines: Vec<&str> = text.lines().collect();
    for (idx, &line) in lines.iter().enumerate() {
        if idx % 256 == 0 && !scan.check() {
            return (file_hits, clipped, true);
        }
        if !re.is_match(line) {
            continue;
        }
        file_hits += 1;
        if mode == OutputMode::FilesWithMatches {
            return (1, 0, false);
        }
        if mode != OutputMode::Content {
            continue;
        }
        let (piece, was_clipped) = read::clip_line(line);
        if was_clipped {
            clipped += 1;
        }

        let mut before = Vec::new();
        let mut after = Vec::new();
        let mut context_cost = 0usize;
        if context_lines > 0 {
            let start = idx.saturating_sub(context_lines);
            for &prev_line in &lines[start..idx] {
                let (clipped_prev, c) = read::clip_line(prev_line);
                if c {
                    clipped += 1;
                }
                context_cost += clipped_prev.len() + 4;
                before.push(clipped_prev);
            }
            let end = (idx + 1 + context_lines).min(lines.len());
            for &next_line in &lines[idx + 1..end] {
                let (clipped_next, c) = read::clip_line(next_line);
                if c {
                    clipped += 1;
                }
                context_cost += clipped_next.len() + 4;
                after.push(clipped_next);
            }
        }

        // 粗算这条命中占的字节：正文 + 路径 + 行号字段的余量 + 上下文。
        let cost = piece.len() + path.len() + 8 + context_cost;
        if cost > *budget {
            return (file_hits, clipped, true);
        }
        *budget -= cost;
        out.push(Hit {
            path: shared_path.clone(),
            line: idx + 1,
            text: piece,
            before,
            after,
        });
        if out.len() >= head_limit {
            return (file_hits, clipped, true);
        }
    }
    (file_hits, clipped, false)
}

/// 预校验正则。
///
/// `pub` 是为了让 MCP 层在触达 Everything 之前先跑一遍，把「正则写错」这种
/// 纯入参问题报成 INVALID_PARAMS —— 与 `read::validate_path` 的处理一致。
/// [`grep`] 内部也会再编译一次（幂等，代价可忽略）。
pub fn validate_regex(pattern: &str) -> Result<(), String> {
    RegexBuilder::new(pattern)
        .build()
        .map(|_| ())
        .map_err(|e| format!("invalid regex in 'pattern': {}", e))
}

/// 执行一次 grep。
///
/// `filter` 是交给 Everything 的候选筛选串（与 `search_in_folder` 的 `pattern`
/// 同一套语法，如 `ext:rs;toml`、`dm:lastweek`、`!\target\`），空串表示不筛 ——
/// **不筛会读很多文件**，两道闸门就是为这种情况准备的。
#[allow(clippy::too_many_arguments)]
pub fn grep(
    folder: &str,
    pattern: &str,
    filter: &str,
    mode: OutputMode,
    head_limit: usize,
    context_lines: usize,
    case_insensitive: bool,
    timeout_ms: u32,
) -> Result<GrepOutcome, String> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
    if pattern.trim().is_empty() {
        return Err("'pattern' must not be empty".into());
    }
    let re = RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .build()
        .map_err(|e| format!("invalid regex in 'pattern': {}", e))?;
    let bytes_re = (!pattern.contains(['^', '$']))
        .then(|| {
            regex::bytes::RegexBuilder::new(pattern)
                .case_insensitive(case_insensitive)
                .build()
                .ok()
        })
        .flatten();

    // 候选：递归子树 + filter，按修改时间倒序 —— 最近改动的文件先出结果，
    // 这与 agent 的直觉一致（刚改过的代码最可能是要找的）。
    let options = SearchOptions {
        sort: SortKey::DateModified,
        descending: true,
        ..SearchOptions::for_scope(SearchScope::Recursive)
    };
    let outcome = search_in_folder(folder, filter, 0, MAX_CANDIDATE_FILES, timeout_ms, options)?;
    let candidates = outcome.total;
    let candidates_truncated = outcome.total > outcome.results.len();
    let entries: Vec<(&str, bool)> = outcome
        .results
        .iter()
        .map(|r| (r.path.as_str(), r.is_folder))
        .collect();
    Ok(scan_candidates_budgeted(
        &re,
        bytes_re.as_ref(),
        candidates,
        candidates_truncated,
        &entries,
        mode,
        head_limit,
        context_lines,
        &mut ScanBudget::until(MAX_TOTAL_BYTES, deadline),
    ))
}

/// 对给定候选集执行逐行匹配 —— grep 的运行时主体，与候选来源无关。
///
/// 生产路径的候选来自 Everything 查询（按修改时间倒序，见 [`grep`]）；
/// 测试路径用临时文件夹具直接喂。`entries` 是 `(完整路径, 是否文件夹)`
/// 对，顺序即处理顺序 —— 结果里「最近改动的文件先出」这一性质也由
/// 调用方保证。
#[cfg(test)]
fn scan_candidates(
    re: &Regex,
    candidates: usize,
    candidates_truncated: bool,
    entries: &[(String, bool)],
    mode: OutputMode,
    head_limit: usize,
) -> GrepOutcome {
    let refs: Vec<(&str, bool)> = entries.iter().map(|(p, f)| (p.as_str(), *f)).collect();
    scan_candidates_budgeted(
        re,
        None,
        candidates,
        candidates_truncated,
        &refs,
        mode,
        head_limit,
        0,
        &mut ScanBudget::new(MAX_TOTAL_BYTES, Duration::from_secs(30)),
    )
}

const PREFETCH_BATCH: usize = 4;

struct PrefetchItem<'a> {
    path: &'a str,
    result: Result<Option<String>, read::ReadError>,
    local_bytes: u64,
    local_stop: Option<&'static str>,
}

fn prefilter_and_decode(
    raw: Vec<u8>,
    re: &Regex,
    bytes_re: Option<&regex::bytes::Regex>,
) -> Option<String> {
    if let Some(bre) = bytes_re {
        let can_prefilter = !raw.starts_with(&[0xFF, 0xFE])
            && !raw.starts_with(&[0xFE, 0xFF])
            && ((re.as_str().is_ascii() && !re.as_str().contains('\\'))
                || core::str::from_utf8(raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&raw))
                    .is_ok());
        if can_prefilter && !bre.is_match(&raw) {
            return None;
        }
    }
    Some(read::decode_bytes_owned(raw).0)
}

#[allow(clippy::too_many_arguments)]
fn scan_candidates_budgeted(
    re: &Regex,
    bytes_re: Option<&regex::bytes::Regex>,
    candidates: usize,
    candidates_truncated: bool,
    entries: &[(&str, bool)],
    mode: OutputMode,
    head_limit: usize,
    context_lines: usize,
    scan: &mut ScanBudget,
) -> GrepOutcome {
    let mut hits: Vec<Hit> = Vec::new();
    let mut per_file: Vec<(&str, usize)> = Vec::new();
    let mut files_scanned = 0usize;
    let mut files_skipped = 0usize;
    let mut binary_skipped = 0usize;
    let mut clipped_lines = 0usize;
    let mut truncated = false;
    let mut truncation_reason = None;
    // 输出预算：与 read_file 同一个常量（128 KiB）。head_limit 是粗筛，
    // 它才是真正防「一次 grep 把上下文炸掉」的闸门。
    let mut budget = read::MAX_WINDOW_BYTES;

    let file_paths: Vec<&str> = entries
        .iter()
        .filter(|(_, is_folder)| !*is_folder)
        .map(|(path, _)| *path)
        .collect();
    let mut idx = 0usize;

    'files: while idx < file_paths.len() {
        // 到量就停：content 模式按命中行数算，其余模式按文件数算。
        let listed = match mode {
            OutputMode::Content => hits.len(),
            _ => per_file.len(),
        };
        if listed >= head_limit {
            truncated = true;
            truncation_reason = Some("head_limit");
            break;
        }
        if !scan.check() || budget == 0 {
            truncation_reason = scan.stop_reason.or(Some("output_budget"));
            truncated = true;
            break;
        }

        let remaining_files = file_paths.len() - idx;
        let can_parallel = remaining_files >= PREFETCH_BATCH
            && head_limit.saturating_sub(listed) > PREFETCH_BATCH
            && scan.remaining_bytes() >= (PREFETCH_BATCH as u64) * (read::MAX_FILE_BYTES + 1);

        let batch_results: Vec<PrefetchItem<'_>> = if can_parallel {
            let batch = &file_paths[idx..idx + PREFETCH_BATCH];
            let deadline = scan.deadline;
            idx += PREFETCH_BATCH;
            std::thread::scope(|s| {
                let handles: Vec<_> = batch
                    .iter()
                    .map(|&path| {
                        s.spawn(move || {
                            let mut local = ScanBudget::until(read::MAX_FILE_BYTES + 1, deadline);
                            let result = read::read_raw(path, &mut local)
                                .map(|raw| prefilter_and_decode(raw, re, bytes_re));
                            PrefetchItem {
                                path,
                                result,
                                local_bytes: local.bytes,
                                local_stop: local.stop_reason,
                            }
                        })
                    })
                    .collect();
                // join 失败（worker panic）映射成该文件的读取错误，
                // 按 files_skipped 跳过 —— 绝不 expect：panic=abort
                // 的 release 构建里一次 panic 就带走宿主进程。
                batch
                    .iter()
                    .zip(handles)
                    .map(|(&path, h)| {
                        h.join().unwrap_or_else(|_| PrefetchItem {
                            path,
                            result: Err(read::ReadError {
                                code: read::ERR_READ_FAILED,
                                message: "grep prefetch worker panicked".into(),
                                path: Some(path.to_string()),
                            }),
                            local_bytes: 0,
                            local_stop: None,
                        })
                    })
                    .collect()
            })
        } else {
            let path = file_paths[idx];
            idx += 1;
            let result =
                read::read_raw(path, scan).map(|raw| prefilter_and_decode(raw, re, bytes_re));
            vec![PrefetchItem {
                path,
                result,
                local_bytes: 0,
                local_stop: None,
            }]
        };

        for (
            batch_pos,
            PrefetchItem {
                path,
                result: res,
                local_bytes,
                local_stop,
            },
        ) in batch_results.into_iter().enumerate()
        {
            if batch_pos > 0 {
                let listed = match mode {
                    OutputMode::Content => hits.len(),
                    _ => per_file.len(),
                };
                if listed >= head_limit {
                    truncated = true;
                    truncation_reason = Some("head_limit");
                    break 'files;
                }
                if !scan.check() || budget == 0 {
                    truncation_reason = scan.stop_reason.or(Some("output_budget"));
                    truncated = true;
                    break 'files;
                }
            }
            if local_bytes > 0 {
                scan.bytes = scan.bytes.saturating_add(local_bytes);
            }
            if matches!(local_stop, Some("deadline" | "cancelled")) {
                scan.stop_reason = local_stop;
                truncation_reason = local_stop;
                truncated = true;
                break 'files;
            }

            // 二进制 / 超大 / 黑名单 / 读不了 —— 跳过这个文件，不中断整次搜索。
            let maybe_text = match res {
                Ok(t) => t,
                Err(error) => {
                    files_skipped += 1;
                    if error.code == read::ERR_BINARY_CONTENT {
                        binary_skipped += 1;
                    }
                    continue;
                }
            };
            files_scanned += 1;
            let Some(text) = maybe_text else {
                continue;
            };

            let (file_hits, clipped, stopped) = scan_text_budgeted(
                re,
                path,
                &text,
                mode,
                head_limit,
                context_lines,
                &mut hits,
                &mut budget,
                scan,
            );
            clipped_lines += clipped;
            if file_hits > 0 {
                // 非 content 模式的载荷是路径，也要计账。
                if mode != OutputMode::Content {
                    if path.len() + 8 > budget {
                        truncation_reason = Some("output_budget");
                        truncated = true;
                        break 'files;
                    }
                    budget -= path.len() + 8;
                }
                per_file.push((path, file_hits));
            }
            if stopped {
                truncation_reason = scan.stop_reason.or(Some(if hits.len() >= head_limit {
                    "head_limit"
                } else {
                    "output_budget"
                }));
                truncated = true;
                break 'files;
            }
            if mode != OutputMode::Content && per_file.len() >= head_limit {
                truncation_reason = Some("head_limit");
                truncated = true;
                break 'files;
            }
        }
    }

    truncated |= candidates_truncated || scan.stop_reason.is_some();
    if scan.stop_reason.is_some() {
        truncation_reason = scan.stop_reason;
    } else if truncated && truncation_reason.is_none() {
        truncation_reason = Some(
            if hits.len() >= head_limit || per_file.len() >= head_limit {
                "head_limit"
            } else if candidates_truncated {
                "candidate_limit"
            } else {
                "output_budget"
            },
        );
    }
    let files_with_matches = per_file.len();
    let payload = match mode {
        OutputMode::Content => GrepPayload::Content(hits),
        OutputMode::FilesWithMatches => {
            GrepPayload::Files(per_file.iter().map(|(p, _)| (*p).to_string()).collect())
        }
        OutputMode::Count => GrepPayload::Counts(
            per_file
                .iter()
                .map(|(p, c)| ((*p).to_string(), *c))
                .collect(),
        ),
    };

    GrepOutcome {
        mode,
        head_limit,
        context_lines,
        candidates,
        candidates_truncated,
        files_scanned,
        bytes_scanned: scan.bytes,
        files_skipped,
        binary_skipped,
        truncation_reason,
        files_with_matches,
        clipped_lines,
        truncated,
        payload,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_binary_files_consume_shared_io_budget() {
        let (root, _) = fixture();
        let path = root.join("unknown.dat");
        std::fs::write(&path, vec![0; 8192]).unwrap();
        let entries = vec![(path.to_string_lossy().into_owned(), false); 4];
        let refs: Vec<(&str, bool)> = entries.iter().map(|(p, f)| (p.as_str(), *f)).collect();
        let mut scan = ScanBudget::new(6000, Duration::from_secs(5));
        let out = scan_candidates_budgeted(
            &re("TODO"),
            None,
            4,
            false,
            &refs,
            OutputMode::Content,
            200,
            0,
            &mut scan,
        );
        assert_eq!(out.bytes_scanned, 6000);
        assert_eq!(out.files_scanned, 0);
        assert!(out.files_skipped >= 2);
        assert!(out.truncated);
        assert_eq!(out.truncation_reason, Some("byte_budget"));
        std::fs::remove_dir_all(root).unwrap();
    }

    fn re(p: &str) -> Regex {
        RegexBuilder::new(p).build().unwrap()
    }

    fn re_i(p: &str) -> Regex {
        RegexBuilder::new(p).case_insensitive(true).build().unwrap()
    }

    /// 一次够用的输出预算。
    fn budget() -> usize {
        read::MAX_WINDOW_BYTES
    }

    #[test]
    fn output_mode_parses_synonyms_and_rejects_junk() {
        assert_eq!(OutputMode::parse(""), Some(OutputMode::Content));
        assert_eq!(OutputMode::parse("content"), Some(OutputMode::Content));
        assert_eq!(OutputMode::parse("LINES"), Some(OutputMode::Content));
        assert_eq!(
            OutputMode::parse("filesWithMatches"),
            Some(OutputMode::FilesWithMatches)
        );
        assert_eq!(
            OutputMode::parse("files_with_matches"),
            Some(OutputMode::FilesWithMatches)
        );
        assert_eq!(
            OutputMode::parse("files"),
            Some(OutputMode::FilesWithMatches)
        );
        assert_eq!(OutputMode::parse("count"), Some(OutputMode::Count));
        assert_eq!(OutputMode::parse("summary"), None);
    }

    #[test]
    fn scan_text_reports_line_numbers_and_all_hits() {
        let text = "alpha\nbeta TARGET\ngamma\ntarget again";
        let mut out = Vec::new();
        let mut b = budget();
        let (hits, clipped, stopped) = scan_text(
            &re_i("target"),
            "D:\\a.txt",
            text,
            OutputMode::Content,
            10,
            &mut out,
            &mut b,
        );
        assert_eq!((hits, clipped, stopped), (2, 0, false));
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].line, 2, "行号是 1 起的");
        assert_eq!(out[0].text, "beta TARGET");
        assert_eq!(out[1].line, 4);
        assert_eq!(out[1].text, "target again");
        assert!(
            Arc::ptr_eq(&out[0].path, &out[1].path),
            "same-file hits share one path allocation"
        );

        // 默认区分大小写：同一条文本用大小写敏感版只命中一行
        let mut sensitive = Vec::new();
        let mut b2 = budget();
        let (hits_s, _, _) = scan_text(
            &re("target"),
            "D:\\a.txt",
            text,
            OutputMode::Content,
            10,
            &mut sensitive,
            &mut b2,
        );
        assert_eq!(hits_s, 1);
        assert_eq!(sensitive[0].line, 4);
    }

    #[test]
    fn scan_text_stops_at_head_limit() {
        let text = (1..=10)
            .map(|i| format!("hit {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut out = Vec::new();
        let mut b = budget();
        let (hits, _, stopped) = scan_text(
            &re("hit"),
            "p",
            &text,
            OutputMode::Content,
            3,
            &mut out,
            &mut b,
        );
        assert!(stopped, "触顶要报出来");
        assert_eq!(out.len(), 3);
        // 触顶时本文件的命中数是「数到触顶为止」，不是全文件的真实命中数 ——
        // 这是有意的：真实总数已经超出调用方要的量了。
        assert_eq!(hits, 3);
    }

    #[test]
    fn scan_text_stops_when_the_output_budget_runs_out() {
        // 每行都命中且都不短：预算耗尽时必须停下，而不是把 head_limit 条全塞进来。
        let text = (1..=50)
            .map(|i| format!("hit {i} {}", "z".repeat(200)))
            .collect::<Vec<_>>()
            .join("\n");
        let mut out = Vec::new();
        let mut b = 1000; // 故意只给 1 KB
        let (_, _, stopped) = scan_text(
            &re("hit"),
            "p",
            &text,
            OutputMode::Content,
            50,
            &mut out,
            &mut b,
        );
        assert!(stopped, "预算耗尽要报出来");
        assert!(out.len() < 50, "不该把 50 条全塞进来（实际 {}）", out.len());
        assert!(out.len() >= 2, "1 KB 至少放得下两条");
    }

    #[test]
    fn scan_text_counts_all_hits_in_non_content_modes() {
        let text = "hit\nnope\nhit\nhit";
        let mut out = Vec::new();
        let mut b = budget();
        let (hits, _, stopped) = scan_text(
            &re("hit"),
            "p",
            text,
            OutputMode::Count,
            2,
            &mut out,
            &mut b,
        );
        // count 模式不产出 Hit，也不受 head_limit 影响（上限按文件数算）
        assert!(out.is_empty());
        assert_eq!((hits, stopped), (3, false));
    }

    #[test]
    fn scan_text_clips_long_matched_lines() {
        let long = format!("prefix {}", "x".repeat(read::MAX_LINE_CHARS + 100));
        let mut out = Vec::new();
        let mut b = budget();
        let (_, clipped, _) = scan_text(
            &re("prefix"),
            "p",
            &long,
            OutputMode::Content,
            10,
            &mut out,
            &mut b,
        );
        assert_eq!(clipped, 1);
        assert_eq!(out[0].text.chars().count(), read::MAX_LINE_CHARS);
    }

    #[test]
    fn scan_text_matches_per_line_so_caret_anchors_the_line() {
        let text = "start here\nhere start";
        let mut out = Vec::new();
        let mut b = budget();
        scan_text(
            &re("^start"),
            "p",
            text,
            OutputMode::Content,
            10,
            &mut out,
            &mut b,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].line, 1, "每行独立匹配，^ 锚的是行首");
    }

    #[test]
    fn grep_rejects_empty_pattern_and_bad_regex() {
        // 这两条在触达 Everything 之前就该失败
        let e = grep("C:\\", "   ", "", OutputMode::Content, 10, 0, false, 1000).unwrap_err();
        assert!(e.contains("must not be empty"), "{e}");
        let e = grep("C:\\", "a(", "", OutputMode::Content, 10, 0, false, 1000).unwrap_err();
        assert!(e.contains("invalid regex"), "{e}");
    }

    #[test]
    fn scan_text_extracts_context_lines() {
        let text = "line 1\nline 2\ntarget line 3\nline 4\nline 5";
        let mut out = Vec::new();
        let mut b = 10000;
        let mut scan = ScanBudget::new(MAX_TOTAL_BYTES, Duration::from_secs(5));
        let (hits, _, _) = scan_text_budgeted(
            &re("target"),
            "test.txt",
            text,
            OutputMode::Content,
            10,
            2,
            &mut out,
            &mut b,
            &mut scan,
        );
        assert_eq!(hits, 1);
        assert_eq!(out.len(), 1);
        let h = &out[0];
        assert_eq!(h.line, 3);
        assert_eq!(h.text, "target line 3");
        assert_eq!(h.before, vec!["line 1", "line 2"]);
        assert_eq!(h.after, vec!["line 4", "line 5"]);
    }

    #[test]
    fn output_budget_is_shared_with_read_file() {
        // 两个工具用同一个常量：改一处两边一起变，避免只调了一个。
        assert_eq!(read::MAX_WINDOW_BYTES, 128 * 1024);
        assert_eq!(
            read::MAX_LINE_CHARS * 4,
            64 * 1024,
            "裁过的行必须放得进预算"
        );
        const { assert!(read::MAX_LINE_CHARS * 4 < read::MAX_WINDOW_BYTES) };
    }

    // ------------------------------------------------------------------
    // fixture 测试：scan_candidates + read_text_for_matching 的运行时路径，
    // 用临时文件夹具直接喂候选（生产路径的候选来自 Everything，CI 上没有）。
    // ------------------------------------------------------------------

    /// 一次够用的夹具树，返回 (夹具根, 候选条目按生产顺序)。
    ///
    /// 覆盖六种候选形态：纯文本命中 / 纯文本不命中 / 二进制（跳过）/
    /// 敏感名（跳过）/ 超大（跳过）/ 文件夹与不存在的路径（跳过）。
    fn fixture() -> (std::path::PathBuf, Vec<(String, bool)>) {
        use std::time::{SystemTime, UNIX_EPOCH};
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("everything_mcp_grep_fix_{unique}"));
        std::fs::create_dir_all(&root).unwrap();

        std::fs::write(
            root.join("hits.txt"),
            "first plain line\nhas TODO here\nno match\nsecond TODO line\n",
        )
        .unwrap();
        std::fs::write(root.join("clean.txt"), "nothing\nto see\n").unwrap();
        // NUL 字节触发内容嗅探 → 二进制跳过。
        std::fs::write(root.join("bin.dat"), [0x68, 0x69, 0x00, 0x0a]).unwrap();
        // 敏感名：正文里有命中也不能带出来。
        std::fs::write(root.join(".env"), "TODO=secret\n").unwrap();
        // 超大：超过 MAX_FILE_BYTES 直接跳过（读都不读）。
        let big = vec![b'a'; read::MAX_FILE_BYTES as usize + 1];
        std::fs::write(root.join("big.txt"), &big).unwrap();

        let p = |name: &str| root.join(name).to_string_lossy().into_owned();
        let entries = vec![
            (p("hits.txt"), false),
            (p("clean.txt"), false),
            (p("bin.dat"), false),
            (p(".env"), false),
            (p("big.txt"), false),
            (p("subdir"), true),
            (p("missing.txt"), false),
        ];
        (root, entries)
    }

    /// 按生产路径同款方式编译正则。
    fn build_re(pattern: &str, case_insensitive: bool) -> Regex {
        RegexBuilder::new(pattern)
            .case_insensitive(case_insensitive)
            .build()
            .unwrap()
    }

    #[test]
    fn scan_candidates_content_mode_reports_hits_with_line_numbers() {
        let (root, entries) = fixture();
        let o = scan_candidates(
            &build_re("TODO", false),
            7,
            false,
            &entries,
            OutputMode::Content,
            200,
        );
        let GrepPayload::Content(hits) = &o.payload else {
            panic!("content 模式应产出 Content 载荷");
        };
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].line, 2);
        assert_eq!(hits[0].text, "has TODO here");
        assert_eq!(hits[1].line, 4);
        assert_eq!(hits[1].text, "second TODO line");
        // 跳过的四类（二进制/敏感/超大/目录）不计入 files_scanned；
        // 不存在的路径同样只是跳过。实际读的只有两个纯文本文件。
        assert_eq!(o.files_scanned, 2);
        assert_eq!(o.files_with_matches, 1);
        assert_eq!(o.candidates, 7);
        assert!(!o.truncated);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 64 MiB 扫描预算按原始字节计账：UTF-16 解码后长度只有原字节一半，
    /// 按文本长度计会把实际 I/O 放行到预算的两倍（2026-10 审计补漏）。
    #[test]
    fn bytes_scanned_counts_raw_bytes_not_decoded_length() {
        let dir = std::env::temp_dir().join(format!("emcp_grep_utf16_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let text = "TODO 中文行\n";
        let mut raw = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            raw.extend_from_slice(&unit.to_le_bytes());
        }
        let path = dir.join("utf16.txt");
        std::fs::write(&path, &raw).unwrap();

        let entries = vec![(path.to_string_lossy().into_owned(), false)];
        let o = scan_candidates(
            &build_re("TODO", false),
            1,
            false,
            &entries,
            OutputMode::Count,
            200,
        );
        assert_eq!(o.files_scanned, 1);
        assert_eq!(
            o.bytes_scanned,
            raw.len() as u64,
            "预算应按原始字节计账（解码文本是 {} 字节）",
            text.len()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_candidates_files_and_count_modes() {
        let (root, entries) = fixture();
        let hits_path = root.join("hits.txt").to_string_lossy().into_owned();

        let o = scan_candidates(
            &build_re("TODO", false),
            7,
            false,
            &entries,
            OutputMode::FilesWithMatches,
            200,
        );
        let GrepPayload::Files(files) = &o.payload else {
            panic!("filesWithMatches 模式应产出 Files 载荷");
        };
        assert_eq!(files, std::slice::from_ref(&hits_path));

        let o = scan_candidates(
            &build_re("TODO", false),
            7,
            false,
            &entries,
            OutputMode::Count,
            200,
        );
        let GrepPayload::Counts(counts) = &o.payload else {
            panic!("count 模式应产出 Counts 载荷");
        };
        assert_eq!(counts, &[(hits_path, 2)]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_candidates_case_insensitive_flag_goes_through_the_regex_builder() {
        let (root, entries) = fixture();
        let o = scan_candidates(
            &build_re("todo", true),
            7,
            false,
            &entries,
            OutputMode::Content,
            200,
        );
        let GrepPayload::Content(hits) = &o.payload else {
            panic!("content 模式应产出 Content 载荷");
        };
        assert_eq!(hits.len(), 2, "大小写不敏感时 TODO 全部命中");
        // 同 pattern 大小写敏感时一个都没有（夹具里只有大写 TODO）。
        let o = scan_candidates(
            &build_re("todo", false),
            7,
            false,
            &entries,
            OutputMode::Content,
            200,
        );
        assert_eq!(o.payload.len(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_candidates_reports_truncation_at_head_limit() {
        let (root, entries) = fixture();
        let o = scan_candidates(
            &build_re("TODO", false),
            7,
            false,
            &entries,
            OutputMode::Content,
            1,
        );
        let GrepPayload::Content(hits) = &o.payload else {
            panic!("content 模式应产出 Content 载荷");
        };
        assert_eq!(hits.len(), 1);
        assert!(o.truncated, "head_limit 触顶要如实上报");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_candidates_skips_sensitive_and_binary_files_even_when_they_match() {
        // 独立夹具：候选里只有「必然命中但必须被跳过」的文件 ——
        // 一个 NUL 字节的二进制，一个敏感名 .env，一个 .git\objects 路径。
        use std::time::{SystemTime, UNIX_EPOCH};
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("everything_mcp_grep_skip_{unique}"));
        std::fs::create_dir_all(root.join(".git\\objects\\ab")).unwrap();
        std::fs::write(root.join("bin.dat"), [0x00, b'T', b'O', b'D', b'O']).unwrap();
        std::fs::write(root.join(".env"), "TODO=1\n").unwrap();
        std::fs::write(root.join(".git\\objects\\ab\\cd"), "TODO blob\n").unwrap();

        let p = |rel: &str| root.join(rel).to_string_lossy().into_owned();
        let entries = vec![
            (p("bin.dat"), false),
            (p(".env"), false),
            (p(".git\\objects\\ab\\cd"), false),
        ];
        let o = scan_candidates(
            &build_re("TODO", false),
            3,
            false,
            &entries,
            OutputMode::Content,
            200,
        );
        assert_eq!(o.files_scanned, 0, "三类候选全部应被跳过");
        assert_eq!(o.payload.len(), 0);
        assert!(!o.truncated, "跳过不算截断");
        // 只有 NUL 字节那个是「二进制」；.env 与 .git/objects 走黑名单，
        // 不该混进 binary_skipped —— 否则用户按格式过滤时读数会失真。
        assert_eq!(o.binary_skipped, 1, "只统计因二进制被跳过的候选");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_candidates_counts_document_extensions_as_binary_skips() {
        // 按文档格式过滤时 grep 一个文件都读不了，binary_skipped 是调用方
        // 唯一能拿到的线索（真实场景：filter:"ext:pdf"）。
        use std::time::{SystemTime, UNIX_EPOCH};
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("everything_mcp_grep_doc_{unique}"));
        std::fs::create_dir_all(&root).unwrap();
        // 纯 ASCII 的 .pdf：内容嗅探看不出二进制，靠扩展名硬表拦。
        std::fs::write(root.join("a.pdf"), "%PDF-1.4 TODO").unwrap();
        std::fs::write(root.join("b.docx"), "TODO").unwrap();
        std::fs::write(root.join("c.txt"), "TODO here\n").unwrap();

        let p = |rel: &str| root.join(rel).to_string_lossy().into_owned();
        let entries = vec![
            (p("a.pdf"), false),
            (p("b.docx"), false),
            (p("c.txt"), false),
        ];
        let o = scan_candidates(
            &build_re("TODO", false),
            3,
            false,
            &entries,
            OutputMode::Content,
            200,
        );
        assert_eq!(o.binary_skipped, 2, "pdf/docx 都算二进制跳过");
        assert_eq!(o.files_scanned, 1, "只有 .txt 真正被读");
        assert_eq!(o.payload.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_candidates_parallel_prefetch_preserves_order_and_limits() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("everything_mcp_grep_par_{unique}"));
        std::fs::create_dir_all(&root).unwrap();

        let mut entries = Vec::new();
        for i in 0..10 {
            let name = format!("f{i:02}.txt");
            let content = if i % 2 == 0 {
                format!("line before\nhit_{i:02}\n")
            } else {
                "no match here\n".to_string()
            };
            let path = root.join(&name);
            std::fs::write(&path, content).unwrap();
            entries.push((path.to_string_lossy().into_owned(), false));
        }

        let o = scan_candidates(
            &build_re("hit_\\d+", false),
            entries.len(),
            false,
            &entries,
            OutputMode::Content,
            10,
        );
        assert_eq!(o.files_scanned, 10);
        let texts: Vec<&str> = match &o.payload {
            GrepPayload::Content(h) => h.iter().map(|hit| hit.text.as_str()).collect(),
            _ => panic!("expected content hits"),
        };
        assert_eq!(
            texts,
            vec!["hit_00", "hit_02", "hit_04", "hit_06", "hit_08"]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn perf_grep_prefilter_and_stream_scan() {
        let root = std::env::temp_dir().join(format!("emcp-perf-grep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let mut payload = String::with_capacity(64 * 1024);
        for i in 0..1000 {
            payload.push_str(&format!(
                "plain log entry number {i} without target keyword\n"
            ));
        }
        let mut entries = Vec::new();
        for i in 0..20 {
            let p = root.join(format!("file_{i:02}.log"));
            if i == 19 {
                let mut last = payload.clone();
                last.push_str("NEEDLE_PERF_HIT_HERE\n");
                std::fs::write(&p, &last).unwrap();
            } else {
                std::fs::write(&p, &payload).unwrap();
            }
            entries.push((p.to_string_lossy().into_owned(), false));
        }

        let t0 = std::time::Instant::now();
        let out = scan_candidates(
            &build_re("NEEDLE_PERF_HIT_HERE", false),
            entries.len(),
            false,
            &entries,
            OutputMode::Content,
            100,
        );
        let elapsed = t0.elapsed();
        assert_eq!(out.files_with_matches, 1);
        assert!(
            elapsed.as_secs_f64() < 2.0,
            "grep scan_candidates took too long: {elapsed:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
