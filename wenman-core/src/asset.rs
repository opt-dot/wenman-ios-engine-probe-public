use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// 写进 CBZ 的通用元数据。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AssetMetadata {
    pub author: Option<String>,
    pub artist: Option<String>,
    pub publisher: Option<String>,
    pub year: Option<i32>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub language: Option<String>,
    pub nsfw: bool,
    pub providers: Vec<AssetProvider>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetProvider {
    pub provider: String,
    pub provider_id: String,
}

/// 一个 canonical CBZ 资产所代表的逻辑单元：一卷或一话。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetUnit {
    pub work_title: String,
    pub series: String,
    pub work_type: String,
    /// volume / chapter
    pub unit_type: String,
    pub volume_no: Option<i64>,
    pub chapter_no: Option<f64>,
    pub chapter_title: Option<String>,
    pub page_count: usize,
    pub cover_page: usize,
    pub metadata: AssetMetadata,
}

const METADATA_FILE_NAMES: &[&str] = &[
    "comicinfo.xml",
    "wenman.json",
    "info.json",
    "metadata.json",
];

pub fn is_metadata_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    METADATA_FILE_NAMES
        .iter()
        .any(|candidate| lower.ends_with(candidate))
}

fn decode_zip_name(raw: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(raw) {
        return text.to_string();
    }
    let (text, _, _) = encoding_rs::GBK.decode(raw);
    text.to_string()
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub fn build_comicinfo_xml(unit: &AssetUnit) -> String {
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<ComicInfo>\n");
    // P04-2 / MUPD-12：ComicInfo 只允许一个 Title，避免重读时后一个覆盖前一个。
    let title = unit
        .chapter_title
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(&unit.work_title);
    xml.push_str(&format!("  <Title>{}</Title>\n", xml_escape(title)));
    xml.push_str(&format!(
        "  <Series>{}</Series>\n",
        xml_escape(&unit.series)
    ));
    if let Some(volume_no) = unit.volume_no {
        xml.push_str(&format!("  <Volume>{volume_no}</Volume>\n"));
    }
    if let Some(chapter_no) = unit.chapter_no {
        xml.push_str(&format!("  <Number>{chapter_no}</Number>\n"));
    }
    if let Some(author) = &unit.metadata.author {
        xml.push_str(&format!("  <Writer>{}</Writer>\n", xml_escape(author)));
    }
    if let Some(artist) = &unit.metadata.artist {
        xml.push_str(&format!(
            "  <Penciller>{}</Penciller>\n",
            xml_escape(artist)
        ));
    }
    if let Some(publisher) = &unit.metadata.publisher {
        xml.push_str(&format!(
            "  <Publisher>{}</Publisher>\n",
            xml_escape(publisher)
        ));
    }
    if let Some(year) = unit.metadata.year {
        xml.push_str(&format!("  <Year>{year}</Year>\n"));
    }
    if let Some(description) = &unit.metadata.description {
        xml.push_str(&format!(
            "  <Summary>{}</Summary>\n",
            xml_escape(description)
        ));
    }
    if !unit.metadata.tags.is_empty() {
        xml.push_str(&format!(
            "  <Genre>{}</Genre>\n",
            xml_escape(&unit.metadata.tags.join(", "))
        ));
    }
    if let Some(language) = &unit.metadata.language {
        xml.push_str(&format!(
            "  <LanguageISO>{}</LanguageISO>\n",
            xml_escape(language)
        ));
    }
    if unit.metadata.nsfw {
        xml.push_str("  <AgeRating>Adults Only 18+</AgeRating>\n");
    }
    xml.push_str(&format!("  <PageCount>{}</PageCount>\n", unit.page_count));
    xml.push_str("  <Pages>\n");
    xml.push_str(&format!(
        "    <Page Image=\"{}\" Type=\"FrontCover\" />\n",
        unit.cover_page
    ));
    xml.push_str("  </Pages>\n</ComicInfo>\n");
    xml
}

pub fn build_wenman_json(unit: &AssetUnit, page_names: &[String]) -> Result<String> {
    let pages: Vec<serde_json::Value> = page_names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            serde_json::json!({
                "no": index + 1,
                "file_name": name,
            })
        })
        .collect();
    let value = serde_json::json!({
        "schema": "wenman.asset.v1",
        "app": "wenman",
        "packed_at": crate::store::now_ms(),
        "work": {
            "title": unit.work_title,
            "series": unit.series,
            "work_type": unit.work_type,
        },
        "unit": {
            "type": unit.unit_type,
            "volume_no": unit.volume_no,
            "chapter_no": unit.chapter_no,
            "chapter_title": unit.chapter_title,
            "page_count": unit.page_count,
            "cover_page": unit.cover_page,
        },
        "metadata": unit.metadata,
        "pages": pages,
    });
    Ok(serde_json::to_string_pretty(&value)?)
}

