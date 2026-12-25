use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// 新的分级检索管线（见 `metadata/pipeline.rs` 的模块文档）。
///
/// 作为 `metadata` 的**子模块**而不是平级模块：它要复用本文件里的
/// `search_bangumi` / `search_dlsite` 等私有函数，子模块用 `super::` 就能拿到，
/// 不必为了它把这些函数全部改成 `pub`（那会把内部实现暴露成对外契约）。
pub mod pipeline;

/// `genres`（题材）的清洗规则（见 `metadata/tags.rs` 的模块文档）。
///
/// 单独一个模块的原因：bangumi 的 `tags` 是用户自由打的，里面混着作者名、出版社、
/// 年份、矛盾的连载状态、别的作品名 —— 实测 work 218 存进去 30 个值、12 个不是题材。
/// 规则一共 9 条，每条都要写清"为什么"，塞进本文件会和打分逻辑混在一起。
pub mod tags;

/// Wikidata 别名扩展（见 `metadata/wikidata.rs` 的模块文档）。
///
/// 拿一部作品的**多语言标题**再喂回检索源。实测必须做：
/// 中文名「亚人」在 Wikidata 只能找到真人电影，日文名「亜人」才找到漫画原作。
pub mod wikidata;

const USER_AGENT: &str = "Wenman/0.1 (manga metadata lookup; local desktop reader)";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetadataQuery {
    pub title: String,
    pub author: Option<String>,
    pub category: String,
    pub volume: Option<i64>,
    /// 语言偏好：zh / en / ja，默认 zh
    #[serde(default)]
    pub language: Option<String>,
    /// Bangumi API v0 的 access token；没有也能试公开接口
    #[serde(default)]
    pub bangumi_token: Option<String>,
    /// HTTP/HTTPS 代理，例如 http://127.0.0.1:7897；为空则直连
    #[serde(default)]
    pub proxy: Option<String>,
    /// 是否启用成人向官方商店元数据（DLsite / Melonbooks）。
    /// 默认关闭：这些商店没有公开 API，走的是商店页面本身的数据接口，
    /// 属于用户显式选择的个人元数据补全，请遵守各站利用条款并只查询合法内容。
    #[serde(default)]
    pub enable_adult_stores: bool,
    /// 作品是否已知是 R18（文件名标记 / 本地元数据）。
    /// 同人志渠道（nHentai / E-Hentai）只在 true 时才查 —— 非 R18 的作品
    /// 去查这两个站纯属浪费请求，而且很容易匹配到不相干的东西。
    #[serde(default)]
    pub nsfw_hint: bool,
    /// 跳过缓存强制重新检索。
    /// 失败的结果也会进缓存，不强制刷新的话会拿着残缺结果用满 7 天
    /// （真实案例：Kobo 商品页被机器人拦截，作者/封面就一直是空的）。
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetadataCandidate {
    pub provider: String,
    pub provider_id: String,
    pub title: String,
    pub title_original: Option<String>,
    pub author: Option<String>,
    pub artist: Option<String>,
    pub description: Option<String>,
    pub year: Option<i32>,
    pub genres: Vec<String>,
    pub cover_url: Option<String>,
    pub url: Option<String>,
    pub score: f32,
    /// Bangumi 的 platform（漫画 / 小说等）
    #[serde(default)]
    pub media_type: Option<String>,
    /// 是否是通过别名（例如 海贼王 → 航海王）匹配到的
    #[serde(default)]
    pub matched_alias: bool,
    /// 是否为 R18 / NSFW 内容
    #[serde(default)]
    pub nsfw: bool,
    /// 别名/其他语言标题，用于跨数据源合并元数据
    #[serde(default)]
    pub alt_titles: Vec<String>,
    /// 出版社/品牌
    #[serde(default)]
    pub publisher: Option<String>,
    /// 匹配类型：exact / alias / substring / prefix_extra / fuzzy / id
    #[serde(default)]
    pub match_kind: String,
    /// 页数（e-hentai 这类图库会给出，用来判断是本子单册还是系列合集）
    #[serde(default)]
    pub page_count: Option<i64>,
    /// 是否由"文件名里的编号"直接命中（例如 nhentai-617865）。
    /// 这种是确定无疑的，不需要打分。
    #[serde(default)]
    pub id_hit: bool,
    /// 「artist 与 author 是同一个人 → 画家要留空」这个**已经判出来的结论**。
    ///
    /// 为什么需要它（而不是"把 artist 置成 None 就够了"）：
    /// `artist` 为 `None` 有两种含义 —— "源里没有这个字段"和"源说画家就是作者本人"，
    /// 而写库用的 `store::apply_metadata` 是"非空才覆盖"的合并规则，
    /// 分不清这两种就清不掉库里上一次写进去的那条 artist（实测 work 218 的
    /// `Nihei Tsutomu` 会一直挂着）。有了这个标记，写库时能**显式清空**这一格。
    ///
    /// 跨源补字段时"同一个人被拆成两半"的判定见 `enrich_candidate`。
    /// 不参与序列化：它是同一次处理内部的结论，进缓存/进 metadata_json 只会污染数据。
    #[serde(skip)]
    pub artist_duplicates_author: bool,
}

impl MetadataCandidate {
    pub fn new(provider: &str, provider_id: String, title: String) -> Self {
        Self {
            provider: provider.to_string(),
            provider_id,
            title,
            title_original: None,
            author: None,
            artist: None,
            description: None,
            year: None,
            genres: Vec::new(),
            cover_url: None,
            url: None,
            score: 0.0,
            media_type: None,
            matched_alias: false,
            nsfw: false,
            alt_titles: Vec::new(),
            publisher: None,
            match_kind: "fuzzy".to_string(),
            page_count: None,
            id_hit: false,
            artist_duplicates_author: false,
        }
    }

    /// 用候选自己已有的字段当"已知身份信息"，清掉 `genres` 里不该当题材的值
    /// （作者名 / 出版社 / 年份 / 本书书名 / 矛盾的连载状态 …）。
    ///
    /// 调用点必须放在 author / publisher / year **填好之后** —— 清洗靠这些值当黑名单，
    /// 早一天调用就等于没洗（`fetch_bangumi_subject_detail` 为此把 infobox 的解析
    /// 挪到了 genres 之前）。规则与理由见 [`tags`] 的模块文档。
    pub fn clean_genres(&mut self) {
        let context = tags::GenreContext::from_candidate(self);
        self.genres = tags::clean_genres(&self.genres, &context);
    }
}

/// Kobo 按 UA 做机器人拦截，用真实浏览器 UA 才拿得到页面。
const BROWSER_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

fn agent(proxy: Option<&str>) -> ureq::Agent {
    let mut builder = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .user_agent(USER_AGENT);
    if let Some(proxy) = proxy.filter(|value| !value.trim().is_empty()) {
        if let Ok(proxy) = ureq::Proxy::new(proxy) {
            builder = builder.proxy(proxy);
        }
    }
    builder.build()
}

/// 代理/DNS 偶发抖动时重试一次，避免元数据获取随机失败。
fn get_json(agent: &ureq::Agent, url: &str) -> Result<Value> {
    let mut last_error: Option<anyhow::Error> = None;
    for attempt in 0..2 {
        match agent.get(url).call() {
            Ok(response) => match response.into_json::<Value>() {
                Ok(value) => return Ok(value),
                Err(error) => {
                    last_error = Some(anyhow::Error::new(error).context("响应不是 JSON"));
                }
            },
            Err(error) => {
                last_error = Some(anyhow::Error::new(error).context("HTTP 请求失败"));
            }
        }
        if attempt == 0 {
            std::thread::sleep(Duration::from_millis(400));
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("请求失败")))
}

/// 用与元数据请求相同的代理设置下载二进制内容（封面图等）。
pub fn download_bytes(query: &MetadataQuery, url: &str) -> Result<Vec<u8>> {
    use std::io::Read;

    let agent = agent(query.proxy.as_deref());
    let response = agent.get(url).call().context("下载远程图片失败")?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .read_to_end(&mut bytes)
        .context("读取远程图片失败")?;
    Ok(bytes)
}

pub fn normalize_title(input: &str) -> String {
    // 先折到简体再比对：e-hentai / Kobo 这类源的标题可能用繁体
    // （「沒落貴族」vs「没落贵族」），不折的话两边汉字全对不上，
    // Levenshtein 和"汉字重合度"都会判成不相关。
    crate::zh::to_simplified(input)
        .to_lowercase()
        .chars()
        .filter(|ch| ch.is_alphanumeric() || ch.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// 版本/语言/汉化标记白名单（**只在括号里整块命中**时才剥离）。
///
/// 为什么需要（2026-09-14 实测，错配 A）：
/// 查「COMIC BAVEL 2019年7月号」时，真正的整期标题是
/// `COMIC BAVEL 2019年7月号 [中国翻訳] [無修正] [DL版]`：多了这些后缀只能走
/// `prefix_extra` 分支、封顶 0.8；而刊登在这一期里的短篇
/// `[Akuma] …（COMIC BAVEL 2019-07）` 因为**包含**完整查询走 substring 分支、
/// 封顶 0.9 —— 于是 0.9 的短篇压过 0.8 的整期被自动采纳。
/// 剥掉版本后缀后双方都归一到「comic bavel 2019年7月号」，整期就能按完全一致拿 1.0。
///
/// 白名单故意收得很窄：
/// - 只有括号内的**整块内容**命中白名单才剥（去空白、转小写后精确等于某个词）；
/// - `[きょくちょ局 (きょくちょ)]` 这类作者/社团名、`（COMIC BAVEL 2019-07）`
///   这类刊物出处，以及括号外的任何文字，一律保留——剥多了会制造新的错配；
/// - 「汉化组名」「密码」这类太泛的词不进白名单。
const EDITION_MARKERS: &[&str] = &[
    "中国翻訳",
    "中国翻译",
    "漢化",
    "汉化",
    "中文",
    "中文版",
    "繁體",
    "简体",
    "無修正",
    "无修正",
    "無碼",
    "无码",
    "疏碼",
    "疏码",
    "修正",
    "DL版",
    "Digital",
    "Chinese",
    "English",
    "個人翻譯",
    "个人翻译",
    "移植",
    "合集",
    "重嵌",
];

/// 括号内标记的比较键：去掉所有空白后转小写，大小写不敏感、空白不敏感。
fn edition_marker_key(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_whitespace())
        .flat_map(|ch| ch.to_lowercase())
        .collect()
}

/// 剥掉标题里**整块命中白名单**的方/圆括号版本标记：
/// `[...]`、`【...】`、`(...)`、`（...）` 都认。
///
/// 必须在 `normalize_title` **之前**调用：normalize_title 会把括号本身滤掉、
/// 只留里面的字，剥晚了就再也找不到括号边界。
/// 宁可少剥不可多剥：括号没闭合、或块内容不在白名单里，都原样保留。
pub fn normalize_edition_markers(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        let close = match ch {
            '[' => ']',
            '【' => '】',
            '(' => ')',
            '（' => '）',
            _ => {
                out.push(ch);
                continue;
            }
        };
        let mut inner = String::new();
        let mut closed = false;
        for next in chars.by_ref() {
            if next == close {
                closed = true;
                break;
            }
            inner.push(next);
        }
        if !closed {
            // 括号没闭合：原样保留剩下的全部内容，不做任何猜测。
            out.push(ch);
            out.push_str(&inner);
            break;
        }
        let key = edition_marker_key(&inner);
        if !key.is_empty()
            && EDITION_MARKERS
                .iter()
                .any(|marker| edition_marker_key(marker) == key)
        {
            // 剥掉整块，补一个空格，避免「2019年7月号[DL版]」剥完和后面的词黏在一起。
            if !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            // 作者/社团名、刊物出处等不在白名单里的括号块原样保留（含括号本身）。
            out.push(ch);
            out.push_str(&inner);
            out.push(close);
        }
    }
    out
}

/// 打分配置版本：`score_candidate` / `score_found` / `best_match` 的判定规则一改，
/// 必须同步改这个串（store::cached_lookup 的缓存 key 里带着它）。
///
/// 为什么不能用固定 key（真实坑）：缓存把候选连同分数一起存 7 天，命中路径
/// 直接反序列化返回、**不重算分**——不改 key 的话，任何打分规则的修正对旧缓存
/// 都不生效，只能靠人工清库。
///
/// v9（2026-10-15）：`substring` 那一刀从"一律 `min(0.9)`"改成**按查询占标题的
/// 比例衰减**。原来所有 substring/alias 命中都被压成同一个 0.900，
/// 导致 12 条并列、`best_match` 判"说不清"、一条都不采纳（work 204「亚人」
/// 整部丢元数据）。分数不再并列之后，"分差够大才定案"才有意义。
pub const MATCH_SCORING_VERSION: &str = "v9:score-2026-10-15";

/// Bangumi 等来源经常返回 http:// 封面，WebView 会按混合内容拦截；
/// 统一升级到 https://。
pub fn normalize_cover_url(url: &str) -> String {
    match url.strip_prefix("http://") {
        Some(rest) => format!("https://{rest}"),
        None => url.to_string(),
    }
}

/// 卷封面在列表里只用作小缩略图，改用 Bangumi 的 200px 版本，
/// 减少同时加载几十张原图时的超时/失败。
fn normalize_volume_cover_url(url: &str) -> String {
    let normalized = normalize_cover_url(url);
    if normalized.contains("/pic/cover/") && !normalized.contains("/r/") {
        normalized.replacen("/pic/cover/", "/r/200/pic/cover/", 1)
    } else {
        normalized
    }
}

/// 把 Bangumi 的封面 URL 升到 800px。
///
/// 卷封面在桌面列表里只当小缩略图（200px 够用，几十张一起加载也快），
/// 但同步到手机后要铺到 ~180 CSS px、DPR 2.75 ≈ 490 设备像素，
/// 200px 会被放大 2.4 倍糊掉 —— 所以**上传到封面频道**和**写进同步索引**的
/// 那一份必须换成 800px（桌面自己的列表不受影响，仍用缩略图）。
pub fn upgrade_cover_url(url: &str) -> String {
    let normalized = normalize_cover_url(url);
    if !normalized.contains("lain.bgm.tv/") {
        return normalized;
    }
    if let Some(start) = normalized.find("/r/") {
        let rest = &normalized[start + 3..];
        if let Some(end) = rest.find('/') {
            let size = &rest[..end];
            if !size.is_empty() && size.chars().all(|ch| ch.is_ascii_digit()) {
                return format!("{}/r/800/{}", &normalized[..start], &rest[end + 1..]);
            }
        }
    }
    if normalized.contains("/pic/cover/") {
        return normalized.replacen("/pic/cover/", "/r/800/pic/cover/", 1);
    }
    normalized
}

/// 作品封面用 800px 的 CDN 版本：既够清晰，又带 CORS 头，
/// 可以被背景采样画布安全地 drawImage。
pub fn normalize_work_cover_url(url: &str) -> String {
    let normalized = normalize_cover_url(url);
    if normalized.contains("lain.bgm.tv/pic/cover/") && !normalized.contains("/r/") {
        normalized.replacen("/pic/cover/", "/r/800/pic/cover/", 1)
    } else {
        normalized
    }
}

/// 角色头像用 400px CDN 版本，保证清晰度同时带 CORS 头。
fn normalize_character_image_url(url: &str) -> String {
    let normalized = normalize_cover_url(url);
    if normalized.contains("lain.bgm.tv/pic/crt/") && !normalized.contains("/r/") {
        normalized.replacen("/pic/crt/", "/r/400/pic/crt/", 1)
    } else {
        normalized
    }
}

pub fn is_cjk(input: &str) -> bool {
    input.chars().any(is_cjk_char)
}

fn is_cjk_char(ch: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&ch)
        || ('\u{3400}'..='\u{4dbf}').contains(&ch)
        || ('\u{3040}'..='\u{30ff}').contains(&ch)
}

fn longest_common_substring_len(left: &str, right: &str) -> usize {
    let a: Vec<char> = left.chars().collect();
    let b: Vec<char> = right.chars().collect();
    let mut best = 0usize;
    let mut dp = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        let mut previous = 0usize;
        for j in 1..=b.len() {
            let temp = dp[j];
            if a[i - 1] == b[j - 1] {
                dp[j] = previous + 1;
                best = best.max(dp[j]);
            } else {
                dp[j] = 0;
            }
            previous = temp;
        }
    }
    best
}

/// 中文漫画常见别名：用户文件名常用俗称，Bangumi 用官方译名。
fn alias_variants(title: &str) -> Vec<String> {
    let normalized = normalize_title(title);
    let map: &[(&str, &[&str])] = &[
        ("海贼王", &["航海王", "ONE PIECE"]),
        ("航海王", &["海贼王", "ONE PIECE"]),
        ("火影忍者", &["NARUTO", "ナルト"]),
        ("死神", &["BLEACH", "ブリーチ"]),
        ("进击的巨人", &["進撃の巨人", "Attack on Titan"]),
        ("钢之炼金术师", &["鋼の錬金術師", "Fullmetal Alchemist"]),
        ("名侦探柯南", &["名探偵コナン", "Detective Conan"]),
        ("哆啦A梦", &["ドラえもん", "Doraemon"]),
        ("龙珠", &["ドラゴンボール", "Dragon Ball"]),
        ("灌篮高手", &["SLAM DUNK", "スラムダンク"]),
        ("全职猎人", &["HUNTER×HUNTER", "ハンター×ハンター"]),
        ("妖精的尾巴", &["FAIRY TAIL", "フェアリーテイル"]),
        ("鬼灭之刃", &["鬼滅の刃", "Demon Slayer"]),
        ("咒术回战", &["呪術廻戦", "Jujutsu Kaisen"]),
        ("东京喰种", &["東京喰種", "Tokyo Ghoul"]),
        ("排球少年", &["ハイキュー", "Haikyu"]),
        ("黑子的篮球", &["黒子のバスケ", "Kuroko's Basketball"]),
        ("我的英雄学院", &["僕のヒーローアカデミア", "My Hero Academia"]),
    ];

    let mut variants = Vec::new();
    for (key, aliases) in map {
        let key = normalize_title(key);
        if normalized == key || normalized.contains(&key) || key.contains(&normalized) {
            for alias in *aliases {
                if !variants
                    .iter()
                    .any(|existing: &String| normalize_title(existing) == normalize_title(alias))
                {
                    variants.push((*alias).to_string());
                }
            }
        }
    }
    variants
}

/// 去掉所有空白：中日文标题里经常夹着全角空格/半角空格
/// （「メイド教育。－没落貴族　瑠璃川椿－」），
/// 不去掉的话"包含"判断会断在空格上，明明是同一部作品也判成不相关。
fn compact(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_whitespace()).collect()
}

/// 两边归一化后**逐 token 完全相同**（只差空格/标点/大小写）。
///
/// 用来判"这是同一个标题"而不是"一个包含另一个"：
/// - `"亚人"` vs `"亚人"` → true（异体字折叠后一致）
/// - `"亚人"` vs `"亚人 (1)"` → false（多了 token，属于不同条目，不能给满分）
/// - `"巨人"` vs `"进击的巨人"` → false（包含关系，不是相等）
fn normalized_tokens_equal(left: &str, right: &str) -> bool {
    let left = normalize_title(left);
    let right = normalize_title(right);
    if left.is_empty() || right.is_empty() {
        return false;
    }
    left == right
}

/// 一个标题和查询的匹配结果：(分数, 匹配类型, 是否算"别名命中")。
fn match_title(query: &str, query_compact: &str, raw_title: &str) -> (f32, &'static str, bool) {
    let title = normalize_title(raw_title);
    if title.is_empty() {
        return (0.0, "fuzzy", false);
    }
    let title_compact = compact(&title);
    let use_compact = title_compact != title;
    let (query_for_match, title_for_match) = if use_compact {
        (query_compact, title_compact.as_str())
    } else {
        (query, title.as_str())
    };

    let title_score = strsim::normalized_levenshtein(query, &title) as f32;
    let title_score = title_score.max(strsim::normalized_levenshtein(
        query_for_match,
        title_for_match,
    ) as f32);
    let query_len = query_for_match.chars().count();
    let title_len = title_for_match.chars().count();

    // 归一化后"同一串（只差空格/标点）"= 确定是同一部作品，不受短查询保护规则的限制。
    //
    // 为什么必须在**短查询封顶之前**判这一条（2026-10-14 实测）：
    // 下面 substring 规则给 2 字查询封顶 0.75，那是为了防「巨人」误配
    // 「…家畜以下の巨人の性奴○…」这类**片段**命中。但同一条封顶也误伤了
    // **标题长度刚好等于查询**的情形 —— 本地作品名「亚人」，bangumi 候选「亜人」
    // （同一个 `亚`/`亜` 异体字，`normalize_title` 两边都折成「亚人」）；
    // 因为原文不同一，早返回的 `title_for_match == query_for_match` 判不到，
    // 落进 substring 分支被封到 0.75（< 0.9 采纳阈值）→ 整部漫画元数据全丢。
    // 实测：查「亚人」12 条候选全是 0.75、全部不达标；去掉封顶后「亜人」拿到 1.0 被采纳。
    //
    // 安全性：这里要求**两边 token 完全一致**（只忽略大小写/空格/标点），
    // 而不是"包含"。「巨人」对「進撃の巨人」依旧不满足本条件，短查询保护原样生效。
    if query_for_match == title_for_match
        || normalized_tokens_equal(query, &title)
        || normalized_tokens_equal(query_for_match, title_for_match)
    {
        return (1.0, "exact", false);
    }

    if title_for_match.starts_with(query_for_match) && title_len > query_len {
        // 衍生作/外传：查询「全职猎人」，候选「全职猎人：西索外传」。
        return ((title_score + 0.05).min(0.8), "prefix_extra", false);
    }
    if title_for_match.contains(query_for_match) {
        // 官方标题包含本地俗称，且俗称不在开头，例如
        // 「メイド教育。－没落貴族　瑠璃川椿－」包含「没落贵族瑠璃川椿」。
        //
        // 但**两字以内的查询不能靠"被包含"定案**：实测「進撃の巨人」的片段「巨人」
        // 把 DLsite 上一个恶搞本子（「…家畜以下の巨人の性奴○…」）打到 0.9 并自动采纳。
        // 这种短查询压到 0.75 以下，让人工来挑。
        let ratio = query_len as f32 / title_len.max(1) as f32;
        let score = (0.82 + 0.18 * ratio).max(title_score).min(0.9);
        if query_len < 3 {
            return (score.min(0.75), "substring", false);
        }
        return (score, "substring", true);
    }
    if query_for_match.contains(title_for_match)
        && title_len >= 4
        && title_len as f32 / query_len.max(1) as f32 >= 0.34
    {
        // 本地标题包含官方短标题，例如「一人之下 第1季」包含「一人之下」。
        //
        // 门槛必须卡死：只要求"包含"的话，一个 4 个字母的通用短词只要出现在
        // 长标题里就会被打到 0.9 分，直接越过自动采纳阈值 —— 真实事故：
        // 「Kanojo Face 女友的真實樣貌」被配成六本木綾的《Face》(bangumi 179746)，
        // 而那本其实是真白しらこ的《彼女フェイス》。
        // 比例不达标时不进入本分支，留给后面的汉字重合度规则。
        let ratio = title_len as f32 / query_len.max(1) as f32;
        return ((0.82 + 0.18 * ratio).max(title_score).min(0.9), "substring", true);
    }
    if query_len >= 4 {
        // 简繁/中日汉字混用：不要求完整包含，按汉字重合度 + 最长公共子串判断。
        let query_cjk: std::collections::HashSet<char> = query_for_match
            .chars()
            .filter(|ch| is_cjk_char(*ch))
            .collect();
        let title_cjk: std::collections::HashSet<char> = title_for_match
            .chars()
            .filter(|ch| is_cjk_char(*ch))
            .collect();
        if !query_cjk.is_empty() {
            let common = query_cjk.intersection(&title_cjk).count();
            let overlap = common as f32 / query_cjk.len() as f32;
            let common_substring =
                longest_common_substring_len(query_for_match, title_for_match);
            let substring_ratio = common_substring as f32 / query_len as f32;
            let distinctive =
                common_substring >= 4 || (common_substring >= 3 && substring_ratio <= 0.6);
            if common >= 3 && overlap >= 0.6 && distinctive {
                return ((0.82 + 0.18 * overlap).max(title_score).min(0.9), "substring", true);
            }
        }
    }
    (title_score, "fuzzy", false)
}

fn score_candidate(query_title: &str, candidate: &mut MetadataCandidate) {
    let query = normalize_title(query_title);
    if query.is_empty() {
        candidate.score = 0.0;
        return;
    }
    // 文件名里带编号（nhentai-617865 这种）时，渠道是按 ID 精确取的，
    // 属于"确定无疑"，不参与打分。
    if candidate.id_hit {
        candidate.match_kind = "id".to_string();
        candidate.score = 1.0;
        return;
    }
    if candidate.title.trim().is_empty() {
        candidate.score = 0.0;
        return;
    }

    let query_compact = compact(&query);
    // 错配 A 修在这里（COMIC BAVEL 2019年7月号）：双方都把括号里的版本/语言标记
    // 剥掉再归一化，仍然完全一致才是真·完全一致 → 1.0。
    // 必须先剥再 normalize_title——normalize_title 会滤掉 `[` `]` 却保留里面的字，
    // 剥晚了括号边界就没了。
    let query_edition_stripped = normalize_title(&normalize_edition_markers(query_title));
    // 主标题和原文名都要参与匹配：e-hentai / Kobo 这类源的主标题是罗马字或英译，
    // 真正含中文名的往往在 title_original（「メイド教育。－没落貴族　瑠璃川椿－」）。
    let mut best: Option<(f32, &'static str, bool)> = None;
    for raw in std::iter::once(candidate.title.as_str())
        .chain(candidate.title_original.as_deref())
    {
        let mut outcome = match_title(&query, &query_compact, raw);
        // 原始标题因为 `[中国翻訳] [無修正] [DL版]` 这类后缀被拉去
        // prefix_extra（封顶 0.8）/substring（封顶 0.9）时，剥掉后缀后的
        // "完全一致"仍然是最硬的证据，这里按 exact 1.0 处理。
        if !query_edition_stripped.is_empty() {
            let title_edition_stripped = normalize_title(&normalize_edition_markers(raw));
            if !title_edition_stripped.is_empty()
                && title_edition_stripped == query_edition_stripped
            {
                outcome = (1.0, "exact", false);
            }
        }
        if best.map(|(score, _, _)| outcome.0 > score).unwrap_or(true) {
            best = Some(outcome);
        }
    }
    let (mut score, mut kind, alias) = best.unwrap_or((0.0, "fuzzy", false));

    // 渠道自己报的"alias 命中"（例如 Bangumi 别名列表里对上了）算高置信 ——
    // **但只在底层标题匹配本身就说得通时才抬分**（2026-10-14）。
    //
    // 原来的写法是无条件 `score.max(0.98)`，这会**穿透上面所有保护规则**：
    // 实测查 2 字作品名「亚人」时，bangumi 把一堆日本插画技法书
    // （「キャラクターの種族」这类别名里含「亚人」二字）标成 alias 命中，
    // 于是 12 条全部被抬到 0.9、全部并列、`titles_related` 判成"说不清"→ 一条都不采纳。
    //
    // 短查询（<3 字）本来就是弱证据，别名命中更不该无条件穿透：
    // 2 字查询的底层匹配既要过封顶、又要真的包含该查询串，才认这个别名。
    let query_chars = query.chars().count();
    let short_query = query_chars < 3;
    let alias_floor_ok = if short_query {
        // 短查询：底层必须是"标题里确实含有这个查询串"的 substring/prefix/exact，
        // 不能是只靠几个共同汉字凑出来的 fuzzy，也不能是只剩一丁点命中的弱 substring。
        matches!(kind, "exact" | "prefix_extra" | "substring")
            && score >= 0.70
            && title_for_alias_check(&query, candidate)
    } else {
        score >= 0.50
    };
    if candidate.matched_alias && kind != "exact" {
        if alias_floor_ok {
            score = score.max(0.98);
            kind = "alias";
        } else {
            // 别名标记站不住脚：保留底层分数，并按"不确定"记录，让人工挑。
            candidate.matched_alias = false;
        }
    } else if alias {
        candidate.matched_alias = true;
    }

    candidate.match_kind = kind.to_string();
    candidate.score = score.min(1.0);
}

/// 别名可信度复核（短查询专用）：候选的标题或原文名里**确实含有**这个查询串。
///
/// 用来挡住"别名列表里偶然含了同一两个字"的假别名命中 ——
/// 实测反例：查「亚人」，bangumi 的插画技法书别名里带「亚人」二字就被标成 alias 命中。
fn title_for_alias_check(query: &str, candidate: &MetadataCandidate) -> bool {
    let needle = normalize_title(query);
    if needle.is_empty() {
        return false;
    }
    std::iter::once(candidate.title.as_str())
        .chain(candidate.title_original.as_deref())
        .any(|raw| normalize_title(raw).contains(&needle))
}

fn apply_category_bonus(query: &MetadataQuery, candidate: &mut MetadataCandidate) {    let Some(media_type) = candidate.media_type.as_deref() else {
        return;
    };
    let is_manga = media_type.contains("漫画");
    let is_novel = media_type.contains("小说");
    if query.category == "manga" {
        if is_manga {
            candidate.score = (candidate.score + 0.12).min(1.0);
        } else if is_novel {
            candidate.score = (candidate.score - 0.18).max(0.0);
        }
    } else if query.category == "novel" {
        if is_novel {
            candidate.score = (candidate.score + 0.12).min(1.0);
        } else if is_manga {
            candidate.score = (candidate.score - 0.18).max(0.0);
        }
    }
}

/// 排序：分数优先，同分看信息丰满度。
/// 不针对任何源做特殊加权——e-hentai 和 nhentai 谁的数据更全就用谁。
fn dedupe_and_sort(mut candidates: Vec<MetadataCandidate>) -> Vec<MetadataCandidate> {
    candidates.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| candidate_richness(b).cmp(&candidate_richness(a)))
    });
    let mut seen = std::collections::HashSet::new();
    candidates
        .into_iter()
        .filter(|candidate| seen.insert(normalize_title(&candidate.title)))
        .collect()
}

/// 自动补全用的高置信度匹配：
/// - 最高分至少 0.85
/// - 与第二名拉开至少 0.15
/// - 媒体类型和导入分类不冲突
/// 候选信息的"丰满度"：字段越全越值得采纳。分数并列时用它挑一个。
fn candidate_richness(candidate: &MetadataCandidate) -> usize {
    let mut score = 0;
    if candidate.author.as_ref().is_some_and(|v| !v.trim().is_empty()) {
        score += 2;
    }
    if candidate.artist.as_ref().is_some_and(|v| !v.trim().is_empty()) {
        score += 1;
    }
    if candidate
        .description
        .as_ref()
        .is_some_and(|v| v.trim().chars().count() >= 20)
    {
        score += 2;
    }
    if candidate.year.is_some() {
        score += 1;
    }
    if candidate
        .publisher
        .as_ref()
        .is_some_and(|v| !v.trim().is_empty())
    {
        score += 1;
    }
    if candidate
        .cover_url
        .as_ref()
        .is_some_and(|v| !v.trim().is_empty())
    {
        score += 1;
    }
    if candidate
        .title_original
        .as_ref()
        .is_some_and(|v| !v.trim().is_empty())
    {
        score += 1;
    }
    if !candidate.genres.is_empty() {
        score += 1;
    }
    score
}

