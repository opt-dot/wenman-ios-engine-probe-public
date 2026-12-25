//! 漫画「更新」的定位层：把一份新文件算成「属于哪部作品、第几话」。
//!
//! 设计见 `docs/漫画更新管线.md`。这里只做**纯函数 + 只读查询**，不写库 ——
//! 写库仍然走 `store::import_cbz_unit`（它已经幂等，且槽位由内部 pin 住）。
//!
//! 为什么单独一层：
//! - 导入器只认「你告诉我第几话我就存第几话」，它不做作品匹配；
//! - 而用户手里是「一人之下 第700话.cbz」这种脏名字，需要先解析成
//!   `{ title_hint: 一人之下, chapter_no: 700 }`，再匹配到已有作品。
//!
//! ⚠️ 这一层的产物**只是建议**：`score < 1.0` 的匹配必须由人确认，
//! 绝不允许静默绑定（一次误判会把一话插进错误的作品）。

use serde::{Deserialize, Serialize};

/// 标题归一化：把"脏标题"压成可比较的骨架。
///
/// 规则（顺序重要）：
/// 1. 全角 → 半角（数字/字母/括号），去零宽字符；
/// 2. 去掉所有括号块（`(...)` `[...]` `【...】` `（...）`）—— 作者、汉化组、版本号常在里面；
/// 3. 去掉尾部/中间的章节标记（`第700话` `第38卷` `Ch.12` `vol.3`）；
/// 4. 去掉"漫画/连载/单行本/全集/汉化"这类通用词；
/// 5. 转小写，只保留字母/数字/汉字（空白与标点全部丢弃）。
///
/// 例：`(C107) [汉化] 一人之下 第700话 [DL版]` → `一人之下`
pub fn normalize_title(raw: &str) -> String {
    let mut text = String::with_capacity(raw.len());
    for ch in raw.chars() {
        // 全角 ASCII → 半角
        let code = ch as u32;
        let ch = if (0xFF01..=0xFF5E).contains(&code) {
            char::from_u32(code - 0xFEE0).unwrap_or(ch)
        } else if ch == '\u{3000}' {
            ' '
        } else {
            ch
        };
        text.push(ch);
    }

    // ② 括号处理有**两种**解读，最后取更靠谱的那个：
    //    A：整块删掉（作者/汉化组/版本号通常在括号里）
    //    B：只删括号字符、保留内容（标题本身也可能被括号包着，例如 `【全职猎人】第38卷`）
    //    先算 A，如果 A 归一化后短到没意义（< 2 字）就退回 B。
    let without_blocks = drop_bracket_blocks(&text);
    let without_brackets = drop_bracket_chars(&text);

    let candidate_a = finish_normalize(&without_blocks);
    if candidate_a.chars().count() >= 2 {
        return candidate_a;
    }
    let candidate_b = finish_normalize(&without_brackets);
    if candidate_b.chars().count() > candidate_a.chars().count() {
        candidate_b
    } else {
        candidate_a
    }
}

/// 去掉整个括号块（含内容）。
fn drop_bracket_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut depth = 0usize;
    for ch in text.chars() {
        match ch {
            '(' | '[' | '{' | '【' | '（' | '［' | '｛' => depth += 1,
            ')' | ']' | '}' | '】' | '）' | '］' | '｝' => {
                depth = depth.saturating_sub(1);
            }
            _ if depth > 0 => {}
            _ => out.push(ch),
        }
    }
    out
}

/// 只去掉括号字符本身，保留里面的内容。
fn drop_bracket_chars(text: &str) -> String {
    text.chars()
        .filter(|ch| !matches!(ch, '(' | ')' | '[' | ']' | '{' | '}' | '【' | '】' | '（' | '）' | '［' | '］' | '｛' | '｝'))
        .collect()
}

/// 去章节标记 → 去通用词 → 小写 + 只留字母/数字/汉字。
fn finish_normalize(text: &str) -> String {
    let mut cleaned = strip_numbered_markers(text);

    for word in [
        "漫画", "連載", "连载", "单行本", "單行本", "全集", "汉化", "漢化", "中文", "生肉",
        "高清", "完结", "完結", "最新", "合集",
    ] {
        cleaned = cleaned.replace(word, " ");
    }

    let mut out = String::with_capacity(cleaned.len());
    for ch in cleaned.chars() {
        if ch.is_alphanumeric() || is_cjk(ch) {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        }
    }
    out
}

