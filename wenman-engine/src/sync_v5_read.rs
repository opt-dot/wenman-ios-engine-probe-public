//! v5.1 本地业务库只读视图。
//!
//! v5.1 迁移后 iOS 的书库/音频/视频/AI 列表不再读旧 JSON 索引或扫频道，
//! 而是读 `wenman.db` 里由桥接同步落库的真实业务表。这里把查询结果整理成
//! 与既有 iOS DTO 兼容的 JSON 字段，尽量让 Swift 只换数据源、不重写页面。
//!
//! 注意：
//! - 旧 `remote_library_index.json` / `video_remote_list` / `ai_sync_*` 不再作为这些列表的真相；
//! - 书库/音频封面只从本地资源缓存文件读取（`works.cover_path` / `audio_works.cover_path`）；
//!   音频封面是单源原图（`audio_covers/sha256/<sha>.<ext>`），不再生成/下发 `cover_thumb`；
//! - 没有远程消息的 local-only 作品不进手机书架（与 Android 24→20 一致）。

use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use wenman_core::store;

fn open_db(data_dir: &Path) -> Result<Connection, String> {
    store::open_db(&data_dir.join("wenman.db")).map_err(|error| format!("打开业务库失败：{error}"))
}

// ---------------------------------------------------------------------------
// revision 与按 revision 的读缓存
//
// Swift 侧每 4s/90s 不再无条件全量重载：先调 `v5_revisions` 取四个域的轻量
// revision（只做 COUNT/MAX/SUM 聚合），没变化就直接跳过。引擎侧纯读 action
// 仍按 revision 缓存最终 JSON，即使有人绕过 Swift 门控直接调用也不会重复
// 做 N+1 查询与序列化。缓存只在进程生命周期内有效，键里带上 data_dir。
// ---------------------------------------------------------------------------

fn read_cache_slot() -> &'static Mutex<HashMap<String, (String, Value)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (String, Value)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cached_json_lookup(key: &str, revision: &str) -> Option<Value> {
    let guard = read_cache_slot().lock().ok()?;
    let (cached_revision, value) = guard.get(key)?;
    if cached_revision == revision {
        Some(value.clone())
    } else {
        None
    }
}

fn cached_json_store(key: String, revision: &str, value: &Value) {
    if let Ok(mut guard) = read_cache_slot().lock() {
        if guard.len() > 4096 {
            guard.clear();
        }
        guard.insert(key, (revision.to_string(), value.clone()));
    }
}

/// 按 revision 缓存一个 JSON 结果：revision 相同直接返回缓存值，否则重算。
pub(crate) fn cached_json<F>(cache_key: String, revision: &str, build: F) -> Result<Value, String>
where
    F: FnOnce() -> Result<Value, String>,
{
    if let Some(value) = cached_json_lookup(&cache_key, revision) {
        return Ok(value);
    }
    let value = build()?;
    cached_json_store(cache_key, revision, &value);
    Ok(value)
}

/// 按 revision 缓存一段文本（AI 章节/目录正文）。
pub(crate) fn cached_text<F>(cache_key: String, revision: &str, build: F) -> Result<String, String>
where
    F: FnOnce() -> Result<String, String>,
{
    if let Some(Value::String(text)) = cached_json_lookup(&cache_key, revision) {
        return Ok(text);
    }
    let text = build()?;
    cached_json_store(cache_key, revision, &Value::String(text.clone()));
    Ok(text)
}

fn revision_token(conn: &Connection, parts: &[&str]) -> String {
    let mut token = String::new();
    for sql in parts {
        let value: i64 = conn
            .query_row(sql, [], |row| row.get::<_, i64>(0))
            .unwrap_or(0);
        if !token.is_empty() {
            token.push('|');
        }
        token.push_str(&value.to_string());
    }
    token
}

/// audio 域 revision：专辑/曲目行数、最大 updated_at、删除数与曲目总大小。
pub(crate) fn audio_revision_token(conn: &Connection) -> String {
    revision_token(
        conn,
        &[
            "SELECT COUNT(*) FROM audio_works",
            "SELECT CAST(COALESCE(MAX(updated_at), 0) AS INTEGER) FROM audio_works",
            "SELECT COUNT(*) FROM audio_works WHERE deleted_at IS NOT NULL",
            "SELECT COUNT(*) FROM audio_assets",
            "SELECT CAST(COALESCE(MAX(updated_at), 0) AS INTEGER) FROM audio_assets",
            "SELECT COUNT(*) FROM audio_assets WHERE deleted_at IS NOT NULL",
            "SELECT CAST(COALESCE(SUM(file_size), 0) AS INTEGER) FROM audio_assets",
        ],
    )
}

/// library 域 revision：作品/卷/资产行数、最大 updated_at 与删除数。
pub(crate) fn library_revision_token(conn: &Connection) -> String {
    revision_token(
        conn,
        &[
            "SELECT COUNT(*) FROM works",
            "SELECT CAST(COALESCE(MAX(updated_at), 0) AS INTEGER) FROM works",
            "SELECT COUNT(*) FROM works WHERE deleted_at IS NOT NULL",
            "SELECT COUNT(*) FROM volumes",
            "SELECT CAST(COALESCE(MAX(updated_at), 0) AS INTEGER) FROM volumes",
            "SELECT COUNT(*) FROM volumes WHERE deleted_at IS NOT NULL",
            "SELECT COUNT(*) FROM assets",
            "SELECT CAST(COALESCE(MAX(updated_at), 0) AS INTEGER) FROM assets",
            "SELECT COUNT(*) FROM assets WHERE deleted_at IS NOT NULL",
        ],
    )
}

/// video 域 revision：视频/分片/本地状态/共享活动/进度/本机播放寄存器。
/// 表缺失（老库）时 query_row 失败按 0 计，不会让整个 revision 失败。
pub(crate) fn video_revision_token(conn: &Connection) -> String {
    revision_token(
        conn,
        &[
            "SELECT COUNT(*) FROM sync_video",
            "SELECT CAST(COALESCE(MAX(updated_at), 0) AS INTEGER) FROM sync_video",
            "SELECT COUNT(*) FROM sync_video_part",
            "SELECT COUNT(*) FROM sync_video_local",
            "SELECT CAST(COALESCE(MAX(updated_at), 0) AS INTEGER) FROM sync_video_local",
            "SELECT COUNT(*) FROM sync_v5_video_activity",
            "SELECT CAST(COALESCE(SUM(updated_at), 0) AS INTEGER) FROM sync_v5_video_activity",
            "SELECT COUNT(*) FROM sync_v5_video_progress",
            "SELECT CAST(COALESCE(SUM(updated_at), 0) AS INTEGER) FROM sync_v5_video_progress",
            "SELECT COUNT(*) FROM sync_video_play",
            "SELECT COUNT(*) FROM sync_video_views",
        ],
    )
}

