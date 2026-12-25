use std::path::Path;

use anyhow::{bail, Result};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

use crate::store;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportRequest {
    pub path: String,
    pub name: String,
    pub category: String,
    pub format: String,
    pub work_title: String,
    pub volume_no: i64,
    /// 话号（漫画章节）；没有就按整卷导入。
    #[serde(default)]
    pub chapter_no: Option<f64>,
    #[serde(default)]
    pub chapter_title: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportOutcome {
    pub path: String,
    pub name: String,
    pub work_title: String,
    pub category: String,
    pub format: String,
    pub work_id: Option<i64>,
    pub volume_id: Option<i64>,
    pub page_count: usize,
    pub chapter_count: usize,
    pub volume_count: usize,
    pub replaced: bool,
    pub error: Option<String>,
    /// P04-1（E-3）：结构化错误码（PARSE / NO_PAGES / CONFLICT / IO / DB）。
    #[serde(default)]
    pub error_code: Option<String>,
    #[serde(default)]
    pub local_metadata: Option<crate::local_metadata::LocalMetadata>,
    #[serde(default)]
    pub chapter_no: Option<f64>,
    #[serde(default)]
    pub chapter_title: Option<String>,
    #[serde(default)]
    pub volume_no: i64,
    #[serde(default)]
    pub asset_id: Option<i64>,
    #[serde(default)]
    pub asset_path: Option<String>,
    #[serde(default)]
    pub cover_path: Option<String>,
}

impl ImportOutcome {
    fn success(request: &ImportRequest, result: store::ImportResult) -> Self {
        Self {
            path: request.path.clone(),
            name: request.name.clone(),
            work_title: request.work_title.clone(),
            category: request.category.clone(),
            format: request.format.clone(),
            work_id: Some(result.work_id),
            volume_id: result.volume_id,
            page_count: result.page_count,
            chapter_count: result.chapter_count,
            volume_count: result.volume_count,
            replaced: result.replaced,
            error: None,
            error_code: None,
            local_metadata: result.local_metadata,
            chapter_no: result.chapter_no,
            chapter_title: result.chapter_title,
            volume_no: result.volume_no,
            asset_id: result.asset_id,
            asset_path: result.asset_path,
            cover_path: result.cover_path,
        }
    }

    fn failure(request: &ImportRequest, error: anyhow::Error) -> Self {
        Self {
            path: request.path.clone(),
            name: request.name.clone(),
            work_title: request.work_title.clone(),
            category: request.category.clone(),
            format: request.format.clone(),
            work_id: None,
            volume_id: None,
            page_count: 0,
            chapter_count: 0,
            volume_count: 0,
            replaced: false,
            error: Some(error.to_string()),
            error_code: Some(classify_import_error(&error).to_string()),
            local_metadata: None,
            chapter_no: request.chapter_no,
            chapter_title: request.chapter_title.clone(),
            volume_no: request.volume_no,
            asset_id: None,
            asset_path: None,
            cover_path: None,
        }
    }
}

/// P04-1（E-3）：把导入错误归类成前端可处理的稳定错误码。
pub fn classify_import_error(error: &anyhow::Error) -> &'static str {
    let text = format!("{error:#}");
    if text.contains("CONFLICT") || text.contains("内容冲突") {
        "CONFLICT"
    } else if text.contains("没有页面") || text.contains("NO_PAGES") {
        "NO_PAGES"
    } else if text.contains("database") || text.contains("SQLITE") || text.contains("SQL 错误")
    {
        "DB"
    } else if text.contains("PARSE")
        || text.contains("无法解码")
        || text.contains("不是 ZIP")
        || text.contains("不是 CBZ")
    {
        "PARSE"
    } else if text.contains("os error") || text.contains("IO") || text.contains("文件") {
        "IO"
    } else {
        "PARSE"
    }
}

/// 页进度回调：`(已处理页, 总页)`。
pub type PageProgressFn<'a> = &'a mut dyn FnMut(usize, usize);

/// "不关心进度"的调用点用它当 `None` 的具体类型。
/// `None::<&mut fn(usize, usize)>` 让泛型参数 `F` 定下来，代码里不用到处写 turbofish。
pub type NoProgress<'a> = &'a mut fn(usize, usize);

pub fn import_item(db: &Path, request: &ImportRequest) -> Result<store::ImportResult> {
    import_item_with_progress(db, request, None::<NoProgress<'_>>)
}

/// 带**页进度**的单条导入。
///
/// `on_page(已处理页, 总页)` 只在 PDF 转 CBZ 时被回调（其它格式不是按页转换的）。
/// 存在的理由见 `store::import_pdf_unit_with_progress`：文件级进度对"一部漫画 = 一个 PDF"
/// 完全无感 —— 整个转换过程界面一直停在「已处理 1/1」，看起来就是卡死。
///
/// `F` 带 `?Sized`，这样既能传具体闭包（零开销单态化），也能传 `&mut dyn FnMut`
/// 这类 trait object（调用点不用被泛型传染）。
pub fn import_item_with_progress<F>(
    db: &Path,
    request: &ImportRequest,
    on_page: Option<&mut F>,
) -> Result<store::ImportResult>
where
    F: FnMut(usize, usize) + ?Sized,
{
    let path = Path::new(&request.path);
    let unit = store::ImportUnit {
        volume_no: request.volume_no,
        chapter_no: request.chapter_no,
        chapter_title: request.chapter_title.clone(),
    };
    let options = store::ImportOptions {
        allow_replace: false,
        source_path: Some(request.path.clone()),
        content_hash: store::source_content_hash(path).ok(),
        local_metadata: None,
    };
    let mut on_page = on_page;
    let result = match request.format.as_str() {
        "cbz" | "zip" => {
            if store::zip_is_pdf_only(path) {
                // MUPD-06：ZIP 里只有 PDF 时按合集分卷渲染，不再把 PDF 字节当 CBZ 图片页。
                (|| -> Result<store::ImportResult> {
                    let results = store::import_pdf_archive_volumes_with_progress(
                        db,
                        &request.work_title,
                        path,
                        160,
                        150,
                        85,
                        false,
                        on_page.as_deref_mut(),
                    )?;
                    results.into_iter().next().ok_or_else(|| {
                        anyhow::anyhow!("ZIP 里没有 PDF：{}", path.display())
                    })
                })()
            } else {
                store::import_cbz_unit_with_options(
                    db,
                    &request.work_title,
                    &unit,
                    path,
                    &options,
                )
            }
        }
        "pdf" => store::import_pdf_unit_with_options(
            db,
            &request.work_title,
            &unit,
            path,
            150,
            85,
            on_page.as_deref_mut(),
            &options,
        ),
        "7z" => store::import_7z_unit_with_options(
            db,
            &request.work_title,
            &unit,
            path,
            &options,
        ),
        "image_folder" => {
            store::import_image_folder_unit_with_options(
                db,
                &request.work_title,
                &unit,
                path,
                &options,
            )
        }
        "epub" => store::import_epub(db, &request.work_title, path),
        "txt" => store::import_txt(db, &request.work_title, path),
        other => bail!("暂不支持导入格式：{other}"),
    }?;

    // 文件名级别的本地元数据（目前是 R18 标记）。
    // 放在所有格式之后统一做，省得每种格式各写一遍；因为 apply_local_metadata
    // 只填空字段、nsfw 取"或"，所以不会覆盖文件内容里更具体的信息。
    // 注意用的是「源文件」路径 —— PDF/ZIP 会被转成 AppData 里的 cbz，
    // 那时候原始文件名已经丢了，而 R18 标记恰恰写在原始文件名上。
    if let Some(named) = crate::local_metadata::parse_from_name(path) {
        if let Ok(conn) = store::open_db(db) {
            let _ = store::apply_local_metadata(&conn, result.work_id, &named);
        }
    }
    Ok(result)
}

pub fn import_items(db: &Path, requests: &[ImportRequest]) -> Vec<ImportOutcome> {
    import_items_with_progress(db, requests, None::<NoProgress<'_>>)
}

/// 带页进度的批量导入；`on_page` 对每个请求原样透传。
pub fn import_items_with_progress<F>(
    db: &Path,
    requests: &[ImportRequest],
    on_page: Option<&mut F>,
) -> Vec<ImportOutcome>
where
    F: FnMut(usize, usize) + ?Sized,
{
    let mut on_page = on_page;
    let mut outcomes = Vec::new();
    for request in requests {
        let path = Path::new(&request.path);
        if matches!(request.format.as_str(), "cbz" | "zip") && store::zip_is_pdf_only(path) {
            // MUPD-06：多 PDF ZIP 在主导入流程直接走 PDF 合集渲染，一卷一个 outcome。
            match store::import_pdf_archive_volumes_with_progress(
                db,
                &request.work_title,
                path,
                160,
                150,
                85,
                false,
                on_page.as_deref_mut(),
            ) {
                Ok(results) if results.is_empty() => outcomes.push(ImportOutcome::failure(
                    request,
                    anyhow::anyhow!("ZIP 里没有 PDF：{}", path.display()),
                )),
                Ok(results) => {
                    for result in results {
                        outcomes.push(ImportOutcome::success(request, result));
                    }
                }
                Err(error) => outcomes.push(ImportOutcome::failure(request, error)),
            }
            continue;
        }
        match import_item_with_progress(db, request, on_page.as_deref_mut()) {
            Ok(result) => outcomes.push(ImportOutcome::success(request, result)),
            Err(error) => outcomes.push(ImportOutcome::failure(request, error)),
        }
    }
    outcomes
}

// ============================================================================
// 音频导入
// ============================================================================
//
// ## 为什么单独一条路径，而不是塞进上面的 import_item
//
// 上面那条是"漫画/小说"的：`grouping::plan()` 会从文件名推**卷号/话号**，
// 再按 (作品名, 卷号) 分组 —— 那套规则对音频毫无意义（一首歌没有"第3话"）。
// 硬塞进去只会让两边都变复杂，还会碰 `works` / `assets` 的既有约束。
//
// 音频走 `audio_works` / `audio_assets` 两张独立的表（schema v12），
// 一张"专辑/播客组合"对多条"曲目/单集"。

// ============================================================================
// 标签缺失时的显示名 —— **逐字来自 PowerAMP 的 string 资源**
// ============================================================================
//
// ## 为什么用包里的原文，而不是自己编一个
//
// 参考实现（PowerAMP）对"读不到某个元数据"的处理是**给一个占位显示名**，
// 而不是拿文件路径顶上。这五个串逐字来自 `string/<名字>`：
//
// | 我们的常量    | 资源名                      | zh-rCN（逐字） | default |
// |--------------|----------------------------|---------------|---------|
// | 专辑         | `string/unknown_album_name` | **未知专辑**   | Unknown album |
// | 艺术家       | `string/unknown_artist_name`| **未知艺术家** | Unknown artist |
// | 流派         | `string/unknown_genre_name` | **未知流派**   | Unknown genre |
// | 年份         | `string/unknown_year_name`  | **未知年份**   | Unknown year |
// | 作曲家（备用）| `string/unknown_composer_name` | 未知作曲家 | Unknown composer |
//
// **出处**：`E:\file\PowerAMP\_apk\qzout\aapt2_res.txt`
//   · `resource 0x7f0807dc string/unknown_album_name`  → L70610（`(zh-rCN) "未知专辑"` L70639）
//   · `resource 0x7f0807dd string/unknown_artist_name` → L70642（`(zh-rCN) "未知艺术家"` L70671）
//   · `resource 0x7f0807de string/unknown_composer_name` → L70674
//   · `resource 0x7f0807df string/unknown_genre_name`  → L70706（`(zh-rCN) "未知流派"` L70735）
//   · `resource 0x7f0807e0 string/unknown_year_name`   → L70738（`(zh-rCN) "未知年份"` L70767）
//
// 另有一条**旁证**说明这套占位名真的会被显示出来：
// `resource 0x7f08049d string/pref_hide_unknown_album` = 「隐藏未知专辑」
// （`aapt2_res.txt` L44416 / zh-rCN L44445），说明"未知专辑"是一个**用户看得见的分类**，
// 不是内部标记。
//
// ## ⚠️ 本文件**不开** `unknown`（`string/unknown` = 「未知」）那一档
//
// 它是给"状态未知"（`string/status_unknown` 附近）用的，不参与专辑/艺术家命名。
// 这里只取上面那五个**带类别后缀**的串。
pub const UNKNOWN_ALBUM: &str = "未知专辑";
/// 见 [`UNKNOWN_ALBUM`] 的出处表（`string/unknown_artist_name`）。
pub const UNKNOWN_ARTIST: &str = "未知艺术家";
/// 见 [`UNKNOWN_ALBUM`] 的出处表（`string/unknown_genre_name`）。
pub const UNKNOWN_GENRE: &str = "未知流派";
/// 见 [`UNKNOWN_ALBUM`] 的出处表（`string/unknown_year_name`）。
pub const UNKNOWN_YEAR: &str = "未知年份";

/// 一条音频导入请求。字段基本就是 `audio::AudioMeta` 的产物。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioImportRequest {
    pub path: String,
    pub name: String,
    /// 容器格式（`flac` / `mp3` / `wav`），自由文本，直接进 `audio_assets`。
    pub format: String,
    /// `music` 或 `podcast`。
    pub content_kind: String,
    /// 专辑名 / 播客组合名。空则回退到文件名。
    pub album: Option<String>,
    /// 曲名。空则回退到文件名。
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album_artist: Option<String>,
    pub track_no: Option<u32>,
    pub disc_no: Option<u32>,
    pub year: Option<u32>,
    pub genre: Option<String>,
    pub duration_secs: Option<f64>,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u8>,
    pub channels: Option<u8>,
    pub bitrate_kbps: Option<u32>,
    /// ⭐ **这次导入的文件是"相对于扫描根"的哪个目录**，用于没有专辑标签时的兜底。
    ///
    /// 为什么必须有它（这是"哈希专辑名"那个 bug 的正解）：
    ///
    /// Android 上 SAF 选中的目录在扫描前先被同步成**应用私有副本**，
    /// 副本路径形如 `files/saf-audio/<hash>/<原相对路径>/<文件>`。
    /// 而 `infer_album` 的兜底是"拿父目录名当专辑名" —— 当文件就躺在副本根下时，
    /// 父目录名就是那个 `<hash>`，于是专辑名变成 `72eae968` 这种十六进制串；
    /// 同一个文件从另一个扫描根扫到时父目录名又是 `13f7ce25`，
    /// **同一首歌因此落进两张不同的专辑**（真机实测，见
    /// `E:\file\PowerAMP\_apk\真实曲库夹具与元数据审计.md` §3.2 B / §6.1）。
    ///
    /// 给了这个字段，兜底就与"副本放在哪、扫描根是哪一个"彻底解耦：
    ///   · `None`      → 调用方没提供（桌面导入、老调用方）→ 按父目录名兜底；
    ///   · `Some("")`  → 文件就在**用户选中的那个目录**里 → 用
    ///                   [`folder_root_name`]（那个目录自己的名字）；
    ///   · `Some("Rock/80s")` → 用这段**相对路径**当专辑名
    ///                   （它就是用户在文件管理器里看到的目录名，不是哈希）。
    ///
    /// 判据（"同一首歌不会进两张专辑"）：专辑名只由
    /// `(专辑标签, 相对扫描根的目录, 扫描根自己的名字)` 这三个量决定，
    /// **不含** `local_path` 的任何一段 —— 所以换扫描根、换副本目录名都不改变结果。
    #[serde(default)]
    pub folder_hint: Option<String>,
    /// 扫描根**自己**的名字（`我的音乐` / `慢` / `Music`）。
    ///
    /// ⭐ 为什么还要单独一个字段：`folder_hint` 为空串时表示"文件就在用户选的目录里"，
    /// 那时候专辑名该是**这个目录的名字**（PowerAMP 对没有专辑标签的曲子就是这么归的：
    /// 按"用户选的文件夹"分，而不是按"App 私有副本的哈希"分）。
    /// 而这个名字**只能从调用方拿到** —— 扫描器手里有 `folder.path`，
    /// 导入层手里只有文件的绝对路径（镜像路径，那一段是哈希）。
    ///
    /// ⚠️ 它**不参与**去重之外的任何判断，也**不**进 `local_path` ——
    /// 所以同一个根无论扫多少遍，算出的专辑名都一样（这是"重扫不涨行数"的关键）。
    #[serde(default)]
    pub folder_root_name: Option<String>,
}

/// 一次音频导入的结果。`work_id` / `asset_id` 指的都是**音频那两张表**的 id，
/// 与漫画/小说的 `works.id` 不是同一个序列 —— 调用方不要混用。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioImportOutcome {
    pub path: String,
    pub name: String,
    pub title: String,
    pub album: String,
    pub content_kind: String,
    pub audio_work_id: Option<i64>,
    pub audio_asset_id: Option<i64>,
    pub replaced: bool,
    /// 同一 asset 的文件字节发生了变化（需要重新上传替换旧 remote 消息）。
    #[serde(default)]
    pub content_changed: bool,
    pub error: Option<String>,
    /// 非致命提示（例如"标签读不出来，只按文件名入库"）。
    /// 与 `error` 分开：有 `note` 的记录**是导入成功的**。
    #[serde(default)]
    pub note: Option<String>,
}