fn is_cjk(ch: char) -> bool {
    matches!(ch as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF)
}

/// 去掉 `第N话` `第N卷` `Ch.12` `vol.3` `#12` 这类标记（数字可能是小数）。
fn strip_numbered_markers(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0usize;
    while index < chars.len() {
        // 尝试在当前位置匹配一个"前缀 + 数字 + 后缀"的标记
        if let Some(consumed) = marker_len(&chars[index..]) {
            index += consumed;
            out.push(' ');
            continue;
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

/// 若 `rest` 以章节标记开头，返回该标记的长度（字符数）。
fn marker_len(rest: &[char]) -> Option<usize> {
    let lower: String = rest.iter().take(6).collect::<String>().to_lowercase();
    // 前缀
    let prefixes: [&str; 8] = ["第", "ch.", "ch", "chapter", "vol.", "vol", "ep.", "#"];
    for prefix in prefixes {
        if !lower.starts_with(prefix) {
            continue;
        }
        // `第` 必须带话/卷/章等后缀；否则「第5人格」这类标题会被误截成「人格」。
        let requires_suffix = prefix == "第";
        let mut cursor = prefix.chars().count();
        // 前缀后面允许一个空格
        if rest.get(cursor).map(|ch| ch.is_whitespace()).unwrap_or(false) {
            cursor += 1;
        }
        // 数字（含小数）
        let start_digits = cursor;
        while rest
            .get(cursor)
            .map(|ch| ch.is_ascii_digit() || *ch == '.')
            .unwrap_or(false)
        {
            cursor += 1;
        }
        if cursor == start_digits {
            continue;
        }
        // 数字和后缀之间允许空格（`第 38 卷` —— 下载站很常见）
        let after_digits = cursor;
        while rest
            .get(cursor)
            .map(|ch| ch.is_whitespace())
            .unwrap_or(false)
        {
            cursor += 1;
        }
        // 后缀（只有"第"需要）
        let suffixes: [&str; 7] = ["话", "話", "卷", "章", "集", "回", ""];
        for suffix in suffixes {
            if suffix.is_empty() {
                if !requires_suffix {
                    return Some(after_digits);
                }
                continue;
            }
            let suffix_chars: Vec<char> = suffix.chars().collect();
            if rest.len() >= cursor + suffix_chars.len()
                && rest[cursor..cursor + suffix_chars.len()] == suffix_chars[..]
            {
                return Some(cursor + suffix_chars.len());
            }
        }
    }
    None
}

/// 从文件名/目录名里解析出的"更新意图"。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MangaHint {
    /// 去掉章节标记后的标题骨架（用于 `locate_work`；不是最终作品名）。
    pub title_hint: String,
    /// 话号；解析不到就是 None（落末尾，且必须让用户确认）。
    pub chapter_no: Option<f64>,
    /// 卷号（`第N卷` / `vol.N`）；与话号互斥优先识别话号。
    pub volume_no: Option<f64>,
    /// 原始输入，便于界面回显。
    pub raw: String,
}

/// 从文件名/目录名解析「标题 + 话号」。
///
/// 话号识别优先级：`第N话` / `第N話` / `第N章` / `Ch.N` / `Chapter N` / 末尾纯数字。
/// 标题 = 去掉话号标记后的归一化骨架（**保留原样字符**给界面看，见 `title_hint` 注释）。
pub fn parse_hint(name: &str) -> MangaHint {
    let (chapter_no, volume_no, without_marker) = extract_chapter(name);
    MangaHint {
        title_hint: without_marker.trim().to_string(),
        chapter_no,
        volume_no,
        raw: name.to_string(),
    }
}

fn extract_chapter(name: &str) -> (Option<f64>, Option<f64>, String) {
    // 优先级从高到低：带"第…话/章"的 > Ch.N > 末尾数字。
    // ⚠️ 必须**从后缀往前**找数字：`全职猎人 第38卷 第391章` 这种双标记很常见，
    // 从左边第一个"第"往后找会取到 38卷 第391 这种垃圾。
    for suffix in ["话", "話", "章", "回", "集"] {
        if let Some((value, start, end)) = find_marker_span(name, "第", suffix) {
            let mut cleaned = String::with_capacity(name.len());
            cleaned.push_str(&name[..start]);
            cleaned.push(' ');
            cleaned.push_str(&name[end..]);
            return (Some(value), None, cleaned);
        }
    }
    if let Some((value, cleaned)) = find_chapter_prefix(name) {
        return (Some(value), None, cleaned);
    }
    // 没有任何话号标记时再识别卷号（`第38卷` / `vol.38`），避免把卷当话。
    if let Some((value, start, end)) = find_marker_span(name, "第", "卷") {
        let mut cleaned = String::with_capacity(name.len());
        cleaned.push_str(&name[..start]);
        cleaned.push(' ');
        cleaned.push_str(&name[end..]);
        return (None, Some(value), cleaned);
    }
    if let Some((value, cleaned)) = find_volume_prefix(name) {
        return (None, Some(value), cleaned);
    }
    // 兜底：末尾是纯数字（`... 700.cbz`）
    if let Some((value, cleaned)) = trailing_number(name) {
        return (Some(value), None, cleaned);
    }
    (None, None, name.to_string())
}

/// 找 `prefix 数字 suffix` 的**最后一个**匹配，返回 `(数值, 起始字节, 结束字节)`。
fn find_marker_span(text: &str, prefix: &str, suffix: &str) -> Option<(f64, usize, usize)> {
    let mut search_end = text.len();
    while let Some(suffix_at) = text[..search_end].rfind(suffix) {
        let head = text[..suffix_at].trim_end();
        // 从 head 末尾往前取数字串（含小数）
        let digits_start = head
            .char_indices()
            .rev()
            .take_while(|(_, ch)| ch.is_ascii_digit() || *ch == '.')
            .last()
            .map(|(index, _)| index);
        if let Some(start) = digits_start {
            let digits = &head[start..];
            let before = head[..start].trim_end();
            if before.ends_with(prefix) {
                // 标记起点 = 前缀"第"的字节偏移；结束 = 后缀之后。
                // ⚠️ 别写成 head.len() - before.len() —— 那是前缀**长度**（3），
                // 会把标题截成只剩第一个字（踩过）。
                let mark_start = before.len() - prefix.len();
                let mark_end = suffix_at + suffix.len();
                if let Ok(value) = digits.parse::<f64>() {
                    return Some((value, mark_start, mark_end));
                }
            }
        }
        search_end = suffix_at;
    }
    None
}

/// `Ch.12` / `Chapter 12` / `vol.3` 形式。
fn find_chapter_prefix(text: &str) -> Option<(f64, String)> {
    let lower = text.to_lowercase();
    for prefix in ["chapter", "ch.", "ch "] {
        if let Some(index) = lower.find(prefix) {
            let rest = &text[index + prefix.len()..];
            let trimmed = rest.trim_start();
            let leading_ws = rest.len() - trimmed.len();
            let digits: String = trimmed
                .chars()
                .take_while(|ch| ch.is_ascii_digit() || *ch == '.')
                .collect();
            if let Ok(value) = digits.parse::<f64>() {
                let mut out = String::with_capacity(text.len());
                out.push_str(&text[..index]);
                out.push(' ');
                out.push_str(&rest[leading_ws + digits.len()..]);
                return Some((value, out));
            }
        }
    }
    None
}

/// `vol.3` / `vol 3` 形式：只作为卷号，不能当话号。
fn find_volume_prefix(text: &str) -> Option<(f64, String)> {
    let lower = text.to_lowercase();
    for prefix in ["vol.", "vol "] {
        if let Some(index) = lower.find(prefix) {
            let rest = &text[index + prefix.len()..];
            let trimmed = rest.trim_start();
            let leading_ws = rest.len() - trimmed.len();
            let digits: String = trimmed
                .chars()
                .take_while(|ch| ch.is_ascii_digit() || *ch == '.')
                .collect();
            if let Ok(value) = digits.parse::<f64>() {
                let mut out = String::with_capacity(text.len());
                out.push_str(&text[..index]);
                out.push(' ');
                out.push_str(&rest[leading_ws + digits.len()..]);
                return Some((value, out));
            }
        }
    }
    None
}

/// 末尾纯数字：`一人之下 700`。
fn trailing_number(text: &str) -> Option<(f64, String)> {
    let trimmed = text.trim_end();
    let digits_start = trimmed
        .char_indices()
        .rev()
        .take_while(|(_, ch)| ch.is_ascii_digit() || *ch == '.')
        .last()
        .map(|(index, _)| index)?;
    let digits = &trimmed[digits_start..];
    if digits.is_empty() {
        return None;
    }
    let value = digits.parse::<f64>().ok()?;
    Some((value, trimmed[..digits_start].to_string()))
}

/// 一个候选作品。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkCandidate {
    pub work_id: i64,
    pub title: String,
    /// 1.0 = 归一化后完全相等（可自动选中）；< 1.0 必须人确认。
    pub score: f64,
    /// 给人看的原因：`exact` / `contains`。
    pub reason: String,
}

/// 在库里找"这部作品"的候选。
///
/// 只读；不写库、不建作品。排序：完全相等 > 互相包含（短名 ≥ 3 字），分高在前。
pub fn locate_work(
    conn: &rusqlite::Connection,
    title_hint: &str,
) -> rusqlite::Result<Vec<WorkCandidate>> {
    let needle = normalize_title(title_hint);
    if needle.is_empty() {
        return Ok(Vec::new());
    }
    let mut statement = conn.prepare(
        "SELECT id, title FROM works
          WHERE work_type = 'manga' AND deleted_at IS NULL
          ORDER BY id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut candidates: Vec<WorkCandidate> = Vec::new();
    for row in rows {
        let (work_id, title) = row?;
        let normalized = normalize_title(&title);
        if normalized.is_empty() {
            continue;
        }
        if normalized == needle {
            candidates.push(WorkCandidate {
                work_id,
                title,
                score: 1.0,
                reason: "exact".to_string(),
            });
        } else if needle.chars().count() >= 3
            && (normalized.contains(&needle) || needle.contains(&normalized))
        {
            candidates.push(WorkCandidate {
                work_id,
                title,
                score: 0.6,
                reason: "contains".to_string(),
            });
        }
    }
    candidates.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.work_id.cmp(&b.work_id))
    });
    Ok(candidates)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_strips_brackets_markers_and_noise() {
        assert_eq!(normalize_title("一人之下 第700话"), "一人之下");
        assert_eq!(normalize_title("(C107) [汉化组] 一人之下 第700话 [DL版]"), "一人之下");
        assert_eq!(normalize_title("【全职猎人】第 38 卷"), "全职猎人");
        // `×` 不是字母/数字/汉字，两侧都会被过滤掉 —— 只要"查询串"和"库里的标题"
        // 用同一套规则，匹配就成立。
        assert_eq!(normalize_title("ＨＵＮＴＥＲ×ＨＵＮＴＥＲ Ch.391"), "hunterhunter");
        assert_eq!(normalize_title("一人之下 漫画 连载 第700話"), "一人之下");
    }

    #[test]
    fn normalize_keeps_pure_titles_intact() {
        assert_eq!(normalize_title("一人之下"), "一人之下");
        assert_eq!(normalize_title("全职猎人"), "全职猎人");
        assert_eq!(normalize_title("One Piece"), "onepiece");
    }

    #[test]
    fn marker_matcher_handles_variants() {
        assert_eq!(strip_numbered_markers("一人之下 第700话").trim(), "一人之下");
        assert_eq!(strip_numbered_markers("进击的巨人 vol.34").trim(), "进击的巨人");
        assert_eq!(strip_numbered_markers("某个作品 Ch.12").trim(), "某个作品");
        // 不带编号后缀的标题不能被误伤（P04-1：以前被截成「人格」）
        assert_eq!(strip_numbered_markers("第5人格").trim(), "第5人格");
        assert_eq!(normalize_title("第5人格"), "第5人格");
    }

    fn db_with_titles(titles: &[&str]) -> (tempfile::TempDir, rusqlite::Connection) {
        let dir = tempfile::tempdir().expect("tmp");
        let conn = crate::store::open_db(&dir.path().join("wenman.db")).expect("db");
        for title in titles {
            crate::store::get_or_create_work(&conn, "manga", title).expect("work");
        }
        (dir, conn)
    }

    #[test]
    fn locate_prefers_exact_match() {
        let (_dir, conn) = db_with_titles(&["一人之下", "全职猎人", "一人之下 番外集"]);
        let found = locate_work(&conn, "一人之下 第700话").expect("locate");
        assert_eq!(found.first().map(|c| c.title.as_str()), Some("一人之下"));
        assert_eq!(found.first().map(|c| c.score), Some(1.0));
    }

    #[test]
    fn locate_returns_contains_candidates_but_never_auto_selects() {
        let (_dir, conn) = db_with_titles(&["全职猎人 重制版"]);
        let found = locate_work(&conn, "全职猎人 第400话").expect("locate");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].reason, "contains");
        assert!(found[0].score < 1.0, "包含匹配不能自动选中");
    }

    #[test]
    fn locate_finds_nothing_for_unrelated_title() {
        let (_dir, conn) = db_with_titles(&["一人之下"]);
        assert!(locate_work(&conn, "海贼王 第1100话").expect("locate").is_empty());
    }
}

