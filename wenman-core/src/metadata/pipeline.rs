//! **元数据检索的新管线** —— 分级早退，替代原来"15 个源并跑再仲裁"的做法。
//!
//! # 为什么要重写
//!
//! 旧逻辑（`lookup` + `adopt_candidate` 那一套）是**广撒网再仲裁**：
//! 15 个源全跑一遍、每源再试最多 3 个变体、收集回来的候选过页数闸门 → 页数加分 →
//! 别名抬分 → 三条采纳链。实测结果两头都不讨好：
//!
//! | 症状 | 实测证据 |
//! |---|---|
//! | **慢** | 一次补全要几十秒（15 源 × 每源多次网络往返） |
//! | **该找到的找不到** | work 204「亚人」：bangumi 明明有 `id=68451 亜人/亚人`，但旧逻辑返回的 12 条全是**插画技法书**（标题含「亜人」二字），真条目一条都没进来，12 条并列 0.900 → 判"说不清" → 一条不采纳 |
//! | **选错源** | work 208：bangumi 和 anilist 并列 0.900，系统按"字段丰富度"选了 anilist 的**罗马音**标题，把日文原名丢了 |
//! | **搜索串脏** | work 195~199：查询串末尾混进 `.zip` → `候选 0 条` |
//!
//! # 新逻辑（用户定的方向）
//!
//! > 只要能在 bangumi 找到名字**完全一模一样**的，就可以完全信任它。
//!
//! 分级 + 早退：
//!
//! ```text
//! ① 派生查询串（纯本地，零网络）
//! ② 分级 1「完全一致闸门」：按类别给该类别**最权威的源**，每串查 1 次
//!    命中归一化完全一致 → 立刻采纳、结束
//! ③ 第一批源：完全一致闸门，命中即返回
//! ④ 第二批源：第一批全空时才问
//! ⑤ 模糊匹配（阈值 0.95，收得很紧）
//! ⑥ 都没命中：老实留空让人工挑
//! ```
//!
//! **实测（2026-10-15）**：走代理时，`亚人` 在 ② 一次命中 `id=68451`，**约 2 秒**，
//! 连跑 3 次稳定；旧逻辑跑同样一个作品要几十秒而且拿不到。
//!
//! # 与旧逻辑的关系
//!
//! 旧代码**保留不删**：新管线跑通、验证过测试集之后再清理。
//! 这样随时能回退，也让"新旧对比"变成可复现的实验。
//!
//! # 一个必须记住的网络事实
//!
//! `api.bgm.tv` 从 Rust **直连会超时**（实测 25 秒无响应），
//! 而 PowerShell 能通（它走系统代理）。所以 `proxy` 必须一路传下来，
//! 探针默认直连也是错的 —— 这是排查"为什么是 0 条"时最容易看走眼的地方。

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::Result;
use regex::Regex;
use serde::Serialize;

use super::{
    search_anilist, search_bangumi, search_bangumi_legacy_exact, search_dlsite, search_ehentai,
    search_jikan, search_mangadex, search_nhentai, MetadataCandidate, MetadataQuery,
};
use crate::local_metadata::looks_adult;

/// 一次补全的结果。
#[derive(Debug, Clone, Serialize)]
pub struct PipelineOutcome {
    /// 最终采纳的候选；`None` = 没有可信命中。
    pub adopted: Option<MetadataCandidate>,
    /// 采纳走的是哪一条路（写日志用）。
    pub via: String,
    /// 本次实际用过的查询串。
    pub tried_titles: Vec<String>,
    /// 所有候选（含没采纳的），按分数降序。前端候选面板用。
    pub candidates: Vec<MetadataCandidate>,
    /// 每一阶段的耗时，毫秒。
    pub stage_ms: Vec<(String, u128)>,
    /// 整轮总耗时，毫秒。
    pub total_ms: u128,
    /// **每一次实际发出的查询**：`源 · 查询串 · 结果`。
    ///
    /// 用来回答"为什么这个明明有却找不到" —— 不看这个就只能猜。
    /// 实测靠它定位过好几次问题（查询串带 `.zip`、源被超时掐死、走错分级）。
    pub attempts: Vec<String>,
    /// 给用户看的说明。
    pub note: String,
}

/// 搜索用的查询上下文。
pub struct PipelineRequest<'a> {
    pub title: &'a str,
    pub author: Option<&'a str>,
    /// `manga` / `novel`
    pub category: &'a str,
    pub proxy: Option<String>,
    pub bangumi_token: Option<String>,
    /// 允许成人向商店源（用户开关）。
    pub enable_adult_stores: bool,
    /// 已经知道是 R18（库里标记或标题标记）。
    pub nsfw_hint: bool,
    /// **原始素材名**（导入时的目录名/文件名）。
    ///
    /// 用途：判断用户**有没有显式标过 R18**。实测用户的习惯就是
    /// "本子我会在文件夹名前面加 `R18-`"，所以这个串上带标记 ⇒ 这本值得多等；
    /// 不带 ⇒ 走快路径、不为了它等慢源。
    ///
    /// 为什么不直接用 `title`：`title` 可能已经被元数据覆盖过
    /// （实测 work 208 从「R18無自覚な幼馴染と…」变成了罗马音标题，
    /// 用户标的 R18 就跟着没了）。原始素材名才保留着用户的意图。
    pub raw_title: Option<&'a str>,
    /// 库里**已经存着的干净标题**（可选）。
    ///
    /// # 为什么要它（全量测试发现的真问题，2026-10-15）
    ///
    /// `raw_title` 是**用户下载时的文件名**，`title` 是**库里已清洗过的好标题**。
    /// 两者各有优势，只用一个会漏：
    ///
    /// ```text
    /// work 202  库标题 = "Educating My Former Loner Friend Who's Now a Top-Tier Gyaru"
    ///           源名   = "[きょくちょ局 (きょくちょ)] カースト最上位ギャルが元陰キャの幼馴染だったので教育する …"
    ///           → 只搜源名：anilist 上的英文条目搜不到（实测，批量跑就是这条失败）
    ///           → 只搜库标题：**1 次查询就命中**（anilist id=215054，单独跑验证过）
    /// ```
    ///
    /// 所以**两个都搜**，顺序是"源名派生串优先、干净标题紧随"。
    /// 源名更贴近用户意图，但干净标题是从检索结果里验证过的，命中率更稳。
    pub clean_title: Option<&'a str>,
}

impl PipelineRequest<'_> {
    /// 用户**显式**标过 R18 吗（原始素材名里有 R18 / 成人 之类标记）？
    ///
    /// 这决定了走哪条**路由分支**（R18 源 / 普通源 / 小说源）：
    /// e-hentai / nhentai 一次查询要 8~10 秒，给不给它这个时间，
    /// 就看用户有没有表达过"这是本子"。
    fn shows_explicit_adult(&self) -> bool {
        let candidates = [self.raw_title, Some(self.title)];
        candidates
            .into_iter()
            .flatten()
            .any(|value| !value.is_empty() && looks_adult(value))
    }
}

/// 一个搜索阶段的耗时与命中数。
#[derive(Debug, Default, Clone)]
struct StageReport {
    name: String,
    queries: usize,
    hits: usize,
    /// 请求彻底失败（含重试后仍失败）的次数。**非 0 说明网络问题，不是"没收录"。**
    failures: usize,
    adopted_here: bool,
    ms: u128,
}

impl StageReport {
    /// 给报告用的描述：把"失败次数"单独写出来。
    ///
    /// 这一点很关键 —— 用户之前看到"找不到"时无法区分
    /// "源里真的没有"和"网络把请求吃掉了"，两种情况要做的事完全不同。
    fn describe(&self) -> String {
        let mut text = format!("{}（{} 次查询 / {} 条命中", self.name, self.queries, self.hits);
        if self.adopted_here {
            text.push_str(" / 在此采纳");
        }
        if self.failures > 0 {
            text.push_str(&format!(" / ⚠️ {} 次请求失败", self.failures));
        }
        text.push('）');
        text
    }
}

