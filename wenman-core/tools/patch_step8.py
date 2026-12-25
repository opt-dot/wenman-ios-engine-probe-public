"""重写 search_ehentai 的检索词策略：全名 → 独特 CJK 片段 → 画师 tag；请求数封顶。"""
import pathlib

p = pathlib.Path(r"E:\file\wenman-src\wenman-core\src\metadata.rs")
s = p.read_text(encoding="utf-8")

start = s.index("fn search_ehentai(agent: &ureq::Agent, query: &MetadataQuery) -> Result<Vec<MetadataCandidate>> {")
end = s.index("/// Kobo 是电子书商店", start)
old_block = s[start:end]
assert "parse_ehentai_search" in s[:start], "解析函数应该已经在前面"

new_block = '''/// 挑出 e-hentai 上最可能命中的检索词（最多两个，宁少勿多）。
///
/// 实测（2026-09-11，作品《没落贵族瑠璃川椿》）：
/// - 全名「没落贵族瑠璃川椿」/「沒落貴族瑠璃川椿」→ **0 条**
///   （e-hentai 的英文/罗马字标题里没有中文名，中文译本的中文只出现在 tag 里）
/// - 独特汉字片段「瑠璃川椿」→ **15 条** ✓
/// - 画师 tag「artist:kyockcho」→ 25 条 ✓
/// 所以顺序是：全名（便宜且偶尔直接命中）→ 独特片段。
fn ehentai_search_terms(title: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let trimmed = title.trim();
    if !trimmed.is_empty() {
        terms.push(trimmed.to_string());
    }

    // 独特片段：从 `search_title_variants` 里挑"纯汉字、长度 3~6"的那条，
    // 优先最长的（「瑠璃川椿」比「川椿」更不容易撞车）。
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
    if let Some(fragment) = fragment {
        if fragment != trimmed {
            terms.push(fragment);
        }
    }
    // 兜底：另一种写法（简↔繁），片段挑不出来时至少换个写法试。
    if terms.len() < 2 {
        let traditional = crate::zh::to_traditional(trimmed);
        if traditional != trimmed {
            terms.push(traditional);
        }
    }
    terms.truncate(2);
    terms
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
        if let Ok(items) = ehentai_search(agent, term) {
            for candidate in items {
                if seen.insert(candidate.provider_id.clone()) {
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
    if found.len() < 2 && requests < 4 {
        if let Some(author) = query
            .author
            .as_deref()
            .map(str::trim)
            .filter(|value| value.chars().count() >= 3)
        {
            requests += 1;
            let tag = author.to_lowercase().replace(' ', "_");
            if let Ok(items) = ehentai_search(agent, &format!("artist:{tag}")) {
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

    // 最前面的两条补详情：title_jpn 才是能跟中文标题对上的那一份。
    for candidate in found.iter_mut().take(2) {
        fill_ehentai_detail(agent, candidate);
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
    found.truncate(6);
    Ok(found)
}

'''
s = s[:start] + new_block + s[end:]
p.write_text(s, encoding="utf-8")
print("search_ehentai 策略已重写")