#[cfg(test)]
mod hint_tests {
    use super::*;

    #[test]
    fn parses_common_chapter_shapes() {
        let cases: [(&str, f64); 6] = [
            ("一人之下 第700话", 700.0),
            ("一人之下 第700話", 700.0),
            ("全职猎人 第38卷 第391章", 391.0),
            ("One Piece Ch.1100", 1100.0),
            ("一人之下 12.5", 12.5),
            ("进击的巨人 第 34 话", 34.0),
        ];
        for (name, expected) in cases {
            let hint = parse_hint(name);
            assert_eq!(hint.chapter_no, Some(expected), "解析 {name} 失败：{hint:?}");
            assert!(!hint.title_hint.contains("话"), "标题里不该留下话号：{hint:?}");
        }
    }

    #[test]
    fn no_chapter_means_none_and_keeps_title() {
        let hint = parse_hint("一人之下 番外集");
        assert_eq!(hint.chapter_no, None);
        assert_eq!(normalize_title(&hint.title_hint), "一人之下番外集");
    }

    /// P04-1 / MUPD-11：`Ch. 12` 不能残留数字 `2`；`vol.N`/`第N卷` 不能被当成话号。
    #[test]
    fn chapter_and_volume_prefixes_are_not_confused() {
        let hint = parse_hint("One Piece Ch. 12");
        assert_eq!(hint.chapter_no, Some(12.0));
        assert_eq!(normalize_title(&hint.title_hint), "onepiece");
        assert!(!hint.title_hint.contains('2'), "不能残留话号数字：{hint:?}");
        let hint = parse_hint("全职猎人 vol.38");
        assert_eq!(hint.chapter_no, None, "vol.N 是卷号，不是话号");
        assert_eq!(hint.volume_no, Some(38.0));
        assert_eq!(normalize_title(&hint.title_hint), "全职猎人");
        let hint = parse_hint("一人之下 第38卷");
        assert_eq!(hint.chapter_no, None);
        assert_eq!(hint.volume_no, Some(38.0));
        assert_eq!(normalize_title(&hint.title_hint), "一人之下");
        let hint = parse_hint("第5人格");
        assert_eq!(hint.chapter_no, None);
        assert_eq!(hint.volume_no, None);
        assert_eq!(hint.title_hint, "第5人格");
    }