/// 派生查询串：从作品名 / 源文件名里去掉各种"不是作品名的一部分"的东西。
///
/// 这一步**纯本地、零网络成本**，所以宁可多派生几个也无所谓 ——
/// 后面「完全一致闸门」会把不合适的全部挡掉。
///
/// ## 实现方式：链式清洗，每一步都从**上一步的结果**继续
///
/// ⚠️ 第一版是"每一步都拿原始串重新清洗"，于是出了两个真 bug（被单测抓到）：
///
/// | bug | 现象 |
/// |---|---|
/// | 剥扩展名算在独立的局部变量里，后续步骤却用原始串 | `…[DL版].zip` 的 `.zip` 一直留着 |
/// | `R18-` 只在**字符串开头**剥 | `COMIC BAVEL … .zip` 那条派生出 `R18-…`，因为 R18 在剥之后才露到开头 |
///
/// 现在改成一条链：每一步都在上一步的产物上继续，并把每一步的中间结果都收进候选。
///
/// ## 每一步对应的真实坑
///
/// * **剥扩展名**：work 195~199 的查询串末尾带着 `.zip`（双层同名压缩包的外壳）
///   → `候选 0 条`。
/// * **剥 `[中国翻訳] [DL版] [無修正]`**：汉化组/版本标注，不是标题的一部分。
/// * **剥 `(きょくちょ局)`**：社团/画师标注。
/// * **剥 `R18-`**：实测源目录名长这样（`R18-COMIC BAVEL 2019年4月号 …`），
///   检索源里不会带这个前缀。**必须循环剥**，且要在剥掉括号之后再试一遍
///   —— 前缀可能因为前面的剥离才露到开头。
/// * **简体/繁体变换**：对链上每个干净形态都做，不是只对原串。
///   对原串做等于没做 —— 原串是「[中国翻訳] [無修正]」，转简体只会得到
///   「[中国翻译] [无修正]」，搜出来一样少。
pub fn derive_queries(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    push_unique(&mut out, raw);

    // ① 剥扩展名（`.zip` / `.cbz` …）
    let mut current = raw.trim().to_string();
    let lower = current.to_lowercase();
    for ext in [".zip", ".cbz", ".cbr", ".rar", ".7z", ".epub", ".pdf", ".txt"] {
        if lower.ends_with(ext) {
            current.truncate(current.len() - ext.len());
            current = current.trim().to_string();
            break;
        }
    }
    push_unique(&mut out, &current);
    let after_ext = current.clone();

    // ①.⑤ **剥检索源自己的 ID 前缀**（`nhentai-506198 - …` / `e-hentai-3324994 - …`）。
    //
    // ## 为什么必须有（全量测试抓到的真 bug，2026-10-15）
    //
    // 用户的素材名里经常带着"是从哪个源下的 + 它的 ID"（下载工具留下的）。
    // 实测 work 185 的源素材名：
    // ```text
    // R18-nhentai-506198 - [Mashiro Shirako] Kanojo Face - 女友的真實樣貌 [Chinese] [Decensored] [Digital]
    // ```
    // `derive_queries` 原来派生出的是：
    // ```text
    // ["nhentai-506198 - Kanojo Face - 女友的真實樣貌", …]
    //       ↑ 这个 ID 前缀原样发出去了
    // ```
    // 结果 **e-hentai/bangumi/… 全部 0 条**（谁的标题里都不会有 `nhentai-506198`）。
    // 而拿干净的 `女友的真實樣貌` 去查，**1 次查询就命中 bangumi id=454546**。
    //
    // 这是我之前只用「亚人」一个案例验证时完全没发现的问题 ——
    // 全量跑 20 部才暴露出来（9 部已完整的作品里丢了 5 部）。
    //
    // 剥完还要**顺手剥掉紧跟的分隔符**（`nhentai-506198 - Kanojo Face`
    // 剥完是 `- Kanojo Face`，那个 `-` 也得去掉），否则同样搜不到。
    current = strip_source_id_prefix(&strip_r18_prefix(&after_ext));
    push_unique(&mut out, &current);
    let after_source_id = current.clone();

    // ② 剥方括号标注（`[中国翻訳] [DL版]`）——链式，从 after_source_id 继续
    let mut no_brackets = after_source_id.clone();
    for (open, close) in [('[', ']'), ('【', '】')] {
        no_brackets = strip_brackets(&no_brackets, open, close);
    }
    push_unique(&mut out, &no_brackets);

    // ③ 剥圆括号（`(きょくちょ局)`）+ 循环剥 `R18-` 前缀
    let mut cleaned = no_brackets.clone();
    for (open, close) in [('(', ')'), ('（', '）')] {
        cleaned = strip_brackets(&cleaned, open, close);
    }
    cleaned = strip_r18_prefix(&cleaned);
    push_unique(&mut out, &cleaned);

    // ④ 也试试"剥 R18 + 剥源 ID、但保留括号"的形态
    //    （有些源的标题里本来就带社团名，剥了反而搜不到）
    let with_brackets = strip_source_id_prefix(&strip_r18_prefix(&after_ext));
    push_unique(&mut out, &with_brackets);

    // ⑤ 简体 / 繁体变换 —— 对链上每个形态都做
    let snapshot = out.clone();
    for seed in snapshot {
        push_unique(&mut out, &crate::zh::to_simplified(&seed));
        push_unique(&mut out, &crate::zh::to_traditional(&seed));
    }

    // 只保留有意义的：至少 2 个字，且不能只剩数字/标点
    out.retain(|value| {
        let kept: String = value.chars().filter(|ch| ch.is_alphanumeric()).collect();
        kept.chars().count() >= 2 && !kept.chars().all(|ch| ch.is_ascii_digit())
    });

    // ⚠️ **顺序就是性能**。第一版按派生顺序排、又对所有串一律全试，
    // 实测一个作品要 48~73 秒（10~12 次查询 × 每次几秒，且不早退）。
    //
    // 排名按"干净程度"，四条硬性惩罚（都是实测踩出来的）：
    //
    // | 惩罚 | 原因 |
    // |---|---|
    // | 带 `[中国翻訳] [DL版]` 这类标注 | 任何源都几乎必然 0 条 |
    // | 带 `(きょくちょ局)` 这类社团括号 | 同上 |
    // | **以 `R18` / `R-18` 开头** | 检索源里不会带这个前缀（实测一加它就 0 条） |
    // | **带检索源 ID**（`nhentai-506198`） | 同上，谁的标题里都不会有这段 |
    // | 串太长 | 长串 = 信息太多 = 精确命中率低 |
    //
    // 实测反例（修之前）：R18 作品的查询顺序是
    // `["ハレンチ教育", "R18- ハレンチ教育", "[きょくちょ局 (きょくちょ)] ハレンチ教育…"]`
    // —— 第二个和第三个是**必然空手**的，却排在"简繁变体"前面浪费次数。
    // 现在 `R18- …`、带括号串、带源 ID 串都被压到后面。
    out.sort_by_key(|value| {
        let brackets = value
            .matches(['[', ']', '【', '】', '(', ')', '（', '）'])
            .count();
        let r18_leading = {
            let head = value.trim_start().to_ascii_lowercase();
            head.starts_with("r18") || head.starts_with("r-18")
        };
        // 带"检索源 + ID"（`nhentai-506198`）的串永远搜不到，重罚到底。
        // 用 `is_match`（**不锚定**）—— 前缀可能被 `R18-` 挡在后面
        // （`R18-nhentai-506198 - …`），锚定 `^` 就漏判了。
        let source_id = SOURCE_ID_ANYWHERE.is_match(value);
        let length = value.chars().count();
        (length as u64)
            + (brackets as u64) * 200
            + if r18_leading { 100 } else { 0 }
            + if source_id { 1500 } else { 0 }
    });

    // 去重后再截断：5 个够用 —— 再多只是把"注定 0 条"的串也发出去。
    out.truncate(5);
    out
}

