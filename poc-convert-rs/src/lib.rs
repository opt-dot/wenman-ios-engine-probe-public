use std::{
    env,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{anyhow, bail, Result};
use image::{DynamicImage, ImageFormat, ImageEncoder, RgbImage};
use lopdf::{
    content::{Content, Operation},
    dictionary, Document, Object, Stream,
};
use pdfium_render::prelude::*;
use walkdir::WalkDir;
use zip::write::SimpleFileOptions;

fn pdfium_from_bindings(
    result: std::result::Result<Box<dyn PdfiumLibraryBindings>, PdfiumError>,
) -> Result<Pdfium> {
    match result {
        Ok(bindings) => Ok(Pdfium::new(bindings)),
        // pdfium-render 的 bindings 是进程级全局的：第二次绑定会返回这个错误。
        // 这时直接复用已经初始化的全局 bindings。
        Err(PdfiumError::PdfiumLibraryBindingsAlreadyInitialized) => Ok(Pdfium::default()),
        Err(err) => Err(anyhow!("加载 pdfium 失败: {err}")),
    }
}

pub fn bind_pdfium() -> Result<Pdfium> {
    if let Ok(path) = env::var("WENMAN_PDFIUM_PATH") {
        return pdfium_from_bindings(Pdfium::bind_to_library(&path))
            .map_err(|err| anyhow!("{err}（{path}）"));
    }

    let candidates = [
        env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|dir| dir.join(Pdfium::pdfium_platform_library_name()))),
        Some(PathBuf::from(Pdfium::pdfium_platform_library_name())),
    ];
    for candidate in candidates.into_iter().flatten() {
        if candidate.exists() {
            return pdfium_from_bindings(Pdfium::bind_to_library(&candidate))
                .map_err(|err| anyhow!("{err}（{}）", candidate.display()));
        }
    }

    pdfium_from_bindings(Pdfium::bind_to_system_library()).map_err(|err| {
        anyhow!("找不到 pdfium；请设置 WENMAN_PDFIUM_PATH 或把 pdfium.dll 放到程序目录。{err}")
    })
}

fn encode_image(image: &DynamicImage, quality: u8) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    if quality == 0 {
        image.write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Png)?;
    } else {
        let rgb = image.to_rgb8();
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
        encoder.write_image(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )?;
    }
    Ok(buf)
}

fn write_cbz(cbz: &Path, pages: Vec<(String, Vec<u8>)>) -> Result<()> {
    let file = File::create(cbz)?;
    let mut writer = zip::ZipWriter::new(file);
    for (name, data) in pages {
        writer.start_file(
            name,
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
        )?;
        writer.write_all(&data)?;
    }
    writer.finish()?;
    Ok(())
}

// ===========================================================================
// 直抽快路：PDF 里本来就是 JPEG 的页，直接把原始流搬进 CBZ
// ===========================================================================
//
// ## 为什么需要这条路（实测，2026-10-14）
//
// 漫画 PDF 绝大多数是"扫描图直接封进 PDF"，页内容就是一张 **JPEG（`DCTDecode`）**。
// 而原来的实现是：pdfium 把页栅格化成位图 → 再 JPEG 编码一遍。这是**纯浪费**：
//
// ```text
// 源 PDF 内嵌 JPEG : 1531 × 4360   (6.68 Mpx，已完成压缩)
// 原来的输出       : 1772 × 4360   (7.73 Mpx，放大 15.7%，再压一次)
// ```
//
// 实测代价：302 MB 的 PDF → **1.12 GB** 的 CBZ（涨 3.7 倍），画质只降不升；
// 速度 1.2 秒/页，稳定占满 1 个核，一部 3386 页烧掉 **70 分钟** CPU。
//
// 直抽是"复制字节"，两个问题一起消失：体积回到源大小、耗时降到秒级。
//
// 实现是**逐页混合**的：能直抽的页直抽，个别抽不了的页（矢量页、拼版页、
// Flate 图）**单独**交给 pdfium 渲染，不影响其余页走快路。
// 实测那本 302 MB / 222 页的漫画里，有 221 页可直抽、只有 1 页是 `FlateDecode`
// —— 整本退回渲染会让这 1 页拖累其余 221 页，所以必须按页决定。
//
// 抽不出来的情况（那一页退回渲染，宁慢勿错）：
// - 该页没有 `/XObject` 图像、或有多个图像（矢量页 / 拼版页）；
// - 图像不是 `DCTDecode`（PNG/Flate/JBIG2 等）；
// - 过滤器是数组，或带 `DecodeParms` / `Decode`（都会改变像素语义）；
// - 抽出来的字节不是完整 JPEG（缺 SOI `FF D8` / EOI `FF D9`）。

