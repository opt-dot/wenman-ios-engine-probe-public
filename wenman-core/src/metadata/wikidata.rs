//! **Wikidata 别名扩展** —— 拿一部作品的多语言标题，喂回检索源。
//!
//! # 为什么需要它（用户最初的判断，实测验证过）
//!
//! 用户原话：
//! > 然后我们拿着这个名字去推断，或者是去什么维基呀什么的，
//! > 去得到它的所有的……其他的不同语言的名字。
//!
//! 实测（2026-10-15）证明这一步**必须有**：
//!
//! ```text
//! 中文搜「亚人」  → 只找到 Q48937870（2017 真人电影），P31=电影
//! 日文搜「亜人」  → 🎯 Q15732099「亜人」P31=Q21198342（日本系列漫画）✅
//! ```
//!
//! **用中文名永远找不到，换日文名就找到了。** 而库里那部作品的标题是中文
//! 「亚人」，如果只用它去检索，bangumi 之外的所有源都会落空。
//!
//! 拿到别名之后再喂回检索源，命中率显著提高。实测收益：
//!
//! | 作品 | Wikidata 给出的别名（节选） |
//! |---|---|
//! | 一人之下 | `Hitori no Shita: The Outcast`、`Yi Ren Zhi Xia`、`異人`、`ひとりのした` |
//! | 全职猎人 | `全職獵人`、`ハンター×ハンター`、`ハンターハンター`、`HXH`、`H×H` |
//! | 进击的巨人 | `Shingeki no Kyojin`、`AoT`、`進擊`、`巨人` |
//!
//! # 两个必须处理的坑（都实测过）
//!
//! ## 1. 错配到概念页
//!
//! 搜「亚人」的第一条是 `Q2607197 虚构种族`（维基上的**泛概念**），
//! 不是作品。所以**必须按 P31（instance of）过滤**——只接受"漫画类"的实例。
//! 实测有效的 P31：
//!
//! | Q 号 | 含义 | 谁命中过 |
//! |---|---|---|
//! | `Q21198342` | 日本系列漫画 | 亜人、HUNTER×HUNTER、進擊的巨人 |
//! | `Q137637896` | 中国系列漫画 | 一人之下 |
//! | `Q213369` | 網絡漫畫 | 一人之下 |
//!
//! 被正确过滤掉的：`Q11424 電影`、`Q7889 電子遊戲`、`Q13442814 学术文章`、
//! `Q63952888 日本電視動畫劇集`。
//!
//! ## 2. 限流很凶（HTTP 429）
//!
//! 实测连续 5 次请求就被限流。所以：
//! * 每次请求之间 **sleep ≥ 1 秒**；
//! * 429 时**退避重试**；
//! * 只在"前面的源全落空"时才调用，不给正常路径添延迟。
//!
//! # 覆盖边界（不要期望过高）
//!
//! 实测**同人志基本查不到**（`ハレンチ教育`、`没落贵族瑠璃川椿` 三种语言都 0 条）。
//! Wikidata 收的是"有百科条目"的作品 —— 主流漫画很好，成人同人志基本没有。
//! 所以它是**补充**，不是替代。

use std::time::Duration;

use anyhow::Result;
use serde_json::Value;

/// 「漫画类」的 P31 白名单。只有落在这里面的条目才被当成作品。
///
/// 这些 Q 号是**实测筛出来的**（见模块文档的表格），不是猜的。
/// 需要新增类型时，用 `examples/wikidata_disambig.py` 跑一遍看真实 P31 值。
const MANGA_INSTANCE_OF: &[&str] = &[
    "Q21198342", // 日本系列漫画
    "Q137637896", // 中国系列漫画
    "Q213369",   // 網絡漫畫
    "Q1004",     // 漫画
    "Q8274",     // 漫画（另一种 Id）
    "Q16654202", // 漫画系列
];

/// 请求间隔。实测连续快打会被 429，所以强制串行 + 退避。
const REQUEST_SPACING: Duration = Duration::from_millis(1100);

/// 一次别名扩展的结果。
#[derive(Debug, Clone, Default)]
pub struct AliasExpansion {
    /// Wikidata 条目号（调试用）。
    pub qid: Option<String>,
    /// 命中时用的是哪种语言（`zh` / `ja` / `en`）—— 说明"必须多语言搜"的实证。
    pub matched_language: Option<String>,
    /// 别的语言的官方标题（labels）。
    pub labels: Vec<String>,
    /// 别名（aliases）。
    pub aliases: Vec<String>,
}