/// 循环剥掉开头的"检索源 + 它的 ID"前缀（`nhentai-506198 - …`）。
///
/// # 真实素材（work 185）
///
/// ```text
/// R18-nhentai-506198 - [Mashiro Shirako] Kanojo Face - 女友的真實樣貌 [Chinese] [Decensored] [Digital]
/// ```
///
/// 用户用下载工具从 nhentai 抓的，工具把"源名 + ID"写进了文件名。
///
/// # 为什么必须剥
///
/// 实测：不剥的话派生出的查询串是
/// `nhentai-506198 - Kanojo Face - 女友的真實樣貌`，发给任何源都是 **0 条**
/// —— 谁的标题里都不会有 `nhentai-506198` 这段。
/// 剥掉之后拿 `女友的真實樣貌` 去查，**1 次查询就命中 bangumi `id=454546`**。
///
/// # 规则
///
/// 1. 认已知源名（`nhentai` / `ehentai` / `e-hentai` / `exhentai` / `hentai` /
///    `bangumi` / `mangadex` / `dlsite` / `melonbooks` / `kobo`）；
/// 2. 后面必须跟 `-` / `_` / 空格 + 一串数字（**必须有数字** ——
///    否则 `e-hentaiの本` 这种正常标题会被误剥）；
/// 3. 剥完**循环**继续（`R18-nhentai-506198` 要剥两次），并剥掉紧跟的分隔符。
/// 「检索源 + ID」前缀的正则（**锚定开头**，用于剥除）。
///
/// ⚠️ 剥除用锚定的、排序用不锚定的 —— 两者需求不同：
/// `R18-nhentai-506198 - …` 里源 ID 不在开头（被 `R18-` 挡着），
/// 所以排序时不能用锚定版判断"这串带源 ID 吗"。
static SOURCE_ID_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!("^\\s*{SOURCE_ID_BODY}")).expect("source id regex")
});

/// 同一套规则但**不锚定**，用于排序时判断"这串里有没有源 ID"。
static SOURCE_ID_ANYWHERE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(SOURCE_ID_BODY).expect("source id anywhere regex"));

/// 源名 + 分隔符 + 数字。**必须有数字** —— 否则 `e-hentaiの本`
/// 这种正常标题会被误剥。
const SOURCE_ID_BODY: &str =
    r"(?i)(?:nhentai|e[\s\-_]?hentai|exhentai|hentai|bangumi|mangadex|dlsite|melonbooks|kobo)\s*[\-_ ]\s*\d+\b";

fn strip_source_id_prefix(text: &str) -> String {
    let mut current = text.trim().to_string();
    for _ in 0..3 {
        let Some(found) = SOURCE_ID_PREFIX.find(&current) else {
            break;
        };
        let rest = current[found.end()..].to_string();
        // 剥掉紧跟的分隔符（`nhentai-506198 - Kanojo Face` 剥完剩 `- Kanojo Face`）
        let rest = rest
            .trim_start()
            .trim_start_matches(['-', '–', '—', '~', '～', '_', ':', '：', '.', '。'])
            .trim_start()
            .to_string();
        if rest.is_empty() {
            break; // 剥成空就收工，别把整串剥没
        }
        current = rest;
    }
    current
}

/// 把"库里标题 + 原始素材名 + 干净标题"三种来源合成一张查询串表。
///
/// # 顺序（顺序就是命中率）
///
/// 1. **原始素材名**派生的串 —— 最贴近用户意图（`R18-nhentai-506198 - …` 这类
///    清洗后能直接命中）；
/// 2. **干净标题**派生的串 —— 从检索结果里验证过的名字，命中率最稳；
/// 3. 库里 `title` 本身（如果和上面两个都不同）。
///
/// # 为什么必须多来源（全量测试发现的，2026-10-15）
///
/// 只用 `raw_title`：work 202 的源名是日文长串，anilist 上的**英文条目搜不到**。
/// 只用库标题：work 185 的旧标题被覆盖过时就没救了。
/// 两个都搜，两边都能覆盖。
fn collect_queries(request: &PipelineRequest<'_>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push_all = |seed: &str| {
        for derived in derive_queries(seed) {
            if !out.iter().any(|existing| existing == &derived) {
                out.push(derived);
            }
        }
    };

    // ① 原始素材名（用户的真实命名）
    if let Some(raw) = request.raw_title.filter(|value| !value.trim().is_empty()) {
        push_all(raw);
    }
    // ② 库里已经存着的干净标题
    if let Some(clean) = request.clean_title.filter(|value| !value.trim().is_empty()) {
        push_all(clean);
    }
    // ③ `title`（调用方传的检索用标题，可能和上面两个都不同）
    push_all(request.title);

    out.truncate(MAX_TOTAL_QUERIES);
    out
}

/// 合成后的查询串总数上限。
///
/// 三个来源各派生 ~5 个，不设限会到 15 个 —— 那就是"每个源试 15 次"，
/// 实测一个作品要 50 秒以上。取 8：够覆盖"源名干净形态 + 库标题干净形态 +
/// 简繁变体"，同时把最坏情况压住。
///
/// ⚠️ 注意 [`exact_pass`] 里还有 `MAX_EXACT_QUERIES = 6` 这道每批上限，
/// 两者叠加才是真正的保险丝。
const MAX_TOTAL_QUERIES: usize = 8;

/// 剥掉开头的 `R18` 标记（`R18-` / `R18 ` / **`R18無自覚な…` 这种紧贴的也要剥**）。
///
/// ## 为什么必须处理"紧贴"这种形态
///
/// 用户的实际命名习惯是 `R18無自覚な幼馴染と興味本位でヤってみたら`
/// —— **`R18` 和标题之间没有分隔符**。第一版只匹配 `R18-` / `R18 ` / `R18_`
/// 这三种带分隔符的写法，于是这个前缀原样进了查询串：
///
/// ```text
/// 发出去的查询: "R18無自覚な幼馴染と興味本位でヤってみたら"  → bangumi 0 条、anilist 0 条
/// 去掉前缀之后: "無自覚な幼馴染と興味本位でヤってみたら"      → bangumi id=650570 一字不差 ✅
/// ```
///
/// 一条"明明源里有、却找不到"的典型故障，就是这一行差出来的。
///
/// ## 剥除规则
///
/// 用正则 `^R18` + 后面的可选分隔符，**循环剥**（`R18-R18-xxx` 真实出现过）：
/// * `R18-xxx`   → `xxx`
/// * `R18 xxx`   → `xxx`
/// * `R18xxx`    → `xxx`（紧贴）
fn strip_r18_prefix(text: &str) -> String {
    // `(?i)` 让大小写都匹配；`[\s\-_・:：.]*` 吃掉紧随其后的分隔符。
    // 只认开头的 `R18`：标题中间的 R18 是内容的一部分，不能动。
    static R18_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^\s*R18[\s\-_・:：.]*").expect("r18 prefix regex")
    });

    let mut current = text.trim().to_string();
    loop {
        let stripped = R18_PREFIX.replace(&current, "").trim().to_string();
        // 没变化（或剥成空）就收工 —— 别把整个标题剥没。
        if stripped == current || stripped.is_empty() {
            return current;
        }
        current = stripped;
    }
}

fn push_unique(out: &mut Vec<String>, value: &str) {
    let value = value.trim().to_string();
    if value.is_empty() || out.contains(&value) {
        return;
    }
    out.push(value);
}

/// 剥掉成对的括号及其内容（支持同一类括号嵌套）。
///
/// 只处理**一类**括号：剥离分四轮，`[]`、`【】`、`()`、`（）` 各一轮。
/// 不尝试同时识别四种 —— 真实素材里不会交叉嵌套（`[a(b]c)`），
/// 硬要处理反而把逻辑写成一团。
/// 剥掉成对的括号及其内容（`[中国翻訳]` / `(きょくちょ局)`）。
///
/// `pub` 是因为 [`crate::grouping`] 的排序也要用（剥掉尾部标注再取序号）。
pub fn strip_brackets(text: &str, open: char, close: char) -> String {
    let mut out = String::new();
    let mut depth = 0i32;
    for ch in text.chars() {
        if ch == open {
            depth += 1;
            continue;
        }
        if ch == close {
            depth = (depth - 1).max(0);
            continue;
        }
        if depth == 0 {
            out.push(ch);
        }
    }
    collapse_spaces(&out)
}

fn collapse_spaces(text: &str) -> String {
    let mut out = String::new();
    let mut last_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
            }
            last_space = true;
        } else {
            out.push(ch);
            last_space = false;
        }
    }
    out.trim().to_string()
}

/// 「完全一致闸门」：候选的任一个标题归一化后等于查询串归一化后的值。
///
/// 用 `super::candidate_title_variants`（标题 + `title_original` + `alt_titles`
/// 一起归一化），所以 `亜人` 能对上 `亚人`、`沒落貴族` 能对上 `没落贵族` ——
/// 这正是我们要的（用户说过：**名字一模一样就完全信任**）。
///
/// 复用同一个 helper 而不是自己拼标题列表，是为了和旧逻辑的"什么算同一个标题"
/// 保持同一口径 —— 两套口径不一致正是之前踩过的坑。
fn exact_label(candidate: &MetadataCandidate, wanted: &str) -> Option<&'static str> {
    if super::normalize_title(&candidate.title) == wanted {
        return Some("title");
    }
    if let Some(original) = &candidate.title_original {
        if !original.is_empty() && super::normalize_title(original) == wanted {
            return Some("title_original");
        }
    }
    if candidate
        .alt_titles
        .iter()
        .any(|alt| super::normalize_title(alt) == wanted)
    {
        return Some("alt_title");
    }
    None
}