/// 一页的取图结果。
enum PageSource {
    /// 已经是完整的 JPEG，直接搬字节就行。
    RawJpeg(Vec<u8>),
    /// 这页抽不了，需要 pdfium 渲染。
    NeedsRender,
}

/// 逐页尝试直抽。`None` = 这本 PDF 连页树都读不出来，调用方走纯渲染。
fn plan_page_sources(pdf: &Path) -> Option<Vec<PageSource>> {
    let doc = lopdf::Document::load(pdf).ok()?;
    let pages = doc.get_pages();
    if pages.is_empty() {
        return None;
    }
    // 页数必须和 pdfium 自报一致，否则说明我们对页树的理解和渲染器不一致 ——
    // 那时宁可整本走渲染，也不能冒"页序错乱"的风险（漫画页序错了等于废掉）。
    let expected = pdf_page_count(pdf).ok()?;
    if expected != pages.len() {
        return None;
    }

    let mut out: Vec<PageSource> = Vec::with_capacity(pages.len());
    for (_no, page_id) in pages.iter() {
        out.push(match extract_page_jpeg(&doc, *page_id) {
            Some(bytes) => PageSource::RawJpeg(bytes),
            None => PageSource::NeedsRender,
        });
    }
    Some(out)
}

/// 这本 PDF 有多少页可以直接抽（不落盘，只统计）。
///
/// `(可直抽页数, 总页数)`；读不出页树时返回 `None`。
pub fn count_direct_pages(pdf: &Path) -> Option<(usize, usize)> {
    let sources = plan_page_sources(pdf)?;
    let direct = sources
        .iter()
        .filter(|source| matches!(source, PageSource::RawJpeg(_)))
        .count();
    Some((direct, sources.len()))
}

/// 抽一页的 JPEG。任何一处不符合"单张 DCTDecode 图"就返回 `None`。
fn extract_page_jpeg(doc: &lopdf::Document, page_id: lopdf::ObjectId) -> Option<Vec<u8>> {
    let (inline_resources, resource_ids) = doc.get_page_resources(page_id).ok()?;

    let mut image_ids: Vec<lopdf::ObjectId> = Vec::new();

    // 收集一次资源字典里的 XObject 引用。
    let mut collect = |resources: &lopdf::Dictionary| {
        // ⚠️ `/XObject` 自己也可能是一个**间接引用**（真实素材里就是这么写的：
        // `/Resources = 4 0 R`，而 `4 0 R` 里的 `/XObject = 5 0 R`）。
        // 早期版本只认 `Object::Dictionary`，于是整本 PDF 都被判成"没有图"，
        // 直抽快路一次都没生效过 —— 这个坑必须靠解引用兜住。
        let Ok(raw) = resources.get(b"XObject") else {
            return;
        };
        let xobjects = match raw {
            lopdf::Object::Dictionary(dict) => Some(dict),
            lopdf::Object::Reference(id) => doc.get_dictionary(*id).ok(),
            _ => None,
        };
        let Some(xobjects) = xobjects else { return };
        for (_name, value) in xobjects.iter() {
            let Ok(id) = value.as_reference() else { continue };
            // ⚠️ 图像 XObject 是 **Stream**（字典挂在 `stream.dict` 上），
            // 不是 `Object::Dictionary`。早期版本用 `get_dictionary()` 去取，
            // lopdf 会直接报 "expected Dictionary but found Stream"，
            // 于是每一页都被判成"没有图"，快路完全没生效。
            let Ok(object) = doc.get_object(id) else { continue };
            let dict = match object {
                lopdf::Object::Stream(stream) => &stream.dict,
                lopdf::Object::Dictionary(dict) => dict,
                _ => continue,
            };
            let is_image = dict
                .get(b"Subtype")
                .and_then(lopdf::Object::as_name)
                .map(|name| name == b"Image")
                .unwrap_or(false);
            if is_image {
                image_ids.push(id);
            }
        }
    };

    // Resources 可以定义在页节点上，也可以由祖先页树节点继承。
    if let Some(resources) = inline_resources {
        collect(resources);
    }
    for id in &resource_ids {
        if let Ok(dict) = doc.get_dictionary(*id) {
            collect(dict);
        }
    }

    // 只接受"恰好一张图"的页 —— 多图的拼版页交给渲染器。
    if image_ids.len() != 1 {
        return None;
    }

    let stream = doc.get_object(image_ids[0]).ok()?.as_stream().ok()?;

    // 过滤器必须**只有** DCTDecode（详见 `is_single_dct_filter`）。
    let filter = stream.dict.get(b"Filter").ok();
    if !filter.map(is_single_dct_filter).unwrap_or(false) {
        return None;
    }

    // DecodeParms / Decode 之类会改变像素语义，一律退回渲染。
    if stream.dict.has(b"DecodeParms") || stream.dict.has(b"Decode") {
        return None;
    }

    let bytes = stream.content.clone();
    if !is_complete_jpeg(&bytes) {
        return None;
    }
    Some(bytes)
}