    #[test]
    fn hint_feeds_locate() {
        let dir = tempfile::tempdir().expect("tmp");
        let conn = crate::store::open_db(&dir.path().join("wenman.db")).expect("db");
        crate::store::get_or_create_work(&conn, "manga", "一人之下").expect("work");
        let hint = parse_hint("一人之下 第700话");

        let found = locate_work(&conn, &hint.title_hint).expect("locate");
        assert_eq!(found[0].score, 1.0, "解析出的标题必须能精确命中：{found:?}");
        assert_eq!(hint.chapter_no, Some(700.0));
    }
}

/// 作品现有的一话（预览用）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExistingChapter {
    pub asset_id: i64,
    pub chapter_no: f64,
    pub chapter_title: Option<String>,
    pub page_count: i64,
    pub content_hash: Option<String>,
}

/// 列出作品现有的"话"（按话号升序）。只有带 chapter_no 的资产算。
pub fn existing_chapters(
    conn: &rusqlite::Connection,
    work_id: i64,
) -> rusqlite::Result<Vec<ExistingChapter>> {
    let mut statement = conn.prepare(
        "SELECT id, chapter_no, chapter_title, page_count, content_hash
           FROM assets
          WHERE work_id = ?1 AND deleted_at IS NULL AND status != 'superseded'
            AND chapter_no IS NOT NULL
          ORDER BY chapter_no ASC, id ASC",
    )?;
    let rows = statement.query_map([work_id], |row| {
        Ok(ExistingChapter {
            asset_id: row.get(0)?,
            chapter_no: row.get(1)?,
            chapter_title: row.get(2)?,
            page_count: row.get(3)?,
            content_hash: row.get(4)?,
        })
    })?;
    rows.collect()
}