/// 把 source（必须是 CBZ/ZIP）重新打包成 canonical CBZ：
/// - 页面数据 raw copy，不重新压缩；
/// - 跳过旧的元数据文件；
/// - 写入新的 ComicInfo.xml 和 wenman.json。
pub fn pack_cbz(
    source: &Path,
    dest: &Path,
    unit: &AssetUnit,
    page_names: &[String],
) -> Result<()> {
    pack_cbz_inner(source, dest, unit, page_names, None)
}

/// 只复制 include 列表里的页面条目，用于把多卷 ZIP 拆成单个卷资产。
pub fn pack_cbz_filtered(
    source: &Path,
    dest: &Path,
    unit: &AssetUnit,
    page_names: &[String],
    include: &[String],
) -> Result<()> {
    pack_cbz_inner(source, dest, unit, page_names, Some(include))
}

fn pack_cbz_inner(
    source: &Path,
    dest: &Path,
    unit: &AssetUnit,
    page_names: &[String],
    include: Option<&[String]>,
) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建资产目录失败：{}", parent.display()))?;
    }

    // MUPD-02：`source == dest` 时先 `File::open` 再 `File::create(dest)` 会把源文件
    // 原地截断（ZIP 读端随即读到 0 字节）。先写到同目录临时文件，成功后再原子替换，
    // 既防自覆盖，也避免中途失败留下半截 canonical 资产。
    let file_name = dest
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("asset.cbz");
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    let temp_dest = dest.with_file_name(format!(
        ".{file_name}.tmp-{}-{nonce}.cbz",
        std::process::id()
    ));

    let write_result = (|| -> Result<()> {
        let source_file =
            File::open(source).with_context(|| format!("打开源文件失败：{}", source.display()))?;
        let mut archive = zip::ZipArchive::new(source_file)
            .with_context(|| format!("源文件不是 ZIP/CBZ：{}", source.display()))?;
        let dest_file = File::create(&temp_dest)
            .with_context(|| format!("创建资产文件失败：{}", dest.display()))?;
        let mut writer = zip::ZipWriter::new(dest_file);
        let page_options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        let metadata_options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);

        for index in 0..archive.len() {
            let mut entry = archive.by_index(index)?;
            if entry.is_dir() {
                continue;
            }
            let name = decode_zip_name(entry.name_raw());
            if is_metadata_file(&name) {
                continue;
            }
            if let Some(include) = include {
                if !include.iter().any(|candidate| candidate == &name) {
                    continue;
                }
            }
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            writer.start_file(&name, page_options)?;
            writer.write_all(&bytes)?;
        }

        writer.start_file("ComicInfo.xml", metadata_options)?;
        writer.write_all(build_comicinfo_xml(unit).as_bytes())?;

        writer.start_file("wenman.json", metadata_options)?;
        writer.write_all(build_wenman_json(unit, page_names)?.as_bytes())?;

        writer.finish()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temp_dest);
        return Err(error);
    }
    std::fs::rename(&temp_dest, dest).with_context(|| {
        format!(
            "替换资产文件失败：{} -> {}",
            temp_dest.display(),
            dest.display()
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit() -> AssetUnit {
        AssetUnit {
            work_title: "测试".into(),
            series: "测试".into(),
            work_type: "manga".into(),
            unit_type: "chapter".into(),
            volume_no: Some(1),
            chapter_no: Some(1.0),
            chapter_title: Some("第1话".into()),
            page_count: 1,
            cover_page: 0,
            metadata: AssetMetadata::default(),
        }
    }

    /// MUPD-02：source == dest 的原地重打包先把内容写临时文件再替换，不得截断源资产。
    #[test]
    fn pack_cbz_in_place_does_not_truncate_source() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "wenman-asset-pack-{}-{nonce}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("chapter-1.000.cbz");
        {
            let file = File::create(&path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            writer.start_file("0001.jpg", options).unwrap();
            writer.write_all(b"page-one-bytes").unwrap();
            writer.finish().unwrap();
        }
        pack_cbz(&path, &path, &unit(), &["0001.jpg".to_string()]).expect("原地重打包不得失败");
        {
            let file = File::open(&path).unwrap();
            let mut archive = zip::ZipArchive::new(file).unwrap();
            {
                let mut page = archive.by_name("0001.jpg").expect("页面条目不能丢");
                let mut bytes = Vec::new();
                page.read_to_end(&mut bytes).unwrap();
                assert_eq!(bytes, b"page-one-bytes", "页面内容不得被截断");
            }
            assert!(archive.by_name("ComicInfo.xml").is_ok(), "应写入元数据");
            assert!(archive.by_name("wenman.json").is_ok(), "应写入清单");
        }
        let leftovers: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(leftovers.len(), 1, "不得残留临时文件");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