/// 是否是一个完整的 JPEG：以 `FF D8` 开头、以 `FF D9` 结尾，且长度合理。
fn is_complete_jpeg(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && bytes.starts_with(&[0xFF, 0xD8]) && bytes.ends_with(&[0xFF, 0xD9])
}

/// 这个 `/Filter` 值是不是**单个 DCTDecode**（等价于"页里那张图就是 JPEG"）。
///
/// # 为什么必须同时接受 `Name` 和**单元素数组**
///
/// PDF 规范允许两种写法，语义**完全相同**：
///
/// ```text
///   /Filter /DCTDecode        ← 裸 Name
///   /Filter [/DCTDecode]      ← 单元素数组
/// ```
///
/// 早先只认裸 `Name`，数组一律判成"不是 DCTDecode" → 该页退回 pdfium 渲染。
///
/// ## 真事故（2026-10-28，用户导入《海贼王》80 卷）
///
/// 用户的源 PDF **每一个图像对象都写成数组形式**：
///
/// ```text
///   208 0 obj
///   << /Type /XObject  /Subtype /Image
///      /Width 1329  /Height 2048
///      /Filter [/DCTDecode]        ← 方括号
///      /ColorSpace /DeviceRGB ...
/// ```
///
/// 实测该书 205 个图像对象，`[/DCTDecode]` 出现 **205 次**、裸 `DCTDecode`
/// **0 次**。于是 205 页**全部**被判成 NeedsRender → 整本走 pdfium 栅格化。
///
/// 后果（用户报"上传很慢"，实际是导入慢）：
///
/// | | 渲染（坏） | 直抽（好） |
/// |---|---|---|
/// | 速度 | 约 10 分钟/卷 | 秒级 |
/// | 体积 | 335 MB/卷（涨 3.4 倍） | ≈ 源大小 99 MB |
/// | 画质 | 源 2048px 高 → 渲成 1754px，**反而降** | 原样保留 |
///
/// 80 卷算下来差 **11 小时**和 **16 GB 磁盘**。
///
/// # 为什么只接受**单元素**数组
///
/// `[/FlateDecode /DCTDecode]` 这类多元素数组表示**叠加滤镜**，出来的字节
/// 不是裸 JPEG，语义变了 —— 仍然必须退回渲染。只有长度恰好为 1 才等价。
fn is_single_dct_filter(value: &lopdf::Object) -> bool {
    let is_dct = |candidate: &lopdf::Object| matches!(candidate, lopdf::Object::Name(name) if name == b"DCTDecode");
    match value {
        lopdf::Object::Name(name) => name == b"DCTDecode",
        lopdf::Object::Array(items) => items.len() == 1 && is_dct(&items[0]),
        _ => false,
    }
}

/// 页进度回调：`(已处理页数, 总页数)`。导入侧用它把"1/1 个文件"细化成"37/222 页"。
///
/// 各处一律用泛型 `F: FnMut(usize, usize)` 接收，而不是 `&mut dyn FnMut`：
/// `&mut F → &mut dyn` 的 unsize 转换要求 `F: Sized`，而下游（`store.rs`）
/// 需要 `?Sized` 才能同时接受泛型闭包和 trait object。全链路泛型化就没有这个矛盾。
pub type NoProgress<'a> = &'a mut fn(usize, usize);

