"""按用户纠正重做：
- 撤掉"e-hentai 压过其它源"的三处偏好（打分加分 / 排序权重 / best_match 优先）；
- 改成"本子优先跑 e-hentai + nhentai"：先跑这两家，高置信就早收工，否则再跑其余源。
"""
import pathlib

p = pathlib.Path(r"E:\file\wenman-src\wenman-core\src\metadata.rs")
s = p.read_text(encoding="utf-8")

# ---------------------------------------------------------------- 1) 撤掉打分加分
start = s.index("/// 本子（R18 同人志）优先采信 e-hentai。")
end = s.index("fn apply_category_bonus(query: &MetadataQuery, candidate: &mut MetadataCandidate) {")
s = s[:start] + s[end:]
s = s.replace("""        apply_category_bonus(query, candidate);
        apply_provider_preference(query, candidate);""",
"""        apply_category_bonus(query, candidate);""", 1)

# ---------------------------------------------------------------- 2) 撤掉排序权重
old = """/// 排序：分数优先，同分时本子相关的源（e-hentai）排前面，再看信息丰满度。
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
    });"""
new = """/// 排序：分数优先，同分看信息丰满度。
/// 不针对任何源做特殊加权——e-hentai 和 nhentai 谁的数据更全就用谁。
fn dedupe_and_sort(mut candidates: Vec<MetadataCandidate>) -> Vec<MetadataCandidate> {
    candidates.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| candidate_richness(b).cmp(&candidate_richness(a)))
    });"""
assert old in s
s = s.replace(old, new, 1)

s = s.replace("""fn dedupe_candidates(
    candidates: Vec<MetadataCandidate>,
    prefer_ehentai: bool,
) -> Vec<MetadataCandidate> {
    let mut result = dedupe_and_sort(candidates, prefer_ehentai);""",
"""fn dedupe_candidates(candidates: Vec<MetadataCandidate>) -> Vec<MetadataCandidate> {
    let mut result = dedupe_and_sort(candidates);""", 1)

# ---------------------------------------------------------------- 3) 撤掉 best_match 里的偏好
old = """    // 在这个"同一个作品"的分组里，过滤类别不符的，然后挑最合适的。
    //
    // 挑选顺序：**本子优先 e-hentai**（用户定的规矩）→ 分数 → 信息丰满度。
    // 为什么不能只看丰满度：e-hentai 的条目往往少 description，
    // 而 nhentai 字段更全，纯比丰满度会把它挤掉（实测就是这样）。
    let prefer_ehentai =
        group.iter().any(|candidate| candidate.provider == "ehentai" && candidate.nsfw);"""
new = """    // 在这个"同一个作品"的分组里，过滤类别不符的，然后挑信息最全的。"""
assert old in s
s = s.replace(old, new, 1)

old = """        let better = best
            .map(|current| {
                let rank = |c: &MetadataCandidate| {
                    if prefer_ehentai && c.provider == "ehentai" && c.nsfw {
                        1
                    } else {
                        0
                    }
                };
                (rank(candidate), candidate.score, candidate_richness(candidate))
                    > (rank(current), current.score, candidate_richness(current))
            })
            .unwrap_or(true);
        if better {
            best = Some(candidate);
        }"""
new = """        if best
            .map(|current| candidate_richness(candidate) > candidate_richness(current))
            .unwrap_or(true)
        {
            best = Some(candidate);
        }"""
assert old in s
s = s.replace(old, new, 1)

# ---------------------------------------------------------------- 4) 本子先跑这两家
old = """    let prefer_ehentai = query.nsfw_hint && query.category == "manga";
    let candidates = run_providers_parallel(&agent, query, &primary);
    let mut result = dedupe_candidates(candidates, prefer_ehentai);"""
new = """    // 本子：**先跑 e-hentai + nhentai** 这两家。
    // 用户定的规矩：本子的数据这两家最全、找得到的概率最大，
    // 所以让它们先跑；已经有高置信结果就早收工，不再白等其它源。
    let nsfw_focus: Vec<ProviderSpec> = primary
        .iter()
        .copied()
        .filter(|spec| is_nsfw_focus_source(spec.name))
        .collect();
    let rest: Vec<ProviderSpec> = primary
        .iter()
        .copied()
        .filter(|spec| !is_nsfw_focus_source(spec.name))
        .collect();

    let mut result = dedupe_candidates(run_providers_parallel(&agent, query, &nsfw_focus));
    if best_score(&result) < 0.85 {
        result.extend(run_providers_parallel(&agent, query, &rest));
        result = dedupe_candidates(result);
    }"""
assert old in s
s = s.replace(old, new, 1)

old = """        result.extend(extra);
        result = dedupe_candidates(result, prefer_ehentai);"""
new = """        result.extend(extra);
        result = dedupe_candidates(result);"""
assert old in s
s = s.replace(old, new, 1)

# 辅助函数 + 注释
old = """fn provider_specs("""
new = """/// 本子（R18 同人志）的第一批源：e-hentai 与 nhentai。
/// 两家的同人志数据最全（画师/circle/语言/页数/汉化组），
/// 所以对 R18 作品先跑它们；命中就早收工，没命中才回头跑通用源。
fn is_nsfw_focus_source(name: &str) -> bool {
    matches!(name, "ehentai" | "nhentai")
}

fn provider_specs("""
assert old in s
s = s.replace(old, new, 1)

p.write_text(s, encoding="utf-8")
print("已改为：本子先跑 e-hentai + nhentai")
