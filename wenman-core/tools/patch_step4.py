"""重写 search_ehentai：解析部分抽成纯函数，加画师兜底，收敛请求数。"""
import pathlib

p = pathlib.Path(r"E:\file\wenman-src\wenman-core\src\metadata.rs")
s = p.read_text(encoding="utf-8")
original_len = len(s)

start = s.index("fn search_ehentai(agent: &ureq::Agent, query: &MetadataQuery) -> Result<Vec<MetadataCandidate>> {")
end = s.index("/// Kobo 是电子书商店", start)
old_block = s[start:end]
assert "EHENTAI_ENTRY_RE.captures_iter" in old_block, "unexpected search_ehentai block"

new_block = '''/// 从 e-hentai 搜索结果页里抠出候选（纯函数，方便用真实页面做单测）。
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
                .find("class=\\"glink\\"")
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
fn fill_ehentai_detail(agent: &ureq::Agent, candidate: &mut MetadataCandidate) {
    let (Some(url), Some(gid)) = (candidate.url.as_deref(), Some(candidate.provider_id.clone()))
    else {
        return;
    };
    let Some(token) = url
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .map(str::to_string)
    else {
        return;
    };
    let request_url =
        format!("https://api.e-hentai.org/api.php?method=gdata&gid={gid}&token={token}");
    let Ok(detail) = get_json(agent, &request_url) else {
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
    if let Some(thumb) = meta.get("thumb").and_then(Value::as_str) {
        candidate.cover_url = Some(thumb.to_string());
    }
    if let Some(pages) = meta.get("filecount").and_then(Value::as_u64) {
        candidate.page_count = Some(pages as i64);
    }
    if let Some(tags) = meta.get("tags").and_then(Value::as_array) {
        let mut merged: Vec<String> = candidate.genres.clone();
        for tag in tags.iter().filter_map(Value::as_str) {
            // 形如 artist:kyockcho / language:chinese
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
fn search_ehentai(agent: &ureq::Agent, query: &MetadataQuery) -> Result<Vec<MetadataCandidate>> {
    let mut searches: Vec<String> = Vec::new();
    let title = query.title.trim().to_string();
    if !title.is_empty() {
        searches.push(title.clone());
        let traditional = crate::zh::to_traditional(&title);
        if traditional != title {
            searches.push(traditional);
        }
    }

    let mut found: Vec<MetadataCandidate> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (index, term) in searches.iter().enumerate() {
        if index > 0 {
            std::thread::sleep(std::time::Duration::from_millis(700));
        }
        let url = format!(
            "https://e-hentai.org/?f_search={}",
            urlencoding::encode(term)
        );
        let Ok(html) = get_html_with_cookie(agent, &url, "nw=1") else {
            continue;
        };
        for candidate in parse_ehentai_search(&html, 4) {
            if seen.insert(candidate.provider_id.clone()) {
                found.push(candidate);
            }
        }
    }

    // 标题查不到东西时（中文译本很常见），用画师标签再查一轮。
    if found.len() < 2 {
        if let Some(author) = query
            .author
            .as_deref()
            .map(str::trim)
            .filter(|value| value.chars().count() >= 3)
        {
            let tag = author.to_lowercase().replace(' ', "_");
            std::thread::sleep(std::time::Duration::from_millis(700));
            let url = format!(
                "https://e-hentai.org/?f_search={}",
                urlencoding::encode(&format!("artist:{tag}"))
            );
            if let Ok(html) = get_html_with_cookie(agent, &url, "nw=1") {
                for candidate in parse_ehentai_search(&html, 4) {
                    if seen.insert(candidate.provider_id.clone()) {
                        found.push(candidate);
                    }
                }
            }
        }
    }

    found.truncate(6);
    // 只给最前面的两条补详情，控制请求量。
    for candidate in found.iter_mut().take(2) {
        fill_ehentai_detail(agent, candidate);
        std::thread::sleep(std::time::Duration::from_millis(900));
    }
    Ok(found)
}

'''
s = s[:start] + new_block + s[end:]

# get_html 加 cookie 变体
old = '''fn get_html(agent: &ureq::Agent, url: &str) -> Result<String> {'''
new = '''/// e-hentai 的成人内容提示页可以用 `nw=1` 这个 cookie 跳过，顺手带上。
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

fn get_html(agent: &ureq::Agent, url: &str) -> Result<String> {'''
assert old in s, "get_html not found"
s = s.replace(old, new, 1)

p.write_text(s, encoding="utf-8")
print(f"search_ehentai rewritten: {original_len} -> {len(s)}")