/// 页图从哪来。
///
/// - [`ExtractMode::Auto`]：逐页决定 —— 能直抽的页直抽，抽不了的那页退回渲染
///   （**默认，生产走这个**）。两者产出都是完整 JPEG，CBZ 语义一致。
/// - [`ExtractMode::Direct`]：**只直抽**，遇到抽不了的页直接报错。
///   给基准测试/诊断用，用来验证"这本书到底有多少页能直抽"。
/// - [`ExtractMode::Render`]：**全部走**老的 pdfium 栅格化（行为与改动前完全一致），
///   用于回归对照，或用户明确要求按 DPI 重出图时。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractMode {
    Auto,
    Direct,
    Render,
}

/// 渲染一页并编码成 JPEG。
fn render_one_page(
    document: &PdfDocument<'_>,
    index: usize,
    config: &PdfRenderConfig,
    quality: u8,
) -> Result<Vec<u8>> {
    let page = document
        .pages()
        .get(index as i32)
        .map_err(|err| anyhow!("取第 {} 页失败: {err}", index + 1))?;
    let bitmap = page
        .render_with_config(config)
        .map_err(|err| anyhow!("渲染 PDF 第 {} 页失败: {err}", index + 1))?;
    let image = bitmap.as_image()?;
    encode_image(&image, quality)
}

/// 把所有 PDF 按顺序写进一个 CBZ。`width` 是文件名补零宽度（单本 4 位、合集 5 位）。
fn write_all_pdfs<F>(
    pdfs: &[PathBuf],
    cbz: &Path,
    dpi: u32,
    quality: u8,
    mode: ExtractMode,
    width: usize,
    mut progress: Option<&mut F>,
) -> Result<usize>
where
    F: FnMut(usize, usize) + ?Sized,
{
    if pdfs.is_empty() {
        bail!("没有 PDF 需要渲染");
    }
    let total: usize = pdfs
        .iter()
        .map(|path| pdf_page_count(path).unwrap_or(0))
        .sum();
    let mut emitted = 0usize;

    let file = File::create(cbz)?;
    let mut writer = zip::ZipWriter::new(file);
    let options =
        SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let scale = dpi as f32 / 72.0;
    let config = PdfRenderConfig::new().scale_page_by_factor(scale);

    for pdf in pdfs {
        // 逐页决策：能直抽就搬字节，抽不了的那页才渲染。
        let plan = match mode {
            ExtractMode::Render => None,
            ExtractMode::Auto | ExtractMode::Direct => plan_page_sources(pdf),
        };

        // 抽出可直抽的页；抽不了的页记下原始页号，等会儿统一渲染。
        let mut raw: std::collections::BTreeMap<usize, Vec<u8>> =
            std::collections::BTreeMap::new();
        let mut needs_render: Vec<usize> = Vec::new();

        match plan {
            Some(pages) => {
                for (index, source) in pages.into_iter().enumerate() {
                    match source {
                        PageSource::RawJpeg(bytes) => {
                            raw.insert(index, bytes);
                        }
                        PageSource::NeedsRender => needs_render.push(index),
                    }
                }
            }
            None => {
                if mode == ExtractMode::Direct {
                    bail!(
                        "强制直抽失败：{} 读不出页树，或页数与渲染器不一致",
                        pdf.display()
                    );
                }
                // 整本走渲染
                needs_render = vec![0; pdf_page_count(pdf).unwrap_or(0)]
                    .into_iter()
                    .enumerate()
                    .map(|(index, _)| index)
                    .collect();
            }
        }

        if mode == ExtractMode::Direct && !needs_render.is_empty() {
            bail!(
                "强制直抽失败：{} 有 {} 页抽不出 JPEG（首个：第 {} 页）",
                pdf.display(),
                needs_render.len(),
                needs_render[0] + 1
            );
        }

        // 只有确实有页要渲染时，才绑定并加载 pdfium ——
        // 纯直抽的 PDF（这本漫画 222 页里 221 页可直抽）完全不碰 pdfium。
        // 渲染完立刻把字节收进 `raw`，这样 `Pdfium` / `PdfDocument` 可以就地析构，
        // 不用为「谁借谁活多久」配生命周期。
        if !needs_render.is_empty() {
            let mut renderable: Vec<(usize, Vec<u8>)> = Vec::new();
            {
                let pdfium = bind_pdfium()?;
                let document = pdfium
                    .load_pdf_from_file(pdf, None)
                    .map_err(|err| anyhow!("打开 PDF 失败（{}）: {err}", pdf.display()))?;
                let page_count = document.pages().len() as usize;
                if page_count == 0 {
                    bail!("PDF 没有页面: {}", pdf.display());
                }
                if mode != ExtractMode::Direct && needs_render.len() == page_count {
                    // 整本都是渲染（plan 为 None 的兜底情形）
                    needs_render = (0..page_count).collect();
                }
                for index in needs_render.iter().copied() {
                    let bytes = render_one_page(&document, index, &config, quality)?;
                    renderable.push((index, bytes));
                }
            }
            for (index, bytes) in renderable {
                raw.insert(index, bytes);
            }
        }

        let page_total = raw.len();
        for index in 0..page_total {
            let bytes = raw
                .get(&index)
                .cloned()
                .ok_or_else(|| anyhow!("内部状态错误：第 {} 页没有内容", index + 1))?;
            emitted += 1;
            writer.start_file(format!("{emitted:0width$}.jpg"), options)?;
            writer.write_all(&bytes)?;
            if let Some(callback) = progress.as_mut() {
                callback(emitted, total);
            }
        }
    }

    if emitted == 0 {
        bail!("没有渲染出任何页面");
    }
    writer.finish()?;
    Ok(emitted)
}