/// ⭐ 从文件名 / 目录 / **扫描根**推"这是谁的专辑"。
///
/// 音频没有 `grouping::plan()` 那套规则，但也不能一个文件一部作品 ——
/// `E:\音频\慢` 是 207 个**平铺**在同一个目录里的文件（没有子目录），
/// 那样会得到 207 张"专辑"。
///
/// 分层兜底：
///   1. 有专辑标签 → 用专辑名（最准）
///   2. 没有标签，但 `folder_hint` 里有相对目录
///      （如 `Rock/80s`）→ 用它
///   3. 没有标签、`folder_hint` 是**空串**（文件就在用户选的那个目录里）
///      → 用 `folder_root_name`（那个目录自己的名字，如 `我的音乐` / `慢`）
///   4. 调用方没给这次扫描的根信息（`folder_hint = None`，老调用方 / 桌面直接导入）
///      → 用**物理父目录名**，但它是内部镜像目录（`saf-audio/<hash>`）时不算数 → 第 5 条
///   5. 以上都不成立 → [`UNKNOWN_ALBUM`]（= 包里 `string/unknown_album_name` 的 zh-rCN）
///
/// ## ⭐ 为什么第 3 条必须是"根的名字"而不是"未知专辑"（真机踩过）
///
/// 第一版把第 3 条写成"`Some("")` → `未知专辑`"，结果真机上
/// **同一首歌越扫越多行**：`梁博-苦与乐.wav` 一度 **6 条**、
/// 分属 `慢` / `72eae968` / `我的音乐` / `未知专辑` **六张不同的专辑**，库总数在
/// **237 / 248 / 252** 之间漂（夹具线在 1146 上实测）。
///
/// 根因是**专辑名就是 work 的身份键**（`get_or_create_audio_work` 按
/// `(content_kind, title, album_artist)` 查重），所以：
///   · 文件在扫描根**里面**时 → 得到 `我的音乐`（相对目录）
///   · 文件**直接在根下**时 → 空串 → 得到 `未知专辑`
/// 同一个文件被两个根扫到（`primary:Music` 与 `primary:Music/我的音乐`），
/// 或者**同一份镜像里相对层级不同**，就会算出不同的专辑名 → **新建一张 work**。
///
/// 而"根的名字"是**那个扫描根自己的、与镜像哈希无关的**一个稳定量：
/// 拿 `folder.path` 的末段（tree URI 解码后 / 磁盘路径）就得到它。
/// 于是同一个根无论扫多少遍，算出的专辑名**逐字一样** → work 不会漂。
///
/// ## 第 4 条为什么保留（不直接全砍成未知专辑）
///
/// `E:\音频\慢` 那 207 个文件**就在扫描根里**、根名 `慢` 是用户自己起的名字，
/// 它承载的信息是真的（"这一批就是这个文件夹里的歌"）。把它砍成"未知专辑"
/// 会让用户曲库直接丢掉一个真实分类。所以第 4 条只在**内部镜像目录**上失效。
///
/// ⚠️ 刻意**没有**做"同目录里别人的专辑标签"这种推断：那需要先扫一遍全部文件，
/// 而调用方（扫描器）本来就是逐个文件拿元数据的，在这里再扫一次会让导入变成 O(n²)。
pub fn infer_album(
    album_tag: Option<&str>,
    path: &str,
    folder_hint: Option<&str>,
    folder_root_name: Option<&str>,
) -> String {
    if let Some(album) = album_tag.map(str::trim).filter(|s| !s.is_empty()) {
        return album.to_string();
    }
    let root_name = folder_root_name
        .map(str::trim)
        .filter(|value| !value.is_empty());
    // 2）扫描根相对目录：这是**用户看得见**的那一段，优先于物理父目录名
    if let Some(hint) = folder_hint {
        let clean = hint.trim().trim_matches(['/', '\\']).replace('\\', "/");
        if !clean.is_empty() {
            return clean;
        }
        /* 3）空串 = 文件就在用户选中的目录里 → 用那个目录自己的名字。
              ⚠️ **不要**在这里返回 `UNKNOWN_ALBUM`：那会让"根里的文件"与
              "整根同名的那个专辑"分裂成两张（真机实测见上面的长注释）。 */
        if let Some(name) = root_name {
            return name.to_string();
        }
        return UNKNOWN_ALBUM.to_string();
    }
    // 4）物理父目录名 —— 只有它不是内部镜像目录时才算数
    let label = parent_folder_label(path);
    if is_internal_mirror_label(&label, path) {
        return root_name.unwrap_or(UNKNOWN_ALBUM).to_string();
    }
    label
}

/// ⭐ 人工兜底：专辑名是否**不能**用作显示名。
///
/// 给"库里已经写进去的坏值"用（扫描时自动纠正），也方便测试直接断言。
/// 判据只有两条，都是**确定的**，不做"看着像哈希就拒绝"这种猜测：
///   1. 整个串是空的 / 全空白；
///   2. 串**就是**一块内部镜像目录名 —— 路径里存在 `saf-audio` 这一级，
///      而被问的那个名字正是它下面那一级（`saf-audio/<名字>`）。
///
/// ⚠️ **不**按"16 进制 + 8 位"的形态拒。用户完全可能有个目录真叫
/// `72eae968`；把形态当判据会把真实用户数据一起误杀。
/// 只在"这个串确实是内部路径的一段"时才否定它。
pub fn album_label_is_placeholder(name: &str) -> bool {
    let clean = name.trim();
    if clean.is_empty() {
        return true;
    }
    clean.eq_ignore_ascii_case("saf-audio")
}

/// 这个"父目录名"是不是内部镜像目录里的一段。
///
/// 路径分段判断（**不是**字符串包含）：`…/files/saf-audio/<hash>/x.flac`
/// 的父目录名 `<hash>` 命中，而 `…/saf-audio/<hash>/我的音乐/x.flac`
/// 的父目录名 `我的音乐` 不命中（那一段本来就是用户取的相对路径，原文见审计文档 §2.2 的 logcat）。
fn is_internal_mirror_label(label: &str, path: &str) -> bool {
    if album_label_is_placeholder(label) {
        return true;
    }
    let segments: Vec<String> = std::path::Path::new(path)
        .components()
        .filter_map(|part| match part {
            std::path::Component::Normal(value) => {
                Some(value.to_string_lossy().to_string())
            }
            _ => None,
        })
        .collect();
    segments.iter().enumerate().any(|(index, segment)| {
        segment.eq_ignore_ascii_case("saf-audio")
            && segments.get(index + 1).map(|next| next == label).unwrap_or(false)
    })
}

/// 曲名兜底：标题标签 → 文件名（去扩展名）。
pub fn infer_title(title_tag: Option<&str>, path: &str) -> String {
    if let Some(title) = title_tag.map(str::trim).filter(|s| !s.is_empty()) {
        return title.to_string();
    }
    std::path::Path::new(path)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| path.to_string())
}

/// ⭐ 艺术家 / 专辑艺术家兜底。
///
/// ## 为什么不能"缺失就留空"
///
/// 原版把"读不到艺术家"显示成 [`UNKNOWN_ARTIST`]（`string/unknown_artist_name`），
/// 并且**真的会为它建一行**（`aapt2_res.txt` L44416 那条
/// `string/pref_hide_unknown_album`「隐藏未知专辑」就是给这类占位分类用的开关）。
/// 我们这边留空串的后果是分类页没法分组 —— 艺术家页会出现一块"没有名字"的区域。
///
/// ## 这里**没有**"拿路径顶替"的问题（已逐处核对）
///
/// 审计文档 §3.2 B 报的是**专辑**。我按 `parent_folder_label` 全仓搜过：
/// 它只有 `infer_album` 一个调用点（`grep parent_folder_label` = 本文件 2 处），
/// **艺术家 / 专辑艺术家从来没有走过任何目录兜底** ——
/// 它们缺失时留的是空串/NULL，而不是目录名。
/// 所以这一条不是"同类 bug 的第二处"，而是把"缺失"从**空串**改成**原文占位名**，
/// 顺带让分类页有稳定的分组键。
pub fn infer_artist(artist_tag: Option<&str>) -> String {
    artist_tag
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(UNKNOWN_ARTIST)
        .to_string()
}

/// 父目录名。取不到就返回 [`UNKNOWN_ALBUM`]（**不要**返回空串：
/// `audio_works.title` 有 NOT NULL，空串会让整条记录无法辨认）。
fn parent_folder_label(path: &str) -> String {
    std::path::Path::new(path)
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| UNKNOWN_ALBUM.to_string())
}

/// 导入一首 / 一集。返回音频两张表的 id。
///
/// `app_data` 传 `None` 时**不导出封面**（纯逻辑测试用）—— 传了就顺手把内嵌
/// 封面写成文件、算出环境色一起写库（模块 7）。
pub fn import_audio_item(
    db: &Path,
    request: &AudioImportRequest,
    app_data: Option<&Path>,
) -> Result<AudioImportOutcome> {
    import_audio_item_inner(db, request, app_data, None, true)
}

/// 显式“替换这个版本/源文件”：目标 `audio_asset_id` 不变（uid 不变），
/// 只换文件路径、文件名、标签、hash 和派生封面/歌词；remote 定位保留到新上传成功。
pub fn replace_audio_item(
    db: &Path,
    request: &AudioImportRequest,
    app_data: Option<&Path>,
    target_asset_id: i64,
) -> Result<AudioImportOutcome> {
    import_audio_item_inner(db, request, app_data, Some(target_asset_id), true)
}

/// 音频刮削模块内部刷新数据库时使用：不要因为这次替换再把自己排回刮削任务。
pub fn replace_audio_item_for_enrichment(
    db: &Path,
    request: &AudioImportRequest,
    app_data: Option<&Path>,
    target_asset_id: i64,
) -> Result<AudioImportOutcome> {
    import_audio_item_inner(db, request, app_data, Some(target_asset_id), false)
}

