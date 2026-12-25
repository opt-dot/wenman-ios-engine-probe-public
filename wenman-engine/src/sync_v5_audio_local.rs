//! iOS 本地音频导入 / 封面原图 / 删除。
//!
//! 对齐桌面与 Android 的实现（`wenman-core::import::import_audio_item` + v5.1 封面资源）：
//! - 本地导入把文件登记进 `wenman.db` 的 `audio_works` / `audio_assets`（`sync_origin=local`），
//!   由 `sync_v5_audio::bridge_audio` 提交 `album.upsert` / `track.upsert`；
//! - 封面以**原图字节**落盘（`audio_covers/<work_id>/cover.<ext>`，随后由 v5.1 桥按内容
//!   寻址 `audio_covers/sha256/<sha>.<ext>` 并上传成 `w5r|role=cover` 资源）；
//!   `cover_thumb` 只是给旧 UI 的本地派生 160px 缩略图，不是同步真源；
//! - 桌面/Android 的 `wenman_core::audio::cover_bytes` 只支持 FLAC/MP3/WAV 内嵌封面；
//!   iOS 还支持 m4a/aac/ogg/opus/aiff，由 Swift 用 AVFoundation 取出内嵌/同级封面原图字节
//!   后传 `artwork_base64`，这里只在库里还没有可用原图时落盘（原图文件优先，不降级覆盖）；
//! - 删除走软删（`deleted_at`），下一次桥接会提交 `track.delete` / `album.delete`。

use base64::Engine as _;
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use std::path::Path;
use wenman_core::import::AudioImportRequest;
use wenman_core::store;

fn req_str(request: &Value, key: &str) -> Option<String> {
    request
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn req_u32(request: &Value, key: &str) -> Option<u32> {
    request
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
}

fn req_u8(request: &Value, key: &str) -> Option<u8> {
    request
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|value| u8::try_from(value).ok())
}

fn sniff_image_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(b"\xff\xd8") {
        "image/jpeg"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else if bytes.starts_with(b"GIF8") {
        "image/gif"
    } else if bytes.len() >= 2 && &bytes[0..2] == b"BM" {
        "image/bmp"
    } else {
        "image/jpeg"
    }
}

fn resolve_stored_path(data_dir: &Path, stored: &str) -> std::path::PathBuf {
    let path = std::path::PathBuf::from(stored);
    if path.is_absolute() {
        path
    } else {
        data_dir.join(path)
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

/// 单源原图落盘：一份内容只存 `audio_covers/sha256/<sha>.<ext>`，
/// 多个专辑共用同一张图时不会各存一份（对齐《音频封面单源本地文件方案》）。
fn write_content_addressed_cover(
    data_dir: &Path,
    bytes: &[u8],
    mime: &str,
) -> Result<String, String> {
    if bytes.is_empty() {
        return Err("封面字节为空".to_string());
    }
    let sha = sha256_hex(bytes);
    let ext = wenman_core::audio::cover_extension(mime);
    let relative = format!("audio_covers/sha256/{sha}.{ext}");
    let abs = data_dir.join(&relative);
    let existing_ok = std::fs::metadata(&abs)
        .map(|meta| meta.is_file() && meta.len() == bytes.len() as u64)
        .unwrap_or(false);
    if !existing_ok {
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("创建封面临时目录失败：{error}"))?;
        }
        let temp = abs.with_file_name(format!(
            ".tmp-{}-{}",
            std::process::id(),
            store::now_ms()
        ));
        std::fs::write(&temp, bytes)
            .map_err(|error| format!("写入封面临时文件失败：{error}"))?;
        if abs.exists() {
            let _ = std::fs::remove_file(&abs);
        }
        std::fs::rename(&temp, &abs).map_err(|error| {
            let _ = std::fs::remove_file(&temp);
            format!("替换封面缓存文件失败：{error}")
        })?;
    }
    Ok(relative)
}

