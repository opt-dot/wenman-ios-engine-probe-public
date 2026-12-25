//! `genres`（题材 / 标签）的清洗规则。
//!
//! ## 为什么要有这一层
//!
//! bangumi 的 `tags` 是**用户自由打**的标签，里面什么都可能有：作者名、出版社、
//! 年份、互相矛盾的连载状态、另一个作品的名字、私人玩笑标签。旧代码把它
//! **一个不落地**塞进 `genres` —— 实测 work 218《人形之国》（bangumi 182183）
//! 存进去 30 个值，其中 12 个根本不是题材：
//!
//! ```text
//! 弐瓶勉 / 贰瓶勉   → 作者名（而且简繁各一份）
//! 2017              → 年份（有专门的 year 字段）
//! 讲谈社 / 講談社    → 出版社（也是简繁各一份）
//! 连载中 / 已完结 / 連載中 → 三个互相矛盾的连载状态全收
//! 希德尼亚的骑士     → 作者的另一部作品的名字
//! 圣水:)            → 私人玩笑标签（全站只有这一部作品用过）
//! 22                → 纯数字
//! 日本 / SF          → 过于泛化，没有任何检索价值
//! ```
//!
//! 判据是用户定下的那条：**宁可留空，也不要错**。
//! 空的字段用户自己补得回来；错的字段会污染整个库（检索、筛选、相似推荐全跟着错）。
//!
//! ## 反向约束：不要过度过滤
//!
//! `科幻` `废土` `赛博朋克` `战斗` `热血` `冒险` `百合` `校园` 这些**两三个字**的
//! 短标签是真正的题材，必须留下。所以"过短就丢"这种规则**不能用** ——
//! 只能按"这个值是不是别的概念（作者/出版社/年份/书名/立场/评价）"逐条判。
//!
//! ## 规则表（每条都注明为什么）
//!
//! | # | 规则 | 为什么 |
//! |---|---|---|
//! | R1 | 空值 / 全空白 | 没有信息量 |
//! | R2 | 纯数字（`22`） | 是评分 / 卷号 / 页码，不是题材 |
//! | R3 | 四位年份（`2017`） | 年份有专门的 `year` 字段，混在题材里会让"按年份筛"出错 |
//! | R4 | 与作者 / 画家 / 出版社 / 书名同值 | 这是**作品的身份信息**，不是题材（含简繁折叠） |
//! | R5 | 互相矛盾的连载状态；或带状态词的**整句话**（用户吐槽） | 无法判断哪个对 → 丢掉（"宁可留空"）；`最近終於又開始連載` 是评论不是状态 |
//! | R6 | 过泛的地区 / 无语义缩写 | 用户点名 `日本` `SF`：没有检索价值 |
//! | R6b | 带 ASCII 表情的玩笑标签（`圣水:)`） | 票数在存库时会丢，值层面必须也能认出来 |
//! | R7 | 含「的 / の」的长短语 | 大概率是另一部作品的名字（实测 `希德尼亚的骑士`） |
//! | R8 | 简繁 / 异体重复 | `讲谈社` 与 `講談社` 只留一个（不折简繁就会出现"同一个东西留两份"） |
//! | R9 | bangumi 私人标签（`total_count == count`） | 全站只在这一部作品上出现过 = 私人标签，不是公共题材 |

use serde_json::Value;

use super::MetadataCandidate;

/// 清洗题材列表时用到的"已知身份信息"。
///
/// 判据是：**这个值和作品的作者 / 画家 / 出版社 / 书名是同一个东西时，它就不是题材**。
/// 这些值大多来自同一份 infobox / 同一个响应，所以清洗必须在**身份信息就位之后**做。
#[derive(Debug, Clone, Default)]
pub struct GenreContext {
    pub title: Option<String>,
    pub title_original: Option<String>,
    pub alt_titles: Vec<String>,
    pub author: Option<String>,
    pub artist: Option<String>,
    pub publisher: Option<String>,
    pub year: Option<i32>,
}