/// 每个源的**覆盖能力**。决定"这类作品该不该问它"。
///
/// ## 为什么必须显式建模（用户的原话）
///
/// > 你对于不同的搜索渠道，要搜索不同的作品，有些作品在某些渠道肯定是搜不出来的，
/// > 例如 e-hentai 就是只有 R18，而 bangumi 则是啥都有等等，这个一定要理清楚，
/// > 别再做的和之前一样
///
/// 之前的做法是"**按速度分级**"：先问 bangumi/anilist，不行再问 mangadex，
/// 最后才问本子源。这有两个硬伤：
///
/// 1. **对同人志去搜 mangadex 是必然空手**。mangadex 只收普通向连载漫画，
///    同人志和杂志期刊在那里根本不存在 —— 那些查询纯属浪费（实测每部要 20 秒）。
/// 2. **对普通漫画去搜 e-hentai 既没用又危险**。e-hentai **只收 R18**，
///    查普通作品永远 0 条；更严重的是它的限流很凶 ——
///    实测（2026-10-15）我反复打它，**IP 被封 15 小时**：
///     `This IP address has been temporarily banned due to an excessive request rate`。
///
/// 所以判据不是"这个源好不好"，而是"**这个源里会不会有这类作品**"。
/// 表里的 `r18_only` / `adult_store` / `general` / `novel_only` 与
/// `PROVIDER_REGISTRY`（`metadata.rs`）里的标志一一对应，
/// 由 `examples/provider_matrix.py` 生成核对。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// **只收 R18**：`ehentai` / `nhentai`。
    /// 对非 R18 作品永远 0 条，**且打多了会被封 IP**，所以只在作品是 R18 时才问。
    R18Only,
    /// **成人向商店**：`dlsite` / `melonbooks`。
    /// 收 R18 的商业志 / 同人志售卖页；对普通向作品也会有点东西，
    /// 但命中率低，所以放在 R18 分支里当补充。
    AdultStore,
    /// **普通向**：`bangumi` / `mangadex` / `anilist` / `kobo` 等。
    /// 覆盖主流连载漫画，**对 R18 同人志基本搜不到**。
    General,
    /// **只管小说**：`google_books`。拿它搜漫画是纯浪费。
    NovelOnly,
}

/// 渠道覆盖矩阵：**一个源该不该被问**，看这张表。
///
/// 对应 `PROVIDER_REGISTRY`（`metadata.rs:1829-1980`）里的
/// `nsfw_only` / `adult_store` / `categories` 三个字段。
/// 新增源时**必须**在这里登记，否则 `source_kind` 会返回 `None` 并跳过它
/// —— 宁可漏问，也不要乱问（乱问会招封禁）。
fn source_kind(source: &str) -> Option<SourceKind> {
    match source {
        // 只收 R18（注册表 nsfw_only = true）
        "ehentai" | "nhentai" => Some(SourceKind::R18Only),
        // 成人向商店（注册表 adult_store = true）
        "dlsite" | "melonbooks" => Some(SourceKind::AdultStore),
        // 只管小说（注册表 categories 只有 novel）
        "google_books" => Some(SourceKind::NovelOnly),
        // 普通向主力 + 次要
        "bangumi" | "mangadex" | "anilist" | "jikan" | "kobo" | "mangaupdates"
        | "shikimori" | "kitsu" | "openlibrary" | "ndl" => Some(SourceKind::General),
        _ => None,
    }
}

/// 这部作品是 R18 吗 —— 决定走哪条分支。
///
/// 判据用**生产同一套**：库里的 `nsfw` 标记 **或** 标题/原始素材名里的 R18 字样
/// （`work_nsfw_hint` 的口径）。用户的实际习惯是"本子我会在文件夹名前加 R18"，
/// 所以原始素材名是很强的信号。
fn is_adult_work(request: &PipelineRequest<'_>) -> bool {
    request.nsfw_hint
        || looks_adult(request.title)
        || request
            .raw_title
            .map(looks_adult)
            .unwrap_or(false)
}

/// 按**作品类型**选源 —— 这是整个分流的入口。
///
/// 每个源只会出现在一条分支里，绝不做"拿 R18 源搜普通漫画"或
/// "拿普通源搜同人志"这种注定空手的组合。
///
/// 返回 `(第一批源, 第二批源)`：
/// 第一批是主力（有它基本就够了），第二批是补充（第一批全空时才问）。
fn route_sources(request: &PipelineRequest<'_>) -> (Vec<&'static str>, Vec<&'static str>) {
    let adult = is_adult_work(request);
    let novel = request.category == "novel";

    if adult {
        // R18 作品：**不问普通向源**。
        //
        // 理由：R18 同人志在 mangadex / jikan 上根本不存在，
        // 问它们是每部白花 20 秒；而 bangumi 偶尔有 R18 条目，
        // 但它排在第二位（先问专门收 R18 的），命中就早退。
        //
        // e-hentai 放第一：同人志覆盖最全，标题基本是原日文名，
        // 和我们的素材命名最容易对上。
        // P08-1 / META-06：成人商店（DLsite）必须显式 opt-in；默认关闭时只保留
        // R18 同人志源与 bangumi，不再偷偷把用户查询发往外部成人商店。
        let (primary, secondary) = if request.enable_adult_stores {
            (
                vec!["ehentai", "nhentai"],
                vec!["bangumi", "dlsite"],
            )
        } else {
            // 成人源默认关闭（D15）：R18 作品也只走普通源，用户显式开启后才调用成人商店/同人源。
            (vec!["bangumi"], Vec::new())
        };
        (primary, secondary)
    } else if novel {
        // 小说：bangumi 的中文条目最全；google_books 专收小说。
        // P08-1 / META-07：google_books 在 run_source_full 未实现，从路由移除，避免假失败噪声。
        (vec!["bangumi"], vec!["anilist"])
    } else {
        // 普通漫画：**不问 R18 源**（省时间，更重要的是避免被 e-hentai 封 IP）。
        (vec!["bangumi", "anilist"], vec!["mangadex"])
    }
}

/// 那些"该被问但实测不值得等"的源 —— 记在这里，避免后人又把它们加回来。
///
/// ## ⚠️ 只留能用得上的，砍掉会卡的
///
/// 实测（`source_stability`，2026-10-15）：
///
/// | 源 | 实测 |
/// |---|---|
/// | mangadex | **890ms**，3/3 成功 |
/// | jikan | **25011ms 后失败**，0/3 成功（`api.jikan.moe` 被墙） |
///
/// jikan 从候选里拿掉的原因不是"它不权威"，而是**它一次都没成功过**，
/// 却每次卡满 25 秒 —— 留在任何一条分支里都是纯亏。
///
/// 判据是"**它在当前网络下值不值得等**"，不是"这个源好不好"。
/// 以后接网络层时应该按"跑一次探测请求"动态判断，而不是写死。
#[allow(dead_code)]
const SOURCES_DROPPED_FOR_LATENCY: &[&str] = &["jikan"];

/// 跑一个源。返回的 `bool` 表示这次是否算"成功"（用来决定要不要继续）。
///
/// ## `bangumi` 在这条路上走**轻量**版本
///
/// `run_source` 里的 `"bangumi"` 默认用 [`search_bangumi_legacy_exact`] ——
/// 只发 1 个请求（0.9~1.9 秒），而 `search_bangumi` 要发 3+ 个串行请求（约 5.4 秒）。
/// 完全一致这一关不需要别名扩展，慢的那套留给 [`run_source_full`] 兜底。
fn run_source(
    agent: &ureq::Agent,
    source: &str,
    query: &MetadataQuery,
) -> Result<Vec<MetadataCandidate>> {
    match source {
        "bangumi" => search_bangumi_legacy_exact(agent, query),
        other => run_source_full(agent, other, query),
    }
}

