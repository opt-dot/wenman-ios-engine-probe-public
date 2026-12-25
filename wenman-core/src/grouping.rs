//! **输入分组**：把"扫描到的文件列表"整理成"这是一部作品的第几卷第几话"。
//!
//! 这块逻辑以前散在 `src-tauri/src/upload.rs` 里（11 个函数、没有任何测试），
//! 是导入环节最容易出错的地方 —— 实测踩过的坑：`R18-` 前缀被当成标题的一部分、
//! `Zero no Tsukaima` 里的 "ero" 被当成 R18、整卷 CBZ 里的卷号被当成话号……
//!
//! 现在集中到这里，纯函数、可单测。规则（保持原有行为）：
//! 1. 小说走单独分支，不做卷话推断；
//! 2. 漫画按 (作品名, 卷号) 分组；
//! 3. 组内：带「第N话」的按话号排；带「第N卷」的按整卷导入；
//!    既没卷也没话标记的，如果同组里已经有话、或者这种文件不止一个，就按顺序补话号；
//! 4. 作品名优先取"系列文件夹名"，否则从文件名里剥掉卷号。

use regex::Regex;

/// 扫描阶段认出来的一个文件（只保留分组需要的字段）。
#[derive(Debug, Clone)]
pub struct SourceFile {
    pub path: String,
    pub name: String,
    /// manga / novel
    pub category: String,
    pub format: String,
}

/// 分组结果：可以直接拿去 import 的一条请求。
#[derive(Debug, Clone, PartialEq)]
pub struct ImportPlan {
    pub path: String,
    pub name: String,
    pub category: String,
    pub format: String,
    pub work_title: String,
    pub volume_no: i64,
    pub chapter_no: Option<f64>,
    pub chapter_title: Option<String>,
}

fn raw_stem_for(file: &SourceFile) -> String {
    if file.format == "image_folder" {
        file.name.clone()
    } else {
        std::path::Path::new(&file.path)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or(file.name.as_str())
            .to_string()
    }
}

/// 一个"编号容器"目录（`第1卷` / `第2话` / `vol.3`）里的编号，以及它是卷还是话。
///
/// 这是**目录层级规范**（见 `docs/命名规范.md` 第零节）的解析结果。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ContainerKind {
    Volume(i64),
    Chapter(f64),
}

/// 判断一个目录名是不是**纯编号容器**，是的话返回它表示的卷/话编号。
///
/// 只认"整个目录名就是一个编号标记"的情况（`第9话` / `第37卷` / `vol.3` / `Ch.12`），
/// `第9话 番外篇`、`魔法少女第3话` 这种**不**算 —— 它们是真正的名字。
///
/// 与 [`is_numbered_container_folder`] 的区别：那个只回答"是不是容器"（用于跳过），
/// 这个把编号也解出来（用于**确定层级**）。
pub fn container_kind(name: &str) -> Option<ContainerKind> {
    if !is_numbered_container_folder(name) {
        return None;
    }
    // 先看有没有**显式**的卷/话标记，按标记定性
    if let Some(volume) = crate::volume_map::detect_volume_number(name) {
        return Some(ContainerKind::Volume(volume));
    }
    if let Some(chapter) = crate::volume_map::detect_chapter_number(name) {
        return Some(ContainerKind::Chapter(chapter));
    }
    // 光秃秃的纯数字目录（`01` / `3`）——按**卷**处理。
    //
    // 为什么：这类目录几乎都出现在「第1卷/第2卷」这种整卷结构里，
    // 而"话"通常会写 `第1话` 或落在文件名上。宁可当卷，不要凭空造出话号。
    let trimmed = name.trim();
    if trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        return trimmed.parse::<i64>().ok().map(ContainerKind::Volume);
    }
    None
}

/// 从叶子往上走的**目录层级结构**（供 `plan()` 决定卷/话怎么落）。
///
/// 规范见 `docs/命名规范.md` 第零节：层级由目录里**实际有什么**决定，
/// 不按数量凑、不造不存在的层级。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FolderStructure {
    /// 最靠近叶子的「卷」容器编号（`第2卷` → 2）
    pub volume: Option<i64>,
    /// 最靠近叶子的「话」容器编号（`第3话` → 3）
    pub chapter: Option<f64>,
    /// 卷在话的**上一层**（真正的三层：作品/卷/话）
    pub chapter_is_nested_in_volume: bool,
}

impl FolderStructure {
    /// 有没有「卷」这一级
    pub fn has_volume(&self) -> bool {
        self.volume.is_some()
    }

    /// 是不是**真三层**（卷里有话）
    pub fn is_three_level(&self) -> bool {
        self.volume.is_some() && self.chapter.is_some() && self.chapter_is_nested_in_volume
    }
}

/// 扫描一个文件路径的**祖先目录**，得出它的层级结构。
///
/// ⚠️ **从路径本身开始走**，不是从 `parent()` 开始 —— 因为 `image_folder` 这类
/// 输入的"文件"本身就是个目录（`…\第1卷\第2话`），
/// 从 `parent()` 起步会**跳过 `第2话` 这一层**，三层就退化成两层。
/// （2026-10-16 实测踩到：场景 A 的 2 卷 3 话被压成 2 卷 0 话。）
///
pub fn folder_structure(path: &str) -> FolderStructure {
    let mut structure = FolderStructure::default();
    let mut current = Some(std::path::Path::new(path));
    // 最多上溯 8 层（`作品\卷\话` 只用得到 3 层）
    for _ in 0..8 {
        let Some(dir) = current else { break };
        let Some(name) = dir.file_name().and_then(|value| value.to_str()) else {
            current = dir.parent();
            continue;
        };

        if let Some(kind) = container_kind(name) {
            match kind {
                ContainerKind::Chapter(no) => {
                    // 已经找到过更内层的卷？那是「话\卷」的怪序，忽略
                    if structure.chapter.is_none() && structure.volume.is_none() {
                        structure.chapter = Some(no);
                    }
                }
                ContainerKind::Volume(no) => {
                    if structure.volume.is_none() {
                        structure.volume = Some(no);
                        // 卷是在话**上面**找到的 → 真三层
                        structure.chapter_is_nested_in_volume = structure.chapter.is_some();
                    }
                }
            }
        }

        current = dir.parent();
    }
    structure
}

/// 从文件名里取"这一部分是第几"。
///
/// 规范 0.4：**尊重已写的数字，不重新编号**（`…たら2` 就是第 2 话）。
///
/// 取号顺序（和 `sort_number` 一致，但**排除**末尾纯数字的歧义情况）：
/// 1. 显式标记（`第9话` → 9）
/// 2. 剥掉所有括号块之后，剩下的部分里**最后一个**数字
fn number_from_name(stem: &str) -> Option<f64> {
    if let Some(value) = crate::volume_map::detect_chapter_number(stem) {
        return Some(value);
    }
    let mut cleaned = stem.to_string();
    for (open, close) in [('[', ']'), ('【', '】'), ('(', ')'), ('（', '）')] {
        cleaned = crate::metadata::pipeline::strip_brackets(&cleaned, open, close);
    }
    cleaned
        .split(|ch: char| !ch.is_ascii_digit())
        .filter(|token| !token.is_empty())
        .last()
        .and_then(|token| token.parse::<f64>().ok())
}

/// `第9话` / `第37卷` / `Vol.3` / `Ch.12` 这类**纯编号目录**不是作品名，是容器。
///
/// # 为什么需要（实测 bug，2026-10-15）
///
/// 用户问"《女仆教育》更新了新章节，能正确识别吗"，实测发现：
///
/// ```text
/// 已有：…\メイド教育。\メイド教育。 1.cbz … 8.cbz
/// 新增：…\メイド教育。\第9话\メイド教育。 9.cbz        ← 新章节放在子目录里
/// ```
///
/// `work_title_for` 看到文件名 `メイド教育。 9` 剥掉序号后是 `メイド教育。`（有意义），
/// 于是直接拿它当作品名，**没有机会去看父目录**；而另外 8 话在
/// `…\メイド教育。\` 下，作品名也是 `メイド教育。`。
/// 结果新章节单独成一部作品（`第9话` → 1 卷），同一系列被拆开。
///
/// 根因：`第9话` 不在 `is_generic_series_folder` 的白名单里。
/// 但那是个**词表**（`download` / `下载` / `分享` …），补不完 ——
/// `第9话`、`第37卷`、`01`、`第3部` 这种**模式**才是更该拦的形态。
///
/// # 判据（宁可漏判，不要误判）
///
/// 只认"整个目录名就是一个编号标记"的情况 —— 整串剥掉标记后必须是空的。
/// 这样 `第9话` 命中，而 `第9话 番外篇`、`魔法少女第3话` 都**不会**被误判
/// （它们剥完还剩东西，确实是名字）。
fn is_numbered_container_folder(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }

    // ① 显式标记：剥掉之后必须整串为空
    let stripped = crate::volume_map::strip_chapter_marker(trimmed);
    let stripped = crate::volume_map::strip_volume_marker(stripped.trim());
    if stripped.trim().is_empty() && stripped != trimmed {
        return true;
    }
    // 没有对应的剥除函数时手工兜底：`第N话` / `第N卷` 这类
    if let Ok(regex) = Regex::new(
        r"(?i)^\s*(?:第\s*\d+(?:\.\d+)?\s*[话話章回卷巻册部]|(?:vol|ch|ep|c|v)\.?\s*\d+)\s*$",
    ) {
        if regex.is_match(trimmed) {
            return true;
        }
    }
    // ② 整串就是数字（`01` / `2`）—— 纯序号目录
    if trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        return true;
    }
    false
}

fn parent_folder_name(path: &str) -> Option<String> {
    std::path::Path::new(path)
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        .map(str::to_string)
}

/// 从**文件名**里提取"这是第几话/第几卷"。
///
/// 两处用它：
/// * **排序**（`plan()`）—— 决定同一系列里哪个文件是第 1 卷；
/// * **导入的身份判定**（`store::import_cbz_unit`）—— 决定一个文件算「卷」还是「话」。
///   这一处是 2026-10-16 补的：当时它只看压缩包**内部**的页名/元数据，
///   不看文件名，于是 `メイド教育。9 … .zip` 判不出章号、落到 `unit_type='volume'`，
///   和同系列其他 8 个 `'chapter'` 文件**形成了两个等级**。
///
/// # 为什么不直接用 `volume_map::detect_chapter_number`
///
/// 实测（`examples/number_detect_probe.rs`）：
///
/// | 文件名 | `detect_chapter_number` | 本函数 |
/// |---|---|---|
/// | `メイド教育。 9.cbz` | `—`（认不出） | `9` ✅ |
/// | `ハレンチ教育 3 [DL版].cbz` | `—` | `3` ✅ |
/// | `メイド教育。 第9话.cbz` | `9` | `9` ✅ |
///
/// `detect_chapter_number` **只认显式标记**（`第9话` / `ch.9`），因为它要参与
/// 元数据判定，误判代价高。而这里需要更宽松 —— 用户的下载文件名里
/// 章号常常就是一个**光秃秃的数字**。
///
/// # ⚠️ 已知取舍
///
/// `一人之下 001 姐姐1.cbz` 这种"序号后面还有正文"的名字，会在 `001 姐姐1` 里
/// 取到最后一个数字 1（而不是 001），因为标题里也有数字、无法可靠区分。
/// 但**排序上它仍是单调的**（`001 姐姐1` < `002 姐姐2` < …），不会错乱；
/// 只有跨"标题里带不同数字"的极端情况才可能排错，那种情况自然序也一样错。
///
/// 提取顺序：
/// 1. 显式标记（`第N话` / `第N卷` / `ch.N` / `vol.N`）—— 最可信；
/// 2. 剥掉 `[DL版]` `[中国翻訳]` 这类尾部标注后的**最后一个**数字。
pub fn sort_number(name: &str) -> Option<u64> {
    // ① 显式标记优先：有 `第9话` 就用它，不被标题里其他数字干扰
    if let Some(value) = crate::volume_map::detect_chapter_number(name) {
        return Some(value.max(0.0) as u64);
    }
    if let Some(value) = crate::volume_map::detect_volume_number(name) {
        return Some(value.max(0) as u64);
    }

    // ② 剥掉尾部标注 —— 它们里面可能带数字（`[DL版2]` 之类），会干扰提取
    let stem = std::path::Path::new(name)
        .file_stem()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| name.to_string());
    let mut cleaned = stem;
    for (open, close) in [('[', ']'), ('【', '】'), ('(', ')'), ('（', '）')] {
        cleaned = crate::metadata::pipeline::strip_brackets(&cleaned, open, close);
    }

    // ③ 取**最后一个**数字：序号通常写在名字末尾
    //    （`メイド教育。 9` / `ハレンチ教育 3` / `…みたら2`）。
    cleaned
        .split(|ch: char| !ch.is_ascii_digit())
        .filter(|token| !token.is_empty())
        .last()
        .and_then(|token| token.parse::<u64>().ok())
}

