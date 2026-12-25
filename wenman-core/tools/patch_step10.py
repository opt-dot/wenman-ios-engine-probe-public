"""修 fill_ehentai_detail：gdata 现在只认 POST + JSON，顺带多取几个字段。"""
import pathlib

p = pathlib.Path(r"E:\file\wenman-src\wenman-core\src\metadata.rs")
s = p.read_text(encoding="utf-8")

start = s.index("fn fill_ehentai_detail(agent: &ureq::Agent, candidate: &mut MetadataCandidate) {")
end = s.index("/// e-hentai 是**本子的首选源**", start)
old = s[start:end]
assert "gdata" in old and "get_json" in old

new = '''fn fill_ehentai_detail(agent: &ureq::Agent, candidate: &mut MetadataCandidate) {
    let (Some(url), provider_id) = (candidate.url.clone(), candidate.provider_id.clone()) else {
        return;
    };
    let Some(token) = url.trim_end_matches('/').rsplit('/').next().map(str::to_string) else {
        return;
    };

    // 注意：gdata 只接受 **POST + JSON body**。
    // 老代码用 GET 查询串（?method=gdata&gid=..&token=..），现在只会返回
    // `{"error":"Empty JSON Request"}` —— 详情一直是静默失败，title_jpn / 封面 /
    // 标签全都补不上，候选分数自然很低。
    let body = format!(
        r#"{{"method":"gdata","gidlist":[[{provider_id},"{token}"]],"namespace":1}}"#
    );
    let response = match agent
        .post("https://api.e-hentai.org/api.php")
        .set("User-Agent", USER_AGENT)
        .set("Content-Type", "application/json")
        .send_string(&body)
    {
        Ok(response) => response,
        Err(_) => return,
    };
    let Ok(detail) = response.into_json::<Value>() else {
        return;
    };
    let Some(meta) = detail
        .get("gmetadata")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
    else {
        return;
    };

    if let Some(title_jpn) = meta
        .get("title_jpn")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        candidate.title_original = Some(title_jpn.to_string());
    }
    // gdata 的 title 一般比搜索结果卡片上更完整（带汉化组、版本标记）。
    if let Some(title) = meta
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        if title != candidate.title {
            let full = title.to_string();
            if !candidate.alt_titles.iter().any(|existing| existing == &full) {
                candidate.alt_titles.push(full);
            }
        }
    }
    if let Some(thumb) = meta
        .get("thumb")
        .and_then(Value::as_str)
        .filter(|value| value.starts_with("http"))
    {
        candidate.cover_url = Some(thumb.to_string());
    }
    if let Some(category) = meta.get("category").and_then(Value::as_str) {
        // Doujinshi / Manga / Artist CG / Game CG / Image Set / Cosplay / Non-H
        if candidate.media_type.is_none() {
            candidate.media_type = Some("漫画".to_string());
        }
        if category != "Doujinshi" && category != "Manga" {
            candidate.genres.push(category.to_string());
        }
    }
    if let Some(posted) = meta
        .get("posted")
        .and_then(Value::as_str)
        .and_then(|value| value.parse::<i64>().ok())
    {
        // posted 是 Unix 秒；粗算一年够用（年只用于展示和少量打分）。
        let year = 1970 + (posted / 31_556_952) as i32;
        if (1970..2100).contains(&year) {
            candidate.year = Some(year);
        }
    }
    if let Some(tags) = meta.get("tags").and_then(Value::as_array) {
        let mut merged: Vec<String> = candidate.genres.clone();
        for tag in tags.iter().filter_map(Value::as_str) {
            // 形如 artist:kyockcho / language:chinese / parody:to love-ru
            let name = tag.split(':').nth(1).unwrap_or(tag).trim();
            if name.is_empty() {
                continue;
            }
            if (tag.starts_with("artist:") || tag.starts_with("group:")) && candidate.author.is_none()
            {
                candidate.author = Some(name.to_string());
            }
            if !merged.iter().any(|existing| existing == name) {
                merged.push(name.to_string());
            }
        }
        candidate.genres = merged;
    }
}

'''
s = s[:start] + new + s[end:]
p.write_text(s, encoding="utf-8")
print("gdata 改 POST")