/// 完整的源调度（含 bangumi 的 v0 + 别名扩展）。
fn run_source_full(
    agent: &ureq::Agent,
    source: &str,
    query: &MetadataQuery,
) -> Result<Vec<MetadataCandidate>> {
    match source {
        "bangumi" => search_bangumi(agent, query),
        "anilist" => search_anilist(agent, query),
        "jikan" => search_jikan(agent, query),
        "mangadex" => search_mangadex(agent, query),
        "dlsite" => search_dlsite(agent, query),
        "nhentai" => search_nhentai(agent, query),
        "ehentai" => search_ehentai(agent, query),
        other => Err(anyhow::anyhow!("未知的检索源: {other}")),
    }
}

/// 一次查询的结果 —— **区分"请求失败"和"成功但没结果"**。
///
/// ⚠️ 这两者混为一谈是旧逻辑最隐蔽的 bug，也是"找不全"的一个根因。
///
/// 实测（2026-10-15）：同一部作品连跑 3 次新管线，**1 次失败、2 次成功** ——
/// 因为代理会**间歇性卡住**。卡住时 `run_source` 返回 `Err`，
/// 如果按"没结果"处理，那一轮就静默变成"未采纳"，
/// 用户看到的就是"有时找得到、有时找不到"，而且**没有任何提示**。
///
/// 现在把失败计数单独报出来：失败太多时明确说"网络问题，不是没收录"。
enum QueryOutcome {
    Found(Vec<MetadataCandidate>),
    Empty,
    Failed(String),
}

/// 带重试地跑一个源。
///
/// 重试是必要的：实测代理会间歇性卡住，同一个请求重发一次通常就过了。
/// 只重试 1 次（共 2 次尝试）—— 再多就把"网络真断了"的情况也拖成几十秒。
fn run_source_with_retry(
    agent: &ureq::Agent,
    source: &str,
    query: &MetadataQuery,
) -> QueryOutcome {
    run_with_retry(agent, source, query, run_source)
}

/// 用**完整**源调度（含 bangumi 的 v0 + 别名扩展）。
/// 模糊匹配那一关用这个 —— 它只在前面全空时才跑，可以接受慢一点。
fn run_source_full_with_retry(
    agent: &ureq::Agent,
    source: &str,
    query: &MetadataQuery,
) -> QueryOutcome {
    run_with_retry(agent, source, query, run_source_full)
}

fn run_with_retry(
    agent: &ureq::Agent,
    source: &str,
    query: &MetadataQuery,
    dispatcher: fn(&ureq::Agent, &str, &MetadataQuery) -> Result<Vec<MetadataCandidate>>,
) -> QueryOutcome {
    let mut last_error = String::new();
    for attempt in 0..2 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(250));
        }
        match dispatcher(agent, source, query) {
            Ok(found) if !found.is_empty() => return QueryOutcome::Found(found),
            Ok(_) => return QueryOutcome::Empty,
            Err(error) => last_error = format!("{error:#}"),
        }
    }
    QueryOutcome::Failed(last_error)
}

/// 造一个查询对象。`title` 每轮都会换，其余字段照抄。
fn make_query(request: &PipelineRequest<'_>, title: &str) -> MetadataQuery {
    MetadataQuery {
        title: title.to_string(),
        author: request.author.map(str::to_string),
        category: request.category.to_string(),
        volume: None,
        language: Some("zh".to_string()),
        bangumi_token: request.bangumi_token.clone(),
        proxy: request.proxy.clone(),
        enable_adult_stores: request.enable_adult_stores,
        nsfw_hint: request.nsfw_hint,
        force: false,
    }
}

/// 建 HTTP agent。`timeout` 是**整条请求**的超时：源卡住时不至于把整轮拖死。
fn build_agent(request: &PipelineRequest<'_>, timeout: Duration) -> Result<ureq::Agent> {
    let mut builder = ureq::AgentBuilder::new()
        .timeout(timeout)
        .user_agent("Wenman/0.1 (+https://github.com/wenman)");
    if let Some(proxy) = request.proxy.as_deref().filter(|p| !p.is_empty()) {
        if let Ok(proxy) = ureq::Proxy::new(proxy) {
            builder = builder.proxy(proxy);
        }
    }
    Ok(builder.build())
}

/// 单次「完全一致闸门」最多发几次查询。
///
/// 这个数字直接决定最坏情况的耗时。第一版没有任何上限，一个作品要发 20+ 次
/// （2 个源 × 5 个串 × 2 条路径），实测 48~73 秒 —— 用户说的
/// "不该这么慢"就是这个。
///
/// 取 6：够覆盖"干净串 + 简繁两种 + 一个兜底"。
/// 真正决定速度的是**顺序**（干净的串排前面，见 [`derive_queries`]），
/// 上限只是保险丝。
const MAX_EXACT_QUERIES: usize = 6;

/// 单个 HTTP 请求的超时。
///
/// ## ⚠️ 这个值差点被我设错，害死 e-hentai
///
/// 第一版设 **5 秒**，理由是"bangumi/anilist 正常 1~3 秒"。
/// 但用 `source_stability` 实测各源**真实**耗时后打脸：
///
/// | 源 | 平均 | 最慢 |
/// |---|---|---|
/// | anilist | 2.2s | 4.3s |
/// | bangumi | 7.0s | 13.5s |
/// | **e-hentai** | **8.7s** | 9.6s |
/// | **nhentai** | **9.8s** | 12.5s |
///
/// 5 秒超时会把 e-hentai / nhentai 的**每一次**请求都掐断 ——
/// 表面上表现为"这个源没结果"，实际上是超时，而调用方只看到空结果。
/// 这正解释了"单跑成功、批量失败"的怪象：单跑时运气好没被掐。
///
/// 现在取 15 秒：覆盖所有源的最慢实测值（12.5s）再留余量。
/// 代价是最坏情况变慢，但**准确 > 快** —— 用户宁可多等几秒也不要"找不到"。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// 单个源的**时间预算**。超过就换下一个源。
///
/// 为什么必须有：最坏情况是"所有源都不收录"（用户库里有一批同人志/杂志期刊
/// 就是这个情况），这时没有任何早退机会，只能靠预算兜底。
///
/// 取 20 秒：e-hentai / nhentai 实测一次查询要 8~10 秒（它们会自己加检索词、
/// 逐条取详情），给 10 秒会把它们掐死 —— 这个错我犯过一次，见 [`REQUEST_TIMEOUT`]。
const SOURCE_TIME_BUDGET: Duration = Duration::from_secs(20);

/// 模糊匹配阶段最多问几个源 / 每个源几个查询串。
///
/// 只在"完全一致全落空"时才跑，所以宁可少问：
/// 多问不会变准（模糊匹配本来就容易错配），只会变慢。
const MAX_FUZZY_SOURCES: usize = 2;
const MAX_FUZZY_QUERIES: usize = 2;

/// **只收 R18 的源**（e-hentai / nhentai）每个最多试几个查询串。
///
/// 取 3：干净作品名 + 简繁两种写法，已经覆盖了它们能命中的全部情况。
/// 再往后都是"带 `[中国翻訳] [DL版]` 这种标注的长串"，必然 0 条。
///
/// ⚠️ 这条限制不只是为了快 —— 更是为了**不被封**：
/// 实测（2026-10-15）反复打 e-hentai 后，IP 被临时封禁 15 小时
/// （`This IP address has been temporarily banned due to an excessive request rate`）。
/// 对这两个源，每多发一个注定空手的查询，都是在消耗配额。
const MAX_QUERIES_PER_R18_SOURCE: usize = 3;

/// 模糊匹配的采纳线。
///
/// 卡 0.95 是故意的：完全一致已经给 1.0 并早退，能落到这个区间的
/// 只剩"写法不同但确实是同一部"的情况。低于它宁可留空让人工挑 ——
/// 旧逻辑 0.85 + "并列就放弃"两头不落好（亚人 12 条并列 0.900 整部丢元数据）。
const FUZZY_ADOPT_THRESHOLD: f32 = 0.95;

/// Wikidata 最多贡献几个别名。
///
/// 取 8：实测别名最多的是《全职猎人》（16 条，含 `HXH`、`H×H` 这种短缩写），
/// 但短缩写拿去做**精确匹配**只会引入噪声（`HXH` 可能命中别的条目）。
/// 8 条覆盖了"中文/日文/罗马字/英文"四种主要写法。
const WIKIDATA_MAX_ALIASES: usize = 8;

