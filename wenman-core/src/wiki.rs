//! 维基数据（Wikidata）别名/编号查询。
//!
//! 为什么需要：一个作品在中文世界里的名字五花八门（全职猎人 / HUNTER×HUNTER /
//! ハンター×ハンター / 猎人 / HXH），而各家数据源认的名字不一样 ——
//! MangaDex 认罗马字，Bangumi 认中文，e-hentai 认日文。先把这个作品"所有叫法"
//! 查出来，再拿这些名字分别去检索，命中率会明显高于只拿一个名字碰运气。
//!
//! 实测（2026-09-12）：
//! * 全职猎人 → 别名 7 个 + Bangumi 编号 24596 / AniList 30026 / MAL 26
//! * 一人之下 → 别名 3 个 + Bangumi 175459 / AniList 99402 / MAL 111580
//! * 「楓與鈴」「没落贵族瑠璃川椿」「彼女フェイス」这类同人志 → **维基没有条目**
//!   （同人志要靠 e-hentai / nhentai 的 tag 与画师，见 `metadata.rs` 里的本子源）
//!
//! 只查 wikidata.org：`zh.wikipedia.org` 实测 11 秒，太慢，不适合放在导入链路里。

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::metadata::{normalize_title, MetadataQuery};

/// 我们关心的外部编号（Wikidata 属性 → 我们内部的名字）。
const INTERESTING_IDS: &[(&str, &str)] = &[
    ("P5732", "bangumi"),
    ("P8731", "anilist"),
    ("P4087", "mal_manga"),
    ("P4086", "mal_anime"),
];

static USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

fn agent(proxy: Option<&str>) -> ureq::Agent {
    let mut builder = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(12))
        .user_agent(USER_AGENT);
    if let Some(proxy) = proxy.filter(|value| !value.trim().is_empty()) {
        if let Ok(proxy) = ureq::Proxy::new(proxy) {
            builder = builder.proxy(proxy);
        }
    }
    builder.build()
}

fn get_json(agent: &ureq::Agent, url: &str) -> Result<Value> {
    let response = agent.get(url).call().context("维基数据请求失败")?;
    response.into_json::<Value>().context("维基数据不是 JSON")
}

/// 一个作品在维基数据上查到的"其他名字 + 外部编号"。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WikiAliases {
    /// 同一个作品在其它语言/地区的叫法（不含查询用的原名）。
    pub names: Vec<String>,
    /// 外部编号：(源名字, 编号)，例如 ("bangumi", "24596")。
    pub ids: Vec<(String, String)>,
}

impl WikiAliases {
    pub fn is_empty(&self) -> bool {
        self.names.is_empty() && self.ids.is_empty()
    }

    pub fn id_for(&self, source: &str) -> Option<&str> {
        self.ids
            .iter()
            .find(|(name, _)| name == source)
            .map(|(_, value)| value.as_str())
    }
}