/// 文件夹名去掉"(单章节)""合集"这类后缀和结尾括注。
pub fn clean_series_folder(name: &str) -> String {
    let mut text = name.trim().to_string();
    for suffix in [
        "(单章节)",
        "（单章节）",
        "(单话)",
        "（单话）",
        "单章节",
        "单话",
        "合集",
        "全本",
    ] {
        text = text.replace(suffix, "");
    }
    if let Ok(regex) = Regex::new(r"[\(（][^)）]*[\)）]\s*$") {
        text = regex.replace(&text, "").to_string();
    }
    text.trim()
        .trim_matches(|ch: char| {
            ch.is_whitespace()
                || matches!(ch, '-' | '_' | '—' | '–' | '~' | '・' | ':' | '：')
        })
        .trim()
        .to_string()
}

/// "下载""漫画""comics"这类目录名不能当作品名。
pub fn is_generic_series_folder(name: &str) -> bool {
    let trimmed = name.trim();
    // 点开头的目录一律当容器（实测作品名被污染成 `.tmp-import-test`，联网检索全部落空）。
    if trimmed.starts_with('.') {
        return true;
    }
    let lower = trimmed.to_lowercase();
    // 下载/临时/测试类目录名也是容器，不是系列名。
    //
    // ⚠️ 这张表是**结构性**的兜底：真实素材里"不是作品名"的目录形态远多于这里列的，
    // 单一白名单永远补不完（实测被当成作品名的还有「来自：分享」「分享」「其它」…）。
    // 所以真正的兜底在 [`nearest_meaningful_ancestor`] —— 这里漏掉的词，
    // 由"往上找一层有意义的目录名"接住；这张表负责把最常见的那批拦在最前面。
    const CONTAINER_WORDS: &[&str] = &[
        "download",
        "downloads",
        "temp",
        "tmp",
        "new folder",
        "新建文件夹",
        "下载",
        "临时",
        "待整理",
        "未整理",
        "测试",
        "test",
        "tests",
        // —— 以下是真实素材里被误当成作品名的目录形态 ——
        // 「来自：分享」「来自分享」「来自网络」这类：不是作品名，是"东西从哪来"的标记。
        // 实测：作品被定名成「来自：分享」，联网检索最高分只有 0.62（阈值 0.9），
        // 重试 5 次后永久失败 —— 整部漫画的元数据全丢。
        "分享",
        "来自",
        "来自分享",
        "来自：分享",
        "分享文件",
        "接收的文件",
        "其他",
        "其它",
        "其他番外",
        "其它番外",
        "未分类",
        "未命名",
        "新建",
        "整理",
        "汇总",
        "杂项",
        // 单话/番外/多卷 这类"形态说明"，不是作品名本身
        "番外",
        "番外篇",
        "单行本",
        "多卷",
        "全集",
    ];
    if CONTAINER_WORDS.contains(&lower.as_str()) {
        return true;
    }
    matches!(
        lower.as_str(),
        "漫画"
            | "漫画书"
            | "漫画下载"
            | "漫画合集"
            | "下载"
            | "合集"
            | "comic"
            | "comics"
            | "manga"
            | "books"
            | "图书"
            | "电子书"
    )
}

/// 文件名剥离后只剩数字（`1.pdf` / `第1卷.cbz` / `003.cbz`）—— 这东西当作品名毫无意义。
///
/// 真实素材里"1.pdf … 17.pdf"这种按序号命名的整卷非常常见，
/// 它们本身不含系列名，作品名必须从目录名上取。
pub fn is_meaningless_title(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.is_empty()
        || trimmed.chars().all(|ch| ch.is_ascii_digit())
        || is_generic_series_folder(trimmed)
        // "长得像压缩包名"的目录（解压残留 / 同步代理外壳）也不是作品名，
        // 见 [`is_archive_like_folder`]。
        || is_archive_like_folder(trimmed)
}

/// 从文件所在目录**逐级向上**找第一个能当系列名的目录名，找不到返回 `None`。
///
/// 存在的理由：`parent_series_title` 只看**直接父目录**，而那层经常是
/// "来自：分享""其它""合集"这种**容器**而不是作品。一旦它认下来，作品名就永久错了，
/// 而且错的名字会被拿去联网检索，导致元数据整条丢失。
///
/// 实测事故（2026-10-14）：
/// ```text
/// E:\华为家庭存储\漫画\亚人\来自：分享\1.pdf
///     ↑ 要的（系列名）      ↑ 被认成作品名（"来自：分享"）
/// ```
/// 联网检索 12 条候选最高分 0.62（采纳阈值 0.9）→ 重试 5 次永久失败。
///
/// 规则：
/// - 纯数字、容器名、以 `.` 开头的目录一律**跳过**；
/// - 往上走到第一个"看起来像作品名"的目录就停（不再继续上溯，避免吃到 `漫画` 这类更外层的容器）；
/// - 盘符根（`D:`、`/`）会被上面的规则自然跳过，无需特判。
pub fn nearest_meaningful_ancestor(path: &str) -> Option<String> {
    let mut current = std::path::Path::new(path).parent();
    // 最多上溯 12 层，防止畸形路径导致的长循环。
    for _ in 0..12 {
        let dir = current?;
        let name = dir.file_name().and_then(|value| value.to_str());
        if let Some(name) = name {
            // 盘符（`D:`）不是作品名。Windows 原生路径下 `file_name()` 不会给出它，
            // 但路径是字符串、可能来自任意平台，这里显式挡一道，保证跨平台一致。
            let is_drive_letter = name.len() == 2
                && name.ends_with(':')
                && name.chars().next().is_some_and(|ch| ch.is_ascii_alphabetic());
            if !is_drive_letter {
                // ⚠️ **必须先判"编号容器"**（`第9话` / `第37卷` / `01`）。
                //
                // 实测教训（2026-10-15）：`第9话` 不在 `is_generic_series_folder`
                // 的词表里（那是 `download` / `下载` / `分享` 这类），
                // `clean_series_folder` 也不会改它，于是这个函数把
                // **它自己**当成"有意义的祖先"返回了：
                // ```text
                // path = D:\漫画\メイド教育。\第9话\メイド教育。 9.cbz
                // → nearest_meaningful_ancestor = Some("第9话")   ← 就是它自己！
                // ```
                // 结果 `work_title_for` 虽然正确识别出"父目录是容器"，
                // 却拿回同一个值，等于没跳过 —— 场景 C 照样拆成两部作品。
                if is_numbered_container_folder(name) {
                    current = dir.parent();
                    continue;
                }
                let cleaned = clean_series_folder(name);
                if !is_meaningless_title(&cleaned) {
                    return Some(cleaned);
                }
            }
        }
        current = dir.parent();
    }
    None
}

/// 书名号里的"卷"只认**显式**写法（`第3卷` / `vol.3`），裸露的尾号**不算**。
///
/// ## 为什么必须区分（2026-10-14 实测事故）
///
/// 用户放了三个压缩包在一个文件夹里：
/// ```text
/// E:\…\R18無自覚な幼馴染と興味本位でヤってみたら\
///   ├ …ヤってみたら2 [中国翻訳] [DL版].zip
///   ├ …ヤってみたら3 [中国翻訳] [DL版] [XLM个人汉化].zip
///   └ [よふかしのへや (夜な夜な)] 来做一场「世界终焉的爱」吧 ….zip
/// ```
/// 预期：前两个是同一部作品的第 1、2 话；第三个是另一部作品。
/// 实际：**三个各占一部作品**。
///
/// 根因就在这个函数：`…みたら2` 末尾那个裸露的 `2` 被当成"卷号"，
/// 于是 `parent_series_title` 判定"这是整卷文件，别拿父目录当系列名"→ 放弃父目录
/// → 退回用文件名当作品名。而 `…みたら2` 和 `…みたら3` 文件名不同，自然就分家了。
///
/// 为什么裸露尾号不该算卷号：
/// - `…みたら2` 里的 `2` 是**第几话**（这类同人志就是按话编号的），不是"第2卷"；
/// - 真正的整卷文件会写 `第2卷` / `vol.2`，那种照样认；
/// - 就算真是"散卷文件夹"（`某作品 1.cbz`、`某作品 2.cbz`），
///   走父目录当系列名 + 按自然序补话号也是**更合理**的结果
///   （用户看到的是"一部作品、两话"，而不是"两部八竿子打不着的作品"）。
/// 纯数字的文件名（`1.pdf` / `003.cbz`）—— 这是**卷号**。
///
/// ## 为什么只认"纯数字"，不认"末尾裸数字"（2026-10-14 第三次修正）
///
/// 一开始我按"末尾有数字就算卷号"写，结果误伤了一批**话本**：
/// ```text
/// 一人之下\001 姐姐1.pdf      ← 末尾那个 1 是"第1话"，不是"第1卷"
/// 一人之下\002 姐姐2.pdf
/// ```
/// 这条规则一开，`parent_series_title` 就认为"这是整卷文件，别拿父目录当系列名"，
/// 于是 **作品名退化成文件名**（「001 姐姐1」），同一部作品被拆散。
/// 实测就是这么把 `groups_series_folder_chapter_pdfs_into_one_work` 打挂的。
///
/// 而 `亚人\1.pdf … 17.pdf`（用户满意的那个例子）靠的是**文件名本身就是纯数字**。
/// 两者形态不同、语义也不同，所以要区分：
///
/// | 文件名 | 判定 | 理由 |
/// |---|---|---|
/// | `1.pdf` / `003.cbz` | **卷** | 文件名里除了序号什么都没有，序号只能是卷号 |
/// | `001 姐姐1.pdf` | 话 | 带标题文字，末尾数字是话序号 |
/// | `第1话.cbz` / `ch.5.cbz` | 话 | 有显式话标记（走 `detect_chapter_number`） |
/// | `第2卷.cbz` / `vol.2.cbz` | **卷** | 有显式卷标记（走 `detect_volume_number`） |
///
/// 注：`…みたら2 […].zip` 这种"标题+尾号"现在既不是纯数字、也没有显式卷标记，
/// 所以按**话/整卷的顺序编号**处理 —— 这正是用户最后定稿要的
/// （"就统一第一卷、第二卷、第三卷，这样排就可以了"）。
fn pure_number_stem(stem: &str) -> Option<i64> {
    // 先剥掉尾部的方括号标注：`3 [中国翻訳] [DL版]` 里真正的内容是 `3`。
    let bracket_tail = Regex::new(r"(?:\s*\[[^\]]*\])\s*$").ok()?;
    let mut head = stem.trim().to_string();
    while bracket_tail.is_match(&head) {
        head = bracket_tail.replace(&head, "").to_string();
    }
    let head = head.trim();
    if head.is_empty() || !head.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    head.parse::<i64>().ok()
}

