use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// 在线章节 → 卷映射。`volume_no = None` 表示在线数据里还没归卷。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChapterMapping {
    pub volume_no: Option<i64>,
    pub chapter_no: f64,
    pub title: Option<String>,
    pub provider: String,
    pub provider_id: Option<String>,
}

static CHAPTER_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?i)第\s*(\d+(?:\.\d+)?)\s*[话話章回]",
        r"(?i)\bch(?:apter)?[._ -]*(\d+(?:\.\d+)?)\b",
        r"(?i)\bc[._ -]*(\d{1,4}(?:\.\d+)?)\b",
        r"(?i)\bep(?:isode)?[._ -]*(\d+(?:\.\d+)?)\b",
    ]
    .iter()
    .filter_map(|pattern| Regex::new(pattern).ok())
    .collect()
});

static VOLUME_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?i)第\s*(\d+)\s*[卷册部巻]",
        r"(?i)\bvol[._ -]*(\d+)\b",
        r"(?i)\bv[._ -]*(\d{1,4})\b",
    ]
    .iter()
    .filter_map(|pattern| Regex::new(pattern).ok())
    .collect()
});

static CHAPTER_TITLE_MARKER: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)第\s*\d+(?:\.\d+)?\s*[话話章回]").ok()
});

static PAGE_COUNT_PATTERN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"[（(]\s*\d+\s*[pP页頁]\s*[)）]").ok());

static PAGE_SUFFIX_PATTERN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"[_\- ]*\d{1,4}\s*$").ok());

static CHAPTER_MARKER_STRIP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[\s:：\-–—~・]*第\s*\d+(?:\.\d+)?\s*[话話章回]")
        .expect("chapter marker strip regex")
});

static CHAPTER_MARKER_STRIP_EN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[\s:：\-–—~・]*\b(?:ch(?:apter)?|ep(?:isode)?)[._ -]*\d+(?:\.\d+)?\b")
        .expect("chapter marker strip en regex")
});

static VOLUME_MARKER_STRIP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[\s:：\-–—~・]*(?:第\s*\d+\s*[卷册部巻冊]|vol[._ -]*\d+|v[._ -]*\d{1,4})")
        .expect("volume marker strip regex")
});

/// 去掉文件名/标题里的「第N话/第N話/第N章/第N回 / ch.N / ep.N」等话标记。
pub fn strip_chapter_marker(text: &str) -> String {
    let stripped = CHAPTER_MARKER_STRIP.replace_all(text, "");
    CHAPTER_MARKER_STRIP_EN.replace_all(&stripped, "").trim().to_string()
}

/// 去掉文件名/标题里的「第N卷/第N册/第N部 / Vol.N / vN」等卷标记。
pub fn strip_volume_marker(text: &str) -> String {
    VOLUME_MARKER_STRIP.replace_all(text, "").trim().to_string()
}

/// 从文件名/标题里提取系列名：先剥话号，再剥卷号。
pub fn series_title(text: &str) -> String {
    let stripped = strip_volume_marker(&strip_chapter_marker(text));
    stripped
        .trim_matches(|ch: char| {
            ch.is_whitespace()
                || matches!(ch, '-' | '_' | '—' | '–' | '~' | '・' | ':' | '：')
        })
        .trim()
        .to_string()
}

/// 剥掉**裸露的尾部序号**（`人形之國…_01` → `人形之國…`）。
///
/// # 为什么需要（2026-10-16 用户报障）
///
/// 用户导入《人形之國·APOSIMZ-全彩版》9 卷，**被拆成了 9 部作品**：
///
/// ```text
///   work 209  人形之國·APOSIMZ-全彩版_01
///   work 210  人形之國·APOSIMZ-全彩版_02
///   …
///   work 217  人形之國·APOSIMZ-全彩版_09
/// ```
///
/// 根因：`series_title` 的三个剥除正则**全都要求显式标记**
/// （`第N话` / `ch.N` / `vol.N`），而 `_01` 这种裸露尾号不在其中，
/// 于是 9 个文件名算出 9 个不同的作品名 → 归不成一组。
///
/// # 判据：**分隔符 + 数字组**，或**带前导零的数字组**
///
/// 只认这两种，因为要区分"序号"和"标题里本来就有数字"：
///
/// | 输入 | 尾号 | 判定 | 理由 |
/// |---|---|---|---|
/// | `人形之國…_01` | `_01` | 剥 ✅ | 分隔符 + 前导零 |
/// | `人形之國…-09` | `-09` | 剥 ✅ | 同上 |
/// | `メイド教育。 9` | ` 9` | 剥 ✅ | 分隔符（空格） |
/// | `…みたら2` | `2` | **不剥** ❌ | 数字**紧贴**前面的字，是标题的一部分 |
/// | `Yamada_001` | `_001` | 剥 ✅ | 分隔符 + 前导零 |
/// | `第37卷` | — | 不剥 | 交给 `strip_volume_marker`（显式标记优先） |
///
/// ⚠️ **只用于"从文件名推作品名"**，不要拿它当通用清洗：
/// `…みたら2` 不剥是**故意的** —— 参见 `is_numbered_container_folder` 与
/// `parent_series_title` 里关于"裸露尾号算不算卷号"的取舍。
pub fn strip_bare_trailing_number(text: &str) -> String {
    let trimmed = text.trim_end();

    // 从尾部往前找数字组
    let digit_start = trimmed
        .char_indices()
        .rev()
        .take_while(|(_, ch)| ch.is_ascii_digit())
        .last()
        .map(|(index, _)| index);

    let Some(digit_start) = digit_start else {
        return trimmed.to_string();
    };
    // 整串都是数字 → 没有"标题"可留，别把它剥空
    if digit_start == 0 {
        return trimmed.to_string();
    }

    let digits = &trimmed[digit_start..];
    // ⚠️ 判"分隔符"要看**紧挨着数字**的那个字符，所以不能先 trim_end ——
    // メイド教育。 9 的 9 前面是个空格，trim 掉就判不出来了。
    let raw_before = &trimmed[..digit_start];
    let before = raw_before.trim_end();

    // 判据①：前面是分隔符
    let separated = raw_before
        .chars()
        .last()
        .map(|ch| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '-' | '_' | '—' | '–' | '~' | '・' | '.' | ':' | '：' | '－' | '＿'
                )
        })
        .unwrap_or(false);

    // 判据②：带前导零（`_007`）—— 即使在中文后面也明显是序号
    let zero_padded = digits.len() > 1 && digits.starts_with('0');

    if !separated && !zero_padded {
        return trimmed.to_string();
    }

    let result = before
        .trim_matches(|ch: char| {
            ch.is_whitespace()
                || matches!(ch, '-' | '_' | '—' | '–' | '~' | '・' | '.' | ':' | '：' | '－' | '＿')
        })
        .trim();
    // 剥完什么都不剩（`_01`）→ 原样返回，别把标题清空
    if result.is_empty() {
        return trimmed.to_string();
    }
    result.to_string()
}