fn import_audio_item_inner(
    db: &Path,
    request: &AudioImportRequest,
    app_data: Option<&Path>,
    replace_asset_id: Option<i64>,
    enqueue_audio_enrich: bool,
) -> Result<AudioImportOutcome> {
    let conn = store::open_db(db)?;
    let album = infer_album(
        request.album.as_deref(),
        &request.path,
        request.folder_hint.as_deref(),
        request.folder_root_name.as_deref(),
    );
    let title = infer_title(request.title.as_deref(), &request.path);

    // 专辑艺术家优先用 album_artist，其次 artist。
    // 这不是吹毛求疵：同一个 artist 在不同曲目上可能是"feat."写法，
    // 用专辑艺术家才能把一张专辑稳定地归到一个人名下。
    //
    // ⚠️ 两者都读不到时**不写 NULL**，而是写 `未知艺术家`
    //    （包里 `string/unknown_artist_name` 的 zh-rCN，出处见 [`UNKNOWN_ARTIST`]）。
    //    写成 NULL 的后果在"专辑艺术家"分类页上看得见：那一页按这个字段分组，
    //    NULL 会变成一块没有名字的分组。而且 `get_or_create_audio_work` 的查重键
    //    是 `IFNULL(album_artist,'')`，写空串会让同名专辑在"第一首有标签/第一首没标签"
    //    两种情况下**分裂成两张** —— 这就是标题里"同一首歌进两张专辑"的另一半成因。
    let work_artist = infer_artist(
        request
            .album_artist
            .as_deref()
            .or(request.artist.as_deref()),
    );

    let target_row: Option<(i64, String, Option<String>, Option<String>)> =
        if let Some(id) = replace_asset_id {
            Some(
                conn.query_row(
                    "SELECT audio_work_id, file_name, artist, content_hash
                     FROM audio_assets WHERE id = ?1 AND deleted_at IS NULL",
                    rusqlite::params![id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?
                .ok_or_else(|| anyhow::anyhow!("要替换的音频记录不存在：id={id}"))?,
            )
        } else {
            None
        };

    // 扫描/再次导入同一路径时，以路径命中已有 asset（uid 不变），而不是重新按
    // (work, file_name) 建一行。纯远端行没有 local_path，不会走这条路。
    let path_match: Option<(i64, i64, String, Option<String>)> =
        if replace_asset_id.is_none() {
            conn.query_row(
                "SELECT id, audio_work_id, file_name, content_hash
                 FROM audio_assets
                 WHERE deleted_at IS NULL
                   AND TRIM(COALESCE(local_path, '')) <> ''
                   AND local_path = ?1
                 ORDER BY id LIMIT 1",
                rusqlite::params![request.path],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?
        } else {
            None
        };

    let (audio_work_id, created_work, file_name_for_asset, target_artist, existing_id, previous_hash) =
        if let Some((target_work_id, _old_name, artist, old_hash)) = target_row.clone() {
            let target_id = replace_asset_id.expect("target row requires target id");
            let conflict: Option<i64> = conn
                .query_row(
                    "SELECT id FROM audio_assets
                     WHERE audio_work_id = ?1 AND file_name = ?2
                       AND id != ?3 AND deleted_at IS NULL
                     LIMIT 1",
                    rusqlite::params![target_work_id, request.name, target_id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(conflict_id) = conflict {
                bail!(
                    "同专辑已有同名音频「{}」（asset #{conflict_id}），不能把目标覆盖成同名",
                    request.name
                );
            }
            (
                target_work_id,
                false,
                request.name.clone(),
                artist,
                Some(target_id),
                old_hash,
            )
        } else if let Some((matched_id, matched_work_id, old_name, old_hash)) = path_match.clone()
        {
            (
                matched_work_id,
                false,
                old_name,
                None,
                Some(matched_id),
                old_hash,
            )
        } else {
            let (work_id, created) =
                store::get_or_create_audio_work(&conn, &request.content_kind, &album, Some(&work_artist))?;
            let old: Option<(i64, Option<String>)> = conn
                .query_row(
                    "SELECT id, content_hash FROM audio_assets
                     WHERE audio_work_id = ?1 AND file_name = ?2 AND deleted_at IS NULL",
                    rusqlite::params![work_id, request.name],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            (
                work_id,
                created,
                request.name.clone(),
                None,
                old.as_ref().map(|value| value.0),
                old.and_then(|value| value.1),
            )
        };

    // ========================================================================
    // 专辑级字段：年份 / 流派
    // ========================================================================
    //
    // ## ⚠️ 这里曾经是 `COALESCE(year, ?2)` —— **"先写者赢"，是个真 bug**
    //
    // 真机证据（2026-10-07 用户级重置后的元数据核账，
    // `_ak/真实曲库夹具与元数据审计.md` §10.6）：
    //
    //   `活着 - 郝云.flac` 库里年份 = **2013**，而**这个文件的源侧根本没有可用年份**：
    //   Vorbis 只有 `DATE=CoolSou`（坏值，`parse_year` 会拒绝），没有 `YEAR`。
    //   2013 是**同一张专辑的 mp3 版本**（`郝云 - 活着 [mqms2].mp3`，ID3v2 `TYER=2013`）
    //   写进去的。而 `COALESCE(year, ?2)` 的语义是"库里已经有值就不动" ⇒
    //   **第一次写进去的 2013 把后来的永远锁住**，用户补标签/换文件之后重扫也改不掉。
    //
    // ## 改后的语义（**以本次解析到的值为准**）
    //
    // | `request.year` / `request.genre` | 行为 |
    // |---|---|
    // | `Some(v)` —— 源里**有**这个标签 | **覆盖**库里的旧值（哪怕旧值不同，以本次为准） |
    // | `None`    —— 源里**没有**这个标签 | **保留**库里的旧值（不清空） |
    //
    // **为什么 `None` 是"保留"而不是"清空"**（这一条要想清楚，容易做反）：
    //   1. `None` 的含义是"**这次没有解析到**"，它同时覆盖两种情形 ——
    //      ① 源确实没写这个标签；② **这次压根没解析**（云端同步那条路就不带 year）。
    //      两者在类型上**分不开**，所以不能把 `None` 当成"确认没有"去清空，
    //      否则云端同步会把本地扫出来的好值抹掉。
    //   2. 于是"清空"这件事交给**权威来源**去做：本地重扫会
    //      `upsert_audio_asset` 到同一行；而"文件被删掉、专辑变空"那种情况由
    //      `purge_unavailable_audio` / `purge_empty_audio_work` 兜。
    //
    // ## ⚠️ 顺带说清"专辑级字段被一首歌决定"这件事（本轮不修，记在这里）
    //
    // 年份/流派在 `audio_works` 上是**专辑级**的，而现在由"**最后一首带该标签的曲目**"决定。
    // 所以一张专辑里若混着 `TYER=2013` 的 mp3 与没有年份的 flac，
    // 库里最终是哪个值取决于**扫描顺序**。上面那个证据就是这种情形
    // （专辑《活着》确实同时有这两份文件）。
    // ⇒ 真要精确，得把年份/流派下沉到**曲目级**（或按"专辑内多数/最早"取），
    //    那是 schema 级改动，见文档 §未解决。
    let _ = conn.execute(
        "UPDATE audio_works
         SET year  = CASE WHEN ?2 IS NULL THEN year  ELSE ?2 END,
             genre = CASE WHEN TRIM(IFNULL(?3, '')) = '' THEN genre ELSE ?3 END,
             updated_at = ?4
         WHERE id = ?1",
        rusqlite::params![
            audio_work_id,
            request.year.map(|v| v as i64),
            request.genre,
            store::now_ms()
        ],
    );

    // 判断是"新增"还是"覆盖已有"。
    let existed: bool = existing_id.is_some();

    let file_size = std::fs::metadata(&request.path)
        .map(|meta| meta.len() as i64)
        .unwrap_or(0);
    let content_hash = store::source_content_hash(std::path::Path::new(&request.path)).ok();
    let file_mtime = std::fs::metadata(&request.path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as i64);
    let content_changed = if let Some(previous) = previous_hash
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        content_hash
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|current| current != previous)
            .unwrap_or(false)
    } else {
        false
    };
    let replace_mode = replace_asset_id.is_some();
    let force_refresh_derived = replace_mode || content_changed;

    let unit_type = if request.content_kind == store::AUDIO_KIND_PODCAST {
        store::AUDIO_UNIT_EPISODE
    } else {
        store::AUDIO_UNIT_TRACK
    };

    let artist_for_asset = if replace_mode {
        match request
            .artist
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(artist) => artist.to_string(),
            None => target_artist
                .clone()
                .unwrap_or_else(|| infer_artist(None)),
        }
    } else {
        infer_artist(request.artist.as_deref())
    };

    let audio_asset_id = if replace_mode {
        let target_id = replace_asset_id.expect("replace mode requires target id");
        let updated = conn.execute(
            "UPDATE audio_assets
             SET file_name = ?2, local_path = ?3, file_size = ?4, content_hash = ?5,
                 file_mtime = ?6,
                 duration_secs = COALESCE(?7, duration_secs),
                 sample_rate = COALESCE(?8, sample_rate),
                 bit_depth = COALESCE(?9, bit_depth),
                 channels = COALESCE(?10, channels),
                 bitrate_kbps = COALESCE(?11, bitrate_kbps),
                 artist = ?12, title = ?13,
                 disc_no = COALESCE(?14, disc_no),
                 track_no = COALESCE(?15, track_no),
                 updated_at = ?16
             WHERE id = ?1",
            rusqlite::params![
                target_id,
                request.name,
                request.path,
                file_size,
                content_hash,
                file_mtime,
                request.duration_secs,
                request.sample_rate.map(|v| v as i64),
                request.bit_depth.map(|v| v as i64),
                request.channels.map(|v| v as i64),
                request.bitrate_kbps.map(|v| v as i64),
                artist_for_asset,
                title,
                request.disc_no.map(|v| v as i64),
                request.track_no.map(|v| v as i64),
                store::now_ms(),
            ],
        )?;
        if updated != 1 {
            bail!("要替换的音频记录未能更新：id={target_id}");
        }
        target_id
    } else {
        match store::upsert_audio_asset(
            &conn,
            audio_work_id,
            unit_type,
            &file_name_for_asset,
            &request.path,
            file_size,
            content_hash.as_deref(),
            request.duration_secs,
            request.sample_rate.map(|v| v as i64),
            request.bit_depth.map(|v| v as i64),
            request.channels.map(|v| v as i64),
            request.bitrate_kbps.map(|v| v as i64),
            // 同上：曲目行的艺术家缺失时也写占位名，别留空串
            // （艺术家分类页按 `a.artist` 分组，空串会变成匿名分组）
            Some(artist_for_asset.as_str()),
            Some(&title),
            request.disc_no.map(|v| v as i64),
            request.track_no.map(|v| v as i64),
        ) {
            Ok(id) => {
                if let Some(mtime) = file_mtime {
                    let _ = conn.execute(
                        "UPDATE audio_assets SET file_mtime = ?2 WHERE id = ?1",
                        rusqlite::params![id, mtime],
                    );
                }
                id
            }
            Err(error) => {
                // 曲目没写进去，就把**这次刚建的那张空专辑**撤掉。
                // 否则库里会留下一条点进去什么都没有的记录 —— 真机踩过：
                // `audio_assets` 缺 `title` 列时，导入报错但 `audio_works` 留下了 1 行。
                // 撤回失败不能掩盖真正的错误，所以只打日志。
                if created_work {
                    match store::purge_empty_audio_work(&conn, audio_work_id) {
                        Ok(true) => eprintln!("wenman: 写曲目失败，已撤回刚建的空专辑 #{audio_work_id}"),
                        Ok(false) => {}
                        Err(cleanup) => {
                            eprintln!("wenman: 撤回空专辑 #{audio_work_id} 失败：{cleanup}")
                        }
                    }
                }
                return Err(error);
            }
        }
    };

    // ========================================================================
    // 模块 7：导出内嵌封面 + 算环境色
    // ========================================================================
    //
    // 两件事一起做，因为它们是同一步的产物：封面图已经在手里，顺手算出主色，
    // 免得以后为了环境色再把每张封面解一遍。
    //
    // 封面是**专辑级**的：一张专辑只要第一首带封面的曲目说了算。
    // 已经导出过就不重复做（第二次导入同一张专辑时省掉解码开销）。
    let mut note = None;
    if let Some(app_data) = app_data {
        let already: Option<String> = conn
            .query_row(
                "SELECT cover_path FROM audio_works WHERE id = ?1",
                rusqlite::params![audio_work_id],
                |row| row.get(0),
            )
            .unwrap_or(None);
        let has_cover = already
            .as_deref()
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false);

        if !has_cover || force_refresh_derived {
            let source = Path::new(&request.path);
            match crate::audio::cover_bytes(source) {
                Ok(Some(bytes)) => {
                    let mime = crate::audio::cover_mime(source)
                        .unwrap_or_else(|| "image/jpeg".to_string());
                    match crate::audio::export_cover_to_dir(
                        app_data,
                        audio_work_id,
                        &bytes,
                        &mime,
                    ) {
                        Ok(relative) => {
                            // 环境色 + 缩略图：**失败都不算导入失败** —— 封面已经
                            // 存下来了，没有主色只是 UI 回退默认主题色，
                            // 没有缩略图只是列表少一张图。
                            // ⚠️ 存 `primary`（封面身份色），**不是** `player_bg`。
                            //
                            // 踩过这个坑：一开始存的是 `player_bg`，而它是
                            // "为播放页刻意压暗到近黑"的值（`PLAYER_LUMA` 那段），
                            // 结果 199 张专辑的环境色全是 `#282828`、`#2B2822`
                            // 这种灰 —— 完全看不出跟封面的关系，环境色等于白算。
                            //
                            // 正确分工：库里存 `primary`（有辨识度），
                            // 播放页要暗背景时在 UI 侧按亮度推导（`toward_luma` 的思路）。
                            let ambient = crate::ambient::extract_from_bytes(&bytes)
                                .ok()
                                .map(|color| color.primary.to_hex());
                            let thumb = crate::audio::cover_data_url(&bytes, 160);
                            if force_refresh_derived {
                                let _ = conn.execute(
                                    "UPDATE audio_works
                                     SET cover_path = ?2,
                                         ambient_color = ?3,
                                         cover_thumb = ?4,
                                         updated_at = ?5
                                     WHERE id = ?1",
                                    rusqlite::params![
                                        audio_work_id,
                                        relative,
                                        ambient,
                                        thumb,
                                        store::now_ms()
                                    ],
                                );
                            } else {
                                let _ = conn.execute(
                                    "UPDATE audio_works
                                     SET cover_path = ?2,
                                         ambient_color = COALESCE(ambient_color, ?3),
                                         cover_thumb = COALESCE(?4, cover_thumb),
                                         updated_at = ?5
                                     WHERE id = ?1",
                                    rusqlite::params![
                                        audio_work_id,
                                        relative,
                                        ambient,
                                        thumb,
                                        store::now_ms()
                                    ],
                                );
                            }
                        }
                        Err(error) => {
                            // 封面导出失败**不算导入失败**（曲目已经进库了），
                            // 但要让界面能说清"为什么这张专辑没有封面"。
                            // 调用方给的 note 优先级更高，所以这里只在没有 note 时填。
                            if note.is_none() {
                                note = Some(format!("封面导出失败：{error}"));
                            }
                        }
                    }
                }
                Ok(None) => {
                    if force_refresh_derived {
                        let _ = conn.execute(
                            "UPDATE audio_works
                             SET cover_path = NULL, ambient_color = NULL, cover_thumb = NULL,
                                 updated_at = ?2
                             WHERE id = ?1",
                            rusqlite::params![audio_work_id, store::now_ms()],
                        );
                    }
                }
                Err(error) => {
                    if note.is_none() {
                        note = Some(format!("封面读取失败：{error}"));
                    }
                }
            }
        }
    }

    // ========================================================================
    // 模块 11：读内嵌歌词，写进 `audio_assets.lyrics`
    // ========================================================================
    //
    // 判断口径是「**缺什么补什么**」——只在这条曲目还没有歌词时读。
    // 这样"以前导入过的曲库"会在下次重新导入时自动补上歌词，
    // 而已经读过的不会每次导入都重读一遍（一次读盘不贵，两百首就是几十秒）。
    //
    // 歌词读取失败**不算导入失败**（和封面同理）：曲目已经进库了，
    // 没有歌词只是歌词页显示"这首歌没有内嵌歌词"。
    let lyrics_present: bool = conn
        .query_row(
            "SELECT 1 FROM audio_assets WHERE id = ?1 AND TRIM(IFNULL(lyrics, '')) != ''",
            rusqlite::params![audio_asset_id],
            |_| Ok(()),
        )
        .is_ok();
    if !lyrics_present || force_refresh_derived {
        match crate::audio::lyrics(Path::new(&request.path)) {
            Ok(Some(text)) => {
                let _ = conn.execute(
                    "UPDATE audio_assets SET lyrics = ?2, updated_at = ?3 WHERE id = ?1",
                    rusqlite::params![audio_asset_id, text, store::now_ms()],
                );
            }
            Ok(None) => {
                if force_refresh_derived {
                    // 新文件确认没有歌词：清掉旧派生值，避免界面继续显示上一版的歌词。
                    let _ = conn.execute(
                        "UPDATE audio_assets SET lyrics = NULL, updated_at = ?2 WHERE id = ?1",
                        rusqlite::params![audio_asset_id, store::now_ms()],
                    );
                }
            }
            Err(error) => {
                if note.is_none() {
                    note = Some(format!("歌词读取失败：{error}"));
                }
            }
        }
    }

    // 音频文件结构/标签发生了导入事件：让桌面校验在下一轮补跑一次。
    // 只置 dirty，不在这里同步校验（校验是桌面后台的批处理）。
    let _ = crate::audio_validation::mark_audio_validation_dirty(&conn);
    // 新导入/替换/内容变化后，把这条音频排进后台刮削任务。
    // 已存在且字节没变的重复扫描不重排；任务队列负责 done/failed 去重。
    if enqueue_audio_enrich
        && request.content_kind == store::AUDIO_KIND_MUSIC
        && (existing_id.is_none() || replace_mode || content_changed)
    {
        let _ = store::requeue_audio_enrich_job(&conn, audio_asset_id);
    }

    Ok(AudioImportOutcome {
        path: request.path.clone(),
        name: request.name.clone(),
        title,
        album,
        content_kind: request.content_kind.clone(),
        audio_work_id: Some(audio_work_id),
        audio_asset_id: Some(audio_asset_id),
        replaced: existed,
        content_changed: replace_mode || content_changed,
        error: None,
        // 导入过程里产生的提示（比如封面导出失败）；调用方还可以再覆盖
        note,
    })
}

/// 批量导入音频。单个失败不影响其余（与 `import_items` 的口径一致）。
///
/// 每一项可以带一条**非致命提示**（`note`）—— 例如"标签读不出来，只按文件名入库"。
/// 有 note 的记录仍然是**成功**的，`error` 才是失败。
///
/// `app_data` 传了就顺手导出封面 + 算环境色（模块 7）；纯逻辑测试传 `None`。
pub fn import_audio_items(
    db: &Path,
    requests: &[(AudioImportRequest, Option<String>)],
    app_data: Option<&Path>,
) -> Vec<AudioImportOutcome> {
    requests
        .iter()
        .map(|(request, note)| match import_audio_item(db, request, app_data) {
            Ok(mut outcome) => {
                // 调用方给的 note 优先；没有就用导入过程里产生的（比如封面导出失败）
                if note.is_some() {
                    outcome.note = note.clone();
                }
                outcome
            }
            Err(error) => AudioImportOutcome {
                path: request.path.clone(),
                name: request.name.clone(),
                title: infer_title(request.title.as_deref(), &request.path),
                album: infer_album(
                    request.album.as_deref(),
                    &request.path,
                    request.folder_hint.as_deref(),
                    request.folder_root_name.as_deref(),
                ),
                content_kind: request.content_kind.clone(),
                audio_work_id: None,
                audio_asset_id: None,
                replaced: false,
                content_changed: false,
                error: Some(error.to_string()),
                note: note.clone(),
            },
        })
        .collect()
}

/// 给**已有专辑补封面**（返回处理了几张）。
///
/// ## 为什么需要这个
///
/// 封面的导出是在 `import_audio_item` 里做的，而导入有**判重**：
/// 已经导过的文件会被 `retain` 掉，根本走不到导出那一步。
///
/// 所以"封面功能比曲目晚做"时，老曲目永远补不上封面 —— 实测撞上过两次：
///   ① 先导入那首歌（那时还没有封面功能），后来加了导出，再跑导入被判重跳过；
///   ② 补了 `cover_path` 之后又加了 `cover_thumb` 缩略图，而这一版的判据是
///      "`cover_path` 为空才补"，于是已经有原图的那张**永远拿不到缩略图**。
///
/// 教训：**判据要写"缺什么补什么"，而不是"某个字段为空就整个重做"**。
/// 现在只要封面相关的三样有一样缺，就重新取一次。
///
/// ## 环境色是**覆盖**写入的（与另外两样不同）
///
/// `cover_path` / `cover_thumb` 是 `COALESCE`（本地有就不动），
/// 而 `ambient_color` 直接覆盖 —— 因为它曾经被写错过（存的是压暗过的
/// `player_bg`，199 张专辑全是灰的），那种错值必须能被算法重新算出的
/// 正确值盖掉。它不是用户手填的字段，重算没有副作用。
pub fn backfill_audio_covers(conn: &store::Connection, app_data: &Path) -> Result<usize> {
    let mut pending: Vec<(i64, String)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT w.id, a.local_path
             FROM audio_works w
             JOIN audio_assets a ON a.audio_work_id = w.id
             WHERE w.deleted_at IS NULL
               AND a.deleted_at IS NULL
               AND (TRIM(IFNULL(w.cover_path, '')) = ''
                    OR TRIM(IFNULL(w.cover_thumb, '')) = ''
                    OR TRIM(IFNULL(w.ambient_color, '')) = '')
               AND TRIM(IFNULL(a.local_path, '')) != ''
             GROUP BY w.id
             ORDER BY w.id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            pending.push(row?);
        }
    }

    let mut done = 0usize;
    for (work_id, local_path) in pending {
        let source = Path::new(&local_path);
        if !source.is_file() {
            continue;
        }
        let Ok(Some(bytes)) = crate::audio::cover_bytes(source) else {
            continue;
        };
        let mime = crate::audio::cover_mime(source).unwrap_or_else(|| "image/jpeg".to_string());
        // `export_cover_to_dir` 返回 `Result<_, String>`，而这里用的是 anyhow，
        // 所以显式转换一下（`?` 不会自动把 String 当 StdError）。
        let relative = crate::audio::export_cover_to_dir(app_data, work_id, &bytes, &mime)
            .map_err(|error| anyhow::anyhow!(error))?;
        let ambient = crate::ambient::extract_from_bytes(&bytes)
            .ok()
            .map(|color| color.primary.to_hex());
        let thumb = crate::audio::cover_data_url(&bytes, 160);
        conn.execute(
            "UPDATE audio_works
             SET cover_path = ?2,
                 ambient_color = COALESCE(?3, ambient_color),
                 cover_thumb = COALESCE(?4, cover_thumb),
                 updated_at = ?5
             WHERE id = ?1",
            rusqlite::params![work_id, relative, ambient, thumb, store::now_ms()],
        )?;
        done += 1;
    }
    Ok(done)
}