/// 这个源还值不值得继续查。
fn within_budget(started: Instant, budget: Duration) -> bool {
    started.elapsed() < budget
}

/// 「完全一致闸门」：对给定的源逐个查，命中归一化完全一致就立刻返回。
///
/// 返回 `(候选, 走的哪条路, 阶段报告)`。
///
/// `sources` 由 [`route_sources`] 按**作品类型**给出 —— 这里不判断"该问谁"，
/// 只负责"问了、判等、早退"。
fn exact_pass(
    agent: &ureq::Agent,
    request: &PipelineRequest<'_>,
    queries: &[String],
    sources: &[&str],
    budget: &mut usize,
    attempts: &mut Vec<String>,
    pass_label: &str,
) -> (Option<(MetadataCandidate, String)>, StageReport, Vec<MetadataCandidate>) {
    let mut stage = StageReport {
        name: format!("{pass_label}·完全一致"),
        ..Default::default()
    };
    let started = Instant::now();
    let mut collected: Vec<MetadataCandidate> = Vec::new();

    'source: for source in sources {
        let source = *source;
        // **只收 R18 的源**（e-hentai / nhentai）限制试几个串。
        //
        // 为什么单独限制：这两家一次查询要 8~10 秒，而且**打多了会封 IP**
        // （实测被封 15 小时）。派生串里第 4、5 个基本是"带一堆标注的长串"，
        // 任何源都搜不出来 —— 拿它们去打 e-hentai 是纯粹的封禁风险。
        let per_source_cap = match source_kind(source) {
            Some(SourceKind::R18Only) => MAX_QUERIES_PER_R18_SOURCE,
            _ => queries.len(),
        };
        for title in queries.iter().take(per_source_cap) {
            if *budget == 0 {
                break 'source;
            }
            // 这个源已经花掉太多时间 → 换下一个源（或交给后面的分支）
            if !within_budget(started, SOURCE_TIME_BUDGET) {
                attempts.push(format!("{pass_label} {source} → 超时跳过"));
                break 'source;
            }
            *budget -= 1;
            stage.queries += 1;

            let query = make_query(request, title);
            let mut found = match run_source_with_retry(agent, source, &query) {
                QueryOutcome::Found(found) => found,
                QueryOutcome::Empty => Vec::new(),
                QueryOutcome::Failed(error) => {
                    // 请求彻底失败 —— 单独计数，**不要**当成"没结果"。
                    stage.failures += 1;
                    attempts.push(format!("{pass_label} {source} {title:?} → 请求失败"));
                    if !error.is_empty() {
                        eprintln!("[pipeline] {source} 查询 {title:?} 失败: {error}");
                    }
                    continue;
                }
            };

            // ⚠️ **必须在这里给候选算分**，否则下面所有阈值都是空转。
            //
            // 新管线造候选时 `MetadataCandidate::new` 默认 `score = 0.0`、
            // `match_kind = "fuzzy"`，而 `score_found` 之前**只在旧引擎里被调用**
            // （`metadata.rs` 旧 provider 运行器）。后果有两个，都是实测的：
            //   ① 候选表里全是 0 分 —— work 218 的 971 条里有 106 条 `score = 0`
            //      且全部属于它，另外 19 部一条都没有；
            //   ② `FUZZY_ADOPT_THRESHOLD`（`best.score >= 0.95`）因为分数恒为 0.0
            //      而**从来没成立过**，模糊那一遍是死代码。
            //
            // 打分只影响"选哪条 / 排序给人看"，不影响上面 `exact_label` 的判等。
            super::score_found(&query, &mut found);

            // ⭐ **有结果就立刻判"完全一致"**，然后才决定要不要继续。
            // 第一版是把所有串都跑完再判，等于白白多用几倍时间。
            if !found.is_empty() {
                let wanted = super::normalize_title(title);
                // 先找出命中项（clone 出来），避免后面 move `found` 时还借着它。
                let hit = found
                    .iter()
                    .find_map(|candidate| {
                        exact_label(candidate, &wanted)
                            .map(|hit_kind| (candidate.clone(), hit_kind))
                    });
                if let Some((candidate, hit_kind)) = hit {
                    stage.hits += found.len();
                    stage.adopted_here = true;
                    stage.ms = started.elapsed().as_millis();
                    attempts.push(format!(
                        "{pass_label} {source} {title:?} → {} 条，完全一致({hit_kind})",
                        found.len()
                    ));
                    collected.extend(found);
                    return (
                        Some((
                            candidate,
                            format!("{source}·完全一致({hit_kind}) ← {title:?}"),
                        )),
                        stage,
                        collected,
                    );
                }
                attempts.push(format!(
                    "{pass_label} {source} {title:?} → {} 条，无可信命中",
                    found.len()
                ));
            } else {
                attempts.push(format!("{pass_label} {source} {title:?} → 空"));
            }
            stage.hits += found.len();
            collected.extend(found);
        }
    }

    stage.ms = started.elapsed().as_millis();
    (None, stage, collected)
}
/// 单个源的**裸**查询结果 —— 给诊断工具用，不带任何分级/重试逻辑。
///
/// 为什么需要它：调"源到底稳不稳"时必须只打一个源、只发一次请求，
/// 否则分不清"是这个源抽风"还是"整轮网络有问题"。用 `lookup()` 会把 15 个源
/// 全跑一遍（几十秒），既慢又看不出单个源的行为。
#[derive(Debug, Clone)]
pub enum SingleQueryOutcome {
    /// 有结果。
    Found(Vec<MetadataCandidate>),
    /// 请求成功但一条都没有。
    Empty,
    /// 请求失败（含超时）。
    Failed(String),
}

/// 只查一个源、只发一次请求，不做重试。
pub fn query_single_source(
    source: &str,
    title: &str,
    category: &str,
    proxy: Option<String>,
    nsfw_hint: bool,
    enable_adult_stores: bool,
    timeout: Duration,
) -> SingleQueryOutcome {
    let request = PipelineRequest {
        title,
        author: None,
        category,
        proxy,
        bangumi_token: None,
        enable_adult_stores,
        nsfw_hint,
        // 诊断工具不走路由分流，沿用 title 即可
        raw_title: Some(title),
        clean_title: None,
    };
    let Ok(agent) = build_agent(&request, timeout) else {
        return SingleQueryOutcome::Failed("建 agent 失败".to_string());
    };
    let query = make_query(&request, title);
    match run_source_full(&agent, source, &query) {
        Ok(found) if found.is_empty() => SingleQueryOutcome::Empty,
        Ok(found) => SingleQueryOutcome::Found(found),
        Err(error) => SingleQueryOutcome::Failed(format!("{error:#}")),
    }
}