/// 成人向 / 同人志源名单（**唯一一份**，成员与顺序不变：
/// ehentai / nhentai / dlsite / melonbooks）。
///
/// 以前这条名单在 core 里抄了两份、还包成两个函数：
/// * `is_nsfw_source`：同人志 / 成人商店源上的条目一律标着 nsfw，但它们**也会收录
///   恶搞、改编同名作品**——实测拿「進撃の巨人」去查，DLsite 上一个恶搞本子
///   （系列信息里带着原作的题名）被当成正篇采纳了。所以"作品本身没有 R18 标记"时，
///   不允许这些源定案（`best_match_filtered` 用）。
/// * `is_nsfw_focus_source`：R18 作品的**第一批源**（e-hentai + nhentai 同人志数据最全，
///   外加开了开关的 DLsite / Melonbooks —— 商业成人作品唯一的正经来源），`lookup` 调度用。
/// 两份名单一字不差却各写各的，改一处忘一处就会漂移；合并成一份常量。
/// 注意：注册表里的 `adult_store` / `nsfw_only` 是"要不要发请求"的开关，与此处
/// "允不允许定案 / 谁是首批"是两回事，保持原样。
pub const ADULT_SOURCES: [&str; 4] = ["ehentai", "nhentai", "dlsite", "melonbooks"];

/// 是否成人向源：`best_match_filtered` 用它拦"非 R18 作品被成人源定案"，
/// `lookup` 调度用它挑 R18 作品的第一批源。
pub fn is_adult_source(provider: &str) -> bool {
    ADULT_SOURCES.contains(&provider)
}

/// `best_match` 的带过滤版本：`allow_nsfw = false` 时排除同人/成人商店源的候选。
/// 应用的查询会传 `query.nsfw_hint`，普通漫画就不会被恶搞本子顶掉了。
pub fn best_match_filtered(
    candidates: &[MetadataCandidate],
    category: &str,
    allow_nsfw: bool,
) -> Option<MetadataCandidate> {
    if allow_nsfw {
        return best_match(candidates, category);
    }
    let filtered: Vec<MetadataCandidate> = candidates
        .iter()
        .filter(|candidate| !candidate.nsfw || !is_adult_source(&candidate.provider))
        .cloned()
        .collect();
    if filtered.is_empty() {
        // 只剩同人源有结果时也不硬塞：宁可让人工挑。
        return None;
    }
    best_match(&filtered, category)
}

/// 分数并列导致 `best_match` 放弃时的兜底：**标题（含原文名/别名）与查询完全一致**的那条
/// 直接定案。
///
/// 真实场景：查「進撃の巨人」，MangaDex 给 "Attack on Titan"、Bangumi 给「进击的巨人」，
/// 两条都是 1.000，但中英标题互不包含 → `titles_related` 判成"不确定"，一个都不采纳。
/// 而"本地标题 == 官方标题"本身就是最强的信号，比让用户手动选强。
pub fn exact_title_fallback(
    candidates: &[MetadataCandidate],
    query_title: &str,
    min_score: f32,
) -> Option<MetadataCandidate> {
    let wanted = normalize_title(query_title);
    if wanted.is_empty() {
        return None;
    }
    candidates
        .iter()
        .filter(|candidate| candidate.score >= min_score)
        .find(|candidate| {
            candidate_title_variants(candidate)
                .iter()
                .any(|title| title == &wanted)
        })
        .cloned()
}

pub fn best_match(candidates: &[MetadataCandidate], category: &str) -> Option<MetadataCandidate> {
    let top = candidates.first()?;
    if top.score < 0.85 {
        return None;
    }

    // ID 命中就是确定性匹配（用户搜的就是这一本），不再参与后续打分评选，
    // 否则会被"字段更多"的其它源在 richness 上反超。
    if top.match_kind.as_str() == "id" {
        return Some(top.clone());
    }

    // 分数接近时先看"是不是同一个作品"。
    //
    // 旧逻辑只要与第二名差距 < 0.15 就直接放弃，把"多家互相印证"误判成了
    // "不确定"。真实例子：《女友的真實樣貌》同时被 bangumi(454546) /
    // kobo(C-o10dilLDesQYIXmSuIeg) / mangaupdates 命中，三家都是 0.9 ——
    // 旧逻辑一个都不采纳，书就一直没元数据。
    //
    // 判定只看第二名：第二名跟第一名能互相印证（标题/原文名/别名），
    // 就认为是"同一个作品被多个源证实"，继续往下挑；否则仍然放弃
    // （宁缺勿滥：分数咬得紧但明显不是同一本的，一个都不用）。
    let top_variants = candidate_title_variants(top);
    let mut group: Vec<&MetadataCandidate> = vec![top];
    if let Some(second) = candidates.get(1) {
        if top.score - second.score < 0.15 {
            // 同一个源自己给出、并且都被源标记成"别名级命中"的多条结果，
            // 视为同一部作品的多个版本（e-hentai 上同一本子常有多个汉化版：
            // 「… Maid Kyouiku. 9 …[种植园汉化组]」和「… Maid Kyouiku. …[泥土個人翻譯]」,
            // 标题里只有汉化组名不同，靠汉字重合度是判不出"相关"的）。
            let same_provider_alias = top.provider == second.provider
                && top.matched_alias
                && second.matched_alias;
            if !same_provider_alias
                && !titles_related(&top_variants, &candidate_title_variants(second))
            {
                return None;
            }
            group.push(second);
            // 其余"分数也咬得紧、并且和第一名相关"的源一起纳入评选，
            // 挑不出错的那些（标题对不上但确实是同一本的，比如英文译名，
            // 不参与评选但也不影响结论）。
            for other in candidates.iter().skip(2) {
                if top.score - other.score >= 0.15 {
                    break;
                }
                if titles_related(&top_variants, &candidate_title_variants(other)) {
                    group.push(other);
                }
            }
        }
    }

    // 在这个"同一个作品"的分组里，过滤类别不符的，然后**先比分数、再比信息丰满度**。
    //
    // 错配 B（没落贵族瑠璃川椿）修在这里：e-hentai 两条 1.000、nhentai 一条 0.900，
    // 三条分差 < 0.15 进同一组后，旧逻辑完全按 richness 选，而 e-hentai 那条常缺
    // 封面/日文原名（详情页抓取慢）→ 字段少的 0.9 反而反超 1.0。
    // 分数完全相同时才看 richness；仍相同则保留先入组者（不 sort，保持原有稳定性）。
    let mut best: Option<&MetadataCandidate> = None;
    for candidate in group {
        if let Some(media_type) = candidate.media_type.as_deref() {
            let is_manga = media_type.contains("漫画");
            let is_novel = media_type.contains("小说");
            if category == "manga" && is_novel {
                continue;
            }
            if category == "novel" && is_manga {
                continue;
            }
        }
        let better = match best {
            None => true,
            Some(current) => match candidate.score.partial_cmp(&current.score) {
                Some(std::cmp::Ordering::Greater) => true,
                Some(std::cmp::Ordering::Equal) => {
                    candidate_richness(candidate) > candidate_richness(current)
                }
                // 分数更低（或 NaN 这种不可比）时不换人。
                _ => false,
            },
        };
        if better {
            best = Some(candidate);
        }
    }
    best.cloned()
}

fn candidate_title_variants(candidate: &MetadataCandidate) -> Vec<String> {
    let mut titles = vec![candidate.title.clone()];
    if let Some(original) = &candidate.title_original {
        titles.push(original.clone());
    }
    titles.extend(candidate.alt_titles.iter().cloned());
    titles
        .into_iter()
        .map(|title| normalize_title(&title))
        .filter(|title| !title.is_empty())
        .collect()
}

fn titles_related(left_titles: &[String], right_titles: &[String]) -> bool {
    for left in left_titles {
        for right in right_titles {
            if left == right || left.contains(right) || right.contains(left) {
                return true;
            }
            let left_cjk: std::collections::HashSet<char> =
                left.chars().filter(|ch| is_cjk_char(*ch)).collect();
            let right_cjk: std::collections::HashSet<char> =
                right.chars().filter(|ch| is_cjk_char(*ch)).collect();
            if left_cjk.len() >= 3 && right_cjk.len() >= 3 {
                let common = left_cjk.intersection(&right_cjk).count();
                let smaller = left_cjk.len().min(right_cjk.len());
                if common >= 3 && common as f32 / smaller as f32 >= 0.6 {
                    return true;
                }
            }
        }
    }
    false
}

/// 用同一轮搜索结果里的其他数据源补齐缺失字段。
/// 典型场景：Bangumi 有正确条目但详情被锁，MangaDex 能提供作者/R18 标记。
pub fn enrich_candidate(
    mut best: MetadataCandidate,
    candidates: &[MetadataCandidate],
) -> MetadataCandidate {
    let best_titles = candidate_title_variants(&best);
    for candidate in candidates {
        if candidate.provider == best.provider && candidate.provider_id == best.provider_id {
            continue;
        }
        let other_titles = candidate_title_variants(candidate);
        if !titles_related(&best_titles, &other_titles) {
            continue;
        }
        if best.author.is_none() {
            best.author = candidate.author.clone();
        }
        if best.artist.is_none() {
            // ⚠️ 「一个人干两个活」的源**不能**拿来补 artist。
            //
            // 真实事故（work 218《人形之国》）：mangadex 的 credit 里 author 与 artist
            // 是同一个人（两边都是 `Nihei Tsutomu`），作者最后由 bangumi 给了日文名
            // `弐瓶勉`，而这个 Roman 写法被塞进了 `artist` —— 结果 author / artist
            // 是同一个人被拆成两半（简繁、罗马字各一份），库里看就像有两位作者。
            //
            // 判据是"宁可留空，也不要错"：这里留空，用户要的话在候选列表里自己挑。
            // 注意只在**作者已经有值**时才这么判 —— 作者也是从同一个 credit 来的话，
            // 那个名字会留在 author 上（下面的收口会保证 artist 不再重复它）。
            if credit_is_one_person(candidate) && best.author.is_some() {
                best.artist_duplicates_author = true;
            } else {
                best.artist = candidate.artist.clone();
            }
        }
        if best.description.is_none() {
            best.description = candidate.description.clone();
        }
        if best.year.is_none() {
            best.year = candidate.year;
        }
        if best.cover_url.is_none() {
            best.cover_url = candidate.cover_url.clone();
        }
        if !best.nsfw && candidate.nsfw {
            best.nsfw = true;
        }
        if best.media_type.is_none() {
            best.media_type = candidate.media_type.clone();
        }
        if best.publisher.is_none() {
            best.publisher = candidate.publisher.clone();
        }
        if best.title_original.is_none() {
            best.title_original = candidate.title_original.clone();
        }
        for title in &candidate.alt_titles {
            if !best.alt_titles.iter().any(|existing| existing == title) {
                best.alt_titles.push(title.clone());
            }
        }
        for genre in &candidate.genres {
            if !best.genres.iter().any(|existing| existing == genre) {
                best.genres.push(genre.clone());
            }
        }
    }
    // 收口：合并完之后再判一次"两个字段是不是同一个人"。
    //
    // 为什么要在最后再判（上面的补字段规则已经拦过一次）：补字段是按候选顺序来的，
    // 作者有可能**后到** —— 先拿 mangadex 的 `Nihei Tsutomu` 填了 artist，
    // 之后才发现 bangumi 有日文名。收口这一步保证无论先后，结果都一样：
    // 同一个人的话 author 留主名字、artist 留空。
    if let (Some(author), Some(artist)) = (best.author.clone(), best.artist.clone()) {
        if same_credit_person(&author, &artist) {
            best.artist = None;
            best.artist_duplicates_author = true;
        }
    }
    best
}

/// 两个名字是不是"同一个人" —— 只做**字符串层面能证明**的判定。
///
/// 折简繁 / 日文异体 + 忽略大小写、空格、标点：
/// * `弐瓶勉` 与 `贰瓶勉`（同一个人的日文写法与简体写法）
/// * `Nihei Tsutomu` 与 `nihei tsutomu`
/// * `講談社` 与 `讲谈社`
///
/// **不做罗马字 ↔ 汉字的音译猜测**：`弐瓶勉` 与 `Nihei Tsutomu` 是不是同一个人，
/// 从字符串上永远看不出来，只能靠"这两个值来自同一个 credit"这种外部证据
/// （见 [`enrich_candidate`] 与 [`credit_is_one_person`]）。靠猜会把真的两个人
/// （原作 A / 作画 B）并成一个 —— 那就是"错"，比留空更糟。
///
/// 已知覆盖不到的情形（**如实记下来，别以为这套判定是万能的**）：
/// 汉字音译之间也不算同一个人 —— work 1《全职猎人》的作者字段是 `冨樫義博`，
/// 而标签里有简体音译 `富坚义博`（`樫` → `坚` 是音译不是异体字转换，没法用字表折）。
/// 这类只能靠人工在候选列表里挑，见 `metadata::tags` 的模块文档。
pub fn same_credit_person(left: &str, right: &str) -> bool {
    let left = tags::comparison_key(left);
    let right = tags::comparison_key(right);
    !left.is_empty() && left == right
}

/// 这个候选自己的 credit 是不是"一个名字干两个活"：
/// `author` 与 `artist` 是同一个人（例如 mangadex 上自编自画的作者两边同名）。
fn credit_is_one_person(candidate: &MetadataCandidate) -> bool {
    match (candidate.author.as_deref(), candidate.artist.as_deref()) {
        (Some(author), Some(artist)) => same_credit_person(author, artist),
        _ => false,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeMetadata {
    pub volume_no: i64,
    pub title: String,
    pub subtitle: Option<String>,
    pub cover_url: Option<String>,
    pub provider: String,
    pub provider_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CharacterInfo {
    pub id: String,
    pub name: String,
    pub relation: Option<String>,
    pub image_url: Option<String>,
    /// 头像已经下载到本地时的文件路径。
    ///
    /// 界面**只显示本地文件**：在线图源的 CDN 常常连不通（实测 lain.bgm.tv
    /// 在桌面 WebView 里 10 秒后失败、Rust 侧 TLS 也失败），
    /// 所以抓到角色列表时就顺手把头像存到 `covers/people/<id>.jpg`。
    #[serde(default)]
    pub image_path: Option<String>,
}

fn parse_volume_title(title: &str, series_names: &[String]) -> Option<(i64, Option<String>)> {
    // 只接受「系列名 + 紧跟卷号标记」的标题，避免把外传/衍生作
    // （例如 ONE PIECE CHOPPER’s 1、ONE PIECE episode A (2)）当成主卷。
    let patterns = [
        r"[\s:：\-–—~・]*[（(]\s*(\d+)\s*[)）]\s*(.*)$",
        r"[\s:：\-–—~・]*第\s*(\d+)\s*[卷册巻]\s*(.*)$",
        r"[\s:：\-–—~・]*(?i:vol\.?)\s*(\d+)\s*(.*)$",
        r"[\s:：\-–—~・]*(?i:no\.?)\s*(\d+)\s*(.*)$",
        r"[\s:：\-–—~・]*(?i:v)\s*(\d+)\s*(.*)$",
    ];

    for series_name in series_names {
        let series_name = series_name.trim();
        if series_name.is_empty() {
            continue;
        }
        let Ok(prefix) = regex::Regex::new(&format!(
            r"(?i)^{}\s*",
            regex::escape(series_name)
        )) else {
            continue;
        };
        let Some(prefix_match) = prefix.find(title) else {
            continue;
        };
        let rest = &title[prefix_match.end()..];

        for pattern in patterns {
            let Ok(regex) = regex::Regex::new(&format!(r"^(?:{pattern})")) else {
                continue;
            };
            let Some(captures) = regex.captures(rest) else {
                continue;
            };
            let Ok(volume_no) = captures[1].parse::<i64>() else {
                continue;
            };
            let subtitle = captures
                .get(2)
                .map(|value| {
                    value
                        .as_str()
                        .trim()
                        .trim_start_matches(['（', '(', '）', ')', ' ', '-', '·'])
                        .trim()
                        .to_string()
                })
                .filter(|value| !value.is_empty());
            return Some((volume_no, subtitle));
        }

        // 少数条目标题只有「系列名 1」，不带括号/卷/Vol 标记。
        if let Ok(regex) = regex::Regex::new(r"^[\s:：\-–—~・]*(\d+)\s*$") {
            if let Some(captures) = regex.captures(rest) {
                if let Ok(volume_no) = captures[1].parse::<i64>() {
                    return Some((volume_no, None));
                }
            }
        }
    }

    None
}

/// 拉取 Bangumi 单条目的完整详情（作者、出版社等 infobox 字段）。
pub fn fetch_bangumi_subject_detail(
    query: &MetadataQuery,
    subject_id: &str,
) -> Result<MetadataCandidate> {
    let agent = agent(query.proxy.as_deref());
    let value = get_json(&agent, &format!("https://api.bgm.tv/v0/subjects/{subject_id}"))
        .context("Bangumi 条目详情请求失败")?;
    Ok(parse_bangumi_subject(&value, subject_id))
}

/// 把 `v0/subjects/{id}` 的响应转成候选。
///
/// 单独抽出来是为了**能离线测**：这里有一条完整的清洗链 ——
/// infobox 先给出"作品身份信息"（作者 / 出版社），`tags` 再拿它当黑名单洗题材。
/// 原来这段逻辑长在 `fetch_bangumi_subject_detail` 里，只能靠联网才发现洗错了。
///
/// ⚠️ 顺序是有讲究的：**infobox 必须解析在 genres 之前**。
/// bangumi 的用户会把「作者」`弐瓶勉`、「出版社」`講談社` 原样打成标签，
/// 清洗要靠这些值当黑名单（实测 work 218）；先洗再解析 infobox 等于没洗。
pub fn parse_bangumi_subject(value: &Value, subject_id: &str) -> MetadataCandidate {
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let name_cn = value
        .get("name_cn")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(&name)
        .to_string();

    let mut candidate = MetadataCandidate::new("bangumi", subject_id.to_string(), name_cn);
    candidate.title_original = Some(name);
    candidate.description = value
        .get("summary")
        .and_then(Value::as_str)
        .map(str::to_string);
    candidate.cover_url = value
        .get("images")
        .and_then(|images| images.get("large"))
        .and_then(Value::as_str)
        .map(normalize_work_cover_url);
    candidate.year = value
        .get("date")
        .and_then(Value::as_str)
        .and_then(|date| date.get(0..4))
        .and_then(|year| year.parse().ok());
    candidate.media_type = value
        .get("platform")
        .and_then(Value::as_str)
        .map(str::to_string);

    // infobox：作者 / 作画 / 出版社。
    //
    // 出版社要**落到 `candidate.publisher`**，不能只当清洗黑名单（2026 修订）：
    // 只当黑名单的话，`metadata_json` 里永远没有出版社，而写库时那一步"洗整串题材"
    // （见 `store::apply_metadata`）只能靠库里已存的身份信息 —— 实测 work 218 就是这样：
    // 候选这边洗掉了 `讲谈社`，但库里上一次存进去的 `讲谈社` / `講談社` 被并集
    // 重新留了下来，因为库里压根没人知道这部作品的出版社是哪家。
    // 落库之后，这一格下一轮就能自己洗掉。
    let mut publisher_from_infobox: Option<String> = None;
    if let Some(infobox) = value.get("infobox").and_then(Value::as_array) {
        for entry in infobox {
            let key = entry.get("key").and_then(Value::as_str).unwrap_or_default();
            let entry_value = entry.get("value");
            if key.contains("作者") || key.contains("原作") {
                candidate.author = infobox_value_string(entry_value);
            } else if key.contains("作画") || key.contains("插画") {
                candidate.artist = infobox_value_string(entry_value);
            } else if key.contains("出版社") {
                publisher_from_infobox = infobox_value_string(entry_value);
            }
        }
    }
    candidate.publisher = publisher_from_infobox.clone();

    // 题材：先洗后存（规则见 `metadata::tags`）。
    let context = tags::GenreContext::from_candidate(&candidate);
    candidate.genres = value
        .get("tags")
        .and_then(Value::as_array)
        .map(|raw_tags| tags::clean_bangumi_tags(raw_tags, &context))
        .unwrap_or_default();

    candidate.url = Some(format!("https://bgm.tv/subject/{subject_id}"));
    candidate.nsfw = value
        .get("nsfw")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    candidate.score = 1.0;
    candidate
}

/// 拉取 Bangumi 条目角色列表（主角优先），用于详情页人物图。
pub fn fetch_bangumi_characters(
    query: &MetadataQuery,
    subject_id: &str,
) -> Result<Vec<CharacterInfo>> {
    let agent = agent(query.proxy.as_deref());
    let value = get_json(
        &agent,
        &format!("https://api.bgm.tv/v0/subjects/{subject_id}/characters"),
    )
    .context("Bangumi 角色列表请求失败")?;
    let Some(items) = value.as_array() else {
        return Ok(Vec::new());
    };

    let mut characters = Vec::new();
    for item in items {
        let id = item
            .get("id")
            .and_then(Value::as_i64)
            .map(|value| value.to_string())
            .unwrap_or_default();
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        if name.is_empty() {
            continue;
        }
        let relation = item
            .get("relation")
            .and_then(Value::as_str)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let image_url = item
            .get("images")
            .and_then(|images| {
                images
                    .get("large")
                    .or_else(|| images.get("medium"))
                    .or_else(|| images.get("grid"))
                    .or_else(|| images.get("small"))
            })
            .and_then(Value::as_str)
            .map(normalize_character_image_url);
        characters.push(CharacterInfo {
            id,
            name,
            relation,
            image_url,
            image_path: None,
        });
    }

    characters.sort_by_key(|character| match character.relation.as_deref() {
        Some(relation) if relation.contains("主角") => 0,
        Some(relation) if relation.contains("配角") => 1,
        _ => 2,
    });
    Ok(characters)
}

/// 拉取 Bangumi 角色详情里的中文名（infobox 的「简体中文名」）。
pub fn fetch_bangumi_character_name_cn(
    query: &MetadataQuery,
    character_id: &str,
) -> Result<Option<String>> {
    let agent = agent(query.proxy.as_deref());
    let value = get_json(
        &agent,
        &format!("https://api.bgm.tv/v0/characters/{character_id}"),
    )
    .context("Bangumi 角色详情请求失败")?;
    let Some(infobox) = value.get("infobox").and_then(Value::as_array) else {
        return Ok(None);
    };

    let mut fallback: Option<String> = None;
    for entry in infobox {
        let key = entry.get("key").and_then(Value::as_str).unwrap_or_default();
        if !key.contains("中文名") {
            continue;
        }
        let Some(value) = entry.get("value") else {
            continue;
        };
        let text = match value {
            Value::String(text) => Some(text.clone()),
            Value::Array(items) => items
                .iter()
                .find_map(|item| item.get("v").and_then(Value::as_str))
                .map(str::to_string),
            _ => None,
        };
        let Some(text) = text.map(|text| text.trim().to_string()).filter(|text| !text.is_empty())
        else {
            continue;
        };
        if key.contains("简体") {
            return Ok(Some(text));
        }
        if fallback.is_none() {
            fallback = Some(text);
        }
    }
    Ok(fallback)
}

fn infobox_value_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => {
            let values: Vec<String> = items
                .iter()
                .filter_map(|item| item.get("v").and_then(Value::as_str))
                .map(str::to_string)
                .collect();
            if values.is_empty() {
                None
            } else {
                Some(values.join(" / "))
            }
        }
        _ => None,
    }
}

/// Bangumi 的「关联条目」接口会列出系列下的单行本，比全文搜索准确。
fn fetch_bangumi_relation_volumes(
    agent: &ureq::Agent,
    subject_id: &str,
    series_names: &[String],
) -> Result<Vec<VolumeMetadata>> {
    let value = get_json(
        agent,
        &format!("https://api.bgm.tv/v0/subjects/{subject_id}/subjects"),
    )
    .context("Bangumi 关联条目请求失败")?;
    let Some(items) = value.as_array() else {
        return Ok(Vec::new());
    };

    let mut volumes = Vec::new();
    for item in items {
        let relation = item
            .get("relation")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !relation.contains("单行本") {
            continue;
        }
        let provider_id = item
            .get("id")
            .and_then(Value::as_i64)
            .map(|id| id.to_string())
            .unwrap_or_default();
        if provider_id.is_empty() {
            continue;
        }

        let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
        let name_cn = item
            .get("name_cn")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let parsed = parse_volume_title(name_cn, series_names)
            .or_else(|| parse_volume_title(name, series_names));
        let Some((volume_no, subtitle)) = parsed else {
            continue;
        };

        let title = if name_cn.trim().is_empty() {
            name
        } else {
            name_cn
        };
        let cover_url = item
            .get("images")
            .and_then(|images| images.get("large"))
            .and_then(Value::as_str)
            .map(normalize_volume_cover_url);
        volumes.push(VolumeMetadata {
            volume_no,
            title: title.to_string(),
            subtitle,
            cover_url,
            provider: "bangumi".to_string(),
            provider_id,
        });
    }

    volumes.sort_by(|a, b| {
        a.volume_no
            .cmp(&b.volume_no)
            .then_with(|| b.cover_url.is_some().cmp(&a.cover_url.is_some()))
    });
    volumes.dedup_by_key(|volume| volume.volume_no);
    Ok(volumes)
}

/// 通过 Bangumi 系列条目 id 拉取各卷元数据（标题、卷号、封面）。
pub fn fetch_bangumi_volumes(
    query: &MetadataQuery,
    subject_id: &str,
) -> Result<Vec<VolumeMetadata>> {
    let agent = agent(query.proxy.as_deref());

    let detail = get_json(
        &agent,
        &format!("https://api.bgm.tv/v0/subjects/{subject_id}"),
    )
    .context("Bangumi 系列详情请求失败")?;

    let name = detail
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let name_cn = detail
        .get("name_cn")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    let mut terms = vec![name.clone(), name_cn.clone(), query.title.clone()];
    if let Some(infobox) = detail.get("infobox").and_then(Value::as_array) {
        for entry in infobox {
            let key = entry.get("key").and_then(Value::as_str).unwrap_or_default();
            if !key.contains("别名") {
                continue;
            }
            let Some(value) = entry.get("value") else {
                continue;
            };
            if let Some(items) = value.as_array() {
                for item in items {
                    if let Some(alias) = item.get("v").and_then(Value::as_str) {
                        terms.push(alias.to_string());
                    }
                }
            } else if let Some(alias) = value.as_str() {
                terms.push(alias.to_string());
            }
        }
    }
    terms.retain(|term| !term.trim().is_empty());
    terms.sort();
    terms.dedup();

    let series_names = terms.clone();

    // 优先使用官方「关联条目」中的单行本列表，避免把外传/衍生作混进来。
    if let Ok(relation_volumes) =
        fetch_bangumi_relation_volumes(&agent, subject_id, &series_names)
    {
        if !relation_volumes.is_empty() {
            return Ok(relation_volumes);
        }
    }

    let mut volumes = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for term in &terms {
        let mut search_query = query.clone();
        search_query.title = term.clone();
        let Ok(items) = search_bangumi_legacy_all(&agent, &search_query, 200) else {
            continue;
        };
        for item in items {
            let Some((volume_no, subtitle)) =
                parse_volume_title(&item.title, &series_names)
            else {
                continue;
            };
            let key = format!("{}:{volume_no}", item.provider_id);
            if !seen.insert(key) {
                continue;
            }
            volumes.push(VolumeMetadata {
                volume_no,
                title: item.title.clone(),
                subtitle,
                cover_url: item.cover_url.as_deref().map(normalize_volume_cover_url),
                provider: "bangumi".to_string(),
                provider_id: item.provider_id.clone(),
            });
        }
    }

    volumes.sort_by(|a, b| {
        a.volume_no
            .cmp(&b.volume_no)
            .then_with(|| b.cover_url.is_some().cmp(&a.cover_url.is_some()))
    });
    volumes.dedup_by_key(|volume| volume.volume_no);
    Ok(volumes)
}

fn push_title_variant(variants: &mut Vec<String>, original: &str, value: String) {
    let value = value.trim().to_string();
    if value.is_empty() || value == original || value.chars().count() < 2 {
        return;
    }
    if !variants.iter().any(|existing| existing == &value) {
        variants.push(value);
    }
}

static CHAPTER_MARKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\s:：\-–—~・]*第\s*\d+\s*[话話回章卷册巻冊]")
        .expect("chapter marker regex")
});

/// 生成搜索兜底用的标题片段：
/// 例如「没落贵族琉璃川椿」会生成「璃川椿」「川椿」，
/// 用来匹配「メイド教育。－没落貴族　瑠璃川椿－」这类简繁/中日混用的官方标题。
fn search_title_variants(title: &str) -> Vec<String> {
    let original = title.trim();
    if original.is_empty() {
        return Vec::new();
    }
    let mut variants = Vec::new();

    let parts: Vec<String> = original
        .split(|ch: char| {
            ch.is_whitespace()
                || "：:，,。.、/\\-—–_()（）[]【】".contains(ch)
        })
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect();
    for part in &parts {
        if part.chars().count() >= 3 {
            push_title_variant(&mut variants, original, part.clone());
        }
    }

    let cjk: String = original.chars().filter(|ch| is_cjk_char(*ch)).collect();
    if cjk.chars().count() >= 3 && cjk != original {
        push_title_variant(&mut variants, original, cjk.clone());
    }

    // 整名先试"另一种写法"：这是最省事又最常命中的一条。
    // 简繁两个方向都要试——「没落贵族」查得到、「沒落貴族」查不到，反过来也有。
    for alternative in [
        crate::zh::to_traditional(original),
        crate::zh::to_simplified(original),
    ] {
        if alternative != original {
            push_title_variant(&mut variants, original, alternative);
        }
    }

    // 分话/分卷文件（例如「没落贵族瑠璃川椿第1话」）先退回系列标题再搜，
    // 这样 MangaDex/Shikimori 等源才能把系列级的 NSFW/作者带回来。
    let stripped = CHAPTER_MARKER_RE.replace_all(original, "").trim().to_string();
    if stripped.chars().count() >= 2 {
        push_title_variant(&mut variants, original, stripped);
    }

    let cjk_chars: Vec<char> = cjk.chars().collect();
    // 只取 4/3 字后缀：2 字片段（「巨人」这类）搜出来的东西太泛，
    // 实测会把恶搞同人当成正篇。
    for length in [4usize, 3] {
        if cjk_chars.len() > length {
            let suffix: String = cjk_chars[cjk_chars.len() - length..].iter().collect();
            push_title_variant(&mut variants, original, suffix);
        }
    }

    // 每种写法都再补一份"另一种写法"的版本：
    // e-hentai 的标题在简繁之间不一致（「没落贵族」0 条、「沒落貴族」才可能命中，
    // 也有反过来的情况），片段同理。放在同一轮变体里，逐条试比只试原写法命中率高得多。
    let script_variants: Vec<String> = variants
        .iter()
        .flat_map(|variant| [crate::zh::to_traditional(variant), crate::zh::to_simplified(variant)])
        .collect();
    for variant in script_variants {
        push_title_variant(&mut variants, original, variant);
    }

    variants.truncate(6);
    variants
}

fn score_found(query: &MetadataQuery, candidates: &mut [MetadataCandidate]) {
    // 查询标题本身（归一化后），用来做"原名完全一致"的判定。
    let wanted = normalize_title(&query.title);
    for candidate in candidates.iter_mut() {
        if let Some(url) = candidate.cover_url.as_deref() {
            candidate.cover_url = Some(normalize_work_cover_url(url));
        }
        score_candidate(&query.title, candidate);
        apply_category_bonus(query, candidate);
        // **原名与查询标题完全一致 → 直接按 1.0 处理**。
        //
        // 为什么单列一条（2026-09-13 实测）：本地《COMIC BAVEL 2019年6月号 [中国翻訳] [無修正] [DL版]》
        // 在 nhentai 上有一条**原名一字不差**的中文版，但它的英文标题被改写过
        // （`COMIC BAVEL 2019-06 [Chinese] [Decensored] [Digital]`），打分只有 0.800 ✗
        // —— 低于采纳阈值，于是"明明有对应条目却匹配不上"。原名完全相同是比标题相似更硬的证据。
        if wanted.chars().count() >= 4 {
            if let Some(original) = candidate.title_original.as_deref() {
                if normalize_title(original) == wanted {
                    candidate.score = 1.0;
                    candidate.match_kind = "exact_original".to_string();
                }
            }
        }
        // 子串/衍生作不能因为题材加成冲到最高分，避免外传压过正篇。
        match candidate.match_kind.as_str() {
            "substring" => candidate.score = candidate.score.min(0.9),
            "prefix_extra" => candidate.score = candidate.score.min(0.8),
            _ => {}
        }
        // 两字以内的查询（多半是从标题里切出来的片段）永远不自动采纳：
        // 题材加成是在上面才加的，所以这一刀必须放在最后。
        if normalize_title(&query.title).chars().count() < 3 {
            candidate.score = candidate.score.min(0.75);
        }
    }
}