/// P07-1 / AUDIO-04：只补指定作品的全尺寸封面，不扫全库（`audio_work_cover` 的调用口径）。
pub fn backfill_audio_cover_for_work(
    conn: &store::Connection,
    app_data: &Path,
    work_id: i64,
) -> Result<usize> {
    let local_path: Option<String> = conn
        .query_row(
            "SELECT local_path FROM audio_assets
              WHERE audio_work_id = ?1 AND deleted_at IS NULL
                AND TRIM(IFNULL(local_path, '')) != ''
              LIMIT 1",
            rusqlite::params![work_id],
            |row| row.get(0),
        )
        .ok();
    let Some(local_path) = local_path else {
        return Ok(0);
    };
    let source = Path::new(&local_path);
    if !source.is_file() {
        return Ok(0);
    }
    let Ok(Some(bytes)) = crate::audio::cover_bytes(source) else {
        return Ok(0);
    };
    let mime = crate::audio::cover_mime(source).unwrap_or_else(|| "image/jpeg".to_string());
    let relative = crate::audio::export_cover_to_dir(app_data, work_id, &bytes, &mime)
        .map_err(|error| anyhow::anyhow!(error))?;
    let ambient = crate::ambient::extract_from_bytes(&bytes)
        .ok()
        .map(|color| color.primary.to_hex());
    let thumb = crate::audio::cover_data_url(&bytes, 160);
    conn.execute(
        "UPDATE audio_works
         SET cover_path = ?2,
             ambient_color = COALESCE(?3, ambient_color),
             cover_thumb = COALESCE(?4, cover_thumb),
             updated_at = ?5
         WHERE id = ?1",
        rusqlite::params![work_id, relative, ambient, thumb, store::now_ms()],
    )?;
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ⭐ 回归测试：**光秃秃的尾部数字也要认成章号**（2026-10-16）。
    ///
    /// # 用户报障的原文
    ///
    /// > 女仆教育这9章或者是这9节都是同样的等级，
    /// > 你怎么还整出了两个节，8个章节呢？这肯定不对。
    ///
    /// # 根因
    ///
    /// 用户的文件叫
    /// `(C107) [きょくちょ局 (きょくちょ)] メイド教育。9 -没落貴族瑠璃川椿- [中国翻訳] [种植园汉化组].zip`，
    /// 章号就是那个光秃秃的 `9`。而 `unit_chapter_no` 当时只从**三个来源**推：
    /// 调用方参数 / 包内元数据 / **包内页名** —— 唯独不看**文件名**。
    ///
    /// 判不出章号 ⇒ `unit_type` 落到 `'volume'` ⇒ 这 1 个文件被抬成"独立一卷"，
    /// 而同一系列另外 8 个文件是 `'chapter'` ⇒ **一个系列里出现两个等级**。
    #[test]
    fn bare_trailing_number_is_treated_as_chapter_not_volume() {
        let dir = std::env::temp_dir().join(format!(
            "wenman-chapter-number-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");

        let db = dir.join("wenman.db");
        // 真实形态：除了尾部那个数字，前面还有 (C107) 和一堆 [标注]
        let cbz =
            dir.join("(C107) [きょくちょ局 (きょくちょ)] メイド教育。9 [中国翻訳] [DL版].cbz");
        crate::store::make_test_cbz(&cbz, 3).expect("造测试 CBZ");

        let request = ImportRequest {
            path: cbz.to_string_lossy().to_string(),
            name: cbz
                .file_name()
                .map(|value| value.to_string_lossy().to_string())
                .unwrap_or_default(),
            work_title: "メイド教育。".to_string(),
            category: "manga".to_string(),
            format: "cbz".to_string(),
            volume_no: 1,
            chapter_no: None,
            chapter_title: None,
        };
        let result = import_item(&db, &request).expect("导入应该成功");

        let conn = crate::store::open_db(&db).expect("打开库");
        let (unit_type, chapter_no): (String, Option<f64>) = conn
            .query_row(
                "SELECT unit_type, chapter_no FROM assets WHERE work_id = ?1",
                rusqlite::params![result.work_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("读资产");

        assert_eq!(
            unit_type, "chapter",
            "文件名里带章号的文件必须判成 chapter（否则同一系列会出现两个等级）"
        );
        assert_eq!(
            chapter_no,
            Some(9.0),
            "章号应该是 9（从文件名尾部那个数字提取），实际 {chapter_no:?}"
        );
    }

    /// 反向保护：**显式「第N卷」不能被抢成「话」**。
    ///
    /// 上一条让文件名也参与章号判定之后，必须确认没有把真正的卷误判成话 ——
    /// 否则整卷结构的作品会被压平。
    #[test]
    fn explicit_volume_marker_stays_a_volume() {
        let dir = std::env::temp_dir().join(format!(
            "wenman-volume-marker-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");

        let db = dir.join("wenman.db");
        let cbz = dir.join("某作品 第3卷.cbz");
        crate::store::make_test_cbz(&cbz, 3).expect("造测试 CBZ");

        let request = ImportRequest {
            path: cbz.to_string_lossy().to_string(),
            name: "某作品 第3卷.cbz".to_string(),
            work_title: "某作品".to_string(),
            category: "manga".to_string(),
            format: "cbz".to_string(),
            volume_no: 3,
            chapter_no: None,
            chapter_title: None,
        };
        let result = import_item(&db, &request).expect("导入应该成功");

        let conn = crate::store::open_db(&db).expect("打开库");
        let unit_type: String = conn
            .query_row(
                "SELECT unit_type FROM assets WHERE work_id = ?1",
                rusqlite::params![result.work_id],
                |row| row.get(0),
            )
            .expect("读资产");

        assert_eq!(
            unit_type, "volume",
            "文件名里写明「第3卷」的必须留在 volume，不能被改成 chapter"
        );
    }

    /// 文件名带 R18 标记时，导入完成的那一刻作品就该被标成 R18 ——
    /// 不依赖任何在线渠道。
    #[test]
    fn import_marks_nsfw_from_filename() {
        let dir = std::env::temp_dir().join(format!(
            "wenman-import-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");

        let db = dir.join("wenman.db");
        let cbz = dir.join("某个作品 [R18].cbz");
        crate::store::make_test_cbz(&cbz, 3).expect("造测试 CBZ");

        let request = ImportRequest {
            path: cbz.to_string_lossy().to_string(),
            name: "某个作品 [R18].cbz".to_string(),
            work_title: "某个作品".to_string(),
            category: "manga".to_string(),
            format: "cbz".to_string(),
            volume_no: 1,
            chapter_no: None,
            chapter_title: None,
        };
        let result = import_item(&db, &request).expect("导入应该成功");

        let conn = crate::store::open_db(&db).expect("打开库");
        let metadata: Option<String> = conn
            .query_row(
                "SELECT metadata_json FROM works WHERE id = ?1",
                rusqlite::params![result.work_id],
                |row| row.get(0),
            )
            .expect("读元数据");
        let value: serde_json::Value =
            serde_json::from_str(&metadata.unwrap_or_else(|| "{}".to_string())).expect("解析 JSON");
        assert_eq!(
            value.get("nsfw").and_then(serde_json::Value::as_bool),
            Some(true),
            "文件名带 [R18] 时导入后应该就是 R18，实际：{value}"
        );

        // 反例：不带标记的文件名不该被标 R18
        let plain = dir.join("Zero no Tsukaima 第1卷.cbz");
        crate::store::make_test_cbz(&plain, 2).expect("造测试 CBZ");
        let plain_request = ImportRequest {
            path: plain.to_string_lossy().to_string(),
            name: "Zero no Tsukaima 第1卷.cbz".to_string(),
            work_title: "Zero no Tsukaima".to_string(),
            category: "manga".to_string(),
            format: "cbz".to_string(),
            volume_no: 1,
            chapter_no: None,
            chapter_title: None,
        };
        let plain_result = import_item(&db, &plain_request).expect("导入应该成功");
        let plain_metadata: Option<String> = conn
            .query_row(
                "SELECT metadata_json FROM works WHERE id = ?1",
                rusqlite::params![plain_result.work_id],
                |row| row.get(0),
            )
            .expect("读元数据");
        let plain_value: serde_json::Value = serde_json::from_str(
            &plain_metadata.unwrap_or_else(|| "{}".to_string()),
        )
        .expect("解析 JSON");
        assert_ne!(
            plain_value.get("nsfw").and_then(serde_json::Value::as_bool),
            Some(true),
            "没有 R18 标记的文件名不该被标 R18（Zero 里的 ero 不算）：{plain_value}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ========================================================================
    // 音频导入
    // ========================================================================

    use crate::store;

    fn audio_request(path: &str, album: Option<&str>, title: Option<&str>) -> AudioImportRequest {
        AudioImportRequest {
            path: path.to_string(),
            name: std::path::Path::new(path)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| path.to_string()),
            format: "flac".to_string(),
            content_kind: store::AUDIO_KIND_MUSIC.to_string(),
            album: album.map(str::to_string),
            title: title.map(str::to_string),
            artist: Some("歌手A".to_string()),
            album_artist: Some("歌手A".to_string()),
            track_no: Some(1),
            disc_no: Some(1),
            year: Some(2024),
            genre: Some("摇滚".to_string()),
            duration_secs: Some(237.3),
            sample_rate: Some(44_100),
            bit_depth: Some(16),
            channels: Some(2),
            bitrate_kbps: Some(836),
            // 老调用方口径：没给相对目录 → 仍走"父目录名"兜底
            folder_hint: None,
            folder_root_name: None,
        }
    }

    /// ⭐ 专辑归属：有标签用标签，没标签用**父目录名**；但不能拿内部路径顶替。
    ///
    /// 这条是实测逼出来的：`E:\音频\慢` 的 207 个文件**平铺**在同一个目录里
    /// （没有子目录），如果按"每个文件一张专辑"就会建出 207 张专辑；
    /// 如果全塞进一张"未知专辑"，那 `慢` 这个目录名承载的信息就白丢了。
    #[test]
    fn audio_album_inference_layers() {
        // 1）有专辑标签 → 用它
        assert_eq!(
            infer_album(Some("新长征路上的摇滚"), r"E:\音频\慢\01 - 假行僧.flac", None, None),
            "新长征路上的摇滚"
        );
        // 2）没标签（或空白）→ 用父目录名
        assert_eq!(infer_album(None, r"E:\音频\慢\01 - 假行僧.flac", None, None), "慢");
        assert_eq!(infer_album(Some("   "), r"E:\音频\慢\01.flac", None, None), "慢");
        // 3）连父目录都没有 → 不能返回空串（title 是 NOT NULL，空串无法辨认）
        assert_eq!(infer_album(None, "孤立文件.flac", None, None), UNKNOWN_ALBUM);
        // 4）给了相对目录就用它，**压过**物理父目录名
        assert_eq!(
            infer_album(None, r"E:\音频\慢\01.flac", Some("慢"), None),
            "慢"
        );
        assert_eq!(
            infer_album(
                None,
                "/data/user/0/com.wenman.app/files/saf-audio/72eae968/x.flac",
                Some("Rock/80s"),
                Some("Music")
            ),
            "Rock/80s"
        );
        // 5）⭐ 文件就在扫描根里（hint = 空串）→ 用**根自己的名字**，不是"未知专辑"
        //    （这是"重扫不涨行数"的关键：根名与镜像哈希无关，每轮都算出同一个串）
        assert_eq!(
            infer_album(
                None,
                "/data/user/0/com.wenman.app/files/saf-audio/72eae968/一眼一生.mp3",
                Some(""),
                Some("我的音乐")
            ),
            "我的音乐"
        );
        assert_eq!(
            infer_album(None, r"E:\音频\慢\01.flac", Some(""), Some("慢")),
            "慢"
        );
        // 6）空串 + 没有根名（老调用方）→ 才落到占位名
        assert_eq!(
            infer_album(None, "/tmp/a.mp3", Some(""), None),
            UNKNOWN_ALBUM
        );
    }

    /// ⭐ 回归：**没有专辑标签的曲子，专辑名不许是内部镜像目录名**。
    ///
    /// 真机夹具的原始现象（`真实曲库夹具与元数据审计.md` §3.2 B）：
    /// 3 首没专辑标签的歌，专辑名显示成 `72eae968`，而同一个文件从
    /// `primary:Music` 那一路扫进来时又变成 `我的音乐` —— 同一首歌进了两张专辑。
    #[test]
    fn no_album_tag_never_falls_back_to_mirror_hash() {
        const MIRROR: &str = "/data/user/0/com.wenman.app/files/saf-audio/72eae968/一眼一生 - 牧童.mp3";
        // 扫描器给了"文件夹就是根"的信息 → 用根名，绝不是哈希
        assert_eq!(infer_album(None, MIRROR, Some(""), Some("我的音乐")), "我的音乐");
        assert_eq!(infer_album(Some("  "), MIRROR, Some(""), Some("我的音乐")), "我的音乐");
        // 就算调用方没给 hint（老路径），父目录名是 `saf-audio/<hash>` 里那一段 → 也不算数
        assert_eq!(infer_album(None, MIRROR, None, None), UNKNOWN_ALBUM);
        // 给了根名就用根名（这条路上物理父目录名是哈希）
        assert_eq!(infer_album(None, MIRROR, None, Some("我的音乐")), "我的音乐");
        // ⚠️ 哈希**不是**判据：用户真有个目录叫这个名字时照用
        assert_eq!(infer_album(None, r"E:\音频\72eae968\x.flac", None, None), "72eae968");
        // 镜像里**保留了相对路径**的那一份（logcat：`13f7ce25/我的音乐/…`）
        // 父目录名是用户起的名字 → 照用（不能因为它在镜像里就连真的目录名一起丢）
        assert_eq!(
            infer_album(
                None,
                "/data/user/0/com.wenman.app/files/saf-audio/13f7ce25/我的音乐/无地自容.mp3",
                None,
                None
            ),
            "我的音乐"
        );
        // 占位判据本身
        assert!(album_label_is_placeholder(""));
        assert!(album_label_is_placeholder("   "));
        assert!(album_label_is_placeholder("saf-audio"));
        assert!(!album_label_is_placeholder("72eae968"), "形态像哈希不是判据");
        assert!(!album_label_is_placeholder(UNKNOWN_ALBUM));
    }

    /// ⭐⭐ 验收：**同一个文件连续重扫 3 次，库行数不变**（真机踩过的那个 bug）。
    ///
    /// 真机现象（夹具线在 1146 上实测）：`梁博-苦与乐.wav` 一度 **6 条**、
    /// `青丝 - 时光胶囊.flac` 5 条、`一眼一生 - 牧童.mp3` 4 条，
    /// **分属 `慢` / `72eae968` / `我的音乐` / `未知专辑` 六张专辑**，
    /// 库总数在 **237 / 248 / 252** 之间漂。
    ///
    /// 根因：专辑名就是 work 的身份键，而它曾经**随扫描路径变**
    /// （相对目录 / 镜像哈希 / 物理父目录名 / 占位名，四个值）。
    /// 现在专辑名只由 `(专辑标签, 相对扫描根的目录, 扫描根的名字)` 决定 ——
    /// 这三个量在**同一个根**上每轮都一样，所以重扫是纯 upsert。
    ///
    /// 这个用例走的是**真实 SAF 镜像路径形态**（`…/saf-audio/<hash>/<名字>/`），
    /// 也就是真机上那条路 —— 不是手编的干净路径。
    #[test]
    fn rescanning_the_same_root_three_times_does_not_grow_the_library() {
        let dir = std::env::temp_dir().join(format!("wenman-rescan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let db = dir.join("wenman.db");

        /// 夹具：三首**没有专辑标签**的歌，路径就是真机那条镜像路径
        /// （`/data/user/0/com.wenman.app/files/saf-audio/<hash>/我的音乐/<file>`）。
        fn fixture() -> Vec<(AudioImportRequest, Option<String>)> {
            [
                ("一眼一生 - 牧童.mp3", "一眼一生"),
                ("青丝 - 时光胶囊.flac", "青丝"),
                ("梁博-苦与乐.wav", "苦与乐"),
            ]
            .iter()
            .map(|(file, title)| {
                let mut request = audio_request(
                    &format!(
                        "/data/user/0/com.wenman.app/files/saf-audio/72eae968/我的音乐/{file}"
                    ),
                    None, // ⚠️ **没有专辑标签** —— 这正是出问题的那一档
                    None,
                );
                request.title = Some(title.to_string());
                /* 扫描器给出的三个量（`local_folders.rs::scan_one`）：
                   hint = ""（文件就在根里）、root_name = 用户选的那个目录名。
                   ⚠️ 其中**没有一处**来自 `local_path` 的哈希那一段。 */
                request.folder_hint = Some(String::new());
                request.folder_root_name = Some("我的音乐".to_string());
                (request, None)
            })
            .collect()
        }

        let counts = |db: &std::path::Path| -> (i64, i64) {
            let conn = store::open_db(db).expect("打开库");
            (
                conn.query_row("SELECT COUNT(*) FROM audio_assets", [], |row| row.get(0))
                    .expect("数曲目"),
                conn.query_row("SELECT COUNT(*) FROM audio_works", [], |row| row.get(0))
                    .expect("数专辑"),
            )
        };

        // 第 1 轮：3 首进库 —— 1 条 asset/首、1 张专辑
        let first = import_audio_items(&db, &fixture(), None);
        assert_eq!(first.len(), 3);
        for outcome in &first {
            assert!(outcome.error.is_none(), "不该失败：{:?}", outcome.error);
            assert_eq!(outcome.album, "我的音乐", "专辑名必须是用户那个目录名，不是哈希");
        }
        let after_first = counts(&db);
        assert_eq!(after_first, (3, 1), "第一轮：3 条曲目、1 张专辑");

        // 第 2、3 轮：**同一批文件再扫两遍** —— 必须全是 upsert，行数一动不动
        for round in 2..=3 {
            let outcomes = import_audio_items(&db, &fixture(), None);
            for outcome in &outcomes {
                assert!(outcome.error.is_none(), "第 {round} 轮不该失败：{:?}", outcome.error);
                assert_eq!(outcome.album, "我的音乐", "第 {round} 轮的专辑名不许变");
                assert!(outcome.replaced, "第 {round} 轮应该是覆盖已有行，不是新建");
            }
            assert_eq!(
                counts(&db),
                after_first,
                "第 {round} 轮之后库行数必须与第一轮相同（真机那个 bug 就是这里涨的）"
            );
        }

        // 库里的专辑名逐条查一遍：只有一张，且名字里**不含**镜像哈希
        let conn = store::open_db(&db).expect("打开库");
        let titles: Vec<String> = {
            let mut stmt = conn.prepare("SELECT title FROM audio_works").expect("准备查询");
            let rows = stmt.query_map([], |row| row.get::<_, String>(0)).expect("查专辑名");
            rows.map(|row| row.expect("读专辑名")).collect()
        };
        assert_eq!(titles, vec!["我的音乐".to_string()]);
        let assets: i64 = conn
            .query_row("SELECT COUNT(*) FROM audio_assets", [], |row| row.get(0))
            .expect("数曲目");
        assert_eq!(assets, 3, "3 个文件就必须是 3 条 asset（不是 6/9 条）");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ⭐「同一首歌不会进两张专辑」的判据：专辑名只由
    /// `(专辑标签, 相对扫描根的目录, 扫描根的名字)` 决定，**与 `local_path` 无关**。
    ///
    /// 所以同一个文件被两个扫描根扫到（副本目录名不同、hint 与根名相同）时，
    /// 算出来的专辑名与专辑 id 必须完全相同。
    #[test]
    fn same_song_lands_in_one_album_whatever_the_root_is() {
        let dir = std::env::temp_dir().join(format!("wenman-one-album-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let db = dir.join("wenman.db");

        let mut first = audio_request(
            "/data/user/0/com.wenman.app/files/saf-audio/72eae968/牧童/一眼一生.mp3",
            None,
            Some("一眼一生"),
        );
        first.folder_hint = Some("牧童".to_string());
        first.folder_root_name = Some("我的音乐".to_string());
        // 同一个文件、同一段相对路径，但落点换了扫描根 / 换了副本目录名
        let mut second = audio_request(
            "/data/user/0/com.wenman.app/files/saf-audio/13f7ce25/我的音乐/牧童/一眼一生.mp3",
            None,
            Some("一眼一生"),
        );
        second.folder_hint = Some("牧童".to_string());
        second.folder_root_name = Some("我的音乐".to_string());

        let batch = vec![(first, None), (second, None)];
        let outcomes = import_audio_items(&db, &batch, None);
        assert_eq!(outcomes.len(), 2);
        for outcome in &outcomes {
            assert!(outcome.error.is_none(), "不该失败：{:?}", outcome.error);
            assert_eq!(outcome.album, "牧童", "专辑名必须是相对目录，不是哈希");
        }
        assert_eq!(
            outcomes[0].audio_work_id, outcomes[1].audio_work_id,
            "同一首歌（同标签 + 同相对目录 + 同根名）不能在两张专辑里"
        );

        let conn = store::open_db(&db).expect("打开库");
        let albums: i64 = conn
            .query_row("SELECT COUNT(*) FROM audio_works", [], |row| row.get(0))
            .expect("数专辑");
        assert_eq!(albums, 1, "只能有一张专辑");
        let titles: Vec<String> = {
            let mut stmt = conn.prepare("SELECT title FROM audio_works").expect("准备查询");
            let rows = stmt.query_map([], |row| row.get::<_, String>(0)).expect("查专辑名");
            rows.map(|row| row.expect("读专辑名")).collect()
        };
        assert_eq!(titles, vec!["牧童".to_string()], "库里不该出现镜像哈希当专辑名");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ⭐ 艺术家 / 专辑艺术家缺失 → 包里那个占位名，不是空串、更不是路径。
    ///
    /// 逐处核对过：`parent_folder_label` 全仓只有 `infer_album` 一个调用点
    /// （`grep parent_folder_label` 命中本文件 2 处），
    /// 所以艺术家这一侧**从来没有过**"拿路径顶替"的问题 —— 缺的是"缺失时留空串"。
    #[test]
    fn missing_artist_falls_back_to_package_string() {
        assert_eq!(infer_artist(Some("黑豹乐队")), "黑豹乐队");
        assert_eq!(infer_artist(None), UNKNOWN_ARTIST);
        assert_eq!(infer_artist(Some("   ")), UNKNOWN_ARTIST);
        assert_eq!(UNKNOWN_ARTIST, "未知艺术家");
        // 包里原文逐个钉住（出处见常量注释：qzout/aapt2_res.txt L70610–L70769）
        assert_eq!(UNKNOWN_ALBUM, "未知专辑");
        assert_eq!(UNKNOWN_GENRE, "未知流派");
        assert_eq!(UNKNOWN_YEAR, "未知年份");
    }

    /// 曲名兜底：标签 → 文件名（去扩展名）。
    #[test]
    fn audio_title_inference() {
        assert_eq!(
            infer_title(Some("假行僧"), r"E:\音频\慢\08. 崔健 - 假行僧.flac"),
            "假行僧"
        );
        assert_eq!(infer_title(None, r"E:\音频\慢\08. 崔健 - 假行僧.flac"), "08. 崔健 - 假行僧");
        assert_eq!(infer_title(Some("  "), r"E:\音频\慢\a.mp3"), "a");
    }

    /// ⭐⭐ 专辑级字段（年份/流派）**以本次解析到的值为准** —— 重扫必须能改掉旧值。
    ///
    /// ## 这个用例钉的是哪个真 bug
    ///
    /// 真机证据（2026-10-07 元数据核账，`_ak/真实曲库夹具与元数据审计.md` §10.6）：
    /// `活着 - 郝云.flac` 库里年份 = **2013**，而这个文件的源侧**没有可用年份**
    /// （Vorbis 只有 `DATE=CoolSou` 这个坏值；2013 来自同专辑的 mp3 版本）。
    /// 旧写法是 `year = COALESCE(year, ?2)` —— 语义是"**库里已经有值就不动**" ⇒
    /// **第一次写进去的值把后来的永远锁住**，用户补标签/换文件之后重扫也改不掉。
    ///
    /// ## 本用例覆盖的三种走向
    ///
    /// | 第 1 次 | 第 2 次 | 期望 |
    /// |---|---|---|
    /// | `year=None` | `year=2013` | **2013**（有值就覆盖） |
    /// | `year=2013` | `year=None` | **2013**（没有值就保留 —— `None` 分不清"源没有"与"这次没解析"） |
    /// | `year=2013` | `year=2001` | **2001**（以最后一次解析到的为准） |
    ///
    /// 流派同理（并且额外覆盖"空串不覆盖"那一档）。
    #[test]
    fn album_level_fields_follow_the_latest_parse() {
        let dir = std::env::temp_dir().join(format!("wenman-work-fields-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let db = dir.join("wenman.db");

        let path = r"E:\音频\慢\活着 - 郝云.flac";
        let read = || -> (Option<i64>, Option<String>) {
            let conn = store::open_db(&db).expect("打开库");
            conn.query_row("SELECT year, genre FROM audio_works", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .expect("读专辑")
        };
        let import = |year: Option<u32>, genre: Option<&str>| {
            let mut request = audio_request(path, Some("活着"), Some("活着"));
            request.year = year;
            request.genre = genre.map(str::to_string);
            let outcomes = import_audio_items(&db, &[(request, None)], None);
            assert!(outcomes[0].error.is_none(), "导入不该失败：{:?}", outcomes[0].error);
        };

        // ① 先扫一版**没有年份**的（源侧那个 flac 就是这一档）
        import(None, None);
        assert_eq!(read(), (None, None), "第一次没有年份就该是空");

        // ② 再扫一版**有年份**的（同专辑的 mp3 版本 TYER=2013）→ 必须写进去
        import(Some(2013), Some("民谣"));
        assert_eq!(
            read(),
            (Some(2013), Some("民谣".to_string())),
            "源里有了年份/流派就必须更新上去（旧写法在这里被 COALESCE 挡住）"
        );

        // ③ 再扫一版**年份不同**的 → 以最后一次为准（不是"先写者赢"）
        import(Some(2001), Some("摇滚"));
        assert_eq!(
            read(),
            (Some(2001), Some("摇滚".to_string())),
            "年份/流派都要以最后一次解析到的值为准"
        );

        // ④ 再扫一版**没有年份**的 → 保留旧值（`None` 分不清"源没有"与"这次没解析"，
        //    所以不能拿它当"确认没有"去清空；否则云端同步会把本地扫出来的好值抹掉）
        import(None, None);
        assert_eq!(
            read(),
            (Some(2001), Some("摇滚".to_string())),
            "`None` 必须保留旧值，不许清空"
        );

        // ⑤ 空串流派：**不覆盖**（与 `None` 同档；真机里"空串"是"这个标签是空的"）
        import(None, Some("   "));
        assert_eq!(
            read(),
            (Some(2001), Some("摇滚".to_string())),
            "空串/空白流派不许把旧值抹掉"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 端到端：导入两首同专辑的歌 → 只建**一张**专辑，两条曲目，字段落对。
    #[test]
    fn imports_audio_tracks_into_one_album() {
        let dir = std::env::temp_dir().join(format!("wenman-audio-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let db = dir.join("wenman.db");

        let requests = vec![
            audio_request(r"E:\音频\慢\01 - 假行僧.flac", Some("新长征路上的摇滚"), Some("假行僧")),
            audio_request(r"E:\音频\慢\02 - 一无所有.flac", Some("新长征路上的摇滚"), Some("一无所有")),
        ];
        // 批量接口收的是 (请求, 非致命提示)
        let batch: Vec<_> = requests.iter().cloned().map(|r| (r, None)).collect();
        let outcomes = import_audio_items(&db, &batch, None);
        assert_eq!(outcomes.len(), 2);
        for outcome in &outcomes {
            assert!(outcome.error.is_none(), "不该失败：{:?}", outcome.error);
            assert_eq!(outcome.album, "新长征路上的摇滚");
            assert!(outcome.audio_work_id.is_some());
            assert!(outcome.audio_asset_id.is_some());
            assert!(!outcome.replaced, "首次导入不该是覆盖");
        }

        let conn = store::open_db(&db).expect("打开库");
        // 只有一张专辑
        let albums: i64 = conn
            .query_row("SELECT COUNT(*) FROM audio_works", [], |row| row.get(0))
            .expect("数专辑");
        assert_eq!(albums, 1, "同专辑的两首歌不该建出两张专辑");
        // 两条曲目
        let tracks: i64 = conn
            .query_row("SELECT COUNT(*) FROM audio_assets", [], |row| row.get(0))
            .expect("数曲目");
        assert_eq!(tracks, 2);
        // 曲名与技术信息都落了
        let (title, artist, rate, bits, unit): (Option<String>, Option<String>, Option<i64>, Option<i64>, String) =
            conn.query_row(
                "SELECT title, artist, sample_rate, bit_depth, unit_type FROM audio_assets
                 WHERE file_name = '01 - 假行僧.flac'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .expect("读曲目");
        assert_eq!(title.as_deref(), Some("假行僧"));
        assert_eq!(artist.as_deref(), Some("歌手A"));
        assert_eq!(rate, Some(44_100));
        assert_eq!(bits, Some(16));
        assert_eq!(unit, store::AUDIO_UNIT_TRACK);
        // 年份/流派落在专辑上
        let (year, genre): (Option<i64>, Option<String>) = conn
            .query_row("SELECT year, genre FROM audio_works", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .expect("读专辑");
        assert_eq!(year, Some(2024));
        assert_eq!(genre.as_deref(), Some("摇滚"));

        // 再导一次：应识别为"覆盖"而不是新增
        let again = import_audio_items(&db, &batch, None);
        assert!(again.iter().all(|o| o.replaced), "重复导入应标记为覆盖");
        let tracks_after: i64 = conn
            .query_row("SELECT COUNT(*) FROM audio_assets", [], |row| row.get(0))
            .expect("数曲目");
        assert_eq!(tracks_after, 2, "重复导入不该新增曲目");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_audio_source_keeps_uid_and_reports_changed_content() {
        let dir = std::env::temp_dir().join(format!(
            "wenman-audio-replace-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let db = dir.join("wenman.db");

        let first = dir.join("01 - 原文件.flac");
        std::fs::write(&first, b"original bytes").expect("写原文件");
        let path = first.to_string_lossy().to_string();
        let request = audio_request(&path, Some("专辑A"), Some("歌曲A"));
        let outcome = import_audio_item(&db, &request, None).expect("首次导入");
        let asset_id = outcome.audio_asset_id.expect("asset id");
        let (uid_before, hash_before, remote_before): (String, String, Option<i64>) = {
            let conn = store::open_db(&db).expect("库");
            store::set_audio_asset_remote(&conn, asset_id, -100, 900).expect("set remote");
            conn.query_row(
                "SELECT uid, content_hash, remote_message_id FROM audio_assets WHERE id = ?1",
                rusqlite::params![asset_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("读回")
        };
        assert_eq!(remote_before, Some(900));

        // 同路径内容变化：复用同一行/uid，标记 content_changed；remote 等新上传成功再切。
        std::fs::write(&first, b"updated bytes").expect("更新文件");
        let updated = import_audio_item(&db, &request, None).expect("更新导入");
        assert_eq!(updated.audio_asset_id, Some(asset_id));
        assert!(updated.replaced);
        assert!(updated.content_changed);
        {
            let conn = store::open_db(&db).expect("库");
            let (uid_after, hash_after, remote_after): (String, String, Option<i64>) = conn
                .query_row(
                    "SELECT uid, content_hash, remote_message_id FROM audio_assets WHERE id = ?1",
                    rusqlite::params![asset_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .expect("读回");
            assert_eq!(uid_after, uid_before);
            assert_ne!(hash_after, hash_before);
            assert_eq!(remote_after, Some(900), "替换上传成功前旧 remote 必须保留");
        }

        // 显式替换成新文件名/新路径：仍靠 uid 认人；文件名更新，remote 保留。
        let second = dir.join("02 - 处理后.flac");
        std::fs::write(&second, b"processed bytes").expect("写新文件");
        let replaced = replace_audio_item(
            &db,
            &audio_request(&second.to_string_lossy(), Some("其他专辑"), Some("歌曲A")),
            None,
            asset_id,
        )
        .expect("显式替换");
        assert_eq!(replaced.audio_asset_id, Some(asset_id));
        assert!(replaced.replaced);
        assert!(replaced.content_changed);
        let conn = store::open_db(&db).expect("库");
        let (uid_after, name_after, remote_after): (String, String, Option<i64>) = conn
            .query_row(
                "SELECT uid, file_name, remote_message_id FROM audio_assets WHERE id = ?1",
                rusqlite::params![asset_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("读回");
        assert_eq!(uid_after, uid_before);
        assert_eq!(name_after, "02 - 处理后.flac");
        assert_eq!(remote_after, Some(900));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_import_queues_enrich_job_and_enrichment_replacement_does_not_loop() {
        let dir = std::env::temp_dir().join(format!(
            "wenman-audio-enrich-job-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let db = dir.join("wenman.db");
        let file = dir.join("01 - 测试.flac");
        std::fs::write(&file, b"first bytes").expect("写音频文件");
        let path = file.to_string_lossy().to_string();
        let request = audio_request(&path, Some("测试专辑"), Some("测试歌曲"));
        let outcome = import_audio_item(&db, &request, None).expect("导入");
        let asset_id = outcome.audio_asset_id.expect("asset id");
        let job_status = |db: &std::path::Path| -> Option<String> {
            let conn = store::open_db(db).expect("库");
            conn.query_row(
                "SELECT status FROM jobs WHERE job_type = ?1 AND entity_id = ?2",
                rusqlite::params![store::AUDIO_ENRICH_JOB_TYPE, asset_id.to_string()],
                |row| row.get(0),
            )
            .ok()
        };
        assert_eq!(job_status(&db).as_deref(), Some("pending"));
        {
            let conn = store::open_db(&db).expect("库");
            conn.execute(
                "UPDATE jobs SET status = 'done' WHERE job_type = ?1 AND entity_id = ?2",
                rusqlite::params![store::AUDIO_ENRICH_JOB_TYPE, asset_id.to_string()],
            )
            .expect("标记任务完成");
        }
        replace_audio_item_for_enrichment(&db, &request, None, asset_id)
            .expect("刮削自身刷新数据库");
        assert_eq!(
            job_status(&db).as_deref(),
            Some("done"),
            "刮削模块自己更新数据库时不能再把自己排回任务"
        );
        std::fs::write(&file, b"changed bytes").expect("改文件内容");
        import_audio_item(&db, &request, None).expect("内容变化重新导入");
        assert_eq!(
            job_status(&db).as_deref(),
            Some("pending"),
            "内容变化后应重新排音频刮削任务"
        );
        {
            let conn = store::open_db(&db).expect("库");
            assert!(
                store::audio_assets_missing_enrichment(&conn, 10)
                    .expect("查询缺元数据资产")
                    .is_empty(),
                "已有刮削任务时不应重复选入"
            );
            conn.execute(
                "DELETE FROM jobs WHERE job_type = ?1 AND entity_id = ?2",
                rusqlite::params![store::AUDIO_ENRICH_JOB_TYPE, asset_id.to_string()],
            )
            .expect("删任务");
            assert!(
                store::audio_assets_missing_enrichment(&conn, 10)
                    .expect("查询缺元数据资产")
                    .contains(&asset_id),
                "没有任务的缺字段资产应被后台补选"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ⭐ 写曲目失败时，**刚建的空专辑必须被撤掉**。
    ///
    /// 真机踩过：`audio_assets` 缺 `title` 列那次，导入报错但库里留下了
    /// `audio_works` 1 行、`audio_assets` 0 行 —— 用户在播放器里会看到一个
    /// 点进去什么都没有的专辑。先建专辑再写曲目这个顺序没法避免（曲目要外键），
    /// 所以只能靠补偿。
    ///
    /// 怎么造失败：`audio_assets` 有 `CHECK (unit_type IN ('track','episode'))`，
    /// 传一个非法 unit_type 就能让写入必然失败，而专辑已经建好了。
    #[test]
    fn failed_track_write_rolls_back_the_empty_album() {
        let dir = std::env::temp_dir().join(format!("wenman-rollback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let db = dir.join("wenman.db");

        let conn = store::open_db(&db).expect("打开库");
        let album = "注定要撤掉的专辑";
        let before: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM audio_works WHERE title = ?1",
                rusqlite::params![album],
                |row| row.get(0),
            )
            .expect("数专辑");
        assert_eq!(before, 0, "前置条件：这张专辑还不存在");

        // 这里直接验补偿路径用到的那个函数（`purge_empty_audio_work`）。
        // 造"写曲目失败"需要让 upsert 真的报错，而唯一稳定的失败点是
        // unit_type 非法 —— 但那由 content_kind 决定，`import_audio_item`
        // 传不出非法值。所以分两步验：先验撤回函数本身，再验反向保护。
        let (album_id, created) =
            store::get_or_create_audio_work(&conn, store::AUDIO_KIND_MUSIC, album, Some("某人"))
                .expect("建专辑");
        assert!(created, "第一次应该是新建");

        // 还没有曲目 → purge 应该成功
        let purged = store::purge_empty_audio_work(&conn, album_id).expect("撤回");
        assert!(purged, "空专辑应该能被撤回");
        let after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM audio_works WHERE title = ?1",
                rusqlite::params![album],
                |row| row.get(0),
            )
            .expect("再数专辑");
        assert_eq!(after, 0, "撤回之后不该还有这张专辑");

        // ⭐ 反向保护：已经有曲目的专辑**绝不能**被 purge 掉
        let (kept_id, _) =
            store::get_or_create_audio_work(&conn, store::AUDIO_KIND_MUSIC, album, Some("某人"))
                .expect("重建专辑");
        store::upsert_audio_asset(
            &conn, kept_id, store::AUDIO_UNIT_TRACK, "a.flac", "C:/a.flac", 1,
            None, None, None, None, None, None, None, None, None, None,
        )
        .expect("写一条曲目");
        let purged2 = store::purge_empty_audio_work(&conn, kept_id).expect("再撤回");
        assert!(!purged2, "有曲目的专辑不该被撤回");
        let still_there: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM audio_works WHERE id = ?1",
                rusqlite::params![kept_id],
                |row| row.get(0),
            )
            .expect("查专辑");
        assert_eq!(still_there, 1, "有曲目的专辑必须留着");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ⭐ 同步灌进来的音频：**幂等、且不覆盖本地已听过的曲目**。
    ///
    /// 这是手机能播歌的前置条件 —— 播放要知道"在哪个频道的哪条消息"，
    /// 而那个信息只存在桌面端，只能靠索引传过来。
    ///
    /// 两条不变量都要守住：
    ///  · 反复应用同一份索引不该重复插入（App 每次启动都会读缓存索引）
    ///  · 索引里没有的曲目**不能被删掉**（同步是单向补充，不是镜像）
    #[test]
    fn synced_audio_is_idempotent_and_never_deletes_locals() {
        let dir = std::env::temp_dir().join(format!("wenman-sync-audio-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let db = dir.join("wenman.db");
        let conn = store::open_db(&db).expect("打开库");

        // 先手动放一首"本地已听过"的曲目，它不在索引里
        let (local_album, _) =
            store::get_or_create_audio_work(&conn, store::AUDIO_KIND_MUSIC, "本地专辑", None)
                .expect("建本地专辑");
        store::upsert_audio_asset(
            &conn, local_album, store::AUDIO_UNIT_TRACK, "local-only.flac", "C:/x.flac",
            111, None, None, None, None, None, None, None, Some("本地独有"), None, None,
        )
        .expect("写本地曲目");

        let album = store::SyncedAudioAlbum {
            content_kind: store::AUDIO_KIND_MUSIC.to_string(),
            title: "黑豹1".to_string(),
            album_artist: Some("黑豹乐队".to_string()),
            year: Some(1991),
            genre: None,
            ambient_color: Some("#8B1A1A".to_string()),
            cover_thumb: None,
            tracks: vec![store::SyncedAudioTrack {
                file_name: "无地自容 - 黑豹乐队.mp3".to_string(),
                title: Some("无地自容".to_string()),
                artist: Some("黑豹乐队".to_string()),
                disc_no: None,
                track_no: Some(1),
                duration_secs: Some(335.0),
                sample_rate: Some(44_100),
                bit_depth: None,
                channels: Some(2),
                bitrate_kbps: Some(128),
                file_size: 5_433_445,
                remote_channel_id: Some(-1_004_409_347_842),
                remote_message_id: Some(3),
                ..Default::default()
            }],
        };

        // ① 第一次应用：新增 1
        let (inserted, updated) =
            store::apply_synced_audio(&conn, std::slice::from_ref(&album)).expect("应用");
        assert_eq!((inserted, updated), (1, 0), "首次应用应新增 1 首");

        // ② 再应用一次：更新 1、新增 0（App 每次启动都读缓存索引，必须幂等）
        let (inserted2, updated2) =
            store::apply_synced_audio(&conn, std::slice::from_ref(&album)).expect("重复应用");
        assert_eq!((inserted2, updated2), (0, 1), "重复应用不该重复插入");

        // ③ 远程定位必须落对 —— 这是能不能播的关键
        let (channel, message): (Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT remote_channel_id, remote_message_id FROM audio_assets
                 WHERE file_name = '无地自容 - 黑豹乐队.mp3'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("读远程定位");
        assert_eq!(channel, Some(-1_004_409_347_842));
        assert_eq!(message, Some(3));

        // ④ 手机上的 local_path 应为空（文件在 Telegram 上，不在本地）
        let local_path: String = conn
            .query_row(
                "SELECT local_path FROM audio_assets WHERE file_name = '无地自容 - 黑豹乐队.mp3'",
                [],
                |row| row.get(0),
            )
            .expect("读 local_path");
        assert!(local_path.is_empty(), "同步来的曲目不该假装有本地文件");

        // ⑤ 索引里没有的本地曲目**必须还在**（同步不是镜像）
        let local_still: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM audio_assets WHERE file_name = 'local-only.flac'",
                [],
                |row| row.get(0),
            )
            .expect("查本地曲目");
        assert_eq!(local_still, 1, "同步不该删掉本地已有的曲目");

        // ⑥ 环境色也灌进来了
        let ambient: Option<String> = conn
            .query_row(
                "SELECT ambient_color FROM audio_works WHERE title = '黑豹1'",
                [],
                |row| row.get(0),
            )
            .expect("读环境色");
        assert_eq!(ambient.as_deref(), Some("#8B1A1A"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 播客用 `episode`，且走独立的组合名（不与音乐混表）。
    #[test]
    fn imports_podcast_episodes_separately_from_music() {
        let dir = std::env::temp_dir().join(format!("wenman-podcast-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let db = dir.join("wenman.db");

        let mut episode = audio_request(r"E:\播客\某组合\第1期.flac", Some("某组合"), Some("第1期"));
        episode.content_kind = store::AUDIO_KIND_PODCAST.to_string();
        episode.track_no = None;
        episode.disc_no = None;

        let outcomes = import_audio_items(&db, &[(episode, None)], None);
        assert!(outcomes[0].error.is_none(), "{:?}", outcomes[0].error);

        let conn = store::open_db(&db).expect("打开库");
        let (kind, unit): (String, String) = conn
            .query_row(
                "SELECT w.content_kind, a.unit_type
                 FROM audio_assets a JOIN audio_works w ON w.id = a.audio_work_id",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("读播客");
        assert_eq!(kind, store::AUDIO_KIND_PODCAST);
        assert_eq!(unit, store::AUDIO_UNIT_EPISODE, "播客的单元类型必须是 episode");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 一首标签残缺的歌（没有专辑、没有曲号）也必须能导入 ——
    /// 真实素材里这是常态（207 个文件里标题/艺术家各有 2 个缺失）。
    #[test]
    fn imports_untagged_track_without_failing() {
        let dir = std::env::temp_dir().join(format!("wenman-untagged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let db = dir.join("wenman.db");

        let mut bare = audio_request(r"E:\音频\慢\没标签.flac", None, None);
        bare.artist = None;
        bare.album_artist = None;
        bare.track_no = None;
        bare.disc_no = None;
        bare.year = None;
        bare.genre = None;

        let outcomes = import_audio_items(&db, &[(bare, None)], None);
        assert!(outcomes[0].error.is_none(), "{:?}", outcomes[0].error);
        assert_eq!(outcomes[0].album, "慢", "没专辑标签时用目录名");
        assert_eq!(outcomes[0].title, "没标签", "没标题时用文件名");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod manga_update_probe {
    use super::*;

    fn pages(dir: &std::path::Path, n: usize) {
        std::fs::create_dir_all(dir).expect("mkdir");
        for index in 1..=n {
            let image = image::RgbImage::new(4, 4);
            image
                .save(dir.join(format!("{index:03}.png")))
                .expect("写 png");
        }
    }

    fn req(
        path: &std::path::Path,
        title: &str,
        volume_no: i64,
        chapter_no: Option<f64>,
    ) -> ImportRequest {
        ImportRequest {
            path: path.to_string_lossy().to_string(),
            name: path
                .file_name()
                .map(|value| value.to_string_lossy().to_string())
                .unwrap_or_default(),
            category: "manga".to_string(),
            format: "image_folder".to_string(),
            work_title: title.to_string(),
            volume_no,
            chapter_no,
            chapter_title: None,
        }
    }

    #[test]
    fn probe_what_import_does_today() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = dir.path().join("wenman.db");
        let a = dir.path().join("一人之下 第699话");
        let b = dir.path().join("一人之下 第700话");
        pages(&a, 3);
        pages(&b, 3);

        let r1 = import_item(&db, &req(&a, "一人之下", 1, None)).expect("导入 699");
        let r2 = import_item(&db, &req(&b, "一人之下", 2, None)).expect("导入 700");
        let r3 = import_item(&db, &req(&a, "一人之下", 1, None)).expect("重复导入 699");

        eprintln!(
            "PROBE 699 work={} chapter={:?} asset={:?} replaced={}",
            r1.work_id, r1.chapter_no, r1.asset_id, r1.replaced
        );
        eprintln!(
            "PROBE 700 work={} chapter={:?} asset={:?} replaced={}",
            r2.work_id, r2.chapter_no, r2.asset_id, r2.replaced
        );
        eprintln!(
            "PROBE 重复699 work={} chapter={:?} asset={:?} replaced={}",
            r3.work_id, r3.chapter_no, r3.asset_id, r3.replaced
        );

        let conn = store::open_db(&db).expect("db");
        let works: i64 = conn
            .query_row("SELECT COUNT(*) FROM works", [], |row| row.get(0))
            .expect("works");
        let assets: i64 = conn
            .query_row("SELECT COUNT(*) FROM assets", [], |row| row.get(0))
            .expect("assets");
        eprintln!("PROBE works={works} assets={assets}");
        let rows: Vec<(String, Option<f64>, i64)> = conn
            .prepare("SELECT unit_key, chapter_no, volume_no FROM assets ORDER BY id")
            .expect("sql")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .expect("q")
            .filter_map(Result::ok)
            .collect();
        eprintln!("PROBE assets 明细={rows:?}");
    }
}

#[cfg(test)]
mod manga_update_probe2 {
    use super::*;

    fn pages(dir: &std::path::Path, n: usize) {
        std::fs::create_dir_all(dir).expect("mkdir");
        for index in 1..=n {
            let image = image::RgbImage::new(4, 4);
            image.save(dir.join(format!("{index:03}.png"))).expect("png");
        }
    }

    fn req(path: &std::path::Path, title: &str, volume_no: i64, chapter_no: Option<f64>) -> ImportRequest {
        ImportRequest {
            path: path.to_string_lossy().to_string(),
            name: path.file_name().map(|v| v.to_string_lossy().to_string()).unwrap_or_default(),
            category: "manga".to_string(),
            format: "image_folder".to_string(),
            work_title: title.to_string(),
            volume_no,
            chapter_no,
            chapter_title: None,
        }
    }

    /// 设计假设验证：话号是权威键，卷槽位变化不应破坏幂等。
    #[test]
    fn probe_chapter_is_the_real_identity() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = dir.path().join("wenman.db");
        let a = dir.path().join("一人之下 第699话");
        let b = dir.path().join("一人之下 第700话");
        pages(&a, 2);
        pages(&b, 2);

        let r1 = import_item(&db, &req(&a, "一人之下", 1, Some(699.0))).expect("699@v1");
        let r2 = import_item(&db, &req(&b, "一人之下", 2, Some(700.0))).expect("700@v2");
        // 同一个 699，换一个完全不同的卷槽位 → 应该还是同一条
        let r3 = import_item(&db, &req(&a, "一人之下", 99, Some(699.0))).expect("699@v99");

        let conn = store::open_db(&db).expect("db");
        let rows: Vec<(String, Option<f64>, i64, String)> = conn
            .prepare("SELECT unit_key, chapter_no, volume_no, unit_type FROM assets ORDER BY id")
            .expect("sql")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
            .expect("q")
            .filter_map(Result::ok)
            .collect();
        eprintln!(
            "PROBE2 r1 work={} asset={:?} chapter={:?} | r2 asset={:?} | r3 asset={:?} replaced={}",
            r1.work_id, r1.asset_id, r1.chapter_no, r2.asset_id, r3.asset_id, r3.replaced
        );
        eprintln!("PROBE2 assets={rows:?}");
        let pages_total: i64 = conn
            .query_row("SELECT COUNT(*) FROM page_index", [], |row| row.get(0))
            .expect("pages");
        eprintln!("PROBE2 page_index 行数={pages_total}");
    }
}

#[cfg(test)]
mod manga_update_probe3 {
    use super::*;

    fn pages(dir: &std::path::Path, n: usize) {
        std::fs::create_dir_all(dir).expect("mkdir");
        for index in 1..=n {
            image::RgbImage::new(4, 4)
                .save(dir.join(format!("{index:03}.png")))
                .expect("png");
        }
    }

    fn req(path: &std::path::Path, title: &str, volume_no: i64, chapter_no: Option<f64>) -> ImportRequest {
        ImportRequest {
            path: path.to_string_lossy().to_string(),
            name: path.file_name().map(|v| v.to_string_lossy().to_string()).unwrap_or_default(),
            category: "manga".to_string(),
            format: "image_folder".to_string(),
            work_title: title.to_string(),
            volume_no,
            chapter_no,
            chapter_title: None,
        }
    }

    fn pages_of(db: &std::path::Path, chapter: f64) -> i64 {
        let conn = store::open_db(db).expect("db");
        conn.query_row(
            "SELECT COUNT(*) FROM page_index p
               JOIN volumes v ON v.id = p.volume_id
               JOIN assets a ON a.work_id = v.work_id AND a.volume_no = v.volume_no
              WHERE a.chapter_no = ?1",
            [chapter],
            |row| row.get(0),
        )
        .unwrap_or(-1)
    }

    /// D4：重复导入同一话，页码是否翻倍？
    #[test]
    fn probe_reimport_page_count() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = dir.path().join("wenman.db");
        let a = dir.path().join("一人之下 第699话");
        pages(&a, 3);

        import_item(&db, &req(&a, "一人之下", 1, Some(699.0))).expect("首次");
        let after_first = pages_of(&db, 699.0);
        import_item(&db, &req(&a, "一人之下", 1, Some(699.0))).expect("重复");
        let after_second = pages_of(&db, 699.0);
        let conn = store::open_db(&db).expect("db");
        let total: i64 = conn.query_row("SELECT COUNT(*) FROM page_index", [], |r| r.get(0)).expect("t");
        eprintln!("PROBE3 首次后 pages={after_first} 重复后 pages={after_second} 全表={total}");
    }
}

#[cfg(test)]
mod manga_update_probe4 {
    use super::*;

    fn pages(dir: &std::path::Path, n: usize) {
        std::fs::create_dir_all(dir).expect("mkdir");
        for index in 1..=n {
            image::RgbImage::new(4, 4)
                .save(dir.join(format!("{index:03}.png")))
                .expect("png");
        }
    }

    fn req(path: &std::path::Path, title: &str, volume_no: i64, chapter_no: f64) -> ImportRequest {
        ImportRequest {
            path: path.to_string_lossy().to_string(),
            name: path.file_name().map(|v| v.to_string_lossy().to_string()).unwrap_or_default(),
            category: "manga".to_string(),
            format: "image_folder".to_string(),
            work_title: title.to_string(),
            volume_no,
            chapter_no: Some(chapter_no),
            chapter_title: None,
        }
    }

    /// P0：卷槽位顺序与话号顺序**相反**时，阅读顺序必须按话号。
    #[test]
    fn probe_reading_order_follows_chapter_no() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = dir.path().join("wenman.db");
        let c700 = dir.path().join("一人之下 第700话");
        let c699 = dir.path().join("一人之下 第699话");
        pages(&c700, 1);
        pages(&c699, 1);

        // 故意让槽位反着来：700 拿到 1，699 拿到 2
        import_item(&db, &req(&c700, "一人之下", 1, 700.0)).expect("700@v1");
        import_item(&db, &req(&c699, "一人之下", 2, 699.0)).expect("699@v2");

        let conn = store::open_db(&db).expect("db");
        let new_order: Vec<f64> = conn
            .prepare("SELECT chapter_no FROM assets WHERE work_id = 1
                       ORDER BY COALESCE(chapter_no, volume_no), volume_no, chapter_no")
            .expect("new")
            .query_map([], |row| row.get(0))
            .expect("q")
            .filter_map(Result::ok)
            .collect();
        let old_order: Vec<f64> = conn
            .prepare("SELECT chapter_no FROM assets WHERE work_id = 1
                       ORDER BY volume_no, chapter_no")
            .expect("old")
            .query_map([], |row| row.get(0))
            .expect("q")
            .filter_map(Result::ok)
            .collect();
        eprintln!("PROBE4 新排序={new_order:?} 旧排序={old_order:?}");
        assert_eq!(new_order, vec![699.0, 700.0], "阅读顺序必须按话号");
        assert_eq!(old_order, vec![700.0, 699.0], "旧规则确实是按槽位");
    }
}

#[cfg(test)]
mod manga_error_probe {
    use super::*;

    fn req(path: &std::path::Path, title: &str, volume_no: i64, chapter_no: f64) -> ImportRequest {
        ImportRequest {
            path: path.to_string_lossy().to_string(),
            name: path.file_name().map(|v| v.to_string_lossy().to_string()).unwrap_or_default(),
            category: "manga".to_string(),
            format: "image_folder".to_string(),
            work_title: title.to_string(),
            volume_no,
            chapter_no: Some(chapter_no),
            chapter_title: None,
        }
    }

    /// 出错后库里留下什么：中途失败会不会产生半套？
    #[test]
    fn probe_partial_state_on_failure() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = dir.path().join("wenman.db");
        let bad = dir.path().join("一人之下 第701话");
        std::fs::create_dir_all(&bad).expect("mkdir");
        // 第 1 页正常，第 2 页是坏字节（不是图片）
        image::RgbImage::new(4, 4).save(bad.join("001.png")).expect("ok png");
        std::fs::write(bad.join("002.png"), b"not an image at all").expect("bad png");

        let result = import_item(&db, &req(&bad, "一人之下", 1, 701.0));
        eprintln!("PROBE_ERR 失败? {}", result.is_err());

        let conn = store::open_db(&db).expect("db");
        let works: i64 = conn.query_row("SELECT COUNT(*) FROM works", [], |r| r.get(0)).unwrap();
        let volumes: i64 = conn.query_row("SELECT COUNT(*) FROM volumes", [], |r| r.get(0)).unwrap();
        let assets: i64 = conn.query_row("SELECT COUNT(*) FROM assets", [], |r| r.get(0)).unwrap();
        let pages: i64 = conn.query_row("SELECT COUNT(*) FROM page_index", [], |r| r.get(0)).unwrap();
        eprintln!("PROBE_ERR 失败后残留 works={works} volumes={volumes} assets={assets} pages={pages}");
    }
}

#[cfg(test)]
mod manga_error_isolation {
    use super::*;

    fn req(path: &std::path::Path, title: &str, volume_no: i64, chapter_no: f64) -> ImportRequest {
        ImportRequest {
            path: path.to_string_lossy().to_string(),
            name: path.file_name().map(|v| v.to_string_lossy().to_string()).unwrap_or_default(),
            category: "manga".to_string(),
            format: "image_folder".to_string(),
            work_title: title.to_string(),
            volume_no,
            chapter_no: Some(chapter_no),
            chapter_title: None,
        }
    }

    /// 一条坏不能拖垮整批：好的一条照样入库，坏的那条只在自己身上报错。
    #[test]
    fn one_bad_item_does_not_break_the_batch() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = dir.path().join("wenman.db");
        let good = dir.path().join("一人之下 第699话");
        let missing = dir.path().join("一人之下 第700话"); // 不存在 → 必失败
        let good2 = dir.path().join("一人之下 第701话");
        for target in [&good, &good2] {
            std::fs::create_dir_all(target).expect("mkdir");
            image::RgbImage::new(4, 4).save(target.join("001.png")).expect("png");
        }

        let requests = vec![
            req(&good, "一人之下", 1, 699.0),
            req(&missing, "一人之下", 2, 700.0),
            req(&good2, "一人之下", 3, 701.0),
        ];
        let outcomes = import_items(&db, &requests);

        let ok: Vec<bool> = outcomes.iter().map(|item| item.error.is_none()).collect();
        eprintln!("PROBE_BATCH 成功标记={ok:?}");
        eprintln!("PROBE_BATCH 错误={:?}", outcomes[1].error);
        assert_eq!(ok, vec![true, false, true], "中间那条失败，两头必须成功");

        let conn = store::open_db(&db).expect("db");
        let assets: i64 = conn.query_row("SELECT COUNT(*) FROM assets", [], |r| r.get(0)).unwrap();
        let works: i64 = conn.query_row("SELECT COUNT(*) FROM works", [], |r| r.get(0)).unwrap();
        eprintln!("PROBE_BATCH assets={assets} works={works}");
        assert_eq!(assets, 2, "只应有两份成功的资产");
        assert_eq!(works, 1, "失败的那条不应多建作品");
    }
}