/// 把某个专辑的 `cover_path` 归一化为内容寻址单源文件：
/// - 已是 `audio_covers/sha256/...` 且文件存在：只清掉旧派生 `cover_thumb`；
/// - 旧 `audio_covers/<work_id>/cover.*`（core 导入或旧版）：读原图字节，写到
///   `audio_covers/sha256/<sha>.<ext>`，把 `cover_path` 指过去，清掉 `cover_thumb`；
/// - 原图文件缺失：不动 `cover_path`（避免丢信息），只清 `cover_thumb` 由调用方决定。
fn normalize_work_cover(
    conn: &rusqlite::Connection,
    data_dir: &Path,
    work_id: i64,
) -> Result<Option<String>, String> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT cover_path FROM audio_works WHERE id = ?1",
            [work_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("读取作品封面路径失败：{error}"))?
        .flatten();
    let Some(stored) = stored
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    if stored.starts_with("audio_covers/sha256/") {
        let exists = resolve_stored_path(data_dir, &stored).is_file();
        if exists {
            let _ = conn.execute(
                "UPDATE audio_works SET cover_thumb = NULL WHERE id = ?1",
                [work_id],
            );
        }
        return Ok(Some(stored));
    }
    let abs = resolve_stored_path(data_dir, &stored);
    let bytes = match std::fs::read(&abs) {
        Ok(bytes) if !bytes.is_empty() => bytes,
        _ => {
            // 原图文件不可读：保留 cover_path 字符串，但不再保留派生缩略图误导 UI。
            let _ = conn.execute(
                "UPDATE audio_works SET cover_thumb = NULL WHERE id = ?1",
                [work_id],
            );
            return Ok(Some(stored));
        }
    };
    let mime = sniff_image_mime(&bytes);
    let relative = write_content_addressed_cover(data_dir, &bytes, mime)?;
    conn.execute(
        "UPDATE audio_works
            SET cover_path = ?2, cover_thumb = NULL, updated_at = ?3
          WHERE id = ?1",
        params![work_id, relative, store::now_ms()],
    )
    .map_err(|error| format!("归一化单源封面路径失败：{error}"))?;
    // 旧的按专辑拷贝文件如果就在 audio_covers/<work_id>/ 下，删除它避免留两份；
    // 其他路径（可能被手工引用）不动。
    let old_dir_name = format!("audio_covers/{work_id}");
    if stored.starts_with(&old_dir_name) && stored != relative {
        let _ = std::fs::remove_file(&abs);
    }
    Ok(Some(relative))
}

/// 没有可用原图时，用给定原图字节落盘（单源内容寻址）并更新派生字段。
/// 与原图优先一致：库里已有可用原图文件时**不覆盖**。
fn ensure_work_cover(
    conn: &rusqlite::Connection,
    data_dir: &Path,
    work_id: i64,
    bytes: &[u8],
    mime_hint: Option<&str>,
) -> Result<Option<String>, String> {
    if bytes.is_empty() {
        return Ok(None);
    }
    let current: Option<String> = conn
        .query_row(
            "SELECT cover_path FROM audio_works WHERE id = ?1",
            [work_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("读取作品封面路径失败：{error}"))?
        .flatten();
    if let Some(stored) = current
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if resolve_stored_path(data_dir, stored).is_file() {
            return Ok(Some(stored.to_string()));
        }
    }
    let mime = mime_hint
        .map(str::trim)
        .filter(|value| value.starts_with("image/"))
        .map(str::to_string)
        .unwrap_or_else(|| sniff_image_mime(bytes).to_string());
    let relative = write_content_addressed_cover(data_dir, bytes, &mime)?;
    let ambient = wenman_core::ambient::extract_from_bytes(bytes)
        .ok()
        .map(|color| color.primary.to_hex());
    conn.execute(
        "UPDATE audio_works
            SET cover_path = ?2,
                cover_thumb = NULL,
                ambient_color = COALESCE(ambient_color, ?3),
                updated_at = ?4
          WHERE id = ?1",
        params![work_id, relative, ambient, store::now_ms()],
    )
    .map_err(|error| format!("写入作品封面失败：{error}"))?;
    Ok(Some(relative))
}

