//! 参考图（人设/身材/服装/姿势/表情）的本地处理与云端登记。
//!
//! 用户 2026-09-26 定的用法：写**每一章**的时候可以传几张参考图，让模型直接"看着写"，
//! 不用靠文字形容身材/衣服/姿势/表情；传过的图记住，下次可以直接选。
//!
//! 两条链路：
//!   ① 本地：把用户选的图（可能是手机相册里几 MB 的原图）压到长边 1024 / JPEG q80，
//!      写进 App 私有目录，并生成一张 200px 缩略图（data URL）给界面用 ——
//!      **绝对不能把原图塞进 localStorage**（那边总共只有 5MB）。
//!   ② 云端：上传到 DeepSeek Files API 换一个 `file-api-…` 的 id，之后每章只带这个 id
//!      （省流量；实测这个 key 返回里没有 expires_at，可长期复用）。
//!
//! 真机/真 key 实测（2026-09-26）：`deepseek-flash` 收内联 base64 与 file_id 都能用，
//! 一张图 ≈200~380 prompt token。

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use base64::Engine;
use serde::Serialize;

/// 长边上限：够看清人设/衣服细节，又不至于让每张图几 MB。
pub const IMAGE_MAX_SIDE: u32 = 1024;
/// JPEG 质量。
pub const IMAGE_QUALITY: u8 = 80;
/// 缩略图长边（给界面网格用）。
pub const THUMB_MAX_SIDE: u32 = 240;

/// 存好的一张图。
#[derive(Debug, Clone, Serialize)]
pub struct SavedImage {
    /// 文件名（不含扩展名），项目里只存这个 id
    pub id: String,
    /// 压缩后的字节数
    pub bytes: u64,
    pub width: u32,
    pub height: u32,
    /// 200px 缩略图（data URL，给界面用；不进 localStorage 的大图）
    pub thumb: String,
}

/// 把用户选的图压好存进 [dir]，返回 id / 尺寸 / 缩略图。
pub fn save_compressed(source: &Path, dir: &Path) -> Result<SavedImage> {
    // 按**内容**认格式，不认扩展名：安卓相册拷出来的临时文件可能叫 `.img`，
    // 也可能名字和真实格式对不上（截图存成 .jpg 其实是 PNG）。
    let reader = image::ImageReader::open(source)
        .with_context(|| format!("读不出这张图：{}", source.display()))?
        .with_guessed_format()
        .with_context(|| format!("认不出这张图的格式：{}", source.display()))?;
    let decoded = reader
        .decode()
        .with_context(|| format!("解不开这张图：{}", source.display()))?;
    let (width, height) = (decoded.width(), decoded.height());
    let scaled = if width.max(height) > IMAGE_MAX_SIDE {
        decoded.resize(IMAGE_MAX_SIDE, IMAGE_MAX_SIDE, image::imageops::FilterType::Lanczos3)
    } else {
        decoded
    };

    std::fs::create_dir_all(dir).context("建图片目录失败")?;
    let id = format!(
        "img-{}-{}",
        chrono_like_stamp(),
        std::process::id() % 1000
    );
    let path = dir.join(format!("{id}.jpg"));
    write_jpeg(&scaled, &path, IMAGE_QUALITY)?;
    let bytes = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
    let thumb = make_thumb(&scaled)?;

    Ok(SavedImage {
        id,
        bytes,
        width: scaled.width(),
        height: scaled.height(),
        thumb,
    })
}

/// 读回已经存好的图（上传 / 重新分析时用）。
pub fn image_path(dir: &Path, id: &str) -> Result<PathBuf> {
    // 只允许我们自己生成的 id，别让人拿 id 拼出 ../../
    if !id.starts_with("img-")
        || !id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return Err(anyhow!("图片 id 不合法"));
    }
    let path = dir.join(format!("{id}.jpg"));
    if !path.exists() {
        return Err(anyhow!("这张图不在本机了"));
    }
    Ok(path)
}

pub fn delete(dir: &Path, id: &str) -> Result<()> {
    let path = image_path(dir, id)?;
    std::fs::remove_file(&path).context("删图失败")?;
    Ok(())
}

fn write_jpeg(image: &image::DynamicImage, path: &Path, quality: u8) -> Result<()> {
    let file = std::fs::File::create(path).context("写图片失败")?;
    let mut writer = std::io::BufWriter::new(file);
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut writer, quality);
    encoder
        .encode_image(&image.to_rgb8())
        .context("编码 JPEG 失败")?;
    Ok(())
}

fn make_thumb(image: &image::DynamicImage) -> Result<String> {
    let thumb = image.thumbnail(THUMB_MAX_SIDE, THUMB_MAX_SIDE).to_rgb8();
    let mut bytes: Vec<u8> = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut bytes);
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cursor, 70);
    encoder.encode_image(&thumb).context("编码缩略图失败")?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(format!("data:image/jpeg;base64,{encoded}"))
}

/// 时间戳：不引 chrono，直接用 SystemTime 的秒数（够当 id 用）。
fn chrono_like_stamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0)
}

// ===================== Files API：上传换 file_id =====================

/// 上传一张图到 DeepSeek Files API，返回 `file-api-…`。
///
/// `POST {base}/files`，multipart/form-data：`purpose=user_data` + `file`。
/// ureq 2 没有 multipart 帮手，这里手拼（边界 + 两段头 + 原始字节）。实测上传免费。
pub fn upload_file(base_url: &str, api_key: &str, path: &Path, proxy: Option<&str>) -> Result<String> {
    let base = crate::ai::normalize_base(base_url);
    let bytes = std::fs::read(path).context("读图片失败")?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "image.jpg".to_string());
    let boundary = "----wenmanformboundary7d1a";

    let mut body: Vec<u8> = Vec::with_capacity(bytes.len() + 512);
    let push = |body: &mut Vec<u8>, text: String| body.extend_from_slice(text.as_bytes());
    push(&mut body, format!("--{boundary}\r\n"));
    push(
        &mut body,
        "Content-Disposition: form-data; name=\"purpose\"\r\n\r\nuser_data\r\n".to_string(),
    );
    push(&mut body, format!("--{boundary}\r\n"));
    push(
        &mut body,
        format!("Content-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\n"),
    );
    push(&mut body, "Content-Type: image/jpeg\r\n\r\n".to_string());
    body.extend_from_slice(&bytes);
    push(&mut body, format!("\r\n--{boundary}--\r\n"));

    let agent = crate::ai::stream_agent_for_upload(proxy)?;
    let response = agent
        .post(&format!("{base}/files"))
        .set("Authorization", &format!("Bearer {api_key}"))
        .set(
            "Content-Type",
            &format!("multipart/form-data; boundary={boundary}"),
        )
        .send_bytes(&body)
        .map_err(|error| match error {
            ureq::Error::Status(code, response) => {
                let text = response.into_string().unwrap_or_default();
                anyhow!("上传图片失败：HTTP {code} {}", text.chars().take(160).collect::<String>())
            }
            other => anyhow!("上传图片连不上：{other}"),
        })?;

    let value: serde_json::Value = response.into_json().context("上传返回不是 JSON")?;
    value
        .get("id")
        .and_then(|id| id.as_str())
        .map(|id| id.to_string())
        .ok_or_else(|| anyhow!("上传成功但没拿到 file_id"))
}