/// 页数一致性加分：候选自报的页数和本地页数接近 → 提分（差得远的不加分，交调用方的闸门剔除）。
///
/// 为什么需要（2026-09-13 实测）：
///   本地《COMIC BAVEL 2019年6月号》364 页，表站上**真正的整本杂志**（e-hentai
///   `COMIC BAVEL 2019-06 [Digital]`，**385 页**）只拿到 0.774 —— 低于 0.9 的采纳阈值 ✗；
///   而"另一本杂志靠『2019年6月号』撞日期"拿了 0.900 ✗。于是正确条目反而被压在阈值下。
/// 页数是最硬的判据，所以这里用它把对的候选抬上来。
pub fn boost_by_page_count(candidates: &mut [MetadataCandidate], expected_pages: i64) {
    if expected_pages <= 0 {
        return;
    }
    for candidate in candidates.iter_mut() {
        let Some(pages) = candidate.page_count.filter(|value| *value > 0) else {
            continue;
        };
        let diff = (pages - expected_pages).abs() as f64 / expected_pages as f64;
        let bonus = if diff <= 0.15 {
            0.18
        } else if diff <= 0.30 {
            0.08
        } else {
            0.0
        };
        if bonus > 0.0 {
            candidate.score = (candidate.score + bonus).min(1.0);
        }
    }
}

/// 页数合理性闸门：**本地是一本很厚的单册，却匹配到页数少得多的候选** → 判为不合理，剔除。
///
/// 实测事故（2026-09-12）：一本 364 页的《R18-COMIC BAVEL 2019年6月号》被匹配到
/// 一部 60 页的同人志 —— 匹配器当时完全不看页数，而"exact / 1.0"其实是拿**被改错的书名**
/// 自证出来的（先错、后自我确认）。有了这道闸，第一次错就会被挡住。
///
/// 门槛刻意保守，避免误伤：
/// * 只在**单册**作品上判断（多卷作品的本地页数是若干卷之和，比较无意义，调用方传 None）；
/// * 本地至少 150 页才算"厚"；
/// * 候选页数低于本地的 45% 才拦（同一部作品的再版/不同扫本页数会有小差异）；
/// * 候选**自报页数**时才判断，没页数的候选照旧放行。
///
/// 这段原在 Tauri 命令层（`wenman/src-tauri/src/metadata.rs`）；收口本轮搬进 core，
/// 阈值与规则一字未改 —— core 的采纳入口、示例脚本、桌面端三条链走的都是它。
pub fn candidate_pages_implausible(candidate: &MetadataCandidate, local_pages: Option<i64>) -> bool {
    let (Some(local), Some(candidate_pages)) = (local_pages, candidate.page_count) else {
        return false;
    };
    local >= 150 && candidate_pages > 0 && (candidate_pages as f64) < (local as f64) * 0.45
}

/// 把明显不合理的候选剔掉，再交给匹配器（这样它还能在剩下的候选里挑第二名）。
/// 规则/阈值/日志与原 Tauri 实现逐字一致，只是搬了个家。
pub fn screen_candidates(
    candidates: &[MetadataCandidate],
    local_pages: Option<i64>,
    query_title: &str,
) -> Vec<MetadataCandidate> {
    if local_pages.is_none() {
        // 多卷作品（本地页数是若干卷之和）或页数未知：页数比较无意义，整段跳过。
        return candidates.to_vec();
    }
    // 厚单册（≥150 页）额外一条：只靠"别名"命中、又**完全不自报页数**的候选不采纳。
    // 实测事故：364 页的杂志被一个 `match_kind=alias`、score=1.0、页数未知的同人志顶掉 ✗
    // —— 页数缺失让上面那条闸门无从下手，而别名命中本身只是"猜测"。
    let thick = local_pages.unwrap_or(0) >= 150;
    // "原名完全一致"是比页数更硬的证据：命中它的候选**豁免**"厚单册必须有页数"这条，
    // 否则会出现两头堵 —— 正确的中文版条目（原名一字不差、但源站不给页数）被筛掉 ✗，
    // 而带页数的同类条目又过不了采纳策略 ✗。
    //
    // 2026-09-15 修：这里判"完全一致"必须和 `score_candidate` 用同一套口径 ——
    // 先把 `[中国翻訳] [無修正] [DL版]` 这类版本后缀剥掉，再 `normalize_title`。
    // 沿用旧口径（不剥后缀）会误筛**单文件导入的整期杂志**：本地 364 页的
    // `COMIC BAVEL 2019年7月号`，候选标题 `COMIC BAVEL 2019年7月号 [中国翻訳] [無修正] [DL版]`
    // （源站不给页数，page_count=None）——其实是同一本，却因为"厚单册必须自报页数"被挡下 ✗。
    let wanted = normalize_title(&normalize_edition_markers(query_title));
    let exact_original = |candidate: &MetadataCandidate| {
        if wanted.chars().count() < 4 {
            return false;
        }
        if let Some(original) = candidate.title_original.as_deref() {
            if normalize_title(&normalize_edition_markers(original)) == wanted {
                return true;
            }
        }
        normalize_title(&normalize_edition_markers(&candidate.title)) == wanted
    };
    let kept: Vec<MetadataCandidate> = candidates
        .iter()
        .filter(|candidate| !candidate_pages_implausible(candidate, local_pages))
        // 厚单册只认"自报页数"的候选：364 页的文件，对应的条目不可能连页数都没有 ——
        // 没页数就没法证实，宁可不采纳也不要把别的书顶上来（这条踩了三轮才定下来 ✗）。
        .filter(|candidate| !thick || candidate.page_count.is_some() || exact_original(candidate))
        .cloned()
        .collect();
    if kept.len() != candidates.len() {
        eprintln!(
            "wenman: 页数合理性检查剔除了 {} 个候选（本地 {} 页）",
            candidates.len() - kept.len(),
            local_pages.unwrap_or(0)
        );
    }
    kept
}

/// 采纳策略：把四个调用点（自动补全 / 后台补全 / 封面修复 / 示例脚本）的差异
/// **显式参数化**，其余流程完全一致。
///
/// 背景：同一套"采纳"逻辑以前在 `wenman/src-tauri/src/metadata.rs` 抄了 3 份
/// （auto_enrich_metadata / enrich_one_work / refresh_work_covers）、示例脚本
/// 又手写 1 份，互不一致 —— 实测踩过"同一个候选走自动补全能采纳、走后台补全
/// 却不采纳"。差异只有下面这几个参数，别的流程不许再复制。
#[derive(Debug, Clone, Copy)]
pub struct AdoptionPolicy<'a> {
    /// 与候选比较的本地标题。
    pub query_title: &'a str,
    /// 导入分类（manga / novel）：媒体类型明显冲突的候选由 `best_match` 剔除。
    pub category: &'a str,
    /// 本地页数：`Some` 才上页数闸门并加页数分。多卷作品（本地页数是若干卷之和，
    /// 比较无意义）或页数未知时传 `None` —— 与旧 `screen_candidates` 在 `None` 时
    /// "原样返回"完全一致（等于无闸门、也不加分）。
    pub local_pages: Option<i64>,
    /// 是否允许成人/同人源定案，通常传 `query.nsfw_hint`。
    /// 注意：这层过滤只在 `best_match_filtered` 里生效；`exact_title_fallback`
    /// 一直是在**未过滤**的候选上跑的（既有行为，本轮不顺手改）。
    pub allow_nsfw: bool,
    /// 是否启用"Bangumi 标题与查询完全一致"的额外兜底。
    /// 原来只有 `auto_enrich_metadata` 与示例脚本有这条，`enrich_one_work` /
    /// `refresh_work_covers` 没有 —— 用参数保持各自现状，不"顺手统一"。
    pub bangumi_exact_fallback: bool,
}

/// 最终是哪条路径定的案（日志/调试用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdoptionPath {
    /// `best_match_filtered` 高置信度定案
    BestMatch,
    /// `exact_title_fallback`：标题（含原文名/别名）与查询完全一致
    ExactTitle,
    /// Bangumi 标题与查询完全一致（只有传了 `bangumi_exact_fallback: true` 的调用点才有）
    BangumiExact,
}

impl AdoptionPath {
    pub fn label(self) -> &'static str {
        match self {
            AdoptionPath::BestMatch => "best_match",
            AdoptionPath::ExactTitle => "exact_title",
            AdoptionPath::BangumiExact => "bangumi_exact",
        }
    }
}

/// 被采纳的候选 + 命中的路径。
#[derive(Debug, Clone)]
pub struct AdoptedCandidate {
    pub candidate: MetadataCandidate,
    pub via: AdoptionPath,
}

/// 采纳结果。
#[derive(Debug, Clone)]
pub struct AdoptionOutcome {
    /// 过完页数闸门、加完页数分的候选：调用方要拿它落库（record_candidate_options）
    /// 或报"最高分多少"，必须与旧 `screen_candidates` + `boost_by_page_count`
    /// 之后那一份**完全一致**。
    pub candidates: Vec<MetadataCandidate>,
    /// 最终采纳的候选；`None` = 没有达到采纳阈值（此时 `candidates` 仍可用来看最高分）。
    pub adopted: Option<AdoptedCandidate>,
}

/// **唯一的采纳入口**：四条采纳链全部走这里。
///
/// 流程（顺序与原实现逐字对齐，不许重排）：
/// 1. `screen_candidates`：页数硬闸门（含"厚单册必须自报页数"；本地页数未知则整段跳过）；
/// 2. `boost_by_page_count`：页数接近的加分（只有给了本地页数时才做）；
/// 3. `best_match_filtered`：高置信度定案（类别冲突 / NSFW 源过滤在它内部）；
/// 4. `exact_title_fallback(0.9)`：标题完全一致的兜底；
/// 5. 可选 `bangumi_exact_fallback`：Bangumi 标题与查询完全一致
///    （只在 3、4 都不中时试，且只有需要的调用点传 true）。
pub fn adopt_candidate(
    candidates: &[MetadataCandidate],
    policy: &AdoptionPolicy<'_>,
) -> AdoptionOutcome {
    let mut screened = screen_candidates(candidates, policy.local_pages, policy.query_title);
    if let Some(pages) = policy.local_pages {
        boost_by_page_count(&mut screened, pages);
    }
    let mut adopted = best_match_filtered(&screened, policy.category, policy.allow_nsfw)
        .filter(|candidate| !is_length_mismatch(candidate, policy.query_title))
        .map(|candidate| AdoptedCandidate {
            candidate,
            via: AdoptionPath::BestMatch,
        })
        .or_else(|| {
            exact_title_fallback(&screened, policy.query_title, 0.9).map(|candidate| {
                AdoptedCandidate {
                    candidate,
                    via: AdoptionPath::ExactTitle,
                }
            })
        });
    if adopted.is_none() && policy.bangumi_exact_fallback {
        // 与原实现逐字一致：这里的"完全一致"用未剥版本后缀的 normalize_title，
        // 别跟页数闸门豁免（上面已改成剥后缀）混为一谈。
        let wanted = normalize_title(policy.query_title);
        adopted = screened
            .iter()
            .find(|candidate| {
                candidate.provider == "bangumi"
                    && candidate.score >= 0.9
                    && normalize_title(&candidate.title) == wanted
            })
            .cloned()
            .map(|candidate| AdoptedCandidate {
                candidate,
                via: AdoptionPath::BangumiExact,
            });
    }
    AdoptionOutcome {
        candidates: screened,
        adopted,
    }
}

/// 查询串和候选标题之间的长度悬殊到"不可能是同一部作品"了吗？
///
/// # 为什么需要这条闸门（实测事故，2026-10-15，work 204「亚人」）
///
/// bangumi 把一堆**日本插画技法书**标成了「亚人」的别名命中
/// （它们的标题/别名里含「亜人」二字，被 bangumi 当成检索命中）。12 条全部
/// 落到 0.900，`best_match` 从这 12 条里**取了第一条**：
///
/// ```text
/// ✅ 采纳: [bangumi] アニメキャラクターの作画&デザインテクニック (0.900)   ← 插画技法书！
/// ```
///
/// **错配比留空糟糕得多**：留空只是没元数据，错配会把作者、简介、封面
/// 全写成一本不相干的书的，而且用户不容易发现。
///
/// # 为什么用"长度差"而不是"分数并列"
///
/// "分数并列就拒绝"会误伤好数据：已有测试
/// `best_match_accepts_corroborated_tie` 正是三家不同源互相印证
/// 《女友的真實樣貌》都是 0.9 的场景，**必须继续采纳**。
///
/// 而"2 个字的查询命中 52 个字的标题"是明确的坏数据。两者能干净区分：
///
/// | 场景 | 查询 | 标题 | 比例 | 判定 |
/// |---|---|---|---|---|
/// | 插画技法书（错配） | `亚人`(2) | `アニメキャラクター…`(52) | 0.04 | 拒绝 ✅ |
/// | 《女友的真實樣貌》（正确） | `女友的真實樣貌`(7) | `女友的真實樣貌`(7) | 1.00 | 通过 ✅ |
///
/// 这条思路抄自成熟做法：calibre 的 tie-breaker 里就用**长度比较**，
/// 而且带 5% 死区（`(cx+cy)/20`）避免"多几个字就算更优"的噪声。
///
/// ⚠️ 只对"查询被包含在标题里"的命中（`substring` / `prefix_extra`）生效：
/// * 精确匹配（`exact`）比例天然是 1.0，不受影响；
/// * `id` 命中是渠道按 ID 精确取的，属确定性证据，不受影响；
/// * `fuzzy` 命中不靠包含关系，也不受影响。
fn is_length_mismatch(candidate: &MetadataCandidate, query_title: &str) -> bool {
    if !matches!(candidate.match_kind.as_str(), "substring" | "prefix_extra") {
        return false;
    }
    let query_len = normalize_title(query_title).chars().count();
    if query_len == 0 {
        return false;
    }

    // ⚠️ **短查询（1~2 字）也要过这条闸门**，不能跳过。
    //
    // 我第一版在这里写了 `if query_len < 3 { return false; }`，理由是"短查询交给
    // 别的闸门处理"。结果**恰好放过了 work 204 那个错配** ——
    // 「亚人」正是 2 字查询，闸门对它完全不生效，插画技法书照样被采纳。
    // 短查询恰恰是最需要这条闸门的地方：查询越短，"标题里恰好含这几个字"的概率越高。

    // ⚠️ **要逐个变体算比例，不能只看最长的那个**。
    //
    // 实测教训（2026-10-15）：第一版取 `title_variants` 里**最长**的标题算比例，
    // 结果误伤了 `folds_simplified_and_traditional_before_matching` 那条测试 ——
    // e-hentai 的英文标题（`[Kyockchokyock (Kyockcho)] Maid Education. [Chinese]`
    // → 45 字）把比例拉到 0.178 被判 mismatch，而**真正匹配上的是日文原名**
    // （`メイド教育。-没落貴族 瑠璃川椿-` → 19 字，比例 0.53）。
    //
    // 所以只有**所有**变体都长度悬殊时，才算真的不可能是同一部作品。
    let variants = candidate_title_variants(candidate);
    let any_reasonable = variants.iter().any(|value| {
        let title_len = normalize_title(value).chars().count();
        if title_len == 0 {
            return false;
        }
        query_len as f32 / title_len as f32 >= MIN_QUERY_TITLE_RATIO
    });
    !any_reasonable
}

/// 查询串至少要占标题这么长的一部分，substring 命中才算"像同一部作品"。
///
/// 取 0.25：实测 `亚人`(2) vs `アニメキャラクターの作画&デザインテクニック`(52)
/// 比例 0.04 → 拒绝；而正常作品名即使带 `[中国翻訳] [DL版]` 这种后缀，
/// 比例也在 0.3 以上 → 放行。
const MIN_QUERY_TITLE_RATIO: f32 = 0.25;

fn best_score(candidates: &[MetadataCandidate]) -> f32 {
    candidates
        .iter()
        .map(|candidate| candidate.score)
        .fold(0.0_f32, f32::max)
}

type ProviderFn = fn(&ureq::Agent, &MetadataQuery) -> Result<Vec<MetadataCandidate>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProviderTier {
    Primary,
    Secondary,
}

#[derive(Debug, Clone, Copy)]
struct ProviderSpec {
    name: &'static str,
    run: ProviderFn,
    tier: ProviderTier,
    categories: &'static [&'static str],
    /// 主源置信度足够、但缺少作者/简介时也值得作为补充源运行。
    enrichment: bool,
    /// 成人向商店源：只有用户显式开启 enable_adult_stores 才会参与查询。
    adult_store: bool,
    /// 同人志渠道：只在作品已知是 R18 时才查（见 MetadataQuery::nsfw_hint）。
    nsfw_only: bool,
    /// 允许 `run_provider` 用标题片段再搜几轮。
    /// 大多是 3 轮；e-hentai 自己就会按"全名 → 独特片段 → 画师"选词，
    /// 再叠一层重试只会把整轮查询拖到几分钟（实测 178 秒）。
    variant_budget: usize,
}

/// provider 注册表：新增数据源时只改这里，lookup 会自动按类别/层级调度。
const PROVIDER_REGISTRY: &[ProviderSpec] = &[
    ProviderSpec {
        name: "bangumi",
        run: search_bangumi,
        tier: ProviderTier::Primary,
        categories: &["manga", "novel"],
        enrichment: false,
        adult_store: false,
        variant_budget: 3,
        nsfw_only: false,
    },
    ProviderSpec {
        name: "mangadex",
        run: search_mangadex,
        tier: ProviderTier::Primary,
        categories: &["manga"],
        enrichment: false,
        adult_store: false,
        variant_budget: 3,
        nsfw_only: false,
    },
    ProviderSpec {
        name: "anilist",
        run: search_anilist,
        tier: ProviderTier::Primary,
        categories: &["manga", "novel"],
        enrichment: false,
        adult_store: false,
        variant_budget: 3,
        nsfw_only: false,
    },
    ProviderSpec {
        name: "jikan",
        run: search_jikan,
        tier: ProviderTier::Primary,
        categories: &["manga"],
        enrichment: false,
        adult_store: false,
        variant_budget: 3,
        nsfw_only: false,
    },
    ProviderSpec {
        name: "google_books",
        run: search_google_books,
        tier: ProviderTier::Primary,
        categories: &["novel"],
        enrichment: false,
        adult_store: false,
        variant_budget: 3,
        nsfw_only: false,
    },
    ProviderSpec {
        name: "mangaupdates",
        run: search_mangaupdates,
        tier: ProviderTier::Secondary,
        categories: &["manga"],
        enrichment: true,
        adult_store: false,
        variant_budget: 3,
        nsfw_only: false,
    },
    ProviderSpec {
        name: "shikimori",
        run: search_shikimori,
        tier: ProviderTier::Secondary,
        categories: &["manga"],
        enrichment: true,
        adult_store: false,
        variant_budget: 3,
        nsfw_only: false,
    },
    ProviderSpec {
        name: "kitsu",
        run: search_kitsu,
        tier: ProviderTier::Secondary,
        categories: &["manga"],
        enrichment: false,
        adult_store: false,
        variant_budget: 3,
        nsfw_only: false,
    },
    ProviderSpec {
        name: "openlibrary",
        run: search_openlibrary,
        tier: ProviderTier::Secondary,
        categories: &["manga", "novel"],
        enrichment: false,
        adult_store: false,
        variant_budget: 3,
        nsfw_only: false,
    },
    ProviderSpec {
        name: "ndl",
        run: search_ndl,
        tier: ProviderTier::Secondary,
        categories: &["manga", "novel"],
        enrichment: false,
        adult_store: false,
        variant_budget: 3,
        nsfw_only: false,
    },
    ProviderSpec {
        name: "nhentai",
        run: search_nhentai,
        tier: ProviderTier::Primary,
        categories: &["manga"],
        enrichment: true,
        adult_store: false,
        variant_budget: 3,
        nsfw_only: true,
    },
    ProviderSpec {
        name: "ehentai",
        run: search_ehentai,
        tier: ProviderTier::Primary,
        categories: &["manga"],
        enrichment: true,
        adult_store: false,
        variant_budget: 0,
        nsfw_only: true,
    },
    ProviderSpec {
        name: "kobo",
        run: search_kobo,
        tier: ProviderTier::Primary,
        categories: &["manga", "novel"],
        enrichment: true,
        adult_store: false,
        variant_budget: 3,
        nsfw_only: false,
    },
    ProviderSpec {
        name: "dlsite",
        run: search_dlsite,
        tier: ProviderTier::Primary,
        categories: &["manga", "novel"],
        enrichment: false,
        adult_store: true,
        variant_budget: 3,
        nsfw_only: false,
    },
    ProviderSpec {
        name: "melonbooks",
        run: search_melonbooks,
        tier: ProviderTier::Primary,
        categories: &["manga", "novel"],
        enrichment: false,
        adult_store: true,
        variant_budget: 3,
        nsfw_only: false,
    },
];

/// 本子已经有作者 + 封面时，跳过"补简介"的第二批源。
///
/// 第二批（mangaupdates / shikimori / kitsu / openlibrary / ndl）是通用书目源，
/// 对本子帮助很小，却要再等 20~30 秒。用户的要求是"上传梳理顺畅、别卡死"，
/// 所以本子拿到关键字段就收工；普通漫画（非 R18）照旧走补全。
fn skip_secondary_enrichment(query: &MetadataQuery, result: &[MetadataCandidate]) -> bool {
    if !query.nsfw_hint {
        return false;
    }
    result
        .first()
        .map(|candidate| {
            // 编号命中是确定无疑的（文件名/商品页给的编号），不用再补简介。
            candidate.id_hit
                || (candidate.author.is_some() && candidate.cover_url.is_some())
        })
        .unwrap_or(false)
}

/// 用别名再搜一轮时只找这些源：它们认"名字"（中文/日文/罗马字）而且相对快，
/// 不会因为多查两个名字把整个导入链路拖长。
fn is_alias_friendly_source(name: &str) -> bool {
    matches!(name, "bangumi" | "mangadex" | "anilist" | "jikan")
}

fn provider_specs(
    category: &str,
    tier: ProviderTier,
    enable_adult_stores: bool,
    nsfw_hint: bool,
) -> Vec<ProviderSpec> {
    PROVIDER_REGISTRY
        .iter()
        .copied()
        .filter(|spec| spec.tier == tier)
        .filter(|spec| spec.categories.contains(&category))
        .filter(|spec| !spec.adult_store || enable_adult_stores)
        .filter(|spec| !spec.nsfw_only || nsfw_hint)
        .collect()
}

const PROVIDER_FAILURE_THRESHOLD: u32 = 2;
const PROVIDER_CIRCUIT_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Default)]
struct ProviderFailureState {
    failures: u32,
    open_until: Option<Instant>,
}

/// 进程内的 provider 熔断器：连续失败的源在短时间内直接跳过，
/// 避免每次查询都等待同一个已经挂掉的源（例如被墙的 AniList/Jikan）。
static PROVIDER_FAILURES: LazyLock<Mutex<HashMap<String, ProviderFailureState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn provider_circuit_key(name: &str, query: &MetadataQuery) -> String {
    format!(
        "{name}|{}",
        query.proxy.as_deref().unwrap_or("-").trim()
    )
}

fn provider_circuit_open(key: &str) -> bool {
    let Ok(mut states) = PROVIDER_FAILURES.lock() else {
        return false;
    };
    let Some(state) = states.get_mut(key) else {
        return false;
    };
    if let Some(open_until) = state.open_until {
        if Instant::now() < open_until {
            return true;
        }
        state.failures = 0;
        state.open_until = None;
    }
    false
}

fn provider_succeeded(key: &str) {
    if let Ok(mut states) = PROVIDER_FAILURES.lock() {
        states.remove(key);
    }
}

fn provider_failed(key: &str, name: &str) {
    let Ok(mut states) = PROVIDER_FAILURES.lock() else {
        return;
    };
    let state = states.entry(key.to_string()).or_default();
    state.failures = state.failures.saturating_add(1);
    if state.failures >= PROVIDER_FAILURE_THRESHOLD {
        state.open_until = Some(Instant::now() + PROVIDER_CIRCUIT_TTL);
        eprintln!(
            "[metadata] provider {name} 连续失败 {} 次，熔断 {:?}",
            state.failures, PROVIDER_CIRCUIT_TTL
        );
    }
}

fn run_provider(
    agent: &ureq::Agent,
    query: &MetadataQuery,
    name: &str,
    provider: ProviderFn,
    variant_budget: usize,
) -> Vec<MetadataCandidate> {
    let started = Instant::now();
    let circuit_key = provider_circuit_key(name, query);
    if provider_circuit_open(&circuit_key) {
        eprintln!("[metadata] provider {name} skipped (circuit open)");
        return Vec::new();
    }

    let (mut found, failed) = match provider(agent, query) {
        Ok(items) => {
            provider_succeeded(&circuit_key);
            (items, false)
        }
        Err(error) => {
            provider_failed(&circuit_key, name);
            eprintln!("[metadata] provider {name} failed: {error:#}");
            (Vec::new(), true)
        }
    };
    score_found(query, &mut found);

    // 全名搜不到高置信结果时，用标题片段再搜一轮，专门解决简繁/中日汉字差异。
    // 但整个 provider 失败时不再试变体，避免失败源把时间拖长。
    if !failed && variant_budget > 0 && best_score(&found) < 0.85 {
        for variant in search_title_variants(&query.title)
            .into_iter()
            .take(variant_budget)
        {
            let mut variant_query = query.clone();
            variant_query.title = variant.clone();
            match provider(agent, &variant_query) {
                Ok(mut extra) => {
                    score_found(query, &mut extra);
                    found.append(&mut extra);
                }
                Err(error) => {
                    eprintln!("[metadata] provider {name} variant {variant:?} failed: {error:#}");
                }
            }
            if best_score(&found) >= 0.85 {
                break;
            }
        }
    }

    eprintln!(
        "[metadata] provider {name} took {:?}, candidates={}",
        started.elapsed(),
        found.len()
    );
    found
}

fn dedupe_candidates(candidates: Vec<MetadataCandidate>) -> Vec<MetadataCandidate> {
    let mut result = dedupe_and_sort(candidates);
    result.truncate(12);
    result
}

/// 并行跑多个 provider，墙钟时间取最慢的那个，而不是累加。
fn run_providers_parallel(
    agent: &ureq::Agent,
    query: &MetadataQuery,
    providers: &[ProviderSpec],
) -> Vec<MetadataCandidate> {
    if providers.is_empty() {
        return Vec::new();
    }
    let mut results: Vec<Vec<MetadataCandidate>> = vec![Vec::new(); providers.len()];
    std::thread::scope(|scope| {
        let handles: Vec<_> = providers
            .iter()
            .map(|spec| {
                scope.spawn(move || {
                    run_provider(agent, query, spec.name, spec.run, spec.variant_budget)
                })
            })
            .collect();
        for (index, handle) in handles.into_iter().enumerate() {
            if let Ok(found) = handle.join() {
                results[index] = found;
            }
        }
    });
    results.into_iter().flatten().collect()
}

pub fn lookup(query: &MetadataQuery) -> Vec<MetadataCandidate> {
    let agent = agent(query.proxy.as_deref());

    // 第一批：稳定、覆盖面广的主源。正常漫画只用这批就够快。
    // 成人向商店源由注册表的 adult_store 标记控制，默认不参与。
    let primary = provider_specs(
        &query.category,
        ProviderTier::Primary,
        query.enable_adult_stores,
        query.nsfw_hint,
    );
    let secondary = provider_specs(
        &query.category,
        ProviderTier::Secondary,
        false,
        query.nsfw_hint,
    );

    // 本子：**先跑 e-hentai + nhentai** 这两家。
    // 用户定的规矩：本子的数据这两家最全、找得到的概率最大，
    // 所以让它们先跑；已经有高置信结果就早收工，不再白等其它源。
    // 首批只对 R18 作品存在。
    // 之前把它无条件当成首批，导致普通漫画只跑了成人商店源：实测查「進撃の巨人」，
    // DLsite 上一个恶搞本子拿 0.9 就"早收工"，bangumi/mangadex 这些正源根本没机会跑。
    let nsfw_focus: Vec<ProviderSpec> = if query.nsfw_hint {
        primary
            .iter()
            .copied()
            .filter(|spec| is_adult_source(spec.name))
            .collect()
    } else {
        Vec::new()
    };
    let rest: Vec<ProviderSpec> = primary
        .iter()
        .copied()
        .filter(|spec| !is_adult_source(spec.name))
        .collect();

    // 维基数据（别名 + 外部编号）与第一批**并行**查：它自己只要 5~6 秒，
    // 藏在其它源后面几乎不增加总耗时；只有低置信时才真的用它。
    // 本子不查（同人志在维基上没有条目，白等）。
    let (mut result, wiki) = std::thread::scope(|scope| {
        let wiki_handle = scope.spawn(|| {
            if query.nsfw_hint {
                None
            } else {
                crate::wiki::lookup(query)
            }
        });
        let first = dedupe_candidates(run_providers_parallel(&agent, query, &nsfw_focus));
        let wiki = wiki_handle.join().unwrap_or(None);
        (first, wiki)
    });

    if best_score(&result) < 0.85 {
        // 用维基数据给的其他名字再搜一轮，还有编号就直接精确取。
        if let Some(aliases) = wiki.as_ref() {
            let cheap: Vec<ProviderSpec> = rest
                .iter()
                .copied()
                .filter(|spec| is_alias_friendly_source(spec.name))
                .collect();
            for alias in aliases.names.iter().take(2) {
                let mut alias_query = query.clone();
                alias_query.title = alias.clone();
                result.extend(run_providers_parallel(&agent, &alias_query, &cheap));
            }
            if let Some(id) = aliases.id_for("bangumi") {
                if let Ok(mut candidate) = fetch_bangumi_subject_detail(query, id) {
                    // 编号命中和"文件名里带编号"同性质：确定无疑。
                    candidate.id_hit = true;
                    result.push(candidate);
                }
            }
            // 名字和编号本身也要**落到本地**：挂到分最高的候选上，
            // 应用元数据时会一起写进 wenman.db，随后随元数据同步包上传，
            // 手机端拿到的就是下载好的副本，不用再去在线查。
            if let Some(top) = result.first_mut() {
                for name in aliases.names.iter() {
                    let key = normalize_title(name);
                    if key.is_empty() {
                        continue;
                    }
                    if !top.alt_titles.iter().any(|existing| normalize_title(existing) == key) {
                        top.alt_titles.push(name.clone());
                    }
                }
            }
            result = dedupe_candidates(result);
        }
        result.extend(run_providers_parallel(&agent, query, &rest));
        result = dedupe_candidates(result);
    }

    let low_confidence = best_score(&result) < 0.85;
    let missing_fields = result
        .first()
        .map(|candidate| candidate.author.is_none() || candidate.description.is_none())
        .unwrap_or(true);

    if (low_confidence || missing_fields) && !skip_secondary_enrichment(query, &result) {
        // 已经找到高置信主源时，只补成人向覆盖好的两个源，避免每次都跑一大堆。
        let selected: Vec<ProviderSpec> = secondary
            .iter()
            .copied()
            .filter(|spec| low_confidence || spec.enrichment)
            .collect();
        let extra = run_providers_parallel(&agent, query, &selected);
        result.extend(extra);
        result = dedupe_candidates(result);
    }

    result
}