/// 每次音频桥接/导入后调用：把 iOS 库里的旧式封面路径归一化为单源原图，
/// 并清掉派生 `cover_thumb`（可能由旧导入/共享桥的旧 UI 兼容写回）。
/// 已归一化的行不再被选中，重复调用成本很低。
pub(crate) fn normalize_local_covers(data_dir: &Path) -> Result<usize, String> {
    let conn = store::open_db(&data_dir.join("wenman.db"))
        .map_err(|error| format!("打开业务库失败：{error}"))?;
    let pending: Vec<i64> = {
        let mut statement = conn
            .prepare(
                "SELECT id FROM audio_works
                  WHERE cover_path IS NOT NULL AND TRIM(cover_path) <> ''
                    AND cover_path NOT LIKE 'audio_covers/sha256/%'
                  ORDER BY id",
            )
            .map_err(|error| format!("准备封面归一化查询失败：{error}"))?;
        let rows = statement
            .query_map([], |row| row.get::<_, i64>(0))
            .map_err(|error| format!("查询待归一化封面失败：{error}"))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row.map_err(|error| format!("读取待归一化封面失败：{error}"))?);
        }
        ids
    };
    let mut converted = 0usize;
    for work_id in pending {
        if normalize_work_cover(&conn, data_dir, work_id)?.is_some() {
            converted += 1;
        }
    }
    // 清理任何仍残留的派生缩略图（只在原图文件可读时清，避免丢掉唯一的旧数据）。
    let thumbs: Vec<(i64, Option<String>)> = {
        let mut statement = conn
            .prepare("SELECT id, cover_path FROM audio_works WHERE cover_thumb IS NOT NULL")
            .map_err(|error| format!("准备派生缩略图清理查询失败：{error}"))?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(|error| format!("查询派生缩略图失败：{error}"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|error| format!("读取派生缩略图失败：{error}"))?);
        }
        out
    };
    for (work_id, cover_path) in thumbs {
        let has_original = cover_path
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| resolve_stored_path(data_dir, value).is_file())
            .unwrap_or(false);
        if has_original {
            let _ = conn.execute(
                "UPDATE audio_works SET cover_thumb = NULL WHERE id = ?1",
                [work_id],
            );
        }
    }
    Ok(converted)
}