impl GenreContext {
    /// 用候选自己已有的字段拼上下文。
    ///
    /// 这是"过了这一轮就洗不干净"的关键：清洗依赖 author/publisher/year，
    /// 所以调用点必须放在这些字段**填好之后**（`fetch_bangumi_subject_detail` 为此
    /// 特意把 infobox 的解析挪到了 genres 之前）。
    pub fn from_candidate(candidate: &MetadataCandidate) -> Self {
        Self {
            title: Some(candidate.title.clone()).filter(|value| !value.trim().is_empty()),
            title_original: candidate.title_original.clone(),
            alt_titles: candidate.alt_titles.clone(),
            author: candidate.author.clone(),
            artist: candidate.artist.clone(),
            publisher: candidate.publisher.clone(),
            year: candidate.year,
        }
    }

    /// 从**已经存好的** `metadata_json` 里取身份信息。
    ///
    /// 写库时洗"整串题材"要用这一份而不是候选那一份：库里那份是历次补全攒下来的，
    /// 作者 / 出版社 / 年份 / 书名往往比这一次的候选更全。实测 work 218：
    /// bangumi 详情的候选里没有 `publisher`（出版社只藏在 infobox，见
    /// `parse_bangumi_subject` 的说明），只用候选当上下文的话，
    /// 库里的 `讲谈社` / `講談社` 会被并集规规矩矩地留下来。
    pub fn from_stored(value: &Value) -> Self {
        let text = |key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|text| !text.trim().is_empty())
        };
        Self {
            title: text("title"),
            title_original: text("title_original"),
            alt_titles: value
                .get("alt_titles")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            author: text("author"),
            artist: text("artist"),
            publisher: text("publisher"),
            year: value.get("year").and_then(Value::as_i64).map(|year| year as i32),
        }
    }
}

/// 比对用的规范形式：折简体 + 小写 + **只留字母 / 数字 / 汉字**（去掉空格与标点）。
///
/// 为什么必须折简繁/异体：同一部作品的标签是不同人分别打的，
/// `讲谈社` / `講談社`、`弐瓶勉` / `贰瓶勉`（日文异体 vs 简体）会被存成两份。
/// `crate::zh::to_simplified` 里已经带了「弐 → 贰」「撃 → 击」这类日文新字体补充表，
/// 直接用它的结果当 key，不要再手写一份表。
///
/// `pub(crate)`：作者 / 画家"是不是同一个人"的判定（`metadata::same_credit_person`）
/// 也用这一套 —— 简繁折叠只留一份实现，免得两处不一致。
pub(crate) fn comparison_key(value: &str) -> String {
    crate::zh::to_simplified(value)
        .chars()
        // 全角数字（`２０１７`）折成半角：日文输入法打出来的年份很常见，
        // 不折的话"四位年份"那条规则会漏掉它。
        .map(|ch| match ch {
            '０'..='９' => char::from(b'0' + (ch as u32 - '０' as u32) as u8),
            other => other,
        })
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(|ch| ch.to_lowercase())
        .collect()
}

/// 过泛标签黑名单（**按值点名，不按长度**）。
///
/// 为什么不用"长度 ≤ 2 就丢"：`战斗` `热血` `冒险` `科幻` `废土` `百合` 全是两个字，
/// 它们是真正的题材（用户明确要求留下）。所以只能点名那些"确实没有检索价值"的值。
///
/// 两份：
/// * **产地 / 地区** —— "哪儿出的"不是题材。用户点名 `日本`。
/// * **无语义缩写 / 评价** —— `SF` 与 `科幻` 同义（保留信息量更大的那个）；
///   `太短` `神作` 是评价与进度，属于评分/进度那一类信息，不是题材。
///
/// 注意 `中文` `汉化` 这类**语言标记故意不在名单里**：它们对同人志的检索有用，
/// 而且本身不算"错"，只是信息量低 —— 判据是"不要错的"，不是"只留最有用的"。
const GENERIC_TAGS: [&str; 17] = [
    "日本", "中国", "国产", "国创", "国漫", "日漫", "日系", "欧美", "美漫", "美国", "韩国",
    "sf", "太短", "好看", "神作", "很好", "还行",
];

