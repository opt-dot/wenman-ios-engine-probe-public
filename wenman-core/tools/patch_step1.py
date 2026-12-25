"""给 wenman-core/src/metadata.rs 打补丁：简繁折叠 + e-hentai 优先/画师兜底。"""
import pathlib

p = pathlib.Path(r"E:\file\wenman-src\wenman-core\src\metadata.rs")
s = p.read_text(encoding="utf-8")
original_len = len(s)

# ------------------------------------------------------------------ 1) normalize_title 折到简体
old = '''pub fn normalize_title(input: &str) -> String {
    input
        .to_lowercase()
        .chars()
        .filter(|ch| ch.is_alphanumeric() || ch.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}'''
new = '''pub fn normalize_title(input: &str) -> String {
    // 先折到简体再比对：e-hentai / Kobo 这类源的标题可能用繁体
    // （「沒落貴族」vs「没落贵族」），不折的话两边汉字全对不上，
    // Levenshtein 和"汉字重合度"都会判成不相关。
    crate::zh::to_simplified(input)
        .to_lowercase()
        .chars()
        .filter(|ch| ch.is_alphanumeric() || ch.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}'''
assert old in s, "normalize_title not found"
s = s.replace(old, new, 1)

# ------------------------------------------------------------------ 2) 检索变体带上另一种写法
old = '''    let cjk_chars: Vec<char> = cjk.chars().collect();
    for length in [4usize, 3, 2] {
        if cjk_chars.len() > length {
            let suffix: String = cjk_chars[cjk_chars.len() - length..].iter().collect();
            push_title_variant(&mut variants, original, suffix);
        }
    }

    variants.truncate(4);
    variants
}'''
new = '''    let cjk_chars: Vec<char> = cjk.chars().collect();
    for length in [4usize, 3, 2] {
        if cjk_chars.len() > length {
            let suffix: String = cjk_chars[cjk_chars.len() - length..].iter().collect();
            push_title_variant(&mut variants, original, suffix);
        }
    }

    // 每种写法都再补一份"另一种写法"的版本：
    // e-hentai 的标题在简繁之间不一致（「没落贵族」0 条、「沒落貴族」才可能命中，
    // 也有反过来的情况），片段同理。放在同一轮变体里，逐条试比只试原写法命中率高得多。
    let script_variants: Vec<String> = variants
        .iter()
        .flat_map(|variant| [crate::zh::to_traditional(variant), crate::zh::to_simplified(variant)])
        .collect();
    for variant in script_variants {
        push_title_variant(&mut variants, original, variant);
    }

    variants.truncate(6);
    variants
}'''
assert old in s, "search_title_variants tail not found"
s = s.replace(old, new, 1)

# 原写法本身也该有"另一种写法"的版本（放在最前面，优先试）
old = '''    // 分话/分卷文件（例如「没落贵族瑠璃川椿第1话」）先退回系列标题再搜，
    // 这样 MangaDex/Shikimori 等源才能把系列级的 NSFW/作者带回来。'''
new = '''    // 整名先试另一种写法：这是最省事又最常命中的一条。
    let traditional = crate::zh::to_traditional(original);
    if traditional != original {
        variants.push(traditional);
    }

    // 分话/分卷文件（例如「没落贵族瑠璃川椿第1话」）先退回系列标题再搜，
    // 这样 MangaDex/Shikimori 等源才能把系列级的 NSFW/作者带回来。'''
assert old in s, "search_title_variants head anchor not found"
s = s.replace(old, new, 1)

# ------------------------------------------------------------------ 3) 本子优先 e-hentai
old = '''fn apply_category_bonus(query: &MetadataQuery, candidate: &mut MetadataCandidate) {'''
new = '''/// 本子（R18 同人志）优先采信 e-hentai。
///
/// 用户定的规矩：本子先去 e-hentai 查——它对同人志的覆盖（画师/circle/语言/页数）
/// 比通用书目源强得多，而且"简体中文查不到、换繁体就查得到"这种坑也主要出在它上面。
/// 只在已经确认是 R18 的作品上给偏好，普通漫画不受影响。
fn apply_provider_preference(query: &MetadataQuery, candidate: &mut MetadataCandidate) {
    if !query.nsfw_hint {
        return;
    }
    if candidate.provider == "ehentai" {
        candidate.score = (candidate.score + 0.05).min(1.0);
    }
}

fn apply_category_bonus(query: &MetadataQuery, candidate: &mut MetadataCandidate) {'''
assert old in s, "apply_category_bonus not found"
s = s.replace(old, new, 1)

old = '''        score_candidate(&query.title, candidate);
        apply_category_bonus(query, candidate);'''
new = '''        score_candidate(&query.title, candidate);
        apply_category_bonus(query, candidate);
        apply_provider_preference(query, candidate);'''
assert old in s, "score_found body not found"
s = s.replace(old, new, 1)

p.write_text(s, encoding="utf-8")
print(f"patched steps 1-3: {original_len} -> {len(s)}")
