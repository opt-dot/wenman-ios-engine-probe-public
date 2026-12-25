use std::collections::BTreeMap;
use std::io::Read;
use std::time::Duration;

use anyhow::{Context, Result};
use flate2::read::GzDecoder;
use serde_json::Value;

use crate::metadata::MetadataQuery;

const EHTAG_DB_URL: &str =
    "https://github.com/EhTagTranslation/Database/releases/latest/download/db.raw.json.gz";

/// 把 EhTagTranslation 的 `data` 结构压平成「英文标签 → 中文名」。
pub fn parse_ehtag_translations(value: &Value) -> BTreeMap<String, String> {
    let mut translations = BTreeMap::new();
    let Some(namespaces) = value.get("data").and_then(Value::as_array) else {
        return translations;
    };
    for namespace in namespaces {
        let Some(items) = namespace.get("data").and_then(Value::as_object) else {
            continue;
        };
        for (raw, entry) in items {
            let key = raw.trim().to_lowercase();
            if key.is_empty() {
                continue;
            }
            let name = strip_markdown_icon(
                entry
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            );
            if name.is_empty() {
                continue;
            }
            translations.entry(key).or_insert_with(|| name.to_string());
        }
    }
    translations
}

pub fn fetch_ehtag_translations(
    query: &MetadataQuery,
) -> Result<BTreeMap<String, String>> {
    let mut last_error: Option<anyhow::Error> = None;
    for attempt in 0..5 {
        let mut builder = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(90))
            .user_agent("Wenman/0.1 (manga metadata; EhTagTranslation)");
        if let Some(proxy) = query
            .proxy
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            if let Ok(proxy) = ureq::Proxy::new(proxy) {
                builder = builder.proxy(proxy);
            }
        }
        let agent = builder.build();
        match agent.get(EHTAG_DB_URL).call() {
            Ok(response) => {
                let mut decoder = GzDecoder::new(response.into_reader());
                let mut text = String::new();
                match decoder.read_to_string(&mut text) {
                    Ok(_) => match serde_json::from_str::<Value>(&text) {
                        Ok(value) => return Ok(parse_ehtag_translations(&value)),
                        Err(error) => {
                            last_error =
                                Some(anyhow::Error::new(error).context("JSON 解析失败"));
                        }
                    },
                    Err(error) => {
                        last_error = Some(anyhow::Error::new(error).context("gzip 解压失败"));
                    }
                }
            }
            Err(error) => {
                last_error = Some(anyhow::Error::new(error).context("下载失败"));
            }
        }
        if attempt < 4 {
            std::thread::sleep(Duration::from_millis(600));
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("EhTagTranslation 下载失败")))
}

/// EhTagTranslation 的词条名里带有 `![图标](url)` 形式的图标标记，
/// 展示时要剥掉，只保留文字。
pub fn strip_markdown_icon(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("![") {
        out.push_str(&rest[..start]);
        match rest[start..].find("](") {
            Some(close_rel) => {
                let after = &rest[start + close_rel + 2..];
                match after.find(')') {
                    Some(end) => rest = &after[end + 1..],
                    None => {
                        out.push_str(&rest[start..]);
                        rest = "";
                        break;
                    }
                }
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

pub fn translate_tags(
    tags: &[String],
    translations: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut result = Vec::new();
    for tag in tags {
        let key = tag.trim().to_lowercase();
        let translated = translations
            .get(&key)
            .map(|value| strip_markdown_icon(value))
            .unwrap_or_else(|| tag.trim().to_string());
        if !translated.is_empty() && !result.iter().any(|existing| existing == &translated) {
            result.push(translated);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strips_markdown_icons() {
        assert_eq!(
            strip_markdown_icon("![长筒袜图标](https://example.invalid/a.webp)长筒袜"),
            "长筒袜"
        );
        assert_eq!(strip_markdown_icon("纯文字"), "纯文字");
        assert_eq!(strip_markdown_icon(""), "");
    }

    #[test]
    fn translates_with_icon_markup() {
        let mut translations = BTreeMap::new();
        translations.insert(
            "stockings".to_string(),
            "![长筒袜图标](https://example.invalid/a.webp)长筒袜".to_string(),
        );
        let result = translate_tags(&["stockings".to_string()], &translations);
        assert_eq!(result, vec!["长筒袜".to_string()]);
    }

    #[test]
    fn parses_and_translates_ehtag() {
        let value = json!({
            "data": [
                { "namespace": "language", "data": {
                    "chinese": { "name": "中文" },
                    "japanese": { "name": "日语" }
                }},
                { "namespace": "reclass", "data": {
                    "doujinshi": { "name": "同人志" },
                    "manga": { "name": "漫画" }
                }}
            ]
        });
        let translations = parse_ehtag_translations(&value);
        assert_eq!(translations.get("chinese").map(String::as_str), Some("中文"));
        assert_eq!(
            translations.get("doujinshi").map(String::as_str),
            Some("同人志")
        );
        let translated = translate_tags(
            &["Chinese".to_string(), "Doujinshi".to_string(), "Unknown".to_string()],
            &translations,
        );
        assert_eq!(translated, vec!["中文", "同人志", "Unknown"]);
    }
}
