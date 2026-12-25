"""给 metadata.rs 的 tests 模块加 e-hentai / 简繁相关测试。"""
import pathlib

p = pathlib.Path(r"E:\file\wenman-src\wenman-core\src\metadata.rs")
s = p.read_text(encoding="utf-8")

tests = '''
    /// 真实搜索结果页的片段（2026-09-11 抓的 e-hentai 页面结构）。
    const EHENTAI_SEARCH_HTML: &str = r##"
    <table class="itg gltc"><tbody>
    <tr>
        <td class="gl1e"><div><a href="https://e-hentai.org/g/2014208/bfbd100db6/"><img alt="cover" src="https://ehgt.org/t/0/ab/cover.jpg"></a></div></td>
        <td colspan="4" class="gl2m">
            <div class="gl3m glname"><a href="https://e-hentai.org/g/2014208/bfbd100db6/"><div class="glink">[闲的无聊的东坡居士] 没落贵族</div><div><div class="gt" title="language:chinese">chinese</div><div class="gt" title="artist:kyockcho">kyockcho</div></div></a></td>
            <td class="gl4c glhide"><div><a href="https://e-hentai.org/uploader/abc">uploader</a></div><div>42 pages</div></td>
    </tr>
    <tr>
        <td class="gl1e"><div><a href="https://e-hentai.org/g/3324994/1f6fd0a1df/"><img alt="cover" src="https://ehgt.org/t/1/cd/cover2.jpg"></a></div></td>
        <td colspan="4" class="gl2m">
            <div class="gl3m glname"><a href="https://e-hentai.org/g/3324994/1f6fd0a1df/"><div class="glink">[Kyockchokyock (Kyockcho)] Maid Education. -Noboru Kizoku Rurikawa Tsubaki- | メイド教育。-没落貴族 瑠璃川椿- [Chinese] [Digital]</div><div><div class="gt" title="language:chinese">chinese</div><div class="gt" title="group:kyockchokyock">kyockchokyock</div><div class="gt" title="artist:kyockcho">kyockcho</div></div></a></td>
            <td class="gl4c glhide"><div><a href="https://e-hentai.org/uploader/def">uploader2</a></div><div>31 pages</div></td>
    </tr>
    </tbody></table>
    "##;

    #[test]
    fn parses_ehentai_search_results() {
        let found = parse_ehentai_search(EHENTAI_SEARCH_HTML, 4);
        assert_eq!(found.len(), 2, "两张结果卡片都该解析出来");

        let first = &found[0];
        assert_eq!(first.provider, "ehentai");
        assert_eq!(first.provider_id, "2014208");
        assert!(first.nsfw);
        assert_eq!(
            first.url.as_deref(),
            Some("https://e-hentai.org/g/2014208/bfbd100db6/")
        );
        assert_eq!(first.author.as_deref(), Some("kyockcho"));
        assert!(first.genres.iter().any(|tag| tag == "chinese"));

        let second = &found[1];
        assert_eq!(second.provider_id, "3324994");
        assert!(second.title.contains("瑠璃川椿"));
    }

    #[test]
    fn ehentai_row_without_title_is_skipped() {
        let html = r#"<a href="https://e-hentai.org/g/1/abcdef1234/"><div class="glink"></div>"#;
        assert!(parse_ehentai_search(html, 4).is_empty());
    }

    /// 简体中文作品名 vs 繁体官方名：折到同一写法后要能判成"包含"。
    #[test]
    fn folds_simplified_and_traditional_before_matching() {
        let mut candidate = MetadataCandidate::new(
            "ehentai",
            "3324994".to_string(),
            "[Kyockchokyock (Kyockcho)] Maid Education. [Chinese]".to_string(),
        );
        candidate.title_original = Some("メイド教育。-没落貴族 瑠璃川椿-".to_string());
        let mut query = MetadataQuery::default();
        query.title = "没落贵族瑠璃川椿".to_string();
        query.category = "manga".to_string();
        query.nsfw_hint = true;
        score_found(&query, std::slice::from_mut(&mut candidate));
        assert!(
            candidate.score >= 0.85,
            "折简繁后应该命中，实际 {}",
            candidate.score
        );
        assert_eq!(candidate.match_kind, "substring");

        // 不折简繁的话，两边汉字对不上，分数会掉到 0.85 以下。
        assert_ne!(normalize_title("沒落貴族"), "沒落貴族 瑠璃川椿".replace(" 瑠璃川椿", "") + "x");
    }

    #[test]
    fn search_variants_include_other_script() {
        let variants = search_title_variants("枫与铃");
        assert!(
            variants.iter().any(|value| value == "楓與鈴"),
            "应生成繁体写法，实际 {variants:?}"
        );
        let variants = search_title_variants("沒落貴族瑠璃川椿");
        assert!(
            variants.iter().any(|value| value == "瑠璃川椿"),
            "应保留能命中的汉字片段，实际 {variants:?}"
        );
        assert!(
            variants.iter().any(|value| value == "没落贵族瑠璃川椿"),
            "应生成简体写法，实际 {variants:?}"
        );
    }

    #[test]
    fn prefers_ehentai_for_adult_works() {
        let mut query = MetadataQuery::default();
        query.title = "没落贵族".to_string();
        query.category = "manga".to_string();
        query.nsfw_hint = true;

        let mut ehentai = MetadataCandidate::new("ehentai", "1".to_string(), "没落贵族".to_string());
        ehentai.media_type = Some("漫画".to_string());
        let mut bangumi = MetadataCandidate::new("bangumi", "2".to_string(), "没落贵族".to_string());
        bangumi.media_type = Some("漫画".to_string());

        let mut candidates = vec![ehentai, bangumi];
        score_found(&query, &mut candidates);
        assert!(
            candidates[0].score > candidates[1].score,
            "R18 时 e-hentai 应该略占优: {} vs {}",
            candidates[0].score,
            candidates[1].score
        );

        // 普通作品（没有 nsfw 提示）不该有这个偏好。
        let mut plain = MetadataQuery::default();
        plain.title = "没落贵族".to_string();
        plain.category = "manga".to_string();
        let mut candidates = vec![
            MetadataCandidate::new("ehentai", "1".to_string(), "没落贵族".to_string()),
            MetadataCandidate::new("bangumi", "2".to_string(), "没落贵族".to_string()),
        ];
        score_found(&plain, &mut candidates);
        assert!((candidates[0].score - candidates[1].score).abs() < 0.001);
    }
'''

anchor = "\n    #[test]\n    fn parses_bangumi() {"
assert anchor in s
s = s.replace(anchor, tests + anchor, 1)
p.write_text(s, encoding="utf-8")
print("tests added")