/// `v5_audio_import_local`：把 Swift 已复制到沙盒的本地音频文件登记进业务库。
///
/// 参数（JSON）：
/// `path`（绝对路径，必填）、`title`/`artist`/`album`/`album_artist`、`track_no`/`disc_no`/
/// `year`/`genre`/`duration_secs`/`sample_rate`/`bit_depth`/`channels`/`bitrate_kbps`、
/// `folder`（相对扫描根的目录，用于专辑兜底）、`folder_root_name`、
/// `artwork_base64` + `artwork_mime`（可选，Swift AVFoundation 取出的封面原图）、
/// `lyrics`（可选）。
pub(crate) fn import_local_audio(data_dir: &Path, request: &Value) -> Result<Value, String> {
    let path = req_str(request, "path").ok_or_else(|| "缺少 path 参数。".to_string())?;
    let path_ref = Path::new(&path);
    if !path_ref.is_file() {
        return Err(format!("本地音频文件不存在：{path}"));
    }
    let file_name = path_ref
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("无法读取文件名：{path}"))?
        .to_string();
    let extension = path_ref
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase())
        .unwrap_or_else(|| "audio".to_string());
    let content_kind = req_str(request, "content_kind").unwrap_or_else(|| "music".to_string());
    let title = req_str(request, "title").unwrap_or_else(|| {
        path_ref
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or("未命名")
            .to_string()
    });
    let import_request = AudioImportRequest {
        path: path.clone(),
        name: file_name,
        format: extension,
        content_kind,
        album: req_str(request, "album"),
        title: Some(title),
        artist: req_str(request, "artist"),
        album_artist: req_str(request, "album_artist"),
        track_no: req_u32(request, "track_no"),
        disc_no: req_u32(request, "disc_no"),
        year: req_u32(request, "year"),
        genre: req_str(request, "genre"),
        duration_secs: request
            .get("duration_secs")
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite() && *value >= 0.0),
        sample_rate: req_u32(request, "sample_rate"),
        bit_depth: req_u8(request, "bit_depth"),
        channels: req_u8(request, "channels"),
        bitrate_kbps: req_u32(request, "bitrate_kbps"),
        folder_hint: request
            .get("folder")
            .and_then(Value::as_str)
            .map(str::to_string),
        folder_root_name: req_str(request, "folder_root_name"),
    };
    let db_path = data_dir.join("wenman.db");
    let outcome = wenman_core::import::import_audio_item(&db_path, &import_request, Some(data_dir))
        .map_err(|error| format!("导入本地音频失败：{error}"))?;
    let work_id = outcome
        .audio_work_id
        .ok_or_else(|| "导入本地音频未返回作品 id。".to_string())?;
    let asset_id = outcome
        .audio_asset_id
        .ok_or_else(|| "导入本地音频未返回曲目 id。".to_string())?;
    let conn = store::open_db(&db_path).map_err(|error| format!("打开业务库失败：{error}"))?;

    // 1) 导入后 core 可能已写入 `audio_covers/<work_id>/cover.*`（FLAC/MP3/WAV 内嵌封面）；
    //    Swift 还可能传入 m4a 等格式的封面原图。统一归一化成单源内容寻址文件。
    if let Some(encoded) = req_str(request, "artwork_base64") {
        match base64::engine::general_purpose::STANDARD.decode(encoded.as_bytes()) {
            Ok(bytes) if !bytes.is_empty() => {
                let mime_hint = req_str(request, "artwork_mime");
                if let Err(error) =
                    ensure_work_cover(&conn, data_dir, work_id, &bytes, mime_hint.as_deref())
                {
                    // 封面失败不算导入失败（与桌面一致：曲目已入库）。
                    eprintln!("wenman: 本地音频封面落盘失败：{error}");
                }
            }
            Ok(_) => {}
            Err(error) => eprintln!("wenman: 本地音频封面 base64 解码失败：{error}"),
        }
    }
    if let Err(error) = normalize_work_cover(&conn, data_dir, work_id) {
        eprintln!("wenman: 本地音频封面归一化失败：{error}");
    }

    // 2) 歌词（Swift 从内嵌/同目录 .lrc 取到的文本）。
    if let Some(lyrics) = request
        .get("lyrics")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let _ = conn.execute(
            "UPDATE audio_assets SET lyrics = ?2, lyrics_json = NULL, updated_at = ?3 WHERE id = ?1",
            params![asset_id, lyrics, store::now_ms()],
        );
    }

    let uid: Option<String> = conn
        .query_row("SELECT uid FROM audio_assets WHERE id = ?1", [asset_id], |row| {
            row.get(0)
        })
        .optional()
        .map_err(|error| format!("读取本地曲目 uid 失败：{error}"))?
        .flatten();
    let cover_path: Option<String> = conn
        .query_row(
            "SELECT cover_path FROM audio_works WHERE id = ?1",
            [work_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("读取本地专辑封面路径失败：{error}"))?
        .flatten();
    let album_uid: Option<String> = conn
        .query_row(
            "SELECT album_uid FROM audio_works WHERE id = ?1",
            [work_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("读取本地专辑 uid 失败：{error}"))?
        .flatten();

    Ok(json!({
        "path": outcome.path,
        "title": outcome.title,
        "album": outcome.album,
        "content_kind": outcome.content_kind,
        "audio_work_id": work_id,
        "audio_asset_id": asset_id,
        "uid": uid,
        "album_uid": album_uid,
        "cover_path": cover_path,
        "replaced": outcome.replaced,
        "content_changed": outcome.content_changed,
        "note": outcome.note,
    }))
}

fn find_album_cover(
    conn: &rusqlite::Connection,
    album_id: &str,
) -> Result<Option<(i64, Option<String>)>, String> {
    let trimmed = album_id.trim();
    let bare = trimmed.strip_prefix("album:").unwrap_or(trimmed);
    let by_uid: Option<(i64, Option<String>)> = conn
        .query_row(
            "SELECT id, cover_path FROM audio_works
              WHERE album_uid = ?1 AND deleted_at IS NULL LIMIT 1",
            [bare],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| format!("查询音频专辑失败：{error}"))?;
    if by_uid.is_some() {
        return Ok(by_uid);
    }
    let numeric = bare
        .strip_prefix("album-")
        .unwrap_or(bare)
        .parse::<i64>()
        .ok();
    if let Some(id) = numeric {
        return conn
            .query_row(
                "SELECT id, cover_path FROM audio_works WHERE id = ?1 AND deleted_at IS NULL",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| format!("查询音频专辑失败：{error}"));
    }
    Ok(None)
}

/// `v5_audio_cover`：按专辑读取本地**原图**文件并返回 data URL。
/// 桌面 `audio_work_cover` 的 iOS 等价物：只读 `cover_path` 指向的资源文件，
/// 不读旧 `cover_thumb`；缺原图时尝试一次 `backfill_audio_cover_for_work`。
pub(crate) fn audio_cover(data_dir: &Path, album_id: &str) -> Result<Value, String> {
    let conn = store::open_db(&data_dir.join("wenman.db"))
        .map_err(|error| format!("打开业务库失败：{error}"))?;
    let Some((work_id, mut cover_path)) = find_album_cover(&conn, album_id)? else {
        return Ok(json!({ "data_url": Value::Null, "path": Value::Null }));
    };
    let valid = cover_path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| resolve_stored_path(data_dir, value).is_file())
        .unwrap_or(false);
    if !valid {
        let _ = wenman_core::import::backfill_audio_cover_for_work(&conn, data_dir, work_id);
        cover_path = conn
            .query_row(
                "SELECT cover_path FROM audio_works WHERE id = ?1",
                [work_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| format!("读取音频封面路径失败：{error}"))?
            .flatten();
    }
    let Some(stored) = cover_path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(json!({ "data_url": Value::Null, "path": Value::Null }));
    };
    let path = resolve_stored_path(data_dir, stored);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) if !bytes.is_empty() => bytes,
        _ => return Ok(json!({ "data_url": Value::Null, "path": Value::Null })),
    };
    let mime = sniff_image_mime(&bytes);
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(json!({
        "data_url": format!("data:{mime};base64,{encoded}"),
        "path": stored,
    }))
}

