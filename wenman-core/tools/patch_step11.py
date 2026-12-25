"""最终版 fill_ehentai_detail：改从画廊详情页 HTML 取，不依赖连不上的 api 域名。"""
import pathlib

p = pathlib.Path(r"E:\file\wenman-src\wenman-core\src\metadata.rs")
s = p.read_text(encoding="utf-8")

# 1) 新增解析用的正则（放在已有的 EHENTAI 正则旁边）
anchor = '''static EHENTAI_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"<div class="gt" title="([a-z]+):([^"]{1,60})">"#).expect("ehentai tag")
});'''
assert anchor in s
extra = anchor + '''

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
});'''
s = s.replace(anchor, extra, 1)

# 2) 用 HTML 版本替换 gdata 版本
start = s.index("fn fill_ehentai_detail(agent: &ureq::Agent, candidate: &mut MetadataCandidate) {")
end = s.index("/// e-hentai 是**本子的首选源**", start)
old = s[start:end]
assert "gdata" in old

new = '''/// 从画廊详情页补详情：封面、标签（artist/group/language/parody…）、页数、分类、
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
                .replace("&quot;", "\\"")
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

'''
s = s[:start] + new + s[end:]
p.write_text(s, encoding="utf-8")
print("fill_ehentai_detail 改成 HTML 版")