/// 单本 PDF → CBZ（页名 `{:04}.jpg`，与旧行为一致）。
///
/// `progress` 为 `None` 时行为等同旧版；给了回调就按页上报。
pub fn pdf_to_cbz_with_progress<F>(
    pdf: &Path,
    cbz: &Path,
    dpi: u32,
    quality: u8,
    mode: ExtractMode,
    progress: Option<&mut F>,
) -> Result<usize>
where
    F: FnMut(usize, usize) + ?Sized,
{
    let pdfs = [pdf.to_path_buf()];
    write_all_pdfs(&pdfs, cbz, dpi, quality, mode, 4, progress)
}

pub fn pdf_to_cbz(pdf: &Path, cbz: &Path, dpi: u32, quality: u8) -> Result<usize> {
    pdf_to_cbz_with_progress(pdf, cbz, dpi, quality, ExtractMode::Auto, None::<NoProgress<'_>>)
}

/// 按指定取图方式转换单本 PDF（基准测试 / 诊断用）。
pub fn pdf_to_cbz_with_mode(
    pdf: &Path,
    cbz: &Path,
    dpi: u32,
    quality: u8,
    mode: ExtractMode,
) -> Result<usize> {
    pdf_to_cbz_with_progress(pdf, cbz, dpi, quality, mode, None::<NoProgress<'_>>)
}

/// 这本 PDF 有多少页可以直抽 —— `(可直抽, 总页数)`；读不出页树时 `None`。
pub fn direct_page_ratio(pdf: &Path) -> Option<(usize, usize)> {
    count_direct_pages(pdf)
}


pub fn pdf_page_count(pdf: &Path) -> Result<usize> {
    let pdfium = bind_pdfium()?;
    let document = pdfium
        .load_pdf_from_file(pdf, None)
        .map_err(|err| anyhow!("打开 PDF 失败: {err}"))?;
    Ok(document.pages().len() as usize)
}

/// 把多个 PDF 按给定顺序渲染并合并成一个 CBZ（页面名 00001.jpg…）。
///
/// 用于“ZIP 里装多个 PDF”的合集导入：先把每个 PDF 转成图片，再按卷
/// 合并进同一个规范 CBZ。
///
/// 页内容本来就是 JPEG 的页走直抽快路（见 [`plan_page_sources`]），
/// 抽不出来的**那一页**退回 pdfium 栅格化。两条路的页序、命名、进度语义完全一致。
pub fn pdfs_to_cbz(
    pdfs: &[PathBuf],
    cbz: &Path,
    dpi: u32,
    quality: u8,
) -> Result<usize> {
    write_all_pdfs(pdfs, cbz, dpi, quality, ExtractMode::Auto, 5, None::<NoProgress<'_>>)
}

/// 带页进度的版本。`progress(已处理, 总数)` 每页回调一次。
pub fn pdfs_to_cbz_with_progress<F>(
    pdfs: &[PathBuf],
    cbz: &Path,
    dpi: u32,
    quality: u8,
    progress: Option<&mut F>,
) -> Result<usize>
where
    F: FnMut(usize, usize) + ?Sized,
{
    write_all_pdfs(pdfs, cbz, dpi, quality, ExtractMode::Auto, 5, progress)
}

/// 带页进度 + 指定取图方式的版本（基准测试 / 诊断用）。
pub fn pdfs_to_cbz_with_options<F>(
    pdfs: &[PathBuf],
    cbz: &Path,
    dpi: u32,
    quality: u8,
    mode: ExtractMode,
    progress: Option<&mut F>,
) -> Result<usize>
where
    F: FnMut(usize, usize) + ?Sized,
{
    write_all_pdfs(pdfs, cbz, dpi, quality, mode, 5, progress)
}

fn is_image(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .as_deref(),
        Some("jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "avif" | "tif" | "tiff")
    )
}

pub fn sevenz_to_cbz(archive: &Path, cbz: &Path) -> Result<usize> {
    let temp = tempfile::tempdir()?;
    sevenz_rust::decompress_file(archive, temp.path())
        .map_err(|err| anyhow!("7z 解压失败: {err}"))?;

    let mut images: Vec<PathBuf> = WalkDir::new(temp.path())
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file() && is_image(entry.path()))
        .map(|entry| entry.path().to_path_buf())
        .collect();
    if images.is_empty() {
        bail!("7z 中没有找到图片: {}", archive.display());
    }

    images.sort_by(|a, b| natord::compare(&a.to_string_lossy(), &b.to_string_lossy()));
    let mut pages = Vec::with_capacity(images.len());
    for (index, image) in images.iter().enumerate() {
        let mut extension = image
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("jpg")
            .to_ascii_lowercase();
        if extension == "jpeg" {
            extension = "jpg".to_string();
        }
        pages.push((format!("{:04}.{extension}", index + 1), fs::read(image)?));
    }

    let count = pages.len();
    write_cbz(cbz, pages)?;
    Ok(count)
}

pub fn verify_cbz(path: &Path, expected: usize) -> Result<()> {
    let file = File::open(path)?;
    let archive = zip::ZipArchive::new(file)?;
    if archive.len() != expected {
        bail!(
            "{} 页数错误：期望 {}，实际 {}",
            path.display(),
            expected,
            archive.len()
        );
    }
    let first = archive
        .file_names()
        .next()
        .map(|name| name.to_string())
        .unwrap_or_default();
    if !first.starts_with("0001") {
        bail!("{} 首页命名错误: {first}", path.display());
    }
    println!(
        "CBZ 校验 OK：{}，{} 页，首项={first}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        archive.len()
    );
    Ok(())
}

pub fn make_test_pdf(path: &Path, page_count: usize) -> Result<()> {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Courier",
    });
    let resources_id = doc.add_object(dictionary! {
        "Font" => dictionary! {
            "F1" => font_id,
        },
    });

    let mut kids = Vec::new();
    for index in 1..=page_count {
        let content = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 24.into()]),
                Operation::new("Td", vec![72.into(), 700.into()]),
                Operation::new(
                    "Tj",
                    vec![Object::string_literal(format!("WenMan Rust PDF Page {index}"))],
                ),
                Operation::new("ET", vec![]),
            ],
        };
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode()?));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
        });
        kids.push(page_id.into());
    }

    let pages = dictionary! {
        "Type" => "Pages",
        "Kids" => kids,
        "Count" => page_count as i64,
        "Resources" => resources_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
    };
    doc.objects.insert(pages_id, Object::Dictionary(pages));

    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    doc.compress();
    doc.save(path)?;
    Ok(())
}