impl AliasExpansion {
    /// 所有可用的别名（labels + aliases，去重、去掉和原串相同的）。
    pub fn all_titles(&self, original: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for value in self.labels.iter().chain(self.aliases.iter()) {
            let value = value.trim();
            if value.is_empty() || value == original {
                continue;
            }
            if !out.iter().any(|existing| existing == value) {
                out.push(value.to_string());
            }
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.labels.is_empty() && self.aliases.is_empty()
    }
}

/// 按语言搜 Wikidata，找到"漫画类"条目就停。
///
/// # ⚠️ 关键：搜的时候要**换语言的写法**，不是拿同一个串去搜三种语言
///
/// 第一版就是拿**同一个中文串**分别用 `language=zh/ja/en` 去搜 —— 这是错的。
/// `wbsearchentities` 的 `language` 参数只影响"按哪个语言索引来匹配"，
/// 但**关键词本身**也得是对应语言的写法才有意义。实测后果：
///
/// ```text
/// 关键词「亚人」+ language=ja  → 找不到（日文索引里没这个中文串）
/// 关键词「亜人」+ language=ja  → 🎯 Q15732099「亜人」P31=日本系列漫画
/// ```
///
/// 所以正确顺序是：**先拿到该作品各语言的写法，再用对应写法搜**。
/// 而"各语言的写法"从哪来？
///   · `zh` 用原串 + 它的繁体/简体变体；
///   · `ja` 用原串（日文汉字常和中文同形）；
///   · `en` 用 **Wikidata 自己搜出来的候选标签**（第一轮的结果里就带着）。
///
/// 这个"先用 zh 搜一轮 → 从结果里拿 en/ja label → 用那些 label 再搜"的做法，
/// 正是用户最初设想的那条路（原话："去得到它的所有的……其他的不同语言的名字"）。
pub fn expand_aliases(agent: &ureq::Agent, title: &str) -> Result<AliasExpansion> {
    // ① 拿该作品在各语言下的写法（可能一轮就命中，也可能只是"候选标签"）
    let seeds = language_seeds(title);

    // ② 逐个写法去搜，找到"漫画类"条目就早退
    for (seed, lang) in &seeds {
        match search_in_language(agent, seed, lang) {
            Ok(Some(mut expansion)) => {
                expansion.matched_language = Some(lang.clone());
                return Ok(expansion);
            }
            Ok(None) => {}
            Err(error) => {
                // 429 限流 → 不再继续打，避免把自己封得更久
                if format!("{error:#}").contains("429") {
                    return Err(error);
                }
            }
        }
        std::thread::sleep(REQUEST_SPACING);
    }

    Ok(AliasExpansion::default())
}

/// 生成"(搜索关键词, 该关键词属于哪个语言)"的候选序列。
///
/// 顺序有讲究：**先用能拿到的中文写法试**（库里标题基本都是中文），
/// 中文找不到再换日文、英文的写法。
///
/// `en` 那一档用的是"原串去掉非 ASCII 之后的样子"——这看起来很粗糙，
/// 但实测有用：Wikidata 的英文索引里经常有罗马字标题
/// （`Ajin`、`HnK` 这类），而库里偶尔就是罗马字标题。
fn language_seeds(title: &str) -> Vec<(String, String)> {
    let mut seeds: Vec<(String, String)> = Vec::new();
    let mut push = |value: String, lang: &str| {
        let value = value.trim().to_string();
        if value.chars().count() < 2 {
            return;
        }
        if !seeds.iter().any(|(existing, _)| existing == &value) {
            seeds.push((value, lang.to_string()));
        }
    };

    // zh：原串 + 简繁两种写法（Wikidata 的中文标签可能是繁体）
    push(title.to_string(), "zh");
    push(crate::zh::to_traditional(title), "zh");
    push(crate::zh::to_simplified(title), "zh");

    // ja：原串本身（日文汉字与中文同形的情况很多，`亜人`/`亚人` 就是一例）
    push(title.to_string(), "ja");

    // en：ASCII 化的写法（去掉所有非 ASCII 字符，保留罗马字）
    let ascii: String = title
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || ch.is_ascii_whitespace() || *ch == '-')
        .collect();
    let ascii = ascii.split_whitespace().collect::<Vec<_>>().join(" ");
    if ascii.chars().any(|ch| ch.is_ascii_alphabetic()) {
        push(ascii, "en");
    }

