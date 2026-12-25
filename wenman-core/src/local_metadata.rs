use std::{
    fs::File,
    io::Read,
    path::Path,
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LocalMetadata {
    pub title: Option<String>,
    pub series: Option<String>,
    pub author: Option<String>,
    pub artist: Option<String>,
    pub publisher: Option<String>,
    pub year: Option<i32>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub language: Option<String>,
    pub volume: Option<i64>,
    pub chapter: Option<f64>,
    pub chapter_title: Option<String>,
    /// 封面页：零基索引（ComicInfo `<Page Image="0" Type="FrontCover"/>`）。
    #[serde(default)]
    pub cover_page: Option<i64>,
    /// 封面文件：压缩包内文件名（info.json `"cover": "cover.jpg"`）。
    #[serde(default)]
    pub cover_file: Option<String>,
    pub nsfw: bool,
    pub source: String,
}

impl LocalMetadata {
    fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.series.is_none()
            && self.author.is_none()
            && self.artist.is_none()
            && self.publisher.is_none()
            && self.year.is_none()
            && self.description.is_none()
            && self.tags.is_empty()
            && self.language.is_none()
            && self.volume.is_none()
            && self.chapter.is_none()
            && self.chapter_title.is_none()
            && self.cover_page.is_none()
            && self.cover_file.is_none()
            && !self.nsfw
    }

    pub(crate) fn merge(&mut self, other: LocalMetadata) {
        if self.title.is_none() {
            self.title = other.title;
        }
        if self.series.is_none() {
            self.series = other.series;
        }
        if self.author.is_none() {
            self.author = other.author;
        }
        if self.artist.is_none() {
            self.artist = other.artist;
        }
        if self.publisher.is_none() {
            self.publisher = other.publisher;
        }
        if self.year.is_none() {
            self.year = other.year;
        }
        if self.description.is_none() {
            self.description = other.description;
        }
        if self.language.is_none() {
            self.language = other.language;
        }
        if self.volume.is_none() {
            self.volume = other.volume;
        }
        if self.chapter.is_none() {
            self.chapter = other.chapter;
        }
        if self.chapter_title.is_none() {
            self.chapter_title = other.chapter_title;
        }
        if self.cover_page.is_none() {
            self.cover_page = other.cover_page;
        }
        if self.cover_file.is_none() {
            self.cover_file = other.cover_file;
        }
        self.nsfw |= other.nsfw;
        for tag in other.tags {
            let tag = tag.trim().to_string();
            if !tag.is_empty() && !self.tags.iter().any(|existing| existing == &tag) {
                self.tags.push(tag);
            }
        }
        if self.source.is_empty() {
            self.source = other.source;
        }
    }
}

fn decode_text(bytes: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_string();
    }
    let (text, _, _) = encoding_rs::GBK.decode(bytes);
    text.to_string()
}

fn decode_zip_name(raw: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(raw) {
        return text.to_string();
    }
    let (text, _, _) = encoding_rs::GBK.decode(raw);
    text.to_string()
}

fn split_tags(value: &str) -> Vec<String> {
    value
        .split([',', '，', ';', '；', '/', '|'])
        .map(|tag| tag.trim().to_string())
        .filter(|tag| !tag.is_empty())
        .collect()
}