/// AI 域 revision：项目/章节行数、最大 updated_at、项目 rev 之和与墓碑。
pub(crate) fn ai_revision_token(conn: &Connection) -> String {
    revision_token(
        conn,
        &[
            "SELECT COUNT(*) FROM ai_projects",
            "SELECT CAST(COALESCE(MAX(updated_at), 0) AS INTEGER) FROM ai_projects",
            "SELECT CAST(COALESCE(SUM(rev), 0) AS INTEGER) FROM ai_projects",
            "SELECT COUNT(*) FROM ai_chapters",
            "SELECT CAST(COALESCE(MAX(updated_at), 0) AS INTEGER) FROM ai_chapters",
            "SELECT COUNT(*) FROM ai_tombstones",
            "SELECT CAST(COALESCE(MAX(at), 0) AS INTEGER) FROM ai_tombstones",
        ],
    )
}

/// 一次调用返回四个域的 revision，供 Swift 端刷新门控使用。
pub(crate) fn revisions(data_dir: &Path) -> Result<Value, String> {
    let conn = open_db(data_dir)?;
    Ok(json!({
        "audio": audio_revision_token(&conn),
        "library": library_revision_token(&conn),
        "video": video_revision_token(&conn),
        "ai": ai_revision_token(&conn),
    }))
}

pub(crate) fn audio_revision(data_dir: &Path) -> Result<Value, String> {
    let conn = open_db(data_dir)?;
    Ok(json!({ "revision": audio_revision_token(&conn) }))
}

pub(crate) fn library_revision(data_dir: &Path) -> Result<Value, String> {
    let conn = open_db(data_dir)?;
    Ok(json!({ "revision": library_revision_token(&conn) }))
}

pub(crate) fn video_revision(data_dir: &Path) -> Result<Value, String> {
    let conn = open_db(data_dir)?;
    Ok(json!({ "revision": video_revision_token(&conn) }))
}

pub(crate) fn ai_revision(data_dir: &Path) -> Result<Value, String> {
    let conn = open_db(data_dir)?;
    Ok(json!({ "revision": ai_revision_token(&conn) }))
}

fn open_ai_db(data_dir: &Path) -> Result<Connection, String> {
    let conn = open_db(data_dir)?;
    crate::ai::ensure_ai_schema(&conn)?;
    Ok(conn)
}

fn metadata_value(text: Option<&str>) -> Value {
    text.and_then(|value| serde_json::from_str::<Value>(value).ok())
        .filter(Value::is_object)
        .unwrap_or(Value::Null)
}