/// 一次"更新"相对现有目录的判定结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum UpdateAction {
    /// 新话：插到 `after` 之后（None = 作品里的第一话）
    Insert { chapter_no: f64, after: Option<f64> },
    /// 同话同内容 → 跳过
    Skip { chapter_no: f64 },
    /// 同话不同内容 → **必须人决策**（I4）
    Conflict {
        chapter_no: f64,
        existing_pages: i64,
        new_pages: i64,
    },
    /// 没有话号 → 只能追加到末尾，且要用户确认
    AppendUnnumbered { after: Option<f64> },
}

/// 算这次导入会落到哪（**纯判断，不写库**）。
pub fn plan_action(
    chapters: &[ExistingChapter],
    chapter_no: Option<f64>,
    new_pages: i64,
    new_hash: Option<&str>,
) -> UpdateAction {
    let last = chapters.last().map(|chapter| chapter.chapter_no);
    let Some(chapter_no) = chapter_no else {
        return UpdateAction::AppendUnnumbered { after: last };
    };
    let after = chapters
        .iter()
        .filter(|chapter| chapter.chapter_no < chapter_no - 0.0005)
        .map(|chapter| chapter.chapter_no)
        .last();
    match chapters
        .iter()
        .find(|chapter| (chapter.chapter_no - chapter_no).abs() < 0.0005)
    {
        None => UpdateAction::Insert { chapter_no, after },
        Some(existing) => {
            let same = match (existing.content_hash.as_deref(), new_hash) {
                (Some(old), Some(new)) => old.eq_ignore_ascii_case(new),
                _ => existing.page_count == new_pages,
            };
            if same {
                UpdateAction::Skip { chapter_no }
            } else {
                UpdateAction::Conflict {
                    chapter_no,
                    existing_pages: existing.page_count,
                    new_pages,
                }
            }
        }
    }
}