/// 把一条题材列表洗干净。规则表见模块文档。
pub fn clean_genres(raw: &[String], context: &GenreContext) -> Vec<String> {
    // 先把"身份信息"折算成比对 key，R4 用。
    let mut identity_sources: Vec<&str> = Vec::new();
    for value in [
        context.title.as_deref(),
        context.title_original.as_deref(),
        context.author.as_deref(),
        context.artist.as_deref(),
        context.publisher.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        identity_sources.push(value);
    }
    identity_sources.extend(context.alt_titles.iter().map(String::as_str));

    let mut identity_keys: Vec<String> = Vec::new();
    for value in identity_sources {
        let key = comparison_key(value);
        // 一个字的 key 太容易误伤（有人的笔名就是一个字），只收两个字符以上的。
        if key.chars().count() >= 2 {
            identity_keys.push(key);
        }
    }

    // R5 必须**整组一起判**：先看这批标签里到底出现了几种连载状态，
    // 出现两种以上才叫"矛盾"。只有一个状态时它是有信息的，要留下。
    let mut statuses: Vec<&'static str> = raw.iter().filter_map(|value| serial_status(value)).collect();
    statuses.sort_unstable();
    statuses.dedup();
    let contradictory_status = statuses.len() > 1;

    let mut out: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for value in raw {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            continue; // R1
        }
        let key = comparison_key(trimmed);
        if key.is_empty() {
            continue; // R1：全是标点符号（`!!!` 这种）
        }
        // R2：`22` 是卷号/页码/评分，不是题材。
        if key.chars().all(|ch| ch.is_ascii_digit()) {
            continue;
        }
        // R3：`2017`；年份有专门的 year 字段。
        if is_year(&key, context.year) {
            continue;
        }
        // R4：作者名、出版社、书名 —— 作品的**身份信息**，不是题材。
        if identity_keys.iter().any(|identity| *identity == key) {
            continue;
        }
        // R5a：状态词之外还拖着一整句话的，是**用户评论**不是状态。
        // 实测 work 1《全职猎人》的题材里有 `最近終於又開始連載` ——
        // 它确实含「連載」二字，但那是"最近终于又开始连载了"这句吐槽。
        // 长度门槛 5 只是为了把 `連載中` / `連載結束` 这类真·状态短语放过去。
        if serial_status(trimmed).is_some() && key.chars().count() > 5 {
            continue;
        }
        // R5：矛盾状态全丢（"宁可留空"：留着哪个都可能是错的）。
        if contradictory_status && serial_status(trimmed).is_some() {
            continue;
        }
        // R6：`日本` / `SF` 这类过泛标签。
        if GENERIC_TAGS.contains(&key.as_str()) {
            continue;
        }
        // R6b：带 ASCII 表情符号的玩笑标签（`圣水:)`）。
        if looks_like_emoticon_tag(trimmed) {
            continue;
        }
        // R7：`希德尼亚的骑士`（作者的另一部作品）—— 中日文的题材词里几乎不会出现
        // 助词「的 / の」，出现且够长的基本是作品名 / 角色名。
        if looks_like_cross_reference(trimmed) {
            continue;
        }
        // R8：简繁/异体重复只留先出现的那个（bangumi 是按票数降序返回的，先到即票多的）。
        if seen.iter().any(|existing| *existing == key) {
            continue;
        }
        seen.push(key);
        out.push(trimmed.to_string());
    }
    out
}