fn parse_number(value: &str) -> Option<i64> {
    let digits: String = value
        .chars()
        .filter(|ch| ch.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

/// 年份：接受 `YYYY` 或 `YYYY-MM-DD` 等带日期的写法，拒绝把整串日期当成年份。
fn parse_year(value: &str) -> Option<i32> {
    let trimmed = value.trim();
    let year_text = trimmed.get(..4)?;
    if year_text.len() == 4 && year_text.chars().all(|ch| ch.is_ascii_digit()) {
        let year = year_text.parse::<i32>().ok()?;
        if (1000..=2999).contains(&year) {
            return Some(year);
        }
    }
    parse_number(trimmed)
        .map(|year| year as i32)
        .filter(|year| (1000..=2999).contains(year))
}

fn parse_decimal_number(value: &str) -> Option<f64> {
    let cleaned: String = value
        .chars()
        .filter(|ch| ch.is_ascii_digit() || *ch == '.')
        .collect();
    cleaned
        .parse::<f64>()
        .ok()
        .or_else(|| parse_number(value).map(|number| number as f64))
}

/// 这段文字看起来是成人向内容吗？
///
/// 用途：**新导入的本子还没有元数据时**，也要能判断"这是本子"，
/// 好让 e-hentai / nhentai 这两家本子源优先参与检索
/// （否则 nsfw_hint=false，两家压根不会被调用）。
/// `R18` / `R-18` 的正则（大小写不敏感，要求前面是词边界、后面不是 ASCII 字母数字）。
///
/// 单独拎出来是为了能匹配"**紧贴 CJK**"的写法（`R18無自覚な…`）——
/// 分词判不出来，原因见 [`looks_adult`] 里的注释。
static LATIN_ADULT_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();

pub fn looks_adult(text: &str) -> bool {
    let lower = text.to_lowercase();
    // 中日文标记直接子串匹配
    const CJK_MARKERS: &[&str] = &[
        "成人",
        "成年",
        "限制級",
        "限制级",
        "無修正",
        "无修正",
        "エロ",
        "18禁",
        "１８禁",
    ];
    if CJK_MARKERS.iter().any(|keyword| lower.contains(keyword)) {
        return true;
    }
    // 拉丁标记必须按"词"匹配：旧的子串匹配会把 Zero / hero / Nero 里的 "ero"
    // 当成成人标记，整本书被误标 R18。
    // ⚠️ **紧贴 CJK 的 `R18` 用正则单独判** —— 原来那套"整 token 相等"判不出来。
    //
    // 实测（work 208，用户的实际命名）：
    // ```text
    // R18無自覚な幼馴染と興味本位でヤってみたら
    // ```
    // 用户习惯把 `R18` 直接粘在日文标题前面，而下面"按非字母数字切词、
    // 再要求 token 完全等于 `r18`"的判断**对它无效**，原因有两层：
    //
    // 1. `char::is_alphanumeric()` 对日文汉字返回 **true** ——
    //    `R18` 和 `無` 之间没有"非字母数字"字符可以切，整串会粘成一个 token
    //    （`r18無自覚な…`），既不等于 `r18`，也不等于任何标记；
    // 2. 就算前面有别的词（`abc R18無自覚な…`），切出来的也是
    //    `r18無自覚な…` 而不是 `r18`。
    //
    // 所以这里改成**正则匹配子串**，并要求 `R18` 前面是词边界、后面不是 ASCII 字母数字。
    // 这样：
    //   · `R18無自覚な…`   → 命中（`無` 不是 ASCII 字母数字）✅
    //   · `abc R18同人志`  → 命中 ✅
    //   · `R180 型番`      → 不命中（`0` 是 ASCII 数字）✅
    //   · `Zero` / `hero`  → 不命中（没有 r18）✅
    // Rust 的 `regex` crate **不支持 look-ahead**（实测报错
    // `look-around, including look-ahead and look-behind, is not supported`），
    // 所以"后面不能是 ASCII 字母数字"这个约束只能把**后一个字符捕获出来**、手工判。
    let r18_re = LATIN_ADULT_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)\bR\-?18(.)?").expect("latin adult regex")
    });
    for captures in r18_re.captures_iter(&lower) {
        let trailing_ok = captures
            .get(1)
            .and_then(|m| m.as_str().chars().next())
            .map(|ch| !ch.is_ascii_alphanumeric())
            .unwrap_or(true); // 后面没字符（串尾）也算合法
        if trailing_ok {
            return true;
        }
    }

    // 其余的拉丁标记仍按"整 token 相等"判：它们不会紧贴 CJK，
    // 而整 token 相等能避免 `ero` 误伤 `Zero` / `hero` / `Nero`。
    const LATIN_MARKERS: &[&str] = &[
        "adult", "adults", "mature", "nsfw", "hentai", "ero", "x18", "r18", "r-18", "18+",
    ];

    // 两种切法都要看：
    //  * 保留连字符 —— 才能认出 "r-18" 这种本身就是连字符的标记；
    //  * 连字符当分隔符 —— 文件名里 "R18-nhentai-617865 - [画师] 标题" 这种前缀写法
    //    很常见，只按第一种切，"r18" 会和后面粘成一个长 token 而漏判。
    let mut tokens: Vec<&str> = lower
        .split(|ch: char| !ch.is_alphanumeric() && ch != '+' && ch != '-')
        .filter(|token| !token.is_empty())
        .collect();
    tokens.extend(
        lower
            .split(|ch: char| !ch.is_alphanumeric() && ch != '+')
            .filter(|token| !token.is_empty()),
    );
    tokens.into_iter().any(|token| LATIN_MARKERS.contains(&token))
}