/// 从 `wbgetentities` 的返回里取出别名与编号（纯函数，便于用真实返回做单测）。
pub fn parse_entity(value: &Value, query_title: &str) -> WikiAliases {
    let mut out = WikiAliases::default();
    let Some(entity) = value.get("entities").and_then(Value::as_object) else {
        return out;
    };
    let Some(entity) = entity.values().next() else {
        return out;
    };
    if entity.get("missing").is_some() {
        return out;
    }

    let query_key = normalize_title(query_title);
    let mut push = |candidate: &str| {
        let text = candidate.trim();
        // 至少 3 个字：两字别名（"猎人"）太泛，拿去检索会命中
        // 「人妻猎人」这类完全不相干的作品，实测会被打分到 0.9 并自动采纳。
        if text.chars().count() < 3 {
            return;
        }
        let key = normalize_title(text);
        if key.is_empty() || key == query_key {
            return;
        }
        if !out.names.iter().any(|existing| normalize_title(existing) == key) {
            out.names.push(text.to_string());
        }
    };

    if let Some(labels) = entity.get("labels").and_then(Value::as_object) {
        for language in ["zh", "zh-hans", "zh-hant", "ja", "en"] {
            if let Some(text) = labels
                .get(language)
                .and_then(|item| item.get("value"))
                .and_then(Value::as_str)
            {
                push(text);
            }
        }
    }
    if let Some(aliases) = entity.get("aliases").and_then(Value::as_object) {
        for language in ["zh", "zh-hans", "zh-hant", "ja", "en"] {
            if let Some(items) = aliases.get(language).and_then(Value::as_array) {
                for text in items.iter().filter_map(|item| item.get("value")).filter_map(Value::as_str)
                {
                    push(text);
                }
            }
        }
    }

    if let Some(claims) = entity.get("claims").and_then(Value::as_object) {
        for (property, source) in INTERESTING_IDS {
            let Some(claim) = claims
                .get(*property)
                .and_then(Value::as_array)
                .and_then(|items| items.first())
            else {
                continue;
            };
            let Some(value) = claim
                .get("mainsnak")
                .and_then(|snak| snak.get("datavalue"))
                .and_then(|data| data.get("value"))
            else {
                continue;
            };
            let text = match value {
                Value::String(text) => text.clone(),
                Value::Number(number) => number.to_string(),
                _ => continue,
            };
            if text.trim().is_empty() {
                continue;
            }
            if !out.ids.iter().any(|(name, _)| name == source) {
                out.ids.push(((*source).to_string(), text));
            }
        }
    }

    // 名字太多没意义，留最相关的前 6 个。
    out.names.truncate(6);
    out
}

/// 从搜索结果里挑出"确实是这个作品"的那一条。
///
/// 不能只看 label：查「全职猎人」时维基返回的条目 label 是 `HUNTER×HUNTER`，
/// 真正的匹配信息在 `match` 里（`{"type":"alias","text":"全职猎人"}`）。
/// 所以 label / aliases / match.text 都要参与比对，并且折叠简繁之后再比。
pub fn pick_hit<'a>(items: &'a [Value], title: &str) -> Option<&'a Value> {
    let query_key = normalize_title(title);
    if query_key.is_empty() {
        return None;
    }
    let matches = |candidate: &str| {
        let key = normalize_title(candidate);
        !key.is_empty() && (key == query_key || key.contains(&query_key) || query_key.contains(&key))
    };
    items.iter().find(|item| {
        if item
            .get("match")
            .and_then(|value| value.get("text"))
            .and_then(Value::as_str)
            .map(matches)
            .unwrap_or(false)
        {
            return true;
        }
        if item
            .get("label")
            .and_then(Value::as_str)
            .map(matches)
            .unwrap_or(false)
        {
            return true;
        }
        item.get("aliases")
            .and_then(Value::as_array)
            .map(|aliases| {
                aliases
                    .iter()
                    .filter_map(Value::as_str)
                    .any(matches)
            })
            .unwrap_or(false)
    })
}