pub fn make_test_7z(images_dir: &Path, archive: &Path, count: usize) -> Result<()> {
    fs::create_dir_all(images_dir)?;
    for index in 0..count {
        let image = RgbImage::from_fn(64, 64, |x, y| {
            image::Rgb([
                ((x * 4) % 256) as u8,
                ((y * 4) % 256) as u8,
                ((index * 50) % 256) as u8,
            ])
        });
        image.save(images_dir.join(format!("{:04}.png", index + 1)))?;
    }
    sevenz_rust::compress_to_path(images_dir, archive)
        .map_err(|err| anyhow!("7z 压缩失败: {err}"))?;
    Ok(())
}

pub fn cmd_selftest() -> Result<()> {
    let temp = tempfile::tempdir()?;

    let pdf_path = temp.path().join("test.pdf");
    let pdf_cbz = temp.path().join("test-pdf.cbz");
    make_test_pdf(&pdf_path, 3)?;
    let count = pdf_to_cbz(&pdf_path, &pdf_cbz, 72, 85)?;
    if count != 3 {
        bail!("PDF 转换页数错误: {count}");
    }
    verify_cbz(&pdf_cbz, 3)?;

    let images_dir = temp.path().join("images");
    let sevenz_path = temp.path().join("test.7z");
    let sevenz_cbz = temp.path().join("test-7z.cbz");
    make_test_7z(&images_dir, &sevenz_path, 4)?;
    let count = sevenz_to_cbz(&sevenz_path, &sevenz_cbz)?;
    if count != 4 {
        bail!("7Z 转换页数错误: {count}");
    }
    verify_cbz(&sevenz_cbz, 4)?;

    println!("\nRust 版 PDF / 7Z -> CBZ 转换 PoC 验证通过。");
    Ok(())
}