fn element_text(node: roxmltree::Node<'_, '_>) -> String {
    node.descendants()
        .filter(|child| child.is_text())
        .filter_map(|child| child.text())
        .collect::<String>()
        .trim()
        .to_string()
}

pub fn parse_comicinfo_xml(text: &str) -> Result<LocalMetadata> {
    let document = roxmltree::Document::parse(text).context("ComicInfo.xml 解析失败")?;
    let root = document.root_element();
    let mut metadata = LocalMetadata {
        source: "comicinfo".to_string(),
        ..Default::default()
    };
    let mut age_rating = String::new();

    for node in root.children().filter(|node| node.is_element()) {
        let key = node.tag_name().name().to_ascii_lowercase();
        if key == "pages" {
            for page in node.children().filter(|child| {
                child.is_element() && child.tag_name().name().eq_ignore_ascii_case("page")
            }) {
                let page_type = page
                    .attribute("Type")
                    .or_else(|| page.attribute("type"))
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if page_type == "frontcover" || page_type == "cover" {
                    let index = page
                        .attribute("Image")
                        .or_else(|| page.attribute("image"))
                        .and_then(|value| value.trim().parse::<i64>().ok())
                        .unwrap_or(0);
                    metadata.cover_page = Some(index.max(0));
                    break;
                }
            }
            continue;
        }
        let value = element_text(node);
        if value.is_empty() {
            continue;
        }
        match key.as_str() {
            "title" => metadata.title = Some(value),
            "series" => metadata.series = Some(value),
            "number" => metadata.chapter = parse_decimal_number(&value),
            "volume" => metadata.volume = parse_number(&value),
            "writer" | "author" => {
                if metadata.author.is_none() {
                    metadata.author = Some(value);
                }
            }
            "penciller" | "artist" | "coverartist" => {
                if metadata.artist.is_none() {
                    metadata.artist = Some(value);
                }
            }
            "publisher" => metadata.publisher = Some(value),
            "year" => metadata.year = parse_year(&value),
            "summary" | "description" => metadata.description = Some(value),
            "genre" => metadata.tags.extend(split_tags(&value)),
            "tags" => metadata.tags.extend(split_tags(&value)),
            "languageiso" | "language" => metadata.language = Some(value),
            "agerating" => age_rating = value,
            _ => {}
        }
    }

    metadata.nsfw = looks_adult(&age_rating)
        || metadata.tags.iter().any(|tag| looks_adult(tag))
        || metadata
            .description
            .as_deref()
            .map(looks_adult)
            .unwrap_or(false);
    metadata.tags.sort();
    metadata.tags.dedup();
    Ok(metadata)
}

pub fn parse_opf_xml(text: &str) -> Result<LocalMetadata> {
    let document = roxmltree::Document::parse(text).context("metadata.opf 解析失败")?;
    let mut metadata = LocalMetadata {
        source: "opf".to_string(),
        ..Default::default()
    };

    for node in document.descendants().filter(|node| node.is_element()) {
        let key = node.tag_name().name().to_ascii_lowercase();
        let value = element_text(node);
        if value.is_empty() {
            continue;
        }
        match key.as_str() {
            "title" => metadata.title = Some(value),
            "creator" | "author" => {
                if metadata.author.is_none() {
                    metadata.author = Some(value);
                }
            }
            "publisher" => metadata.publisher = Some(value),
            "date" => metadata.year = parse_year(&value),
            "description" => metadata.description = Some(value),
            "subject" => metadata.tags.extend(split_tags(&value)),
            "language" => metadata.language = Some(value),
            _ => {}
        }
    }

    metadata.nsfw = metadata.tags.iter().any(|tag| looks_adult(tag))
        || metadata
            .description
            .as_deref()
            .map(looks_adult)
            .unwrap_or(false);
    metadata.tags.sort();
    metadata.tags.dedup();
    Ok(metadata)
}