fn item_has_explicit_volume_marker(file: &SourceFile) -> bool {
    // 只查**文件名（去掉扩展名）**和**目录名**，不查整条路径。
    //
    // 为什么不能查整条路径（2026-10-14 实测）：整条路径里带着 `.zip` / `.cbz` 这类扩展名，
    // 而 `VOLUME_PATTERNS` 里的 `\bv[._ -]*(\d{1,4})\b` 会把扩展名当成分隔符 ——
    // `…みたら3 [中国翻訳] [DL版].zip` 里的 `.zip` 让整个文件名匹配上「v + 数字」，
    // 于是**每个带 `.zip` 扩展名的文件都被误判成"有卷号"**，
    // `parent_series_title` 因此永远放弃父目录 → 同一系列被拆成多部作品。
    // 后果实测：三个压缩包被拆成三部作品。
    //
    // 改成"文件名 stem + 各级目录名"后：
    // - `全职猎人\第37卷\001.jpg` → 目录名带「第37卷」，照样认得出来；
    // - `…みたら3 …[DL版].zip` → stem 是 `…みたら3 …[DL版]`，没有显式卷标记（`.zip` 不再干扰）。
    let file_name = std::path::Path::new(&file.path)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or(file.name.as_str())
        .to_string();
    let dir_names: Vec<String> = std::path::Path::new(&file.path)
        .parent()
        .map(|parent| {
            parent
                .iter()
                .map(|part| part.to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default();

    let has_marker = |text: &str| {
        // 先剥掉尾部的裸露数字再查一次：`第1卷 001.cbz` 这类"卷 + 序号"也才认得出来。
        let without_trailing_number = crate::volume_map::series_title(text);
        crate::volume_map::detect_volume_number(text).is_some()
            || crate::volume_map::detect_volume_number(&without_trailing_number).is_some()
    };

    has_marker(&file_name) || dir_names.iter().any(|name| has_marker(name))
        // 纯数字文件名 = 卷号（见 [`pure_number_stem`] 的说明）。
        || pure_number_stem(&file_name).is_some()
}

/// 目录名看起来就是"某个压缩包的名字" —— 这种目录是**解压残留 / 同步代理**，不是作品。
///
/// 实测形态（华为家庭存储同步下来的素材，2026-10-14）：
/// ```text
/// …\R18無自覚な幼馴染と興味本位でヤってみたら\
///   └ [ENJI (源)] …みたら2 [中国翻訳] [DL版].zip\   ← 目录，名字带 .zip
///       └ [ENJI (源)] …みたら2 [中国翻訳] [DL版].zip  ← 真正的压缩包
/// ```
/// 每本书都被多包了一层**与压缩包同名**的目录。这一层不能当系列名，
/// 否则同一系列的两本会因为"文件名不同 → 目录名不同"被拆成两部作品。
pub fn is_archive_like_folder(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    [
        ".zip", ".cbz", ".cbr", ".rar", ".7z", ".tar", ".gz", ".epub",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

/// 判断“文件夹里全是章节文件”的场景：父文件夹名作为系列名，文件本身作为一话。
pub fn parent_series_title(file: &SourceFile) -> Option<String> {
    let parent = parent_folder_name(&file.path)?;
    if is_generic_series_folder(&parent) {
        return None;
    }
    // 父目录只是"某个压缩包的同名外壳"（解压残留 / 同步代理目录）→ 它不承载系列名，
    // 交给 `work_title_for` 的第 ④ 步往上溯到真正的系列目录。
    if is_archive_like_folder(&parent) {
        return None;
    }
    if crate::volume_map::detect_volume_number(&parent).is_some() {
        return None;
    }
    // 文件名是**纯数字**（`1.pdf` / `003.cbz`）说明它是"散卷"：父目录仍然是系列名，
    // 但不能把它当"目录里的话"来补话号 —— 要交给 `volume_no_for` 按卷号处理。
    //
    // 注意这里只认纯数字，不认"末尾任意数字"：`一人之下\001 姐姐1.pdf` 里那个
    // 末尾 `1` 是**话**序号，认了会把父目录判成"不承载系列名"，作品名退化成文件名。
    // 详见 [`pure_number_stem`]。
    if item_has_explicit_volume_marker(file) {
        return None;
    }
    let cleaned = clean_series_folder(&parent);
    if cleaned.is_empty() || cleaned.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let raw = raw_stem_for(file);
    // 文件名**已经把系列名写在里面**、"父目录只是搭个壳"时，父目录不承载系列名。
    //
    // ## 为什么不能简单用 `raw.contains(&cleaned)`（实测两次打挂）
    //
    // 第一版就是 `raw.contains`，判得太宽 —— 文件名里只要出现目录名就放弃父目录。
    // 于是「**带页码**」的素材全军覆没（含纯 ASCII 复现）：
    // ```text
    // Yamada\Yamada_001.cbz  → 「Yamada_001」1 个文件   ❌ 同一部拆成 3 部
    // Yamada\1.cbz           → 「Yamada」3 个文件       ✅ 1 部 3 卷
    // ```
    //
    // 但第二版（"去掉目录名后还剩东西就放弃"）**反向打挂**了区间文件：
    // `谱为君嗥\1-5.pdf` 去掉父目录名后什么都不剩，可 `谱为君嗥\1-5.pdf` 之外
    // 还有 `13.pdf` 这种，于是同一个系列被拆成 5 部。
    //
    // ## 现在的判据：只有"**去掉 (目录名 + 一个序号) 后还剩内容**"才算自命名
    //
    // 也就是"文件名里额外带了**非序号**的信息"。用几个真实样本对齐：
    // | 文件名 | 去掉"目录名+序号"后 | 判定 |
    // |---|---|---|
    // | `Yamada_001.cbz`   | 空 | 父目录管 → 「Yamada」✅ |
    // | `1-5.pdf`          | 空（`1-5` 是无前导目录名的序号区间） | 父目录管 → 「谱为君嗥」✅ |
    // | `一人之下 第1季.cbz` | 剩「第1季」 | 自命名 → 「一人之下 第1季」✅ |
    let suffix_is_serial = |rest: &str| {
        let rest = rest.trim_start_matches(|ch: char| {
            matches!(ch, '_' | '-' | '—' | '–' | '~' | '・' | ' ' | '.')
        });
        if rest.is_empty() {
            return true; // 目录名后面什么都没跟（或只跟了分隔符）→ 父目录管
        }
        // 纯数字 = 卷/话号；`1-5` / `1~5` 这类区间同样是序号
        if rest.chars().all(|ch| ch.is_ascii_digit()) {
            return true;
        }
        let range = Regex::new(r"^\d+\s*[-–—~～]\s*\d+$").ok();
        range.map(|re| re.is_match(rest)).unwrap_or(false)
    };
    let has_extra_info = raw
        .strip_prefix(&cleaned)
        .map(|rest| !suffix_is_serial(rest))
        // 文件名里根本没有目录名（例如 `1-5.pdf`）→ 不构成"自命名"，父目录管
        .unwrap_or(false);
    if has_extra_info {
        return None;
    }
    Some(cleaned)
}

/// 这部作品叫什么。
///
/// 顺序：① 系列文件夹名 → ② 文件名剥标记 → ③ 父目录名 → ④ **逐级向上**找有意义的目录名。
///
/// ③ 以前是终点，于是 `…\亚人\来自：分享\1.pdf` 被定名成「来自：分享」
/// （`1` 是纯数字，② 剥完只剩数字，③ 就照抄了父目录）。
/// 现在 ③ 只在父目录**确实像作品名**时生效，否则交给 ④ 上溯到「亚人」。
///
/// ⚠️ 最后统一过一遍 [`strip_r18_title_prefix`]（命名规范 0.2）：
/// `R18` 是**内容标记**，不是书名的一部分 —— `R18無自覚な幼馴染と…`
/// 的作品名必须是 `無自覚な幼馴染と…`。放在最外层做，是为了不用在
/// 每个 `return` 分支上都抄一遍（原来就是这么漏掉的）。
pub fn work_title_for(file: &SourceFile) -> String {
    let title = work_title_for_inner(file);
    strip_r18_title_prefix(&title)
}

/// 剥掉标题**开头**的 `R18` / `R-18` 标记。
///
/// 命名规范 0.2 原话：
/// > 选中的文件夹的名字，里边如果有 R18，那就自动识别为这是 R18 内容。
/// > 识别后 R18 前缀会从作品名里剥掉，不会变成书名的一部分。
///
/// 判据（都实测过）：
/// - `R18無自覚な幼馴染と…` → 剥（**紧贴**日文，没有分隔符）
/// - `R18-xxx` / `R18 xxx` / `R18_xxx` / `R-18 xxx` → 剥
/// - `R18` 出现在**中间** → 不动（那是标题内容）
/// - 剥完什么都不剩 → 保留原文（宁可带标记，也不要空书名）
fn strip_r18_title_prefix(title: &str) -> String {
    use std::sync::LazyLock;
    // 只认开头；`R-18` 与 `R18` 两种写法都算（规范里写的是 `R18 / R-18`）。
    static R18_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^\s*R-?18[\s\-_・:：.]*").expect("R18 前缀正则写错了")
    });
    let mut current = title.trim().to_string();
    // 循环剥：`R18-R18-xxx` 这种真实出现过（源里会重复标）
    loop {
        let stripped = R18_PREFIX.replace(&current, "").trim().to_string();
        if stripped.is_empty() || stripped == current {
            return if stripped.is_empty() { current } else { stripped };
        }
        current = stripped;
    }
}

fn work_title_for_inner(file: &SourceFile) -> String {
    // ①' **文件所在目录本身就是一个"编号容器"**（`第9话` / `第37卷` / `01`）时，
    //     直接往上找有意义的目录名 —— 不要拿这一层当作品名。
    //
    // ⚠️ 这一检查必须放在 `parent_series_title` **之前**。
    // 实测（2026-10-15）：`parent_series_title` 看到 `第9话` 里有"9"，
    // 把它当成"卷标记"直接返回了 `第9话`，于是新章节单独成一部作品。
    // 第一版把本检查放在它后面 —— 永远轮不到执行，场景 C 照样失败。
    //
    // 实测场景：
    // ```text
    // 已有：…\メイド教育。\メイド教育。 1.cbz … 8.cbz       → 作品名 メイド教育。
    // 新增：…\メイド教育。\第9话\メイド教育。 9.cbz          → 若不跳过 `第9话`，
    //                                                        就会定名成「第9话」
    //                                                        单独一部作品 ✗
    // ```
    if let Some(parent) = parent_folder_name(&file.path) {
        if is_numbered_container_folder(&parent) {
            if let Some(ancestor) = nearest_meaningful_ancestor(&file.path) {
                return ancestor;
            }
        }
    }

    if let Some(parent_series) = parent_series_title(file) {
        /*
         * ⚠️ **父目录名自己带裸露序号**时，它不承载作品名 —— 用剥掉序号的那个名字。
         *
         * 为什么（2026-10-16 用户报障的形态 A）：
         * ```text
         *   人形之國·APOSIMZ-全彩版_01\人形之國·APOSIMZ-全彩版_01.pdf
         *   人形之國·APOSIMZ-全彩版_02\人形之國·APOSIMZ-全彩版_02.pdf
         *   …
         * ```
         * 每个文件在**各自的**子目录里、目录名跟着带序号 → 9 个不同的父目录名
         * → 9 部作品。剥掉 `_01`/`_02` 之后 9 个目录名其实是同一个。
         *
         * ## 为什么不在这里调 `nearest_meaningful_ancestor`
         *
         * 我第一版写的是"先试祖先，救不了再退回剥掉序号的名字"。**那是错的** ——
         * `nearest_meaningful_ancestor` **自己不剥序号**，所以它返回的
         * `"人形之國·APOSIMZ-全彩版_01"` 和传进去的父目录名一模一样，
         * 等于没往里溯、还把结果退回了未剥版本（实测：9 部照旧）。
         *
         * 而且这里**不需要**往上溯：剥掉序号后的父目录名本身就是干净的作品名。
         * 往上溯只会拿到 `E:\漫画` 这种没有意义的层级。
         */
        let stripped_parent = crate::volume_map::strip_bare_trailing_number(&parent_series);
        if stripped_parent != parent_series && !is_meaningless_title(&stripped_parent) {
            return stripped_parent;
        }
        // 剥完什么都没有（父目录名就是个纯序号）→ 这时候才需要往上找有意义的名字
        if stripped_parent != parent_series {
            if let Some(ancestor) = nearest_meaningful_ancestor(&file.path) {
                return ancestor;
            }
        }
        return parent_series;
    }

    /*
     * `parent_series_title` 返回 `None` 但**文件自己带显式卷标记**（`vol.01.cbz`）时，
     * 父目录仍然是作品名 —— 不能掉到下面的"文件名推名"分支去。
     *
     * 为什么（2026-10-16 实测回归）：`D:\漫画\某系列\vol.01.cbz` 里，
     * `parent_series_title` 看到显式卷标记就返回 `None`（它的职责是"文件夹里全是话本"
     * 才给系列名），于是掉到文件名分支；而 `series_title("vol.01")` 剥完什么都不剩，
     * 作品名直接退化成 `"vol.01"` —— 同一部作品的两个卷被拆成两部。
     *
     * 判据：文件带显式卷标记，且父目录是个像样的名字（不是容器、不是通用目录）。
     */
    if item_has_explicit_volume_marker(file) {
        if let Some(parent) = parent_folder_name(&file.path) {
            if !is_numbered_container_folder(&parent)
                && !is_generic_series_folder(&parent)
                && !is_archive_like_folder(&parent)
            {
                let cleaned = clean_series_folder(&parent);
                if !is_meaningless_title(&cleaned) {
                    return cleaned;
                }
            }
        }
    }
    let raw = raw_stem_for(file);
    // 先剥**裸露的尾部序号**（人形之國·APOSIMZ-全彩版_01 → …全彩版）。
    //
    // 为什么（2026-10-16 用户报障）：9 卷被拆成 9 部作品，因为 _01…_09
    // 让每个文件名算出不同的作品名。显式标记（第N卷/ol.N）由
    // series_title 处理，但裸露尾号只有这里能拦。
    //
    // ⚠️ 这**不违反**"裸露尾号不算卷号"那条取舍 —— 那条说的是
    // …みたら2 里的 2 是**话号**不是卷号（事关分组），
    // 而这里剥掉的是**作品名里的序号**（事关命名）。strip_bare_trailing_number
    // 的判据（要求分隔符或前导零）保证了 …みたら2 不会被剥。
    //
    // ⚠️ **先剥括号块再剥尾号**：`…_01 [某某组]` 里序号后面还跟着括号内容，
    // 不先剥括号的话它就不是"尾部"，剥不掉。顺序反了会漏。
    let mut title_source = raw.clone();
    for (open, close) in [('[', ']'), ('【', '】'), ('(', ')'), ('（', '）')] {
        title_source = crate::metadata::pipeline::strip_brackets(&title_source, open, close);
    }
    let title_source = crate::volume_map::strip_bare_trailing_number(title_source.trim());
    let stripped = crate::volume_map::series_title(&title_source);

    // ②' 父目录只是"某个压缩包的同名外壳"（解压残留 / 同步代理目录）时，
    //     文件名和这层外壳都不承载系列名 —— 必须直接往上溯。
    //
    // 实测（2026-10-14）：`…\R18無自覚な幼馴染と興味本位でヤってみたら\
    // [ENJI (源)] …みたら2 …[DL版].zip\[ENJI (源)] …みたら2 …[DL版].zip`，
    // 如果照旧用文件名当作品名，同一系列的两本会因为"文件名不同"被拆成两部。
    // 真正的系列名在两层之上的父目录里。
    let parent_is_archive_shell = parent_folder_name(&file.path)
        .map(|parent| is_archive_like_folder(&parent))
        .unwrap_or(false);
    if parent_is_archive_shell {
        if let Some(ancestor) = nearest_meaningful_ancestor(&file.path) {
            return ancestor;
        }
        return if raw.is_empty() { stripped } else { raw };
    }

    // ② 文件名剥完只剩数字/空 —— 说明文件名里根本没有系列名，不能拿它当作品名。
    if is_meaningless_title(&stripped) {
        // ③ 父目录名，但必须自己像作品名（不是容器、不是纯数字）。
        if let Some(parent) = parent_folder_name(&file.path) {
            let cleaned = clean_series_folder(&parent);
            if !is_meaningless_title(&cleaned) {
                return cleaned;
            }
        }
        // ④ 父目录也不行 → 逐级向上，第一个有意义的目录名。
        if let Some(ancestor) = nearest_meaningful_ancestor(&file.path) {
            return ancestor;
        }
        // 实在找不到有意义的目录名，保留旧行为（返回原始文件名），别丢信息。
        return if raw.is_empty() { stripped } else { raw };
    }
    let candidate = stripped;
    if candidate.is_empty() {
        raw
    } else {
        candidate
    }
}

/// 第几卷。文件名里的「第N卷」优先；系列文件夹里的散本统一第 1 卷；
/// 话本里的数字是话号不能当卷号（这是踩过的坑）。
pub fn volume_no_for(file: &SourceFile) -> i64 {
    let text = if file.format == "image_folder" {
        file.name.as_str()
    } else {
        file.path.as_str()
    };
    if let Some(volume_no) = crate::volume_map::detect_volume_number(text) {
        return volume_no;
    }
    // ⚠️ 顺序很关键：**必须在 `parent_series_title` 之前**判纯数字文件名。
    //
    // 原来这条兜底在函数最末尾，够不着 —— 中间那句
    // `if parent_series_title(file).is_some() { return 1; }` 会先返回 1，
    // 于是 `亚人\5.pdf` 变成"第 1 卷"（用户实测报的错）。
    if let Some(volume_no) = pure_number_stem(&raw_stem_for(file)) {
        return volume_no;
    }
    if parent_series_title(file).is_some() {
        return 1;
    }
    if crate::volume_map::detect_chapter_number(text).is_some() {
        return 1;
    }
    let stem = raw_stem_for(file);
    if let Ok(regex) = Regex::new(r"(\d+)\s*$") {
        if let Some(captures) = regex.captures(&stem) {
            if let Ok(number) = captures[1].parse::<i64>() {
                return number;
            }
        }
    }
    1
}

pub fn chapter_no_for(file: &SourceFile) -> Option<f64> {
    crate::volume_map::detect_chapter_number(&raw_stem_for(file))
}

pub fn chapter_title_for(file: &SourceFile) -> Option<String> {
    if let Some(title) = crate::volume_map::detect_chapter_title(&raw_stem_for(file)) {
        return Some(title);
    }
    let raw = raw_stem_for(file);
    if raw.is_empty() || raw.chars().all(|ch| ch.is_ascii_digit()) {
        None
    } else {
        Some(raw)
    }
}

/// 自然序比较（`第2话` 排在 `第10话` 前面）。自己实现，省一个依赖。
pub fn natural_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    fn parts(text: &str) -> Vec<(bool, String)> {
        let mut out: Vec<(bool, String)> = Vec::new();
        let mut current = String::new();
        let mut digit = None;
        for ch in text.chars() {
            let is_digit = ch.is_ascii_digit();
            match digit {
                Some(flag) if flag == is_digit => current.push(ch),
                Some(flag) => {
                    out.push((flag, current.clone()));
                    current.clear();
                    current.push(ch);
                    digit = Some(is_digit);
                }
                None => {
                    current.push(ch);
                    digit = Some(is_digit);
                }
            }
        }
        if !current.is_empty() {
            out.push((digit.unwrap_or(false), current));
        }
        out
    }
    let (a, b) = (parts(&left.to_lowercase()), parts(&right.to_lowercase()));
    for index in 0..a.len().max(b.len()) {
        match (a.get(index), b.get(index)) {
            (Some((da, va)), Some((db, vb))) => {
                let order = if *da && *db {
                    let (na, nb) = (
                        va.parse::<u128>().unwrap_or(0),
                        vb.parse::<u128>().unwrap_or(0),
                    );
                    na.cmp(&nb)
                } else {
                    va.cmp(vb)
                };
                if order != std::cmp::Ordering::Equal {
                    return order;
                }
            }
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (None, None) => break,
        }
    }
    std::cmp::Ordering::Equal
}

fn next_chapter_number(used: &mut Vec<f64>, next: &mut f64) -> f64 {
    while used
        .iter()
        .any(|existing| (existing - *next).abs() < f64::EPSILON)
    {
        *next += 1.0;
    }
    let assigned = *next;
    used.push(assigned);
    *next += 1.0;
    assigned
}

fn plan_one(file: &SourceFile, chapter_no: Option<f64>, chapter_title: Option<String>) -> ImportPlan {
    ImportPlan {
        path: file.path.clone(),
        name: file.name.clone(),
        category: file.category.clone(),
        format: file.format.clone(),
        work_title: work_title_for(file),
        volume_no: volume_no_for(file),
        chapter_no,
        chapter_title,
    }
}

/// 主入口：扫描结果 → 导入计划。
///
/// ## 规则（2026-10-14 用户定稿，推翻之前所有"猜卷/猜话"的启发式）
///
/// 用户的原话：
/// > **"我们也不知道它是卷还是话……你只要分开了，那就是一个一个的排平"**
/// > **"就统一第一卷、第二卷、第三卷，这样排就可以了"**
///
/// 所以这里做的事情非常朴素：
///
/// 1. **同一部作品**（`work_title_for` 判定，即同一个系列文件夹）的文件归一组；
/// 2. 组内按**文件名自然序**排序（`第2话` 排在 `第10话` 前面）；
/// 3. 依次编号 **第 1 卷、第 2 卷、第 3 卷……**，一个文件一卷，`chapter_no` 一律为 `None`。
///
/// ## 为什么把之前那套启发式全删了
///
/// 之前试图从文件名推断"这是第几卷 / 第几话"，结果同一批素材里出现了两种
/// **形态完全一样**却要求不同语义的文件名：
///
/// ```text
/// 亚人\1.pdf … 17.pdf            → 要的是"第 1..17 卷"
/// R18無自覚な…\…みたら2 ….zip     → 要的是"第 2 卷"（不是第1卷的第1话）
/// ```
///
/// 用户的结论是对的：**卷/话这个信息在文件名里根本不可靠**，
/// 而"一个文件 = 一个条目、按顺序排开"永远不会错。少一个字段的代价，
/// 远小于把顺序猜错（卷话错位会让整部漫画的阅读顺序乱掉）。
///
/// 注意：这只影响**漫画**。小说走上面的独立分支，章节仍按「第N章」切分。
pub fn plan(files: &[SourceFile]) -> Vec<ImportPlan> {
    let mut plans = Vec::new();
    // 小说保持原样：它的"章"来自文件内容切分，不是从文件名猜的。
    for file in files.iter().filter(|file| file.category != "manga") {
        plans.push(plan_one(file, None, None));
    }

    // 按作品名归组（不再参与卷号 —— 卷号现在是排序产生的，不是检测出来的）。
    let mut groups: std::collections::BTreeMap<String, Vec<&SourceFile>> =
        std::collections::BTreeMap::new();
    for file in files.iter().filter(|file| file.category == "manga") {
        groups.entry(work_title_for(file)).or_default().push(file);
    }

    for (work_title, mut items) in groups {
        // 排序：**先用文件名里的号码，号码相同（或都没有）才退回自然序**。
        //
        // # 为什么不能只按路径做自然序（实测 bug，2026-10-15）
        //
        // 用户问"《女仆教育》更新了新章节，能正确识别并更新吗"，
        // 我拿 `grouping_update_probe` 跑了一遍，发现一个**排序错乱**：
        //
        // ```text
        // 已有的 8 话：メイド教育。 1.cbz … メイド教育。 8.cbz
        // 新章节    ：[きょくちょ局] メイド教育。 9 [中国翻訳] [DL版].cbz
        // ```
        // 按整条路径做自然序时，`[`（ASCII 0x5B）小于 `メ`（假名区），
        // 于是**新章节被排到第 1 个** → 它变成了第 1 卷，原来的 1~8 话全体后移：
        // ```text
        // 第 1 卷  [きょくちょ局] メイド教育。 9 …   ← 错！第 9 话跑到第 1 卷
        // 第 2 卷  メイド教育。 1.cbz
        // …
        // ```
        // 卷号错乱会让阅读顺序整个乱掉，比"拆成两部作品"更难被发现。
        //
        // 成熟做法（Kavita / Komga）都是**先解析出卷/章号，再按号码排**，
        // 而不是拿整条文件名字符串比大小。
        //
        // 实测 `volume_map::detect_chapter_number` 只认显式的 `第9话` / `ch.9`
        // （`メイド教育。 9.cbz` 这种光秃秃的数字认不出），所以这里**另做一个
        // 更宽松的"编号提取"**，专门用于排序。
        items.sort_by(|a, b| {
            match (sort_number(&a.name), sort_number(&b.name)) {
                (Some(left), Some(right)) => left.cmp(&right),
                // 有号码的排在没号码的前面（没号码的多半是"全本""合集"这类）
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                // 都提取不到号码 → 退回自然序（保持原有行为）
                (None, None) => natural_cmp(&a.path, &b.path),
            }
            .then_with(|| natural_cmp(&a.name, &b.name))
        });

        // ⭐ 编号规则（规范 0.3 / 0.4，见 `docs/命名规范.md` 第零节）
        //
        // 这里是 2026-10-16 重写的。旧版是：
        //
        // ```rust
        // for (offset, item) in items.into_iter().enumerate() {
        //     volume_no: offset as i64 + 1,     // 用序号
        //     chapter_no: None,                 // 上面解析出来的号直接扔掉
        // }
        // ```
        //
        // 两个错：
        //   ① **重新编号**：`…たら2`、`…たら3` 被编成第 1、2 卷。
        //      用户原话："已经有明确标注 2 和 3 了，就不要识别成一二了吧？
        //      应该就是该是二就是二，该是三就是三。" —— 缺哪一话就空着，
        //      重编会让所有编号失真。
        //   ② **不看目录层级**：`作品\第1卷\第2话` 的"第1卷"信息被丢掉，
        //      三层被压平成一维（实测：2 卷 3 话变成 3 卷）。
        //
        // 新规则：
        //   · 每一部分先看**目录层级**（`folder_structure`）：
        //       - 有「话」容器 → 它是话；卷号来自它上层的「卷」容器（真三层）
        //       - 只有「卷」容器 → 它是卷，`chapter_no = None`（两层：作品/卷）
        //   · 目录里没给层级时，退回**文件名里的数字**（规范 0.4 不重编）
        //   · 数字都取不到才用序号兜底（`全本`/`合集` 这类）
        for item in items.into_iter() {
            let structure = folder_structure(&item.path);
            let stem = raw_stem_for(item);

            let (volume_no, chapter_no) = if structure.is_three_level() {
                // 真三层：`作品\第1卷\第2话` → volume=1, chapter=2
                //
                // ⚠️ `chapter_no` 用**卷内的号码**（第2话就是 2），不是全局话号。
                // 这样界面能显示「第 1 卷第 2 话」，符合目录里写的结构。
                (
                    structure.volume.unwrap_or(1),
                    structure.chapter,
                )
            } else if let Some(volume) = structure.volume {
                // 两层：`作品\第3卷` → volume=3，**不造话这一级**
                (volume, None)
            } else if let Some(chapter) = structure.chapter {
                // 两层：`作品\第5话` → 只有话这一级
                //
                // `volume_no` 是 `i64` 不能为空，所以填 1 占位；
                // 界面靠「这一卷里全是话」判断成"单一话本"，不会显示"第1卷"。
                (1, Some(chapter))
            } else {
                // 目录里没有编号容器 —— 用文件名里的数字（规范 0.4）
                match number_from_name(&stem) {
                    Some(number) => {
                        // 文件名写了「第N卷」→ 是卷，不是话
                        if crate::volume_map::detect_volume_number(&stem).is_some()
                            && crate::volume_map::detect_chapter_number(&stem).is_none()
                        {
                            (number.max(1.0) as i64, None)
                        } else {
                            (1, Some(number))
                        }
                    }
                    /*
                     * 连文件名都没数字（`全本`、`合集`、`[社团] 标题.zip`）→
                     * 卷号给 1，**不是** `offset + 1`。
                     *
                     * ⚠️ 为什么不能用序号（2026-10-16 实测踩到）：
                     * 同一批里前面几个是"话 2 / 话 3"（卷号 1），
                     * 这一个落到 `offset+1 = 3`，结果卷号成了 `[1, 1, 3]` ——
                     * 看上去像分了两卷，其实一个卷都没有。
                     * 这一批既然都落在"话"这一级，卷号就该统一。
                     */
                    None => (1, None),
                }
            };

            plans.push(ImportPlan {
                path: item.path.clone(),
                name: item.name.clone(),
                category: item.category.clone(),
                format: item.format.clone(),
                work_title: work_title.clone(),
                volume_no,
                chapter_no,
                chapter_title: None,
            });
        }
    }

    plans
}

// ============================================================================
// 混装检测（规范 0.5）
// ============================================================================

/// 一个"身份标注"：文件开头 `[...]` 里那个东西（通常是 `社团 (作者)`）。
///
/// 存在的理由：用户问过"为什么能把一个不属于这个漫画的文件扫描进来"。
/// 同一批文件如果开头标的社团互不相同，**很可能**是混装（也可能本来就是杂志/合集）——
/// 所以这里只负责**看出来**，绝不自动拆（见 [`detect_mixed_content`] 的注释）。
#[derive(Debug, Clone, PartialEq)]
pub struct ContentTag {
    /// 标注原文（取第一次出现的大小写/空格形态）。
    pub tag: String,
    /// 带这个标注的文件名。
    pub files: Vec<String>,
}

/// 一批文件的"身份标注"分布。
#[derive(Debug, Clone, PartialEq)]
pub struct MixedContentReport {
    /// 参与统计的文件总数。
    pub total_files: usize,
    /// 其中**带标注**的文件数（没标注的文件不参与判断）。
    pub tagged_files: usize,
    /// 标注分布，按文件数降序、同数按标注名排序。
    pub tags: Vec<ContentTag>,
}

impl MixedContentReport {
    /// 两个及以上的标注 = 可疑。
    ///
    /// 刻意**不设比例门槛**：现场就是这么翻车的 —— 一整个文件夹里只混进
    /// 一部别的作品（`[よふかしのへや] 来做一场…`），占少数，但就是它错。
    pub fn is_mixed(&self) -> bool {
        self.tags.len() >= 2
    }

    /// 最常见的那个标注（"如果只有一个标注，那就是它"）。
    pub fn dominant(&self) -> Option<&ContentTag> {
        self.tags.first()
    }
}

/// 这些方括号是**版本/出处标记**，不是"谁做的" —— 跳过它们继续往下找。
///
/// 判据来自真实命名习惯：`[中国翻訳]` / `[DL版]` / `[無修正]` 任何一部都可能带，
/// 拿它当社团标注比出来的结果全是"混装"。所以它们是噪音，必须排除。
/// 大小写、全角半角、简繁都要兜住（比对前先归一化）。
const EDITION_MARKERS: &[&str] = &[
    "中国翻訳", "中国翻译", "中文", "中文版", "漢化", "汉化", "漢化組", "汉化组",
    "dl版", "digital", "web", "web版", "無修正", "无修正", "無邪気", "无邪气",
    "全彩", "全彩版", "彩色版", "修正版", "r18", "r-18", "同人誌", "同人志",
];

fn normalize_tag(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 比对用的键：小写 + 只留字母数字与汉字（去空格、标点、括号）。
fn tag_key(tag: &str) -> String {
    tag.chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn is_edition_marker(normalized: &str) -> bool {
    let key = tag_key(normalized);
    if key.is_empty() {
        return true;
    }
    EDITION_MARKERS.iter().any(|marker| tag_key(marker) == key)
}

/// 取文件名开头的「身份标注」。
///
/// 从字符串开头开始，**逐个**看方括号：跳过版本标记（[`EDITION_MARKERS`]），
/// 第一个不是版本标记的就是身份标注。这样 `[中国翻訳] [ENJI (源)] xxx.cbz`
/// 也能取到 `ENJI (源)`。
///
/// 取不到（不以 `[` 开头、没闭合、太长）→ `None`。
pub fn content_tag_of(name: &str) -> Option<String> {
    let mut rest = name.trim_start();
    while let Some(stripped) = rest.strip_prefix('[') {
        let close = stripped.find(']')?;
        let inner = normalize_tag(&stripped[..close]);
        // 超过 60 字的多半是整句标题，不是"谁做的"
        let too_long = inner.chars().count() > 60;
        if !inner.is_empty() && !too_long && !is_edition_marker(&inner) {
            return Some(inner);
        }
        rest = stripped[close + 1..].trim_start();
    }
    None
}

/// 看一批文件名是不是"混装"。
///
/// # 为什么只报告、不自动拆
///
/// 库里就有 `COMIC BAVEL` 那种**杂志**：每期不同作者，标注天然各不相同。
/// 自动按标注拆会把杂志拆成十几部垃圾作品。Komga / Kavita / Calibre 的做法也一样 ——
/// 可疑就标记出来让人确认。
///
/// 所以调用方拿到 [`MixedContentReport`] 后应当**提示用户**：
/// "是合集/杂志就忽略；是混装了请分开再导入"。
pub fn detect_mixed_content(names: &[String]) -> MixedContentReport {
    let mut groups: Vec<(String, ContentTag)> = Vec::new();
    let mut tagged_files = 0;
    for name in names {
        let Some(tag) = content_tag_of(name) else {
            continue;
        };
        tagged_files += 1;
        let key = tag_key(&tag);
        if let Some((_, group)) = groups.iter_mut().find(|(existing, _)| *existing == key) {
            group.files.push(name.clone());
        } else {
            groups.push((
                key,
                ContentTag {
                    tag,
                    files: vec![name.clone()],
                },
            ));
        }
    }
    let mut tags: Vec<ContentTag> = groups.into_iter().map(|(_, group)| group).collect();
    tags.sort_by(|a, b| b.files.len().cmp(&a.files.len()).then_with(|| a.tag.cmp(&b.tag)));
    MixedContentReport {
        total_files: names.len(),
        tagged_files,
        tags,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ⭐ 以下三个测试钉住"《女仆教育》新增第 9 话"这一类真实场景。
    //
    // 起因：用户问 *"现在我有一个女仆教育的新的章节更新，
    // 你觉得软件能识别正确并更新上吗？"* —— 我用
    // `examples/grouping_update_probe.rs` 跑了 6 个场景，
    // 发现 **3 个真 bug**（排序错乱 1 个、拆成两部作品 2 个）。
    // 这三个测试就是防它们回归。

    #[test]
    fn new_chapter_with_club_prefix_sorts_last_not_first() {
        // 真 bug ①（排序错乱，后果最严重）：
        //
        // ```text
        // 已有：メイド教育。 1.cbz … メイド教育。 8.cbz
        // 新增：[きょくちょ局] メイド教育。 9 [中国翻訳] [DL版].cbz
        // ```
        //
        // 按**整条路径**做自然序时，`[`（ASCII 0x5B）小于 `メ`（假名区），
        // 于是新章节排到第 1 个，变成"第 1 卷"，原来 1~8 话全体后移。
        // 卷号错乱会让阅读顺序整个乱掉。
        //
        // 修法：排序先比**文件里的号码**，号码相同才退回自然序。
        let mut files: Vec<SourceFile> = (1..=8)
            .map(|n| manga(&format!(r"D:\漫画\メイド教育。\メイド教育。 {n}.cbz")))
            .collect();
        files.push(manga(
            r"D:\漫画\メイド教育。\[きょくちょ局] メイド教育。 9 [中国翻訳] [DL版].cbz",
        ));

        let plans = plan(&files);
        assert_eq!(plans.len(), 9, "应该归成 9 部，实际 {} 部", plans.len());

        // ⭐ 2026-10-16 改了期望（规范 0.4）：9 个文件现在是 **话 1..9**，
        // 不再是"卷 1..9"。本测试**真正要防的回归**没变：
        // 带 `[社团]` 前缀的第 9 话**不能**因为 `[` 的 ASCII 排到最前面。
        let ordered: Vec<f64> = plans.iter().filter_map(|p| p.chapter_no).collect();
        assert_eq!(
            ordered,
            (1..=9).map(|n| n as f64).collect::<Vec<_>>(),
            "顺序错乱（第 9 话被排到最前？），实际 {ordered:?}"
        );
        assert_eq!(
            plans[0].name, "メイド教育。 1.cbz",
            "第 1 话必须是真正的第 1 话，不能被带 `[社团]` 前缀的第 9 话顶掉"
        );
        assert!(
            plans[8].name.contains("9"),
            "最后一个应该是第 9 话，实际 {}",
            plans[8].name
        );
    }

    #[test]
    fn new_chapter_in_numbered_subfolder_joins_same_work() {
        // 真 bug ②：新章节放在 `第9话\` 这种**编号容器**子目录里时，
        // 原来会单独成一部作品（作品名 = `第9话`），同一系列被拆开。
        //
        // 根因链条（两处）：
        //   1. `第9话` 不在 `is_generic_series_folder` 的**词表**里；
        //   2. `nearest_meaningful_ancestor` 因此把 `第9话` **它自己**
        //      当成"有意义的祖先"返回 —— 跳过等于没跳。
        let mut files: Vec<SourceFile> = (1..=8)
            .map(|n| manga(&format!(r"D:\漫画\メイド教育。\メイド教育。 {n}.cbz")))
            .collect();
        files.push(manga(r"D:\漫画\メイド教育。\第9话\メイド教育。 9.cbz"));

        let plans = plan(&files);
        let mut titles: Vec<String> = plans.iter().map(|p| p.work_title.clone()).collect();
        titles.sort();
        titles.dedup();
        assert_eq!(
            titles,
            vec!["メイド教育。".to_string()],
            "编号容器目录不该变成作品名，应该并进同一部作品"
        );
        assert_eq!(plans.len(), 9, "应该归成 9 卷");
    }

    #[test]
    fn numbered_container_folder_is_recognized() {
        // 容器识别本身（`is_numbered_container_folder`）。
        // 判据是"整串剥掉标记后为空"——所以 `第9话 番外篇` 这种**不算**容器。
        for name in ["第9话", "第37卷", "Vol.3", "ch.12", "01", "2"] {
            assert!(
                is_numbered_container_folder(name),
                "{name:?} 应该被认成编号容器"
            );
        }
        for name in ["メイド教育。", "第9话 番外篇", "魔法少女第3话", "亚人"] {
            assert!(
                !is_numbered_container_folder(name),
                "{name:?} 是真正的名字，不该当成容器"
            );
        }
    }

    fn manga(path: &str) -> SourceFile {
        let name = std::path::Path::new(path)
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        SourceFile {
            path: path.to_string(),
            name,
            category: "manga".to_string(),
            format: "cbz".to_string(),
        }
    }

    #[test]
    fn series_folder_plus_page_numbered_files_stay_one_work() {
        // 实测事故（2026-10-15）：文件名里带目录名 + 页码时，同一部被拆成多部。
        // 这类命名很常见（下载工具 / 扫描仪默认就长这样）。
        let files = vec![
            manga(r"D:\漫画\Yamada\Yamada_001.cbz"),
            manga(r"D:\漫画\Yamada\Yamada_002.cbz"),
            manga(r"D:\漫画\Yamada\Yamada_003.cbz"),
        ];
        let plans = plan(&files);
        let titles: Vec<&str> = plans.iter().map(|p| p.work_title.as_str()).collect();
        assert_eq!(plans.len(), 3);
        assert!(
            titles.iter().all(|t| *t == "Yamada"),
            "应归到父目录「Yamada」，实际 {titles:?}"
        );
        // ⭐ 2026-10-16 改了期望：`_001/_002/_003` 现在是**话号 1/2/3**
        // （规范 0.4），不再是"卷 1/2/3"。
        // 本测试**真正要防的回归**没变：三个文件必须归到同一个作品
        // 「Yamada」，而且顺序正确（`_010` 不能排到 `_002` 前面）。
        let mut chapters: Vec<f64> = plans.iter().filter_map(|p| p.chapter_no).collect();
        chapters.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(chapters, vec![1.0, 2.0, 3.0], "顺序错，实际 {chapters:?}");
    }

    #[test]
    fn series_folder_with_chapter_files() {
        // `D:\漫画\没落贵族瑠璃川椿\` 里全是话本 → 同一个作品
        //
        // ⭐ 2026-10-16 改了期望（规范 0.3 / 0.4，见 docs/命名规范.md 第零节）：
        // 旧行为是"话的语义不读，统一按顺序编成第 1、2、3 卷"；
        // 新规范要求**尊重已写的数字**，所以这里是 chapter 1/2/3。
        //
        // 为什么改（用户原话）：
        // > 已经有明确标注 2 和 3 了，就不要识别成一二了吧？
        // > 应该就是该是二就是二，该是三就是三。
        // 重编会让编号失真：用户看到的"第 2 话"其实是他下载的"第 3 话"。
        let files = vec![
            manga(r"D:\漫画\没落贵族瑠璃川椿\第1话.cbz"),
            manga(r"D:\漫画\没落贵族瑠璃川椿\第3话.cbz"),
            manga(r"D:\漫画\没落贵族瑠璃川椿\第2话.cbz"),
        ];
        let plans = plan(&files);
        assert_eq!(plans.len(), 3);
        assert!(plans.iter().all(|p| p.work_title == "没落贵族瑠璃川椿"));

        // 编号尊重文件名（不重编）
        let mut chapters: Vec<f64> = plans.iter().filter_map(|p| p.chapter_no).collect();
        chapters.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(chapters, vec![1.0, 2.0, 3.0], "应读出 1/2/3，实际 {chapters:?}");

        // 目录里没有「第N卷」这一级 → 不造卷号（规范 0.3）
        assert!(
            plans.iter().all(|p| p.volume_no == 1),
            "没有卷目录就不该凭空造卷号，实际 {:?}",
            plans.iter().map(|p| p.volume_no).collect::<Vec<_>>()
        );

        // 顺序：`第2话` 要排在 `第3话` 前面（不能按字符串排成 1、3、2）
        let ordered: Vec<f64> = plans.iter().filter_map(|p| p.chapter_no).collect();
        assert_eq!(ordered, vec![1.0, 2.0, 3.0], "顺序错，实际 {ordered:?}");
    }

    #[test]
    fn volume_files_stay_whole_volumes() {
        // 带「第N卷」的文件按整卷导入，不能被当成话
        let files = vec![
            manga(r"D:\漫画\全职猎人\全职猎人 第1卷.cbz"),
            manga(r"D:\漫画\全职猎人\全职猎人 第2卷.cbz"),
        ];
        let plans = plan(&files);
        assert!(plans.iter().all(|p| p.chapter_no.is_none()));
        let mut volumes: Vec<i64> = plans.iter().map(|p| p.volume_no).collect();
        volumes.sort();
        assert_eq!(volumes, vec![1, 2]);
        assert!(plans.iter().all(|p| p.work_title.contains("全职猎人")));
    }

    #[test]
    fn generic_folder_is_not_a_series_name() {
        // 「下载」这种目录名不能当作品名
        let files = vec![manga(r"D:\下载\海贼王 第1卷.cbz")];
        let plans = plan(&files);
        assert!(!plans[0].work_title.contains("下载"), "实际: {}", plans[0].work_title);
    }

    #[test]
    fn single_chapter_file_becomes_one_volume() {
        // 单个「第12话」文件 → 一个文件一卷。
        //
        // ⭐ 2026-10-16 改了期望：文件名里的 12 **现在会被读成话号**
        // （规范 0.4）。旧行为是丢掉它、只编成"第 1 卷"，那样用户拿到的
        // 编号和实际内容对不上（他手上的是第 12 话）。
        let files = vec![manga(r"D:\下载\某作品 第12话.cbz")];
        let plans = plan(&files);
        assert_eq!(plans[0].volume_no, 1, "没有卷目录，卷号只能是占位的 1");
        assert_eq!(
            plans[0].chapter_no,
            Some(12.0),
            "第12话 就该读出 12，不该被丢掉"
        );
    }

    #[test]
    fn bare_files_in_a_series_folder_become_ordered_volumes() {
        // 系列文件夹里没有标记的散本 → 按自然序排成第 1 卷、第 2 卷
        let files = vec![
            manga(r"D:\漫画\某系列\vol.02.cbz"),
            manga(r"D:\漫画\某系列\vol.01.cbz"),
        ];
        let plans = plan(&files);
        assert_eq!(plans.len(), 2);
        assert!(plans.iter().all(|p| p.work_title == "某系列"));
        // 自然序：vol.01 在前 → 它是第 1 卷
        assert!(plans[0].path.ends_with("vol.01.cbz"));
        assert_eq!(plans[0].volume_no, 1);
        assert_eq!(plans[1].volume_no, 2);
        assert!(plans.iter().all(|p| p.chapter_no.is_none()));
    }

    #[test]
    fn natural_order_puts_2_before_10() {
        use std::cmp::Ordering;
        assert_eq!(natural_cmp("第2话", "第10话"), Ordering::Less);
        assert_eq!(natural_cmp("vol.2.cbz", "vol.10.cbz"), Ordering::Less);
        assert_eq!(natural_cmp("a", "a"), Ordering::Equal);
    }

    #[test]
    fn novel_files_skip_volume_inference() {
        let files = vec![SourceFile {
            path: "D:\\小说\\某小说.txt".to_string(),
            name: "某小说.txt".to_string(),
            category: "novel".to_string(),
            format: "txt".to_string(),
        }];
        let plans = plan(&files);
        assert_eq!(plans.len(), 1);
        assert!(plans[0].chapter_no.is_none());
        assert_eq!(plans[0].volume_no, 1);
    }
    #[test]
    fn container_folders_are_not_series_names() {
        // 实测：临时目录名被当成了作品名（作品叫 `.tmp-import-test`），联网检索全部落空。
        assert!(is_generic_series_folder(".tmp-import-test"));
        assert!(is_generic_series_folder("下载"));
        assert!(is_generic_series_folder("Downloads"));
        assert!(is_generic_series_folder("新建文件夹"));
        assert!(is_generic_series_folder("测试"));
        // 真正的系列名不能被误判
        assert!(!is_generic_series_folder("A Wolf Warning"));
        assert!(!is_generic_series_folder("没落贵族瑠璃川椿"));
    }

    /// 真实事故（2026-10-14）：`分享`类目录被当成作品名，元数据整条丢失。
    #[test]
    fn sharing_container_folder_is_not_a_series_name() {
        for name in [
            "分享",
            "来自",
            "来自分享",
            "来自：分享",
            "分享文件",
            "接收的文件",
            "其他番外",
            "番外",
            "未分类",
            "汇总",
        ] {
            assert!(
                is_generic_series_folder(name),
                "「{name}」不该被当成系列名"
            );
        }
    }

    /// 真实事故（2026-10-14）：`1.pdf` 这种**纯数字文件名**让 `parent_series_title` 直接放弃，
    /// 于是作品名落到父目录上；而父目录偏偏是「来自：分享」——最后整部漫画叫「来自：分享」，
    /// 联网检索最高分 0.62（采纳阈值 0.9），重试 5 次后永久失败。
    ///
    /// 期望：跳过容器目录，上溯到真正的系列名「亚人」。
    #[test]
    fn numeric_filename_skips_container_folder_to_real_series() {
        let files = vec![
            manga(r"E:\华为家庭存储\漫画\亚人\来自：分享\1.pdf"),
            manga(r"E:\华为家庭存储\漫画\亚人\来自：分享\10.pdf"),
        ];
        let plans = plan(&files);
        assert_eq!(plans.len(), 2);
        for plan in &plans {
            assert_eq!(plan.work_title, "亚人", "实际: {}", plan.work_title);
            assert!(
                !plan.work_title.contains("分享"),
                "容器目录名漏进作品名了: {}",
                plan.work_title
            );
        }
    }

    /// 容器目录在中间层时同样要跳过（不只处理直接父目录）。
    #[test]
    fn nearest_meaningful_ancestor_walks_past_container_levels() {
        assert_eq!(
            nearest_meaningful_ancestor(r"E:\华为家庭存储\漫画\亚人\来自：分享\1.pdf").as_deref(),
            Some("亚人")
        );
        // 「测试」是容器 → 跳过，「某系列」保留
        assert_eq!(
            nearest_meaningful_ancestor(r"D:\漫画\某系列\测试\1.pdf").as_deref(),
            Some("某系列")
        );
        // 全是容器 → 找不到
        assert_eq!(nearest_meaningful_ancestor(r"D:\下载\临时\1.pdf"), None);
    }

    /// `is_meaningless_title` 的边界：纯数字/空/容器名算无意义，正常名字不算。
    #[test]
    fn meaningless_title_detection() {
        assert!(is_meaningless_title("1"));
        assert!(is_meaningless_title("003"));
        assert!(is_meaningless_title(""));
        assert!(is_meaningless_title("   "));
        assert!(is_meaningless_title("下载"));
        assert!(is_meaningless_title("来自：分享"));
        assert!(!is_meaningless_title("亚人"));
        assert!(!is_meaningless_title("没落贵族瑠璃川椿"));
        assert!(!is_meaningless_title("A Wolf Warning"));
    }

    /// 回归保护：已经有正确作品名的场景不能被这次的改动弄坏。
    #[test]
    fn existing_correct_titles_are_preserved() {
        // 系列文件夹名优先
        let plans = plan(&[manga(r"D:\漫画\没落贵族瑠璃川椿\第1话.cbz")]);
        assert_eq!(plans[0].work_title, "没落贵族瑠璃川椿");

        // 容器目录 + 文件名里带系列名 → 用文件名
        let plans = plan(&[manga(r"D:\下载\海贼王 第1卷.cbz")]);
        assert_eq!(plans[0].work_title, "海贼王");

        // 纯数字文件名 + 父目录就是系列名
        let plans = plan(&[manga(r"E:\漫画\亚人\1.pdf")]);
        assert_eq!(plans[0].work_title, "亚人");
    }

    /// 真实事故（2026-10-14）：同一文件夹里的压缩包被拆成多部作品。
    ///
    /// 用户放的是：
    /// ```text
    /// E:\…\R18無自覚な幼馴染と興味本位でヤってみたら\
    ///   ├ [ENJI (源)] …ヤってみたら2 [中国翻訳] [DL版].zip
    ///   ├ [ENJI (源)] …ヤってみたら3 [中国翻訳] [DL版] [XLM个人汉化].zip
    /// ```
    /// 用户明确确认：**"就统一第一卷、第二卷、第三卷，这样排就可以了"**
    /// —— 不去读文件名里的数字，只按自然序编号。
    ///
    /// 路径按**磁盘真实形态**写（每个压缩包外面还套了一层同名 `.zip` 目录）——
    /// 这一层会触发"往上溯到系列目录"，是实测现场的关键结构，不能省。
    #[test]
    fn trailing_digit_in_filename_means_volume_not_chapter() {
        let files = vec![
            manga(r"E:\漫画\R18無自覚な幼馴染と興味本位でヤってみたら\[ENJI (源)] 無自覚な幼馴染と興味本位でヤってみたら2 [中国翻訳] [DL版].zip\[ENJI (源)] 無自覚な幼馴染と興味本位でヤってみたら2 [中国翻訳] [DL版].zip"),
            manga(r"E:\漫画\R18無自覚な幼馴染と興味本位でヤってみたら\[ENJI (源)] 無自覚な幼馴染と興味本位でヤってみたら3 [中国翻訳] [DL版] [XLM个人汉化].zip\[ENJI (源)] 無自覚な幼馴染と興味本位でヤってみたら3 [中国翻訳] [DL版] [XLM个人汉化].zip"),
        ];
        let plans = plan(&files);
        assert_eq!(plans.len(), 2);

        // 同一部作品（不能被拆成两部）
        let titles: Vec<&str> = plans.iter().map(|p| p.work_title.as_str()).collect();
        assert_eq!(
            titles[0], titles[1],
            "同一系列不该被拆开，实际作品名: {titles:?}"
        );
        assert!(
            !plans[0].work_title.ends_with(".zip"),
            "作品名不该带扩展名: {}",
            plans[0].work_title
        );
        assert!(
            plans[0].work_title.contains("無自覚な幼馴染と興味本位でヤってみたら"),
            "作品名应取自系列目录，实际 {}",
            plans[0].work_title
        );

        // ⭐ 2026-10-16 改了期望（规范 0.4）：文件名里的 2/3 **现在会读**
        // → chapter 2、3，而不是"按自然序编成第 1、2 卷"。
        //
        // 这正是用户点名的用例：
        // > 而且已经有明确标注 2 和 3 了，就不要识别成一二了吧？
        // > 应该就是该是二就是二，该是三就是三。
        //
        // 本测试**真正要防的回归**没变：两个文件必须归到同一部作品、顺序正确。
        let mut chapters: Vec<f64> = plans.iter().filter_map(|p| p.chapter_no).collect();
        chapters.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(chapters, vec![2.0, 3.0], "应读出 2/3，实际 {chapters:?}");

        // 顺序必须跟着文件名：みたら2 排在 みたら3 前面
        let ordered: Vec<&str> = plans.iter().map(|p| p.path.as_str()).collect();
        assert!(
            ordered[0].contains("みたら2") && ordered[1].contains("みたら3"),
            "顺序错：{ordered:?}"
        );

        // 没有卷目录 → 卷号只能是占位的 1（不造层级，规范 0.3）
        assert!(
            plans.iter().all(|p| p.volume_no == 1),
            "没有卷目录就不该造卷号，实际 {:?}",
            plans.iter().map(|p| p.volume_no).collect::<Vec<_>>()
        );
    }

    /// 真实事故的**完整形态**（2026-10-14）：压缩包外面还套了一层同名目录。
    ///
    /// ```text
    /// …\R18無自覚な幼馴染と興味本位でヤってみたら\
    ///   ├ [ENJI (源)] …みたら2 [中国翻訳] [DL版].zip\      ← 目录（同步代理/解压残留）
    ///   │   └ [ENJI (源)] …みたら2 [中国翻訳] [DL版].zip   ← 真压缩包
    ///   ├ [ENJI (源)] …みたら3 [中国翻訳] [DL版] [XLM个人汉化].zip\
    ///   │   └ [ENJI (源)] …みたら3 [中国翻訳] [DL版] [XLM个人汉化].zip
    ///   └ [よふかしのへや (夜な夜な)] 来做一场「世界终焉的爱」吧 ….zip\
    ///       └ [よふかしのへや (夜な夜な)] 来做一场「世界终焉的爱」吧 ….zip
    /// ```
    ///
    /// 预期 **2 部作品**：
    /// - `R18無自覚な幼馴染と興味本位でヤってみたら`（前两个是同一系列的两话）
    /// - 第三个是另一部作品（自己的目录名 = 作品名）
    /// 预期：**同一系列目录下的压缩包归到同一部作品**。
    ///
    /// ## ⚠️ 这条"宁可多合一"的取舍，用户 2026-10-16 提出要改
    ///
    /// 这里第三个包其实是另一部同人志（`[よふかしのへや] …世界终焉的爱…`），
    /// 当时把它也归进同一作品，理由是"同目录下的压缩包 = 同一部作品"，
    /// 宁可多合一（用户还能在界面上拆）。
    ///
    /// **但用户实测下来发现这不是好取舍**：
    /// > 为什么能把一个不属于这个漫画的文件给扫描进你这个文件里面去？
    /// > 是我选择了这个文件夹，就默认这个文件夹里边所有的内容都是这个漫画的吗？
    /// > 倒是也合理。……但是我觉得这个识别还是有点问题，因为它里边明确有一部分
    /// > 内容的漫画名字和我们这个漫画的名字不相同。是不是？
    ///
    /// 所以后来加了**混装检测**（规范 0.5，见本文件的 `detect_mixed_content`）：
    /// 同一个文件夹里文件开头的 `[社团 (作者)]` 标注互不相同时，**提示用户**
    /// 而不是静默合并。⚠️ 提示不等于自动拆 —— `plan()` 的行为**没变**（本条测试
    /// 仍然断言"先合并"，因为要不要拆是用户看完提示后自己的决定）。
    #[test]
    fn same_named_shell_folder_does_not_become_the_series_name() {
        let files = vec![
            manga(r"E:\漫画\R18無自覚な幼馴染と興味本位でヤってみたら\[ENJI (源)] 無自覚な幼馴染と興味本位でヤってみたら2 [中国翻訳] [DL版].zip\[ENJI (源)] 無自覚な幼馴染と興味本位でヤってみたら2 [中国翻訳] [DL版].zip"),
            manga(r"E:\漫画\R18無自覚な幼馴染と興味本位でヤってみたら\[ENJI (源)] 無自覚な幼馴染と興味本位でヤってみたら3 [中国翻訳] [DL版] [XLM个人汉化].zip\[ENJI (源)] 無自覚な幼馴染と興味本位でヤってみたら3 [中国翻訳] [DL版] [XLM个人汉化].zip"),
            manga(r"E:\漫画\R18無自覚な幼馴染と興味本位でヤってみたら\[よふかしのへや (夜な夜な)] 来做一场「世界终焉的爱」吧 [中国翻訳] [欶澜汉化组] [树莓个人去码].zip\[よふかしのへや (夜な夜な)] 来做一场「世界终焉的爱」吧 [中国翻訳] [欶澜汉化组] [树莓个人去码].zip"),
        ];
        let plans = plan(&files);
        assert_eq!(plans.len(), 3);

        let mut titles: Vec<String> = plans.iter().map(|p| p.work_title.clone()).collect();
        titles.sort();
        titles.dedup();

        // 关键：不再被拆成三部；归到同一系列目录
        assert_eq!(
            titles.len(),
            1,
            "同一系列目录下的压缩包应归为一部作品，实际 {titles:?}"
        );
        assert!(
            titles[0].contains("無自覚な幼馴染と興味本位でヤってみたら"),
            "作品名应取自系列目录名，实际 {titles:?}"
        );
        assert!(
            !titles[0].ends_with(".zip"),
            "作品名不该带着 .zip 外壳名，实际 {titles:?}"
        );
        // ⭐ 2026-10-16 改了期望（规范 0.4）。
        //
        // 旧期望是"三个包都按卷导入、`chapter_no` 全空"，理由是用户当时说
        // "这应该是第一卷、第二卷和第三卷"。
        //
        // 但用户后来明确纠正了这个方向：
        // > 而且已经有明确标注 2 和 3 了，就不要识别成一二了吧？
        // > 应该就是该是二就是二，该是三就是三。
        //
        // 所以前两个包现在是 **话 2、话 3**（缺的第 1 话空着），
        // 第三个包里没有数字 → 退回序号兜底（`chapter_no` 为空）。
        let chapters: Vec<Option<f64>> = plans.iter().map(|p| p.chapter_no).collect();
        assert_eq!(
            chapters.iter().filter(|c| c.is_some()).count(),
            2,
            "前两个包应读出话号 2/3，实际 {chapters:?}"
        );
        assert!(
            chapters.contains(&Some(2.0)) && chapters.contains(&Some(3.0)),
            "应读出 2 和 3，实际 {chapters:?}"
        );

        // 没有「第N卷」目录 → 不造卷号（规范 0.3）
        assert!(
            plans.iter().all(|p| p.volume_no == 1),
            "没有卷目录就不该造卷号，实际 {:?}",
            plans.iter().map(|p| p.volume_no).collect::<Vec<_>>()
        );
    }

    /// 反例保护：真正的整卷标记（`第N卷` / `vol.N`）必须继续被认出来，
    /// 不能被上面那条改动顺手废掉。
    #[test]
    fn explicit_volume_markers_still_win() {
        // 整卷文件：不能被当成"系列文件夹里的一话"
        let files = vec![
            manga(r"D:\漫画\全职猎人\全职猎人 第1卷.cbz"),
            manga(r"D:\漫画\全职猎人\全职猎人 第2卷.cbz"),
        ];
        let plans = plan(&files);
        assert!(
            plans.iter().all(|p| p.chapter_no.is_none()),
            "带「第N卷」的必须按整卷导入，实际 {:?}",
            plans.iter().map(|p| p.chapter_no).collect::<Vec<_>>()
        );
        let mut volumes: Vec<i64> = plans.iter().map(|p| p.volume_no).collect();
        volumes.sort();
        assert_eq!(volumes, vec![1, 2]);

        // vol.N 同理
        let files = vec![
            manga(r"D:\漫画\某系列\vol.02.cbz"),
            manga(r"D:\漫画\某系列\vol.01.cbz"),
        ];
        let plans = plan(&files);
        assert!(
            plans.iter().all(|p| p.chapter_no.is_none()),
            "带 vol.N 的必须按整卷导入"
        );
    }

    /// 卷号写在**目录名**上时（`全职猎人\第37卷\001.jpg`）仍要认出来。
    #[test]
    fn volume_marker_in_folder_path_still_counts() {
        let file = SourceFile {
            path: r"D:\漫画\全职猎人\第37卷\001.jpg".to_string(),
            name: "001.jpg".to_string(),
            category: "manga".to_string(),
            format: "image_folder".to_string(),
        };
        assert!(
            item_has_explicit_volume_marker(&file),
            "目录名里的「第37卷」必须算卷标记"
        );
    }

    // ---- 命名规范 0.2：R18 是内容标记，不是书名的一部分 --------------------

    /// 规范里的原例：文件夹名带 `R18`，作品名里**不许**带（用户举的就是这一部）。
    #[test]
    fn r18_prefix_is_stripped_from_work_title() {
        let file = manga(r"E:\漫画\R18無自覚な幼馴染と興味本位でヤってみたら\[ENJI (源)] 無自覚な幼馴染と興味本位でヤってみたら2 [中国翻訳] [DL版].zip\[ENJI (源)] 無自覚な幼馴染と興味本位でヤってみたら2 [中国翻訳] [DL版].zip");
        assert_eq!(
            work_title_for(&file),
            "無自覚な幼馴染と興味本位でヤってみたら",
            "命名规范 0.2：R18 是内容标记，不该进书名"
        );
    }

    /// 各种写法都要剥；出现在中间的不许动；剥完为空时保留原文。
    #[test]
    fn r18_prefix_variants_are_handled() {
        assert_eq!(strip_r18_title_prefix("R18無自覚な"), "無自覚な");
        assert_eq!(strip_r18_title_prefix("R18-xxx"), "xxx");
        assert_eq!(strip_r18_title_prefix("R18_xxx"), "xxx");
        assert_eq!(strip_r18_title_prefix("R-18 xxx"), "xxx");
        // 源里会重复标：循环剥
        assert_eq!(strip_r18_title_prefix("R18-R18-xxx"), "xxx");
        // 中间的 R18 是标题内容，不能动
        assert_eq!(strip_r18_title_prefix("xxx R18 yyy"), "xxx R18 yyy");
        // 剥完什么都不剩 → 保留原文（宁可带标记，也不要空书名）
        assert_eq!(strip_r18_title_prefix("R18"), "R18");
    }

    // ---- 混装检测（规范 0.5）------------------------------------------------

    /// 身份标注取的是**第一个不是版本标记**的方括号。
    #[test]
    fn content_tag_skips_edition_markers() {
        assert_eq!(
            content_tag_of("[ENJI (源)] …たら2 [中国翻訳] [DL版].cbz").as_deref(),
            Some("ENJI (源)")
        );
        // 版本标记在前面时要跳过它继续找
        assert_eq!(
            content_tag_of("[中国翻訳] [ENJI (源)] たら2.cbz").as_deref(),
            Some("ENJI (源)")
        );
        // 只有版本标记 → 没有身份标注（不能拿它当"社团"去比）
        assert_eq!(content_tag_of("[中国翻訳] [DL版] たら2.cbz"), None);
        assert_eq!(content_tag_of("[無修正] xxx.cbz"), None);
        // 不以方括号开头、或没闭合 → None
        assert_eq!(content_tag_of("第1话.cbz"), None);
        assert_eq!(content_tag_of("[没闭合 xxx.cbz"), None);
    }

    /// 现场：一个文件夹里混进了另一部作品 → 必须能看出来。
    #[test]
    fn mixed_content_is_detected_when_circle_tags_differ() {
        let names = vec![
            "[ENJI (源)] …たら2 [中国翻訳] [DL版].zip".to_string(),
            "[ENJI (源)] …たら3 [中国翻訳] [DL版].zip".to_string(),
            "[よふかしのへや (夜な夜な)] 来做一场「世界终焉的爱」吧 [中国翻訳].zip".to_string(),
        ];
        let report = detect_mixed_content(&names);
        assert!(report.is_mixed(), "两个不同的社团标注 = 可疑");
        assert_eq!(report.total_files, 3);
        assert_eq!(report.tagged_files, 3);
        assert_eq!(report.tags.len(), 2);
        // 按文件数降序：ENJI 两条排前面
        assert_eq!(report.tags[0].tag, "ENJI (源)");
        assert_eq!(report.tags[0].files.len(), 2);
        assert_eq!(report.tags[1].files.len(), 1);
        assert_eq!(report.dominant().map(|tag| tag.tag.as_str()), Some("ENJI (源)"));
    }

    /// 同一个社团的一批文件 → 不报（宁可不报，也别天天误报）
    #[test]
    fn consistent_circle_tags_are_not_mixed() {
        let names = vec![
            "[ENJI (源)] …たら2.zip".to_string(),
            "[ENJI (源)] …たら3.zip".to_string(),
            // 大小写/空格写法不同也当成同一个
            "[enji  (源)] …たら4.zip".to_string(),
        ];
        let report = detect_mixed_content(&names);
        assert!(!report.is_mixed(), "只有一个社团：{:?}", report.tags);
        assert_eq!(report.tags.len(), 1);
    }

    /// 没有任何标注的文件（普通命名）不参与判断，也不该报混装。
    #[test]
    fn untagged_files_are_ignored() {
        let names = vec![
            "全职猎人 第1卷.cbz".to_string(),
            "全职猎人 第2卷.cbz".to_string(),
        ];
        let report = detect_mixed_content(&names);
        assert!(!report.is_mixed());
        assert_eq!(report.tagged_files, 0);
    }

    /// 杂志那种"每期不同作者"的形态：仍然会报（但调用方只提示、不自动拆）。
    ///
    /// 这条测试钉的是**行为边界**：检测本身不区分"杂志"和"混装"，
    /// 因为分辨责任在用户 —— `COMIC BAVEL` 就是天然多作者。
    #[test]
    fn magazine_style_multi_circle_is_reported_but_not_split() {
        let names = vec![
            "[社团A] COMIC BAVEL 2019年6月号.zip".to_string(),
            "[社团B] COMIC BAVEL 2019年7月号.zip".to_string(),
        ];
        let report = detect_mixed_content(&names);
        assert!(report.is_mixed(), "不同社团仍然要报出来");
        // 但检测函数本身不产生"拆分"结果 —— 它只返回分布，处置权在调用方
        assert_eq!(report.tags.len(), 2);
    }
}