/// `v5_audio_delete_local`：软删本地曲目；最后一条曲目删掉时同时软删专辑。
/// 桥接下一轮会据此提交 `track.delete` / `album.delete`（v5.1 remove-wins）。
pub(crate) fn delete_local_audio(data_dir: &Path, track_id: &str) -> Result<Value, String> {
    let conn = store::open_db(&data_dir.join("wenman.db"))
        .map_err(|error| format!("打开业务库失败：{error}"))?;
    let trimmed = track_id.trim();
    let row: Option<(i64, i64)> = conn
        .query_row(
            "SELECT id, audio_work_id FROM audio_assets
              WHERE (uid = ?1 OR CAST(id AS TEXT) = ?1) AND deleted_at IS NULL
              LIMIT 1",
            [trimmed],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| format!("查询本地曲目失败：{error}"))?;
    let Some((asset_id, work_id)) = row else {
        return Ok(json!({ "deleted": false, "reason": "曲目不存在或已删除" }));
    };
    let now = store::now_ms();
    conn.execute(
        "UPDATE audio_assets SET deleted_at = ?2, updated_at = ?2 WHERE id = ?1",
        params![asset_id, now],
    )
    .map_err(|error| format!("删除本地曲目失败：{error}"))?;
    let remaining: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM audio_assets
              WHERE audio_work_id = ?1 AND deleted_at IS NULL",
            [work_id],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let mut work_deleted = false;
    if remaining == 0 {
        conn.execute(
            "UPDATE audio_works SET deleted_at = ?2, updated_at = ?2 WHERE id = ?1",
            params![work_id, now],
        )
        .map_err(|error| format!("删除本地专辑失败：{error}"))?;
        work_deleted = true;
    }
    Ok(json!({
        "deleted": true,
        "audio_asset_id": asset_id,
        "audio_work_id": work_id,
        "work_deleted": work_deleted,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    // 1x1 PNG（覆盖：存在可用原图、中文/路径、sha 派生字段）
    const PNG_1X1: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wenman-v5-audio-local-{name}-{}-{}",
            std::process::id(),
            store::now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn local_import_writes_original_cover_and_delete_soft_deletes() {
        let dir = temp_dir("cover");
        let file = dir.join("song.m4a");
        // import_audio_item 不解析容器；用任意字节即可验证登记/封面/删除链路。
        std::fs::write(&file, b"fake-m4a-bytes").unwrap();
        let request = json!({
            "path": file.to_string_lossy(),
            "title": "本地歌曲",
            "artist": "歌手甲",
            "album": "本地专辑",
            "album_artist": "歌手甲",
            "duration_secs": 123.4,
            "folder": "",
            "folder_root_name": "Music",
            "artwork_base64": PNG_1X1,
        });
        let outcome = import_local_audio(&dir, &request).unwrap();
        let uid = outcome["uid"].as_str().unwrap().to_string();
        let album_uid = outcome["album_uid"].as_str().map(str::to_string);
        let cover_path = outcome["cover_path"].as_str().unwrap().to_string();
        assert!(
            cover_path.starts_with("audio_covers/sha256/"),
            "cover 必须按 sha 单源存放：{cover_path}"
        );
        assert!(resolve_stored_path(&dir, &cover_path).is_file());
        let conn = store::open_db(&dir.join("wenman.db")).unwrap();
        let thumb: Option<String> = conn
            .query_row(
                "SELECT cover_thumb FROM audio_works WHERE id = ?1",
                [outcome["audio_work_id"].as_i64().unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(thumb.is_none(), "不再生成/保存派生 cover_thumb");

        // 原图 data URL 走 cover_path，不是 cover_thumb。
        let album_id = album_uid.clone().unwrap_or_else(|| format!("album-{}", outcome["audio_work_id"]));
        let original = audio_cover(&dir, &album_id).unwrap();
        assert!(original["data_url"]
            .as_str()
            .unwrap_or("")
            .starts_with("data:image/png;base64,"));

        // 删除：曲目+空专辑软删。
        let deleted = delete_local_audio(&dir, &uid).unwrap();
        assert_eq!(deleted["deleted"], true);
        assert_eq!(deleted["work_deleted"], true);
        let again = delete_local_audio(&dir, &uid).unwrap();
        assert_eq!(again["deleted"], false);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