/// 从文件名/文件夹名里识别话号，支持：
/// `第391话`、`第391話`、`第391章`、`第391回`、`ch.391`、`chapter 391`、`c391`、`ep391`。
pub fn detect_chapter_number(text: &str) -> Option<f64> {
    for regex in CHAPTER_PATTERNS.iter() {
        if let Some(captures) = regex.captures(text) {
            if let Some(value) = captures.get(1) {
                if let Ok(number) = value.as_str().parse::<f64>() {
                    return Some(number);
                }
            }
        }
    }
    None
}

/// 从文件名/文件夹名里识别卷号，支持：
/// `第37卷`、`第37巻`、`第37册`、`第37部`、`Vol.37`、`v37`。
pub fn detect_volume_number(text: &str) -> Option<i64> {
    for regex in VOLUME_PATTERNS.iter() {
        if let Some(captures) = regex.captures(text) {
            if let Some(value) = captures.get(1) {
                if let Ok(number) = value.as_str().parse::<i64>() {
                    return Some(number);
                }
            }
        }
    }
    None
}

/// 提取话标题，例如 `第391話 沖突2 （20P）_001.jpg` → `沖突2`。
pub fn detect_chapter_title(text: &str) -> Option<String> {
    let marker = CHAPTER_TITLE_MARKER.as_ref()?;
    let captures = marker.captures(text)?;
    let marker_match = captures.get(0)?;
    let mut rest = text[marker_match.end()..].to_string();

    // 去掉扩展名。
    if let Some(index) = rest.rfind('.') {
        if rest[index..].len() <= 5 {
            rest.truncate(index);
        }
    }
    // 去掉常见的页数、序号后缀。
    if let Some(regex) = PAGE_COUNT_PATTERN.as_ref() {
        rest = regex.replace_all(&rest, "").to_string();
    }
    if let Some(regex) = PAGE_SUFFIX_PATTERN.as_ref() {
        rest = regex.replace_all(&rest, "").to_string();
    }
    let title = rest
        .trim()
        .trim_matches(|ch: char| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '（' | '(' | '）' | ')' | '[' | ']' | '【' | '】' | '-' | '_'
                )
        })
        .trim()
        .to_string();
    if title.is_empty() {
        None
    } else {
        Some(title)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_chapter_and_volume_numbers() {
        assert_eq!(
            detect_chapter_number("第391話 沖突2 （20P）_001.jpg"),
            Some(391.0)
        );
        assert_eq!(detect_chapter_number("chapter_12.5.jpg"), Some(12.5));
        assert_eq!(detect_chapter_number("ch 7.png"), Some(7.0));
        assert_eq!(detect_chapter_number("001.jpg"), None);

        assert_eq!(detect_volume_number("全职猎人/第37卷/001.jpg"), Some(37));
        assert_eq!(detect_volume_number("One Piece Vol. 12.zip"), Some(12));
        assert_eq!(detect_volume_number("v03/001.jpg"), Some(3));
        assert_eq!(detect_volume_number("第391話 沖突2.jpg"), None);
    }

    #[test]
    fn strips_series_markers() {
        assert_eq!(series_title("没落贵族瑠璃川椿第1话"), "没落贵族瑠璃川椿");
        assert_eq!(series_title("作品 第12話"), "作品");
        assert_eq!(series_title("作品 - 第3卷"), "作品");
        assert_eq!(series_title("One Piece ch.12"), "One Piece");
        assert_eq!(series_title("One Piece Vol.12"), "One Piece");
    }

    #[test]
    fn detects_chapter_title() {
        assert_eq!(
            detect_chapter_title("10Comic_全職獵人_第391話 沖突2 （20P）_001.jpg"),
            Some("沖突2".to_string())
        );
    }
}