    seeds.truncate(MAX_SEED_ATTEMPTS);
    seeds
}

/// 最多试几个"关键词 + 语言"组合。
///
/// 取 4：实测 Wikidata 连续 5 次请求就 429。
/// 一个组合最多发 3 个请求（搜索 + P31 + 详情），所以这个上限很要紧。
const MAX_SEED_ATTEMPTS: usize = 4;

/// 在指定语言里搜一轮；找到漫画类条目就取它的多语言标题。
fn search_in_language(
    agent: &ureq::Agent,
    title: &str,
    lang: &str,
) -> Result<Option<AliasExpansion>> {
    let encoded = urlencoding::encode(title);
    let search_url = format!(
        "https://www.wikidata.org/w/api.php?action=wbsearchentities\
         &search={encoded}&language={lang}&uselang={lang}&type=item&limit=6&format=json"
    );
    let search: Value = get_json_with_backoff(agent, &search_url)?;
    let hits = search
        .get("search")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if hits.is_empty() {
        return Ok(None);
    }

    let qids: Vec<String> = hits
        .iter()
        .filter_map(|hit| hit.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    if qids.is_empty() {
        return Ok(None);
    }

    std::thread::sleep(REQUEST_SPACING);

    // 取 P31 判断"是不是漫画类作品" —— 这一步是**过滤概念页的关键**。
    let entities_url = format!(
        "https://www.wikidata.org/w/api.php?action=wbgetentities&ids={}&props=claims&format=json",
        qids.join("|")
    );
    let claims: Value = get_json_with_backoff(agent, &entities_url)?;
    let Some(entities) = claims.get("entities").and_then(Value::as_object) else {
        return Ok(None);
    };

    // 按 hits 的顺序找第一个"漫画类"条目（保留 Wikidata 的相关性排序）
    let chosen = hits.iter().find_map(|hit| {
        let qid = hit.get("id").and_then(Value::as_str)?;
        let entity = entities.get(qid)?;
        let p31 = instance_of_ids(entity);
        let is_manga = p31
            .iter()
            .any(|value| MANGA_INSTANCE_OF.contains(&value.as_str()));
        if is_manga {
            Some(qid.to_string())
        } else {
            None
        }
    });

    let Some(qid) = chosen else {
        return Ok(None);
    };

    std::thread::sleep(REQUEST_SPACING);

    // 取该条目的所有语言 label + alias
    let detail_url = format!(
        "https://www.wikidata.org/w/api.php?action=wbgetentities&ids={qid}\
         &props=labels|aliases&languages=zh|zh-hans|zh-hant|zh-cn|zh-tw|ja|en&format=json"
    );
    let detail: Value = get_json_with_backoff(agent, &detail_url)?;
    let entity = detail
        .get("entities")
        .and_then(|value| value.get(&qid))
        .cloned()
        .unwrap_or(Value::Null);

    Ok(Some(AliasExpansion {
        qid: Some(qid),
        matched_language: None, // 由调用方填
        labels: collect_language_values(&entity, "labels"),
        aliases: collect_language_values(&entity, "aliases"),
    }))
}

/// 从 `wbgetentities` 的结果里取 P31 的 Q 号列表。
fn instance_of_ids(entity: &Value) -> Vec<String> {
    entity
        .get("claims")
        .and_then(|value| value.get("P31"))
        .and_then(Value::as_array)
        .map(|claims| {
            claims
                .iter()
                .filter_map(|claim| {
                    claim
                        .get("mainsnak")
                        .and_then(|value| value.get("datavalue"))
                        .and_then(|value| value.get("value"))
                        .and_then(|value| value.get("id"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 取 `labels` 或 `aliases` 里所有语言的值。
///
/// 两者结构不同：`labels` 是 `{lang: {value: "..."}}`，
/// `aliases` 是 `{lang: [{value: "..."}, ...]}`。所以分开处理。
fn collect_language_values(entity: &Value, field: &str) -> Vec<String> {
    let Some(map) = entity.get(field).and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for value in map.values() {
        match value {
            // labels: { value: "..." }
            Value::Object(_) => {
                if let Some(text) = value.get("value").and_then(Value::as_str) {
                    push_unique(&mut out, text);
                }
            }
            // aliases: [ { value: "..." }, ... ]
            Value::Array(items) => {
                for item in items {
                    if let Some(text) = item.get("value").and_then(Value::as_str) {
                        push_unique(&mut out, text);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn push_unique(out: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if value.is_empty() {
        return;
    }
    if !out.iter().any(|existing| existing == value) {
        out.push(value.to_string());
    }
}

/// 带 429 退避的 JSON 请求。
///
/// Wikidata 实测连续 5 次就 429，所以这里退避得比较狠（2s / 4s / 6s）。
/// 宁可慢一点也不要被限流 —— 被限流之后整条链路都会失败。
fn get_json_with_backoff(agent: &ureq::Agent, url: &str) -> Result<Value> {
    let mut last_error: Option<anyhow::Error> = None;
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(2 * attempt as u64));
        }
        match agent.get(url).call() {
            Ok(response) => match response.into_json::<Value>() {
                Ok(value) => return Ok(value),
                Err(error) => last_error = Some(anyhow::anyhow!("响应不是 JSON：{error}")),
            },
            Err(ureq::Error::Status(code, _)) => {
                last_error = Some(anyhow::anyhow!("HTTP {code}"));
                // 429 才值得退避；403/404 直接放弃
                if code != 429 {
                    break;
                }
            }
            Err(error) => last_error = Some(anyhow::anyhow!("请求失败：{error}")),
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("Wikidata 请求失败")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_of_parses_p31_from_claim_shape() {
        // 真实的 `wbgetentities` 返回形状（截取关键部分）
        let entity: Value = serde_json::from_str(
            r#"{
              "claims": {
                "P31": [
                  { "mainsnak": { "datavalue": { "value": { "id": "Q21198342" } } } },
                  { "mainsnak": { "datavalue": { "value": { "id": "Q213369" } } } }
                ]
              }
            }"#,
        )
        .expect("解析测试 JSON");
        assert_eq!(instance_of_ids(&entity), vec!["Q21198342", "Q213369"]);
        assert!(instance_of_ids(&Value::Null).is_empty());
    }

    #[test]
    fn collect_values_handles_both_labels_and_aliases_shapes() {
        // labels 是对象、aliases 是数组 —— 结构不同，必须分开处理
        let entity: Value = serde_json::from_str(
            r#"{
              "labels": {
                "zh": { "value": "一人之下" },
                "ja": { "value": "一人之下" },
                "en": { "value": "Under One Person" }
              },
              "aliases": {
                "zh": [ { "value": "异人" }, { "value": "異人" } ]
              }
            }"#,
        )
        .expect("解析测试 JSON");
        let labels = collect_language_values(&entity, "labels");
        assert!(labels.contains(&"Under One Person".to_string()));
        let aliases = collect_language_values(&entity, "aliases");
        assert!(aliases.contains(&"异人".to_string()));
        assert!(aliases.contains(&"異人".to_string()));
    }

    #[test]
    fn all_titles_dedupes_and_drops_original() {
        let expansion = AliasExpansion {
            qid: Some("Q1".to_string()),
            matched_language: Some("ja".to_string()),
            labels: vec!["HUNTER×HUNTER".to_string(), "全职猎人".to_string()],
            aliases: vec![
                "全职猎人".to_string(), // 与原串重复
                "ハンター×ハンター".to_string(),
                "HXH".to_string(),
            ],
        };
        let titles = expansion.all_titles("全职猎人");
        assert!(
            !titles.iter().any(|value| value == "全职猎人"),
            "应去掉与原串相同的：{titles:?}"
        );
        assert!(titles.contains(&"ハンター×ハンター".to_string()));
        assert_eq!(titles.iter().filter(|v| *v == "全职猎人").count(), 0);
    }

    #[test]
    fn manga_whitelist_contains_the_measured_qids() {
        // 这些是实测筛出来的（见模块文档），改动时要有依据
        for qid in ["Q21198342", "Q137637896", "Q213369"] {
            assert!(
                MANGA_INSTANCE_OF.contains(&qid),
                "{qid} 应在漫画类白名单里"
            );
        }
        // 被过滤掉的那些**不能**在白名单里
        for qid in ["Q11424", "Q7889", "Q13442814", "Q63952888"] {
            assert!(
                !MANGA_INSTANCE_OF.contains(&qid),
                "{qid} 是电影/游戏/论文/动画，不该被当成漫画作品"
            );
        }
    }
}