/// 跑新管线。**这是唯一入口。**
///
/// # 流程（按**作品类型**分流，不是按速度分级）
///
/// ```text
/// ① 派生查询串（本地、零网络）
/// ② 判定作品类型：R18 / 小说 / 普通漫画  →  选**该问的源**
/// ③ 第一批源：完全一致闸门，命中即返回
/// ④ 第二批源：第一批全空时才问，同样先判完全一致
/// ⑤ 模糊匹配（门槛 0.95，收得很紧）
/// ⑥ 都没命中：老实留空，把候选交给人挑
/// ```
///
/// 核心是 ②：**每个源只会被问到"它可能收录的那类作品"**。
/// 拿 R18 源搜普通漫画、或拿普通源搜同人志，都是必然空手 ——
/// 前者还会招致 e-hentai 封 IP（实测被封 15 小时）。
pub fn enrich(request: &PipelineRequest<'_>) -> Result<PipelineOutcome> {
    let overall = Instant::now();
    let agent = build_agent(request, REQUEST_TIMEOUT)?;

    let queries = collect_queries(request);
    let mut stages: Vec<StageReport> = Vec::new();
    let mut all: Vec<MetadataCandidate> = Vec::new();
    let mut attempts: Vec<String> = Vec::new();

    let (primary, secondary) = route_sources(request);
    let adult_work = is_adult_work(request);
    let kind_label = if adult_work {
        "R18 作品"
    } else if request.category == "novel" {
        "小说"
    } else {
        "普通漫画"
    };
    attempts.push(format!(
        "类型判定: {kind_label}（nsfw_hint={}, 原始名={:?}）",
        request.nsfw_hint, request.raw_title
    ));
    attempts.push(format!("路由: 第一批={primary:?} 第二批={secondary:?}"));

    // ---------- 第一批：主力源 ----------
    let mut budget = MAX_EXACT_QUERIES;
    let (adopted, stage, found) = exact_pass(
        &agent,
        request,
        &queries,
        &primary,
        &mut budget,
        &mut attempts,
        "第一批",
    );
    all.extend(found);
    stages.push(stage);

    if let Some((candidate, via)) = adopted {
        return Ok(finish(
            candidate,
            via,
            queries,
            all,
            stages,
            attempts,
            overall,
            "第一批源完全一致，直接信任",
        ));
    }

    // ---------- 第二批：补充源 ----------
    //
    // 只有第一批全空时才问。这些源对**该类型作品**是次优选择
    // （例如普通漫画的 mangadex、R18 作品的 bangumi/dlsite），
    // 但确实可能补上第一批漏掉的条目。
    if !secondary.is_empty() {
        let mut budget = MAX_EXACT_QUERIES;
        let (adopted, stage, found) = exact_pass(
            &agent,
            request,
            &queries,
            &secondary,
            &mut budget,
            &mut attempts,
            "第二批",
        );
        all.extend(found);
        stages.push(stage);

        if let Some((candidate, via)) = adopted {
            return Ok(finish(
                candidate,
                via,
                queries,
                all,
                stages,
                attempts,
                overall,
                "第二批源完全一致，直接信任",
            ));
        }
    }

    // ---------- Wikidata 别名扩展（前两批全落空时才走） ----------
    //
    // 位置很关键：只在**主力源都试完了**才调用。理由有两个：
    //   1. Wikidata 实测会被 429 限流（连续 5 次就中），得省着用；
    //   2. 正常作品在第一批就命中了，根本走不到这里。
    //
    // 它解决的是"**标题语言不对**"这一类问题。实测铁证：
    // ```text
    // 中文搜「亚人」  → 只找到 Q48937870（2017 真人电影）
    // 日文搜「亜人」  → 🎯 Q15732099「亜人」P31=日本系列漫画 ✅
    // ```
    // 库里那部作品的标题正是中文「亚人」—— 不换语言就永远找不到漫画原作。
    //
    // 覆盖边界（别期望过高）：**同人志基本查不到**（`ハレンチ教育`、
    // `没落贵族瑠璃川椿` 三种语言都 0 条）。Wikidata 收的是"有百科条目"的作品。
    let mut wikidata_stage = StageReport {
        name: "Wikidata 别名扩展".to_string(),
        ..Default::default()
    };
    let wikidata_started = Instant::now();
    let mut wikidata_queries: Vec<String> = Vec::new();
    match crate::metadata::wikidata::expand_aliases(&agent, request.title) {
        Ok(expansion) if !expansion.is_empty() => {
            let titles = expansion.all_titles(request.title);
            attempts.push(format!(
                "Wikidata {} 命中（语言 {}）→ {} 条别名: {:?}",
                expansion.qid.as_deref().unwrap_or("-"),
                expansion.matched_language.as_deref().unwrap_or("-"),
                titles.len(),
                titles.iter().take(6).collect::<Vec<_>>()
            ));
            // 别名的查询串也要走一遍 `derive_queries`（剥标注、简繁变换），
            // 否则 Wikidata 给的 `HUNTER×HUNTER` 这种原名不会派生出中文写法。
            for title in titles.iter().take(WIKIDATA_MAX_ALIASES) {
                for derived in derive_queries(title) {
                    if !queries.contains(&derived) && !wikidata_queries.contains(&derived) {
                        wikidata_queries.push(derived);
                    }
                }
            }
        }
        Ok(_) => {
            attempts.push("Wikidata 没有该作品（或不是漫画类条目）".to_string());
        }
        Err(error) => {
            attempts.push(format!("Wikidata 查询失败（跳过）：{error:#}"));
        }
    }
    wikidata_stage.queries = wikidata_queries.len();
    wikidata_stage.ms = wikidata_started.elapsed().as_millis();

    if !wikidata_queries.is_empty() {
        for sources in [&primary, &secondary] {
            let mut budget = MAX_EXACT_QUERIES;
            let (adopted, stage, found) = exact_pass(
                &agent,
                request,
                &wikidata_queries,
                sources,
                &mut budget,
                &mut attempts,
                "别名扩展后",
            );
            wikidata_stage.hits += stage.hits;
            wikidata_stage.failures += stage.failures;
            all.extend(found);
            // 阶段报告合进 wikidata_stage（不再单开一条，免得报告太长）
            if let Some((candidate, via)) = adopted {
                wikidata_stage.adopted_here = true;
                wikidata_stage.ms += stage.ms;
                stages.push(wikidata_stage);
                return Ok(finish(
                    candidate,
                    via,
                    queries
                        .iter()
                        .chain(wikidata_queries.iter())
                        .cloned()
                        .collect(),
                    all,
                    stages,
                    attempts,
                    overall,
                    "Wikidata 别名扩展后完全一致，直接信任",
                ));
            }
            wikidata_stage.ms += stage.ms;
        }
    }
    stages.push(wikidata_stage);

    // ---------- 模糊匹配（完全一致全都落空时才走） ----------
    //
    // 门槛卡在 **0.95**，比旧逻辑的 0.85 严得多。
    //
    // 为什么敢卡这么高：**完全一致已经在前面处理掉了**（给 1.0 且早退），
    // 能落到 0.95~1.0 之间的只剩"字符串极度接近、只是标点/写法不同"的情况。
    // 旧逻辑 0.85 + "并列就放弃"的毛病是两头不落好：
    // 一边把 12 条并列 0.900 判成"说不清"（亚人就这样整部丢元数据），
    // 一边又让 0.86 的错配顶替正确条目。
    //
    // 与其硬凑，不如老实留空让人工挑 —— 用户要的是"准"，不是"有"。
    let mut stage = StageReport {
        name: "模糊匹配".to_string(),
        ..Default::default()
    };
    let started = Instant::now();
    let mut fuzzy_best: Option<MetadataCandidate> = None;
    // 模糊这一关只问**前面路由出来的源**里最快的那几个，
    // 不再另开一张源表 —— 避免又出现"拿 R18 源搜普通漫画"这种错配。
    let fuzzy_sources: Vec<&str> = primary
        .iter()
        .chain(secondary.iter())
        .copied()
        .take(MAX_FUZZY_SOURCES)
        .collect();
    for source in fuzzy_sources {
        for title in queries.iter().take(MAX_FUZZY_QUERIES) {
            if !within_budget(started, SOURCE_TIME_BUDGET) {
                break;
            }
            let query = make_query(request, title);
            stage.queries += 1;
            let mut found = match run_source_full_with_retry(&agent, source, &query) {
                QueryOutcome::Found(found) => found,
                QueryOutcome::Empty => Vec::new(),
                QueryOutcome::Failed(_) => {
                    stage.failures += 1;
                    continue;
                }
            };
            // 跟 `exact_pass` 一样：不算分的话下面 `best.score >= FUZZY_ADOPT_THRESHOLD`
            // 永远是 0.0 >= 0.95 = 假，这一整遍等于没写。
            super::score_found(&query, &mut found);
            stage.hits += found.len();
            for candidate in found {
                let better = fuzzy_best
                    .as_ref()
                    .map(|best| candidate.score > best.score)
                    .unwrap_or(true);
                if better {
                    fuzzy_best = Some(candidate);
                }
            }
        }
    }
    stage.ms = started.elapsed().as_millis();
    stages.push(stage);

    if let Some(best) = fuzzy_best {
        if best.score >= FUZZY_ADOPT_THRESHOLD {
            return Ok(finish(
                best,
                "模糊·分数极高".to_string(),
                queries,
                all,
                stages,
                attempts,
                overall,
                "模糊匹配但分数极高",
            ));
        }
    }


    // ---------- 都没命中：老实留空 ----------
    let note = if all.is_empty() {
        "所有源都没有结果（可能真的没收录；注意代理不通时也会全部为空）".to_string()
    } else {
        format!("找到 {} 条候选但没有可信命中，留空让人工挑", all.len())
    };
    Ok(finish_manual(queries, all, stages, attempts, overall, note))
}