fn json_string(value: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(text) = value.get(*key).and_then(Value::as_str) {
            let text = text.trim().to_string();
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

fn json_number(value: &Value, keys: &[&str]) -> Option<i64> {
    for key in keys {
        if let Some(number) = value.get(*key).and_then(Value::as_i64) {
            return Some(number);
        }
        if let Some(text) = value.get(*key).and_then(Value::as_str) {
            if let Some(number) = parse_number(text) {
                return Some(number);
            }
        }
    }
    None
}

fn json_decimal_number(value: &Value, keys: &[&str]) -> Option<f64> {
    for key in keys {
        if let Some(number) = value.get(*key) {
            if let Some(number) = number.as_f64() {
                return Some(number);
            }
            if let Some(text) = number.as_str() {
                if let Some(number) = parse_decimal_number(text) {
                    return Some(number);
                }
            }
        }
    }
    None
}

fn json_bool(value: &Value, keys: &[&str]) -> bool {
    for key in keys {
        if let Some(flag) = value.get(*key).and_then(Value::as_bool) {
            if flag {
                return true;
            }
        }
        if let Some(text) = value.get(*key).and_then(Value::as_str) {
            if looks_adult(text) {
                return true;
            }
        }
    }
    false
}

fn json_tags(value: &Value) -> Vec<String> {
    for key in ["tags", "tag", "Tags", "genres", "genre", "categories"] {
        if let Some(array) = value.get(key).and_then(Value::as_array) {
            return array
                .iter()
                .filter_map(|item| {
                    item.as_str().map(str::to_string).or_else(|| {
                        item.get("name")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                })
                .flat_map(|tag| split_tags(&tag))
                .collect();
        }
        if let Some(text) = value.get(key).and_then(Value::as_str) {
            return split_tags(text);
        }
    }
    Vec::new()
}

pub fn parse_info_json(text: &str) -> Result<LocalMetadata> {
    let value: Value = serde_json::from_str(text).context("info.json 解析失败")?;
    let root = value.get("metadata").unwrap_or(&value);

    let mut metadata = LocalMetadata {
        title: json_string(root, &["title", "name", "Title", "Name"]),
        series: json_string(root, &["series", "Series", "parody", "original"]),
        author: json_string(
            root,
            &["author", "authors", "writer", "Writer", "circle", "circle_name"],
        ),
        artist: json_string(root, &["artist", "artists", "Artist"]),
        publisher: json_string(root, &["publisher", "Publisher", "circle", "circle_name"]),
        year: json_number(root, &["year", "Year", "date", "release_date"]).map(|year| {
            (if year > 9999 { year / 10000 } else { year }) as i32
        }),
        description: json_string(root, &["description", "summary", "desc", "Description"]),
        language: json_string(root, &["language", "Language", "lang"]),
        volume: json_number(root, &["volume", "vol", "number", "Volume"]),
        chapter: json_decimal_number(root, &["chapter", "Chapter"]),
        chapter_title: json_string(root, &["chapter_title", "chapterTitle", "chapter_name"]),
        tags: json_tags(root),
        nsfw: json_bool(root, &["nsfw", "is_adult", "adult", "r18", "rating"]),
        source: "info_json".to_string(),
        ..Default::default()
    };

    if let Some(cover) = root.get("cover").or_else(|| root.get("cover_page")) {
        if let Some(number) = cover.as_i64() {
            metadata.cover_page = Some(number.max(0));
        } else if let Some(text) = cover.as_str() {
            let text = text.trim();
            if let Some(number) = parse_number(text) {
                metadata.cover_page = Some(number.max(0));
            } else if !text.is_empty() {
                metadata.cover_file = Some(text.to_string());
            }
        }
    }

    if metadata.author.is_none() {
        if let Some(array) = root.get("authors").and_then(Value::as_array) {
            metadata.author = array
                .iter()
                .filter_map(|item| {
                    item.as_str().map(str::to_string).or_else(|| {
                        item.get("name").and_then(Value::as_str).map(str::to_string)
                    })
                })
                .collect::<Vec<_>>()
                .first()
                .cloned();
        }
    }

    metadata.nsfw |= metadata.tags.iter().any(|tag| looks_adult(tag));
    metadata.tags.sort();
    metadata.tags.dedup();
    Ok(metadata)
}

pub fn parse_wenman_json(text: &str) -> Result<LocalMetadata> {
    let value: Value = serde_json::from_str(text).context("wenman.json 解析失败")?;
    let work = value.get("work").unwrap_or(&value);
    let unit = value.get("unit").unwrap_or(&value);
    let metadata = value.get("metadata").unwrap_or(&value);

    let mut result = LocalMetadata {
        title: json_string(work, &["title", "name"]),
        series: json_string(work, &["series", "title", "name"]),
        author: json_string(metadata, &["author", "writer"]),
        artist: json_string(metadata, &["artist", "penciller"]),
        publisher: json_string(metadata, &["publisher"]),
        year: json_number(metadata, &["year"]).map(|year| year as i32),
        description: json_string(metadata, &["description", "summary"]),
        tags: json_tags(metadata),
        language: json_string(metadata, &["language"]),
        volume: json_number(unit, &["volume_no", "volume"]),
        chapter: json_decimal_number(unit, &["chapter_no", "chapter"]),
        chapter_title: json_string(unit, &["chapter_title", "title"]),
        cover_page: json_number(unit, &["cover_page", "cover_page_index", "cover"]).map(|value| value.max(0)),
        cover_file: json_string(unit, &["cover_file"]),
        nsfw: json_bool(metadata, &["nsfw", "adult", "r18"]),
        source: "wenman".to_string(),
        ..Default::default()
    };
    if result.cover_file.is_none() {
        if let Some(cover) = unit.get("cover").and_then(Value::as_str) {
            if parse_number(cover).is_none() {
                result.cover_file = Some(cover.to_string());
            }
        }
    }
    result.nsfw |= result.tags.iter().any(|tag| looks_adult(tag));
    result.tags.sort();
    result.tags.dedup();
    Ok(result)
}

fn parse_bytes(name: &str, bytes: &[u8]) -> Result<Option<LocalMetadata>> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with("comicinfo.xml") {
        return Ok(Some(parse_comicinfo_xml(&decode_text(bytes))?));
    }
    if lower.ends_with(".opf") {
        return Ok(Some(parse_opf_xml(&decode_text(bytes))?));
    }
    if lower.ends_with("wenman.json") {
        return Ok(Some(parse_wenman_json(&decode_text(bytes))?));
    }
    if lower.ends_with("info.json") || lower.ends_with("metadata.json") {
        return Ok(Some(parse_info_json(&decode_text(bytes))?));
    }
    Ok(None)
}

/// 从 CBZ/ZIP 里读取 ComicInfo.xml / metadata.opf / info.json。
/// 从文件名 / 上级目录名推断元数据。
///
/// 目前只做 R18 标记：文件名（或所在目录名）里出现 `R18` / `成人` / `無修正`
/// 这类标记，就认定这本是 R18 作品。
///
/// **单向规则**：没有标记不代表不是 R18，所以这里只会把 nsfw 置为 true，
/// 永远不会把它置为 false；是否 R18 的最终裁决权在用户手里。
/// 从路径名推断本地元数据（目前只做 R18 标记）。
///
/// ## 为什么要往上多看几层目录（work 208 的教训）
///
/// 原来只看**文件名 + 直接父目录**。但用户的真实命名习惯是
/// **把 `R18` 标在系列目录上**：
///
/// ```text
/// …\漫画\R18無自覚な幼馴染と興味本位でヤってみたら\        ← R18 在这里（祖父目录）
///       └ [ENJI (源)] …みたら2 [中国翻訳] [DL版].zip\      ← 与压缩包同名的外壳目录
///             └ [ENJI (源)] …みたら2 [中国翻訳] [DL版].zip ← 文件，名字里没有 R18
/// ```
///
/// 只看两层的话，`R18` 那一层刚好够不着 → 这部本子没被标成 R18 →
/// `nsfw_hint=false` → **R18 专用源（e-hentai / nhentai）根本不会被调用** →
/// 永远找不到元数据。用户原话："我明明在文件命名里也命名 R18 了，却没有识别出来。"
///
/// 现在向上多看几层，并且**跳过与上一级同名的"外壳目录"**
/// （华为家庭存储会给每个压缩包再套一层同名目录，那层不承载信息）。
///
/// 只看目录名、不看整条路径：路径里上面还有 `E:\…\漫画\…` 这些无关层级，
/// 万一哪个上级目录名里带 `R18` 字样，会把整批书都误判成 R18。
pub fn parse_from_name(path: &Path) -> Option<LocalMetadata> {
    let mut text = String::new();
    if let Some(stem) = path.file_stem().and_then(|value| value.to_str()) {
        text.push_str(stem);
    }

    let mut previous: Option<String> = path
        .parent()
        .and_then(|value| value.file_name())
        .and_then(|value| value.to_str())
        .map(str::to_string);

    if let Some(parent) = previous.as_deref() {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(parent);
    }

    // 再往上最多 3 层，跳过"与上一级同名"的外壳目录。
    let mut current = path.parent().and_then(|value| value.parent());
    for _ in 0..3 {
        let Some(dir) = current else { break };
        let name = dir
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_string();
        current = dir.parent();

        if name.is_empty() {
            continue;
        }
        // 与上一层同名（华为家庭存储套的壳）→ 跳过，不重复也没信息
        if previous.as_deref() == Some(name.as_str()) {
            continue;
        }
        // 纯数字/盘符层级没意义
        if name.chars().all(|ch| ch.is_ascii_digit()) {
            continue;
        }
        // ⚠️ 只把**看起来像 R18 标记**的目录名并进去，而不是把所有上级目录都并进来。
        // 否则上面几层里任何一个目录名带 `R18`（比如某个汇总目录），
        // 都会把这棵树下的整批书误判成 R18。
        if looks_adult(&name) {
            text.push(' ');
            text.push_str(&name);
        }
        previous = Some(name);
    }

    if text.trim().is_empty() || !looks_adult(&text) {
        return None;
    }
    Some(LocalMetadata {
        nsfw: true,
        source: "filename".to_string(),
        ..LocalMetadata::default()
    })
}

pub fn parse_from_zip(path: &Path) -> Result<Option<LocalMetadata>> {
    let file = File::open(path)?;
    let mut archive = zip::ZipArchive::new(file)?;
    let mut metadata = LocalMetadata::default();

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        if entry.is_dir() {
            continue;
        }
        let name = decode_zip_name(entry.name_raw());
        let lower = name.to_ascii_lowercase();
        if !(lower.ends_with("comicinfo.xml")
            || lower.ends_with(".opf")
            || lower.ends_with("wenman.json")
            || lower.ends_with("info.json")
            || lower.ends_with("metadata.json"))
        {
            continue;
        }
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        if let Some(parsed) = parse_bytes(&name, &bytes)? {
            metadata.merge(parsed);
        }
    }

    if metadata.is_empty() && metadata.tags.is_empty() {
        Ok(None)
    } else {
        Ok(Some(metadata))
    }
}

/// 汇总一个资产的本地元数据：先看文件名（R18 标记），再看文件内容
/// （ComicInfo.xml / OPF / info.json）。内容里的字段优先，nsfw 取"或"。
pub fn parse_for_file(path: &Path) -> Option<LocalMetadata> {
    let from_name = parse_from_name(path);
    let from_content = if path.is_dir() {
        parse_from_directory(path).unwrap_or(None)
    } else {
        parse_from_zip(path).unwrap_or(None)
    };
    match (from_name, from_content) {
        (Some(mut named), Some(content)) => {
            named.merge(content);
            Some(named)
        }
        (Some(named), None) => Some(named),
        (None, Some(content)) => Some(content),
        (None, None) => None,
    }
}

/// 从文件夹里读取 ComicInfo.xml / metadata.opf / info.json。
pub fn parse_from_directory(path: &Path) -> Result<Option<LocalMetadata>> {
    let mut metadata = LocalMetadata::default();
    for name in [
        "ComicInfo.xml",
        "metadata.opf",
        "wenman.json",
        "info.json",
        "metadata.json",
    ] {
        let candidate = path.join(name);
        if !candidate.is_file() {
            continue;
        }
        let bytes = std::fs::read(&candidate)?;
        if let Some(parsed) = parse_bytes(name, &bytes)? {
            metadata.merge(parsed);
        }
    }
    if metadata.is_empty() && metadata.tags.is_empty() {
        Ok(None)
    } else {
        Ok(Some(metadata))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn adult_marker_glued_to_cjk_is_detected() {
        use super::looks_adult;
        // ⚠️ 这条是 work 208 的实际素材名。用户习惯把 `R18` **紧贴**日文标题写，
        // 而 `char::is_alphanumeric()` 对日文汉字返回 true ——
        // `R18` 和 `無` 之间没有"非字母数字"字符可切，整串会变成一个 token，
        // 原来的"按词匹配"永远匹配不上。
        assert!(
            looks_adult("R18無自覚な幼馴染と興味本位でヤってみたら"),
            "紧贴 CJK 的 R18 必须能识别出来"
        );
        assert!(looks_adult("R18同人志"), "紧贴汉字的 R18 也要能识别");
        // 二分：先确认"R18 前面有别的词"本身能不能被识别
        assert!(
            looks_adult("abc R18無自覚な幼馴染"),
            "R18 前面还有别的 token 时也要能识别"
        );
        assert!(
            looks_adult("無自覚な幼馴染 [DL版] R18無自覚な幼馴染"),
            "R18 前有方括号标注时也要能识别"
        );
        assert!(
            looks_adult("xxx.zip R18無自覚な幼馴染"),
            "R18 前有 .zip 时也要能识别"
        );
        // 标记在**中间**、前面还有一串别的目录名时也要能识别
        // （`parse_from_name` 会把好几层目录名拼成一个串）
        assert!(
            looks_adult(
                "[ENJI (源)] 無自覚な幼馴染と興味本位でヤってみたら2 [中国翻訳] [DL版] \
                 [ENJI (源)] 無自覚な幼馴染と興味本位でヤってみたら2 [中国翻訳] [DL版].zip \
                 R18無自覚な幼馴染と興味本位でヤってみたら"
            ),
            "R18 出现在拼接串中间时也要能识别"
        );
        // 反例：R180 这种不可能是 R18 标记
        assert!(!looks_adult("R180 型番"), "R180 不该被当成 R18");
    }

    #[test]
    fn adult_markers_handle_hyphen_prefixes() {
        use super::looks_adult;
        // 常见的 "R18-xxx" 前缀写法
        assert!(looks_adult("R18-nhentai-617865 - [Kyockcho] Kaede to Suzu"));
        assert!(looks_adult("R18_同人志"));
        assert!(looks_adult("(成年コミック) タイトル"));
        assert!(looks_adult("r-18 work"));
        assert!(looks_adult("Some Title 18+"));
        // 别误伤正常人名/标题
        assert!(!looks_adult("Zero"));
        assert!(!looks_adult("hero"));
        assert!(!looks_adult("Nero"));
        assert!(!looks_adult("Eroica 交响曲"));
        assert!(!looks_adult("我的青春恋爱物语果然有问题"));
    }

    use super::*;

    #[test]
    fn filename_r18_marker_marks_nsfw() {
        for name in [
            "作品名 [R18].zip",
            "作品名 (無修正).zip",
            "作品名 成人向.zip",
            "作品 [NSFW] 第1卷.cbz",
            "Kanojo Face - 18+ .zip",
        ] {
            let metadata = parse_from_name(Path::new(name))
                .unwrap_or_else(|| panic!("{name} 应该识别出 R18"));
            assert!(metadata.nsfw, "{name} 应该标记为 R18");
        }
    }

    #[test]
    fn filename_without_marker_stays_clean() {
        // 单向规则：没有标记时不下任何结论，更不会把 nsfw 置成 false。
        for name in [
            "一人之下 第1卷.zip",
            "Zero no Tsukaima.zip",
            "hero returns.cbz",
            "Nero Wolfe 全集.zip",
            "一般向 作品合集.zip",
        ] {
            assert!(
                parse_from_name(Path::new(name)).is_none(),
                "{name} 不该被当成 R18"
            );
        }
    }

    #[test]
    fn filename_check_looks_at_parent_folder() {
        // 目录名带标记也算：E:\漫画\[R18] 画集.zip
        let metadata = parse_from_name(Path::new("/manga/[R18] artbook/01.zip"))
            .expect("父目录带 R18 也应识别");
        assert!(metadata.nsfw);
    }

    #[test]
    fn parses_comicinfo() {
        let xml = r#"<?xml version="1.0"?>
        <ComicInfo>
          <Title>测试本</Title>
          <Series>测试系列</Series>
          <Number>3</Number>
          <Writer>画师A</Writer>
          <Penciller>画师B</Penciller>
          <Publisher>社团C</Publisher>
          <Year>2024</Year>
          <Genre>同人, 成人</Genre>
          <Summary>简介文本</Summary>
          <LanguageISO>zh</LanguageISO>
          <AgeRating>Adults Only 18+</AgeRating>
        </ComicInfo>"#;
        let metadata = parse_comicinfo_xml(xml).expect("parse");
        assert_eq!(metadata.title.as_deref(), Some("测试本"));
        assert_eq!(metadata.series.as_deref(), Some("测试系列"));
        assert_eq!(metadata.author.as_deref(), Some("画师A"));
        assert_eq!(metadata.artist.as_deref(), Some("画师B"));
        assert_eq!(metadata.year, Some(2024));
        // P04-2 / MUPD-12：ComicInfo `<Number>` 是话号，不是卷号。
        assert_eq!(metadata.chapter, Some(3.0));
        assert_eq!(metadata.volume, None);
        assert!(metadata.nsfw);
        assert!(metadata.tags.iter().any(|tag| tag == "成人"));
    }

    #[test]
    fn parses_cover_page_from_comicinfo_and_info_json() {
        let xml = r#"<?xml version="1.0"?>
        <ComicInfo>
          <Title>测试本</Title>
          <Pages>
            <Page Image="0" Type="Story" />
            <Page Image="2" Type="FrontCover" />
          </Pages>
        </ComicInfo>"#;
        let metadata = parse_comicinfo_xml(xml).expect("parse comicinfo");
        assert_eq!(metadata.cover_page, Some(2));

        let info = r#"{ "title": "测试本", "cover": 1 }"#;
        let metadata = parse_info_json(info).expect("parse info json");
        assert_eq!(metadata.cover_page, Some(1));

        let info = r#"{ "title": "测试本", "cover": "cover.jpg" }"#;
        let metadata = parse_info_json(info).expect("parse info json");
        assert_eq!(metadata.cover_file.as_deref(), Some("cover.jpg"));
    }

    #[test]
    fn parses_wenman_json_round_trip_fields() {
        let text = r#"{
          "schema": "wenman.asset.v1",
          "work": { "title": "没落贵族瑠璃川椿", "series": "没落贵族瑠璃川椿" },
          "unit": {
            "type": "chapter",
            "volume_no": 1,
            "chapter_no": 2,
            "chapter_title": "第二话",
            "page_count": 29,
            "cover_page": 0
          },
          "metadata": {
            "author": "Kyockcho",
            "tags": ["同人志", "R18"],
            "nsfw": true
          }
        }"#;
        let metadata = parse_wenman_json(text).expect("parse wenman json");
        assert_eq!(metadata.title.as_deref(), Some("没落贵族瑠璃川椿"));
        assert_eq!(metadata.volume, Some(1));
        assert_eq!(metadata.chapter, Some(2.0));
        assert_eq!(metadata.chapter_title.as_deref(), Some("第二话"));
        assert_eq!(metadata.cover_page, Some(0));
        assert!(metadata.nsfw);
    }

    #[test]
    fn parses_info_json() {
        let json = r#"{
          "title": "JSON 本",
          "author": "画师D",
          "tags": ["同人", "R18"],
          "year": 2023,
          "description": "JSON 简介"
        }"#;
        let metadata = parse_info_json(json).expect("parse");
        assert_eq!(metadata.title.as_deref(), Some("JSON 本"));
        assert_eq!(metadata.author.as_deref(), Some("画师D"));
        assert_eq!(metadata.year, Some(2023));
        assert!(metadata.nsfw);
    }
}

#[cfg(test)]
mod p08_local_metadata_tests {
    use super::*;

    /// P08-2 / META-13：只有 nsfw 的包内元数据不能因为 is_empty 被丢掉。
    #[test]
    fn nsfw_only_metadata_is_not_empty() {
        let metadata = LocalMetadata {
            nsfw: true,
            ..LocalMetadata::default()
        };
        assert!(!metadata.is_empty());
    }

    /// P08-2 / META-13：OPF 的 ISO 日期按年份取，不能把 2017-01-01 变成 20170101。
    #[test]
    fn opf_iso_date_extracts_year() {
        let opf = r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>测试</dc:title>
    <dc:date>2017-01-01</dc:date>
  </metadata>
</package>"#;
        let metadata = parse_opf_xml(opf).unwrap();
        assert_eq!(metadata.year, Some(2017));
    }
}
