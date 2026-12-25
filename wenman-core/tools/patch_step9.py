"""e-hentai 检索再优化：加语言过滤的标签检索 + 按便宜相关度挑详情。"""
import pathlib

p = pathlib.Path(r"E:\file\wenman-src\wenman-core\src\metadata.rs")
s = p.read_text(encoding="utf-8")

# 1) 便宜的预排序：只看可见标题里的汉字重合度
anchor = "fn ehentai_search(agent: &ureq::Agent, term: &str) -> Result<Vec<MetadataCandidate>> {"
assert anchor in s
prescore = '''/// 便宜的预排序：只看搜索结果卡片上能看到的标题（不额外发请求）。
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

''' + anchor
s = s.replace(anchor, prescore, 1)

# 2) 作者检索带上 language:chinese
old = '''            let tag = author.to_lowercase().replace(' ', "_");
            if let Ok(items) = ehentai_search(agent, &format!("artist:{tag}")) {'''
new = '''            let tag = author.to_lowercase().replace(' ', "_");
            // 中文译本的中文名只出现在 tag 里，所以"画师 + 中文"是最强的信号：
            // 一次请求就能把这部作品的汉化版都捞出来。
            if let Ok(items) = ehentai_search(agent, &format!("artist:{tag} language:chinese")) {'''
assert old in s
s = s.replace(old, new, 1)

# 3) 按预排序挑要补详情的候选
old = '''    // 最前面的两条补详情：title_jpn 才是能跟中文标题对上的那一份。
    for candidate in found.iter_mut().take(2) {
        fill_ehentai_detail(agent, candidate);
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
    found.truncate(6);
    Ok(found)'''
new = '''    // 按"看起来有多像"排序，再给最像的几条补详情：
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
    Ok(found)'''
assert old in s
s = s.replace(old, new, 1)

p.write_text(s, encoding="utf-8")
print("e-hentai 检索策略再优化完成")