#[cfg(test)]
mod filter_tests {
    //! /Filter 判定 —— 直抽快路的入口条件。
    //!
    //! 回归背景（2026-10-28）：用户导入《海贼王》80 卷，每卷 10 分钟、体积涨 3.4 倍。
    //! 根因是源 PDF 全部用数组写法 /Filter [/DCTDecode]，而判定只认裸 Name，
    //! 于是每一页都退回 pdfium 渲染。下面的用例把两种写法钉死。

    use super::is_single_dct_filter;
    use lopdf::Object;

    fn dct_array(count: usize) -> Object {
        Object::Array((0..count).map(|_| Object::Name(b"DCTDecode".to_vec())).collect())
    }

    #[test]
    fn accepts_bare_name() {
        // 规范形式之一
        assert!(is_single_dct_filter(&Object::Name(b"DCTDecode".to_vec())));
    }

    #[test]
    fn accepts_single_element_array() {
        // 规范形式之二 —— **就是这个形态让用户的库全量走渲染**
        assert!(is_single_dct_filter(&dct_array(1)));
    }

    #[test]
    fn rejects_stacked_filters() {
        // [/FlateDecode /DCTDecode] 之类叠加滤镜：出来的不是裸 JPEG，必须渲染
        assert!(!is_single_dct_filter(&dct_array(2)));
        assert!(!is_single_dct_filter(&Object::Array(vec![
            Object::Name(b"FlateDecode".to_vec()),
            Object::Name(b"DCTDecode".to_vec()),
        ])));
    }

    #[test]
    fn rejects_empty_array() {
        assert!(!is_single_dct_filter(&Object::Array(Vec::new())));
    }

    #[test]
    fn rejects_other_filters() {
        assert!(!is_single_dct_filter(&Object::Name(b"FlateDecode".to_vec())));
        assert!(!is_single_dct_filter(&Object::Array(vec![Object::Name(
            b"JPXDecode".to_vec()
        )])));
    }

    #[test]
    fn rejects_non_name_objects() {
        // 畸形/攻击性输入不该 panic，只能返回 false
        assert!(!is_single_dct_filter(&Object::Integer(1)));
        assert!(!is_single_dct_filter(&Object::Null));
        assert!(!is_single_dct_filter(&Object::Array(vec![Object::Integer(1)])));
    }

    #[test]
    fn complete_jpeg_requires_soi_and_eoi() {
        use super::is_complete_jpeg;
        assert!(is_complete_jpeg(&[0xFF, 0xD8, 0x00, 0xFF, 0xD9]));
        assert!(!is_complete_jpeg(&[0xFF, 0xD8, 0x00]));          // 缺 EOI
        assert!(!is_complete_jpeg(&[0x00, 0xFF, 0xD9]));          // 缺 SOI
        assert!(!is_complete_jpeg(&[]));
    }
}