fn search_bangumi(agent: &ureq::Agent, query: &MetadataQuery) -> Result<Vec<MetadataCandidate>> {
    // v0 搜索会过滤/缺少部分 NSFW 条目，所以 legacy 结果也要合并进来，
    // 不能只在 v0 为空时才用 legacy。
    let mut out = Vec::new();
    match search_bangumi_v0(agent, query) {
        Ok(mut items) => out.append(&mut items),
        Err(error) => {
            eprintln!("[metadata] Bangumi v0 failed: {error:#}; trying legacy API");
        }
    }
    match search_bangumi_legacy(agent, query) {
        Ok(mut items) => out.append(&mut items),
        Err(error) => {
            eprintln!("[metadata] Bangumi legacy failed: {error:#}");
        }
    }

    // 中文俗称 → Bangumi 官方译名：例如 海贼王 → 航海王
    for alias in alias_variants(&query.title) {
        let mut alias_query = query.clone();
        alias_query.title = alias.clone();
        let Ok(mut items) = search_bangumi_legacy(agent, &alias_query) else {
            continue;
        };
        for item in items.iter_mut() {
            let alias_matches = normalize_title(&item.title) == normalize_title(&alias)
                || item
                    .title_original
                    .as_deref()
                    .map(|original| normalize_title(original) == normalize_title(&alias))
                    .unwrap_or(false);
            if alias_matches {
                item.matched_alias = true;
            }
        }
        out.append(&mut items);
    }

    Ok(out)
}

/// **轻量**的 Bangumi 搜索：只发 **1 个** HTTP 请求（legacy 端点）。
///
/// 专供新管线的「完全一致闸门」用。为什么不复用 [`search_bangumi`]：
/// 那个函数要发 **3+ 个串行请求**（v0 + legacy + 每个中文俗称再各一轮别名），
/// 实测单次约 **5.4 秒**；而只发 legacy 一个请求只要 **0.9~1.9 秒**。
///
/// 「完全一致」这一关根本不需要别名扩展 —— 别名是给"俗称对不上官方译名"用的，
/// 而这里要的是**字符串一模一样**（归一化后），多问几轮只会拖慢。
///
/// 注：v0 会**过滤掉部分 NSFW 条目**，所以命中不了时上层还会走完整的
/// [`search_bangumi`]（含 v0 + 别名）兜一次。
fn search_bangumi_legacy_exact(
    agent: &ureq::Agent,
    query: &MetadataQuery,
) -> Result<Vec<MetadataCandidate>> {
    search_bangumi_legacy(agent, query)
}

fn search_bangumi_v0(
    agent: &ureq::Agent,
    query: &MetadataQuery,
) -> Result<Vec<MetadataCandidate>> {    let body = json!({
        "keyword": query.title,
        "filter": { "type": [1] }
    });
    let mut request = agent
        .post("https://api.bgm.tv/v0/search/subjects")
        .set("Content-Type", "application/json");
    if let Some(token) = query
        .bangumi_token
        .as_deref()
        .filter(|token| !token.trim().is_empty())
    {
        request = request.set("Authorization", &format!("Bearer {token}"));
    }
    let response: Value = request
        .send_json(body)
        .context("Bangumi v0 请求失败")?
        .into_json()
        .context("Bangumi v0 返回不是 JSON")?;
    Ok(parse_bangumi(&response))
}

fn search_bangumi_legacy(
    agent: &ureq::Agent,
    query: &MetadataQuery,
) -> Result<Vec<MetadataCandidate>> {
    let url = format!(
        "https://api.bgm.tv/search/subject/{}",
        urlencoding::encode(&query.title)
    );
    let response: Value = agent
        .get(&url)
        .query("type", "1")
        .query("responseGroup", "large")
        .query("max_results", "50")
        .set("Accept", "application/json")
        .call()
        .context("Bangumi legacy 请求失败")?
        .into_json()
        .context("Bangumi legacy 返回不是 JSON")?;
    Ok(parse_bangumi_legacy(&response))
}

fn search_bangumi_legacy_all(
    agent: &ureq::Agent,
    query: &MetadataQuery,
    max_total: usize,
) -> Result<Vec<MetadataCandidate>> {
    let url = format!(
        "https://api.bgm.tv/search/subject/{}",
        urlencoding::encode(&query.title)
    );
    let page_size = 25usize;
    let mut start = 0usize;
    let mut all = Vec::new();

    loop {
        let response: Value = agent
            .get(&url)
            .query("type", "1")
            .query("responseGroup", "large")
            .query("max_results", &page_size.to_string())
            .query("start", &start.to_string())
            .set("Accept", "application/json")
            .call()
            .context("Bangumi legacy 分页请求失败")?
            .into_json()
            .context("Bangumi legacy 分页返回不是 JSON")?;

        let total = response
            .get("results")
            .and_then(Value::as_i64)
            .unwrap_or(0) as usize;
        let items = parse_bangumi_legacy(&response);
        if items.is_empty() {
            break;
        }
        all.extend(items);
        start += page_size;
        if start >= total || all.len() >= max_total {
            break;
        }
    }

    Ok(all)
}

pub fn parse_bangumi(response: &Value) -> Vec<MetadataCandidate> {
    let mut out = Vec::new();
    let Some(items) = response.get("data").and_then(Value::as_array) else {
        return out;
    };
    for item in items {
        let title = item
            .get("name_cn")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .or_else(|| item.get("name").and_then(Value::as_str))
            .unwrap_or_default()
            .to_string();
        if title.is_empty() {
            continue;
        }
        let provider_id = item
            .get("id")
            .map(|value| value.to_string())
            .unwrap_or_default();
        let mut candidate = MetadataCandidate::new("bangumi", provider_id.clone(), title);
        candidate.title_original = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.description = item
            .get("summary")
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.cover_url = item
            .get("images")
            .and_then(|images| images.get("large"))
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.year = item
            .get("date")
            .and_then(Value::as_str)
            .and_then(|date| date.get(0..4))
            .and_then(|year| year.parse().ok());
        // 题材：**先洗后截**。
        //
        // 原来是"取前 12 个"就完事，bangumi 的 tags 又是按票数**降序**给的 ——
        // 作者名（79 票）、年份（22 票）、出版社（14 票）这些垃圾票数最高，
        // 于是 12 个名额被它们占掉。先按 `metadata::tags` 的规则洗一遍再截，
        // 留下的 12 个才都是真题材。
        candidate.author = bangumi_infobox_value(item, &["作者", "原作", "作者名"]);
        candidate.artist = bangumi_infobox_value(item, &["作画", "插画", "イラスト"]);
        if let Some(raw_tags) = item.get("tags").and_then(Value::as_array) {
            let mut context = tags::GenreContext::from_candidate(&candidate);
            // 出版社同 `parse_bangumi_subject`：只用它当清洗黑名单，不顺手补字段。
            context.publisher = bangumi_infobox_value(item, &["出版社"]);
            let mut cleaned = tags::clean_bangumi_tags(raw_tags, &context);
            cleaned.truncate(12);
            candidate.genres = cleaned;
        }
        candidate.media_type = item
            .get("platform")
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.url = if provider_id.is_empty() {
            None
        } else {
            Some(format!("https://bgm.tv/subject/{provider_id}"))
        };
        candidate.nsfw = item
            .get("nsfw")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        out.push(candidate);
    }
    out
}

fn parse_bangumi_legacy(response: &Value) -> Vec<MetadataCandidate> {
    let mut out = Vec::new();
    let Some(items) = response.get("list").and_then(Value::as_array) else {
        return out;
    };
    for item in items {
        let title = item
            .get("name_cn")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .or_else(|| item.get("name").and_then(Value::as_str))
            .unwrap_or_default()
            .to_string();
        if title.is_empty() {
            continue;
        }
        let provider_id = item
            .get("id")
            .map(|value| value.to_string())
            .unwrap_or_default();
        let mut candidate = MetadataCandidate::new("bangumi", provider_id.clone(), title);
        candidate.title_original = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.description = item
            .get("summary")
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.cover_url = item
            .get("images")
            .and_then(|images| images.get("large"))
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.year = item
            .get("air_date")
            .and_then(Value::as_str)
            .and_then(|date| date.get(0..4))
            .and_then(|year| year.parse().ok());
        candidate.author = item
            .get("author")
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.media_type = item
            .get("platform")
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.url = if provider_id.is_empty() {
            None
        } else {
            Some(format!("https://bgm.tv/subject/{provider_id}"))
        };
        candidate.nsfw = item
            .get("nsfw")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        out.push(candidate);
    }
    out
}

fn bangumi_infobox_value(item: &Value, keys: &[&str]) -> Option<String> {
    let infobox = item.get("infobox")?.as_array()?;
    for entry in infobox {
        let key = entry.get("key").and_then(Value::as_str).unwrap_or_default();
        if !keys.iter().any(|candidate| key.contains(candidate)) {
            continue;
        }
        let value = entry.get("value")?;
        if let Some(text) = value.as_str() {
            return Some(text.to_string());
        }
        if let Some(items) = value.as_array() {
            let values: Vec<String> = items
                .iter()
                .filter_map(|item| item.get("v").and_then(Value::as_str))
                .map(str::to_string)
                .collect();
            if !values.is_empty() {
                return Some(values.join(" / "));
            }
        }
    }
    None
}

fn search_anilist(agent: &ureq::Agent, query: &MetadataQuery) -> Result<Vec<MetadataCandidate>> {
    let graphql = r#"
      query ($search: String) {
        Page(perPage: 6) {
          media(search: $search, type: MANGA) {
            id
            title { romaji english native }
            description(asHtml: false)
            startDate { year }
            coverImage { large }
            genres
            siteUrl
            staff(perPage: 6) {
              edges { role node { name { full } } }
            }
          }
        }
      }
    "#;
    let body = json!({ "query": graphql, "variables": { "search": query.title } });
    let response: Value = agent
        .post("https://graphql.anilist.co")
        .send_json(body)
        .context("AniList 请求失败")?
        .into_json()
        .context("AniList 返回不是 JSON")?;
    Ok(parse_anilist(&response))
}

pub fn parse_anilist(response: &Value) -> Vec<MetadataCandidate> {
    let mut out = Vec::new();
    let Some(items) = response
        .get("data")
        .and_then(|data| data.get("Page"))
        .and_then(|page| page.get("media"))
        .and_then(Value::as_array)
    else {
        return out;
    };
    for item in items {
        let titles = item.get("title");
        let title = titles
            .and_then(|value| value.get("english"))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .or_else(|| titles.and_then(|value| value.get("romaji")).and_then(Value::as_str))
            .or_else(|| titles.and_then(|value| value.get("native")).and_then(Value::as_str))
            .unwrap_or_default()
            .to_string();
        if title.is_empty() {
            continue;
        }
        let provider_id = item
            .get("id")
            .map(|value| value.to_string())
            .unwrap_or_default();
        let mut candidate = MetadataCandidate::new("anilist", provider_id.clone(), title);
        candidate.nsfw = item
            .get("isAdult")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        candidate.title_original = titles
            .and_then(|value| value.get("native"))
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.year = item
            .get("startDate")
            .and_then(|date| date.get("year"))
            .and_then(Value::as_i64)
            .map(|year| year as i32);
        candidate.cover_url = item
            .get("coverImage")
            .and_then(|cover| cover.get("large"))
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.genres = item
            .get("genres")
            .and_then(Value::as_array)
            .map(|genres| {
                genres
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        candidate.url = item
            .get("siteUrl")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(edges) = item
            .get("staff")
            .and_then(|staff| staff.get("edges"))
            .and_then(Value::as_array)
        {
            for edge in edges {
                let role = edge
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_lowercase();
                let name = edge
                    .get("node")
                    .and_then(|node| node.get("name"))
                    .and_then(|name| name.get("full"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let Some(name) = name else { continue };
                if candidate.author.is_none()
                    && (role.contains("story") || role.contains("original"))
                {
                    candidate.author = Some(name);
                } else if candidate.artist.is_none() && role.contains("art") {
                    candidate.artist = Some(name);
                }
            }
        }
        out.push(candidate);
    }
    out
}

fn search_jikan(agent: &ureq::Agent, query: &MetadataQuery) -> Result<Vec<MetadataCandidate>> {
    let response: Value = agent
        .get("https://api.jikan.moe/v4/manga")
        .query("q", &query.title)
        .query("limit", "6")
        .call()
        .context("Jikan 请求失败")?
        .into_json()
        .context("Jikan 返回不是 JSON")?;
    Ok(parse_jikan(&response))
}

pub fn parse_jikan(response: &Value) -> Vec<MetadataCandidate> {
    let mut out = Vec::new();
    let Some(items) = response.get("data").and_then(Value::as_array) else {
        return out;
    };
    for item in items {
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .or_else(|| item.get("title_english").and_then(Value::as_str))
            .or_else(|| item.get("title_japanese").and_then(Value::as_str))
            .unwrap_or_default()
            .to_string();
        if title.is_empty() {
            continue;
        }
        let provider_id = item
            .get("mal_id")
            .map(|value| value.to_string())
            .unwrap_or_default();
        let mut candidate = MetadataCandidate::new("jikan", provider_id, title);
        candidate.title_original = item
            .get("title_japanese")
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.description = item
            .get("synopsis")
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.year = item
            .get("published")
            .and_then(|published| published.get("prop"))
            .and_then(|prop| prop.get("from"))
            .and_then(|from| from.get("year"))
            .and_then(Value::as_i64)
            .map(|year| year as i32);
        candidate.cover_url = item
            .get("images")
            .and_then(|images| images.get("jpg"))
            .and_then(|jpg| jpg.get("large_image_url"))
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.url = item.get("url").and_then(Value::as_str).map(str::to_string);
        candidate.author = item
            .get("authors")
            .and_then(Value::as_array)
            .and_then(|authors| authors.first())
            .and_then(|author| author.get("name"))
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.genres = item
            .get("genres")
            .and_then(Value::as_array)
            .map(|genres| {
                genres
                    .iter()
                    .filter_map(|genre| genre.get("name").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        candidate.nsfw = item
            .get("rating")
            .and_then(Value::as_str)
            .map(|rating| {
                rating.contains("Rx") || rating.to_lowercase().contains("hentai")
            })
            .unwrap_or(false);
        out.push(candidate);
    }
    out
}

fn search_mangadex(agent: &ureq::Agent, query: &MetadataQuery) -> Result<Vec<MetadataCandidate>> {
    let response: Value = agent
        .get("https://api.mangadex.org/manga")
        .query("title", &query.title)
        .query("limit", "6")
        .query("includes[]", "cover_art")
        .query("includes[]", "author")
        .query("includes[]", "artist")
        .query("contentRating[]", "safe")
        .query("contentRating[]", "suggestive")
        .query("contentRating[]", "erotica")
        .query("contentRating[]", "pornographic")
        .call()
        .context("MangaDex 请求失败")?
        .into_json()
        .context("MangaDex 返回不是 JSON")?;
    Ok(parse_mangadex(&response))
}

/// 用标题找 MangaDex 作品 UUID，用于拉取章节 → 卷映射。
///
/// META-04：以前直接取搜索结果第一条并持久化，标题不符时会永久写错 ID。
/// 现在先按统一评分/置信阈值（≥0.85 且不存在无法互相印证的并列候选）筛选；
/// 首轮没有可靠结果时再试别名，仍没有就返回 None（宁缺勿滥）。
pub fn find_mangadex_id(query: &MetadataQuery) -> Result<Option<String>> {
    let agent = agent(query.proxy.as_deref());
    let candidates = search_mangadex(&agent, query)?;
    if let Some(id) = pick_confident_mangadex_id(query, candidates) {
        return Ok(Some(id));
    }
    for alias in alias_variants(&query.title) {
        let mut alias_query = query.clone();
        alias_query.title = alias;
        let candidates = search_mangadex(&agent, &alias_query)?;
        if let Some(id) = pick_confident_mangadex_id(&alias_query, candidates) {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

fn pick_confident_mangadex_id(
    query: &MetadataQuery,
    mut candidates: Vec<MetadataCandidate>,
) -> Option<String> {
    candidates.retain(|candidate| candidate.provider == "mangadex" && !candidate.provider_id.is_empty());
    if candidates.is_empty() {
        return None;
    }
    for candidate in &mut candidates {
        score_candidate(&query.title, candidate);
        apply_category_bonus(query, candidate);
    }
    let candidates = dedupe_and_sort(candidates);
    best_match(&candidates, &query.category).map(|candidate| candidate.provider_id)
}

/// 拉取 MangaDex 的章节 → 卷映射。
pub fn fetch_mangadex_chapter_map(
    query: &MetadataQuery,
    manga_id: &str,
) -> Result<Vec<crate::volume_map::ChapterMapping>> {
    let agent = agent(query.proxy.as_deref());
    let url = format!(
        "https://api.mangadex.org/manga/{manga_id}/aggregate?translatedLanguage%5B%5D=zh&translatedLanguage%5B%5D=en&translatedLanguage%5B%5D=ja"
    );
    let value = get_json(&agent, &url).context("MangaDex 章节映射请求失败")?;
    let Some(volumes) = value.get("volumes").and_then(Value::as_object) else {
        return Ok(Vec::new());
    };

    let mut mappings: Vec<crate::volume_map::ChapterMapping> = Vec::new();
    let mut seen = std::collections::HashMap::<String, usize>::new();
    for (volume_key, volume_value) in volumes {
        let volume_no = if volume_key.eq_ignore_ascii_case("none") {
            None
        } else {
            volume_key.parse::<i64>().ok()
        };
        let Some(chapters) = volume_value.get("chapters").and_then(Value::as_object) else {
            continue;
        };
        for (chapter_key, chapter_value) in chapters {
            let Ok(chapter_no) = chapter_key.parse::<f64>() else {
                continue;
            };
            let key = format!("{chapter_no}");
            if let Some(existing_index) = seen.get(&key).copied() {
                // 同一话同时出现在卷和 none 里时，优先保留有卷号的映射。
                if volume_no.is_some() && mappings[existing_index].volume_no.is_none() {
                    mappings[existing_index].volume_no = volume_no;
                }
                continue;
            }
            seen.insert(key, mappings.len());
            let title = chapter_value
                .get("title")
                .and_then(Value::as_str)
                .filter(|title| !title.trim().is_empty())
                .map(str::to_string);
            mappings.push(crate::volume_map::ChapterMapping {
                volume_no,
                chapter_no,
                title,
                provider: "mangadex".to_string(),
                provider_id: Some(manga_id.to_string()),
            });
        }
    }

    mappings.sort_by(|a, b| {
        a.chapter_no
            .partial_cmp(&b.chapter_no)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(mappings)
}

pub fn parse_mangadex(response: &Value) -> Vec<MetadataCandidate> {
    let mut out = Vec::new();
    let Some(items) = response.get("data").and_then(Value::as_array) else {
        return out;
    };
    for item in items {
        let provider_id = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let attributes = item.get("attributes");
        let titles = attributes.and_then(|value| value.get("title"));
        let zh_title = titles
            .and_then(|value| value.get("zh"))
            .and_then(Value::as_str);
        let en_title = titles
            .and_then(|value| value.get("en"))
            .and_then(Value::as_str);
        let ja_title = titles
            .and_then(|value| value.get("ja"))
            .and_then(Value::as_str);
        let fallback_title = titles
            .and_then(Value::as_object)
            .and_then(|map| map.values().next())
            .and_then(Value::as_str);
        let title = zh_title
            .or(en_title)
            .or(ja_title)
            .or(fallback_title)
            .unwrap_or_default()
            .to_string();
        if title.is_empty() {
            continue;
        }
        let mut candidate = MetadataCandidate::new("mangadex", provider_id.clone(), title);
        candidate.nsfw = attributes
            .and_then(|value| value.get("contentRating"))
            .and_then(Value::as_str)
            .map(|rating| rating == "erotica" || rating == "pornographic")
            .unwrap_or(false);
        candidate.alt_titles = attributes
            .and_then(|value| value.get("altTitles"))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_object)
                    .flat_map(|map| map.values())
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        candidate.title_original = candidate
            .alt_titles
            .iter()
            .find(|title| is_cjk(title))
            .cloned()
            .or_else(|| {
                if zh_title.is_some() {
                    en_title.or(ja_title).map(str::to_string)
                } else {
                    ja_title.or(en_title).map(str::to_string)
                }
            });
        candidate.description = attributes
            .and_then(|value| value.get("description"))
            .and_then(|description| {
                description
                    .get("zh")
                    .or_else(|| description.get("en"))
                    .or_else(|| description.get("ja"))
            })
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.year = attributes
            .and_then(|value| value.get("year"))
            .and_then(Value::as_i64)
            .map(|year| year as i32);
        candidate.genres = attributes
            .and_then(|value| value.get("tags"))
            .and_then(Value::as_array)
            .map(|tags| {
                tags.iter()
                    .filter_map(|tag| {
                        tag.get("attributes")
                            .and_then(|attributes| attributes.get("name"))
                            .and_then(|name| name.get("en"))
                            .and_then(Value::as_str)
                    })
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if let Some(relationships) = item.get("relationships").and_then(Value::as_array) {
            for relationship in relationships {
                let kind = relationship
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let name = relationship
                    .get("attributes")
                    .and_then(|attributes| attributes.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if kind == "author" && candidate.author.is_none() {
                    candidate.author = name;
                } else if kind == "artist" && candidate.artist.is_none() {
                    candidate.artist = name;
                } else if kind == "cover_art" {
                    if let Some(file_name) = relationship
                        .get("attributes")
                        .and_then(|attributes| attributes.get("fileName"))
                        .and_then(Value::as_str)
                    {
                        candidate.cover_url = Some(format!(
                            "https://uploads.mangadex.org/covers/{provider_id}/{file_name}"
                        ));
                    }
                }
            }
        }
        candidate.url = Some(format!("https://mangadex.org/title/{provider_id}"));
        out.push(candidate);
    }
    out
}

fn search_google_books(
    agent: &ureq::Agent,
    query: &MetadataQuery,
) -> Result<Vec<MetadataCandidate>> {
    let response: Value = agent
        .get("https://www.googleapis.com/books/v1/volumes")
        .query("q", &format!("intitle:{}", query.title))
        .query("maxResults", "6")
        .call()
        .context("Google Books 请求失败")?
        .into_json()
        .context("Google Books 返回不是 JSON")?;
    Ok(parse_google_books(&response))
}

fn text_looks_adult(text: &str) -> bool {
    let lower = text.to_lowercase();
    // 英文关键词按“词”匹配，避免 hero/zero 里的 "ero" 被误判成成人内容。
    let word_match = lower
        .split(|ch: char| !(ch.is_alphanumeric() || ch == '+' || ch == '-'))
        .filter(|word| !word.is_empty())
        .any(|word| {
            matches!(
                word,
                "adult" | "mature" | "x18" | "r18" | "r-18" | "nsfw" | "hentai" | "ero" | "18+"
            )
        });
    if word_match {
        return true;
    }
    // 中日文关键词用包含匹配（这些词不会作为普通词的子串出现）。
    ["成人", "エロ", "18禁", "doujin", "r-18", "x18"]
        .iter()
        .any(|keyword| lower.contains(keyword))
}

fn xml_text(node: roxmltree::Node<'_, '_>) -> String {
    node.descendants()
        .filter(|child| child.is_text())
        .filter_map(|child| child.text())
        .collect::<String>()
        .trim()
        .to_string()
}

#[allow(dead_code)]
fn fetch_mangaupdates_detail(
    agent: &ureq::Agent,
    series_id: &str,
) -> Result<MetadataCandidate> {
    let value: Value = agent
        .get(&format!(
            "https://api.mangaupdates.com/v1/series/{series_id}"
        ))
        .call()
        .context("MangaUpdates 详情请求失败")?
        .into_json()
        .context("MangaUpdates 详情不是 JSON")?;
    let record = value.get("record").unwrap_or(&value);
    let title = record
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut candidate = MetadataCandidate::new("mangaupdates", series_id.to_string(), title);
    candidate.author = record
        .get("authors")
        .and_then(Value::as_array)
        .and_then(|authors| authors.first())
        .and_then(|author| author.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string);
    candidate.description = record
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_string);
    candidate.year = record
        .get("year")
        .and_then(Value::as_i64)
        .map(|year| year as i32);
    candidate.cover_url = record
        .get("image")
        .and_then(|image| image.get("url"))
        .and_then(Value::as_str)
        .map(str::to_string);
    candidate.genres = record
        .get("genres")
        .and_then(Value::as_array)
        .map(|genres| {
            genres
                .iter()
                .filter_map(|genre| genre.get("genre").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    candidate.nsfw = candidate.genres.iter().any(|tag| text_looks_adult(tag))
        || candidate
            .description
            .as_deref()
            .map(text_looks_adult)
            .unwrap_or(false);
    Ok(candidate)
}

fn search_mangaupdates(
    agent: &ureq::Agent,
    query: &MetadataQuery,
) -> Result<Vec<MetadataCandidate>> {
    let response: Value = agent
        .post("https://api.mangaupdates.com/v1/series/search")
        .send_json(json!({ "search": query.title, "stype": "title" }))
        .context("MangaUpdates 请求失败")?
        .into_json()
        .context("MangaUpdates 返回不是 JSON")?;
    Ok(parse_mangaupdates(&response))
}

fn parse_mangaupdates(response: &Value) -> Vec<MetadataCandidate> {
    let Some(results) = response.get("results").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for item in results.iter().take(6) {
        let record = item.get("record").unwrap_or(item);
        let provider_id = record
            .get("series_id")
            .and_then(Value::as_i64)
            .map(|id| id.to_string())
            .unwrap_or_default();
        let title = record
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if title.is_empty() {
            continue;
        }
        let mut candidate =
            MetadataCandidate::new("mangaupdates", provider_id.clone(), title);
        candidate.year = record
            .get("year")
            .and_then(Value::as_i64)
            .map(|year| year as i32);
        candidate.description = record
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.cover_url = record
            .get("image")
            .and_then(|image| image.get("url"))
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.genres = record
            .get("genres")
            .and_then(Value::as_array)
            .map(|genres| {
                genres
                    .iter()
                    .filter_map(|genre| genre.get("genre").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        candidate.url = if provider_id.is_empty() {
            None
        } else {
            Some(format!(
                "https://www.mangaupdates.com/series.html?id={provider_id}"
            ))
        };
        candidate.nsfw = candidate.genres.iter().any(|tag| text_looks_adult(tag))
            || candidate
                .description
                .as_deref()
                .map(text_looks_adult)
                .unwrap_or(false);
        out.push(candidate);
    }

    // MangaUpdates 的搜索结果通常没有作者；详情接口会额外增加很多请求，
    // 作者优先由 MangaDex/Bangumi/Shikimori 补齐，这里不再逐个拉详情。
    out
}

fn search_shikimori(
    agent: &ureq::Agent,
    query: &MetadataQuery,
) -> Result<Vec<MetadataCandidate>> {
    let response: Value = agent
        .get("https://shikimori.one/api/mangas")
        .query("search", &query.title)
        .query("limit", "6")
        .call()
        .context("Shikimori 请求失败")?
        .into_json()
        .context("Shikimori 返回不是 JSON")?;
    Ok(parse_shikimori(&response))
}

fn parse_shikimori(response: &Value) -> Vec<MetadataCandidate> {
    let Some(items) = response.as_array() else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for item in items {
        let provider_id = item
            .get("id")
            .and_then(Value::as_i64)
            .map(|id| id.to_string())
            .unwrap_or_default();
        let title = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if title.is_empty() {
            continue;
        }
        let russian = item
            .get("russian")
            .and_then(Value::as_str)
            .map(str::to_string);
        let japanese = item
            .get("japanese")
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut candidate =
            MetadataCandidate::new("shikimori", provider_id.clone(), title);
        candidate.title_original = japanese.clone().or(russian.clone());
        candidate.alt_titles = [russian, japanese].into_iter().flatten().collect();
        candidate.description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.year = item
            .get("aired_on")
            .and_then(Value::as_str)
            .and_then(|date| date.get(0..4))
            .and_then(|year| year.parse().ok());
        candidate.cover_url = item
            .get("image")
            .and_then(|image| image.get("original").or_else(|| image.get("preview")))
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.genres = item
            .get("genres")
            .and_then(Value::as_array)
            .map(|genres| {
                genres
                    .iter()
                    .filter_map(|genre| genre.get("name").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        candidate.url = if provider_id.is_empty() {
            None
        } else {
            Some(format!("https://shikimori.one/mangas/{provider_id}"))
        };
        candidate.nsfw = item
            .get("kind")
            .and_then(Value::as_str)
            .map(|kind| kind == "doujin")
            .unwrap_or(false)
            || candidate.genres.iter().any(|tag| text_looks_adult(tag))
            || candidate
                .description
                .as_deref()
                .map(text_looks_adult)
                .unwrap_or(false);
        out.push(candidate);
    }
    out
}

fn search_kitsu(
    agent: &ureq::Agent,
    query: &MetadataQuery,
) -> Result<Vec<MetadataCandidate>> {
    let response: Value = agent
        .get("https://kitsu.io/api/edge/manga")
        .query("filter[text]", &query.title)
        .query("page[limit]", "6")
        .call()
        .context("Kitsu 请求失败")?
        .into_json()
        .context("Kitsu 返回不是 JSON")?;
    Ok(parse_kitsu(&response))
}

fn parse_kitsu(response: &Value) -> Vec<MetadataCandidate> {
    let Some(items) = response.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for item in items {
        let provider_id = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let attributes = item.get("attributes");
        let titles = attributes.and_then(|value| value.get("titles"));
        let title = titles
            .and_then(|value| {
                value
                    .get("en")
                    .or_else(|| value.get("en_jp"))
                    .or_else(|| value.get("ja_jp"))
            })
            .and_then(Value::as_str)
            .or_else(|| {
                attributes
                    .and_then(|value| value.get("canonicalTitle"))
                    .and_then(Value::as_str)
            })
            .unwrap_or_default()
            .to_string();
        if title.is_empty() {
            continue;
        }
        let mut candidate = MetadataCandidate::new("kitsu", provider_id.clone(), title);
        candidate.title_original = titles
            .and_then(|value| value.get("ja_jp"))
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.description = attributes
            .and_then(|value| value.get("synopsis"))
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.year = attributes
            .and_then(|value| value.get("startDate"))
            .and_then(Value::as_str)
            .and_then(|date| date.get(0..4))
            .and_then(|year| year.parse().ok());
        candidate.cover_url = attributes
            .and_then(|value| value.get("coverImage"))
            .and_then(|cover| cover.get("large").or_else(|| cover.get("original")))
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.url = if provider_id.is_empty() {
            None
        } else {
            Some(format!("https://kitsu.io/manga/{provider_id}"))
        };
        candidate.nsfw = attributes
            .and_then(|value| value.get("ageRating"))
            .and_then(Value::as_str)
            .map(text_looks_adult)
            .unwrap_or(false);
        out.push(candidate);
    }
    out
}

fn search_openlibrary(
    agent: &ureq::Agent,
    query: &MetadataQuery,
) -> Result<Vec<MetadataCandidate>> {
    let response: Value = agent
        .get("https://openlibrary.org/search.json")
        .query("q", &query.title)
        .query("limit", "6")
        .call()
        .context("Open Library 请求失败")?
        .into_json()
        .context("Open Library 返回不是 JSON")?;
    Ok(parse_openlibrary(&response))
}

fn parse_openlibrary(response: &Value) -> Vec<MetadataCandidate> {
    let Some(docs) = response.get("docs").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for doc in docs {
        let provider_id = doc
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let title = doc
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if title.is_empty() {
            continue;
        }
        let mut candidate = MetadataCandidate::new("openlibrary", provider_id.clone(), title);
        candidate.author = doc
            .get("author_name")
            .and_then(Value::as_array)
            .and_then(|authors| authors.first())
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.year = doc
            .get("first_publish_year")
            .and_then(Value::as_i64)
            .map(|year| year as i32);
        candidate.cover_url = doc
            .get("cover_i")
            .and_then(Value::as_i64)
            .map(|cover_id| format!("https://covers.openlibrary.org/b/id/{cover_id}-L.jpg"));
        candidate.genres = doc
            .get("subject")
            .and_then(Value::as_array)
            .map(|subjects| {
                subjects
                    .iter()
                    .take(12)
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        candidate.url = if provider_id.is_empty() {
            None
        } else {
            Some(format!("https://openlibrary.org{provider_id}"))
        };
        candidate.nsfw = candidate.genres.iter().any(|tag| text_looks_adult(tag));
        out.push(candidate);
    }
    out
}

fn search_ndl(
    agent: &ureq::Agent,
    query: &MetadataQuery,
) -> Result<Vec<MetadataCandidate>> {
    let response = agent
        .get("https://ndlsearch.ndl.go.jp/api/opensearch")
        .query("title", &query.title)
        .query("cnt", "6")
        .call()
        .context("NDL Search 请求失败")?;
    let text = response
        .into_string()
        .context("NDL Search 返回不是文本")?;
    parse_ndl(&text)
}

fn parse_ndl(xml: &str) -> Result<Vec<MetadataCandidate>> {
    let document = roxmltree::Document::parse(xml).context("NDL Search XML 解析失败")?;

    let mut out = Vec::new();
    for item in document
        .descendants()
        .filter(|node| node.is_element() && node.tag_name().name() == "item")
    {
        let mut title = None;
        let mut author = None;
        let mut publisher = None;
        let mut date = None;
        let mut link = None;
        for child in item.children().filter(|node| node.is_element()) {
            let key = child.tag_name().name().to_ascii_lowercase();
            let value = xml_text(child);
            if value.is_empty() {
                continue;
            }
            match key.as_str() {
                "title" => title = Some(value),
                "creator" | "author" => author = Some(value),
                "publisher" => publisher = Some(value),
                "date" => date = Some(value),
                "link" => link = Some(value),
                _ => {}
            }
        }
        let Some(title) = title else {
            continue;
        };
        let provider_id = link.clone().unwrap_or_default();
        let mut candidate = MetadataCandidate::new("ndl", provider_id, title);
        candidate.author = author;
        candidate.publisher = publisher;
        candidate.year = date
            .as_deref()
            .and_then(|value| value.get(0..4))
            .and_then(|year| year.parse().ok());
        candidate.url = link;
        candidate.media_type = Some("书籍".to_string());
        out.push(candidate);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 成人向官方商店（DLsite / Melonbooks）
//
// 这两个商店都没有面向第三方的公开元数据 API。这里使用的是商店页面自身
// 加载数据用的公开接口/搜索页，属于用户显式开启的“官方商店元数据补全”：
//   * 默认关闭（MetadataQuery::enable_adult_stores = false）
//   * 每次查询只取前几条，并对详情页请求做节流
//   * 只用于补全用户自己合法持有的作品元数据，不用于批量抓取/转载
// 如果商店调整页面结构，解析器会返回空结果而不是编造数据。
// ---------------------------------------------------------------------------

fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        rest = &rest[index..];
        let entity_end = rest.find(';').filter(|end| *end <= 12);
        if let Some(end) = entity_end {
            let entity = &rest[1..end];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" => Some('\''),
                "nbsp" => Some(' '),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &rest[end + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &rest[1..];
    }
    out.push_str(rest);
    out
}

static HTML_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<[^>]*>").expect("HTML tag regex"));

fn strip_html_tags(input: &str) -> String {
    HTML_TAG_RE.replace_all(input, "").to_string()
}

fn first_capture<'a>(text: &'a str, pattern: &Regex) -> Option<&'a str> {
    pattern
        .captures(text)
        .and_then(|captures| captures.get(1))
        .map(|matched| matched.as_str())
}

fn capture_all<'a>(text: &'a str, pattern: &Regex) -> Vec<&'a str> {
    pattern
        .captures_iter(text)
        .filter_map(|captures| captures.get(1))
        .map(|matched| matched.as_str())
        .collect()
}

fn absolute_https_url(value: &str) -> String {
    let value = value.trim();
    if let Some(rest) = value.strip_prefix("//") {
        format!("https://{rest}")
    } else {
        value.to_string()
    }
}

fn media_type_from_dlsite_work_type(value: &str) -> Option<String> {
    let label = match value.to_ascii_uppercase().as_str() {
        "MNG" | "COMIC" => "漫画",
        "NOV" | "NOVEL" => "小说",
        "ICG" | "CG" => "CG",
        "GAME" => "游戏",
        "AUDIO" | "SOU" => "音声",
        "MUSIC" => "音乐",
        _ => return None,
    };
    Some(label.to_string())
}

static DL_TITLE_ATTR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)<dd class="work_name".*?<a[^>]*title="([^"]+)""#)
        .expect("DLsite title attr regex")
});
static DL_TITLE_TEXT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)<dd class="work_name".*?<a[^>]*>(.*?)</a>"#)
        .expect("DLsite title text regex")
});
static DL_ALT_TITLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)<thumb-with-ng-filter-block[^>]*alt="([^"]+)""#)
        .expect("DLsite alt title regex")
});
/// `og:title`：`むちむち大百科 [たこりーな画伯] | DLsite` —— 方括号里是作者/社团。
static DL_OG_TITLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"<meta property="og:title" content="([^"]{1,200})""#).expect("dlsite og:title")
});

/// 新详情页里的罗马字读法：`<meta itemprop="alternateName" content="muchimuchidaihyakka">`。
static DL_ALTERNATE_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"itemprop="alternateName"\s+content="([^"]{1,120})""#).expect("dlsite alternateName")
});

/// 系列名在 JSON-LD 面包屑里：`"name": "「むちむち大百科」系列"`。
static DL_SERIES_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""name"\s*:\s*"([^"]{1,80}系列)""#).expect("dlsite series")
});

static DL_MAKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)<dd class="maker_name".*?<a[^>]*>([^<]+)</a>"#)
        .expect("DLsite maker regex")
});
static DL_WORK_TYPE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"data-worktype="([^"]+)""#).expect("DLsite work type regex"));
static DL_COVER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"//(img\.dlsite\.jp/[^"'\s]*_img_main\.(?:jpg|webp))"#)
        .expect("DLsite cover regex")
});
static DL_PRODUCT_TITLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)<h1 itemprop="name" id="work_name">(.*?)</h1>"#)
        .expect("DLsite product title regex")
});
static DL_OG_DESCRIPTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)<meta property="og:description" content="([^"]*)""#)
        .expect("DLsite og description regex")
});
static DL_OG_IMAGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)<meta property="og:image" content="([^"]*)""#)
        .expect("DLsite og image regex")
});
static DL_BRAND_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)<span itemprop="brand" class="maker_name">\s*<a[^>]*>([^<]+)</a>"#)
        .expect("DLsite brand regex")
});
static DL_AUTHOR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)<th>(?:作者|著者)</th>\s*<td>\s*<a[^>]*>([^<]+)</a>"#)
        .expect("DLsite author regex")
});
static DL_RELEASE_DATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)<th>販売日</th>\s*<td>.*?<a[^>]*>([^<]+)</a>"#)
        .expect("DLsite release date regex")
});
static DL_GENRE_BLOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)<th>ジャンル</th>\s*<td>\s*<div class="main_genre">(.*?)</div>"#)
        .expect("DLsite genre block regex")
});
static DL_GENRE_LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)<a[^>]*>([^<]+)</a>"#).expect("DLsite genre link regex"));
static DL_WORK_TYPE_LABEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)<th>作品形式</th>.*?<span class="icon_[A-Z]+" title="([^"]+)""#)
        .expect("DLsite work type label regex")
});