fn finish(
    candidate: MetadataCandidate,
    via: String,
    tried_titles: Vec<String>,
    mut all: Vec<MetadataCandidate>,
    stages: Vec<StageReport>,
    attempts: Vec<String>,
    overall: Instant,
    why: &str,
) -> PipelineOutcome {
    all.insert(0, candidate.clone());
    let mut candidates = dedupe_by_provider_id(all);
    if !candidates.iter().any(|c| c.provider == candidate.provider && c.provider_id == candidate.provider_id) {
        candidates.insert(0, candidate.clone());
    }
    PipelineOutcome {
        adopted: Some(candidate),
        via: via.clone(),
        tried_titles,
        candidates,
        stage_ms: stages
            .into_iter()
            .map(|s| {
                let text = s.describe();
                (text, s.ms)
            })
            .collect(),
        total_ms: overall.elapsed().as_millis(),
        attempts,
        note: why.to_string(),
    }
}

fn finish_manual(
    tried_titles: Vec<String>,
    all: Vec<MetadataCandidate>,
    stages: Vec<StageReport>,
    attempts: Vec<String>,
    overall: Instant,
    note: String,
) -> PipelineOutcome {
    // 失败次数单列出来 —— 用户要能区分"源里真的没有"和"网络把请求吃掉了"。
    let total_failures: usize = stages.iter().map(|s| s.failures).sum();
    let note = if total_failures > 0 {
        format!("{note}（其中 {total_failures} 次请求失败，可能是网络问题而不是没收录）")
    } else {
        note
    };
    PipelineOutcome {
        adopted: None,
        via: "未采纳".to_string(),
        tried_titles,
        candidates: dedupe_by_provider_id(all),
        stage_ms: stages
            .into_iter()
            .map(|s| {
                let text = s.describe();
                (text, s.ms)
            })
            .collect(),
        total_ms: overall.elapsed().as_millis(),
        attempts,
        note,
    }
}

fn dedupe_by_provider_id(list: Vec<MetadataCandidate>) -> Vec<MetadataCandidate> {
    let mut out: Vec<MetadataCandidate> = Vec::new();
    for candidate in list {
        let duplicate = out
            .iter()
            .any(|c| c.provider == candidate.provider && c.provider_id == candidate.provider_id);
        if !duplicate {
            out.push(candidate);
        }
    }
    out.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out.truncate(60);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_clean_query_from_dirty_folder_name() {
        // 真实素材（work 195）：R18 前缀 + 各种标注
        let queries = derive_queries("R18-COMIC BAVEL 2019年4月号 [中国翻訳] [無修正] [DL版]");

        // 最干净的那个应该排第一（顺序 = 性能：先查最可能命中的）
        assert_eq!(
            queries.first().map(String::as_str),
            Some("COMIC BAVEL 2019年4月号"),
            "剥得最干净的串要排在最前，实际 {queries:?}"
        );
        // R18- 前缀**必须有一个剥掉的形态排在最前** ——
        // 实测检索源里不会带这个前缀，带着它搜必然 0 条。
        //
        // 注意：不要求"完全没有 R18-" —— 转换那一步会从原串再派生出
        // `R18-…` 的简繁写法，那是**故意保留**的兜底（个别源确实按带前缀收录）。
        // 只要最干净的那个在最前就够了。
        assert!(
            !queries[0].starts_with("R18-"),
            "最优先的查询串不该带 R18- 前缀，实际 {queries:?}"
        );
        // 不该有带扩展名的串
        assert!(
            !queries.iter().any(|q| q.contains(".zip")),
            "不该有带扩展名的串，实际 {queries:?}"
        );
        // 简繁两种写法都要有（bangumi 的 name_cn 多为简体、name 多为日文）
        assert!(
            queries.iter().any(|q| q.contains('號')),
            "应派生繁体写法（年號），实际 {queries:?}"
        );
    }

    #[test]
    fn strips_zip_extension_from_title() {
        // 真实事故：查询串末尾混进 .zip → 候选 0 条
        let queries = derive_queries("COMIC BAVEL 2019年5月号 [中国翻訳] [無修正] [DL版].zip");
        assert!(
            !queries.iter().any(|q| q.to_lowercase().contains(".zip")),
            "扩展名必须被剥掉，实际 {queries:?}"
        );
    }

    #[test]
    fn keeps_plain_title_intact() {
        let queries = derive_queries("亚人");
        assert_eq!(queries.first().map(String::as_str), Some("亚人"));
    }

    #[test]
    fn strips_round_bracket_artist_marker() {
        // work 201：`[きょくちょ局 (きょくちょ)] ハレンチ教育 [中国翻訳] [DL版]`
        let queries = derive_queries("[きょくちょ局 (きょくちょ)] ハレンチ教育 [中国翻訳] [DL版]");
        assert!(
            queries.iter().any(|q| q == "ハレンチ教育"),
            "应派生出只留作品名的串，实际 {queries:?}"
        );
    }

    #[test]
    fn strips_source_id_prefix_from_downloaded_filename() {
        // ⭐ 全量测试抓到的真 bug（2026-10-15）：用户用下载工具抓的素材，
        // 文件名里带着"源名 + ID"。不剥掉的话查询串里会带着 `nhentai-506198`，
        // 发给**任何**源都是 0 条。
        let queries = derive_queries(
            "R18-nhentai-506198 - [Mashiro Shirako] Kanojo Face - 女友的真實樣貌 \
             [Chinese] [Decensored] [Digital]",
        );
        assert!(
            queries
                .iter()
                .any(|query| !query.to_lowercase().contains("nhentai")),
            "应派生出不含 nhentai 前缀的串，实际 {queries:?}"
        );
        assert!(
            queries
                .iter()
                .any(|query| query.contains("女友的真實樣貌") && !query.contains("506198")),
            "应保留作品名、去掉 ID，实际 {queries:?}"
        );
        // 第 1 个派生串（最优先发的那个）不能带源 ID
        assert!(
            !queries[0].to_lowercase().contains("nhentai"),
            "最优先的串不该带源 ID，实际 {queries:?}"
        );
    }

    #[test]
    fn source_id_stripper_requires_digits_after_source_name() {
        // 反例：`e-hentai` 后面没有数字时不该剥（可能是正常标题的一部分）
        assert_eq!(strip_source_id_prefix("e-hentai rocks"), "e-hentai rocks");
        assert_eq!(strip_source_id_prefix("hentai manga"), "hentai manga");
        // 正例：带数字才剥，并且循环剥（R18 前缀 + 源 ID）
        assert_eq!(
            strip_source_id_prefix("nhentai-617865 - Kaede to Suzu"),
            "Kaede to Suzu"
        );
        assert_eq!(
            strip_source_id_prefix("e-hentai-3324994 - Maid Education"),
            "Maid Education"
        );
        // 剥完为空时不该继续
        assert_eq!(strip_source_id_prefix("nhentai-123"), "nhentai-123");
    }

    #[test]
    fn strips_r18_prefix_from_real_folder_name() {
        // 真实素材（work 208 的文件夹名）。用户习惯在 R18 本子的目录名前加 `R18-`，
        // 而这个前缀**必须**在查询串里去掉 —— 检索源里不会带它。
        //
        // 实测事故：这条没剥掉时，"R18無自覚な幼馴染と…" 会被原样发出去，
        // bangumi / anilist 都返回 0 条，而**去掉前缀的完全相同标题**
        // 在 bangumi 上是 `id=650570` 一字不差。
        let queries = derive_queries("R18-無自覚な幼馴染と興味本位でヤってみたら");
        assert!(
            queries.iter().any(|q| q == "無自覚な幼馴染と興味本位でヤってみたら"),
            "应产出剥掉 R18- 前缀的串，实际 {queries:?}"
        );
        assert!(
            !queries[0].starts_with("R18"),
            "最优先的串不该带 R18 前缀，实际 {queries:?}"
        );
    }

    #[test]
    fn strips_r18_prefix_without_separator() {
        // 用户也可能不带分隔符（`R18無自覚な…`）——
        // 这种 `R18` 直接粘在标题前面，同样要剥掉。
        let queries = derive_queries("R18無自覚な幼馴染と興味本位でヤってみたら");
        assert!(
            queries.iter().any(|q| q.starts_with("無自覚")),
            "应产出剥掉紧贴 R18 的串，实际 {queries:?}"
        );
    }

    #[test]
    fn drops_pure_number_queries() {
        let queries = derive_queries("12345");
        assert!(queries.is_empty(), "纯数字不该当查询串，实际 {queries:?}");
    }
}
