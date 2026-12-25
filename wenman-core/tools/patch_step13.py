"""把维基数据接进 lookup：并行查别名/编号，低置信时才用它们再搜一轮。"""
import pathlib

p = pathlib.Path(r"E:\file\wenman-src\wenman-core\src\metadata.rs")
s = p.read_text(encoding="utf-8")

old = """    let mut result = dedupe_candidates(run_providers_parallel(&agent, query, &nsfw_focus));
    if best_score(&result) < 0.85 {
        result.extend(run_providers_parallel(&agent, query, &rest));
        result = dedupe_candidates(result);
    }"""
new = """    // 维基数据（别名 + 外部编号）与第一批**并行**查：它自己只要 5~6 秒，
    // 藏在其它源后面几乎不增加总耗时；只有低置信时才真的用它。
    // 本子不查（同人志在维基上没有条目，白等）。
    let (mut result, wiki) = std::thread::scope(|scope| {
        let wiki_handle = scope.spawn(|| {
            if query.nsfw_hint {
                None
            } else {
                crate::wiki::lookup(query)
            }
        });
        let first = dedupe_candidates(run_providers_parallel(&agent, query, &nsfw_focus));
        let wiki = wiki_handle.join().unwrap_or(None);
        (first, wiki)
    });

    if best_score(&result) < 0.85 {
        // 用维基数据给的其他名字再搜一轮，还有编号就直接精确取。
        if let Some(aliases) = wiki.as_ref() {
            let cheap: Vec<ProviderSpec> = rest
                .iter()
                .copied()
                .filter(|spec| is_alias_friendly_source(spec.name))
                .collect();
            for alias in aliases.names.iter().take(2) {
                let mut alias_query = query.clone();
                alias_query.title = alias.clone();
                result.extend(run_providers_parallel(&agent, &alias_query, &cheap));
            }
            if let Some(id) = aliases.id_for("bangumi") {
                if let Ok(mut candidate) = fetch_bangumi_subject_detail(query, id) {
                    // 编号命中和"文件名里带编号"同性质：确定无疑。
                    candidate.id_hit = true;
                    result.push(candidate);
                }
            }
            result = dedupe_candidates(result);
        }
        result.extend(run_providers_parallel(&agent, query, &rest));
        result = dedupe_candidates(result);
    }"""
assert old in s
s = s.replace(old, new, 1)

old = """/// 本子（R18 同人志）的第一批源：e-hentai 与 nhentai。"""
new = """/// 用别名再搜一轮时只找这些源：它们认"名字"（中文/日文/罗马字）而且相对快，
/// 不会因为多查两个名字把整个导入链路拖长。
fn is_alias_friendly_source(name: &str) -> bool {
    matches!(name, "bangumi" | "mangadex" | "anilist" | "jikan")
}

/// 本子（R18 同人志）的第一批源：e-hentai 与 nhentai。"""
assert old in s
s = s.replace(old, new, 1)
p.write_text(s, encoding="utf-8")
print("lookup 已接入维基数据")