/// 处理 bangumi 的 `tags` 数组（v0 结构：`[{"name": "…", "count": 12, "total_count": 3456}, …]`）。
///
/// 除了值本身，bangumi 还给出两个很有用的票数：
/// * `count`：有多少人给**这部作品**打了这个标签；
/// * `total_count`：全站有多少条作品打过这个标签。
///
/// `total_count == count` 说明这个标签**只在这一部作品上出现过** ——
/// 那是私人 / 玩笑标签，不是公共题材。实测 work 218 的 `圣水:)` 是 4/4
/// （全站就这四次，全在这部作品上）；而 `賽博朋克` 是 1/162（全站 162 条在用），
/// 属于"冷门但公共"的题材，必须留下 —— 所以这里**不能按票数高低过滤**，
/// 只能按"全站只有它自己用过"这一条。
pub fn clean_bangumi_tags(tags: &[Value], context: &GenreContext) -> Vec<String> {
    let names: Vec<String> = tags
        .iter()
        .filter(|tag| !is_private_tag(tag))
        .filter_map(|tag| tag.get("name").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    clean_genres(&names, context)
}

/// 这个标签是不是"只在这部作品上出现过"的私人标签。
/// 缺票数信息时（老接口 / 别的源）不判，宁可多留一枚。
fn is_private_tag(tag: &Value) -> bool {
    let count = tag.get("count").and_then(Value::as_i64);
    let total_count = tag.get("total_count").and_then(Value::as_i64);
    matches!((count, total_count), (Some(count), Some(total)) if count > 0 && count == total)
}

/// 四位年份（或与作品的 `year` 完全相同的值）。
fn is_year(value: &str, year: Option<i32>) -> bool {
    if value.chars().count() == 4 && value.chars().all(|ch| ch.is_ascii_digit()) {
        return true;
    }
    match (value.parse::<i32>(), year) {
        (Ok(parsed), Some(year)) => parsed == year,
        _ => false,
    }
}

/// 连载状态归一：简繁 / 中日写法折到同一个状态。
///
/// 注意判定顺序：`连载结束` 里既有「连载」也有「结束」，
/// 必须**先判完结**，否则"连载结束"会被当成"连载中"。
fn serial_status(value: &str) -> Option<&'static str> {
    let text = comparison_key(value);
    if text.is_empty() {
        return None;
    }
    if text.contains("完结") || text.contains("结束") || text.contains("完本") || text == "完" {
        return Some("finished");
    }
    if text.contains("连载") {
        return Some("ongoing");
    }
    if text.contains("休载") || text.contains("停载") || text.contains("断更") {
        return Some("hiatus");
    }
    None
}

/// ASCII 表情符号：`圣水:)` 这种是用户随手写的玩笑标签，不是题材。
///
/// 为什么**值**这一层也要有一条：`clean_bangumi_tags` 的私人标签规则
/// （`total_count == count`）依赖 bangumi 返回的票数，而票数在存进
/// `metadata_json.genres` 当普通字符串时就已经丢了 —— 老数据只能靠值本身认出来，
/// 否则 work 218 那个 `圣水:)` 会一直挂在库里（并集合并永远洗不掉）。
///
/// 只认固定的几个表情序列，不做"含标点就算垃圾"的宽判：
/// `4コマ(漫画)` `R18+` 这类带括号/加号的正常标签不能被误伤。
fn looks_like_emoticon_tag(value: &str) -> bool {
    const EMOTICONS: [&str; 8] = [":)", ":(", ";)", ":d", ":p", "xd", "^_^", "=)"];
    let lower = value.to_lowercase();
    EMOTICONS.iter().any(|needle| lower.contains(needle))
}