fn dlsite_item_title(block: &str) -> Option<String> {
    if let Some(raw) = first_capture(block, &DL_TITLE_ATTR_RE) {
        return Some(decode_html_entities(raw));
    }
    if let Some(raw) = first_capture(block, &DL_TITLE_TEXT_RE) {
        return Some(decode_html_entities(&strip_html_tags(raw)));
    }
    first_capture(block, &DL_ALT_TITLE_RE).map(decode_html_entities)
}

fn parse_dlsite_search(response: &Value) -> Vec<MetadataCandidate> {
    let Some(html) = response.get("search_result").and_then(Value::as_str) else {
        return Vec::new();
    };
    parse_dlsite_search_html(html)
}

fn parse_dlsite_search_html(html: &str) -> Vec<MetadataCandidate> {
    let mut out = Vec::new();
    for chunk in html.split("data-list_item_product_id=\"").skip(1) {
        let Some(quote) = chunk.find('"') else {
            continue;
        };
        let product_id = &chunk[..quote];
        if product_id.is_empty()
            || !product_id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
        {
            continue;
        }
        let block = &chunk[quote..];
        let Some(title) = dlsite_item_title(block) else {
            continue;
        };
        let mut candidate =
            MetadataCandidate::new("dlsite", product_id.to_string(), title);
        candidate.url = Some(format!(
            "https://www.dlsite.com/maniax/work/=/product_id/{product_id}.html"
        ));
        candidate.publisher =
            first_capture(block, &DL_MAKER_RE).map(decode_html_entities);
        candidate.media_type = first_capture(block, &DL_WORK_TYPE_RE)
            .and_then(media_type_from_dlsite_work_type);
        candidate.cover_url =
            first_capture(block, &DL_COVER_RE).map(|path| format!("https://{path}"));
        // 商店本身面向成人内容；具体年龄分级由详情页进一步确认。
        candidate.nsfw = true;
        out.push(candidate);
    }
    out
}

fn parse_dlsite_product_page(html: &str, fallback: &MetadataCandidate) -> MetadataCandidate {
    let mut candidate = fallback.clone();
    if let Some(raw) = first_capture(html, &DL_PRODUCT_TITLE_RE) {
        let title = decode_html_entities(&strip_html_tags(raw));
        if !title.trim().is_empty() {
            candidate.title = title.trim().to_string();
        }
    }
    if let Some(raw) = first_capture(html, &DL_OG_DESCRIPTION_RE) {
        let description = decode_html_entities(raw).trim().to_string();
        if !description.is_empty() {
            candidate.description = Some(description);
        }
    }
    if let Some(raw) = first_capture(html, &DL_OG_IMAGE_RE) {
        let cover = absolute_https_url(&decode_html_entities(raw));
        if !cover.is_empty() {
            candidate.cover_url = Some(cover);
        }
    }
    // 新页面已经不用老的 work_parts 表格了，但 microdata 里有 romaji 读法，
    // 面包屑的一段还有"系列名"，这两样都对"多名字检索"有用。
    if let Some(raw) = first_capture(html, &DL_ALTERNATE_NAME_RE) {
        let romaji = decode_html_entities(raw).trim().to_string();
        if !romaji.is_empty() && !candidate.alt_titles.iter().any(|existing| existing == &romaji) {
            candidate.alt_titles.push(romaji);
        }
    }
    if let Some(raw) = first_capture(html, &DL_SERIES_RE) {
        let series = decode_html_entities(&strip_html_tags(raw)).trim().to_string();
        if !series.is_empty() && !candidate.alt_titles.iter().any(|existing| existing == &series) {
            candidate.alt_titles.push(series);
        }
    }
    if let Some(raw) = first_capture(html, &DL_BRAND_RE) {
        let publisher = decode_html_entities(raw).trim().to_string();
        if !publisher.is_empty() {
            candidate.publisher = Some(publisher);
        }
    }
    // 新页面的作者/社团在 og:title 里：`むちむち大百科 [たこりーな画伯] | DLsite`。
    // 老的作者正则在新页面上取不到东西，这里兜一层。
    if candidate.author.is_none() {
        if let Some(raw) = first_capture(html, &DL_OG_TITLE_RE) {
            let og_title = decode_html_entities(raw);
            if let Some(start) = og_title.rfind('[') {
                if let Some(end) = og_title[start..].find(']') {
                    let author = og_title[start + 1..start + end].trim();
                    if !author.is_empty()
                        && !author.contains("DLsite")
                        && !author.contains("成人")
                    {
                        candidate.author = Some(author.to_string());
                    }
                }
            }
        }
    }
    if let Some(raw) = first_capture(html, &DL_AUTHOR_RE) {
        let author = decode_html_entities(raw).trim().to_string();
        if !author.is_empty() {
            candidate.author = Some(author);
        }
    }
    if let Some(raw) = first_capture(html, &DL_RELEASE_DATE_RE) {
        candidate.year = raw
            .trim()
            .get(0..4)
            .and_then(|year| year.parse::<i32>().ok())
            .or(candidate.year);
    }
    if let Some(block) = first_capture(html, &DL_GENRE_BLOCK_RE) {
        let mut genres: Vec<String> = capture_all(block, &DL_GENRE_LINK_RE)
            .into_iter()
            .map(|raw| decode_html_entities(raw).trim().to_string())
            .filter(|genre| !genre.is_empty())
            .collect();
        genres.dedup();
        if !genres.is_empty() {
            candidate.genres = genres;
        }
    }
    if let Some(raw) = first_capture(html, &DL_WORK_TYPE_LABEL_RE) {
        let media_type = decode_html_entities(raw).trim().to_string();
        if !media_type.is_empty() {
            candidate.media_type = Some(media_type);
        }
    }
    let adult = html.contains("icon_ADL")
        || html.contains("age_category/3")
        || html.contains("title=\"R18\"");
    candidate.nsfw = candidate.nsfw || adult;
    if candidate.nsfw && !candidate.genres.iter().any(|genre| genre == "R18") {
        candidate.genres.push("R18".to_string());
    }
    candidate
}

/// 从标题/文件名里找 DLsite 作品编号（RJ/BJ/RE/VJ + 6 位以上数字）。
///
/// 编号是"确定无疑"的信号：直接打开作品页就能拿到全部信息，
/// 不用管它那个几乎搜不动长标题的站内搜索（实测「むちむち大百科」整名 0 条，
/// 而按作者「たこりーな」25 条、按标签「サンワコミックス」30 条）。
fn dlsite_product_id(text: &str) -> Option<String> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b([BRV]J\d{6,}|RE\d{6,})\b").expect("dlsite product id")
    });
    RE.captures(text)
        .and_then(|captures| captures.get(1))
        .map(|value| value.as_str().to_uppercase())
}

/// DLsite 站内搜索：走 HTML 搜索页。
///
/// 旧写法用的 `/maniax/fsr/ajax` 已经失效（返回"条件に一致する作品は見つかりませんでした"），
/// 而 `/books/fsr/=/keyword/<词>` 和 `/maniax/fsr/=/keyword/<词>` 两个页面仍然正常。
/// 关键词策略：整名 → 标题片段 → 作者（画师/社团），最多两次请求。
fn search_dlsite(agent: &ureq::Agent, query: &MetadataQuery) -> Result<Vec<MetadataCandidate>> {
    // 编号直取：有编号就不再搜索。
    //
    // 分区要按前缀选：`BJ…` 在 /books/（书籍・成人漫画），`RJ…`/`RE…` 在 /maniax/（同人）。
    // 走错分区会拿到一个"页面不存在"的页面，解析出来什么都没有
    // （实测 BJ019570 走 maniax 就是 0 条）。
    if let Some(product_id) = dlsite_product_id(&query.title) {
        let sites: &[&str] = if product_id.starts_with("BJ") {
            &["books", "maniax"]
        } else {
            &["maniax", "books"]
        };
        for site in sites {
            let url = dlsite_work_url(site, &product_id);
            let Ok(response) = agent
                .get(&url)
                .set("Referer", &format!("https://www.dlsite.com/{site}/"))
                .call()
            else {
                continue;
            };
            let Ok(html) = response.into_string() else {
                continue;
            };
            let fallback = MetadataCandidate::new("dlsite", product_id.clone(), query.title.clone());
            let mut candidate = parse_dlsite_product_page(&html, &fallback);
            // 确认这一页真的是作品页（不是"找不到"的友好页）。
            if candidate.cover_url.is_none() && candidate.author.is_none() {
                continue;
            }
            candidate.id_hit = true;
            return Ok(vec![candidate]);
        }
        return Ok(Vec::new());
    }

    let terms = dlsite_search_terms(query);
    let mut out: Vec<MetadataCandidate> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (index, (site, term)) in terms.iter().enumerate() {
        if index > 0 {
            std::thread::sleep(Duration::from_millis(900));
        }
        let url = format!(
            "https://www.dlsite.com/{site}/fsr/=/keyword/{}",
            urlencoding::encode(term)
        );
        let Ok(response) = agent
            .get(&url)
            .set("Referer", &format!("https://www.dlsite.com/{site}/"))
            .call()
        else {
            continue;
        };
        let Ok(html) = response.into_string() else {
            continue;
        };
        for candidate in parse_dlsite_search_html(&html) {
            if seen.insert(candidate.provider_id.clone()) {
                out.push(candidate);
            }
        }
    }
    out.truncate(6);

    // 只补前两条详情，并对连续请求做节流。
    // 带上 `locale=zh_CN`：有中文版的条目详情页会给中文说明，
    // 界面上要显示的东西最终都会下载到本地（封面走 cache_work_cover，
    // 文字进 wenman.db，随后随元数据同步包上传到 Telegram）。
    for candidate in out.iter_mut().take(2) {
        let Some(url) = candidate.url.clone() else {
            continue;
        };
        let localized = format!("{url}?locale=zh_CN");
        std::thread::sleep(Duration::from_millis(900));
        match agent
            .get(&localized)
            .set("Referer", "https://www.dlsite.com/maniax/")
            .call()
        {
            Ok(response) => {
                if let Ok(html) = response.into_string() {
                    *candidate = parse_dlsite_product_page(&html, candidate);
                }
            }
            Err(error) => eprintln!("[metadata] DLsite 详情请求失败 {url}: {error}"),
        }
    }
    Ok(out)
}

/// 搜索词：整名 + 标题片段（或作者）。
fn dlsite_search_terms(query: &MetadataQuery) -> Vec<(String, String)> {
    const SITES: &[&str] = &["books", "maniax"];
    let mut terms: Vec<String> = Vec::new();
    let title = query.title.trim();
    if !title.is_empty() && title.chars().count() <= 24 {
        terms.push(title.to_string());
    }
    // 长标题整名在 DLsite 基本搜不到，用"独特片段/另一种写法"。
    if let Some(fragment) = search_title_variants(title)
        .into_iter()
        .find(|variant| variant.chars().count() >= 3 && variant.chars().count() <= 12)
    {
        if !terms.iter().any(|existing| existing == &fragment) {
            terms.push(fragment);
        }
    }
    // 还不行就用作者（DLsite 的社内搜索对作者/社团支持最好）。
    if terms.len() < 2 {
        if let Some(author) = query.author.as_deref().map(str::trim).filter(|value| value.chars().count() >= 2) {
            terms.push(author.to_string());
        }
    }
    let mut out = Vec::new();
    for (index, term) in terms.into_iter().take(2).enumerate() {
        // 第一条查 books（漫画/书籍），第二条查 maniax（同人）；两条都查过了就够。
        let site = SITES[index.min(SITES.len() - 1)];
        out.push((site.to_string(), term));
    }
    out
}

fn dlsite_work_url(site: &str, product_id: &str) -> String {
    format!("https://www.dlsite.com/{site}/work/=/product_id/{product_id}.html")
}

// ===================== 同人志渠道：nHentai / E-Hentai =====================

/// 文件名里常见的 `nhentai-617865` 这类编号。
static NHENTAI_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)nhentai[-_ ]?(?:g(?:allery)?[-_ ]?)?(\d{4,9})").expect("nhentai id"));

/// E-Hentai 搜索结果里的画廊链接 + 标题。
static EHENTAI_ENTRY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?s)<a href="https://e-hentai\.org/g/(\d+)/([0-9a-f]+)/"><div class="glink">([^<]{1,200})</div>"#,
    )
    .expect("ehentai entry")
});

/// 画廊卡片上的标签，形如 `<div class="gt" title="artist:kyockcho">`。
static EHENTAI_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"<div class="gt" title="([a-z]+):([^"]{1,60})">"#).expect("ehentai tag")
});

/// 画廊详情页封面：`<div id="gd1">... url(https://ehgt.org/...)`。
static EHENTAI_COVER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"id="gd1"[^>]*>.*?url\((https?://[^)]+)\)"#).expect("ehentai cover")
});

/// 画廊详情页的"标签行"：`<td class="tc">artist:</td><td>…<a…>kyockcho</a>…</td>`。
static EHENTAI_TAGLIST_ROW_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)<td class="tc">([a-z]+):</td><td>(.*?)</td>"#).expect("ehentai taglist row")
});

/// 标签名：`<a …>名字</a>`。
static EHENTAI_TAG_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#">([^<>]{1,60})</a>"#).expect("ehentai tag name"));

/// 详情表里的"日文原名"行（只有非译本才有）。
static EHENTAI_JPN_TITLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)<td class="gdt1">Japanese:</td><td[^>]*>(.*?)</td>"#)
        .expect("ehentai japanese title")
});

/// 页数：`<td class="gdt1">Length:</td><td class="gdt2">30 pages</td>`。
static EHENTAI_LENGTH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"<td class="gdt1">Length:</td><td[^>]*>(\d+) pages?"#).expect("ehentai length")
});

/// 分类：`<div id="gdc">Doujinshi</div>`。
static EHENTAI_CATEGORY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"id="gdc"[^>]*>\s*([A-Za-z ]{3,24})"#).expect("ehentai category")
});

fn nhentai_id_from_title(title: &str) -> Option<u64> {
    NHENTAI_ID_RE
        .captures(title)
        .and_then(|captures| captures.get(1))
        .and_then(|value| value.as_str().parse::<u64>().ok())
}

/// 抹掉重复的图片后缀（nhentai 有时会给出 `cover.webp.webp`）。
fn dedupe_extension(path: &str) -> String {
    let trimmed = path.trim();
    for extension in ["webp", "jpg", "png", "gif"] {
        let doubled = format!(".{extension}.{extension}");
        if let Some(stripped) = trimmed.strip_suffix(&doubled) {
            return format!("{stripped}.{extension}");
        }
    }
    trimmed.to_string()
}

/// 从 nHentai 的画廊详情 JSON 造一个候选。
fn nhentai_candidate(value: &Value, id_hit: bool) -> Option<MetadataCandidate> {
    let id = value.get("id").and_then(Value::as_i64)?;
    let title_object = value.get("title");
    let pick = |key: &str| {
        title_object
            .and_then(|object| object.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    let english = pick("english");
    let japanese = pick("japanese");
    let display = english
        .clone()
        .or_else(|| pick("pretty"))
        .or_else(|| japanese.clone())?;

    let mut candidate = MetadataCandidate::new("nhentai", id.to_string(), display);
    candidate.title_original = japanese;
    candidate.url = Some(format!("https://nhentai.net/g/{id}/"));
    candidate.media_type = Some("漫画".to_string());
    // 这边全是成人向内容
    candidate.nsfw = true;
    candidate.id_hit = id_hit;

    // 用正封面（比 thumbnail 清晰），并且把形如 `cover.webp.webp` 的重复后缀抹掉
    if let Some(cover) = value
        .get("cover")
        .or_else(|| value.get("thumbnail"))
        .and_then(|cover| cover.get("path"))
        .and_then(Value::as_str)
    {
        candidate.cover_url = Some(format!("https://t.nhentai.net/{}", dedupe_extension(cover)));
    }

    let mut genres = Vec::new();
    for tag in value.get("tags").and_then(Value::as_array).into_iter().flatten() {
        let kind = tag.get("type").and_then(Value::as_str).unwrap_or("");
        let name = tag.get("name").and_then(Value::as_str).unwrap_or("");
        if name.is_empty() {
            continue;
        }
        match kind {
            // 画师/社团就是"作者"，这是同人志最关键的字段
            "artist" => {
                if candidate.author.is_none() {
                    candidate.author = Some(name.to_string());
                }
                genres.push(name.to_string());
            }
            "group" => {
                if candidate.author.is_none() {
                    candidate.author = Some(name.to_string());
                }
                genres.push(name.to_string());
            }
            "parody" | "character" | "tag" => genres.push(name.to_string()),
            _ => {}
        }
    }
    if let Some(scanlator) = value
        .get("scanlator")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        genres.push(scanlator.to_string());
    }
    candidate.genres = genres;
    Some(candidate)
}

/// nHentai。文件名里带 `nhentai-617865` 这类编号时直接按 ID 精确取，
/// 命中就是命中，不做任何猜测；没有编号才退回按标题搜索。
fn search_nhentai(agent: &ureq::Agent, query: &MetadataQuery) -> Result<Vec<MetadataCandidate>> {
    if let Some(id) = nhentai_id_from_title(&query.title) {
        let value = get_json(
            agent,
            &format!("https://nhentai.net/api/v2/galleries/{id}"),
        )?;
        return Ok(nhentai_candidate(&value, true).into_iter().collect());
    }

    let value = get_json(
        agent,
        &format!(
            "https://nhentai.net/api/v2/search?query={}",
            urlencoding::encode(&query.title)
        ),
    )?;
    let mut out = Vec::new();
    for item in value
        .get("result")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(3)
    {
        let Some(id) = item.get("id").and_then(Value::as_i64) else {
            continue;
        };
        // 搜索接口的 tag_ids 只有数字，画师名字要单独取一次详情。
        match get_json(agent, &format!("https://nhentai.net/api/v2/galleries/{id}")) {
            Ok(detail) => {
                if let Some(candidate) = nhentai_candidate(&detail, false) {
                    out.push(candidate);
                }
            }
            Err(error) => {
                eprintln!("[metadata] nHentai 详情读取失败 {id}: {error:#}");
            }
        }
        std::thread::sleep(Duration::from_millis(600));
    }
    Ok(out)
}

/// E-Hentai。官方 api.php 只能按 gid 查详情、不能按标题搜，
/// 所以先抓搜索结果页拿 gid/token，再调 api.php 拿干净的 JSON。
/// 从 e-hentai 搜索结果页里抠出候选（纯函数，方便用真实页面做单测）。
///
/// 每张结果卡片上有：gallery 链接（gid + token）、标题、以及 artist/group/language
/// 这些标签，先把能拿的拿上；详情（日文原名、封面、完整标签）另外补。
fn parse_ehentai_search(html: &str, limit: usize) -> Vec<MetadataCandidate> {
    let mut out = Vec::new();
    for captures in EHENTAI_ENTRY_RE.captures_iter(html).take(limit) {
        let gid = captures
            .get(1)
            .map(|value| value.as_str())
            .unwrap_or_default();
        let token = captures
            .get(2)
            .map(|value| value.as_str())
            .unwrap_or_default();
        let title = captures
            .get(3)
            .map(|value| value.as_str().trim())
            .unwrap_or_default();
        if gid.is_empty() || token.is_empty() || title.is_empty() {
            continue;
        }

        let mut genres = Vec::new();
        let mut author = None;
        if let Some(entry) = captures.get(0) {
            let tail_start = entry.end();
            let tail_end = html[tail_start..]
                .find("class=\"glink\"")
                .map(|offset| tail_start + offset)
                .unwrap_or(html.len());
            for tag in EHENTAI_TAG_RE.captures_iter(&html[tail_start..tail_end]) {
                let kind = tag.get(1).map(|value| value.as_str()).unwrap_or("");
                let name = tag.get(2).map(|value| value.as_str()).unwrap_or("");
                if name.is_empty() {
                    continue;
                }
                if (kind == "artist" || kind == "group") && author.is_none() {
                    author = Some(name.to_string());
                }
                if !genres.iter().any(|existing| existing == name) {
                    genres.push(name.to_string());
                }
            }
        }

        let mut candidate = MetadataCandidate::new("ehentai", gid.to_string(), title.to_string());
        candidate.url = Some(format!("https://e-hentai.org/g/{gid}/{token}/"));
        candidate.media_type = Some("漫画".to_string());
        candidate.nsfw = true;
        candidate.author = author;
        candidate.genres = genres;
        out.push(candidate);
    }
    out
}

/// 用 gdata 接口补详情：日文原名（常常就是"简繁/中日混用"的那个真名）、封面、完整标签。
///
/// 这个接口一次只能问一条，所以只在候选很少的时候对最前面的几条调用。
/// 从画廊详情页补详情：封面、标签（artist/group/language/parody…）、页数、分类、
/// 以及非译本才有的日文原名。
///
/// 为什么抓页面而不是官方 gdata 接口：
/// 1. **接口现在只认 POST + JSON**，老代码的 GET 查询串只会拿到
///    `{"error":"Empty JSON Request"}`（详情一直是静默失败的）；
/// 2. 更关键的是 `api.e-hentai.org` 这个域名在当前代理下 rustls 握手直接失败
///    （同一个 IP 的 `e-hentai.org` 却正常，curl 也能通），
///    所以能稳定访问的就是**画廊页面本身**，页面里该有的信息基本都有。
fn fill_ehentai_detail(agent: &ureq::Agent, candidate: &mut MetadataCandidate) -> bool {
    let Some(url) = candidate.url.clone() else {
        return false;
    };
    let Ok(html) = get_html_with_cookie(agent, &url, "nw=1") else {
        return false;
    };

    if let Some(captures) = EHENTAI_COVER_RE.captures(&html) {
        if let Some(cover) = captures.get(1) {
            candidate.cover_url = Some(cover.as_str().trim().to_string());
        }
    }
    if let Some(captures) = EHENTAI_JPN_TITLE_RE.captures(&html) {
        if let Some(title) = captures.get(1) {
            let title = title
                .as_str()
                .replace("&amp;", "&")
                .replace("&quot;", "\"")
                .replace("&#039;", "'");
            let title = title.trim();
            if !title.is_empty() {
                candidate.title_original = Some(title.to_string());
            }
        }
    }
    if let Some(captures) = EHENTAI_LENGTH_RE.captures(&html) {
        if let Some(pages) = captures
            .get(1)
            .and_then(|value| value.as_str().parse::<i64>().ok())
        {
            candidate.page_count = Some(pages);
        }
    }
    if let Some(captures) = EHENTAI_CATEGORY_RE.captures(&html) {
        if let Some(category) = captures.get(1) {
            let category = category.as_str().trim().to_string();
            if candidate.media_type.is_none() {
                candidate.media_type = Some("漫画".to_string());
            }
            if !category.is_empty()
                && category != "Doujinshi"
                && category != "Manga"
                && !candidate.genres.iter().any(|existing| existing == &category)
            {
                candidate.genres.push(category);
            }
        }
    }

    let mut merged: Vec<String> = candidate.genres.clone();
    for row in EHENTAI_TAGLIST_ROW_RE.captures_iter(&html) {
        let kind = row.get(1).map(|value| value.as_str()).unwrap_or("");
        let Some(body) = row.get(2) else {
            continue;
        };
        // `language:` / `artist:` 这类行里，名字是 `<a>` 的文本。
        if kind == "language" || kind == "artist" || kind == "group" {
            for name in EHENTAI_TAG_NAME_RE.captures_iter(body.as_str()) {
                let name = name.get(1).map(|value| value.as_str().trim()).unwrap_or("");
                if name.is_empty() || name == "TR" {
                    continue;
                }
                if (kind == "artist" || kind == "group") && candidate.author.is_none() {
                    candidate.author = Some(name.to_string());
                }
                if !merged.iter().any(|existing| existing == name) {
                    merged.push(name.to_string());
                }
            }
        } else {
            for name in EHENTAI_TAG_NAME_RE.captures_iter(body.as_str()) {
                let name = name.get(1).map(|value| value.as_str().trim()).unwrap_or("");
                if name.is_empty() || name == "TR" {
                    continue;
                }
                if !merged.iter().any(|existing| existing == name) {
                    merged.push(name.to_string());
                }
            }
        }
    }
    candidate.genres = merged;
    true
}

/// e-hentai 是**本子的首选源**（用户定的）：同人志的覆盖（画师/circle/语言/页数）
/// 比通用书目源强得多。
///
/// 检索有三个坑，这里逐个绕开：
/// 1. 标题在简繁之间不一致 —— 「没落贵族瑠璃川椿」两种写法都是 **0 条**，
///    但拆出独特的汉字片段「瑠璃川椿」能命中 15 条；另外"另一种写法"也要试一遍。
///    片段变体由 `search_title_variants` 在 `run_provider` 里补，这里只负责
///    "整名 + 另一种写法"。
/// 2. 很多中文译本根本不在标题里出现中文 —— 真正稳定的是**画师标签**
///    （`artist:kyockcho` 一次 25 条），所以知道画师时就补一轮画师检索。
/// 3. gdata 详情接口一次只能问一条，必须限量（对外每轮最多 2 条，
///    每条间隔 900ms，遵守"不并发、不短时间内打太多请求"）。
/// 挑出 e-hentai 上最可能命中的检索词（最多两个，宁少勿多）。
///
/// 实测（2026-09-11，作品《没落贵族瑠璃川椿》）：
/// - 全名「没落贵族瑠璃川椿」/「沒落貴族瑠璃川椿」→ **0 条**
///   （e-hentai 的英文/罗马字标题里没有中文名，中文译本的中文只出现在 tag 里）
/// - 独特汉字片段「瑠璃川椿」→ **15 条** ✓
/// - 画师 tag「artist:kyockcho」→ 25 条 ✓
/// 所以顺序是：全名（便宜且偶尔直接命中）→ 独特片段。
fn ehentai_search_terms(title: &str) -> Vec<String> {
    let trimmed = title.trim();
    let mut terms: Vec<String> = Vec::new();

    // 独特片段：从 `search_title_variants` 里挑"纯汉字、长度 3~6"的那条
    // （「没落贵族瑠璃川椿」→「瑠璃川椿」，实测 15 条；优先最长的）。
    let mut fragment: Option<String> = None;
    for variant in search_title_variants(trimmed) {
        let cjk_count = variant.chars().filter(|ch| is_cjk_char(*ch)).count();
        if cjk_count != variant.chars().count() || !(3..=6).contains(&cjk_count) {
            continue;
        }
        if fragment
            .as_ref()
            .map(|existing| variant.chars().count() > existing.chars().count())
            .unwrap_or(true)
        {
            fragment = Some(variant);
        }
    }

    // 第一条就用「独特片段 + language:chinese」：
    // 中文标题的本子基本都是汉化版，加上语言过滤后结果集从十几条缩到两三条，
    // 目标作品稳稳在里面（实测「瑠璃川椿 language:chinese」→ 2 条，其中就有目标）。
    if let Some(fragment) = fragment.as_ref().filter(|value| **value != trimmed) {
        if crate::zh::has_cjk(fragment) {
            terms.push(format!("{fragment} language:chinese"));
        }
    }
    // 第二条：全名原样（便宜，且日文原名类的标题能直接命中）。
    if !trimmed.is_empty() && !terms.iter().any(|term| term == trimmed) {
        terms.push(trimmed.to_string());
    }
    // 兜底：另一种写法（简↔繁）。
    if terms.len() < 2 {
        for alternative in [
            crate::zh::to_traditional(trimmed),
            crate::zh::to_simplified(trimmed),
        ] {
            if alternative != trimmed && !terms.iter().any(|term| term == &alternative) {
                terms.push(alternative);
                break;
            }
        }
    }
    terms.truncate(2);
    terms
}

/// 便宜的预排序：只看搜索结果卡片上能看到的标题（不额外发请求）。
/// 中文译本的中文名往往只在 tag 里，所以这一层只能"尽量把像的排前面"，
/// 真正的判断还是靠 gdata 的 title_jpn。
fn ehentai_prescore(query_title: &str, candidate: &MetadataCandidate) -> f32 {
    let query = normalize_title(query_title);
    let title = normalize_title(&candidate.title);
    let query_cjk: std::collections::HashSet<char> =
        query.chars().filter(|ch| is_cjk_char(*ch)).collect();
    if query_cjk.is_empty() {
        return 0.0;
    }
    let title_cjk: std::collections::HashSet<char> =
        title.chars().filter(|ch| is_cjk_char(*ch)).collect();
    let common = query_cjk.intersection(&title_cjk).count() as f32;
    common / query_cjk.len() as f32
}

fn ehentai_search(agent: &ureq::Agent, term: &str) -> Result<Vec<MetadataCandidate>> {
    let url = format!(
        "https://e-hentai.org/?f_search={}",
        urlencoding::encode(term)
    );
    let html = get_html_with_cookie(agent, &url, "nw=1")?;
    Ok(parse_ehentai_search(&html, 6))
}

/// e-hentai 是**本子的首选源**（用户定的）：同人志的覆盖（画师/circle/语言/页数）
/// 比通用书目源强得多。检索的三个坑逐个绕开：
/// 1. 标题简繁不一致、而且中文译本的中文名常常不在标题里 —— 见 `ehentai_search_terms`。
/// 2. 页面上看到的多半是罗马字/英译名，真正含中文名的在 gdata 的 `title_jpn` 里，
///    所以最前面的两条要补详情（`fill_ehentai_detail`）。
/// 3. 站点慢（一轮请求 5~6 秒）且 gdata 一次只能问一条 ——
///    所以整体封顶：**最多 3 次检索 + 2 次详情**，中间只留很短的间隔。
fn search_ehentai(agent: &ureq::Agent, query: &MetadataQuery) -> Result<Vec<MetadataCandidate>> {
    let terms = ehentai_search_terms(&query.title);
    let mut found: Vec<MetadataCandidate> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut requests = 0usize;

    for term in &terms {
        if requests >= 3 {
            break;
        }
        requests += 1;
        let precise = term.contains("language:chinese");
        if let Ok(items) = ehentai_search(agent, term) {
            for mut candidate in items {
                if seen.insert(candidate.provider_id.clone()) {
                    if precise {
                        // 「独特汉字片段 + language:chinese」这条检索本身就是强信号：
                        // 结果集只有两三条，基本都是这部署名的汉化版/合集。
                        // 标记成别名级命中，免得它因为标题是罗马字而被打分埋掉。
                        candidate.matched_alias = true;
                    }
                    found.push(candidate);
                }
            }
        }
        if found.len() >= 3 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(350));
    }

    // 标题路线一条都没命中时（中文译本的常态），用画师标签再查一轮。
    if found.len() < 2 {
        if let Some(author) = query
            .author
            .as_deref()
            .map(str::trim)
            .filter(|value| value.chars().count() >= 3)
        {
            let tag = author.to_lowercase().replace(' ', "_");
            // 中文译本的中文名只出现在 tag 里，所以"画师 + 中文"是最强的信号：
            // 一次请求就能把这部作品的汉化版都捞出来。
            if let Ok(items) = ehentai_search(agent, &format!("artist:{tag} language:chinese")) {
                for candidate in items {
                    if seen.insert(candidate.provider_id.clone()) {
                        found.push(candidate);
                    }
                }
            }
        }
    }

    if found.is_empty() {
        return Ok(found);
    }

    // 按"看起来有多像"排序，再给最像的几条补详情：
    // title_jpn 才是能跟中文标题对上的那一份，页面上看到的罗马字/韩文名不管用。
    for candidate in found.iter_mut() {
        candidate.score = ehentai_prescore(&query.title, candidate);
    }
    found.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    for candidate in found.iter_mut().take(3) {
        fill_ehentai_detail(agent, candidate);
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
    found.truncate(6);
    Ok(found)
}

/// Kobo 是电子书商店，对"中文译名的漫画/小说"覆盖极好，而且商品页有
/// **副标题字段 = 原文名**（例：女友的真實樣貌 → 彼女フェイス），
/// 这正是我们最缺的"别名"信息。
///
/// 只取两件事：`og:` 系标签（标题/简介/封面）和副标题+作者。
/// 注意 robots.txt 里 `/*/search?*` 是 Disallow 的，所以这条路只适合
/// 手动触发或低频调用；批量导入时靠 provider 熔断器兜底。
fn search_kobo(agent: &ureq::Agent, query: &MetadataQuery) -> Result<Vec<MetadataCandidate>> {
    let search_url = format!(
        "https://www.kobo.com/tw/zh/search?query={}",
        urlencoding::encode(&query.title)
    );
    let html = get_html(agent, &search_url)?;
    let mut out = parse_kobo_search(&html);
    out.truncate(6);
    // 只补第 1 条的详情页（封面/作者/简介都在商品页）。实测每多打一次，
    // 被机器人拦截的概率明显上升，所以宁可少拿一条的详情。
    for candidate in out.iter_mut().take(1) {
        let Some(url) = candidate.url.clone() else {
            continue;
        };
        std::thread::sleep(Duration::from_millis(900));
        match get_html(agent, &url) {
            Ok(page) => {
                if let Some(detail) = parse_kobo_product(&page) {
                    if let Some(title) = detail.title {
                        candidate.title = title;
                    }
                    if detail.title_original.is_some() {
                        candidate.title_original = detail.title_original;
                    }
                    if detail.author.is_some() {
                        candidate.author = detail.author;
                    }
                    if detail.description.is_some() {
                        candidate.description = detail.description;
                    }
                    if detail.cover_url.is_some() {
                        candidate.cover_url = detail.cover_url;
                    }
                    if detail.nsfw {
                        candidate.nsfw = true;
                    }
                }
            }
            Err(error) => {
                eprintln!("[metadata] Kobo 详情读取失败 {url}: {error:#}");
            }
        }
    }
    Ok(out)
}

/// Kobo 商品页抽出来的字段。
#[derive(Default)]
struct KoboDetail {
    title: Option<String>,
    title_original: Option<String>,
    author: Option<String>,
    description: Option<String>,
    cover_url: Option<String>,
    nsfw: bool,
}

static KOBO_TITLE_ANCHOR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?s)<a[^>]*data-testid="title"[^>]*aria-label="([^"]{1,200})"[^>]*href="https://www\.kobo\.com/[a-z]{2}/[a-z]{2}/ebook/([A-Za-z0-9_\-]+)"#,
    )
    .expect("kobo title regex")
});