#[cfg(test)]
mod plan_tests {
    use super::*;

    fn chapter(no: f64, pages: i64, hash: Option<&str>) -> ExistingChapter {
        ExistingChapter {
            asset_id: no as i64,
            chapter_no: no,
            chapter_title: None,
            page_count: pages,
            content_hash: hash.map(str::to_string),
        }
    }

    #[test]
    fn insert_lands_between_neighbours() {
        let chapters = vec![chapter(699.0, 20, None), chapter(701.0, 20, None)];
        assert_eq!(
            plan_action(&chapters, Some(700.0), 22, None),
            UpdateAction::Insert { chapter_no: 700.0, after: Some(699.0) }
        );
        // 比所有话都小 → 插到最前
        assert_eq!(
            plan_action(&chapters, Some(1.0), 22, None),
            UpdateAction::Insert { chapter_no: 1.0, after: None }
        );
    }

    #[test]
    fn identical_content_is_skipped() {
        let chapters = vec![chapter(700.0, 22, Some("abc"))];
        assert_eq!(
            plan_action(&chapters, Some(700.0), 22, Some("abc")),
            UpdateAction::Skip { chapter_no: 700.0 }
        );
    }

    #[test]
    fn different_content_is_a_conflict_not_an_overwrite() {
        let chapters = vec![chapter(700.0, 20, Some("abc"))];
        match plan_action(&chapters, Some(700.0), 25, Some("def")) {
            UpdateAction::Conflict { chapter_no, existing_pages, new_pages } => {
                assert_eq!((chapter_no, existing_pages, new_pages), (700.0, 20, 25));
            }
            other => panic!("必须是冲突：{other:?}"),
        }
    }

    #[test]
    fn missing_chapter_no_appends_to_the_end() {
        let chapters = vec![chapter(700.0, 20, None)];
        assert_eq!(
            plan_action(&chapters, None, 10, None),
            UpdateAction::AppendUnnumbered { after: Some(700.0) }
        );
    }
}
