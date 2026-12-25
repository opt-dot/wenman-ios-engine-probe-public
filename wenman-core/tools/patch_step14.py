"""DLsite：旧的 AJAX 搜索入口已失效（返回"没找到"），改用 HTML 搜索页；
支持文件名里的作品编号直取；详情页补 romaji / 出版社 / 系列。"""
import pathlib

p = pathlib.Path(r"E:\file\wenman-src\wenman-core\src\metadata.rs")
s = p.read_text(encoding="utf-8")

# ---------------------------------------------------------------- 1) 搜索入口重写
start = s.index("fn search_dlsite(agent: &ureq::Agent, query: &MetadataQuery) -> Result<Vec<MetadataCandidate>> {")
end = s.index("// ===================== 同人志渠道：nHentai / E-Hentai =====================", start)
old = s[start:end]
assert "fsr/ajax" in old, "找不到旧的搜索实现"

new = '''/// 从标题/文件名里找 DLsite 作品编号（RJ/BJ/RE/VJ + 6 位以上数字）。
///
/// 编号是"确定无疑"的信号：直接打开作品页就能拿到全部信息，
/// 不用管它那个几乎搜不动长标题的站内搜索（实测「むちむち大百科」整名 0 条，
/// 而按作者「たこりーな」25 条、按标签「サンワコミックス」30 条）。
fn dlsite_product_id(text: &str) -> Option<String> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\\b([BRV]J\\d{6,}|RE\\d{6,})\\b").expect("dlsite product id")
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
    if let Some(product_id) = dlsite_product_id(&query.title) {
        let url = dlsite_work_url("maniax", &product_id);
        let html = agent
            .get(&url)
            .set("Referer", "https://www.dlsite.com/maniax/")
            .call()
            .context("DLsite 作品页请求失败")?
            .into_string()
            .context("DLsite 作品页读取失败")?;
        let fallback = MetadataCandidate::new("dlsite", product_id, query.title.clone());
        let mut candidate = parse_dlsite_product_page(&html, &fallback);
        candidate.id_hit = true;
        // 编号本来是"看了文件名就知道"，但要确认这一页真的是作品页（不是 404 友好页）。
        if candidate.cover_url.is_some() || candidate.author.is_some() {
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

'''
s = s[:start] + new + s[end:]

# ---------------------------------------------------------------- 2) 详情页补 romaji / 系列
old = """    if let Some(raw) = first_capture(html, &DL_BRAND_RE) {"""
new = """    // 新页面已经不用老的 work_parts 表格了，但 microdata 里有 romaji 读法，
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
    if let Some(raw) = first_capture(html, &DL_BRAND_RE) {"""
assert old in s
s = s.replace(old, new, 1)

# 新增两条正则
anchor = "static DL_MAKER_RE: LazyLock<Regex> = LazyLock::new(|| {"
extra = '''/// 新详情页里的罗马字读法：`<meta itemprop="alternateName" content="muchimuchidaihyakka">`。
static DL_ALTERNATE_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"itemprop="alternateName"\\s+content="([^"]{1,120})""#).expect("dlsite alternateName")
});

/// 系列名在 JSON-LD 面包屑里：`"name": "「むちむち大百科」系列"`。
static DL_SERIES_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""name"\\s*:\\s*"([^"]{1,80}系列)""#).expect("dlsite series")
});

''' + anchor
assert anchor in s
s = s.replace(anchor, extra, 1)

p.write_text(s, encoding="utf-8")
print("DLsite 搜索入口已重写")