/// 含助词「的 / の」且够长的短语 = 大概率是另一部作品 / 角色的名字。
/// 实测依据：本机 13 部有题材的作品、136 个不同标签里，含「的 / の」的**只有**
/// `希德尼亚的骑士` 一个（work 218 的标签，是作者的另一部作品），
/// 所以在当前语料上这条规则没有误伤；而中日文的题材词（`科幻` `战斗` `百合`
/// `异世界` `ラブコメ`）基本不会出现助词。
///
/// 长度门槛 4 是保底：`的` 单独出现的两字标签不判。
fn looks_like_cross_reference(value: &str) -> bool {
    value.chars().count() >= 4 && (value.contains('的') || value.contains('の'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// work 218《人形之国》的真实标签（bangumi 182183，含站方返回的票数）。
    ///
    /// 票数不是摆设：`圣水:)` 是 4/4（全站只有这部作品用过 → 私人标签），
    /// `賽博朋克` 是 1/162（冷门但公共 → 必须留）。这两条一起钉住"按全站使用面过滤、
    /// 而不是按票数高低过滤"这个决定。
    fn work_218_tag_entries() -> Vec<serde_json::Value> {
        [
            ("弐瓶勉", 79, 713),
            ("漫画", 74, 405_874),
            ("科幻", 44, 19_312),
            ("废土", 31, 819),
            ("2017", 22, 5_722),
            ("讲谈社", 14, 3_550),
            ("战斗", 14, 19_983),
            ("SF", 11, 2_444),
            ("講談社", 7, 7_036),
            ("连载中", 6, 13_080),
            ("已完结", 5, 59_260),
            ("圣水:)", 4, 4),
            ("漫画系列", 4, 30_052),
            ("一般向漫画", 4, 1_145),
            ("連載中", 4, 1_381),
            ("日本漫画", 4, 7_831),
            ("複数巻", 2, 569),
            ("末世", 2, 1_798),
            ("希德尼亚的骑士", 2, 85),
            ("日本", 2, 51_732),
            ("短篇", 2, 15_656),
            ("系列", 2, 26_763),
            ("22", 1, 14),
            ("贰瓶勉", 1, 73),
            ("美少女", 1, 234),
            ("热血", 1, 13_051),
            ("冒险", 1, 5_067),
            ("腰斩", 1, 1_502),
            ("少年シリウス", 1, 3),
            ("賽博朋克", 1, 162),
        ]
        .iter()
        .map(|(name, count, total_count)| {
            json!({ "name": name, "count": count, "total_count": total_count })
        })
        .collect()
    }

    /// work 218 的真实标签名（去掉票数，用来测不依赖 count 的那几条规则）。
    fn work_218_tag_names() -> Vec<String> {
        work_218_tag_entries()
            .iter()
            .filter_map(|tag| tag.get("name").and_then(Value::as_str))
            .map(str::to_string)
            .collect()
    }

    fn work_218_context() -> GenreContext {
        GenreContext {
            title: Some("人形之国".to_string()),
            title_original: Some("人形の国".to_string()),
            alt_titles: vec!["人偶之国".to_string(), "APOSIMZ".to_string()],
            author: Some("弐瓶勉".to_string()),
            artist: None,
            // infobox 的「出版社」：标签里的 `讲谈社` / `講談社` 就是它。
            publisher: Some("講談社".to_string()),
            year: Some(2017),
        }
    }

    /// 端到端：真实的那 30 个值进去，剩下的必须都是真题材。
    ///
    /// 用 `clean_bangumi_tags`（带票数）而不是 `clean_genres`：
    /// 这是生产路径（`fetch_bangumi_subject_detail` / `parse_bangumi` 都走它）。
    #[test]
    fn end_to_end_real_work_218_tags() {
        let cleaned = clean_bangumi_tags(&work_218_tag_entries(), &work_218_context());

        // 用户点名的垃圾一个都不许剩
        for junk in [
            "弐瓶勉", "贰瓶勉", "2017", "讲谈社", "講談社", "连载中", "已完结", "連載中",
            "希德尼亚的骑士", "圣水:)", "22", "日本", "SF",
        ] {
            assert!(
                !cleaned.iter().any(|value| value == junk),
                "`{junk}` 不是题材，必须被清掉，实际剩：{cleaned:?}"
            );
        }
        // 用户点名要留下的真题材一个都不许丢
        // （`賽博朋克` 用繁体写法：bangumi 上这条标签就是这个写法，
        //   清洗只做"去重"不做"转简体"，别把用户看到的值改掉）
        for keep in ["科幻", "废土", "賽博朋克", "战斗", "热血", "冒险", "美少女"] {
            assert!(
                cleaned.iter().any(|value| value == keep),
                "`{keep}` 是真题材，不许被过度过滤，实际剩：{cleaned:?}"
            );
        }
        assert!(
            cleaned.len() >= 12,
            "真题材有十几条，洗得太狠了：{cleaned:?}"
        );
    }

    /// 票数缺失时（老接口 / 库里已经存成字符串的旧数据）只按值过滤。
    ///
    /// `圣水:)` 靠 R6b 的表情规则仍然认得出来；`赛博朋克` 这类真题材不受影响。
    #[test]
    fn without_counts_only_value_rules_apply() {
        let cleaned = clean_genres(&work_218_tag_names(), &work_218_context());
        assert!(!cleaned.iter().any(|value| value == "弐瓶勉"), "作者名仍要丢");
        assert!(!cleaned.iter().any(|value| value == "2017"), "年份仍要丢");
        assert!(!cleaned.iter().any(|value| value == "圣水:)"), "表情标签仍要丢");
        assert!(cleaned.iter().any(|value| value == "科幻"));
    }

    /// R4：与作者 / 画家重名的标签要丢掉（简繁两种写法都要丢）。
    #[test]
    fn drops_author_and_artist_duplicates() {
        let context = GenreContext {
            author: Some("弐瓶勉".to_string()),
            artist: Some("Nihei Tsutomu".to_string()),
            ..Default::default()
        };
        let cleaned = clean_genres(
            &["弐瓶勉", "贰瓶勉", "Nihei Tsutomu", "科幻"].map(str::to_string),
            &context,
        );
        assert_eq!(cleaned, vec!["科幻".to_string()]);
    }

    /// R4：与出版社重名的标签要丢掉，且简繁只算一个。
    #[test]
    fn drops_publisher_duplicates_across_scripts() {
        let context = GenreContext {
            publisher: Some("講談社".to_string()),
            ..Default::default()
        };
        let cleaned = clean_genres(&["讲谈社", "講談社", "少年漫画"].map(str::to_string), &context);
        assert_eq!(cleaned, vec!["少年漫画".to_string()]);
    }

    /// R4：与作品名 / 别名重名的标签要丢掉（标题不是题材）。
    #[test]
    fn drops_work_title_duplicates() {
        let context = GenreContext {
            title: Some("人形之国".to_string()),
            alt_titles: vec!["アポシムズ".to_string()],
            ..Default::default()
        };
        let cleaned = clean_genres(
            &["人形之国", "アポシムズ", "废土"].map(str::to_string),
            &context,
        );
        assert_eq!(cleaned, vec!["废土".to_string()]);
    }

    /// R2 / R3：纯数字与四位数年份都是别的概念。
    #[test]
    fn drops_numbers_and_years() {
        let context = GenreContext {
            year: Some(2017),
            ..Default::default()
        };
        let cleaned = clean_genres(
            &["22", "2017", "2015", "1998", "科幻"].map(str::to_string),
            &context,
        );
        assert_eq!(cleaned, vec!["科幻".to_string()]);
    }

    /// R5：互相矛盾的连载状态**一条都不留** —— 留着哪个都可能是错的。
    #[test]
    fn drops_contradictory_serial_status() {
        let cleaned = clean_genres(
            &["连载中", "已完结", "連載中", "科幻"].map(str::to_string),
            &GenreContext::default(),
        );
        assert_eq!(cleaned, vec!["科幻".to_string()], "三种说法都矛盾，只能全丢");
    }

    /// R5 的反面：**只有一个**连载状态时它是有信息的，要留下。
    /// （这条防的是"把连载状态一律当垃圾丢"的过度过滤。）
    #[test]
    fn keeps_single_serial_status() {
        let cleaned = clean_genres(
            &["已完结", "科幻"].map(str::to_string),
            &GenreContext::default(),
        );
        assert_eq!(cleaned, vec!["已完结".to_string(), "科幻".to_string()]);
    }

    /// `连载结束` 不能被当成 `连载中`。
    #[test]
    fn finished_and_ongoing_are_told_apart() {
        assert_eq!(serial_status("连载结束"), Some("finished"));
        assert_eq!(serial_status("連載中"), Some("ongoing"));
        assert_eq!(serial_status("完结"), Some("finished"));
    }

    /// R5a：带状态词的一整句话是评论，不是状态。
    ///
    /// 真实数据（work 1《全职猎人》的 bangumi 标签）：`最近終於又開始連載`。
    #[test]
    fn drops_sentence_that_merely_mentions_serialization() {
        let cleaned = clean_genres(
            &["最近終於又開始連載", "連載中", "戰鬥"].map(str::to_string),
            &GenreContext::default(),
        );
        assert_eq!(
            cleaned,
            vec!["連載中".to_string(), "戰鬥".to_string()],
            "吐槽句丢掉，真·状态短语留下来"
        );
    }

    /// R6：过泛的地区 / 无语义缩写丢掉。
    #[test]
    fn drops_generic_region_and_useless_abbreviation() {
        let cleaned = clean_genres(
            &["日本", "SF", "中国", "国产", "太短", "科幻"].map(str::to_string),
            &GenreContext::default(),
        );
        assert_eq!(cleaned, vec!["科幻".to_string()]);
    }

    /// 反向约束：两三个字的**真题材**一个都不许被丢。
    #[test]
    fn keeps_short_real_genres() {
        let real = [
            "战斗", "热血", "冒险", "科幻", "废土", "百合", "校园", "末世", "搞笑", "智斗",
            "玄幻", "音乐", "青年", "奇幻", "赛博朋克",
        ];
        let cleaned = clean_genres(&real.map(str::to_string), &GenreContext::default());
        assert_eq!(cleaned, real.map(str::to_string), "短标签不许按长度一刀切");
    }

    /// R6b：带 ASCII 表情的玩笑标签（值层面就能认出来，不依赖票数）。
    #[test]
    fn drops_emoticon_tag() {
        let cleaned = clean_genres(
            &["圣水:)", "圣水", "4コマ(漫画)", "R18+", "科幻"].map(str::to_string),
            &GenreContext::default(),
        );
        assert_eq!(
            cleaned,
            vec![
                "圣水".to_string(),
                "4コマ(漫画)".to_string(),
                "R18+".to_string(),
                "科幻".to_string()
            ],
            "只丢带表情的那条，正常带括号/加号的标签不许被误伤"
        );
    }

    /// R7：含「的」的长短语 = 另一部作品的名字。
    #[test]
    fn drops_cross_reference_title() {
        let cleaned = clean_genres(
            &["希德尼亚的骑士", "シドニアの騎士", "科幻"].map(str::to_string),
            &GenreContext::default(),
        );
        assert_eq!(cleaned, vec!["科幻".to_string()]);
    }

    /// R8：简繁/异体重复只留一个（按出现顺序，bangumi 是按票数降序给的）。
    #[test]
    fn folds_simplified_traditional_duplicates() {
        let cleaned = clean_genres(
            &["講談社風".to_string(), "讲谈社风".to_string(), "廢土".to_string(), "废土".to_string()],
            &GenreContext::default(),
        );
        assert_eq!(cleaned, vec!["講談社風".to_string(), "廢土".to_string()]);
    }

    /// R9：bangumi 私人标签（全站只有这一部作品用过）要丢掉。
    #[test]
    fn drops_private_bangumi_tag() {
        let tags = vec![
            json!({ "name": "圣水:)", "count": 4, "total_count": 4 }),
            // 冷门但公共：全站 162 条作品在用，不是私人标签。
            json!({ "name": "賽博朋克", "count": 1, "total_count": 162 }),
            // 榜上有名的大标签
            json!({ "name": "科幻", "count": 44, "total_count": 19312 }),
        ];
        let cleaned = clean_bangumi_tags(&tags, &GenreContext::default());
        assert_eq!(cleaned, vec!["賽博朋克".to_string(), "科幻".to_string()]);
    }

    /// 缺票数信息时不判私人标签（老接口 / 别的源没有 count）。
    #[test]
    fn keeps_tags_without_counts() {
        let tags = vec![json!({ "name": "科幻" })];
        assert_eq!(
            clean_bangumi_tags(&tags, &GenreContext::default()),
            vec!["科幻".to_string()]
        );
    }

    /// 空格与标点不该影响"是不是同一个值"的判断。
    #[test]
    fn comparison_key_ignores_spacing_and_punctuation() {
        assert_eq!(comparison_key("Nihei Tsutomu"), comparison_key("nihei-tsutomu"));
        assert_eq!(comparison_key("弐瓶勉"), comparison_key("贰瓶勉"));
        assert_eq!(comparison_key("講談社"), comparison_key("讲谈社"));
        assert_ne!(comparison_key("科幻"), comparison_key("奇幻"));
    }
}