fn meta_str(meta: &Value, key: &str) -> Option<String> {
    meta.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn meta_bool(meta: &Value, key: &str) -> bool {
    meta.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn meta_i64(meta: &Value, key: &str) -> Option<i64> {
    meta.get(key).and_then(Value::as_i64)
}

fn meta_genres(meta: &Value) -> Vec<String> {
    meta.get("genres")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_remote(path: &str) -> Option<(i64, i32)> {
    let rest = path.trim().strip_prefix("remote://")?;
    let (channel, message) = rest.split_once('/')?;
    if channel == "v5" {
        return None;
    }
    let channel = channel.parse::<i64>().ok()?;
    let message = message.parse::<i32>().ok().filter(|id| *id > 0)?;
    Some((channel, message))
}

fn work_remote_asset_count(conn: &Connection, work_id: i64) -> Result<i64, String> {
    conn.query_row(
        "SELECT COUNT(*) FROM assets
          WHERE work_id = ?1 AND deleted_at IS NULL
            AND asset_path LIKE 'remote://%'
            AND asset_path NOT LIKE 'remote://v5/%'",
        [work_id],
        |row| row.get(0),
    )
    .map_err(|error| format!("统计作品远程资产失败：{error}"))
}

struct WorkCounts {
    chapters: i64,
    volumes: i64,
    chapter_mode: bool,
}

fn work_counts(conn: &Connection, work_id: i64, work_title: &str) -> Result<WorkCounts, String> {
    let chapters: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM assets
              WHERE work_id = ?1 AND deleted_at IS NULL AND chapter_no IS NOT NULL",
            [work_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("统计作品章节失败：{error}"))?;
    let volumes: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM volumes WHERE work_id = ?1 AND deleted_at IS NULL",
            [work_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("统计作品卷数失败：{error}"))?;
    let mut volume_titles: Vec<(String, bool)> = Vec::new();
    {
        let mut statement = conn
            .prepare(
                "SELECT IFNULL(title, ''), IFNULL(metadata_json, '')
                   FROM volumes
                  WHERE work_id = ?1 AND deleted_at IS NULL
                  ORDER BY volume_no",
            )
            .map_err(|error| format!("准备作品卷查询失败：{error}"))?;
        let rows = statement
            .query_map([work_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| format!("查询作品卷失败：{error}"))?;
        for row in rows {
            let (title, meta_raw) = row.map_err(|error| format!("读取作品卷失败：{error}"))?;
            let meta = metadata_value(Some(meta_raw.as_str()));
            let has_cover = meta.get("cover_local").is_some()
                || meta.get("cover_path").is_some()
                || meta.get("cover_thumb").is_some();
            volume_titles.push((title, has_cover));
        }
    }
    let no_volume_info = volume_titles.is_empty()
        || (volume_titles.len() == 1
            && volume_titles[0].0.trim().is_empty()
            && !volume_titles[0].1);
    let mut chapter_mode = false;
    if chapters > 1 && no_volume_info {
        let mut all_generic = true;
        let mut statement = conn
            .prepare(
                "SELECT IFNULL(chapter_title, '') FROM assets
                  WHERE work_id = ?1 AND deleted_at IS NULL AND chapter_no IS NOT NULL",
            )
            .map_err(|error| format!("准备章节标题查询失败：{error}"))?;
        let rows = statement
            .query_map([work_id], |row| row.get::<_, String>(0))
            .map_err(|error| format!("查询章节标题失败：{error}"))?;
        for row in rows {
            let title = row.map_err(|error| format!("读取章节标题失败：{error}"))?;
            let title = title.trim();
            if !title.is_empty() && title != work_title.trim() {
                all_generic = false;
                break;
            }
        }
        chapter_mode = all_generic;
    }
    Ok(WorkCounts {
        chapters,
        volumes,
        chapter_mode,
    })
}

fn work_row_to_view(
    conn: &Connection,
    id: i64,
    work_type: &str,
    title: &str,
    author: Option<&str>,
    cover_path: Option<&str>,
    metadata_json: Option<&str>,
) -> Result<Value, String> {
    let meta = metadata_value(metadata_json);
    let counts = work_counts(conn, id, title)?;
    let cover_path = cover_path
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    Ok(json!({
        "work_id": id.to_string(),
        "title": title,
        "author": author,
        "work_type": work_type,
        "nsfw": meta_bool(&meta, "nsfw"),
        "chapter_count": counts.chapters,
        "volume_count": counts.volumes,
        "chapter_mode": counts.chapter_mode,
        "cover_message_id": Value::Null,
        "cover_path": cover_path,
        "description": meta_str(&meta, "description"),
        "genres": meta_genres(&meta),
        "year": meta_i64(&meta, "year"),
    }))
}

fn library_index(conn: &Connection) -> Result<Value, String> {
    let mut works = Vec::new();
    let mut albums = 0i64;
    let mut tracks = 0i64;
    {
        let mut statement = conn
            .prepare(
                "SELECT id, work_type, title, author, cover_path, metadata_json
                   FROM works WHERE deleted_at IS NULL ORDER BY id",
            )
            .map_err(|error| format!("准备书库查询失败：{error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            })
            .map_err(|error| format!("查询书库失败：{error}"))?;
        for row in rows {
            let (id, work_type, title, author, cover_path, metadata_json) =
                row.map_err(|error| format!("读取书库行失败：{error}"))?;
            // v5.1 本地书架：无任何远程可读资产的 local-only 作品不进手机书架。
            if work_remote_asset_count(conn, id)? == 0 {
                continue;
            }
            works.push(work_row_to_view(
                conn,
                id,
                &work_type,
                &title,
                author.as_deref(),
                cover_path.as_deref(),
                metadata_json.as_deref(),
            )?);
        }
    }
    albums = conn
        .query_row(
            "SELECT COUNT(*) FROM audio_works WHERE deleted_at IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    tracks = conn
        .query_row(
            "SELECT COUNT(*) FROM audio_assets WHERE deleted_at IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    Ok(json!({
        "found": true,
        "schema": 2,
        "generated_at": store::now_ms(),
        "works": works,
        "audio_albums": albums,
        "audio_tracks": tracks,
    }))
}

pub(crate) fn library_works(data_dir: &Path) -> Result<Value, String> {
    let conn = open_db(data_dir)?;
    let revision = library_revision_token(&conn);
    let cache_key = format!("{}|library_works", data_dir.display());
    cached_json(cache_key, &revision, || library_index(&conn))
}

struct AssetRow {
    chapter_no: Option<f64>,
    chapter_title: Option<String>,
    volume_no: Option<i64>,
    page_count: i64,
    asset_path: String,
    has_remote: bool,
}

fn asset_remote(asset_path: &str) -> (i64, i32) {
    parse_remote(asset_path).unwrap_or((0, 0))
}

fn volume_remote(
    conn: &Connection,
    volume_id: i64,
    work_id: i64,
    volume_no: i64,
) -> Result<Option<(i64, i32)>, String> {
    let linked: Option<Option<i64>> = conn
        .query_row(
            "SELECT COALESCE(reading_asset_id, original_asset_id) FROM volumes WHERE id = ?1",
            [volume_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("查询卷关联资产失败：{error}"))?;
    if let Some(Some(asset_id)) = linked {
        let path: Option<String> = conn
            .query_row(
                "SELECT asset_path FROM assets WHERE id = ?1 AND deleted_at IS NULL",
                [asset_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| format!("查询卷资产路径失败：{error}"))?
            .flatten();
        if let Some(path) = path {
            if let Some(remote) = parse_remote(&path) {
                return Ok(Some(remote));
            }
        }
    }
    // 兜底：同 work/volume_no 的卷级资产。
    let path: Option<String> = conn
        .query_row(
            "SELECT asset_path FROM assets
              WHERE work_id = ?1 AND volume_no = ?2 AND deleted_at IS NULL
                AND chapter_no IS NULL
              ORDER BY id LIMIT 1",
            rusqlite::params![work_id, volume_no],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("查询卷级资产失败：{error}"))?
        .flatten();
    Ok(path.as_deref().and_then(parse_remote))
}

pub(crate) fn library_work_detail(data_dir: &Path, work_id: &str) -> Result<Value, String> {
    let conn = open_db(data_dir)?;
    let id: i64 = work_id
        .trim()
        .parse()
        .map_err(|_| format!("作品编号无效：{work_id}"))?;
    let row = conn
        .query_row(
            "SELECT id, work_type, title, author, cover_path, metadata_json
               FROM works WHERE id = ?1 AND deleted_at IS NULL",
            [id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            },
        )
        .optional()
        .map_err(|error| format!("查询作品失败：{error}"))?
        .ok_or_else(|| format!("找不到作品：{work_id}"))?;
    let (id, work_type, title, author, cover_path, metadata_json) = row;
    let meta = metadata_value(metadata_json.as_deref());

    let mut assets = Vec::new();
    {
        let mut statement = conn
            .prepare(
                "SELECT chapter_no, chapter_title, volume_no, page_count, asset_path,
                        cover_path
                   FROM assets WHERE work_id = ?1 AND deleted_at IS NULL
                  ORDER BY IFNULL(volume_no, 0), IFNULL(chapter_no, -1), id",
            )
            .map_err(|error| format!("准备章节查询失败：{error}"))?;
        let rows = statement
            .query_map([id], |row| {
                Ok((
                    row.get::<_, Option<f64>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            })
            .map_err(|error| format!("查询章节失败：{error}"))?;
        for row in rows {
            let (chapter_no, chapter_title, volume_no, page_count, asset_path, _cover_path) =
                row.map_err(|error| format!("读取章节行失败：{error}"))?;
            let has_remote = parse_remote(&asset_path).is_some();
            assets.push(AssetRow {
                chapter_no,
                chapter_title,
                volume_no,
                page_count,
                asset_path,
                has_remote,
            });
        }
    }

    let mut chapters = Vec::new();
    for asset in &assets {
        let Some(chapter_no) = asset.chapter_no else {
            continue;
        };
        if !asset.has_remote {
            continue;
        }
        let (channel_id, message_id) = asset_remote(&asset.asset_path);
        chapters.push(json!({
            "chapter_no": chapter_no,
            "title": asset.chapter_title,
            "volume_no": asset.volume_no,
            "channel_id": channel_id,
            "message_id": message_id,
            "page_count": asset.page_count,
            "size": 0,
            "cover_message_id": Value::Null,
        }));
    }

    let mut volumes = Vec::new();
    {
        let mut statement = conn
            .prepare(
                "SELECT id, volume_no, title, page_count FROM volumes
                  WHERE work_id = ?1 AND deleted_at IS NULL ORDER BY volume_no",
            )
            .map_err(|error| format!("准备卷查询失败：{error}"))?;
        let rows = statement
            .query_map([id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .map_err(|error| format!("查询卷失败：{error}"))?;
        for row in rows {
            let (volume_id, volume_no, volume_title, page_count) =
                row.map_err(|error| format!("读取卷行失败：{error}"))?;
            let remote = volume_remote(&conn, volume_id, id, volume_no)?;
            let (channel_id, message_id) = remote.unwrap_or((0, 0));
            let size = if remote.is_some() {
                assets
                    .iter()
                    .filter(|asset| asset.volume_no == Some(volume_no) && asset.has_remote)
                    .map(|_| 0u64)
                    .sum::<u64>()
            } else {
                0
            };
            volumes.push(json!({
                "volume_no": volume_no,
                "title": volume_title,
                "channel_id": channel_id,
                "message_id": message_id,
                "page_count": page_count,
                "size": size,
                "cover_message_id": Value::Null,
                "cover_url": Value::Null,
            }));
        }
    }

    let counts = work_counts(&conn, id, &title)?;
    Ok(json!({
        "work_id": id.to_string(),
        "title": title,
        "author": author,
        "description": meta_str(&meta, "description"),
        "work_type": work_type,
        "nsfw": meta_bool(&meta, "nsfw"),
        "genres": meta_genres(&meta),
        "year": meta_i64(&meta, "year"),
        "chapter_count": counts.chapters,
        "volume_count": counts.volumes,
        "chapter_mode": counts.chapter_mode,
        "cover_message_id": Value::Null,
        "cover_path": cover_path
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty()),
        "chapters": chapters,
        "volumes": volumes,
    }))
}

// ---------------------------------------------------------------------------
// 音频
// ---------------------------------------------------------------------------

struct AlbumRow {
    id: i64,
    content_kind: String,
    title: String,
    album_artist: Option<String>,
    year: Option<i64>,
    genre: Option<String>,
    ambient_color: Option<String>,
    cover_path: Option<String>,
    album_uid: Option<String>,
}

fn audio_album_id(album: &AlbumRow) -> String {
    match album.album_uid.as_deref().map(str::trim) {
        Some(uid) if !uid.is_empty() => uid.to_string(),
        _ => format!("album-{}", album.id),
    }
}

/// 一次聚合查询拿到所有专辑的曲目数与总时长，替代每张专辑两条 COUNT/SUM（N+1）。
fn load_album_stats(conn: &Connection) -> Result<HashMap<i64, (i64, f64)>, String> {
    let mut statement = conn
        .prepare(
            "SELECT audio_work_id, COUNT(*), COALESCE(SUM(duration_secs), 0)
               FROM audio_assets WHERE deleted_at IS NULL GROUP BY audio_work_id",
        )
        .map_err(|error| format!("准备音频统计查询失败：{error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, f64>(2)?,
            ))
        })
        .map_err(|error| format!("查询音频统计失败：{error}"))?;
    let mut stats = HashMap::new();
    for row in rows {
        let (album_id, count, duration) =
            row.map_err(|error| format!("读取音频统计失败：{error}"))?;
        stats.insert(album_id, (count, duration));
    }
    Ok(stats)
}

fn audio_album_summary(album: &AlbumRow, track_count: i64, total_duration: f64) -> Value {
    // v5.1 单源原图：DTO 只给 `cover_path`（音频桥按内容寻址落盘的本地原图文件），
    // 不再生成/下发 160px `cover_thumb`；UI 读同一个本地文件自行缩放。
    json!({
        "album_id": audio_album_id(album),
        "title": album.title,
        "content_kind": album.content_kind,
        "album_artist": album.album_artist,
        "year": album.year,
        "genre": album.genre,
        "ambient_color": album.ambient_color,
        "cover_path": album.cover_path,
        "track_count": track_count,
        "total_duration_secs": total_duration,
    })
}

fn audio_track_view(
    album: &AlbumRow,
    album_id: &str,
    row: &rusqlite::Row<'_>,
    include_lyrics: bool,
) -> Result<Value, String> {
    let track_id: String = row
        .get::<_, Option<String>>(0)
        .map_err(|error| format!("读取曲目 uid 失败：{error}"))?
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            row.get::<_, i64>(1)
                .ok()
                .map(|id| format!("track-{id}"))
        })
        .unwrap_or_default();
    let file_name: String = row.get(2).map_err(|error| format!("读取曲目文件名失败：{error}"))?;
    let title: Option<String> = row.get(3).ok().flatten();
    let artist: Option<String> = row.get(4).ok().flatten();
    let disc_no: Option<i64> = row.get(5).ok().flatten();
    let track_no: Option<i64> = row.get(6).ok().flatten();
    let duration_secs: Option<f64> = row.get(7).ok().flatten();
    let sample_rate: Option<i64> = row.get(8).ok().flatten();
    let bit_depth: Option<i64> = row.get(9).ok().flatten();
    let channels: Option<i64> = row.get(10).ok().flatten();
    let bitrate_kbps: Option<i64> = row.get(11).ok().flatten();
    let file_size: i64 = row.get(12).unwrap_or(0);
    let remote_channel_id: Option<i64> = row.get(13).ok().flatten();
    let remote_message_id: Option<i64> = row.get(14).ok().flatten();
    let lyrics: Option<String> = if include_lyrics {
        row.get(15).ok().flatten()
    } else {
        None
    };
    let song_key: Option<String> = row.get(16).ok().flatten();
    let source_preferred: bool = row.get::<_, Option<i64>>(17).ok().flatten().unwrap_or(0) != 0;
    let local_path: Option<String> = row.get(18).ok().flatten();
    let format = Path::new(&file_name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_uppercase());
    let mut view = json!({
        "uid": if track_id.is_empty() { Value::Null } else { json!(track_id) },
        "song_key": song_key,
        "source_preferred": source_preferred,
        "format": format,
        "track_id": track_id,
        "file_name": file_name,
        "title": title.clone().filter(|value| !value.trim().is_empty()).unwrap_or_else(|| file_name.clone()),
        "artist": artist,
        "disc_no": disc_no,
        "track_no": track_no,
        "duration_secs": duration_secs.unwrap_or(0.0),
        "remote_channel_id": remote_channel_id,
        "remote_message_id": remote_message_id,
        "file_size": file_size,
        "bitrate_kbps": bitrate_kbps,
        "sample_rate": sample_rate,
        "bit_depth": bit_depth,
        "channels": channels,
        "track_index": 0,
        "album_id": album_id,
        "album_title": album.title,
        "content_kind": album.content_kind,
        "album_artist": album.album_artist,
        "year": album.year,
        "genre": album.genre,
        "ambient_color": album.ambient_color,
        "local_path": local_path,
        "cover_path": album.cover_path,
    });
    // 列表 DTO 默认不带歌词：旧实现每次刷新序列化 ~0.5MB 歌词、Swift 解码后全部丢弃；
    // 歌词由 `v5_audio_lyrics` 按需读取（Swift 侧也有缓存）。
    if include_lyrics {
        if let Some(map) = view.as_object_mut() {
            map.insert("lyrics".to_string(), json!(lyrics));
        }
    }
    Ok(view)
}

fn load_album_rows(conn: &Connection) -> Result<Vec<AlbumRow>, String> {
    let mut statement = conn
        .prepare(
            "SELECT id, content_kind, title, album_artist, year, genre, ambient_color,
                    cover_path, album_uid
               FROM audio_works WHERE deleted_at IS NULL
              ORDER BY IFNULL(album_artist, ''), title, id",
        )
        .map_err(|error| format!("准备音频专辑查询失败：{error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok(AlbumRow {
                id: row.get(0)?,
                content_kind: row.get(1)?,
                title: row.get(2)?,
                album_artist: row.get(3)?,
                year: row.get(4)?,
                genre: row.get(5)?,
                ambient_color: row.get(6)?,
                cover_path: row.get(7)?,
                album_uid: row.get(8)?,
            })
        })
        .map_err(|error| format!("查询音频专辑失败：{error}"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|error| format!("读取音频专辑失败：{error}"))?);
    }
    Ok(out)
}

fn tracks_for_album(
    conn: &Connection,
    album: &AlbumRow,
    album_id: &str,
    include_lyrics: bool,
) -> Result<Vec<Value>, String> {
    let lyrics_column = if include_lyrics {
        "lyrics"
    } else {
        "NULL AS lyrics"
    };
    let sql = format!(
        "SELECT uid, id, file_name, title, artist, disc_no, track_no,
                duration_secs, sample_rate, bit_depth, channels, bitrate_kbps,
                file_size, remote_channel_id, remote_message_id, {lyrics_column}, song_key,
                source_preferred, local_path
           FROM audio_assets
          WHERE audio_work_id = ?1 AND deleted_at IS NULL
          ORDER BY IFNULL(disc_no, 9999), IFNULL(track_no, 9999), file_name"
    );
    let mut statement = conn
        .prepare(&sql)
        .map_err(|error| format!("准备曲目查询失败：{error}"))?;
    let mut rows = statement
        .query([album.id])
        .map_err(|error| format!("查询曲目失败：{error}"))?;
    let mut tracks = Vec::new();
    while let Some(row) = rows.next().map_err(|error| format!("读取曲目失败：{error}"))? {
        tracks.push(audio_track_view(album, album_id, &row, include_lyrics)?);
    }
    Ok(tracks)
}

pub(crate) fn audio_library(data_dir: &Path) -> Result<Value, String> {
    let conn = open_db(data_dir)?;
    let revision = audio_revision_token(&conn);
    let cache_key = format!("{}|audio_library", data_dir.display());
    cached_json(cache_key, &revision, || {
        let rows = load_album_rows(&conn)?;
        let stats = load_album_stats(&conn)?;
        let mut albums = Vec::with_capacity(rows.len());
        for album in &rows {
            let (track_count, total_duration) =
                stats.get(&album.id).copied().unwrap_or((0, 0.0));
            albums.push(audio_album_summary(album, track_count, total_duration));
        }
        Ok(json!({ "found": true, "albums": albums }))
    })
}

pub(crate) fn audio_album(data_dir: &Path, album_id: &str) -> Result<Value, String> {
    let conn = open_db(data_dir)?;
    let revision = audio_revision_token(&conn);
    let cache_key = format!("{}|audio_album|{}", data_dir.display(), album_id);
    cached_json(cache_key, &revision, || {
        let rows = load_album_rows(&conn)?;
        let Some(album) = rows
            .iter()
            .find(|album| audio_album_id(album) == album_id || album.id.to_string() == album_id)
        else {
            return Err(format!("找不到专辑：{album_id}"));
        };
        let id = audio_album_id(album);
        let stats = load_album_stats(&conn)?;
        let (track_count, total_duration) =
            stats.get(&album.id).copied().unwrap_or((0, 0.0));
        let summary = audio_album_summary(album, track_count, total_duration);
        // 专辑详情 DTO 的曲目同样没有 lyrics 字段，列表不携带歌词；歌词单独按需取。
        let tracks = tracks_for_album(&conn, album, &id, false)?;
        let mut detail = summary;
        if let Some(map) = detail.as_object_mut() {
            map.insert("tracks".to_string(), json!(tracks));
        }
        Ok(detail)
    })
}

pub(crate) fn audio_tracks(data_dir: &Path, include_lyrics: bool) -> Result<Value, String> {
    let conn = open_db(data_dir)?;
    let revision = audio_revision_token(&conn);
    let cache_key = format!(
        "{}|audio_tracks|{}",
        data_dir.display(),
        if include_lyrics { "lyrics" } else { "list" }
    );
    cached_json(cache_key, &revision, || {
        let rows = load_album_rows(&conn)?;
        let mut tracks = Vec::new();
        for album in &rows {
            let id = audio_album_id(album);
            tracks.extend(tracks_for_album(&conn, album, &id, include_lyrics)?);
        }
        Ok(json!(tracks))
    })
}

pub(crate) fn audio_lyrics(
    data_dir: &Path,
    track_id: Option<&str>,
    album_id: Option<&str>,
    track_index: Option<usize>,
) -> Result<Value, String> {
    let conn = open_db(data_dir)?;
    let revision = audio_revision_token(&conn);
    let cache_key = format!(
        "{}|audio_lyrics|{}|{}|{}",
        data_dir.display(),
        track_id.unwrap_or(""),
        album_id.unwrap_or(""),
        track_index.map(|value| value.to_string()).unwrap_or_default()
    );
    cached_json(cache_key, &revision, || {
        let lyrics: Option<String> = if let Some(track_id) = track_id.filter(|value| !value.is_empty()) {
            conn.query_row(
                "SELECT lyrics FROM audio_assets
                  WHERE deleted_at IS NULL
                    AND (uid = ?1 OR CAST(id AS TEXT) = ?1 OR ('track-' || id) = ?1)
                  LIMIT 1",
                [track_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| format!("查询曲目歌词失败：{error}"))?
            .flatten()
        } else if let Some(album_id) = album_id {
            let rows = load_album_rows(&conn)?;
            let album = rows
                .iter()
                .find(|album| audio_album_id(album) == album_id || album.id.to_string() == album_id)
                .ok_or_else(|| format!("找不到专辑：{album_id}"))?;
            let index = track_index.unwrap_or(0);
            let mut statement = conn
                .prepare(
                    "SELECT lyrics FROM audio_assets
                      WHERE audio_work_id = ?1 AND deleted_at IS NULL
                      ORDER BY IFNULL(disc_no, 9999), IFNULL(track_no, 9999), file_name
                      LIMIT 1 OFFSET ?2",
                )
                .map_err(|error| format!("准备歌词查询失败：{error}"))?;
            statement
                .query_row(rusqlite::params![album.id, index as i64], |row| row.get(0))
                .optional()
                .map_err(|error| format!("查询曲目歌词失败：{error}"))?
                .flatten()
        } else {
            None
        };
        Ok(json!({
            "lyrics": lyrics.and_then(|text| (!text.trim().is_empty()).then_some(text)),
        }))
    })
}

// ---------------------------------------------------------------------------
// 视频
// ---------------------------------------------------------------------------

pub(crate) fn video_list(data_dir: &Path) -> Result<Value, String> {
    let conn = open_db(data_dir)?;
    let revision = video_revision_token(&conn);
    let cache_key = format!("{}|video_list", data_dir.display());
    cached_json(cache_key, &revision, || video_list_build(&conn))
}

fn video_list_build(conn: &Connection) -> Result<Value, String> {
    // v5.2 共享视频活动（每视频一条）：观看数、最近播放、共享续播、置顶/隐藏。
    #[derive(Clone, Copy)]
    struct VideoActivityView {
        views_total: i64,
        last_played_at: i64,
        position_ms: i64,
        pinned: bool,
        hidden: bool,
    }
    let mut activity_by_doc: HashMap<i64, VideoActivityView> = HashMap::new();
    if let Ok(mut statement) = conn.prepare(
        "SELECT key, views_total, last_played_at, position_ms, pinned, hidden
           FROM sync_v5_video_activity",
    ) {
        if let Ok(rows) = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)? != 0,
                row.get::<_, i64>(5)? != 0,
            ))
        }) {
            for row in rows.flatten() {
                let (key, views_total, last_played_at, position_ms, pinned, hidden) = row;
                if let Some(doc_id) = key
                    .strip_prefix("doc#")
                    .and_then(|value| value.parse::<i64>().ok())
                {
                    activity_by_doc.insert(
                        doc_id,
                        VideoActivityView {
                            views_total,
                            last_played_at,
                            position_ms,
                            pinned,
                            hidden,
                        },
                    );
                }
            }
        }
    }
    // 续播位置：优先 v5.1 `video_progress` 域的本地表（已按 LWW 合并），
    // 该域未启用/尚未合并时回退本机 `sync_video_play` 寄存器行。
    let mut progress_ms: HashMap<i64, i64> = HashMap::new();
    {
        let mut winners: HashMap<i64, (i64, i64)> = HashMap::new();
        if let Ok(mut statement) = conn.prepare(
            "SELECT doc_id, position_ms, updated_at FROM sync_v5_video_progress",
        ) {
            if let Ok(rows) = statement.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            }) {
                for row in rows.flatten() {
                    let (doc_id, position, updated_at) = row;
                    let replace = winners
                        .get(&doc_id)
                        .map(|(old_pos, old_at)| {
                            updated_at > *old_at || (updated_at == *old_at && position > *old_pos)
                        })
                        .unwrap_or(true);
                    if replace {
                        winners.insert(doc_id, (position, updated_at));
                    }
                }
            }
        }
        for (doc_id, (position, _)) in winners {
            progress_ms.insert(doc_id, position);
        }
    }
    let local_dev: String = conn
        .query_row(
            "SELECT value FROM settings WHERE key = 'device.id'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "local".to_string());
    if let Ok(mut statement) =
        conn.prepare("SELECT key, pos_ms FROM sync_video_play WHERE dev = ?1")
    {
        if let Ok(rows) = statement.query_map([&local_dev], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        }) {
            for (key, position) in rows.flatten() {
                let doc_id = key
                    .strip_prefix("doc#")
                    .and_then(|value| value.parse::<i64>().ok());
                if let Some(doc_id) = doc_id {
                    progress_ms.entry(doc_id).or_insert(position.max(0));
                }
            }
        }
    }
    let mut items = Vec::new();
    let mut statement = conn
        .prepare(
            "SELECT s.key, s.title, s.duration_ms, s.width, s.height, s.cover_msg,
                    s.sha, l.size_bytes, l.cover_path, l.status, s.doc_id,
                    COALESCE(l.created_at, 0), l.codec,
                    COALESCE(s.views_base, 0)
                      + COALESCE((SELECT SUM(w.n) FROM sync_video_views w WHERE w.key = s.key), 0),
                    COALESCE(l.last_played_at, 0),
                    COALESCE(l.pinned, 0),
                    COALESCE(l.hidden, 0)
               FROM sync_video s
               LEFT JOIN sync_video_local l ON l.key = s.key
              WHERE s.deleted = 0
              ORDER BY s.updated_at DESC, s.key",
        )
        .map_err(|error| format!("准备视频查询失败：{error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<i64>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<i64>>(10)?,
                row.get::<_, i64>(11)?,
                row.get::<_, Option<String>>(12)?,
                row.get::<_, i64>(13)?,
                row.get::<_, i64>(14)?,
                row.get::<_, i64>(15)?,
                row.get::<_, i64>(16)?,
            ))
        })
        .map_err(|error| format!("查询视频失败：{error}"))?;
    for row in rows {
        let (key, title, duration_ms, width, height, cover_msg, _sha, size_bytes, cover_path, status, doc_column,
             created_at, codec, legacy_views_total, legacy_last_played_at, legacy_pinned, legacy_hidden) =
            row.map_err(|error| format!("读取视频行失败：{error}"))?;
        if status.as_deref() == Some("deleted") {
            continue;
        }
        let mut parts = Vec::new();
        {
            let mut part_statement = conn
                .prepare(
                    "SELECT part_no, channel_id, message_id, byte_len FROM sync_video_part
                      WHERE key = ?1 ORDER BY part_no, message_id",
                )
                .map_err(|error| format!("准备视频分片查询失败：{error}"))?;
            let part_rows = part_statement
                .query_map([&key], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                })
                .map_err(|error| format!("查询视频分片失败：{error}"))?;
            for part_row in part_rows {
                let (part_no, channel_id, message_id, byte_len) =
                    part_row.map_err(|error| format!("读取视频分片失败：{error}"))?;
                if message_id <= 0 || byte_len <= 0 {
                    continue;
                }
                parts.push(json!({
                    "part_no": part_no,
                    // v5.1 视频资源可来自任意频道（例如曾从 intake 上传的视频），
                    // 播放必须按分片自己的 channel_id 取消息；0 表示旧数据回退视频频道。
                    "channel_id": channel_id,
                    "message_id": message_id,
                    "size": byte_len,
                }));
            }
        }
        if parts.is_empty() {
            continue;
        }
        let highest_part = parts
            .iter()
            .filter_map(|part| part.get("part_no").and_then(Value::as_i64))
            .max()
            .unwrap_or(-1);
        let total_parts = highest_part + 1;
        let complete = (0..total_parts).all(|part_no| {
            parts
                .iter()
                .any(|part| part.get("part_no").and_then(Value::as_i64) == Some(part_no))
        });
        let newest_message_id = parts
            .iter()
            .filter_map(|part| part.get("message_id").and_then(Value::as_i64))
            .max()
            .unwrap_or(0);
        let size = parts
            .iter()
            .filter_map(|part| part.get("size").and_then(Value::as_i64))
            .sum::<i64>()
            .max(size_bytes.unwrap_or(0));
        let display_key = key
            .strip_prefix("doc#")
            .map(|doc_id| format!("doc:{doc_id}"))
            .unwrap_or_else(|| key.clone());
        let duration_secs = duration_ms
            .filter(|value| *value > 0)
            .map(|value| value as f64 / 1000.0);
        let doc_id = key
            .strip_prefix("doc#")
            .and_then(|value| value.parse::<i64>().ok())
            .or(doc_column);
        let activity = doc_id.and_then(|id| activity_by_doc.get(&id).copied());
        let resume_position_ms = if let Some(activity) = activity {
            Some(activity.position_ms).filter(|value| *value > 0)
        } else {
            doc_id
                .and_then(|id| progress_ms.get(&id).copied())
                .filter(|value| *value > 0)
        };
        let views_total = activity
            .map(|activity| activity.views_total)
            .unwrap_or(legacy_views_total);
        let last_played_at = activity
            .map(|activity| activity.last_played_at)
            .unwrap_or(legacy_last_played_at);
        let pinned = activity.map(|activity| activity.pinned).unwrap_or(legacy_pinned != 0);
        let hidden = activity.map(|activity| activity.hidden).unwrap_or(legacy_hidden != 0);
        let author = codec
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| Value::String(value.to_string()))
            .unwrap_or(Value::Null);
        items.push(json!({
            "key": display_key,
            "title": title.filter(|value| !value.trim().is_empty()).unwrap_or_else(|| "视频".to_string()),
            "size": size,
            "parts": parts,
            "duration_secs": duration_secs,
            "width": width.filter(|value| *value > 0),
            "height": height.filter(|value| *value > 0),
            "complete": complete,
            "total_parts": total_parts.max(1),
            "newest_message_id": newest_message_id,
            "cover_message_id": cover_msg.filter(|value| *value > 0),
            "cover_path": cover_path,
            "resume_position_secs": resume_position_ms.map(|ms| ms as f64 / 1000.0),
            "author": author,
            "tags": Value::Null,
            "created_at": created_at,
            "views_total": views_total,
            "last_played_at": last_played_at,
            "pinned": pinned,
            "hidden": hidden,
        }));
    }
    Ok(json!(items))
}

