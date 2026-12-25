"""按测试暴露的问题修：
1) 中文标题里夹空格（「没落貴族　瑠璃川椿」）时 substring 匹配失败 → 去掉空白再比；
2) e-hentai 偏好不能只加分（满分会被截断）→ 同分时排前面；
3) search_title_variants 要把整名的两种写法都放进去。
"""
import pathlib

p = pathlib.Path(r"E:\file\wenman-src\wenman-core\src\metadata.rs")
s = p.read_text(encoding="utf-8")

# ---------------------------------------------------------------- (1) 去空白比较
old = '''fn score_candidate(query_title: &str, candidate: &mut MetadataCandidate) {
    let query = normalize_title(query_title);
    let title = normalize_title(&candidate.title);
    if query.is_empty() || title.is_empty() {
        candidate.score = 0.0;
        return;
    }'''
new = '''/// 去掉所有空白：中日文标题里经常夹着全角空格/半角空格
/// （「メイド教育。－没落貴族　瑠璃川椿－」），
/// 不去掉的话"包含"判断会断在空格上，明明是同一部作品也判成不相关。
fn compact(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_whitespace()).collect()
}

fn score_candidate(query_title: &str, candidate: &mut MetadataCandidate) {
    let query = normalize_title(query_title);
    let title = normalize_title(&candidate.title);
    if query.is_empty() || title.is_empty() {
        candidate.score = 0.0;
        return;
    }
    // 去空白版本：只在两边都是汉字标题时用来做"包含/前缀"判断。
    let query_compact = compact(&query);
    let title_compact = compact(&title);
    let use_compact = crate::zh::has_cjk(&query_compact)
        && query_compact != query
        || crate::zh::has_cjk(&title_compact) && title_compact != title;
    let (query_for_contains, title_for_contains) = if use_compact {
        (query_compact.as_str(), title_compact.as_str())
    } else {
        (query.as_str(), title.as_str())
    };'''
assert old in s
s = s.replace(old, new, 1)

# 用去空白版本做包含/前缀/长度判断
old = '''    let query_len = query.chars().count();
    let title_len = title.chars().count();
    let original_normalized = candidate.title_original.as_deref().map(normalize_title);
    let exact = title == query || original_normalized.as_deref() == Some(query.as_str());'''
new = '''    let query_len = query_for_contains.chars().count();
    let title_len = title_for_contains.chars().count();
    let original_normalized = candidate
        .title_original
        .as_deref()
        .map(normalize_title)
        .map(|value| if use_compact { compact(&value) } else { value });
    let exact = title_for_contains == query_for_contains
        || original_normalized.as_deref() == Some(query_for_contains);'''
assert old in s
s = s.replace(old, new, 1)

old = '''    } else if title.starts_with(&query) && title_len > query_len {'''
new = '''    } else if title_for_contains.starts_with(query_for_contains) && title_len > query_len {'''
assert old in s
s = s.replace(old, new, 1)

old = '''    } else if title.contains(&query) {'''
new = '''    } else if title_for_contains.contains(query_for_contains) {'''
assert old in s
s = s.replace(old, new, 1)

old = '''    } else if query.contains(&title)
        && title_len >= 4'''
new = '''    } else if query_for_contains.contains(title_for_contains)
        && title_len >= 4'''
assert old in s
s = s.replace(old, new, 1)

old = '''            let common_substring = longest_common_substring_len(&query, &title);'''
new = '''            let common_substring = longest_common_substring_len(
                query_for_contains,
                title_for_contains,
            );'''
assert old in s
s = s.replace(old, new, 1)

# ---------------------------------------------------------------- (2) 同分时 e-hentai 排前面
old = '''fn dedupe_and_sort(mut candidates: Vec<MetadataCandidate>) -> Vec<MetadataCandidate> {
    candidates.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });'''
new = '''/// 排序：分数优先，同分时本子相关的源（e-hentai）排前面，再看信息丰满度。
/// 为什么需要同分规则：命中越准分数越容易顶到 1.0（题材加成也会顶满），
/// 光靠加分区分不出"谁更可信"，所以本子这条偏好必须做成排序权重。
fn dedupe_and_sort(
    mut candidates: Vec<MetadataCandidate>,
    prefer_ehentai: bool,
) -> Vec<MetadataCandidate> {
    candidates.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                if !prefer_ehentai {
                    return std::cmp::Ordering::Equal;
                }
                let rank = |name: &str| if name == "ehentai" { 0 } else { 1 };
                rank(&a.provider).cmp(&rank(&b.provider))
            })
            .then_with(|| candidate_richness(b).cmp(&candidate_richness(a)))
    });'''
assert old in s
s = s.replace(old, new, 1)

old = '''fn dedupe_candidates(candidates: Vec<MetadataCandidate>) -> Vec<MetadataCandidate> {
    let mut result = dedupe_and_sort(candidates);
    result.truncate(12);
    result
}'''
new = '''fn dedupe_candidates(
    candidates: Vec<MetadataCandidate>,
    prefer_ehentai: bool,
) -> Vec<MetadataCandidate> {
    let mut result = dedupe_and_sort(candidates, prefer_ehentai);
    result.truncate(12);
    result
}'''
assert old in s
s = s.replace(old, new, 1)

s = s.replace('''    let candidates = run_providers_parallel(&agent, query, &primary);
    let mut result = dedupe_candidates(candidates);''',
'''    let prefer_ehentai = query.nsfw_hint && query.category == "manga";
    let candidates = run_providers_parallel(&agent, query, &primary);
    let mut result = dedupe_candidates(candidates, prefer_ehentai);''', 1)

s = s.replace('''        result.extend(extra);
        result = dedupe_candidates(result);''',
'''        result.extend(extra);
        result = dedupe_candidates(result, prefer_ehentai);''', 1)

# ---------------------------------------------------------------- (3) 整名两种写法都进变体
old = '''    // 整名先试另一种写法：这是最省事又最常命中的一条。
    let traditional = crate::zh::to_traditional(original);
    if traditional != original {
        variants.push(traditional);
    }'''
new = '''    // 整名先试"另一种写法"：这是最省事又最常命中的一条。
    // 简繁两个方向都要试——「没落贵族」查得到、「沒落貴族」查不到，反过来也有。
    for alternative in [
        crate::zh::to_traditional(original),
        crate::zh::to_simplified(original),
    ] {
        if alternative != original {
            push_title_variant(&mut variants, original, alternative);
        }
    }'''
assert old in s
s = s.replace(old, new, 1)

p.write_text(s, encoding="utf-8")
print("patched matching + ranking + variants")