/// 卡片里紧跟在标题锚点后面的第一个 `<p>`，那就是原文名/副标题。
/// 真实页面的结构是 `<a …>中文名</a></h2><p …>原文名</p>`，
/// 而这个 `<a>` 的 class 列表本身就有四五百字符，所以跨度要放宽。
static KOBO_SUBTITLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)</a>.{0,80}?<p[^>]*>([^<]{1,160})</p>"#).expect("kobo subtitle regex")
});

/// 解析 Kobo 搜索结果页。
///
/// 注意 Kobo 的列表对同一个商品会渲染两份（移动版 + 桌面版卡片），所以锚点
/// 数量通常是结果数的两倍；副标题那个 `<p>` 是可选字段，数量更少。
/// 因此不能"按下标对齐两个数组"，只能逐张卡片取"锚点之后、下一张卡片之前"
/// 的第一个 `<p>`。
fn parse_kobo_search(html: &str) -> Vec<MetadataCandidate> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for captures in KOBO_TITLE_ANCHOR_RE.captures_iter(html) {
        let raw_title = captures
            .get(1)
            .map(|value| value.as_str())
            .unwrap_or_default();
        let id = captures
            .get(2)
            .map(|value| value.as_str())
            .unwrap_or_default();
        if id.is_empty() || !seen.insert(id.to_string()) {
            continue;
        }

        // Kobo 会把限制级标记塞进标题里，先剥掉。
        let nsfw = raw_title.contains("限制級") || raw_title.contains("限制级");
        let title = raw_title
            .replace("(此項目包含限制級內容)", "")
            .replace("(此项目包含限制级内容)", "")
            .trim()
            .to_string();
        if title.is_empty() {
            continue;
        }

        let mut candidate = MetadataCandidate::new("kobo", id.to_string(), title);
        candidate.url = Some(format!("https://www.kobo.com/tw/zh/ebook/{id}"));
        candidate.media_type = Some("漫画".to_string());
        candidate.nsfw = nsfw;

        // 只在"本卡片范围内"找副标题：从锚点结束到下一张卡片的锚点开始。
        if let Some(anchor) = captures.get(0) {
            let tail_start = anchor.end();
            let tail_end = html[tail_start..]
                .find("data-testid=\"title\"")
                .map(|offset| tail_start + offset)
                .unwrap_or(html.len());
            let tail = &html[tail_start..tail_end];
            if let Some(subtitle) = KOBO_SUBTITLE_RE
                .captures(tail)
                .and_then(|captures| captures.get(1))
                .map(|value| value.as_str().trim().to_string())
            {
                if !subtitle.is_empty() && subtitle != candidate.title {
                    candidate.title_original = Some(subtitle);
                }
            }
        }

        out.push(candidate);
    }
    out
}

