"""修 e-hentai：检索词自己选（全名→独特片段→画师），并给源加变体预算，避免重复跑。"""
import pathlib

p = pathlib.Path(r"E:\file\wenman-src\wenman-core\src\metadata.rs")
s = p.read_text(encoding="utf-8")

# ---------------------------------------------------------- 1) ProviderSpec 增加变体预算
old = '''    /// 同人志渠道：只在作品已知是 R18 时才查（见 MetadataQuery::nsfw_hint）。
    nsfw_only: bool,
}'''
new = '''    /// 同人志渠道：只在作品已知是 R18 时才查（见 MetadataQuery::nsfw_hint）。
    nsfw_only: bool,
    /// 允许 `run_provider` 用标题片段再搜几轮。
    /// 大多是 3 轮；e-hentai 自己就会按"全名 → 独特片段 → 画师"选词，
    /// 再叠一层重试只会把整轮查询拖到几分钟（实测 178 秒）。
    variant_budget: usize,
}'''
assert old in s
s = s.replace(old, new, 1)

# 注册表：逐个补字段（ehentai 用 0）
import re
def add_budget(match):
    name = match.group(1)
    body = match.group(0)
    budget = 0 if name == "ehentai" else 3
    return body.replace("\n        nsfw_only: ", f"\n        variant_budget: {budget},\n        nsfw_only: ", 1)

pattern = re.compile(r'ProviderSpec \{\n        name: "([a-z_]+)",\n(?:.*?\n)*?        nsfw_only: (?:true|false),\n    \},')
s, count = pattern.subn(lambda m: m.group(0).replace(
    "\n        nsfw_only: ", f"\n        variant_budget: {0 if m.group(1) == 'ehentai' else 3},\n        nsfw_only: ", 1), s)
print("注册表补字段:", count, "个 provider")

# ---------------------------------------------------------- 2) run_provider 用预算
old = '''    if !failed && best_score(&found) < 0.85 {
        for variant in search_title_variants(&query.title) {'''
new = '''    if !failed && variant_budget > 0 && best_score(&found) < 0.85 {
        for variant in search_title_variants(&query.title)
            .into_iter()
            .take(variant_budget)
        {'''
assert old in s
s = s.replace(old, new, 1)

old = '''fn run_provider(
    agent: &ureq::Agent,
    query: &MetadataQuery,
    name: &str,
    provider: ProviderFn,
) -> Vec<MetadataCandidate> {'''
new = '''fn run_provider(
    agent: &ureq::Agent,
    query: &MetadataQuery,
    name: &str,
    provider: ProviderFn,
    variant_budget: usize,
) -> Vec<MetadataCandidate> {'''
assert old in s
s = s.replace(old, new, 1)

old = '''                scope.spawn(move || run_provider(agent, query, spec.name, spec.run))'''
new = '''                scope.spawn(move || {
                    run_provider(agent, query, spec.name, spec.run, spec.variant_budget)
                })'''
assert old in s
s = s.replace(old, new, 1)

p.write_text(s, encoding="utf-8")
print("变体预算就位")
