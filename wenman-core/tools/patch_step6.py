"""把 score_candidate 拆成"单标题匹配 + 取最优"，让 title_original 也参与包含/子串判断。"""
import pathlib

p = pathlib.Path(r"E:\file\wenman-src\wenman-core\src\metadata.rs")
s = p.read_text(encoding="utf-8")

start = s.index("fn score_candidate(query_title: &str, candidate: &mut MetadataCandidate) {")
end = s.index("/// 本子（R18 同人志）优先采信 e-hentai。", start)
old_block = s[start:end]
assert "match_kind" in old_block and len(old_block) > 2000, f"unexpected block size {len(old_block)}"

new_block = '''/// 去掉所有空白：中日文标题里经常夹着全角空格/半角空格
/// （「メイド教育。－没落貴族　瑠璃川椿－」），
/// 不去掉的话"包含"判断会断在空格上，明明是同一部作品也判成不相关。
fn compact(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_whitespace()).collect()
}

/// 一个标题和查询的匹配结果：(分数, 匹配类型, 是否算"别名命中")。
fn match_title(query: &str, query_compact: &str, raw_title: &str) -> (f32, &'static str, bool) {
    let title = normalize_title(raw_title);
    if title.is_empty() {
        return (0.0, "fuzzy", false);
    }
    let title_compact = compact(&title);
    let use_compact = title_compact != title;
    let (query_for_match, title_for_match) = if use_compact {
        (query_compact, title_compact.as_str())
    } else {
        (query, title.as_str())
    };

    let title_score = strsim::normalized_levenshtein(query, &title) as f32;
    let title_score = title_score.max(strsim::normalized_levenshtein(
        query_for_match,
        title_for_match,
    ) as f32);
    let query_len = query_for_match.chars().count();
    let title_len = title_for_match.chars().count();

    if title_for_match == query_for_match {
        return (1.0, "exact", false);
    }
    if title_for_match.starts_with(query_for_match) && title_len > query_len {
        // 衍生作/外传：查询「全职猎人」，候选「全职猎人：西索外传」。
        return ((title_score + 0.05).min(0.8), "prefix_extra", false);
    }
    if title_for_match.contains(query_for_match) {
        // 官方标题包含本地俗称，且俗称不在开头，例如
        // 「メイド教育。－没落貴族　瑠璃川椿－」包含「没落贵族瑠璃川椿」。
        let ratio = query_len as f32 / title_len.max(1) as f32;
        return ((0.82 + 0.18 * ratio).max(title_score).min(0.9), "substring", true);
    }
    if query_for_match.contains(title_for_match)
        && title_len >= 4
        && title_len as f32 / query_len.max(1) as f32 >= 0.34
    {
        // 本地标题包含官方短标题，例如「一人之下 第1季」包含「一人之下」。
        //
        // 门槛必须卡死：只要求"包含"的话，一个 4 个字母的通用短词只要出现在
        // 长标题里就会被打到 0.9 分，直接越过自动采纳阈值 —— 真实事故：
        // 「Kanojo Face 女友的真實樣貌」被配成六本木綾的《Face》(bangumi 179746)，
        // 而那本其实是真白しらこ的《彼女フェイス》。
        // 比例不达标时不进入本分支，留给后面的汉字重合度规则。
        let ratio = title_len as f32 / query_len.max(1) as f32;
        return ((0.82 + 0.18 * ratio).max(title_score).min(0.9), "substring", true);
    }
    if query_len >= 4 {
        // 简繁/中日汉字混用：不要求完整包含，按汉字重合度 + 最长公共子串判断。
        let query_cjk: std::collections::HashSet<char> = query_for_match
            .chars()
            .filter(|ch| is_cjk_char(*ch))
            .collect();
        let title_cjk: std::collections::HashSet<char> = title_for_match
            .chars()
            .filter(|ch| is_cjk_char(*ch))
            .collect();
        if !query_cjk.is_empty() {
            let common = query_cjk.intersection(&title_cjk).count();
            let overlap = common as f32 / query_cjk.len() as f32;
            let common_substring =
                longest_common_substring_len(query_for_match, title_for_match);
            let substring_ratio = common_substring as f32 / query_len as f32;
            let distinctive =
                common_substring >= 4 || (common_substring >= 3 && substring_ratio <= 0.6);
            if common >= 3 && overlap >= 0.6 && distinctive {
                return ((0.82 + 0.18 * overlap).max(title_score).min(0.9), "substring", true);
            }
        }
    }
    (title_score, "fuzzy", false)
}

fn score_candidate(query_title: &str, candidate: &mut MetadataCandidate) {
    let query = normalize_title(query_title);
    if query.is_empty() {
        candidate.score = 0.0;
        return;
    }
    // 文件名里带编号（nhentai-617865 这种）时，渠道是按 ID 精确取的，
    // 属于"确定无疑"，不参与打分。
    if candidate.id_hit {
        candidate.match_kind = "id".to_string();
        candidate.score = 1.0;
        return;
    }
    if candidate.title.trim().is_empty() {
        candidate.score = 0.0;
        return;
    }

    let query_compact = compact(&query);
    // 主标题和原文名都要参与匹配：e-hentai / Kobo 这类源的主标题是罗马字或英译，
    // 真正含中文名的往往在 title_original（「メイド教育。－没落貴族　瑠璃川椿－」）。
    let mut best: Option<(f32, &'static str, bool)> = None;
    for raw in std::iter::once(candidate.title.as_str())
        .chain(candidate.title_original.as_deref())
    {
        let outcome = match_title(&query, &query_compact, raw);
        if best.map(|(score, _, _)| outcome.0 > score).unwrap_or(true) {
            best = Some(outcome);
        }
    }
    let (mut score, mut kind, alias) = best.unwrap_or((0.0, "fuzzy", false));

    // 渠道自己报的"alias 命中"（例如 Bangumi 别名列表里对上了）仍然算高置信。
    if candidate.matched_alias && kind != "exact" {
        score = score.max(0.98);
        kind = "alias";
    } else if alias {
        candidate.matched_alias = true;
    }

    candidate.match_kind = kind.to_string();
    candidate.score = score.min(1.0);
}

'''
s = s[:start] + new_block + s[end:]
p.write_text(s, encoding="utf-8")
print(f"score_candidate 重构完成: {len(old_block)} -> {len(new_block)}")