/// 解析 Kobo 商品页：og 标签 + 副标题 + 作者。
fn parse_kobo_product(html: &str) -> Option<KoboDetail> {
    let raw_title = kobo_meta(html, "og:title")?;
    // og:title 形如「女友的真實樣貌 電子書 by 真白しらこ - Rakuten Kobo」
    let title = raw_title
        .split(" 電子書")
        .next()
        .unwrap_or(&raw_title)
        .trim()
        .to_string();

    // 作者：页面 <title> 里有「…電子書，作者 真白しらこ - EPUB | Rakuten Kobo…」
    let author = Regex::new(r#"<title[^>]*>[^<]*?作者\s*([^<\-|]{1,40})"#)
        .ok()
        .and_then(|re| re.captures(html))
        .and_then(|captures| captures.get(1))
        .map(|value| value.as_str().trim().to_string())
        .filter(|value| !value.is_empty());

    let description = kobo_meta(html, "og:description");
    let nsfw = description.as_deref().map(text_looks_adult).unwrap_or(false)
        || html.contains("黃色書刊")
        || html.contains("黄色书刊");

    Some(KoboDetail {
        title: Some(title),
        // twitter:data1 就是副标题（原文名）
        title_original: kobo_meta(html, "twitter:data1"),
        author,
        description,
        cover_url: kobo_meta(html, "og:image"),
        nsfw,
    })
}

/// 取一个 og / twitter 标签的 content。
fn kobo_meta(html: &str, property: &str) -> Option<String> {
    let pattern = format!(r#"<meta[^>]+(?:property|name)="{property}"[^>]+content="([^"]*)""#);
    Regex::new(&pattern)
        .ok()
        .and_then(|re| re.captures(html))
        .and_then(|captures| captures.get(1))
        .map(|value| decode_html_entities(value.as_str()))
        .filter(|value| !value.trim().is_empty())
}

/// 只做最基本的实体解码，够用即可。
fn kobo_decode_entities(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
}

/// 取一个 HTML 页面。Kobo 按 UA 做机器人拦截，所以这里用浏览器 UA；
/// 失败重试一次（中间歇一下），再失败就交给上层熔断器。
/// e-hentai 的成人内容提示页可以用 `nw=1` 这个 cookie 跳过，顺手带上。
fn get_html_with_cookie(agent: &ureq::Agent, url: &str, cookie: &str) -> Result<String> {
    if cookie.is_empty() {
        return get_html(agent, url);
    }
    let request = agent
        .get(url)
        .set("User-Agent", BROWSER_USER_AGENT)
        .set(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8",
        )
        .set("Accept-Language", "zh-TW,zh;q=0.9,en-US;q=0.8,en;q=0.7")
        .set("Accept-Encoding", "gzip, deflate")
        .set("Cookie", cookie);
    let response = request.call().context("请求页面失败")?;
    response.into_string().context("读取页面失败")
}

fn get_html(agent: &ureq::Agent, url: &str) -> Result<String> {
    let mut last_error: Option<anyhow::Error> = None;
    for attempt in 0..2 {
        // 头尽量凑成真实浏览器：Kobo 前面挂的是机器人拦截，
        // 缺 sec-fetch-* 这类头会更容易被判定成脚本。
        let request = agent
            .get(url)
            .set("User-Agent", BROWSER_USER_AGENT)
            .set(
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8",
            )
            .set("Accept-Language", "zh-TW,zh;q=0.9,en-US;q=0.8,en;q=0.7")
            .set("Accept-Encoding", "gzip, deflate")
            .set("Upgrade-Insecure-Requests", "1")
            .set("Sec-Fetch-Dest", "document")
            .set("Sec-Fetch-Mode", "navigate")
            .set("Sec-Fetch-Site", "none")
            .set("Sec-Fetch-User", "?1")
            .set("Cache-Control", "no-cache")
            .set("Pragma", "no-cache");
        match request.call() {
            Ok(response) => match response.into_string() {
                Ok(text) => return Ok(text),
                Err(error) => last_error = Some(error.into()),
            },
            Err(ureq::Error::Status(code, _)) if code == 403 || code == 429 => {
                // 触发机器人拦截了。立刻重试只会让 IP 更黑，直接放弃，
                // 交给上层的 provider 熔断器在接下来几分钟里跳过。
                return Err(anyhow::anyhow!(
                    "Kobo 触发了机器人拦截（HTTP {code}），稍后再试"
                ));
            }
            Err(error) => last_error = Some(error.into()),
        }
        if attempt == 0 {
            std::thread::sleep(Duration::from_millis(800));
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("Kobo 请求失败")))
}

static MELON_TITLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)<p class="item-ttl product_title">(.*?)</p>"#)
        .expect("Melonbooks title regex")
});
static MELON_MAKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?s)<p class="search-item-author-author ancillary_info">\s*<i[^>]*>\s*</i>\s*<a[^>]*>([^<]+)</a>"#,
    )
    .expect("Melonbooks maker regex")
});
static MELON_CATEGORY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)fa-folder[^>]*>\s*</i>\s*<a[^>]*>([^<]+)</a>"#)
        .expect("Melonbooks category regex")
});
static MELON_COVER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"data-src="([^"]+)""#).expect("Melonbooks cover regex"));

fn parse_melonbooks_search(html: &str) -> Vec<MetadataCandidate> {
    let mut out = Vec::new();
    for chunk in html.split("<li class=\"product_").skip(1) {
        let Some(quote) = chunk.find('"') else {
            continue;
        };
        let product_id = &chunk[..quote];
        if !product_id.chars().all(|ch| ch.is_ascii_digit()) {
            continue;
        }
        let block = &chunk[quote..];
        let Some(title) = first_capture(block, &MELON_TITLE_RE)
            .map(|raw| decode_html_entities(&strip_html_tags(raw)))
            .filter(|title| !title.trim().is_empty())
        else {
            continue;
        };
        let mut candidate =
            MetadataCandidate::new("melonbooks", product_id.to_string(), title.trim().to_string());
        candidate.url = Some(format!(
            "https://www.melonbooks.co.jp/detail/detail.php?product_id={product_id}"
        ));
        let maker = first_capture(block, &MELON_MAKER_RE)
            .map(|raw| decode_html_entities(raw).trim().to_string())
            .filter(|name| !name.is_empty());
        candidate.author = maker.clone();
        candidate.publisher = maker;
        candidate.cover_url = first_capture(block, &MELON_COVER_RE)
            .map(|raw| absolute_https_url(&decode_html_entities(raw)))
            .filter(|url| !url.is_empty());
        if let Some(category) = first_capture(block, &MELON_CATEGORY_RE) {
            let category = decode_html_entities(category).trim().to_string();
            if !category.is_empty() {
                candidate.genres.push(category);
            }
        }
        candidate.media_type = Some("同人".to_string());
        candidate.nsfw = true;
        out.push(candidate);
        if out.len() >= 6 {
            break;
        }
    }
    out
}

fn search_melonbooks(
    agent: &ureq::Agent,
    query: &MetadataQuery,
) -> Result<Vec<MetadataCandidate>> {
    let response = agent
        .get("https://www.melonbooks.co.jp/search/search.php")
        .query("mode", "search")
        .query("search_word", &query.title)
        .set("Referer", "https://www.melonbooks.co.jp/")
        .call()
        .context("Melonbooks 搜索请求失败")?;
    let html = response
        .into_string()
        .context("Melonbooks 搜索返回不是文本")?;
    Ok(parse_melonbooks_search(&html))
}

pub fn parse_google_books(response: &Value) -> Vec<MetadataCandidate> {
    let mut out = Vec::new();
    let Some(items) = response.get("items").and_then(Value::as_array) else {
        return out;
    };
    for item in items {
        let info = item.get("volumeInfo");
        let title = info
            .and_then(|value| value.get("title"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if title.is_empty() {
            continue;
        }
        let provider_id = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let mut candidate = MetadataCandidate::new("google_books", provider_id, title);
        candidate.description = info
            .and_then(|value| value.get("description"))
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.author = info
            .and_then(|value| value.get("authors"))
            .and_then(Value::as_array)
            .and_then(|authors| authors.first())
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.year = info
            .and_then(|value| value.get("publishedDate"))
            .and_then(Value::as_str)
            .and_then(|date| date.get(0..4))
            .and_then(|year| year.parse().ok());
        candidate.genres = info
            .and_then(|value| value.get("categories"))
            .and_then(Value::as_array)
            .map(|categories| {
                categories
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        candidate.cover_url = info
            .and_then(|value| value.get("imageLinks"))
            .and_then(|links| links.get("thumbnail"))
            .and_then(Value::as_str)
            .map(str::to_string);
        candidate.url = info
            .and_then(|value| value.get("infoLink"))
            .and_then(Value::as_str)
            .map(str::to_string);
        out.push(candidate);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试用的查询构造器（MetadataQuery 没有 Default）。
    fn test_query(title: &str, nsfw_hint: bool) -> MetadataQuery {
        MetadataQuery {
            title: title.to_string(),
            author: None,
            category: "manga".to_string(),
            volume: None,
            language: None,
            bangumi_token: None,
            proxy: None,
            enable_adult_stores: false,
            nsfw_hint,
            force: false,
        }
    }

    /// 真实搜索结果页的片段（2026-09-11 抓的 e-hentai 页面结构）。
    const EHENTAI_SEARCH_HTML: &str = r##"
    <table class="itg gltc"><tbody>
    <tr>
        <td class="gl1e"><div><a href="https://e-hentai.org/g/2014208/bfbd100db6/"><img alt="cover" src="https://ehgt.org/t/0/ab/cover.jpg"></a></div></td>
        <td colspan="4" class="gl2m">
            <div class="gl3m glname"><a href="https://e-hentai.org/g/2014208/bfbd100db6/"><div class="glink">[闲的无聊的东坡居士] 没落贵族</div><div><div class="gt" title="language:chinese">chinese</div><div class="gt" title="artist:kyockcho">kyockcho</div></div></a></td>
            <td class="gl4c glhide"><div><a href="https://e-hentai.org/uploader/abc">uploader</a></div><div>42 pages</div></td>
    </tr>
    <tr>
        <td class="gl1e"><div><a href="https://e-hentai.org/g/3324994/1f6fd0a1df/"><img alt="cover" src="https://ehgt.org/t/1/cd/cover2.jpg"></a></div></td>
        <td colspan="4" class="gl2m">
            <div class="gl3m glname"><a href="https://e-hentai.org/g/3324994/1f6fd0a1df/"><div class="glink">[Kyockchokyock (Kyockcho)] Maid Education. -Noboru Kizoku Rurikawa Tsubaki- | メイド教育。-没落貴族 瑠璃川椿- [Chinese] [Digital]</div><div><div class="gt" title="language:chinese">chinese</div><div class="gt" title="group:kyockchokyock">kyockchokyock</div><div class="gt" title="artist:kyockcho">kyockcho</div></div></a></td>
            <td class="gl4c glhide"><div><a href="https://e-hentai.org/uploader/def">uploader2</a></div><div>31 pages</div></td>
    </tr>
    </tbody></table>
    "##;

    #[test]
    fn parses_ehentai_search_results() {
        let found = parse_ehentai_search(EHENTAI_SEARCH_HTML, 4);
        assert_eq!(found.len(), 2, "两张结果卡片都该解析出来");

        let first = &found[0];
        assert_eq!(first.provider, "ehentai");
        assert_eq!(first.provider_id, "2014208");
        assert!(first.nsfw);
        assert_eq!(
            first.url.as_deref(),
            Some("https://e-hentai.org/g/2014208/bfbd100db6/")
        );
        assert_eq!(first.author.as_deref(), Some("kyockcho"));
        assert!(first.genres.iter().any(|tag| tag == "chinese"));

        let second = &found[1];
        assert_eq!(second.provider_id, "3324994");
        assert!(second.title.contains("瑠璃川椿"));
    }

    #[test]
    fn ehentai_row_without_title_is_skipped() {
        let html = r#"<a href="https://e-hentai.org/g/1/abcdef1234/"><div class="glink"></div>"#;
        assert!(parse_ehentai_search(html, 4).is_empty());
    }

    /// 简体中文作品名 vs 繁体官方名：折到同一写法后要能判成"包含"。
    #[test]
    fn exact_title_fallback_breaks_the_tie() {        // 進撃の巨人：mangadex 给英文名、bangumi 给中文名，分数都是 1.0。
        // 中英文标题互不包含，且都没有原文名 → best_match 判成"不确定"。
        let mut english = MetadataCandidate::new("mangadex", "1".to_string(), "Attack on Titan".to_string());
        english.score = 1.0;
        let mut chinese = MetadataCandidate::new("bangumi", "2".to_string(), "进击的巨人".to_string());
        chinese.score = 1.0;
        let candidates = vec![english, chinese];

        assert!(best_match(&candidates, "manga").is_none(), "并列且不相关时本来会放弃");
        // 兜底：谁的标题（折叠简繁后）跟查询完全一致就选谁。
        let picked = exact_title_fallback(&candidates, "進撃の巨人", 0.9).expect("兜底该定案");
        assert_eq!(picked.provider, "bangumi");
    }

    /// 真实事故（2026-10-14）：2 字作品名遇上异体字，永远拿不到采纳分。
    ///
    /// 本地作品名「亚人」，bangumi 候选「亜人」——`亜`/`亚` 是异体字，
    /// `normalize_title` 两边都折成「亚人」，但**原文不同一**，于是
    /// 早返回的"原文相等"判不到，落进 substring 分支被 2 字查询封顶 0.75，
    /// 低于 0.9 采纳阈值 → 整部漫画元数据全丢（实测 12 条候选全是 0.75）。
    #[test]
    fn short_cjk_title_matches_via_variant_folding() {
        // 「亜人」必须判成 exact 1.0，而不是被封顶的 0.75
        let (score, kind, _) = match_title("亚人", "亚人", "亜人");
        assert_eq!(kind, "exact", "异体字折叠后应判 exact，实际 {kind}（{score}）");
        assert!(score >= 0.9, "应越过采纳阈值，实际 {score}");

        // 繁体同样要能折过来
        let (score, kind, _) = match_title("亚人", "亚人", "亞人");
        assert_eq!(kind, "exact");
        assert!(score >= 0.9);

        // 多一个 token 的就是不同条目，不能给满分（否则「亚人 (1)」会和「亚人」混为一谈）
        let (score, _, _) = match_title("亚人", "亚人", "亜人 (1)");
        assert!(score < 0.9, "带序号后缀的不该满分，实际 {score}");
    }

    /// 真实事故（2026-10-14 同一次排查）：别名命中不能无条件穿透短查询封顶。
    ///
    /// 查 2 字作品名「亚人」时，bangumi 把一堆日本插画技法书标成 alias 命中，
    /// 原来的 `score.max(0.98)` 把它们全部抬到 0.9，十二条并列 →
    /// `titles_related` 判"说不清" → 正确条目被淹没、一条都不采纳。
    #[test]
    fn short_query_alias_floor_requires_real_title_match() {
        // 反例：标题里根本没有「亚人」，别名标记不该把它抬到 0.98
        let mut junk = MetadataCandidate::new(
            "bangumi",
            "9".to_string(),
            "キャラクターデザインの教科書 メイキングで学ぶ魅力的な人物イラストの描き方"
                .to_string(),
        );
        junk.matched_alias = true;
        junk.media_type = Some("漫画".to_string());
        score_candidate("亚人", &mut junk);
        assert!(
            junk.score < 0.9,
            "标题里没有查询串的假别名不该过阈值，实际 {}（kind={}）",
            junk.score,
            junk.match_kind
        );
        assert!(
            !junk.matched_alias,
            "站不住脚的别名标记应被清掉，否则下游还会当它是高置信"
        );

        // 正例：标题确实（折叠简繁后）就是查询本身 → 别名/精确命中照常高置信
        let mut good = MetadataCandidate::new("bangumi", "68459".to_string(), "亜人".to_string());
        good.matched_alias = true;
        good.media_type = Some("漫画".to_string());
        score_candidate("亚人", &mut good);
        assert!(
            good.score >= 0.9,
            "真·同一部作品必须能过阈值，实际 {}",
            good.score
        );
    }

    /// 回归保护：短查询封顶规则本身不能被这次改动破坏。
    ///
    /// 原规则防的是「巨人」这类**片段**误配长标题，必须继续生效。
    #[test]
    fn short_query_substring_cap_still_holds() {        let (score, kind, alias) =
            match_title("巨人", "巨人", "進撃の巨人");
        assert!(
            score <= 0.75,
            "「巨人」这种片段命中仍须封顶，实际 {score}（{kind}/{alias}）"
        );
        // 真正的恶搞本子标题也必须压在阈值下
        let (score, _, _) = match_title(
            "巨人",
            "巨人",
            "はッ! 自分は家畜以下の巨人の性奴○であります",
        );
        assert!(score <= 0.75, "片段命中不该过阈值，实际 {score}");
    }

    #[test]
    fn non_nsfw_work_is_not_auto_matched_by_doujin_source() {        // 真实事故：查「進撃の巨人」，DLsite 上一个恶搞本子（系列里带原作名）0.9 被采纳。
        let mut parody = MetadataCandidate::new(
            "dlsite",
            "RJ1".to_string(),
            "はッ! 自分は家畜以下の巨人の性奴○であります".to_string(),
        );
        parody.score = 0.9;
        parody.nsfw = true;
        parody.media_type = Some("漫画".to_string());
        let mut official = MetadataCandidate::new("bangumi", "2".to_string(), "進撃の巨人".to_string());
        official.score = 0.9;
        official.media_type = Some("漫画".to_string());
        let candidates = vec![parody, official];

        // 作品本身不是 R18：同人/商店源被排除，正篇（bangumi）胜出。
        let picked = best_match_filtered(&candidates, "manga", false)
            .expect("正篇应该能定案");
        assert_eq!(picked.provider, "bangumi");
        assert_eq!(picked.title, "進撃の巨人");

        // 只剩同人源结果时不硬塞：宁可让人工挑。
        let only_parody = vec![candidates[0].clone()];
        assert!(best_match_filtered(&only_parody, "manga", false).is_none());
    }

    #[test]
    fn short_fragment_substring_cannot_auto_adopt() {
        // 「巨人」是两字片段，被包含也不能冲上自动采纳线（0.85）。
        let query = test_query("巨人", false);
        let mut candidate = MetadataCandidate::new(
            "dlsite",
            "RJ1".to_string(),
            "はッ! 自分は家畜以下の巨人の性奴○であります".to_string(),
        );
        candidate.media_type = Some("漫画".to_string());
        score_found(&query, std::slice::from_mut(&mut candidate));
        assert!(
            candidate.score < 0.85,
            "两字片段不该能定案，实际 {}",
            candidate.score
        );
    }

    #[test]
    fn search_variants_skip_two_char_suffixes() {
        let variants = search_title_variants("进击的巨人");
        assert!(
            !variants.iter().any(|value| value.chars().count() == 2),
            "不该再生成 2 字片段: {variants:?}"
        );
    }

    #[test]
    fn folds_simplified_and_traditional_before_matching() {
        let mut candidate = MetadataCandidate::new(
            "ehentai",
            "3324994".to_string(),
            "[Kyockchokyock (Kyockcho)] Maid Education. [Chinese]".to_string(),
        );
        candidate.title_original = Some("メイド教育。-没落貴族 瑠璃川椿-".to_string());
        let query = test_query("没落贵族瑠璃川椿", true);
        score_found(&query, std::slice::from_mut(&mut candidate));
        assert!(
            candidate.score >= 0.85,
            "折简繁后应该命中，实际 {}",
            candidate.score
        );
        assert_eq!(candidate.match_kind, "substring");

    }

    #[test]
    fn search_variants_include_other_script() {
        let variants = search_title_variants("枫与铃");
        assert!(
            variants.iter().any(|value| value == "楓與鈴"),
            "应生成繁体写法，实际 {variants:?}"
        );
        let variants = search_title_variants("沒落貴族瑠璃川椿");
        assert!(
            variants.iter().any(|value| value == "瑠璃川椿"),
            "应保留能命中的汉字片段，实际 {variants:?}"
        );
        assert!(
            variants.iter().any(|value| value == "没落贵族瑠璃川椿"),
            "应生成简体写法，实际 {variants:?}"
        );
    }

    #[test]
    fn finds_dlsite_product_id_in_title() {
        assert_eq!(
            dlsite_product_id("むちむち大百科 BJ019570").as_deref(),
            Some("BJ019570")
        );
        assert_eq!(
            dlsite_product_id("[RJ01544625] なんとか").as_deref(),
            Some("RJ01544625")
        );
        assert_eq!(dlsite_product_id("没落贵族瑠璃川椿"), None);
    }

    #[test]
    fn takes_dlsite_author_from_og_title() {
        let html = r#"<meta property="og:title" content="むちむち大百科 [たこりーな画伯] | DLsite">
            <meta property="og:image" content="https://img.dlsite.jp/x.jpg">"#;
        let fallback = MetadataCandidate::new("dlsite", "BJ019570".to_string(), "むちむち大百科".to_string());
        let parsed = parse_dlsite_product_page(html, &fallback);
        assert_eq!(parsed.author.as_deref(), Some("たこりーな画伯"));
        assert_eq!(
            parsed.cover_url.as_deref(),
            Some("https://img.dlsite.jp/x.jpg")
        );
    }

    /// 唯一的成人源名单：成员/顺序 = ehentai / nhentai / dlsite / melonbooks。
    /// 合并前 `is_nsfw_source`（拦"非 R18 作品被成人源定案"）和
    /// `is_nsfw_focus_source`（R18 作品先跑这批源）各一份，这里一并钉住。
    #[test]
    fn adult_source_list_is_the_single_source_of_truth() {
        assert_eq!(ADULT_SOURCES, ["ehentai", "nhentai", "dlsite", "melonbooks"]);
        // 本子先跑同人志两家：数据最全、找得到概率最大。
        assert!(is_adult_source("ehentai"));
        assert!(is_adult_source("nhentai"));
        // 成人商店源（开了才参与）也在第一批：商业成人作品只在它们上面。
        assert!(is_adult_source("dlsite"));
        assert!(is_adult_source("melonbooks"));
        assert!(!is_adult_source("bangumi"));
        assert!(!is_adult_source("kobo"));
    }

    #[test]
    fn skips_secondary_sources_once_doujinshi_is_complete() {
        let query = test_query("没落贵族", true);
        let mut complete =
            MetadataCandidate::new("ehentai", "1".to_string(), "没落贵族".to_string());
        complete.author = Some("kyockcho".to_string());
        complete.cover_url = Some("https://example.com/c.jpg".to_string());
        assert!(skip_secondary_enrichment(&query, &[complete]));

        // 缺作者或封面时不能跳，否则拿不到这些关键字段。
        let mut partial =
            MetadataCandidate::new("ehentai", "1".to_string(), "没落贵族".to_string());
        partial.author = Some("kyockcho".to_string());
        assert!(!skip_secondary_enrichment(&query, &[partial]));

        // 普通漫画不受影响。
        let plain = test_query("没落贵族", false);
        let mut normal =
            MetadataCandidate::new("bangumi", "1".to_string(), "没落贵族".to_string());
        normal.author = Some("x".to_string());
        normal.cover_url = Some("https://example.com/c.jpg".to_string());
        assert!(!skip_secondary_enrichment(&plain, &[normal]));
    }

    #[test]
    fn equal_scores_are_ordered_by_richness_not_by_source() {
        // 不针对任何源加权：谁的数据全就用谁。
        let mut rich = MetadataCandidate::new("nhentai", "1".to_string(), "没落贵族 瑠璃川椿".to_string());
        rich.score = 0.9;
        rich.author = Some("kyockcho".to_string());
        rich.cover_url = Some("https://example.com/cover.jpg".to_string());
        rich.media_type = Some("漫画".to_string());
        let mut thin = MetadataCandidate::new("ehentai", "2".to_string(), "没落贵族 瑠璃川椿 汉化版".to_string());
        thin.score = 0.9;
        let sorted = dedupe_and_sort(vec![thin, rich]);
        assert_eq!(sorted[0].provider, "nhentai");
    }

    #[test]
    fn parses_bangumi() {
        let response = json!({
            "data": [{
                "id": 123,
                "name": "ONE PIECE",
                "name_cn": "海贼王",
                "summary": "冒险故事",
                "date": "1997-12-24",
                "images": { "large": "https://example.com/cover.jpg" },
                "tags": [{ "name": "漫画" }, { "name": "冒险" }],
                "infobox": [{ "key": "作者", "value": "尾田荣一郎" }]
            }]
        });
        let candidates = parse_bangumi(&response);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].title, "海贼王");
        assert_eq!(candidates[0].author.as_deref(), Some("尾田荣一郎"));
        assert_eq!(candidates[0].year, Some(1997));
    }

    #[test]
    fn upgrades_volume_cover_to_800() {
        assert_eq!(
            upgrade_cover_url("https://lain.bgm.tv/r/200/pic/cover/l/b0/1e/305468_1ZWc1.jpg"),
            "https://lain.bgm.tv/r/800/pic/cover/l/b0/1e/305468_1ZWc1.jpg"
        );
        assert_eq!(
            upgrade_cover_url("https://lain.bgm.tv/pic/cover/l/b0/1e/305468_1ZWc1.jpg"),
            "https://lain.bgm.tv/r/800/pic/cover/l/b0/1e/305468_1ZWc1.jpg"
        );
        assert_eq!(
            upgrade_cover_url("https://lain.bgm.tv/r/800/pic/cover/l/b0/1e/305468.jpg"),
            "https://lain.bgm.tv/r/800/pic/cover/l/b0/1e/305468.jpg"
        );
        assert_eq!(
            upgrade_cover_url("https://cdn.kobo.com/book-images/x/1200/1200/False/a.jpg"),
            "https://cdn.kobo.com/book-images/x/1200/1200/False/a.jpg"
        );
    }

    #[test]
    fn normalizes_cover_url_to_https() {
        assert_eq!(
            normalize_cover_url("http://lain.bgm.tv/pic/cover/l/15/e1/3510.jpg"),
            "https://lain.bgm.tv/pic/cover/l/15/e1/3510.jpg"
        );
        assert_eq!(
            normalize_cover_url("https://lain.bgm.tv/pic/cover/l/15/e1/3510.jpg"),
            "https://lain.bgm.tv/pic/cover/l/15/e1/3510.jpg"
        );
        assert_eq!(
            normalize_volume_cover_url("https://lain.bgm.tv/pic/cover/l/15/e1/3510.jpg"),
            "https://lain.bgm.tv/r/200/pic/cover/l/15/e1/3510.jpg"
        );
        assert_eq!(
            normalize_volume_cover_url("https://lain.bgm.tv/r/200/pic/cover/l/15/e1/3510.jpg"),
            "https://lain.bgm.tv/r/200/pic/cover/l/15/e1/3510.jpg"
        );
    }

    #[test]
    fn parses_main_volume_titles_only() {
        let series = vec![
            "ONE PIECE".to_string(),
            "航海王".to_string(),
            "海贼王".to_string(),
        ];
        assert_eq!(
            parse_volume_title("ONE PIECE (1)", &series),
            Some((1, None))
        );
        assert_eq!(
            parse_volume_title("ONE PIECE 第1卷", &series),
            Some((1, None))
        );
        assert_eq!(
            parse_volume_title("ONE PIECE CHOPPER’s 1", &series),
            None
        );
        assert_eq!(
            parse_volume_title("ONE PIECE episode A (2)", &series),
            None
        );
        assert_eq!(
            parse_volume_title("ONE PIECE コビー似の小日山~ウリふたつなぎの大秘宝~ (3)", &series),
            None
        );

        let hunter = vec!["HUNTER×HUNTER".to_string(), "猎人".to_string()];
        assert_eq!(
            parse_volume_title("猎人（1）出发的日子", &hunter),
            Some((1, Some("出发的日子".to_string())))
        );
        assert_eq!(
            parse_volume_title("HUNTER×HUNTER 第0卷 酷拉皮卡追忆篇", &hunter),
            Some((0, Some("酷拉皮卡追忆篇".to_string())))
        );
    }

    #[test]
    fn parses_anilist() {
        let response = json!({
            "data": { "Page": { "media": [{
                "id": 30013,
                "title": { "romaji": "One Piece", "english": "One Piece", "native": "ワンピース" },
                "description": "Gol D. Roger",
                "startDate": { "year": 1997 },
                "coverImage": { "large": "https://example.com/cover.jpg" },
                "genres": ["Adventure"],
                "siteUrl": "https://anilist.co/manga/30013",
                "staff": { "edges": [{ "role": "Story & Art", "node": { "name": { "full": "Eiichiro Oda" } } }] }
            }] } }
        });
        let candidates = parse_anilist(&response);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].title, "One Piece");
        assert_eq!(candidates[0].author.as_deref(), Some("Eiichiro Oda"));
        assert_eq!(candidates[0].year, Some(1997));
    }

    #[test]
    fn parses_jikan_and_scores() {
        let response = json!({
            "data": [{
                "mal_id": 13,
                "title": "One Piece",
                "title_japanese": "ワンピース",
                "synopsis": "Adventure",
                "published": { "prop": { "from": { "year": 1997 } } },
                "images": { "jpg": { "large_image_url": "https://example.com/cover.jpg" } },
                "url": "https://myanimelist.net/manga/13",
                "authors": [{ "name": "Eiichiro Oda" }],
                "genres": [{ "name": "Adventure" }]
            }]
        });
        let mut candidates = parse_jikan(&response);
        score_candidate("One Piece", &mut candidates[0]);
        assert!(candidates[0].score > 0.9);
    }

    #[test]
    fn category_bonus_prefers_matching_media_type() {
        let query = MetadataQuery {
            title: "海贼王".to_string(),
            author: None,
            category: "manga".to_string(),
            volume: None,
            language: Some("zh".to_string()),
            bangumi_token: None,
            proxy: None,
            enable_adult_stores: false,
        nsfw_hint: false,
            force: false,
    };

        let mut manga = MetadataCandidate::new("bangumi", "1".to_string(), "海贼王".to_string());
        manga.media_type = Some("漫画".to_string());
        manga.score = 0.6;
        apply_category_bonus(&query, &mut manga);
        assert!(manga.score > 0.6);

        let mut novel = MetadataCandidate::new("bangumi", "2".to_string(), "海贼王".to_string());
        novel.media_type = Some("小说".to_string());
        novel.score = 0.6;
        apply_category_bonus(&query, &mut novel);
        assert!(novel.score < 0.6);
    }

    #[test]
    fn expands_chinese_aliases() {
        let aliases = alias_variants("海贼王");
        assert!(aliases.iter().any(|alias| alias == "航海王"));
        assert!(aliases.iter().any(|alias| alias == "ONE PIECE"));
    }

    #[test]
    fn parses_mangaupdates_response() {
        let response = json!({
            "results": [{
                "record": {
                    "series_id": 22824373003i64,
                    "title": "Maid Kyouiku",
                    "year": 2021,
                    "description": "An adult doujinshi story",
                    "image": { "url": "https://example.com/mu.jpg" },
                    "genres": [{ "genre": "Adult" }, { "genre": "Doujinshi" }]
                }
            }]
        });
        let candidates = parse_mangaupdates(&response);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].provider, "mangaupdates");
        assert_eq!(candidates[0].provider_id, "22824373003");
        assert_eq!(candidates[0].year, Some(2021));
        assert!(candidates[0].nsfw);
        assert_eq!(candidates[0].cover_url.as_deref(), Some("https://example.com/mu.jpg"));
        assert_eq!(
            candidates[0].url.as_deref(),
            Some("https://www.mangaupdates.com/series.html?id=22824373003")
        );
    }

    #[test]
    fn parses_shikimori_response() {
        let response = json!([{
            "id": 155846,
            "name": "Maid Kyouiku",
            "russian": "Воспитание горничной",
            "japanese": "メイド教育",
            "kind": "doujin",
            "aired_on": "2021-04-29",
            "description": "desc",
            "image": { "original": "https://example.com/shiki.jpg" },
            "genres": [{ "name": "Hentai" }]
        }]);
        let candidates = parse_shikimori(&response);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].provider_id, "155846");
        assert_eq!(candidates[0].title_original.as_deref(), Some("メイド教育"));
        assert_eq!(candidates[0].year, Some(2021));
        assert!(candidates[0].nsfw);
        assert!(candidates[0].alt_titles.iter().any(|title| title == "メイド教育"));
        assert_eq!(
            candidates[0].url.as_deref(),
            Some("https://shikimori.one/mangas/155846")
        );
    }

    #[test]
    fn parses_kitsu_response() {
        let response = json!({
            "data": [{
                "id": "123",
                "attributes": {
                    "titles": { "en": "One Piece", "ja_jp": "ワンピース" },
                    "synopsis": "Adventure",
                    "startDate": "1997-07-22",
                    "coverImage": { "large": "https://example.com/kitsu.jpg" },
                    "ageRating": "R18"
                }
            }]
        });
        let candidates = parse_kitsu(&response);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].title, "One Piece");
        assert_eq!(candidates[0].title_original.as_deref(), Some("ワンピース"));
        assert_eq!(candidates[0].year, Some(1997));
        assert!(candidates[0].nsfw);
        assert_eq!(candidates[0].url.as_deref(), Some("https://kitsu.io/manga/123"));
    }

    #[test]
    fn parses_openlibrary_response() {
        let response = json!({
            "docs": [{
                "key": "/works/OL123W",
                "title": "One Piece",
                "author_name": ["Eiichiro Oda"],
                "first_publish_year": 1997,
                "cover_i": 12345,
                "subject": ["Manga", "Adult"]
            }]
        });
        let candidates = parse_openlibrary(&response);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].author.as_deref(), Some("Eiichiro Oda"));
        assert_eq!(candidates[0].year, Some(1997));
        assert!(candidates[0].nsfw);
        assert_eq!(
            candidates[0].cover_url.as_deref(),
            Some("https://covers.openlibrary.org/b/id/12345-L.jpg")
        );
        assert_eq!(
            candidates[0].url.as_deref(),
            Some("https://openlibrary.org/works/OL123W")
        );
    }

    #[test]
    fn parses_ndl_response() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss><channel>
          <item>
            <title>吾輩は猫である</title>
            <creator>夏目漱石</creator>
            <publisher>岩波書店</publisher>
            <date>1905-01-01</date>
            <link>https://ndlsearch.ndl.go.jp/books/R100000002-I000000000000</link>
          </item>
        </channel></rss>"#;
        let candidates = parse_ndl(xml).expect("NDL XML should parse");
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].title, "吾輩は猫である");
        assert_eq!(candidates[0].author.as_deref(), Some("夏目漱石"));
        assert_eq!(candidates[0].publisher.as_deref(), Some("岩波書店"));
        assert_eq!(candidates[0].year, Some(1905));
        assert_eq!(candidates[0].media_type.as_deref(), Some("书籍"));
    }

    #[test]
    fn parses_dlsite_search_and_product_page() {
        let search_html = r##"
        <li data-list_item_product_id="RJ324166" data-worktype="MNG" class="search_result_img_box_inner">
          <thumb-with-ng-filter-block alt="メイド教育-没落貴族 瑠璃川椿-"></thumb-with-ng-filter-block>
          <dd class="work_name"><div><a href="https://www.dlsite.com/maniax/work/=/product_id/RJ324166.html" title="メイド教育-没落貴族 瑠璃川椿-">メイド教育-没落貴族 瑠璃川椿-</a></div></dd>
          <dd class="maker_name"><a href="https://www.dlsite.com/maniax/circle/profile/=/maker_id/RG32459.html">きょくちょ局</a></dd>
          <img src="//img.dlsite.jp/modpub/images2/work/doujin/RJ325000/RJ324166_img_main.jpg" />
        </li>"##;
        let response = json!({ "search_result": search_html });
        let candidates = parse_dlsite_search(&response);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].provider, "dlsite");
        assert_eq!(candidates[0].provider_id, "RJ324166");
        assert_eq!(candidates[0].title, "メイド教育-没落貴族 瑠璃川椿-");
        assert_eq!(candidates[0].publisher.as_deref(), Some("きょくちょ局"));
        assert_eq!(candidates[0].media_type.as_deref(), Some("漫画"));
        assert!(candidates[0].nsfw);
        assert_eq!(
            candidates[0].cover_url.as_deref(),
            Some("https://img.dlsite.jp/modpub/images2/work/doujin/RJ325000/RJ324166_img_main.jpg")
        );

        let product_html = r##"
        <html><head>
          <meta property="og:description" content="名門貴族の物語" />
          <meta property="og:image" content="https://img.dlsite.jp/modpub/images2/work/doujin/RJ325000/RJ324166_img_main.jpg" />
        </head><body>
          <h1 itemprop="name" id="work_name">メイド教育-没落貴族 瑠璃川椿-</h1>
          <span itemprop="brand" class="maker_name"><a href="/x">きょくちょ局</a></span>
          <table>
            <tr><th>作者</th><td><a href="/x">きょくちょ</a></td></tr>
            <tr><th>販売日</th><td><a href="/x">2021-04-29</a></td></tr>
            <tr><th>作品形式</th><td><div class="work_genre"><a href="/x"><span class="icon_MNG" title="マンガ">マンガ</span></a></div></td></tr>
            <tr><th>ジャンル</th><td><div class="main_genre"><a href="/x">おっぱい</a><a href="/x">メイド</a></div></td></tr>
          </table>
        </body></html>"##;
        let updated = parse_dlsite_product_page(product_html, &candidates[0]);
        assert_eq!(updated.author.as_deref(), Some("きょくちょ"));
        assert_eq!(updated.year, Some(2021));
        assert_eq!(updated.media_type.as_deref(), Some("マンガ"));
        assert_eq!(updated.genres, vec!["おっぱい", "メイド", "R18"]);
        assert!(updated.description.as_deref().unwrap_or_default().contains("名門貴族"));
    }

    #[test]
    fn parses_melonbooks_search() {
        let html = r##"<li class="product_3847865">
            <div class="item-image">
                <a href="/detail/detail.php?product_id=3847865" title="テスト同人誌">
                    <div class="item-thumbnail">
                        <img class="lazyload" src="//example.com/placeholder.jpg" data-src="//melonbooks.akamaized.net/image.php?image=214000016059.jpg&amp;c=0&amp;aa=0" />
                    </div>
                </a>
            </div>
            <div class="item-meta">
                <a href="/detail/detail.php?product_id=3847865"><p class="item-ttl product_title">テスト同人誌</p></a>
                <p class="search-item-author-author ancillary_info"><i class="fa-regular fa-circle fa-fw" aria-hidden="true"></i><a href="/maker" title="テストサークル">テストサークル</a></p>
                <p class="search-item-author-author ancillary_info"><i class="fa-regular fa-folder fa-fw" aria-hidden="true"></i><a href="/category">同人誌</a></p>
            </div>
        </li>"##;
        let candidates = parse_melonbooks_search(html);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].provider, "melonbooks");
        assert_eq!(candidates[0].provider_id, "3847865");
        assert_eq!(candidates[0].title, "テスト同人誌");
        assert_eq!(candidates[0].author.as_deref(), Some("テストサークル"));
        assert_eq!(candidates[0].publisher.as_deref(), Some("テストサークル"));
        assert!(candidates[0].genres.iter().any(|genre| genre == "同人誌"));
        assert!(candidates[0].nsfw);
        assert_eq!(
            candidates[0].url.as_deref(),
            Some("https://www.melonbooks.co.jp/detail/detail.php?product_id=3847865")
        );
        assert!(candidates[0]
            .cover_url
            .as_deref()
            .unwrap_or_default()
            .starts_with("https://melonbooks.akamaized.net/"));
    }

    #[test]
    fn adult_stores_are_opt_in_by_default() {
        let query: MetadataQuery = serde_json::from_value(json!({
            "title": "test",
            "author": null,
            "category": "manga",
            "volume": null,
            "language": null,
            "bangumi_token": null,
            "proxy": null
        }))
        .expect("MetadataQuery should deserialize without adult store flag");
        assert!(!query.enable_adult_stores);
    }

    #[test]
    fn provider_circuit_opens_after_repeated_failures() {
        fn failing_provider(
            _agent: &ureq::Agent,
            _query: &MetadataQuery,
        ) -> Result<Vec<MetadataCandidate>> {
            Err(anyhow::anyhow!("intentional test failure"))
        }

        let query = MetadataQuery {
            title: "circuit-test".to_string(),
            author: None,
            category: "manga".to_string(),
            volume: None,
            language: Some("zh".to_string()),
            bangumi_token: None,
            proxy: None,
            enable_adult_stores: false,
        nsfw_hint: false,
            force: false,
    };
        let key = provider_circuit_key("test_circuit_provider", &query);
        if let Ok(mut states) = PROVIDER_FAILURES.lock() {
            states.remove(&key);
        }
        let agent = agent(None);
        let _ = run_provider(&agent, &query, "test_circuit_provider", failing_provider, 0);
        let _ = run_provider(&agent, &query, "test_circuit_provider", failing_provider, 0);
        assert!(provider_circuit_open(&key));
        if let Ok(mut states) = PROVIDER_FAILURES.lock() {
            states.remove(&key);
        }
    }

    #[test]
    fn provider_registry_selects_by_category_and_adult_flag() {
        let manga_primary = provider_specs("manga", ProviderTier::Primary, false, false);
        let names: Vec<&str> = manga_primary.iter().map(|spec| spec.name).collect();
        assert!(names.contains(&"bangumi"));
        assert!(names.contains(&"mangadex"));
        assert!(!names.contains(&"google_books"));
        assert!(!names.contains(&"dlsite"));
        assert!(!names.contains(&"melonbooks"));

        let adult_primary = provider_specs("manga", ProviderTier::Primary, true, false);
        let adult_names: Vec<&str> = adult_primary.iter().map(|spec| spec.name).collect();
        assert!(adult_names.contains(&"dlsite"));
        assert!(adult_names.contains(&"melonbooks"));

        let novel_primary = provider_specs("novel", ProviderTier::Primary, false, false);
        let novel_names: Vec<&str> = novel_primary.iter().map(|spec| spec.name).collect();
        assert!(novel_names.contains(&"google_books"));
        assert!(!novel_names.contains(&"mangadex"));

        let secondary = provider_specs("manga", ProviderTier::Secondary, false, false);
        let enrichment: Vec<&str> = secondary
            .iter()
            .filter(|spec| spec.enrichment)
            .map(|spec| spec.name)
            .collect();
        assert!(enrichment.contains(&"mangaupdates"));
        assert!(enrichment.contains(&"shikimori"));
    }

    #[test]
    fn adult_text_detection_avoids_hero_false_positive() {
        assert!(!text_looks_adult("The hero saves the world"));
        assert!(!text_looks_adult("Zero to One"));
        assert!(text_looks_adult("Adult content"));
        assert!(text_looks_adult("Doujinshi"));
        assert!(text_looks_adult("R-18"));
        assert!(text_looks_adult("18+"));
        assert!(text_looks_adult("成人向"));
        assert!(text_looks_adult("エロ"));
    }

    #[test]
    fn enrich_merges_fields_and_nsfw_across_sources() {
        let mut best = MetadataCandidate::new("bangumi", "1".to_string(), "Maid Kyouiku".to_string());
        best.score = 0.9;
        let mut other = MetadataCandidate::new("mangadex", "2".to_string(), "Maid Kyouiku".to_string());
        other.author = Some("Kyockcho".to_string());
        other.publisher = Some("Circle".to_string());
        other.nsfw = true;
        other.genres = vec!["Doujinshi".to_string()];
        other.alt_titles = vec!["メイド教育".to_string()];

        let merged = enrich_candidate(best, &[other]);
        assert_eq!(merged.author.as_deref(), Some("Kyockcho"));
        assert_eq!(merged.publisher.as_deref(), Some("Circle"));
        assert!(merged.nsfw);
        assert!(merged.genres.iter().any(|genre| genre == "Doujinshi"));
        assert!(merged.alt_titles.iter().any(|title| title == "メイド教育"));
    }

    /// 作者 / 画家"是不是同一个人" —— 只认字符串层面能证明的。
    #[test]
    fn same_person_detection_folds_script_and_case() {
        // 同一个人的日文异体写法与简体写法（work 218 的作者）
        assert!(same_credit_person("弐瓶勉", "贰瓶勉"));
        // 简繁
        assert!(same_credit_person("講談社", "讲谈社"));
        // 大小写 / 空格 / 连字符
        assert!(same_credit_person("Nihei Tsutomu", "nihei-tsutomu"));
        // 罗马字 ↔ 汉字**不做**音译猜测：猜错就是把两个人并成一个
        assert!(!same_credit_person("弐瓶勉", "Nihei Tsutomu"));
        assert!(!same_credit_person("弐瓶勉", "大今良時"));
        // 空值不参与判定
        assert!(!same_credit_person("", ""));
    }

    /// 问题 2 的现场（work 218《人形之国》/ bangumi 182183）。
    ///
    /// bangumi 给日文名 `弐瓶勉`，mangadex 给罗马字 `Nihei Tsutomu`
    /// —— 而 mangadex 自己那条 credit 里 author 与 artist **是同一个名字**
    /// （一个人自编自画），也就是说这两个值指的是同一个人。
    /// 旧逻辑把罗马字补进了空着的 artist，于是库里出现"两位作者"。
    #[test]
    fn one_person_is_not_split_into_author_and_artist() {
        let mut bangumi =
            MetadataCandidate::new("bangumi", "182183".to_string(), "人形之国".to_string());
        bangumi.title_original = Some("人形の国".to_string());
        bangumi.author = Some("弐瓶勉".to_string());
        bangumi.score = 0.99;

        let mut mangadex =
            MetadataCandidate::new("mangadex", "abc-123".to_string(), "APOSIMZ".to_string());
        // mangadex 的 relationships：author 与 artist 指向同一个名字。
        mangadex.author = Some("Nihei Tsutomu".to_string());
        mangadex.artist = Some("Nihei Tsutomu".to_string());
        mangadex.alt_titles = vec!["人形の国".to_string()];
        mangadex.score = 0.9;

        let merged = enrich_candidate(bangumi, &[mangadex]);
        assert_eq!(
            merged.author.as_deref(),
            Some("弐瓶勉"),
            "作者留主名字（bangumi 的日文名是这部作品的主要写法）"
        );
        assert_eq!(
            merged.artist, None,
            "画家就是作者本人 → 按『宁可留空，也不要错』留空，不许把同一个人拆成两半"
        );
        assert!(
            merged.artist_duplicates_author,
            "判过的结论要留着：写库时靠它显式清掉库里上一次写进去的那条 artist"
        );
    }

    /// 反向约束：**原作与作画真的是两个人时不许并**。
    ///
    /// 这条防的是"看到 author/artist 就动手合并"的过度清洗 ——
    /// 把两个人并成一个同样是"错"，比留空更糟。
    #[test]
    fn keeps_genuinely_different_story_and_art_credits() {
        let mut bangumi = MetadataCandidate::new("bangumi", "1".to_string(), "作品".to_string());
        bangumi.author = Some("原作太郎".to_string());

        let mut mangadex = MetadataCandidate::new("mangadex", "2".to_string(), "作品".to_string());
        mangadex.author = Some("原作太郎".to_string());
        mangadex.artist = Some("作画花子".to_string());

        let merged = enrich_candidate(bangumi, &[mangadex]);
        assert_eq!(merged.author.as_deref(), Some("原作太郎"));
        assert_eq!(
            merged.artist.as_deref(),
            Some("作画花子"),
            "原作与作画是两个人，必须各留各的"
        );
        assert!(!merged.artist_duplicates_author);
    }

    /// 同一个候选自己就把同一个名字填进两个字段（mangadex 上自编自画的常见形态）
    /// → 只留 author，artist 留空。
    #[test]
    fn collapses_same_name_in_a_single_credit() {
        let mut mangadex =
            MetadataCandidate::new("mangadex", "1".to_string(), "APOSIMZ".to_string());
        mangadex.author = Some("Nihei Tsutomu".to_string());
        // 大小写/空格不同，但仍然是同一个人
        mangadex.artist = Some("nihei tsutomu".to_string());
        mangadex.score = 0.9;

        let merged = enrich_candidate(mangadex, &[]);
        assert_eq!(merged.author.as_deref(), Some("Nihei Tsutomu"));
        assert_eq!(merged.artist, None);
        assert!(merged.artist_duplicates_author);
    }

    /// 问题 1 的现场：bangumi 条目详情里的 `tags` 必须**洗过再进 genres**。
    ///
    /// 数据取自 work 218 / bangumi 182183 的真实响应（含站方给的票数，截取相关部分）。
    #[test]
    fn bangumi_subject_detail_cleans_tags() {
        let response = json!({
            "id": 182183,
            "name": "人形の国",
            "name_cn": "人形之国",
            "date": "2017-05-09",
            "platform": "漫画",
            "nsfw": false,
            "infobox": [
                { "key": "中文名", "value": "人形之国" },
                { "key": "别名", "value": [{ "k": "非官方", "v": "人偶之国" }, { "v": "APOSIMZ" }] },
                { "key": "作者", "value": "弐瓶勉" },
                { "key": "出版社", "value": "講談社" }
            ],
            "tags": [
                { "name": "弐瓶勉",   "count": 79, "total_count": 713 },
                { "name": "漫画",     "count": 74, "total_count": 405874 },
                { "name": "科幻",     "count": 44, "total_count": 19312 },
                { "name": "废土",     "count": 31, "total_count": 819 },
                { "name": "2017",     "count": 22, "total_count": 5722 },
                { "name": "讲谈社",   "count": 14, "total_count": 3550 },
                { "name": "战斗",     "count": 14, "total_count": 19983 },
                { "name": "SF",       "count": 11, "total_count": 2444 },
                { "name": "講談社",   "count": 7,  "total_count": 7036 },
                { "name": "连载中",   "count": 6,  "total_count": 13080 },
                { "name": "已完结",   "count": 5,  "total_count": 59260 },
                { "name": "圣水:)",   "count": 4,  "total_count": 4 },
                { "name": "連載中",   "count": 4,  "total_count": 1381 },
                { "name": "希德尼亚的骑士", "count": 2, "total_count": 85 },
                { "name": "日本",     "count": 2,  "total_count": 51732 },
                { "name": "22",       "count": 1,  "total_count": 14 },
                { "name": "贰瓶勉",   "count": 1,  "total_count": 73 },
                { "name": "賽博朋克", "count": 1,  "total_count": 162 }
            ]
        });

        let candidate = parse_bangumi_subject(&response, "182183");
        assert_eq!(candidate.author.as_deref(), Some("弐瓶勉"));
        assert_eq!(candidate.year, Some(2017));
        assert_eq!(
            candidate.publisher.as_deref(),
            Some("講談社"),
            "出版社要落到 publisher：库里没有它，就永远认不出题材里哪个值是出版社"
        );

        for junk in [
            "弐瓶勉", "贰瓶勉", "2017", "讲谈社", "講談社", "连载中", "已完结", "連載中",
            "希德尼亚的骑士", "圣水:)", "22", "日本", "SF",
        ] {
            assert!(
                !candidate.genres.iter().any(|genre| genre == junk),
                "`{junk}` 不是题材，必须被清掉，实际：{:?}",
                candidate.genres
            );
        }
        for keep in ["科幻", "废土", "战斗", "賽博朋克", "漫画"] {
            assert!(
                candidate.genres.iter().any(|genre| genre == keep),
                "`{keep}` 是真题材，不许被过度过滤，实际：{:?}",
                candidate.genres
            );
        }
    }

    #[test]
    fn title_variants_strip_chapter_markers() {
        let variants = search_title_variants("没落贵族瑠璃川椿第1话");
        assert!(variants.iter().any(|title| title == "没落贵族瑠璃川椿"));
        let variants = search_title_variants("作品名 第12話");
        assert!(variants.iter().any(|title| title == "作品名"));
        let variants = search_title_variants("作品名 - 第3卷");
        assert!(variants.iter().any(|title| title == "作品名"));
    }

    const KOBO_SEARCH_FIXTURE: &str = r#"