/// 按标题查维基数据。查不到（多数同人志就是这样）返回 `None`。
pub fn lookup(query: &MetadataQuery) -> Option<WikiAliases> {
    let title = query.title.trim();
    if title.chars().count() < 2 {
        return None;
    }
    let agent = agent(query.proxy.as_deref());
    let search_url = format!(
        "https://www.wikidata.org/w/api.php?action=wbsearchentities&format=json&language=zh&uselang=zh&limit=3&search={}",
        urlencoding::encode(title)
    );
    let search = get_json(&agent, &search_url).ok()?;
    let items = search.get("search").and_then(Value::as_array)?;
    let hit = pick_hit(items, title)?;
    let id = hit.get("id").and_then(Value::as_str)?;

    let entity_url = format!(
        "https://www.wikidata.org/w/api.php?action=wbgetentities&format=json&ids={id}&props=labels|aliases|claims&languages=zh|zh-hans|zh-hant|ja|en"
    );
    let entity = get_json(&agent, &entity_url).ok()?;
    let aliases = parse_entity(&entity, title);
    if aliases.is_empty() {
        None
    } else {
        Some(aliases)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn query(title: &str) -> MetadataQuery {
        MetadataQuery {
            title: title.to_string(),
            author: None,
            category: "manga".to_string(),
            volume: None,
            language: Some("zh".to_string()),
            bangumi_token: None,
            proxy: None,
            enable_adult_stores: false,
            nsfw_hint: false,
            force: false,
        }
    }

    #[test]
    fn parses_real_hunter_x_hunter_shape() {
        // 取自 Q696071 的真实结构（精简）。
        let value = json!({
            "entities": {
                "Q696071": {
                    "labels": {
                        "zh": {"value": "HUNTER×HUNTER"},
                        "ja": {"value": "HUNTER×HUNTER"},
                        "en": {"value": "Hunter × Hunter"}
                    },
                    "aliases": {
                        "zh": [
                            {"value": "HUNTER X HUNTER"},
                            {"value": "全职猎人"},
                            {"value": "全職獵人"},
                            {"value": "猎人"}
                        ],
                        "ja": [{"value": "ハンター×ハンター"}, {"value": "HXH"}]
                    },
                    "claims": {
                        "P5732": [{"mainsnak": {"datavalue": {"value": "24596"}}}],
                        "P8731": [{"mainsnak": {"datavalue": {"value": "30026"}}}],
                        "P4087": [{"mainsnak": {"datavalue": {"value": "26"}}}]
                    }
                }
            }
        });
        let aliases = parse_entity(&value, "全职猎人");
        // 折叠简繁之后，「全职猎人 / 全職獵人」跟查询用的是同一个名字，
        // 不该再当别名（拿去检索也不会多出信息）。
        assert!(
            !aliases
                .names
                .iter()
                .any(|name| normalize_title(name) == normalize_title("全职猎人")),
            "查询用的原名不该出现在别名里: {:?}",
            aliases.names
        );
        assert!(aliases.names.iter().any(|name| name == "HUNTER X HUNTER"));
        assert!(aliases.names.iter().any(|name| name == "ハンター×ハンター"));
        assert!(aliases.names.iter().any(|name| name == "HXH"));
        assert_eq!(aliases.id_for("bangumi"), Some("24596"));
        assert_eq!(aliases.id_for("anilist"), Some("30026"));
        assert_eq!(aliases.id_for("mal_manga"), Some("26"));
    }

    #[test]
    fn picks_hit_by_match_alias_even_when_label_is_romaji() {
        // 真实返回：查「全职猎人」，label 是 HUNTER×HUNTER，匹配信息在 match 里。
        let items = vec![json!({
            "id": "Q696071",
            "label": "HUNTER×HUNTER",
            "description": "日本系列漫畫",
            "match": {"type": "alias", "language": "zh", "text": "全职猎人"},
            "aliases": ["全职猎人"]
        })];
        let hit = pick_hit(&items, "全职猎人").expect("应该认得出来");
        assert_eq!(hit.get("id").and_then(Value::as_str), Some("Q696071"));
    }

    #[test]
    fn rejects_unrelated_hits() {
        let items = vec![json!({
            "id": "Q999",
            "label": "全職殺手",
            "description": "电影",
            "match": {"type": "label", "language": "zh", "text": "全职杀手"}
        })];
        assert!(pick_hit(&items, "全职猎人").is_none());
    }

    #[test]
    fn missing_entity_yields_nothing() {
        let value = json!({"entities": {"Q1": {"missing": ""}}});
        assert!(parse_entity(&value, "楓與鈴").is_empty());
    }

    #[test]
    fn ignores_noise_and_dedupes() {
        let value = json!({
            "entities": {
                "Q1": {
                    "labels": {"zh": {"value": "一人之下"}, "ja": {"value": "一人之下"}},
                    "aliases": {"zh": [{"value": "异人"}, {"value": "异人"}, {"value": "a"}]},
                    "claims": {}
                }
            }
        });
        let aliases = parse_entity(&value, "一人之下");
        // 「异人」只有两个字，太泛，直接丢掉。
        assert!(aliases.names.is_empty(), "实际 {:?}", aliases.names);
        assert!(aliases.ids.is_empty());
    }
}