// ---------------------------------------------------------------------------
// AI（SQLite 真源）
// ---------------------------------------------------------------------------

pub(crate) fn ai_list(data_dir: &Path) -> Result<Value, String> {
    let conn = open_ai_db(data_dir)?;
    let mut projects = Vec::new();
    let mut statement = conn
        .prepare(
            "SELECT p.id, p.title, p.theme, p.updated_at, p.rev,
                    (SELECT COUNT(*) FROM ai_chapters c WHERE c.project_id = p.id)
               FROM ai_projects p ORDER BY p.updated_at DESC, p.id",
        )
        .map_err(|error| format!("准备 AI 项目查询失败：{error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })
        .map_err(|error| format!("查询 AI 项目失败：{error}"))?;
    for row in rows {
        let (id, title, theme, updated_at, rev, chapter_count) =
            row.map_err(|error| format!("读取 AI 项目失败：{error}"))?;
        projects.push(json!({
            "id": id,
            "title": title,
            "theme": theme,
            "updated_at": updated_at,
            "rev": rev,
            "chapter_count": chapter_count,
        }));
    }
    Ok(json!({ "projects": projects }))
}

pub(crate) fn ai_fetch(data_dir: &Path, project_id: &str) -> Result<Value, String> {
    let conn = open_ai_db(data_dir)?;
    let row = conn
        .query_row(
            "SELECT id, title, theme, created_at, updated_at, rev
               FROM ai_projects WHERE id = ?1",
            [project_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            },
        )
        .optional()
        .map_err(|error| format!("查询 AI 项目失败：{error}"))?
        .ok_or_else(|| format!("找不到 AI 项目：{project_id}"))?;
    let (id, title, theme, created_at, updated_at, rev) = row;
    let mut chapters = Vec::new();
    let mut statement = conn
        .prepare(
            "SELECT id, no, title, content, summary, source, created_at, updated_at
               FROM ai_chapters WHERE project_id = ?1 ORDER BY no, id",
        )
        .map_err(|error| format!("准备 AI 章节查询失败：{error}"))?;
    let rows = statement
        .query_map([project_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
            ))
        })
        .map_err(|error| format!("查询 AI 章节失败：{error}"))?;
    for row in rows {
        let (chapter_id, no, chapter_title, content, summary, source, chapter_created, chapter_updated) =
            row.map_err(|error| format!("读取 AI 章节失败：{error}"))?;
        chapters.push(json!({
            "id": chapter_id,
            "no": no,
            "title": chapter_title,
            "content": content,
            "summary": summary,
            "source": source,
            "created_at": chapter_created,
            "updated_at": chapter_updated,
        }));
    }
    Ok(json!({
        "id": id,
        "title": title,
        "theme": theme,
        "created_at": created_at,
        "updated_at": updated_at,
        "rev": rev,
        "chapters": chapters,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wenman-v5-read-{name}-{}-{}",
            std::process::id(),
            store::now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seed_db(dir: &Path) {
        let conn = open_db(dir).unwrap();
        crate::ai::ensure_ai_schema(&conn).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS sync_v5_video_progress (
                doc_id INTEGER NOT NULL,
                device_id TEXT NOT NULL,
                position_ms INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY (doc_id, device_id)
            );
            CREATE TABLE IF NOT EXISTS sync_v5_video_progress_sync (
                doc_id INTEGER PRIMARY KEY,
                register_position INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            INSERT INTO works (id, work_type, title, author, status, created_at, updated_at, metadata_json)
            VALUES (1, 'manga', '远程作品', '作者甲', 'active', 1, 1,
                    '{"description":"简介","genres":["fantasy"],"year":2024,"nsfw":true}');
            INSERT INTO volumes (work_id, volume_no, title, page_count, created_at, updated_at)
            VALUES (1, 1, '第1卷', 10, 1, 1);
            INSERT INTO assets (work_id, unit_type, unit_key, volume_no, chapter_no,
                                chapter_title, asset_path, asset_format, page_count, status,
                                created_at, updated_at)
            VALUES (1, 'chapter', 'u-ch-1', 1, 1, '第一话', 'remote://-100123/42', 'cbz', 10,
                    'remote', 1, 1);
            INSERT INTO works (id, work_type, title, status, created_at, updated_at)
            VALUES (2, 'manga', '本地作品', 'active', 1, 1);
            INSERT INTO assets (work_id, unit_type, unit_key, volume_no, chapter_no,
                                asset_path, asset_format, page_count, status, created_at, updated_at)
            VALUES (2, 'chapter', 'u-ch-local', 1, 1, 'remote://v5/u-ch-local', 'cbz', 3,
                    'local', 1, 1);
            INSERT INTO audio_works (id, content_kind, title, album_artist, year, genre,
                                     ambient_color, created_at, updated_at, album_uid, sync_origin)
            VALUES (1, 'music', '专辑甲', '歌手甲', 2024, 'Pop', '#112233', 1, 1,
                    'album-uid-1', 'remote');
            INSERT INTO audio_assets (id, audio_work_id, unit_type, title, artist, disc_no,
                                      track_no, duration_secs, local_path, file_name, file_size,
                                      remote_channel_id, remote_message_id, status, created_at,
                                      updated_at, uid, song_key, source_preferred, lyrics, sync_origin)
            VALUES (1, 1, 'track', '歌曲甲', '歌手甲', 1, 1, 180.5, '', 'song.flac', 12345678,
                    -100999, 55, 'remote', 1, 1, 'uid-1', 'song-key-1', 1, '歌词', 'remote');
            INSERT INTO sync_video (key, doc_id, title, duration_ms, width, height, cover_msg,
                                    deleted, updated_at)
            VALUES ('doc#777', 777, '视频甲', 65000, 1920, 1080, 99, 0, 5);
            INSERT INTO sync_video_local (key, title, size_bytes, status, created_at, updated_at)
            VALUES ('doc#777', '视频甲', 0, 'ok', 5, 5);
            INSERT INTO sync_video_part (key, part_no, channel_id, message_id, byte_start, byte_len)
            VALUES ('doc#777', 0, -100777, 501, 0, 1000),
                   ('doc#777', 1, -100777, 502, 1000, 2000);
            INSERT INTO sync_v5_video_progress (doc_id, device_id, position_ms, updated_at)
            VALUES (777, 'dev-a', 42000, 10);
            INSERT INTO ai_projects (id, title, theme, created_at, updated_at, rev)
            VALUES ('p-1', 'AI 项目甲', 'theme', 1, 2, 1);
            INSERT INTO ai_chapters (id, project_id, no, title, content, updated_at)
            VALUES ('c-1', 'p-1', 1, '第一章', '正文', 2);
            "#,
        )
        .unwrap();
    }

    #[test]
    fn reads_library_audio_video_and_ai_from_local_db() {
        let dir = temp_dir("all");
        seed_db(&dir);

        let works = library_works(&dir).unwrap();
        let list = works["works"].as_array().unwrap();
        assert_eq!(list.len(), 1, "local-only works must be hidden");
        assert_eq!(list[0]["work_id"], "1");
        assert_eq!(list[0]["nsfw"], true);
        assert_eq!(list[0]["chapter_count"], 1);
        assert_eq!(list[0]["volume_count"], 1);

        let detail = library_work_detail(&dir, "1").unwrap();
        assert_eq!(detail["description"], "简介");
        assert_eq!(detail["chapters"][0]["channel_id"], -100123);
        assert_eq!(detail["chapters"][0]["message_id"], 42);
        assert_eq!(detail["volumes"][0]["volume_no"], 1);

        let albums = audio_library(&dir).unwrap();
        assert_eq!(albums["albums"][0]["album_id"], "album-uid-1");
        assert_eq!(albums["albums"][0]["track_count"], 1);
        let album = audio_album(&dir, "album-uid-1").unwrap();
        assert_eq!(album["tracks"][0]["track_id"], "uid-1");
        assert_eq!(album["tracks"][0]["remote_message_id"], 55);
        assert_eq!(album["tracks"][0]["format"], "FLAC");
        let tracks = audio_tracks(&dir, false).unwrap();
        assert_eq!(tracks.as_array().unwrap().len(), 1);
        assert!(
            tracks[0].get("lyrics").is_none(),
            "默认列表不携带被 Swift 丢弃的歌词字段"
        );
        let tracks_with_lyrics = audio_tracks(&dir, true).unwrap();
        assert_eq!(tracks_with_lyrics[0]["lyrics"], "歌词");
        assert_eq!(
            audio_lyrics(&dir, Some("uid-1"), None, None).unwrap()["lyrics"],
            "歌词"
        );

        // revision：四个域都能取到；数据变更后 audio revision 必须变化，
        // 而读 action 的缓存结果随 revision 一起更新。
        let before = revisions(&dir).unwrap();
        for domain in ["audio", "library", "video", "ai"] {
            assert!(
                before[domain].as_str().map(|value| !value.is_empty()).unwrap_or(false),
                "revision 缺少 {domain} 域"
            );
        }
        let cached_album = audio_album(&dir, "album-uid-1").unwrap();
        assert_eq!(cached_album["track_count"], 1);
        let conn = open_db(&dir).unwrap();
        conn.execute(
            "UPDATE audio_assets SET duration_secs = 200.0, updated_at = updated_at + 1 WHERE id = 1",
            [],
        )
        .unwrap();
        drop(conn);
        let after = revisions(&dir).unwrap();
        assert_ne!(before["audio"], after["audio"], "audio 数据变更后 revision 必须变化");
        assert_eq!(before["library"], after["library"]);
        let refreshed = audio_album(&dir, "album-uid-1").unwrap();
        assert_eq!(refreshed["total_duration_secs"], 200.0);

        let videos = video_list(&dir).unwrap();
        let items = videos.as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["key"], "doc:777");
        assert_eq!(items[0]["size"], 3000);
        assert_eq!(items[0]["parts"].as_array().unwrap().len(), 2);
        assert_eq!(items[0]["complete"], true);
        assert_eq!(items[0]["cover_message_id"], 99);
        assert_eq!(items[0]["resume_position_secs"], 42.0);

        // 播放器写本机进度 → sync_video_play 本机寄存器（下一次桥接提交 progress.put）。
        let saved = crate::sync_v5_video_local::set_progress(&dir, "doc:777", 5_000).unwrap();
        assert_eq!(saved["saved"], true);
        let conn = open_db(&dir).unwrap();
        let local_dev: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'device.id'",
                [],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten()
            .unwrap_or_else(|| "local".to_string());
        let pos: Option<i64> = conn
            .query_row(
                "SELECT pos_ms FROM sync_video_play WHERE key = 'doc#777' AND dev = ?1",
                [local_dev],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(pos, Some(5000));

        let ai = ai_list(&dir).unwrap();
        assert_eq!(ai["projects"][0]["id"], "p-1");
        let project = ai_fetch(&dir, "p-1").unwrap();
        assert_eq!(project["chapters"][0]["content"], "正文");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