<h2 class="all-unset"><a data-testid="title" class="x" data-rac="" aria-label="女友的真實樣貌 (此項目包含限制級內容)" href="https://www.kobo.com/tw/zh/ebook/C-o10dilLDesQYIXmSuIeg?sId=abc&amp;cPos=1" tabindex="0">女友的真實樣貌</a></h2><p class="text-paragraph line-clamp-1 text-black-65">彼女フェイス</p>
<h2 class="all-unset"><a data-testid="title" class="x" aria-label="偽紀錄片Q：畫面此人，下落不明。" href="https://www.kobo.com/tw/zh/ebook/q-168?sId=x" tabindex="0">偽紀錄片Q</a></h2><p class="text-paragraph">レコード</p>
"#;

    const KOBO_PRODUCT_FIXTURE: &str = r#"
<title>女友的真實樣貌 漫畫、圖畫小說和漫畫 電子書，作者 真白しらこ - EPUB | Rakuten Kobo 台灣</title>
<meta property="og:title" content="女友的真實樣貌 電子書 by 真白しらこ - Rakuten Kobo">
<meta property="og:description" content="在 Kobo 閱讀 真白しらこ 的《女友的真實樣貌 彼女フェイス》。">
<meta name="twitter:label1" content="Subtitle">
<meta name="twitter:data1" content="彼女フェイス">
<meta property="og:image" content="https://cdn.kobo.com/book-images/72378794/1200/1200/False/C-o10dilLDesQYIXmSuIeg.jpg">
"#;

    #[test]
    fn parses_kobo_search_results() {
        let out = parse_kobo_search(KOBO_SEARCH_FIXTURE);
        assert_eq!(out.len(), 2, "两条结果都该解析出来");
        assert_eq!(out[0].provider, "kobo");
        assert_eq!(out[0].provider_id, "C-o10dilLDesQYIXmSuIeg");
        assert_eq!(out[0].title, "女友的真實樣貌", "限制级标记要从标题里剥掉");
        assert_eq!(out[0].title_original.as_deref(), Some("彼女フェイス"));
        assert!(out[0].nsfw, "带限制级标记的应标为 R18");
        assert_eq!(out[1].title, "偽紀錄片Q：畫面此人，下落不明。");
        assert!(!out[1].nsfw);
    }

    #[test]
    fn parses_kobo_product_page() {
        let detail = parse_kobo_product(KOBO_PRODUCT_FIXTURE).expect("商品页应能解析");
        assert_eq!(detail.title.as_deref(), Some("女友的真實樣貌"));
        assert_eq!(detail.title_original.as_deref(), Some("彼女フェイス"));
        assert_eq!(detail.author.as_deref(), Some("真白しらこ"));
        assert!(detail
            .cover_url
            .as_deref()
            .unwrap_or("")
            .starts_with("https://cdn.kobo.com/book-images/"));
    }

    #[test]
    fn substring_match_rejects_generic_short_title() {
        // 「Kanojo Face 女友的真實樣貌」不应该匹配到短标题 "Face"：
        // 那本是真白しらこ《彼女フェイス》，Face 是六本木綾的另一本书。
        let mut candidate =
            MetadataCandidate::new("bangumi", "179746".to_string(), "Face".to_string());
        score_candidate("Kanojo Face 女友的真實樣貌", &mut candidate);
        assert!(
            candidate.score < 0.85,
            "通用短词不该拿到可自动采纳的分数，实得 {}（kind={}）",
            candidate.score,
            candidate.match_kind
        );
    }

    #[test]
    fn substring_match_still_accepts_meaningful_overlap() {
        // 「一人之下 第1季」包含「一人之下」：候选占了查询的一半，应该照常命中。
        let mut candidate =
            MetadataCandidate::new("bangumi", "0".to_string(), "一人之下".to_string());
        score_candidate("一人之下 第1季", &mut candidate);
        assert_eq!(candidate.match_kind, "substring");
        assert!(candidate.score >= 0.85);
    }

    #[test]
    fn best_match_accepts_corroborated_tie() {
        // 真实案例：《女友的真實樣貌》被三家同时命中，分数都是 0.9。
        // 旧逻辑因为"差距 < 0.15"直接放弃，结果一个都不采纳。
        let mut bangumi =
            MetadataCandidate::new("bangumi", "454546".to_string(), "女友的真实样貌".to_string());
        bangumi.title_original = Some("彼女フェイス".to_string());
        bangumi.score = 0.9;
        bangumi.match_kind = "substring".to_string();
        bangumi.cover_url = Some("https://example.invalid/a.jpg".to_string());

        let mut kobo = MetadataCandidate::new(
            "kobo",
            "C-o10dilLDesQYIXmSuIeg".to_string(),
            "女友的真實樣貌".to_string(),
        );
        kobo.title_original = Some("彼女フェイス".to_string());
        kobo.author = Some("真白しらこ".to_string());
        kobo.description =
            Some("在 Kobo 閱讀 真白しらこ 的《女友的真實樣貌 彼女フェイス》。".to_string());
        kobo.cover_url = Some("https://cdn.kobo.com/book-images/x.jpg".to_string());
        kobo.score = 0.9;
        kobo.match_kind = "substring".to_string();

        let mut mangaupdates = MetadataCandidate::new(
            "mangaupdates",
            "39610334480".to_string(),
            "Kanojo Face".to_string(),
        );
        mangaupdates.score = 0.9;

        let picked = best_match(&[bangumi, kobo, mangaupdates], "manga")
            .expect("三家互相印证时应该采纳，而不是判成置信度不足");
        assert_eq!(picked.provider, "kobo", "并列时应挑字段最全的那个");
        assert_eq!(picked.author.as_deref(), Some("真白しらこ"));
    }

    #[test]
    fn rejects_short_query_matching_much_longer_title() {
        // ⭐ 回归测试（实测事故，2026-10-15，work 204「亚人」）。
        //
        // bangumi 把一堆日本插画技法书标成「亚人」的别名命中（标题里含「亜人」二字），
        // 12 条全部落到 0.900，原逻辑从里面**取了第一条**并当作采纳：
        // ```text
        // ✅ 采纳: [bangumi] アニメキャラクターの作画&デザインテクニック (0.900)  ← 插画技法书
        // ```
        // 错配会把作者/简介/封面全写错，比留空糟糕得多。
        //
        // 修法：`adopt_candidate` 里加"长度悬殊闸门"——查询只占标题极小一部分时，
        // substring 命中不算数。
        let mut junk = MetadataCandidate::new(
            "bangumi",
            "9".to_string(),
            "キャラクターデザインの教科書 メイキングで学ぶ魅力的な人物イラストの描き方"
                .to_string(),
        );
        junk.score = 0.9;
        junk.match_kind = "substring".to_string();

        let outcome = adopt_candidate(
            &[junk],
            &AdoptionPolicy {
                query_title: "亚人",
                category: "manga",
                local_pages: None,
                allow_nsfw: false,
                bangumi_exact_fallback: false,
            },
        );
        assert!(
            outcome.adopted.is_none(),
            "2 字查询命中 30+ 字的标题属于错配，必须拒绝（宁可留空）"
        );

        // 对照组：真·条目「亜人」折叠简繁后就是查询本身，必须能采纳。
        let mut correct =
            MetadataCandidate::new("bangumi", "68451".to_string(), "亜人".to_string());
        correct.score = 0.9;
        correct.match_kind = "substring".to_string();
        let outcome = adopt_candidate(
            &[correct],
            &AdoptionPolicy {
                query_title: "亚人",
                category: "manga",
                local_pages: None,
                allow_nsfw: false,
                bangumi_exact_fallback: false,
            },
        );
        assert!(
            outcome.adopted.is_some(),
            "「亜人」折叠后等于查询，必须能采纳"
        );
    }

    #[test]
    fn length_gate_uses_the_matching_variant_not_the_longest() {
        // ⚠️ 这条钉住一个我自己踩过的坑。
        //
        // 闸门第一版拿"所有标题变体里**最长**的那个"算长度比例，于是误伤了
        // e-hentai 这类"英文标题很长 + 日文原名才是真名"的候选：
        // ```text
        // 查询「没落贵族瑠璃川椿」(8 字)
        //   英文标题 "[Kyockchokyock (Kyockcho)] Maid Education. [Chinese]" → 45 字 → 比例 0.178
        //   日文原名 "メイド教育。-没落貴族 瑠璃川椿-"                        → 19 字 → 比例 0.53
        // ```
        // 真正匹配上的是**日文原名**，所以只要**任一**变体比例达标就该放行。
        let mut candidate = MetadataCandidate::new(
            "ehentai",
            "3324994".to_string(),
            "[Kyockchokyock (Kyockcho)] Maid Education. [Chinese]".to_string(),
        );
        candidate.title_original = Some("メイド教育。-没落貴族 瑠璃川椿-".to_string());
        candidate.score = 0.9;
        candidate.match_kind = "substring".to_string();

        let outcome = adopt_candidate(
            &[candidate],
            &AdoptionPolicy {
                query_title: "没落贵族瑠璃川椿",
                category: "manga",
                local_pages: None,
                allow_nsfw: true,
                bangumi_exact_fallback: false,
            },
        );
        assert!(
            outcome.adopted.is_some(),
            "日文原名比例达标就该放行，不能因为英文标题长就拒绝"
        );
    }

    #[test]
    fn best_match_rejects_unrelated_close_runner_up() {
        let mut a = MetadataCandidate::new("bangumi", "1".to_string(), "作品甲".to_string());
        a.score = 0.9;
        let mut b =
            MetadataCandidate::new("bangumi", "2".to_string(), "完全不相干的标题".to_string());
        b.score = 0.88;
        assert!(best_match(&[a, b], "manga").is_none());
    }

    #[test]
    fn best_match_prefers_id_hit() {
        // 用户明确搜的就是这个 id，字段再少的源也必须赢。
        let mut by_id = MetadataCandidate::new("nhentai", "617865".to_string(), "Kaede to Suzu".to_string());
        by_id.score = 1.0;
        by_id.id_hit = true;
        by_id.match_kind = "id".to_string();

        let mut richer = MetadataCandidate::new("kobo", "abc".to_string(), "Kaede to Suzu".to_string());
        richer.score = 0.9;
        richer.author = Some("作者".to_string());
        richer.description = Some("简介".to_string());
        richer.cover_url = Some("https://example.invalid/c.jpg".to_string());
        richer.title_original = Some("楓與鈴".to_string());
        richer.genres = vec!["同人志".to_string()];

        let picked = best_match(&[by_id.clone(), richer.clone()], "manga").expect("应该命中");
        assert_eq!(picked.provider, "nhentai");
        assert_eq!(picked.provider_id, "617865");
    }

    #[test]
    fn best_match_requires_confidence_and_category() {
        let mut high = MetadataCandidate::new("bangumi", "1".to_string(), "航海王".to_string());
        high.score = 0.95;
        high.matched_alias = true;
        assert!(best_match(&[high.clone()], "manga").is_some());

        let mut low = high.clone();
        low.score = 0.5;
        assert!(best_match(&[low], "manga").is_none());

        let mut ambiguous = high.clone();
        ambiguous.score = 0.9;
        let mut second = MetadataCandidate::new("bangumi", "2".to_string(), "海贼王".to_string());
        second.score = 0.8;
        assert!(best_match(&[ambiguous, second], "manga").is_none());

        let mut wrong_type = high;
        wrong_type.media_type = Some("小说".to_string());
        assert!(best_match(&[wrong_type], "manga").is_none());
    }

    #[test]
    fn edition_markers_strip_only_whitelisted_bracket_blocks() {
        // 整期标题的版本后缀全剥掉，正文一字不动。
        let stripped =
            normalize_edition_markers("COMIC BAVEL 2019年7月号 [中国翻訳] [無修正] [DL版]");
        assert_eq!(normalize_title(&stripped), "comic bavel 2019年7月号");

        // 全角/半角括号、大小写、块内空白都要认。
        let stripped = normalize_edition_markers("書名【漢化】（digital） ( Chinese )");
        // normalize_title 会把繁体折成简体，所以期望「书名」。
        assert_eq!(normalize_title(&stripped), "书名");

        // 作者/社团名、刊物出处不是版本标记：括号和文字原样保留。
        assert_eq!(
            normalize_edition_markers("[きょくちょ局 (きょくちょ)] メイド教育。"),
            "[きょくちょ局 (きょくちょ)] メイド教育。"
        );
        assert_eq!(
            normalize_edition_markers("[Akuma] 短篇（COMIC BAVEL 2019-07）"),
            "[Akuma] 短篇（COMIC BAVEL 2019-07）"
        );
        // 汉化组名太泛，不进白名单，不能剥。
        assert_eq!(
            normalize_edition_markers("[种植园汉化组] 作品"),
            "[种植园汉化组] 作品"
        );
    }

    #[test]
    fn edition_suffix_still_counts_as_exact_match() {
        // 错配 A：整期标题带 [中国翻訳] [無修正] [DL版] 只能到 prefix_extra 0.8，
        // 而刊在这期里的短篇因为原文名包含完整查询拿到 substring 0.9。
        // 剥后缀后整期应判 exact 1.0，压过短篇的 0.9。
        let mut issue = MetadataCandidate::new(
            "ehentai",
            "100".to_string(),
            "COMIC BAVEL 2019年7月号 [中国翻訳] [無修正] [DL版]".to_string(),
        );
        issue.title_original =
            Some("COMIC BAVEL 2019年7月号 [中国翻訳] [無修正] [DL版]".to_string());
        let mut fragment = MetadataCandidate::new(
            "ehentai",
            "200".to_string(),
            "[Akuma] 好きな男子 (COMIC BAVEL 2019-07) [Chinese] [Digital]".to_string(),
        );
        fragment.title_original = Some(
            "[あくま] 好きな男子 (COMIC BAVEL 2019年7月号) [中国翻訳] [DL版]".to_string(),
        );

        score_candidate("COMIC BAVEL 2019年7月号", &mut issue);
        score_candidate("COMIC BAVEL 2019年7月号", &mut fragment);
        assert_eq!(issue.match_kind, "exact");
        assert_eq!(issue.score, 1.0);
        assert_eq!(fragment.match_kind, "substring");
        assert!(
            fragment.score < issue.score,
            "短篇只能走包含，不能和整期一样判完全一致（fragment={}）",
            fragment.score
        );
    }

    #[test]
    fn best_match_prefers_higher_score_over_richer() {
        // 错配 B：1.000 的 e-hentai 缺字段、0.900 的 nhentai 字段齐全；
        // 分差 0.1 < 0.15 进同一组，旧逻辑按 richness 让 0.9 反超 1.0。
        let mut high =
            MetadataCandidate::new("ehentai", "1".to_string(), "没落贵族 瑠璃川椿".to_string());
        high.score = 1.0;
        high.media_type = Some("漫画".to_string());

        let mut rich =
            MetadataCandidate::new("nhentai", "2".to_string(), "没落贵族 瑠璃川椿".to_string());
        rich.score = 0.9;
        rich.author = Some("kyockcho".to_string());
        rich.cover_url = Some("https://example.invalid/c.jpg".to_string());
        rich.title_original = Some("メイド教育。-没落貴族 瑠璃川椿-".to_string());
        rich.genres = vec!["chinese".to_string()];
        rich.media_type = Some("漫画".to_string());

        let picked = best_match(&[high, rich], "manga").expect("应该命中");
        assert_eq!(picked.provider, "ehentai");
        assert_eq!(picked.score, 1.0);
    }

    // ---- 页数闸门（本轮从 Tauri 命令层搬进 core，原有断言原样保留） ----

    fn paged_candidate(pages: Option<i64>) -> MetadataCandidate {
        let mut candidate = MetadataCandidate::new("ehentai", "1".to_string(), "x".to_string());
        candidate.page_count = pages;
        candidate.score = 1.0;
        candidate.nsfw = true;
        candidate.match_kind = "exact".to_string();
        candidate
    }

    /// 实测事故：364 页的杂志被匹配到 60 页的同人志 —— 必须被拦下。
    #[test]
    fn screens_tiny_candidate_on_thick_single_volume() {
        assert!(candidate_pages_implausible(
            &paged_candidate(Some(60)),
            Some(364)
        ));
        // 页数接近（不同扫本）要放行
        assert!(!candidate_pages_implausible(
            &paged_candidate(Some(360)),
            Some(364)
        ));
        // 候选没自报页数 → 放行（不能因为缺信息就拒绝）
        assert!(!candidate_pages_implausible(&paged_candidate(None), Some(364)));
        // 多卷作品（调用方传 None）→ 放行
        assert!(!candidate_pages_implausible(&paged_candidate(Some(60)), None));
        // 不"厚"的单册（<150 页）→ 放行，避免误伤普通单行本
        assert!(!candidate_pages_implausible(
            &paged_candidate(Some(20)),
            Some(90)
        ));
    }

    /// 厚单册（≥150 页）只认"自报页数"的候选，但**标题完全一致**的豁免。
    ///
    /// 实测事故：单文件导入的整期杂志 364 页，候选标题是
    /// `COMIC BAVEL 2019年7月号 [中国翻訳] [無修正] [DL版]`、源站又不给页数
    /// （page_count=None）。旧豁免用未剥版本后缀的 `normalize_title` 比较 →
    /// 明明同一本，却过不了"厚单册必须自报页数"这条被误筛 ✗。
    #[test]
    fn thick_volume_gate_exempts_edition_suffixed_exact_title() {
        let mut candidate = MetadataCandidate::new(
            "ehentai",
            "2014208".to_string(),
            "COMIC BAVEL 2019年7月号 [中国翻訳] [無修正] [DL版]".to_string(),
        );
        candidate.nsfw = true;
        candidate.score = 1.0;
        candidate.match_kind = "exact".to_string();
        candidate.page_count = None;
        // 缺页数本身先要放行到"豁免判定"这一步（第一道闸门不看没页数的候选）。
        assert!(!candidate_pages_implausible(&candidate, Some(364)));

        let kept = screen_candidates(&[candidate], Some(364), "COMIC BAVEL 2019年7月号");
        assert_eq!(
            kept.len(),
            1,
            "剥掉版本后缀后标题与查询完全一致，不该被『厚单册必须自报页数』筛掉"
        );
    }

    /// 豁免不能放宽：标题对不上、又没有页数 → 仍然要被筛掉。
    #[test]
    fn thick_volume_gate_still_drops_unknown_pages_when_title_differs() {
        let mut candidate = MetadataCandidate::new(
            "ehentai",
            "2".to_string(),
            "COMIC BAVEL 2019年6月号 [中国翻訳]".to_string(),
        );
        candidate.nsfw = true;
        candidate.score = 1.0;
        candidate.match_kind = "alias".to_string();
        candidate.page_count = None;
        let kept = screen_candidates(&[candidate], Some(364), "COMIC BAVEL 2019年7月号");
        assert!(kept.is_empty(), "同名月份才对，页面标题对不上就不能豁免");
    }

    /// 统一采纳入口：本地页数未知 → 整段闸门/加分跳过（示例脚本保持"无闸门"）；
    /// 传了页数 → 60 页的同人志在 364 页的杂志上会被拦掉。
    #[test]
    fn adopt_candidate_applies_the_page_gate_only_when_local_pages_known() {
        let mut small = MetadataCandidate::new("ehentai", "1".to_string(), "别的书".to_string());
        small.score = 1.0;
        small.nsfw = true;
        small.media_type = Some("漫画".to_string());
        small.page_count = Some(60);
        let policy = |local_pages| AdoptionPolicy {
            query_title: "目标标题",
            category: "manga",
            local_pages,
            allow_nsfw: true,
            bangumi_exact_fallback: false,
        };

        // 旧示例脚本那条路：本地页数未知 = 无闸门，60 页的候选照样能定案。
        let without_gate = adopt_candidate(&[small.clone()], &policy(None));
        assert_eq!(without_gate.candidates.len(), 1);
        assert!(without_gate.adopted.is_some());

        // 桌面端那三条路：364 页的厚单册上，60 页的候选先被闸门剔掉。
        let with_gate = adopt_candidate(&[small], &policy(Some(364)));
        assert!(with_gate.candidates.is_empty());
        assert!(with_gate.adopted.is_none());
    }

    /// `allow_nsfw = false` 只拦 `best_match_filtered`：`exact_title_fallback`
    /// 一直跑在**未过滤**的候选上（既有漏口，本轮不顺手改）。用测试钉住这个行为，
    /// 免得以后有人"顺手修"改变了实际采纳结果。
    #[test]
    fn adopt_candidate_keeps_the_known_exact_fallback_leak() {
        let mut doujin = MetadataCandidate::new(
            "nhentai",
            "617865".to_string(),
            "没落贵族瑠璃川椿".to_string(),
        );
        doujin.score = 1.0;
        doujin.nsfw = true;
        doujin.media_type = Some("漫画".to_string());
        let outcome = adopt_candidate(
            &[doujin],
            &AdoptionPolicy {
                query_title: "没落贵族瑠璃川椿",
                category: "manga",
                local_pages: None,
                allow_nsfw: false,
                bangumi_exact_fallback: false,
            },
        );
        assert!(best_match_filtered(&outcome.candidates, "manga", false).is_none());
        let adopted = outcome.adopted.expect("exact 兜底仍会采纳（既有行为）");
        assert_eq!(adopted.candidate.provider, "nhentai");
        assert_eq!(adopted.via, AdoptionPath::ExactTitle);
    }

    // ---- 两条用户实测错配的回归测试（不联网，全部用构造候选） ----

    /// 错配 A（用户实测）：单文件导入的整期杂志查「COMIC BAVEL 2019年7月号」时，
    /// 整期那条（nhentai：英文主标题被源站改写成 `COMIC BAVEL 2019-07 [Chinese]
    /// [Decensored] [Digital]`、完整查询串只留在 `title_original` 里、还带
    /// `[中国翻訳] [無修正] [DL版]` 后缀、源站不给页数）只能走 prefix_extra 封顶 0.8；
    /// 而刊登在这一期里的短篇因为原名**包含完整查询串**走 substring 封顶 0.9 ——
    /// 改动前 `adopt_candidate` 会采纳短篇（0.9 压过 0.8），这就是用户报的错配。
    ///
    /// 现在：`score_candidate` 剥掉白名单里的版本后缀后再判"完全一致"，整期归一化后
    /// 与查询一字不差 → 1.0 exact；短篇前缀还有作品名/作者名，仍只是 substring ≤0.9。
    #[test]
    fn adopt_candidate_pins_comic_bavel_full_issue_over_short_stories() {
        let query_title = "COMIC BAVEL 2019年7月号";

        // 候选 1（整期）。page_count 保持 None：源站确实不给页数，
        // 这个错配当年靠页数闸门救不回来，只能靠标题打分。
        let mut issue = MetadataCandidate::new(
            "nhentai",
            "issue".to_string(),
            "COMIC BAVEL 2019-07 [Chinese] [Decensored] [Digital]".to_string(),
        );
        issue.title_original =
            Some("COMIC BAVEL 2019年7月号 [中国翻訳] [無修正] [DL版]".to_string());
        issue.nsfw = true;
        // nhentai 解析器固定把条目标成"漫画"；类别加成会把 substring 抬起来、
        // 再由 `score_found` 的封顶压回 0.9，这里顺带钉住这个先后顺序。
        issue.media_type = Some("漫画".to_string());
        assert!(issue.page_count.is_none());

        // 候选 2/3（短篇）：主标题里只有 `2019-07`，完整查询串嵌在原名的刊物出处里。
        // **必须让某个字段包含完整查询串**，否则按现有档位它只能拿 fuzzy 分，测不出这个错配。
        let mut short_a = MetadataCandidate::new(
            "nhentai",
            "short-a".to_string(),
            "[Akuma] 好きな男子に…（COMIC BAVEL 2019-07）".to_string(),
        );
        short_a.title_original =
            Some("[あくま] 好きな男子に…（COMIC BAVEL 2019年7月号） [中国翻訳] [DL版]".to_string());
        short_a.nsfw = true;
        short_a.media_type = Some("漫画".to_string());
        let mut short_b = MetadataCandidate::new(
            "nhentai",
            "short-b".to_string(),
            "[Akuma] もう一つの短篇（COMIC BAVEL 2019-07）".to_string(),
        );
        short_b.title_original =
            Some("[あくま] もう一つの短篇（COMIC BAVEL 2019年7月号） [中国翻訳] [DL版]".to_string());
        short_b.nsfw = true;
        short_b.media_type = Some("漫画".to_string());

        let mut found = vec![issue, short_a, short_b];
        score_found(&test_query(query_title, true), &mut found);

        let issue = found
            .iter()
            .find(|candidate| candidate.provider_id == "issue")
            .expect("整期候选还在");
        assert_eq!(
            issue.match_kind, "exact",
            "剥掉 [中国翻訳] [無修正] [DL版] 后整期标题应与查询完全一致"
        );
        assert_eq!(issue.score, 1.0);
        for short in found
            .iter()
            .filter(|candidate| candidate.provider_id.starts_with("short"))
        {
            assert_ne!(short.match_kind, "exact", "短篇只是刊物出处里含这期杂志，不是整期");
            assert!(
                short.score <= 0.9,
                "短篇只能 substring 封顶 0.9，实际 {} ({})",
                short.score,
                short.match_kind
            );
        }

        // 照生产顺序（lookup 末尾 dedupe_and_sort）交给唯一采纳入口。
        let ranked = dedupe_and_sort(found);
        let outcome = adopt_candidate(
            &ranked,
            &AdoptionPolicy {
                query_title,
                category: "manga",
                local_pages: None,
                allow_nsfw: true,
                bangumi_exact_fallback: false,
            },
        );
        let adopted = outcome.adopted.expect("整期应该被自动采纳");
        assert_eq!(adopted.candidate.provider_id, "issue");
        assert_eq!(adopted.via, AdoptionPath::BestMatch);
    }

    /// 错配 B（用户实测）：查「没落贵族瑠璃川椿」时，e-hentai 那条走渠道自报的别名命中
    /// （`matched_alias = true`，保底 0.98、类别加成后 1.0）、但字段很少（无封面/原文名/作者）；
    /// nhentai 那条靠日文原名 substring 命中拿 0.9，却作者、封面、原文名、简介、
    /// 年份、标签一应俱全。两条分差 < 0.15 会进同一个"确认是同一本"的组，
    /// 改动前组内**只比 richness** → 0.9 的富条目反超 1.0（当年实测）。
    /// 现在改成组内先比分数、richness 只在同分时兜底，这里把新顺序钉死。
    #[test]
    fn adopt_candidate_prefers_higher_score_over_richer_fields() {
        let query_title = "没落贵族瑠璃川椿";

        // 候选 1：e-hentai 的别名命中。主标题里嵌着日文原名（e-hentai 的 glink
        // 常见 `罗马字 | 日文原名 [Chinese] [Digital]` 格式），但字段刻意保持很少：
        // 没有封面、没有 title_original、没有作者。
        let mut alias_hit = MetadataCandidate::new(
            "ehentai",
            "1".to_string(),
            "Maid Education. -Noboru Kizoku Rurikawa Tsubaki- | メイド教育。-没落貴族　瑠璃川椿- [Chinese] [Digital]".to_string(),
        );
        alias_hit.matched_alias = true;
        alias_hit.nsfw = true;
        alias_hit.media_type = Some("漫画".to_string());
        assert!(alias_hit.cover_url.is_none());
        assert!(alias_hit.title_original.is_none());
        assert!(alias_hit.author.is_none());

        // 候选 2：nhentai 的富条目，日文原名 substring 命中，richness 明显更高。
        let mut rich = MetadataCandidate::new(
            "nhentai",
            "2".to_string(),
            "Maid Education. -Noboru Kizoku Rurikawa Tsubaki-".to_string(),
        );
        rich.title_original = Some("メイド教育。-没落貴族　瑠璃川椿-".to_string());
        rich.author = Some("kyockcho".to_string());
        rich.cover_url = Some("https://example.invalid/cover.jpg".to_string());
        rich.description =
            Some("メイド教育を題材にした成人向け漫画。没落貴族の瑠璃川椿を描いた作品。".to_string());
        rich.year = Some(2019);
        rich.genres = vec!["chinese".to_string(), "sole female".to_string()];
        rich.nsfw = true;
        rich.media_type = Some("漫画".to_string());

        // 故意把低分富条目放在前面：排序/选优都不该被入参顺序左右。
        let mut found = vec![rich, alias_hit];
        score_found(&test_query(query_title, true), &mut found);

        let high = found
            .iter()
            .find(|candidate| candidate.provider == "ehentai")
            .expect("别名命中那条还在");
        let rich = found
            .iter()
            .find(|candidate| candidate.provider == "nhentai")
            .expect("富条目还在");
        // matched_alias 先保底 0.98，再过"漫画"类别加成到 1.0；
        // 富条目的 substring 加成后被 match_kind 封顶压回 0.9（与生产 probe 的 1.000/0.900 一致）。
        assert_eq!(high.score, 1.0, "别名命中保底 0.98 + 漫画类别加成");
        assert_eq!(high.match_kind, "alias");
        assert_eq!(rich.score, 0.9);
        assert!(
            candidate_richness(rich) > candidate_richness(high),
            "富条目 richness={} 必须高于别名命中 richness={}",
            candidate_richness(rich),
            candidate_richness(high)
        );
        assert!(
            high.score >= rich.score,
            "组内先比分数：高分不能被字段丰富的条目反超"
        );

        let ranked = dedupe_and_sort(found);
        let outcome = adopt_candidate(
            &ranked,
            &AdoptionPolicy {
                query_title,
                category: "manga",
                local_pages: None,
                allow_nsfw: true,
                bangumi_exact_fallback: false,
            },
        );
        let adopted = outcome.adopted.expect("应采纳分数更高的别名命中");
        assert_eq!(adopted.candidate.provider, "ehentai");
        assert_eq!(adopted.via, AdoptionPath::BestMatch);
    }

    /// 面板候选集与自动采纳候选集**故意不一致**：`list_work_metadata_options`
    /// （Tauri 层）走 `cached_lookup` + `record_candidate_options`，**不跑**
    /// `screen_candidates`；自动采纳走 `adopt_candidate`，**会跑**。
    ///
    /// 所以"页数不合理的候选会出现在候选面板里、但永远不会被自动采纳"是预期行为：
    /// 用户手动挑字段时不该被自动规则限制（自动采纳宁缺勿滥，手动选择用户说了算）。
    /// 这条测试把 `screen_candidates` 的筛除行为钉死；**不要**为了"两条路一致"
    /// 给面板路径加闸门，否则用户连手动选都选不到。
    #[test]
    fn screen_candidates_gate_is_not_applied_to_option_listing() {
        let small = paged_candidate(Some(60)); // 本地是 364 页的整期杂志
        assert!(candidate_pages_implausible(&small, Some(364)));
        let screened = screen_candidates(&[small], Some(364), "COMIC BAVEL 2019年7月号");
        assert!(
            screened.is_empty(),
            "自动采纳链（adopt_candidate）会筛掉 60 页的候选；\
             面板链不过这个函数，同一条候选仍会出现在候选面板里"
        );
    }
}
