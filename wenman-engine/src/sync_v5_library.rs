//! 真实书库 <-> v5 library 域的对账桥。
//!
//! 主线书库保存在 `works` / `volumes` / `assets`，Android 端历史上没有本地书库行，
//! 只消费远端索引。本桥把真实作品、卷和封面写进主线库，并使用稳定的
//! `w-<uuid>` / `u-<uuid>` 映射键，让 Android 也能落成本地真实书库。
//!
//! 安全约束（2026-12-25 审计修复）：
//! - 读主库失败（打不开库/表缺失/查询出错）→ 跳过本轮，不提交删除、不推进基线；
//! - 活跃卷/资产的父 work 不在活跃作品集合里时视为“父依赖未解析”，跳过该条而不推导删除；
//! - 远端 work 没有封面（或封面非法）时保留本地 `cover_path`，并把本地封面合并回推给引擎；
//! - v5.1（library schema 2）：works fields 不再放全尺寸 `cover_thumb`（显式置 null 清掉旧值），
//!   封面改为 `resources` 里 `role:"cover"` 的 ResourceRef；本地封面只在内容变化时上传
//!   （按 (size, mtime, content_hash) 缓存 + `sync_v5_library_cover_resource` 复用引用）；
//!   远端应用按资源引用下载并校验 sha256/size 后写本地 covers，下载失败保留旧封面、不删 work；
//!   旧 v5 的 `cover_thumb` data URL 仍可读并会迁移成 cover 资源；
//! - 卷按 (work_id, volume_no) 做自然键 upsert/采纳，避免映射分叉时 UNIQUE 冲突；
//! - 父 work 映射不存在时不计入 remote_upserts、不推进基线（等父实体到达后再应用）。

use base64::Engine as _;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;
use wenman_core::store;
use wenman_sync_v5::model::{new_id, ResourceRef, TaskDraft};
use wenman_sync_v5::{SyncEngine, Transport};

/// 书库主库必须存在的表。
const LIBRARY_MAIN_TABLES: [&str; 3] = ["works", "volumes", "assets"];

/// 参与 work hash 的稳定字段（封面由 cover 指纹单独参与；cover_thumb/cover_sha256 不参与）。
const WORK_HASH_FIELDS: [&str; 8] = [
    "work_type",
    "title",
    "author",
    "status",
    "metadata_json",
    "metadata_source",
    "mangadex_id",
    "ambient_color",
];

/// 主库本地封面的内容元信息（只缓存 hash/size/mime，不生成全尺寸 data URL）。
#[derive(Clone, Debug)]
struct LocalCover {
    content_hash: String,
    size: i64,
    mime: String,
    path: String,
}

/// 引擎 work 实体上的封面来源（v5.1 cover 资源 / 旧 cover_thumb / 显式清空）。
#[derive(Clone, Debug, Default)]
enum EngineCover {
    #[default]
    None,
    /// v5.1 显式清空（fields.cover_sha256 = null）；即使 engine 里还残留旧 resource 也不当作有封面。
    Cleared,
    /// v5.1 cover 资源引用（可能带 fields.cover_sha256 期望值）。
    Resource {
        resource: ResourceRef,
        expected_sha256: Option<String>,
    },
    /// 旧 v5 的 fields.cover_thumb data URL（迁移兼容读）。
    LegacyDataUrl(String),
    /// fields 声明了 cover_sha256，但没有可下载的 resource / 旧 data URL（异常/半写状态）。
    Declared { sha256: String, size: i64 },
}

/// 封面内容指纹：只由内容（sha256 + size）决定，忽略 channel/message_id/mime，
/// 这样两台设备各自上传同一张封面也能收敛到同一个 hash 基线。
#[derive(Clone, Debug, PartialEq, Eq)]
enum CoverFp {
    None,
    Content { sha256: String, size: i64 },
    /// 无法解码的旧封面/缺 sha 的资源：保留一个非空指纹，避免被误当成“无封面”。
    LegacyUnknown { hash: String, size: i64 },
}

#[derive(Clone, Debug)]
struct LibraryEntity {
    key: String,
    kind: String,
    fields: Value,
    resources: Vec<ResourceRef>,
    /// 仅主库实体：本地封面元信息。
    local_cover: Option<LocalCover>,
    /// 仅引擎实体：远端封面来源。
    engine_cover: EngineCover,
}

#[derive(Default)]
struct LibraryState {
    entities: HashMap<String, LibraryEntity>,
    tombstones: HashSet<String>,
    /// 主库里明确已删除/物理缺失、且存在映射的 key。
    deleted_keys: HashSet<String>,
    /// 活跃卷/资产，但父 work 不在活跃作品里；这些 key 本轮跳过，不推导删除。
    unresolved_parent: HashSet<String>,
}

#[derive(Default, Debug, serde::Serialize)]
pub struct LibraryBridgeReport {
    pub local_upserts: usize,
    pub local_deletes: usize,
    pub remote_upserts: usize,
    pub remote_deletes: usize,
    pub conflicts: usize,
    pub baseline_rows: usize,
    pub skipped: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn skipped_report(message: String) -> LibraryBridgeReport {
    eprintln!("wenman: v5 书库桥跳过本轮：{message}");
    LibraryBridgeReport {
        skipped: true,
        error: Some(message),
        ..Default::default()
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    format!("{:x}", hasher.finalize())
}

fn is_test_key(key: &str) -> bool {
    key.starts_with("v5-test") || key.starts_with("v5all-")
}

fn norm_int(value: Option<&Value>) -> Value {
    let Some(value) = value else {
        return Value::Null;
    };
    if let Some(number) = value.as_i64() {
        return Value::from(number);
    }
    if let Some(number) = value.as_f64() {
        if number.is_finite() && number.fract() == 0.0 {
            return Value::from(number as i64);
        }
    }
    Value::Null
}

fn norm_f64(value: Option<&Value>) -> Value {
    match value.and_then(Value::as_f64) {
        Some(number) if number.is_finite() => Value::from(number),
        _ => Value::Null,
    }
}

fn norm_str(value: Option<&Value>) -> Value {
    match value.and_then(Value::as_str) {
        Some(text) => Value::String(text.to_string()),
        None => Value::Null,
    }
}

fn norm_int_or(value: Option<&Value>, default: i64) -> Value {
    match norm_int(value) {
        Value::Null => Value::from(default),
        other => other,
    }
}

fn norm_str_or(value: Option<&Value>, default: &str) -> Value {
    match norm_str(value) {
        Value::Null => Value::String(default.to_string()),
        other => other,
    }
}

fn canonical_work_fields(fields: &Value) -> Value {
    let mut map = Map::new();
    map.insert("kind".to_string(), Value::String("work".to_string()));
    for name in WORK_HASH_FIELDS {
        let value = match name {
            // 主库 works.status 是 NOT NULL DEFAULT 'active'；远端缺省时按落库默认值参与 hash。
            "status" => norm_str_or(fields.get(name), "active"),
            _ => norm_str(fields.get(name)),
        };
        map.insert(name.to_string(), value);
    }
    // 封面不进 canonical fields：由 CoverFp 参与 hash，兼容旧 cover_thumb 与新 cover 资源。
    Value::Object(map)
}

fn canonical_unit_fields(fields: &Value) -> Value {
    let is_asset = fields.get("unit_type").and_then(Value::as_str) == Some("asset");
    let mut map = Map::new();
    map.insert("kind".to_string(), Value::String("unit".to_string()));
    map.insert("work".to_string(), norm_str(fields.get("work")));
    map.insert("volume_no".to_string(), norm_int(fields.get("volume_no")));
    map.insert("title".to_string(), norm_str(fields.get("title")));
    if !is_asset {
        // 卷表这些列都是 NOT NULL + 默认值；远端缺省时按落库后的默认值参与 hash。
        map.insert(
            "page_count".to_string(),
            norm_int_or(fields.get("page_count"), 0),
        );
        map.insert(
            "metadata_json".to_string(),
            norm_str(fields.get("metadata_json")),
        );
        map.insert(
            "completeness".to_string(),
            norm_str_or(fields.get("completeness"), "unknown"),
        );
        map.insert(
            "chapter_count".to_string(),
            norm_int_or(fields.get("chapter_count"), 0),
        );
        map.insert(
            "expected_chapter_count".to_string(),
            norm_int_or(fields.get("expected_chapter_count"), 0),
        );
    } else {
        map.insert("unit_type".to_string(), Value::String("asset".to_string()));
        map.insert(
            "asset_type".to_string(),
            norm_str_or(fields.get("asset_type"), "chapter"),
        );
        map.insert("chapter_no".to_string(), norm_f64(fields.get("chapter_no")));
        map.insert(
            "asset_format".to_string(),
            norm_str_or(fields.get("asset_format"), "cbz"),
        );
        map.insert(
            "page_count".to_string(),
            norm_int_or(fields.get("page_count"), 0),
        );
        map.insert(
            "content_hash".to_string(),
            norm_str(fields.get("content_hash")),
        );
        map.insert(
            "status".to_string(),
            norm_str_or(fields.get("status"), "remote"),
        );
        map.insert("channel_id".to_string(), norm_int(fields.get("channel_id")));
        map.insert("message_id".to_string(), norm_int(fields.get("message_id")));
        map.insert(
            "file_size".to_string(),
            norm_int_or(fields.get("file_size"), 0),
        );
    }
    Value::Object(map)
}

fn entity_hash(entity: &LibraryEntity) -> String {
    let fields = if entity.kind == "work" {
        canonical_work_fields(&entity.fields)
    } else {
        canonical_unit_fields(&entity.fields)
    };
    let value = json!({
        "kind": entity.kind,
        "fields": fields,
        "cover": cover_fp_of(entity),
    });
    sha256_hex(serde_json::to_string(&value).unwrap_or_default().as_bytes())
}

fn work_cover_fp(entity: &LibraryEntity) -> CoverFp {
    if entity.kind != "work" {
        return CoverFp::None;
    }
    if let Some(cover) = &entity.local_cover {
        return CoverFp::Content {
            sha256: cover.content_hash.clone(),
            size: cover.size,
        };
    }
    match &entity.engine_cover {
        EngineCover::None | EngineCover::Cleared => CoverFp::None,
        EngineCover::Resource {
            resource,
            expected_sha256,
        } => {
            if let Some(sha256) = expected_sha256
                .clone()
                .or_else(|| resource.sha256.clone())
                .filter(|value| !value.is_empty())
            {
                CoverFp::Content {
                    sha256,
                    size: resource.size as i64,
                }
            } else {
                CoverFp::LegacyUnknown {
                    hash: sha256_hex(
                        format!(
                            "ref:{}:{}:{}:{}",
                            resource.channel,
                            resource.message_id,
                            resource.size,
                            resource.mime.as_deref().unwrap_or("")
                        )
                        .as_bytes(),
                    ),
                    size: resource.size as i64,
                }
            }
        }
        EngineCover::LegacyDataUrl(data_url) => match decode_cover(data_url) {
            Some((_, bytes)) => CoverFp::Content {
                sha256: sha256_hex(&bytes),
                size: bytes.len() as i64,
            },
            None => CoverFp::LegacyUnknown {
                hash: sha256_hex(data_url.as_bytes()),
                size: data_url.len() as i64,
            },
        },
        EngineCover::Declared { sha256, size } => CoverFp::Content {
            sha256: sha256.clone(),
            size: *size,
        },
    }
}

fn cover_fp_of(entity: &LibraryEntity) -> String {
    match work_cover_fp(entity) {
        CoverFp::None => "none".to_string(),
        CoverFp::Content { sha256, size } => format!("sha256:{sha256}:{size}"),
        CoverFp::LegacyUnknown { hash, size } => format!("legacy:{hash}:{size}"),
    }
}

fn ensure_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS sync_v5_library_bridge (
            entity_key TEXT PRIMARY KEY,
            main_hash TEXT NOT NULL,
            engine_hash TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS sync_v5_library_map (
            entity_key TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            main_id INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_sync_v5_library_map_kind_id
            ON sync_v5_library_map(kind, main_id);
        CREATE TABLE IF NOT EXISTS asset_remote_map (
            asset_path TEXT PRIMARY KEY,
            work_id INTEGER NOT NULL,
            channel_id INTEGER NOT NULL,
            message_id INTEGER NOT NULL,
            file_size INTEGER NOT NULL,
            created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS sync_v5_library_cover_cache (
            path TEXT PRIMARY KEY,
            size INTEGER NOT NULL,
            mtime_ns INTEGER NOT NULL,
            content_hash TEXT NOT NULL,
            data_url_hash TEXT NOT NULL,
            data_url TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS sync_v5_library_cover_resource (
            content_hash TEXT PRIMARY KEY,
            size INTEGER NOT NULL,
            mime TEXT NOT NULL,
            channel TEXT NOT NULL,
            message_id INTEGER NOT NULL,
            sha256 TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );",
    )
    .map_err(|error| format!("创建 v5 书库对账表失败：{error}"))
}

fn load_baseline(conn: &Connection) -> Result<HashMap<String, (String, String)>, String> {
    let mut out = HashMap::new();
    let mut statement = conn
        .prepare("SELECT entity_key, main_hash, engine_hash FROM sync_v5_library_bridge")
        .map_err(|error| format!("读取 v5 书库对账表失败：{error}"))?;
    let mut rows = statement
        .query([])
        .map_err(|error| format!("读取 v5 书库对账表失败：{error}"))?;
    while let Some(row) = rows
        .next()
        .map_err(|error| format!("读取 v5 书库对账行失败：{error}"))?
    {
        let key: String = row.get(0).map_err(|error| format!("读取书库对账行失败：{error}"))?;
        let main_hash: String =
            row.get(1).map_err(|error| format!("读取书库对账行失败：{error}"))?;
        let engine_hash: String =
            row.get(2).map_err(|error| format!("读取书库对账行失败：{error}"))?;
        if main_hash == engine_hash {
            out.insert(key, (main_hash, engine_hash));
        }
    }
    Ok(out)
}

fn store_baseline(
    conn: &Connection,
    values: &HashMap<String, (String, String)>,
) -> Result<(), String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("开启 v5 书库对账事务失败：{error}"))?;
    tx.execute("DELETE FROM sync_v5_library_bridge", [])
        .map_err(|error| format!("清空 v5 书库对账表失败：{error}"))?;
    let now = store::now_ms();
    for (key, (main_hash, engine_hash)) in values {
        if main_hash != engine_hash {
            continue;
        }
        tx.execute(
            "INSERT INTO sync_v5_library_bridge(entity_key, main_hash, engine_hash, updated_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![key, main_hash, engine_hash, now],
        )
        .map_err(|error| format!("写入 v5 书库对账行失败：{error}"))?;
    }
    tx.commit()
        .map_err(|error| format!("提交 v5 书库对账表失败：{error}"))
}

fn key_prefix(kind: &str) -> &'static str {
    if kind == "unit" || kind == "asset" {
        "u-"
    } else {
        "w-"
    }
}

fn mapping_for_main(conn: &Connection, kind: &str, main_id: i64) -> Result<String, String> {
    if let Some(key) = conn
        .query_row(
            "SELECT entity_key FROM sync_v5_library_map WHERE kind = ?1 AND main_id = ?2",
            params![kind, main_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| format!("读取 v5 书库映射失败：{error}"))?
    {
        return Ok(key);
    }
    let key = format!("{}{}", key_prefix(kind), new_id());
    let now = store::now_ms();
    conn.execute(
        "INSERT INTO sync_v5_library_map(entity_key, kind, main_id, updated_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![key, kind, main_id, now],
    )
    .map_err(|error| format!("写入 v5 书库映射失败：{error}"))?;
    Ok(key)
}

fn mapping_main_id(conn: &Connection, key: &str) -> Result<Option<(String, i64)>, String> {
    conn.query_row(
        "SELECT kind, main_id FROM sync_v5_library_map WHERE entity_key = ?1",
        params![key],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
    )
    .optional()
    .map_err(|error| format!("读取 v5 书库映射失败：{error}"))
}

fn put_mapping(conn: &Connection, key: &str, kind: &str, main_id: i64) -> Result<(), String> {
    conn.execute(
        "INSERT INTO sync_v5_library_map(entity_key, kind, main_id, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(entity_key) DO UPDATE SET
             kind = excluded.kind,
             main_id = excluded.main_id,
             updated_at = excluded.updated_at",
        params![key, kind, main_id, store::now_ms()],
    )
    .map_err(|error| format!("更新 v5 书库映射失败：{error}"))?;
    Ok(())
}

/// 把同一自然业务行的映射转到新的 entity key 上（旧 key 下一轮会按本地已删处理）。
fn adopt_mapping(conn: &Connection, key: &str, kind: &str, main_id: i64) -> Result<(), String> {
    conn.execute(
        "DELETE FROM sync_v5_library_map
         WHERE kind = ?1 AND main_id = ?2 AND entity_key <> ?3",
        params![kind, main_id, key],
    )
    .map_err(|error| format!("清理旧 v5 书库映射失败：{error}"))?;
    put_mapping(conn, key, kind, main_id)
}

fn row_exists(conn: &Connection, table: &str, id: i64) -> Result<bool, String> {
    let count: i64 = conn
        .query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE id = ?1"),
            params![id],
            |row| row.get(0),
        )
        .map_err(|error| format!("检查主库 {table} 行失败：{error}"))?;
    Ok(count > 0)
}

fn cover_mime_for_path(path: &str) -> &'static str {
    let ext = Path::new(path)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("jpg")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => "image/jpeg",
    }
}

fn decode_cover(data_url: &str) -> Option<(String, Vec<u8>)> {
    let rest = data_url.strip_prefix("data:")?;
    let (meta, body) = rest.split_once(',')?;
    let mime = meta.split(';').next()?.to_string();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(body)
        .ok()?;
    Some((mime, bytes))
}

fn cover_extension(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "jpg",
    }
}

fn file_mtime_ns(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// 本地封面内容元信息（带 (size, mtime, content_hash) 缓存）：
/// 文件未变时不重读、不重新 hash；不再生成全尺寸 base64 data URL。
fn cover_meta(conn: &Connection, path: &str) -> Option<LocalCover> {
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let stat_size = meta.len() as i64;
    let mtime_ns = file_mtime_ns(&meta);
    let mime = cover_mime_for_path(path).to_string();
    let cached: Option<(i64, i64, String, String, String)> = conn
        .query_row(
            "SELECT size, mtime_ns, content_hash, data_url_hash, data_url
             FROM sync_v5_library_cover_cache WHERE path = ?1",
            params![path],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .ok()
        .flatten();
    if let Some((cached_size, cached_mtime, cached_hash, cached_url_hash, cached_url)) = &cached {
        if *cached_size == stat_size && *cached_mtime == mtime_ns && !cached_hash.is_empty() {
            // 旧版本缓存里存过全尺寸 data URL；命中时顺手清掉，避免主库继续膨胀。
            if !cached_url.is_empty() || !cached_url_hash.is_empty() {
                let _ = conn.execute(
                    "UPDATE sync_v5_library_cover_cache
                     SET data_url_hash = '', data_url = '', updated_at = ?2 WHERE path = ?1",
                    params![path, store::now_ms()],
                );
            }
            return Some(LocalCover {
                content_hash: cached_hash.clone(),
                size: *cached_size,
                mime,
                path: path.to_string(),
            });
        }
    }
    let bytes = fs::read(path).ok()?;
    if bytes.is_empty() {
        return None;
    }
    let content_hash = sha256_hex(&bytes);
    let size = bytes.len() as i64;
    let now = store::now_ms();
    let _ = conn.execute(
        "INSERT INTO sync_v5_library_cover_cache
            (path, size, mtime_ns, content_hash, data_url_hash, data_url, updated_at)
         VALUES (?1, ?2, ?3, ?4, '', '', ?5)
         ON CONFLICT(path) DO UPDATE SET
             size = excluded.size,
             mtime_ns = excluded.mtime_ns,
             content_hash = excluded.content_hash,
             data_url_hash = '',
             data_url = '',
             updated_at = excluded.updated_at",
        params![path, size, mtime_ns, content_hash, now],
    );
    Some(LocalCover {
        content_hash,
        size,
        mime,
        path: path.to_string(),
    })
}

/// 写封面文件：目标文件已是同内容时不重写；返回封面路径。
fn write_cover_file(
    conn: &Connection,
    app_data: &Path,
    work_id: i64,
    bytes: &[u8],
    mime: &str,
    content_hash: &str,
) -> Result<String, String> {
    let dir = app_data.join("covers").join(work_id.to_string());
    fs::create_dir_all(&dir).map_err(|error| format!("创建封面目录失败：{error}"))?;
    let target = dir.join(format!("cover.{}", cover_extension(mime)));
    let target_str = target.to_string_lossy().to_string();
    let existing_hash = cover_meta(conn, &target_str).map(|cover| cover.content_hash);
    if existing_hash.as_deref() == Some(content_hash) {
        return Ok(target_str);
    }
    let temp = dir.join(format!(
        "cover.{}.tmp.{}",
        std::process::id(),
        store::now_ms()
    ));
    fs::write(&temp, bytes).map_err(|error| format!("写入封面临时文件失败：{error}"))?;
    if target.exists() {
        let _ = fs::remove_file(&target);
    }
    fs::rename(&temp, &target).map_err(|error| {
        let _ = fs::remove_file(&temp);
        format!("替换封面文件失败：{error}")
    })?;
    let meta = fs::metadata(&target).map_err(|error| format!("读取封面文件信息失败：{error}"))?;
    let size = bytes.len() as i64;
    let mtime_ns = file_mtime_ns(&meta);
    let now = store::now_ms();
    conn.execute(
        "INSERT INTO sync_v5_library_cover_cache
            (path, size, mtime_ns, content_hash, data_url_hash, data_url, updated_at)
         VALUES (?1, ?2, ?3, ?4, '', '', ?5)
         ON CONFLICT(path) DO UPDATE SET
             size = excluded.size,
             mtime_ns = excluded.mtime_ns,
             content_hash = excluded.content_hash,
             data_url_hash = '',
             data_url = '',
             updated_at = excluded.updated_at",
        params![target_str, size, mtime_ns, content_hash, now],
    )
    .map_err(|error| format!("更新封面缓存失败：{error}"))?;
    Ok(target_str)
}

/// 从本机缓存表取已上传过的 cover 资源引用（按内容 hash 复用，不重读/重传）。
fn cached_cover_resource(
    conn: &Connection,
    content_hash: &str,
    size: i64,
) -> Result<Option<ResourceRef>, String> {
    let row: Option<(i64, String, String, i64, String)> = conn
        .query_row(
            "SELECT size, mime, channel, message_id, sha256
             FROM sync_v5_library_cover_resource WHERE content_hash = ?1",
            params![content_hash],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(|error| format!("读取本地封面资源缓存失败：{error}"))?;
    Ok(match row {
        Some((stored_size, mime, channel, message_id, sha256)) if stored_size == size => {
            Some(ResourceRef {
                role: "cover".to_string(),
                part_no: None,
                copy_no: None,
                channel,
                message_id,
                size: stored_size as u64,
                sha256: Some(sha256),
                mime: Some(mime),
            })
        }
        _ => None,
    })
}

fn store_cover_resource(
    conn: &Connection,
    content_hash: &str,
    resource: &ResourceRef,
    default_mime: &str,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO sync_v5_library_cover_resource
            (content_hash, size, mime, channel, message_id, sha256, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(content_hash) DO UPDATE SET
             size = excluded.size,
             mime = excluded.mime,
             channel = excluded.channel,
             message_id = excluded.message_id,
             sha256 = excluded.sha256,
             updated_at = excluded.updated_at",
        params![
            content_hash,
            resource.size as i64,
            resource
                .mime
                .clone()
                .unwrap_or_else(|| default_mime.to_string()),
            resource.channel.as_str(),
            resource.message_id,
            resource
                .sha256
                .clone()
                .unwrap_or_else(|| content_hash.to_string()),
            store::now_ms(),
        ],
    )
    .map_err(|error| format!("写入本地封面资源缓存失败：{error}"))?;
    Ok(())
}

/// 确保本地封面已上传为 v5.1 cover 资源，返回可放进 work entity resources 的引用。
/// 同一内容只上传一次；缓存命中时完全不读盘。
fn resolve_local_cover_resource<T: Transport>(
    engine: &mut SyncEngine<T>,
    conn: &Connection,
    cover: &LocalCover,
) -> Result<ResourceRef, String> {
    if let Some(resource) = cached_cover_resource(conn, &cover.content_hash, cover.size)? {
        return Ok(resource);
    }
    // 重新确认本地文件内容，避免读盘后文件又被改掉、上传了错误内容。
    let meta = cover_meta(conn, &cover.path)
        .ok_or_else(|| format!("本地封面不可读：{}", cover.path))?;
    if meta.content_hash != cover.content_hash || meta.size != cover.size {
        return Err(format!("本地封面在同步过程中发生变化：{}", cover.path));
    }
    let bytes = fs::read(&cover.path).map_err(|error| format!("读取本地封面失败：{error}"))?;
    if bytes.is_empty() {
        return Err("本地封面为空".to_string());
    }
    let sha256 = sha256_hex(&bytes);
    let mime = cover.mime.clone();
    let name = format!("cover-{sha256}.{}", cover_extension(&mime));
    let resource = engine
        .upload_resource("cover", &name, &mime, bytes)
        .map_err(|error| format!("上传封面资源失败：{error}"))?;
    if resource.sha256.as_deref() != Some(sha256.as_str()) {
        return Err(format!(
            "封面资源 hash 不一致：期望 {sha256}，实际 {:?}",
            resource.sha256
        ));
    }
    store_cover_resource(conn, &sha256, &resource, &mime)?;
    Ok(resource)
}

fn cover_resource_of(resources: &[ResourceRef]) -> Option<ResourceRef> {
    resources
        .iter()
        .find(|resource| {
            resource.role == "cover"
                && !resource.channel.trim().is_empty()
                && resource.message_id > 0
        })
        .cloned()
}

/// 解析引擎 work 实体的封面来源：v5.1 资源 / 旧 cover_thumb / 显式清空。
fn resolve_engine_cover(fields: &Value, resources: &[ResourceRef]) -> EngineCover {
    let cover_resource = cover_resource_of(resources);
    let legacy_thumb = fields
        .get("cover_thumb")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    match fields.get("cover_sha256") {
        // 显式 null（v5.1 桥本地清空封面后写入）：即使 engine 里还残留旧 resource 也不算有封面。
        Some(Value::Null) => EngineCover::Cleared,
        Some(value) => {
            let expected = value
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string);
            if let Some(resource) = cover_resource {
                EngineCover::Resource {
                    resource,
                    expected_sha256: expected,
                }
            } else if let Some(data_url) = legacy_thumb {
                EngineCover::LegacyDataUrl(data_url)
            } else {
                match expected {
                    Some(sha256) => {
                        let size = fields
                            .get("cover_size")
                            .and_then(Value::as_i64)
                            .unwrap_or(0)
                            .max(0);
                        EngineCover::Declared { sha256, size }
                    }
                    None => EngineCover::Cleared,
                }
            }
        }
        None => {
            if let Some(resource) = cover_resource {
                let expected = resource.sha256.clone();
                EngineCover::Resource {
                    resource,
                    expected_sha256: expected,
                }
            } else if let Some(data_url) = legacy_thumb {
                EngineCover::LegacyDataUrl(data_url)
            } else {
                EngineCover::None
            }
        }
    }
}

/// 把本地封面写入 work fields（全尺寸 cover_thumb 显式置 null，旧值会被 put_entity 清掉）。
fn apply_cover_fields(object: &mut Map<String, Value>, cover: Option<&LocalCover>) {
    object.insert("cover_thumb".to_string(), Value::Null);
    match cover {
        Some(cover) => {
            object.insert(
                "cover_sha256".to_string(),
                Value::String(cover.content_hash.clone()),
            );
            object.insert("cover_size".to_string(), Value::from(cover.size));
            object.insert(
                "cover_mime".to_string(),
                Value::String(cover.mime.clone()),
            );
        }
        None => {
            object.insert("cover_sha256".to_string(), Value::Null);
            object.insert("cover_size".to_string(), Value::Null);
            object.insert("cover_mime".to_string(), Value::Null);
        }
    }
}

/// 远端换了封面扩展名/路径时，清理旧封面文件与缓存（仅限 app_data/covers 下）。
fn cleanup_old_cover(conn: &Connection, app_data: &Path, old_path: Option<&str>, new_path: Option<&str>) {
    let Some(old_path) = old_path else {
        return;
    };
    if old_path.trim().is_empty() || Some(old_path) == new_path {
        return;
    }
    let covers_root = app_data.join("covers");
    if Path::new(old_path).starts_with(&covers_root) {
        let _ = fs::remove_file(old_path);
    }
    let _ = conn.execute(
        "DELETE FROM sync_v5_library_cover_cache WHERE path = ?1",
        params![old_path],
    );
}

fn missing_main_tables(conn: &Connection) -> Result<Vec<String>, String> {
    let mut missing = Vec::new();
    for table in LIBRARY_MAIN_TABLES {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                params![table],
                |row| row.get(0),
            )
            .map_err(|error| format!("检查主库表 {table} 失败：{error}"))?;
        if exists == 0 {
            missing.push(table.to_string());
        }
    }
    Ok(missing)
}

fn load_row_states(
    conn: &Connection,
) -> Result<(HashMap<i64, bool>, HashMap<i64, bool>, HashMap<i64, bool>), String> {
    fn load(conn: &Connection, table: &str) -> Result<HashMap<i64, bool>, String> {
        let mut out = HashMap::new();
        let mut statement = conn
            .prepare(&format!(
                "SELECT id, (deleted_at IS NOT NULL) FROM {table}"
            ))
            .map_err(|error| format!("读取主库 {table} 删除状态失败：{error}"))?;
        let mut rows = statement
            .query([])
            .map_err(|error| format!("读取主库 {table} 删除状态失败：{error}"))?;
        while let Some(row) = rows
            .next()
            .map_err(|error| format!("读取主库 {table} 删除状态行失败：{error}"))?
        {
            let id: i64 = row
                .get(0)
                .map_err(|error| format!("读取 {table} id 失败：{error}"))?;
            let deleted: i64 = row
                .get(1)
                .map_err(|error| format!("读取 {table} 删除状态失败：{error}"))?;
            out.insert(id, deleted != 0);
        }
        Ok(out)
    }
    Ok((
        load(conn, "works")?,
        load(conn, "volumes")?,
        load(conn, "assets")?,
    ))
}

/// 读取主库书库状态。失败返回 Err（调用方跳过本轮），绝不返回“空状态”。
fn read_main_state(db_path: &Path) -> Result<LibraryState, String> {
    let conn = store::open_db(db_path)
        .map_err(|error| format!("打开主库书库桥接数据库失败：{error}"))?;
    read_main_state_with_conn(&conn)
}

fn read_main_state_with_conn(conn: &Connection) -> Result<LibraryState, String> {
    let missing = missing_main_tables(conn)?;
    if !missing.is_empty() {
        return Err(format!("主库缺少书库表：{}", missing.join("、")));
    }
    ensure_schema(conn)?;
    let mut state = LibraryState::default();
    let mut work_keys: HashMap<i64, String> = HashMap::new();

    // ── 作品 ──────────────────────────────────────────────────
    {
        let mut statement = conn
            .prepare(
                "SELECT id, work_type, title, author, cover_path, status, metadata_json,
                        metadata_source, CAST(mangadex_id AS TEXT), ambient_color
                 FROM works WHERE deleted_at IS NULL ORDER BY id",
            )
            .map_err(|error| format!("读取主库书库作品失败：{error}"))?;
        let mut rows = statement
            .query([])
            .map_err(|error| format!("读取主库书库作品失败：{error}"))?;
        while let Some(row) = rows
            .next()
            .map_err(|error| format!("读取主库书库作品行失败：{error}"))?
        {
            let id: i64 = row.get(0).map_err(|e| format!("读取作品字段失败：{e}"))?;
            let work_type: Option<String> = row.get(1).map_err(|e| format!("读取作品字段失败：{e}"))?;
            let title: Option<String> = row.get(2).map_err(|e| format!("读取作品字段失败：{e}"))?;
            let author: Option<String> = row.get(3).map_err(|e| format!("读取作品字段失败：{e}"))?;
            let cover_path: Option<String> = row.get(4).map_err(|e| format!("读取作品字段失败：{e}"))?;
            let status: Option<String> = row.get(5).map_err(|e| format!("读取作品字段失败：{e}"))?;
            let metadata_json: Option<String> = row.get(6).map_err(|e| format!("读取作品字段失败：{e}"))?;
            let metadata_source: Option<String> = row.get(7).map_err(|e| format!("读取作品字段失败：{e}"))?;
            // 真实库里 mangadex_id 是 TEXT（UUID 字符串，少数老库可能是数字）→ 统一按文本读。
            let mangadex_id: Option<String> = row.get(8).map_err(|e| format!("读取作品字段失败：{e}"))?;
            let ambient_color: Option<String> = row.get(9).map_err(|e| format!("读取作品字段失败：{e}"))?;
            let key = mapping_for_main(conn, "work", id)?;
            if is_test_key(&key) {
                continue;
            }
            work_keys.insert(id, key.clone());
            let local_cover = cover_path
                .as_deref()
                .and_then(|path| cover_meta(conn, path));
            let mut fields_map = Map::new();
            fields_map.insert("kind".to_string(), Value::String("work".to_string()));
            fields_map.insert("work_type".to_string(), json!(work_type));
            fields_map.insert("title".to_string(), json!(title));
            fields_map.insert("author".to_string(), json!(author));
            fields_map.insert("status".to_string(), json!(status));
            fields_map.insert("metadata_json".to_string(), json!(metadata_json));
            fields_map.insert("metadata_source".to_string(), json!(metadata_source));
            fields_map.insert("mangadex_id".to_string(), json!(mangadex_id));
            fields_map.insert("ambient_color".to_string(), json!(ambient_color));
            apply_cover_fields(&mut fields_map, local_cover.as_ref());
            state.entities.insert(
                key.clone(),
                LibraryEntity {
                    key,
                    kind: "work".to_string(),
                    fields: Value::Object(fields_map),
                    resources: Vec::new(),
                    local_cover,
                    engine_cover: EngineCover::None,
                },
            );
        }
    }

    // ── 卷 ────────────────────────────────────────────────────
    {
        let mut statement = conn
            .prepare(
                "SELECT id, work_id, volume_no, title, page_count, metadata_json, completeness,
                        chapter_count, expected_chapter_count
                 FROM volumes WHERE deleted_at IS NULL ORDER BY id",
            )
            .map_err(|error| format!("读取主库书库卷失败：{error}"))?;
        let mut rows = statement
            .query([])
            .map_err(|error| format!("读取主库书库卷失败：{error}"))?;
        while let Some(row) = rows
            .next()
            .map_err(|error| format!("读取主库书库卷行失败：{error}"))?
        {
            let id: i64 = row.get(0).map_err(|e| format!("读取卷字段失败：{e}"))?;
            let work_id: i64 = row.get(1).map_err(|e| format!("读取卷字段失败：{e}"))?;
            let volume_no: Option<i64> = row.get(2).map_err(|e| format!("读取卷字段失败：{e}"))?;
            let title: Option<String> = row.get(3).map_err(|e| format!("读取卷字段失败：{e}"))?;
            let page_count: Option<i64> = row.get(4).map_err(|e| format!("读取卷字段失败：{e}"))?;
            let metadata_json: Option<String> = row.get(5).map_err(|e| format!("读取卷字段失败：{e}"))?;
            let completeness: Option<String> = row.get(6).map_err(|e| format!("读取卷字段失败：{e}"))?;
            let chapter_count: Option<i64> = row.get(7).map_err(|e| format!("读取卷字段失败：{e}"))?;
            let expected_chapter_count: Option<i64> = row.get(8).map_err(|e| format!("读取卷字段失败：{e}"))?;
            let key = mapping_for_main(conn, "unit", id)?;
            if is_test_key(&key) {
                continue;
            }
            let Some(work_key) = work_keys.get(&work_id).cloned() else {
                // 父 work 不在活跃作品里：不能把它当成“本地已删除”。
                state.unresolved_parent.insert(key);
                continue;
            };
            let fields = json!({
                "kind": "unit",
                "work": work_key,
                "volume_no": volume_no,
                "title": title,
                "page_count": page_count,
                "metadata_json": metadata_json,
                "completeness": completeness,
                "chapter_count": chapter_count,
                "expected_chapter_count": expected_chapter_count,
            });
            state.entities.insert(
                key.clone(),
                LibraryEntity {
                    key,
                    kind: "unit".to_string(),
                    fields,
                    resources: Vec::new(),
                    local_cover: None,
                    engine_cover: EngineCover::None,
                },
            );
        }
    }

    // ── 资产/章节（手机端真正能读的远端引用）──────────────────
    {
        let mut statement = conn
            .prepare(
                "SELECT a.id, a.work_id, a.unit_type, a.volume_no, a.chapter_no,
                        a.chapter_title, a.asset_format, a.page_count, a.content_hash,
                        a.status, m.channel_id, m.message_id, m.file_size
                 FROM assets a
                 JOIN works w ON w.id = a.work_id AND w.deleted_at IS NULL
                 LEFT JOIN asset_remote_map m ON m.asset_path = a.asset_path
                 WHERE a.deleted_at IS NULL
                 ORDER BY a.id",
            )
            .map_err(|error| format!("读取主库书库资产失败：{error}"))?;
        let mut rows = statement
            .query([])
            .map_err(|error| format!("读取主库书库资产失败：{error}"))?;
        while let Some(row) = rows
            .next()
            .map_err(|error| format!("读取主库书库资产行失败：{error}"))?
        {
            let id: i64 = row.get(0).map_err(|e| format!("读取资产字段失败：{e}"))?;
            let work_id: i64 = row.get(1).map_err(|e| format!("读取资产字段失败：{e}"))?;
            let unit_type: Option<String> = row.get(2).map_err(|e| format!("读取资产字段失败：{e}"))?;
            let volume_no: Option<i64> = row.get(3).map_err(|e| format!("读取资产字段失败：{e}"))?;
            let chapter_no: Option<f64> = row.get(4).map_err(|e| format!("读取资产字段失败：{e}"))?;
            let chapter_title: Option<String> = row.get(5).map_err(|e| format!("读取资产字段失败：{e}"))?;
            let asset_format: Option<String> = row.get(6).map_err(|e| format!("读取资产字段失败：{e}"))?;
            let page_count: Option<i64> = row.get(7).map_err(|e| format!("读取资产字段失败：{e}"))?;
            let content_hash: Option<String> = row.get(8).map_err(|e| format!("读取资产字段失败：{e}"))?;
            let status: Option<String> = row.get(9).map_err(|e| format!("读取资产字段失败：{e}"))?;
            let channel_id: Option<i64> = row.get(10).map_err(|e| format!("读取资产字段失败：{e}"))?;
            let message_id: Option<i64> = row.get(11).map_err(|e| format!("读取资产字段失败：{e}"))?;
            let file_size: Option<i64> = row.get(12).map_err(|e| format!("读取资产字段失败：{e}"))?;
            let key = mapping_for_main(conn, "asset", id)?;
            if is_test_key(&key) {
                continue;
            }
            let Some(work_key) = work_keys.get(&work_id).cloned() else {
                state.unresolved_parent.insert(key);
                continue;
            };
            let fields = json!({
                "kind": "unit",
                "unit_type": "asset",
                "work": work_key,
                "asset_type": unit_type,
                "volume_no": volume_no,
                "chapter_no": chapter_no,
                "title": chapter_title,
                "asset_format": asset_format,
                "page_count": page_count,
                "content_hash": content_hash,
                "status": status,
                "channel_id": channel_id,
                "message_id": message_id,
                "file_size": file_size,
            });
            state.entities.insert(
                key.clone(),
                LibraryEntity {
                    key,
                    kind: "asset".to_string(),
                    fields,
                    resources: Vec::new(),
                    local_cover: None,
                    engine_cover: EngineCover::None,
                },
            );
        }
    }

    // ── 主库明确删除/缺失的映射 key ───────────────────────────
    {
        let (work_states, volume_states, asset_states) = load_row_states(conn)?;
        let mut statement = conn
            .prepare("SELECT entity_key, kind, main_id FROM sync_v5_library_map")
            .map_err(|error| format!("读取 v5 书库映射失败：{error}"))?;
        let mut rows = statement
            .query([])
            .map_err(|error| format!("读取 v5 书库映射失败：{error}"))?;
        while let Some(row) = rows
            .next()
            .map_err(|error| format!("读取 v5 书库映射行失败：{error}"))?
        {
            let key: String = row.get(0).map_err(|e| format!("读取书库映射失败：{e}"))?;
            let kind: String = row.get(1).map_err(|e| format!("读取书库映射失败：{e}"))?;
            let main_id: i64 = row.get(2).map_err(|e| format!("读取书库映射失败：{e}"))?;
            if is_test_key(&key)
                || state.entities.contains_key(&key)
                || state.unresolved_parent.contains(&key)
            {
                continue;
            }
            // 映射还在、main 行已删除或物理缺失：记录“本地明确已删”。
            // 行仍活跃但不在本轮状态里（父依赖未解析等）不能算删除。
            let deleted = match kind.as_str() {
                "work" => work_states.get(&main_id).map(|flag| *flag).unwrap_or(true),
                // kind 决定主表；不同表 id 会撞号，不能跨表 fallback 判断删除。
                "asset" => asset_states
                    .get(&main_id)
                    .map(|flag| *flag)
                    .unwrap_or(true),
                _ => volume_states
                    .get(&main_id)
                    .map(|flag| *flag)
                    .unwrap_or(true),
            };
            if deleted {
                state.deleted_keys.insert(key);
            }
        }
    }
    Ok(state)
}

fn parse_engine_state(value: &Value) -> LibraryState {
    let mut state = LibraryState::default();
    if let Some(tombstones) = value.get("tombstones").and_then(Value::as_array) {
        for item in tombstones {
            if let Some(key) = item.get("key").and_then(Value::as_str) {
                if !is_test_key(key) {
                    state.tombstones.insert(key.to_string());
                }
            }
        }
    }
    if let Some(entities) = value.get("entities").and_then(Value::as_array) {
        for item in entities {
            let Some(key) = item.get("key").and_then(Value::as_str) else {
                continue;
            };
            if is_test_key(key) || state.tombstones.contains(key) {
                continue;
            }
            let mut data = item
                .get("data")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            // v5.1 实体把 cover 等资源引用放在 data.resources；解析出来用于下载/迁移。
            let resources: Vec<ResourceRef> = data
                .remove("resources")
                .and_then(|value| serde_json::from_value::<Vec<ResourceRef>>(value).ok())
                .unwrap_or_default();
            let fields = Value::Object(data);
            let kind = if fields.get("unit_type").and_then(Value::as_str) == Some("asset") {
                "asset".to_string()
            } else {
                item.get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or(if key.starts_with("u-") { "unit" } else { "work" })
                    .to_string()
            };
            let engine_cover = if kind == "work" {
                resolve_engine_cover(&fields, &resources)
            } else {
                EngineCover::None
            };
            state.entities.insert(
                key.to_string(),
                LibraryEntity {
                    key: key.to_string(),
                    kind,
                    fields,
                    resources,
                    local_cover: None,
                    engine_cover,
                },
            );
        }
    }
    state
}

fn field_str(fields: &Value, name: &str) -> Option<String> {
    fields.get(name).and_then(Value::as_str).map(str::to_string)
}

fn field_i64(fields: &Value, name: &str) -> Option<i64> {
    fields.get(name).and_then(Value::as_i64)
}

fn active_work_id(conn: &Connection, work_key: &str) -> Result<Option<i64>, String> {
    conn.query_row(
        "SELECT w.id FROM sync_v5_library_map m
         JOIN works w ON w.id = m.main_id
         WHERE m.entity_key = ?1 AND m.kind = 'work' AND w.deleted_at IS NULL
         LIMIT 1",
        params![work_key],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .map_err(|error| format!("读取书库父作品映射失败：{error}"))
}

#[derive(Debug)]
enum ApplyOutcome {
    Applied,
    MissingParent,
    Invalid(String),
    /// 自然业务行已经由另一个仍在 engine 里的 entity key 表示；当前 key 是重复映射，应删除。
    DuplicateKey,
    /// 封面资源下载/校验失败：保留旧封面与旧 work，不删不推进基线，下一轮重试。
    CoverDeferred(String),
}

/// 把本地封面合并进远端 work 实体：保留本地封面（空封面不覆盖），并回推给 engine 让两端收敛。
fn merge_local_cover_into_engine(engine: &LibraryEntity, cover: &LocalCover) -> LibraryEntity {
    let mut fields = engine.fields.clone();
    if let Some(object) = fields.as_object_mut() {
        apply_cover_fields(object, Some(cover));
    }
    LibraryEntity {
        key: engine.key.clone(),
        kind: "work".to_string(),
        fields,
        resources: Vec::new(),
        local_cover: Some(cover.clone()),
        engine_cover: EngineCover::None,
    }
}

/// 计算远端 work 要落库的形态：远端没有封面（空/显式清空/旧数据无封面）时保留本地封面，
/// 并返回合并后的实体让桥接层把本地封面合并回推给引擎（保证下一轮能收敛）。
fn plan_remote_work(
    main: Option<&LibraryEntity>,
    engine: &LibraryEntity,
) -> (LibraryEntity, Option<LibraryEntity>) {
    let engine_has_cover = !matches!(work_cover_fp(engine), CoverFp::None);
    if engine.kind == "work" && !engine_has_cover {
        if let Some(cover) = main.and_then(|entity| entity.local_cover.clone()) {
            let merged = merge_local_cover_into_engine(engine, &cover);
            return (merged.clone(), Some(merged));
        }
    }
    (engine.clone(), None)
}

/// 旧 v5 实体（只有 cover_thumb / 只有 resource 缺 v5.1 cover 字段）在本地有同内容封面时，
/// 触发一次本地 upsert 把它迁移成 cover resource + cover_sha256 字段。
fn needs_cover_migration(main: &LibraryEntity, engine: &LibraryEntity) -> bool {
    if main.kind != "work" || engine.kind != "work" || main.local_cover.is_none() {
        return false;
    }
    let declares_new_cover = engine
        .fields
        .get("cover_sha256")
        .map(|value| !value.is_null())
        .unwrap_or(false);
    let has_cover_resource = engine.resources.iter().any(|resource| resource.role == "cover");
    !declares_new_cover || !has_cover_resource
}

/// 远端封面下载结果（在打开主库事务前取好，失败则整条 work 延迟到下一轮，保留旧封面/旧数据）。
enum FetchedCover {
    KeepLocal,
    Bytes {
        bytes: Vec<u8>,
        mime: String,
        content_hash: String,
    },
}

fn natural_work_candidates(
    conn: &Connection,
    work_type: &str,
    title: &str,
    author: Option<&str>,
) -> Result<Vec<(i64, Option<String>)>, String> {
    let mut statement = conn
        .prepare(
            "SELECT w.id, m.entity_key FROM works w
             LEFT JOIN sync_v5_library_map m ON m.kind = 'work' AND m.main_id = w.id
             WHERE w.work_type = ?1 AND w.title = ?2
               AND IFNULL(w.author, '') = IFNULL(?3, '')
               AND w.deleted_at IS NULL
             ORDER BY w.id",
        )
        .map_err(|error| format!("查找自然键作品失败：{error}"))?;
    let mut rows = statement
        .query(params![work_type, title, author])
        .map_err(|error| format!("查找自然键作品失败：{error}"))?;
    let mut out = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|error| format!("查找自然键作品行失败：{error}"))?
    {
        out.push((
            row.get(0).map_err(|e| format!("读取自然键作品失败：{e}"))?,
            row.get(1).map_err(|e| format!("读取自然键作品失败：{e}"))?,
        ));
    }
    Ok(out)
}

fn apply_remote_work(
    conn: &Connection,
    app_data: &Path,
    entity: &LibraryEntity,
    cover: FetchedCover,
    engine_keys: &HashSet<String>,
) -> Result<ApplyOutcome, String> {
    let work_type = field_str(&entity.fields, "work_type").unwrap_or_default();
    if work_type != "manga" && work_type != "novel" {
        return Ok(ApplyOutcome::Invalid(format!(
            "远端作品 {key} 的 work_type 非法：{work_type}",
            key = entity.key
        )));
    }
    let title = field_str(&entity.fields, "title")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let Some(title) = title else {
        return Ok(ApplyOutcome::Invalid(format!(
            "远端作品 {} 缺少标题",
            entity.key
        )));
    };
    let author = field_str(&entity.fields, "author");
    let status = field_str(&entity.fields, "status").unwrap_or_else(|| "active".to_string());
    let now = store::now_ms();

    let mut work_id: Option<i64> = None;
    if let Some((kind, id)) = mapping_main_id(conn, &entity.key)? {
        if kind == "work" && row_exists(conn, "works", id)? {
            work_id = Some(id);
        }
    }
    if work_id.is_none() {
        let candidates = natural_work_candidates(conn, &work_type, &title, author.as_deref())?;
        // 作品没有唯一自然键：同名同作者可能是两部不同作品（真实库里确实存在）。
        // 只采纳“本地映射还没被 engine 认可”的候选（未映射，或映射到的 key 不在
        // engine 当前实体里）；如果候选已映射到 engine 里的另一个 key，按新作品插入，
        // 绝不把合法的同名作品当成重复 key 删掉。
        let adoptable = candidates.iter().find(|(_, mapped)| match mapped {
            None => true,
            Some(key) => !engine_keys.contains(key),
        });
        if let Some((id, _)) = adoptable {
            adopt_mapping(conn, &entity.key, "work", *id)?;
            work_id = Some(*id);
        }
    }

    let work_id = if let Some(id) = work_id {
        id
    } else {
        conn.execute(
            "INSERT INTO works (work_type, title, author, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![work_type, title, author, status, now],
        )
        .map_err(|error| format!("创建主库书库作品失败：{error}"))?;
        let id = conn.last_insert_rowid();
        put_mapping(conn, &entity.key, "work", id)?;
        id
    };

    let old_cover: Option<String> = conn
        .query_row(
            "SELECT cover_path FROM works WHERE id = ?1",
            params![work_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|error| format!("读取主库作品封面失败：{error}"))?
        .flatten();
    let new_cover_path = match cover {
        FetchedCover::KeepLocal => old_cover.clone(),
        FetchedCover::Bytes {
            bytes,
            mime,
            content_hash,
        } => {
            // 本地封面已经是同一内容（sha 相同）时不重写文件，保留原 cover_path。
            let same_as_old = old_cover
                .as_deref()
                .and_then(|path| cover_meta(conn, path))
                .map(|meta| meta.content_hash == content_hash)
                .unwrap_or(false);
            if same_as_old {
                old_cover.clone()
            } else {
                Some(write_cover_file(
                    conn,
                    app_data,
                    work_id,
                    &bytes,
                    &mime,
                    &content_hash,
                )?)
            }
        }
    };
    conn.execute(
        "UPDATE works SET
             work_type = ?2, title = ?3, author = ?4, cover_path = ?5, status = ?6,
             metadata_json = ?7, metadata_source = ?8, mangadex_id = ?9,
             ambient_color = ?10, updated_at = ?11, deleted_at = NULL
         WHERE id = ?1",
        params![
            work_id,
            work_type,
            title,
            author,
            new_cover_path,
            status,
            field_str(&entity.fields, "metadata_json"),
            field_str(&entity.fields, "metadata_source"),
            field_str(&entity.fields, "mangadex_id"),
            field_str(&entity.fields, "ambient_color"),
            now,
        ],
    )
    .map_err(|error| format!("更新主库书库作品失败：{error}"))?;
    if new_cover_path != old_cover {
        cleanup_old_cover(
            conn,
            app_data,
            old_cover.as_deref(),
            new_cover_path.as_deref(),
        );
    }
    Ok(ApplyOutcome::Applied)
}

fn apply_remote_unit(
    conn: &Connection,
    entity: &LibraryEntity,
    engine_keys: &HashSet<String>,
) -> Result<ApplyOutcome, String> {
    let now = store::now_ms();
    let work_key = field_str(&entity.fields, "work").unwrap_or_default();
    let Some(work_id) = active_work_id(conn, &work_key)? else {
        return Ok(ApplyOutcome::MissingParent);
    };
    let Some(volume_no) = field_i64(&entity.fields, "volume_no") else {
        return Ok(ApplyOutcome::Invalid(format!(
            "远端卷 {} 缺少 volume_no",
            entity.key
        )));
    };

    // 先认 entity.key 自己的映射（kind=unit 或历史遗留 kind=asset 指向 volumes）。
    let mut unit_id: Option<i64> = None;
    if let Some((kind, id)) = mapping_main_id(conn, &entity.key)? {
        if kind == "unit" && row_exists(conn, "volumes", id)? {
            unit_id = Some(id);
        }
    }
    if unit_id.is_none() {
        // 自然键 (work_id, volume_no) upsert：映射分叉/丢失时复用已有卷，不新增重复行。
        let existing: Option<(i64, Option<String>)> = conn
            .query_row(
                "SELECT v.id, m.entity_key FROM volumes v
                 LEFT JOIN sync_v5_library_map m ON m.kind = 'unit' AND m.main_id = v.id
                 WHERE v.work_id = ?1 AND v.volume_no = ?2
                 ORDER BY v.id LIMIT 1",
                params![work_id, volume_no],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| format!("查找自然键卷失败：{error}"))?;
        if let Some((id, mapped_key)) = existing {
            match mapped_key {
                None => {
                    adopt_mapping(conn, &entity.key, "unit", id)?;
                    unit_id = Some(id);
                }
                Some(key) if key == entity.key => {
                    put_mapping(conn, &entity.key, "unit", id)?;
                    unit_id = Some(id);
                }
                Some(key) if engine_keys.contains(&key) => {
                    // 同一卷已被另一个仍在 engine 里的 key 表示：当前 key 是重复实体。
                    return Ok(ApplyOutcome::DuplicateKey);
                }
                Some(_) => {
                    adopt_mapping(conn, &entity.key, "unit", id)?;
                    unit_id = Some(id);
                }
            }
        }
    }
    let unit_id = if let Some(id) = unit_id {
        id
    } else {
        conn.execute(
            "INSERT INTO volumes
                (work_id, volume_no, title, page_count, metadata_json, completeness,
                 chapter_count, expected_chapter_count, created_at, updated_at)
             VALUES (?1, ?2, ?3, COALESCE(?4, 0), ?5, COALESCE(?6, 'unknown'),
                     COALESCE(?7, 0), COALESCE(?8, 0), ?9, ?9)",
            params![
                work_id,
                volume_no,
                field_str(&entity.fields, "title"),
                field_i64(&entity.fields, "page_count").unwrap_or(0),
                field_str(&entity.fields, "metadata_json"),
                field_str(&entity.fields, "completeness"),
                field_i64(&entity.fields, "chapter_count"),
                field_i64(&entity.fields, "expected_chapter_count"),
                now,
            ],
        )
        .map_err(|error| format!("创建主库书库卷失败：{error}"))?;
        let id = conn.last_insert_rowid();
        put_mapping(conn, &entity.key, "unit", id)?;
        id
    };
    conn.execute(
        "UPDATE volumes SET
             work_id = ?2, volume_no = ?3, title = ?4, page_count = COALESCE(?5, 0),
             metadata_json = ?6, completeness = COALESCE(?7, 'unknown'),
             chapter_count = COALESCE(?8, 0), expected_chapter_count = COALESCE(?9, 0),
             updated_at = ?10, deleted_at = NULL
         WHERE id = ?1",
        params![
            unit_id,
            work_id,
            volume_no,
            field_str(&entity.fields, "title"),
            field_i64(&entity.fields, "page_count"),
            field_str(&entity.fields, "metadata_json"),
            field_str(&entity.fields, "completeness"),
            field_i64(&entity.fields, "chapter_count"),
            field_i64(&entity.fields, "expected_chapter_count"),
            now,
        ],
    )
    .map_err(|error| format!("更新主库书库卷失败：{error}"))?;
    Ok(ApplyOutcome::Applied)
}

fn apply_remote_asset(
    conn: &Connection,
    entity: &LibraryEntity,
    engine_keys: &HashSet<String>,
) -> Result<ApplyOutcome, String> {
    let now = store::now_ms();
    let work_key = field_str(&entity.fields, "work").unwrap_or_default();
    let Some(work_id) = active_work_id(conn, &work_key)? else {
        return Ok(ApplyOutcome::MissingParent);
    };
    let asset_type = match field_str(&entity.fields, "asset_type") {
        Some(value) if value == "volume" || value == "chapter" => value,
        Some(value) => {
            return Ok(ApplyOutcome::Invalid(format!(
                "远端资产 {} 的 asset_type 非法：{value}",
                entity.key
            )))
        }
        None => "chapter".to_string(),
    };
    let channel_id = field_i64(&entity.fields, "channel_id");
    let message_id = field_i64(&entity.fields, "message_id");
    let file_size = field_i64(&entity.fields, "file_size").unwrap_or(0);
    let asset_path = match (channel_id, message_id) {
        (Some(channel), Some(message)) => format!("remote://{channel}/{message}"),
        _ => format!("remote://v5/{}", entity.key),
    };
    let volume_no = field_i64(&entity.fields, "volume_no");
    let chapter_no = entity.fields.get("chapter_no").and_then(Value::as_f64);
    let title = field_str(&entity.fields, "title");
    let content_hash = field_str(&entity.fields, "content_hash");
    let status = field_str(&entity.fields, "status").unwrap_or_else(|| "remote".to_string());
    let asset_format = field_str(&entity.fields, "asset_format").unwrap_or_else(|| "cbz".to_string());
    let page_count = field_i64(&entity.fields, "page_count").unwrap_or(0);

    let mut asset_id: Option<i64> = None;
    if let Some((kind, id)) = mapping_main_id(conn, &entity.key)? {
        if kind == "asset" && row_exists(conn, "assets", id)? {
            asset_id = Some(id);
        }
    }
    if asset_id.is_none() {
        // 自然键候选：同单元键、同远端定位、同资产路径（都要求 work_id 相同）。
        let mut candidates: Vec<(i64, Option<String>)> = Vec::new();
        {
            let mut statement = conn
                .prepare(
                    "SELECT a.id, m.entity_key FROM assets a
                     LEFT JOIN sync_v5_library_map m
                       ON m.main_id = a.id AND m.kind = 'asset'
                     WHERE a.work_id = ?1 AND (a.unit_key = ?2 OR a.asset_path = ?3)
                     ORDER BY a.id",
                )
                .map_err(|error| format!("查找自然键资产失败：{error}"))?;
            let mut rows = statement
                .query(params![work_id, entity.key, asset_path])
                .map_err(|error| format!("查找自然键资产失败：{error}"))?;
            while let Some(row) = rows
                .next()
                .map_err(|error| format!("查找自然键资产行失败：{error}"))?
            {
                candidates.push((
                    row.get(0).map_err(|e| format!("读取自然键资产失败：{e}"))?,
                    row.get(1).map_err(|e| format!("读取自然键资产失败：{e}"))?,
                ));
            }
        }
        if let (Some(channel), Some(message)) = (channel_id, message_id) {
            let mut statement = conn
                .prepare(
                    "SELECT a.id, m.entity_key FROM assets a
                     JOIN asset_remote_map r ON r.asset_path = a.asset_path
                     LEFT JOIN sync_v5_library_map m
                       ON m.main_id = a.id AND m.kind = 'asset'
                     WHERE r.work_id = ?1 AND r.channel_id = ?2 AND r.message_id = ?3
                     ORDER BY a.id",
                )
                .map_err(|error| format!("查找远端定位资产失败：{error}"))?;
            let mut rows = statement
                .query(params![work_id, channel, message])
                .map_err(|error| format!("查找远端定位资产失败：{error}"))?;
            while let Some(row) = rows
                .next()
                .map_err(|error| format!("查找远端定位资产行失败：{error}"))?
            {
                let id: i64 = row.get(0).map_err(|e| format!("读取远端定位资产失败：{e}"))?;
                if !candidates.iter().any(|(existing, _)| *existing == id) {
                    candidates.push((id, row.get(1).map_err(|e| format!("读取远端定位资产失败：{e}"))?));
                }
            }
        }
        let matching = candidates
            .iter()
            .find(|(_, mapped)| mapped.as_deref() == Some(entity.key.as_str()));
        if let Some((id, _)) = matching {
            asset_id = Some(*id);
        } else if candidates.len() == 1 {
            let (id, mapped_key) = &candidates[0];
            match mapped_key {
                Some(key) if engine_keys.contains(key) => {
                    return Ok(ApplyOutcome::DuplicateKey)
                }
                _ => {
                    adopt_mapping(conn, &entity.key, "asset", *id)?;
                    asset_id = Some(*id);
                }
            }
        } else if let Some((id, None)) = candidates.iter().find(|(_, mapped)| mapped.is_none()) {
            adopt_mapping(conn, &entity.key, "asset", *id)?;
            asset_id = Some(*id);
        } else if candidates
            .iter()
            .any(|(_, mapped)| mapped.as_ref().map(|key| engine_keys.contains(key)).unwrap_or(false))
        {
            return Ok(ApplyOutcome::DuplicateKey);
        }
    }

    let asset_id = if let Some(id) = asset_id {
        id
    } else {
        conn.execute(
            "INSERT INTO assets
                (work_id, unit_type, unit_key, volume_no, chapter_no, chapter_title,
                 asset_path, asset_format, page_count, content_hash, status,
                 created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)
             ON CONFLICT(work_id, unit_key) DO UPDATE SET
                 unit_type = excluded.unit_type,
                 volume_no = excluded.volume_no,
                 chapter_no = excluded.chapter_no,
                 chapter_title = excluded.chapter_title,
                 asset_path = excluded.asset_path,
                 asset_format = excluded.asset_format,
                 page_count = excluded.page_count,
                 content_hash = excluded.content_hash,
                 status = excluded.status,
                 updated_at = excluded.updated_at,
                 deleted_at = NULL",
            params![
                work_id,
                asset_type,
                entity.key,
                volume_no,
                chapter_no,
                title,
                asset_path,
                asset_format,
                page_count,
                content_hash,
                status,
                now,
            ],
        )
        .map_err(|error| format!("创建主库书库资产失败：{error}"))?;
        let id: i64 = conn
            .query_row(
                "SELECT id FROM assets WHERE work_id = ?1 AND unit_key = ?2",
                params![work_id, entity.key],
                |row| row.get(0),
            )
            .map_err(|error| format!("读取新建书库资产失败：{error}"))?;
        put_mapping(conn, &entity.key, "asset", id)?;
        id
    };
    conn.execute(
        "UPDATE assets SET
             work_id = ?2, unit_type = ?3, unit_key = ?4, volume_no = ?5,
             chapter_no = ?6, chapter_title = ?7, asset_path = ?8, asset_format = ?9,
             page_count = ?10, content_hash = ?11, status = ?12,
             updated_at = ?13, deleted_at = NULL
         WHERE id = ?1",
        params![
            asset_id,
            work_id,
            asset_type,
            entity.key,
            volume_no,
            chapter_no,
            title,
            asset_path,
            asset_format,
            page_count,
            content_hash,
            status,
            now,
        ],
    )
    .map_err(|error| format!("更新主库书库资产失败：{error}"))?;
    if let (Some(channel), Some(message)) = (channel_id, message_id) {
        conn.execute(
            "INSERT OR REPLACE INTO asset_remote_map
                (asset_path, work_id, channel_id, message_id, file_size, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![asset_path, work_id, channel, message, file_size, now],
        )
        .map_err(|error| format!("写入主库资产远端映射失败：{error}"))?;
    } else {
        let _ = conn.execute(
            "DELETE FROM asset_remote_map WHERE asset_path = ?1",
            params![asset_path],
        );
    }
    Ok(ApplyOutcome::Applied)
}

/// 在打开主库事务前下载并校验远端封面；旧 cover_thumb 也在这里解码（迁移兼容读）。
fn fetch_cover_for_entity<T: Transport>(
    engine: &mut SyncEngine<T>,
    entity: &LibraryEntity,
) -> Result<FetchedCover, String> {
    if entity.kind != "work" {
        return Ok(FetchedCover::KeepLocal);
    }
    // 合并本地封面的实体：本地已经持有该内容，不需要下载。
    if entity.local_cover.is_some() {
        return Ok(FetchedCover::KeepLocal);
    }
    match &entity.engine_cover {
        EngineCover::None | EngineCover::Cleared => Ok(FetchedCover::KeepLocal),
        EngineCover::Declared { sha256, .. } => Err(format!(
            "封面资源缺失（仅声明 cover_sha256={sha256}）"
        )),
        EngineCover::LegacyDataUrl(data_url) => {
            let Some((mime, bytes)) = decode_cover(data_url) else {
                return Err("旧 cover_thumb data URL 无法解析".to_string());
            };
            if bytes.is_empty() {
                return Err("旧 cover_thumb 内容为空".to_string());
            }
            let content_hash = sha256_hex(&bytes);
            Ok(FetchedCover::Bytes {
                bytes,
                mime,
                content_hash,
            })
        }
        EngineCover::Resource {
            resource,
            expected_sha256,
        } => {
            let bytes = engine
                .fetch_resource(resource)
                .map_err(|error| format!("下载封面资源失败：{error}"))?;
            if bytes.is_empty() {
                return Err("封面资源内容为空".to_string());
            }
            let actual = sha256_hex(&bytes);
            if let Some(expected) = expected_sha256.as_deref() {
                if !expected.is_empty() && expected != actual {
                    return Err(format!(
                        "封面资源 sha256 不一致：期望 {expected}，实际 {actual}"
                    ));
                }
            }
            if let Some(resource_sha) = resource.sha256.as_deref() {
                if resource_sha != actual {
                    return Err(format!(
                        "封面资源 sha256 不一致：期望 {resource_sha}，实际 {actual}"
                    ));
                }
            }
            let mime = resource
                .mime
                .clone()
                .or_else(|| field_str(&entity.fields, "cover_mime"))
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "image/jpeg".to_string());
            Ok(FetchedCover::Bytes {
                bytes,
                mime,
                content_hash: actual,
            })
        }
    }
}

fn apply_remote_entity<T: Transport>(
    engine: &mut SyncEngine<T>,
    conn: &Connection,
    app_data: &Path,
    entity: &LibraryEntity,
    engine_keys: &HashSet<String>,
) -> Result<ApplyOutcome, String> {
    // 先取封面（网络 I/O 不放进主库事务）；失败时整条 work 延迟，保留旧封面、不删 work。
    let fetched_cover = match fetch_cover_for_entity(engine, entity) {
        Ok(cover) => cover,
        Err(reason) => return Ok(ApplyOutcome::CoverDeferred(reason)),
    };
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("开启书库落库事务失败：{error}"))?;
    let outcome = match entity.kind.as_str() {
        "work" => apply_remote_work(&tx, app_data, entity, fetched_cover, engine_keys)?,
        "asset" => apply_remote_asset(&tx, entity, engine_keys)?,
        _ => apply_remote_unit(&tx, entity, engine_keys)?,
    };
    if matches!(outcome, ApplyOutcome::Applied) {
        tx.commit()
            .map_err(|error| format!("提交书库落库事务失败：{error}"))?;
    }
    Ok(outcome)
}

fn delete_remote_entity(conn: &Connection, key: &str) -> Result<(), String> {
    let now = store::now_ms();
    let Some((kind, id)) = mapping_main_id(conn, key)? else {
        return Ok(());
    };
    // 映射 kind 决定目标表；"unit"/"asset" 只做历史遗留回退，绝不能因为 id 数值碰巧
    // 和 works 表里的某行相同就误删作品。
    let mut target_kind = kind.as_str();
    if target_kind == "unit"
        && !row_exists(conn, "volumes", id)?
        && row_exists(conn, "assets", id)?
    {
        target_kind = "asset";
    } else if target_kind == "asset"
        && !row_exists(conn, "assets", id)?
        && row_exists(conn, "volumes", id)?
    {
        target_kind = "unit";
    }
    if target_kind == "work" {
        conn.execute(
            "UPDATE works SET deleted_at = COALESCE(deleted_at, ?2), updated_at = ?2 WHERE id = ?1",
            params![id, now],
        )
        .map_err(|error| format!("标记主库书库作品删除失败：{error}"))?;
        conn.execute(
            "UPDATE volumes SET deleted_at = COALESCE(deleted_at, ?2), updated_at = ?2
             WHERE work_id = ?1",
            params![id, now],
        )
        .map_err(|error| format!("级联标记主库书库卷删除失败：{error}"))?;
        conn.execute(
            "UPDATE assets SET deleted_at = COALESCE(deleted_at, ?2), updated_at = ?2
             WHERE work_id = ?1",
            params![id, now],
        )
        .map_err(|error| format!("级联标记主库书库资产删除失败：{error}"))?;
    } else if target_kind == "unit" {
        conn.execute(
            "UPDATE volumes SET deleted_at = COALESCE(deleted_at, ?2), updated_at = ?2 WHERE id = ?1",
            params![id, now],
        )
        .map_err(|error| format!("标记主库书库卷删除失败：{error}"))?;
    } else {
        conn.execute(
            "UPDATE assets SET deleted_at = COALESCE(deleted_at, ?2), updated_at = ?2 WHERE id = ?1",
            params![id, now],
        )
        .map_err(|error| format!("标记主库书库资产删除失败：{error}"))?;
    }
    Ok(())
}

fn delete_remote_key(conn: &Connection, key: &str) -> Result<(), String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("开启书库删除事务失败：{error}"))?;
    delete_remote_entity(&tx, key)?;
    tx.commit()
        .map_err(|error| format!("提交书库删除事务失败：{error}"))
}

fn delete_op_for_key(
    conn: &Connection,
    engine_state: &LibraryState,
    key: &str,
) -> Result<&'static str, String> {
    if let Some(entity) = engine_state.entities.get(key) {
        if entity.kind == "unit" || entity.kind == "asset" {
            return Ok("unit.delete");
        }
        return Ok("work.delete");
    }
    if let Some((kind, _)) = mapping_main_id(conn, key)? {
        if kind != "work" {
            return Ok("unit.delete");
        }
    }
    Ok("work.delete")
}

fn build_next_baseline(
    final_main: &LibraryState,
    final_engine: &LibraryState,
    old: &HashMap<String, (String, String)>,
    skipped: &HashSet<String>,
) -> HashMap<String, (String, String)> {
    let mut out: HashMap<String, (String, String)> = HashMap::new();
    for (key, main_entity) in &final_main.entities {
        if is_test_key(key) || skipped.contains(key) {
            continue;
        }
        if let Some(engine_entity) = final_engine.entities.get(key) {
            let main_hash = entity_hash(main_entity);
            let engine_hash = entity_hash(engine_entity);
            if main_hash == engine_hash {
                out.insert(key.clone(), (main_hash, engine_hash));
            } else if let Some(base) = old.get(key) {
                out.insert(key.clone(), base.clone());
            }
        }
    }
    for key in skipped {
        if let Some(base) = old.get(key) {
            out.insert(key.clone(), base.clone());
        }
    }
    for (key, base) in old {
        if out.contains_key(key) {
            continue;
        }
        let in_main = final_main.entities.contains_key(key);
        let in_engine = final_engine.entities.contains_key(key);
        if in_main != in_engine {
            out.insert(key.clone(), base.clone());
        }
    }
    out
}

/// 把主线真实书库与 v5 library 域对账。返回本次变更统计。
///
/// 读主库失败/不完整时返回 `Ok(report)` 且 `skipped=true`：不提交删除、不推进基线。
pub fn bridge_library<T: Transport>(
    engine: &mut SyncEngine<T>,
    main_db_path: &Path,
) -> Result<LibraryBridgeReport, String> {
    let conn = match store::open_db(main_db_path) {
        Ok(conn) => conn,
        Err(error) => {
            return Ok(skipped_report(format!(
                "打开主库书库桥接数据库失败：{error}"
            )))
        }
    };
    if let Err(error) = ensure_schema(&conn) {
        return Ok(skipped_report(error));
    }
    let app_data = main_db_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let baseline = match load_baseline(&conn) {
        Ok(baseline) => baseline,
        Err(error) => return Ok(skipped_report(error)),
    };
    let main = match read_main_state_with_conn(&conn) {
        Ok(state) => state,
        Err(error) => return Ok(skipped_report(format!("读取主库书库状态失败：{error}"))),
    };
    let engine_value = match engine.export_domain_state("library") {
        Ok(value) => value,
        Err(error) => {
            return Ok(skipped_report(format!("导出 v5 library 状态失败：{error}")))
        }
    };
    let engine_state = parse_engine_state(&engine_value);
    let engine_keys: HashSet<String> = engine_state.entities.keys().cloned().collect();

    let mut report = LibraryBridgeReport::default();
    let mut local_upserts: Vec<LibraryEntity> = Vec::new();
    let mut local_deletes: Vec<String> = Vec::new();
    let mut remote_upserts: Vec<LibraryEntity> = Vec::new();
    let mut remote_deletes: Vec<String> = Vec::new();

    let keys: BTreeSet<String> = main
        .entities
        .keys()
        .chain(engine_state.entities.keys())
        .chain(baseline.keys())
        .chain(engine_state.tombstones.iter())
        .cloned()
        .collect();
    for key in keys {
        if is_test_key(&key) {
            continue;
        }
        let main_entity = main.entities.get(&key);
        let engine_entity = engine_state.entities.get(&key);
        let base = baseline.get(&key);
        if engine_state.tombstones.contains(&key) {
            if main_entity.is_some() {
                remote_deletes.push(key);
            }
            continue;
        }
        if main.unresolved_parent.contains(&key) {
            // 父 work 不健康/已删：这条先跳过，绝不因为主库读不到就推导删除。
            continue;
        }
        match (main_entity, engine_entity) {
            (Some(main_e), Some(engine_e)) => {
                let main_hash = entity_hash(main_e);
                let engine_hash = entity_hash(engine_e);
                let queue_remote = |engine_e: &LibraryEntity,
                                        remote_upserts: &mut Vec<LibraryEntity>,
                                        local_upserts: &mut Vec<LibraryEntity>| {
                    let (planned, merged) = plan_remote_work(Some(main_e), engine_e);
                    remote_upserts.push(planned);
                    if let Some(merged) = merged {
                        local_upserts.push(merged);
                    }
                };
                if let Some((base_main, base_engine)) = base {
                    let main_changed = &main_hash != base_main;
                    let engine_changed = &engine_hash != base_engine;
                    if main_changed && !engine_changed {
                        local_upserts.push(main_e.clone());
                    } else if engine_changed && !main_changed {
                        queue_remote(engine_e, &mut remote_upserts, &mut local_upserts);
                    } else if main_changed && engine_changed && main_hash != engine_hash {
                        // schema 1→2 升级时旧基线 hash 与两侧新 hash 都不同，会误判成“两边都改”。
                        // 若本地没有封面而 engine 有封面，按“空封面不覆盖”让远端封面落地，
                        // 避免升级首轮把 engine 里唯一一份旧封面清掉。
                        let keep_engine_cover = main_e.kind == "work"
                            && matches!(work_cover_fp(main_e), CoverFp::None)
                            && !matches!(work_cover_fp(engine_e), CoverFp::None);
                        if keep_engine_cover {
                            queue_remote(engine_e, &mut remote_upserts, &mut local_upserts);
                        } else {
                            report.conflicts += 1;
                            local_upserts.push(main_e.clone());
                        }
                    } else if main_hash == engine_hash && needs_cover_migration(main_e, engine_e) {
                        // 旧 cover_thumb / 缺 v5.1 字段的同内容实体：迁移成 cover resource。
                        local_upserts.push(main_e.clone());
                    }
                } else if main_hash != engine_hash {
                    // 首次接入：engine 已有实体优先，回写主库（封面缺失时保留本地并回推合并结果）。
                    queue_remote(engine_e, &mut remote_upserts, &mut local_upserts);
                } else if needs_cover_migration(main_e, engine_e) {
                    local_upserts.push(main_e.clone());
                }
            }
            (Some(main_e), None) => {
                // 引擎丢失/重置（非墓碑）或首次接入：重新提交本地状态，绝不删本地。
                local_upserts.push(main_e.clone());
            }
            (None, Some(engine_e)) => {
                if main.deleted_keys.contains(&key) {
                    local_deletes.push(key);
                } else if base.is_some() {
                    local_deletes.push(key);
                } else if engine_e.kind == "work" {
                    let (planned, merged) = plan_remote_work(None, engine_e);
                    remote_upserts.push(planned);
                    if let Some(merged) = merged {
                        local_upserts.push(merged);
                    }
                } else {
                    remote_upserts.push(engine_e.clone());
                }
            }
            (None, None) => {}
        }
    }

    // ── 解析本地封面资源（缓存命中直接复用；内容变化才上传）────────
    let mut skipped_keys: HashSet<String> = HashSet::new();
    let mut duplicate_keys: Vec<String> = Vec::new();
    let mut first_error: Option<String> = None;
    let mut cover_resources: HashMap<String, ResourceRef> = HashMap::new();
    let mut prepared_local_upserts: Vec<LibraryEntity> = Vec::with_capacity(local_upserts.len());
    for mut entity in local_upserts {
        if entity.kind == "work" {
            if let Some(cover) = entity.local_cover.clone() {
                match resolve_local_cover_resource(engine, &conn, &cover) {
                    Ok(resource) => {
                        if let Some(object) = entity.fields.as_object_mut() {
                            apply_cover_fields(object, Some(&cover));
                        }
                        entity.resources = vec![resource.clone()];
                        cover_resources.insert(entity.key.clone(), resource);
                    }
                    Err(reason) => {
                        // 上传失败：整条 work 本轮跳过（不提交半成品，也不推进基线），下一轮重试。
                        skipped_keys.insert(entity.key.clone());
                        first_error.get_or_insert(format!(
                            "书库作品 {} 的封面资源上传失败，跳过本轮：{reason}",
                            entity.key
                        ));
                        continue;
                    }
                }
            } else {
                if let Some(object) = entity.fields.as_object_mut() {
                    apply_cover_fields(object, None);
                }
                entity.resources = Vec::new();
            }
        }
        prepared_local_upserts.push(entity);
    }
    local_upserts = prepared_local_upserts;
    // 合并了本地封面的远端实体复用同一份 cover 资源引用（apply 时本地已持有该内容，无需下载）。
    for entity in &mut remote_upserts {
        if entity.kind == "work" && entity.local_cover.is_some() {
            if let Some(resource) = cover_resources.get(&entity.key).cloned() {
                let local_cover = entity.local_cover.clone();
                if let Some(object) = entity.fields.as_object_mut() {
                    apply_cover_fields(object, local_cover.as_ref());
                }
                entity.resources = vec![resource];
            }
        }
    }
    if !skipped_keys.is_empty() {
        remote_upserts.retain(|entity| !skipped_keys.contains(&entity.key));
    }

    remote_upserts.sort_by_key(|entity| {
        let rank = match entity.kind.as_str() {
            "work" => 0,
            "unit" => 1,
            _ => 2,
        };
        (rank, entity.key.clone())
    });

    for entity in &remote_upserts {
        match apply_remote_entity(engine, &conn, &app_data, entity, &engine_keys) {
            Ok(ApplyOutcome::Applied) => report.remote_upserts += 1,
            Ok(ApplyOutcome::CoverDeferred(reason)) => {
                skipped_keys.insert(entity.key.clone());
                first_error.get_or_insert(format!(
                    "书库实体 {} 封面资源下载失败，保留旧封面：{reason}",
                    entity.key
                ));
            }
            Ok(ApplyOutcome::MissingParent) => {
                skipped_keys.insert(entity.key.clone());
                first_error.get_or_insert(format!(
                    "书库实体 {} 的父作品尚未落库，跳过",
                    entity.key
                ));
            }
            Ok(ApplyOutcome::Invalid(reason)) => {
                skipped_keys.insert(entity.key.clone());
                first_error.get_or_insert(reason);
            }
            Ok(ApplyOutcome::DuplicateKey) => {
                // 同一自然业务行已由另一个仍在 engine 的 key 表示：删除重复 key 的实体。
                duplicate_keys.push(entity.key.clone());
            }
            Err(error) => {
                skipped_keys.insert(entity.key.clone());
                first_error.get_or_insert(error);
            }
        }
    }
    for key in &remote_deletes {
        match delete_remote_key(&conn, key) {
            Ok(()) => report.remote_deletes += 1,
            Err(error) => {
                skipped_keys.insert(key.clone());
                first_error.get_or_insert(error);
            }
        }
    }
    local_deletes.extend(duplicate_keys);

    // 远端落库后重新读主库：用于过滤掉映射已被自然键采纳的旧 key，并作为最终基线依据。
    let main_after_remote = match read_main_state_with_conn(&conn) {
        Ok(state) => state,
        Err(error) => {
            report.error = Some(format!("读取主库书库状态失败：{error}"));
            report.skipped = true;
            return Ok(report);
        }
    };
    local_upserts.retain(|entity| {
        !skipped_keys.contains(&entity.key) && main_after_remote.entities.contains_key(&entity.key)
    });
    local_deletes.retain(|key| !skipped_keys.contains(key));

    if !local_deletes.is_empty() {
        let mut drafts = Vec::new();
        for key in &local_deletes {
            let op = delete_op_for_key(&conn, &engine_state, key)?;
            drafts.push(TaskDraft {
                key: key.clone(),
                op: op.to_string(),
                fields: Value::Object(Map::new()),
                resources: Vec::new(),
            });
        }
        if let Err(error) = engine.submit_local_change("library", drafts) {
            report.error = Some(format!("提交本地书库删除到 v5 失败：{error}"));
            report.skipped = true;
            eprintln!("wenman: v5 书库桥：{}", report.error.as_deref().unwrap_or(""));
            // 提交失败：不更新基线（保留旧基线，下一轮重试）。
            return Ok(report);
        }
        report.local_deletes = local_deletes.len();
    }
    if !local_upserts.is_empty() {
        let drafts: Vec<TaskDraft> = local_upserts
            .iter()
            .map(|entity| TaskDraft {
                key: entity.key.clone(),
                op: if entity.kind == "unit" || entity.kind == "asset" {
                    "unit.put".to_string()
                } else {
                    "work.put".to_string()
                },
                fields: entity.fields.clone(),
                resources: if entity.kind == "work" {
                    entity.resources.clone()
                } else {
                    Vec::new()
                },
            })
            .collect();
        if let Err(error) = engine.submit_local_change("library", drafts) {
            report.error = Some(format!("提交本地书库到 v5 失败：{error}"));
            report.skipped = true;
            eprintln!("wenman: v5 书库桥：{}", report.error.as_deref().unwrap_or(""));
            return Ok(report);
        }
        report.local_upserts = local_upserts.len();
    }

    let final_engine_value = match engine.export_domain_state("library") {
        Ok(value) => value,
        Err(error) => {
            report.error = Some(format!("导出 v5 library 状态失败：{error}"));
            report.skipped = true;
            return Ok(report);
        }
    };
    let final_engine = parse_engine_state(&final_engine_value);
    let new_baseline =
        build_next_baseline(&main_after_remote, &final_engine, &baseline, &skipped_keys);
    if let Err(error) = store_baseline(&conn, &new_baseline) {
        report.error = Some(error);
        report.skipped = true;
        return Ok(report);
    }
    report.baseline_rows = new_baseline.len();
    if let Some(error) = first_error {
        report.error = Some(error);
    }
    report.skipped = report.skipped || !skipped_keys.is_empty() || report.error.is_some();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wenman_sync_v5::model::now_ms;
    use wenman_sync_v5::Transport;
    use wenman_sync_v5::{LibraryDomainAdapter, MemoryTransport, SyncEngine};

    fn temp_db(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wenman-v5-library-bridge-{}-{}-{}",
            name,
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("wenman.db")
    }

    fn seed_library(path: &Path) {
        let dir = path.parent().unwrap();
        let cover_dir = dir.join("covers").join("1");
        std::fs::create_dir_all(&cover_dir).unwrap();
        let cover_path = cover_dir.join("cover.jpg");
        std::fs::write(&cover_path, b"fake-jpeg-bytes").unwrap();
        let conn = store::open_db(path).unwrap();
        conn.execute(
            "INSERT INTO works (id, work_type, title, author, cover_path, status,
                metadata_json, metadata_source, ambient_color, created_at, updated_at)
             VALUES (1, 'manga', 'work one', 'author one', ?1, 'active',
                '{\"description\":\"desc\"}', 'manual', NULL, 1, 1)",
            params![cover_path.to_string_lossy().to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO volumes (id, work_id, volume_no, title, page_count, completeness,
                chapter_count, expected_chapter_count, created_at, updated_at)
             VALUES (10, 1, 1, 'volume one', 20, 'complete', 0, 2, 1, 1)",
            [],
        )
        .unwrap();
    }

    fn make_engine(transport: &MemoryTransport, name: &str) -> SyncEngine<MemoryTransport> {
        let mut engine = SyncEngine::open_in_memory(transport.clone(), name, "test").unwrap();
        engine.register_domain(Box::new(LibraryDomainAdapter)).unwrap();
        engine.onboard(now_ms()).unwrap();
        engine
    }

    fn baseline_rows(path: &Path) -> i64 {
        store::open_db(path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM sync_v5_library_bridge", [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    fn cover_resource_rows(path: &Path) -> i64 {
        store::open_db(path)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM sync_v5_library_cover_resource",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn engine_work_key(engine: &mut SyncEngine<MemoryTransport>, title: &str) -> String {
        let state = engine.export_domain_state("library").unwrap();
        state["entities"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["data"]["title"].as_str() == Some(title))
            .and_then(|item| item["key"].as_str().map(str::to_string))
            .unwrap_or_else(|| panic!("找不到作品 {title}"))
    }

    fn engine_work_cover_resource(
        engine: &mut SyncEngine<MemoryTransport>,
        key: &str,
    ) -> Option<ResourceRef> {
        let state = engine.export_domain_state("library").unwrap();
        let item = state["entities"]
            .as_array()?
            .iter()
            .find(|item| item["key"].as_str() == Some(key))?;
        let resources: Vec<ResourceRef> =
            serde_json::from_value(item["data"]["resources"].clone()).ok()?;
        resources.into_iter().find(|resource| resource.role == "cover")
    }

    fn media_message_count(
        transport: &MemoryTransport,
        engine: &mut SyncEngine<MemoryTransport>,
    ) -> usize {
        engine
            .media_channel()
            .unwrap()
            .map(|channel| transport.channel_message_count(&channel))
            .unwrap_or(0)
    }

    #[test]
    fn real_library_bridge_round_trips_and_delete() {
        let db_a = temp_db("a");
        let db_b = temp_db("b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_library(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");

        let r1 = bridge_library(&mut a, &db_a).unwrap();
        assert_eq!(r1.local_upserts, 2);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let r2 = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!(r2.remote_upserts, 2);
        let conn_b = store::open_db(&db_b).unwrap();
        let title: Option<String> = conn_b
            .query_row("SELECT title FROM works WHERE title = 'work one'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(title.as_deref(), Some("work one"));
        let volumes: i64 = conn_b
            .query_row("SELECT COUNT(*) FROM volumes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(volumes, 1);
        drop(conn_b);
        assert!(
            dir_b.join("covers/1/cover.jpg").is_file() || dir_b.join("covers/2/cover.jpg").is_file()
        );

        store::open_db(&db_a)
            .unwrap()
            .execute("UPDATE works SET title = 'work two' WHERE id = 1", [])
            .unwrap();
        let r3 = bridge_library(&mut a, &db_a).unwrap();
        assert_eq!(r3.local_upserts, 1);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let r4 = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!(r4.remote_upserts, 1);
        let title_b: Option<String> = store::open_db(&db_b)
            .unwrap()
            .query_row("SELECT title FROM works WHERE title = 'work two'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(title_b.as_deref(), Some("work two"));

        store::open_db(&db_b)
            .unwrap()
            .execute("UPDATE volumes SET deleted_at = 999 WHERE work_id = 1", [])
            .unwrap();
        let r5 = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!(r5.local_deletes, 1);
        b.tick(now_ms()).unwrap();
        a.tick(now_ms()).unwrap();
        let r6 = bridge_library(&mut a, &db_a).unwrap();
        assert_eq!(r6.remote_deletes, 1);
        let deleted: Option<i64> = store::open_db(&db_a)
            .unwrap()
            .query_row("SELECT deleted_at FROM volumes WHERE work_id = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(deleted.is_some());

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn library_read_failure_does_not_delete() {
        let db_a = temp_db("read-fail-a");
        let db_b = temp_db("read-fail-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_library(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        bridge_library(&mut a, &db_a).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        bridge_library(&mut b, &db_b).unwrap();
        assert_eq!(baseline_rows(&db_a), 2);

        let before = baseline_rows(&db_a);
        // 模拟主库表读不出来（旧库缺表/损坏）：不能把“读失败”当成“本地全删”。
        store::open_db(&db_a)
            .unwrap()
            .execute("ALTER TABLE volumes RENAME TO volumes_bak", [])
            .unwrap();
        let report = bridge_library(&mut a, &db_a).unwrap();
        assert!(report.skipped);
        assert!(report.error.is_some());
        assert_eq!(report.local_upserts, 0);
        assert_eq!(report.local_deletes, 0);
        assert_eq!(report.remote_deletes, 0);
        // 表被改名后 store::open_db 本身会失败，用底层连接确认基线没有被清掉/推进。
        let after: i64 = Connection::open(&db_a)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM sync_v5_library_bridge", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(after, before);
        let state = a.export_domain_state("library").unwrap();
        assert!(state["tombstones"].as_array().unwrap().is_empty());
        // 表被改名后 `store::open_db` 的迁移/索引步骤也会失败，恢复时直接用底层连接。
        Connection::open(&db_a)
            .unwrap()
            .execute("ALTER TABLE volumes_bak RENAME TO volumes", [])
            .unwrap();
        // 恢复后桥接继续正常工作。
        let report = bridge_library(&mut a, &db_a).unwrap();
        assert!(!report.skipped, "err={:?}", report.error);
        assert_eq!(baseline_rows(&db_a), before);

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn library_missing_asset_remote_map_is_not_read_failure() {
        let db_a = temp_db("no-remote-map-a");
        let db_b = temp_db("no-remote-map-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_library(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        bridge_library(&mut a, &db_a).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        bridge_library(&mut b, &db_b).unwrap();

        // Android 旧库没有 asset_remote_map：这是正常状态（没有远端映射），不是读失败。
        store::open_db(&db_b)
            .unwrap()
            .execute("DROP TABLE asset_remote_map", [])
            .unwrap();
        let report = bridge_library(&mut b, &db_b).unwrap();
        assert!(!report.skipped, "err={:?}", report.error);
        assert_eq!(report.local_deletes, 0);
        assert_eq!(report.baseline_rows, 2);

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn library_parent_missing_is_not_counted_until_parent_arrives() {
        let db_a = temp_db("parent-a");
        let db_b = temp_db("parent-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "source");
        let mut b = make_engine(&transport, "target");

        // 父 work 还没到，只有子卷实体。
        a.submit_local_change(
            "library",
            vec![TaskDraft {
                key: "u-child".to_string(),
                op: "unit.put".to_string(),
                fields: json!({
                    "kind": "unit",
                    "work": "w-parent",
                    "volume_no": 1,
                    "title": "child volume",
                    "page_count": 10,
                }),
                resources: Vec::new(),
            }],
        )
        .unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let report = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!(report.remote_upserts, 0, "父 work 缺失时不能计数");
        assert!(report.skipped);
        assert_eq!(report.baseline_rows, 0);
        let volumes: i64 = store::open_db(&db_b)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM volumes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(volumes, 0);
        // 再对一轮仍然不重复计数/推进基线。
        let report = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!(report.remote_upserts, 0);
        assert_eq!(report.baseline_rows, 0);

        // 父 work 到达后，同一轮里 works 先落库、卷再应用并计入 remote_upserts。
        a.submit_local_change(
            "library",
            vec![TaskDraft {
                key: "w-parent".to_string(),
                op: "work.put".to_string(),
                fields: json!({
                    "kind": "work",
                    "work_type": "manga",
                    "title": "parent work",
                    "author": "someone",
                    "status": "active",
                }),
                resources: Vec::new(),
            }],
        )
        .unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let report = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!(
            report.remote_upserts, 2,
            "skipped={} err={:?}",
            report.skipped, report.error
        );
        assert!(!report.skipped, "err={:?}", report.error);
        let conn_b = store::open_db(&db_b).unwrap();
        let works: i64 = conn_b
            .query_row("SELECT COUNT(*) FROM works", [], |row| row.get(0))
            .unwrap();
        let volumes: i64 = conn_b
            .query_row("SELECT COUNT(*) FROM volumes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(works, 1);
        assert_eq!(volumes, 1);
        assert_eq!(report.baseline_rows, 2);

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn library_natural_key_adopts_existing_volume_and_work() {
        let db_a = temp_db("natural-a");
        let db_b = temp_db("natural-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_library(&db_a);
        // 目标端已经有一份同自然键的本地书库（旧 v4 数据），但没有任何 v5 映射。
        seed_library(&db_b);
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        bridge_library(&mut a, &db_a).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let report = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!(report.remote_upserts, 2);
        assert!(!report.skipped, "err={:?}", report.error);
        let conn_b = store::open_db(&db_b).unwrap();
        let works: i64 = conn_b
            .query_row("SELECT COUNT(*) FROM works", [], |row| row.get(0))
            .unwrap();
        let volumes: i64 = conn_b
            .query_row("SELECT COUNT(*) FROM volumes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(works, 1, "自然键匹配已有作品，不新增重复书");
        assert_eq!(volumes, 1, "按 (work_id, volume_no) 复用已有卷");
        // 映射被采纳到远端 key 上，且下一轮不再重复 upsert。
        let map_count: i64 = conn_b
            .query_row("SELECT COUNT(*) FROM sync_v5_library_map", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(map_count, 2);
        drop(conn_b);
        let report = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!(report.remote_upserts, 0);
        assert_eq!(report.local_upserts, 0);
        assert_eq!(report.baseline_rows, 2);

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn library_remote_without_cover_keeps_local_cover_and_converges() {
        let db_a = temp_db("cover-a");
        let db_b = temp_db("cover-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_library(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        bridge_library(&mut a, &db_a).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!(rb.remote_upserts, 2);
        let conn_b = store::open_db(&db_b).unwrap();
        let cover_b: Option<String> = conn_b
            .query_row("SELECT cover_path FROM works WHERE id = 1", [], |row| row.get(0))
            .unwrap();
        let cover_b = cover_b.expect("B 应写到封面文件");
        assert!(Path::new(&cover_b).is_file());
        drop(conn_b);

        // A 清掉本地封面并改标题；B 的本地封面不能被远端空封面清掉。
        {
            let conn_a = store::open_db(&db_a).unwrap();
            conn_a
                .execute("UPDATE works SET cover_path = NULL, title = 'work new' WHERE id = 1", [])
                .unwrap();
            let cover_file = dir_a.join("covers/1/cover.jpg");
            let _ = std::fs::remove_file(cover_file);
        }
        assert_eq!(bridge_library(&mut a, &db_a).unwrap().local_upserts, 1);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!(rb.remote_upserts, 1);
        // 合并结果（远端字段 + 本地封面）会回推给引擎，保证下一轮能收敛。
        assert_eq!(rb.local_upserts, 1);
        let conn_b = store::open_db(&db_b).unwrap();
        let (title_b, cover_path_b): (String, Option<String>) = conn_b
            .query_row("SELECT title, cover_path FROM works WHERE id = 1", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(title_b, "work new");
        assert_eq!(cover_path_b.as_deref(), Some(cover_b.as_str()));
        assert!(Path::new(&cover_b).is_file(), "远端无封面时不能删本地封面文件");
        drop(conn_b);

        // B 把合并结果发给 A；A 收到 B 回推的带封面 work 后，应恢复封面。
        b.tick(now_ms()).unwrap();
        a.tick(now_ms()).unwrap();
        let ra = bridge_library(&mut a, &db_a).unwrap();
        assert_eq!(ra.remote_upserts, 1);
        let cover_a: Option<String> = store::open_db(&db_a)
            .unwrap()
            .query_row("SELECT cover_path FROM works WHERE id = 1", [], |row| row.get(0))
            .unwrap();
        assert!(cover_a.map(|path| Path::new(&path).is_file()).unwrap_or(false));

        // 下一轮收敛：两侧一致，不再重复 remote upsert。
        let rb = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!(rb.remote_upserts, 0, "err={:?}", rb.error);
        assert_eq!(rb.local_upserts, 0);
        assert_eq!(rb.baseline_rows, 2);

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn library_cover_cache_avoids_rereading_unchanged_file() {
        let db_a = temp_db("cover-cache-a");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        seed_library(&db_a);
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        assert_eq!(bridge_library(&mut a, &db_a).unwrap().local_upserts, 2);
        let cache_row = |db: &Path| -> (i64, String) {
            store::open_db(db)
                .unwrap()
                .query_row(
                    "SELECT COUNT(*), MIN(content_hash) FROM sync_v5_library_cover_cache",
                    [],
                    |row| Ok((row.get(0)?, row.get::<_, Option<String>>(1)?.unwrap_or_default())),
                )
                .unwrap()
        };
        let (count1, hash1) = cache_row(&db_a);
        assert_eq!(count1, 1);
        assert_eq!(hash1, sha256_hex(b"fake-jpeg-bytes"));
        // 第二轮不读文件、不产生 upsert。
        let report = bridge_library(&mut a, &db_a).unwrap();
        assert_eq!(report.local_upserts, 0);
        assert!(!report.skipped);
        let (count2, hash2) = cache_row(&db_a);
        assert_eq!(count2, 1);
        assert_eq!(hash2, hash1);

        // 封面内容变化（size 变化必然 cache miss）→ 产生一次 local upsert，缓存更新。
        let cover_file = dir_a.join("covers/1/cover.jpg");
        std::fs::write(&cover_file, b"new-cover-bytes-longer").unwrap();
        let report = bridge_library(&mut a, &db_a).unwrap();
        assert_eq!(report.local_upserts, 1, "work 封面变了，应重新提交 work");
        let (count3, hash3) = cache_row(&db_a);
        assert_eq!(count3, 1);
        assert_eq!(hash3, sha256_hex(b"new-cover-bytes-longer"));
        assert_ne!(hash3, hash1);

        let _ = std::fs::remove_dir_all(dir_a);
    }

    #[test]
    fn library_cover_resource_uploaded_fetched_and_reused() {
        let db_a = temp_db("cover-res-a");
        let db_b = temp_db("cover-res-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_library(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        let sha1 = sha256_hex(b"fake-jpeg-bytes");

        assert_eq!(bridge_library(&mut a, &db_a).unwrap().local_upserts, 2);
        let work_key = engine_work_key(&mut a, "work one");
        // 1) work fields 不再带全尺寸 cover_thumb；改为 cover resource + 元信息字段。
        let state = a.export_domain_state("library").unwrap();
        let work = state["entities"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["key"] == work_key.as_str())
            .unwrap()
            .clone();
        assert!(
            work["data"]["cover_thumb"].is_null(),
            "work fields 不应再放全尺寸 cover_thumb：{}",
            work["data"]
        );
        assert_eq!(work["data"]["cover_sha256"].as_str(), Some(sha1.as_str()));
        assert_eq!(
            work["data"]["cover_size"].as_i64(),
            Some(b"fake-jpeg-bytes".len() as i64)
        );
        assert_eq!(work["data"]["cover_mime"].as_str(), Some("image/jpeg"));
        let cover_res = engine_work_cover_resource(&mut a, &work_key).expect("应带 role=cover 资源");
        assert_eq!(cover_res.role, "cover");
        assert_eq!(cover_res.sha256.as_deref(), Some(sha1.as_str()));
        assert_eq!(cover_res.size, b"fake-jpeg-bytes".len() as u64);
        assert_eq!(cover_resource_rows(&db_a), 1);
        assert_eq!(media_message_count(&transport, &mut a), 1, "首次应上传 1 个 cover 资源");

        // 2) 新设备按资源引用下载并校验后写本地 covers。
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!(rb.remote_upserts, 2);
        assert!(!rb.skipped, "err={:?}", rb.error);
        let cover_b: Option<String> = store::open_db(&db_b)
            .unwrap()
            .query_row("SELECT cover_path FROM works WHERE id = 1", [], |row| row.get(0))
            .unwrap();
        let cover_b = cover_b.expect("B 应落本地封面文件");
        assert_eq!(std::fs::read(&cover_b).unwrap(), b"fake-jpeg-bytes");
        assert_eq!(baseline_rows(&db_b), 2);

        // 3) 再对一轮：不上传、不下载、不产生 upsert；缓存复用。
        let ra = bridge_library(&mut a, &db_a).unwrap();
        let rb = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!((ra.local_upserts, ra.remote_upserts), (0, 0));
        assert_eq!((rb.local_upserts, rb.remote_upserts), (0, 0));
        assert_eq!(media_message_count(&transport, &mut a), 1);
        assert_eq!(cover_resource_rows(&db_a), 1);

        // 4) 只改标题：cover 资源复用（不重传），B 只更新标题。
        store::open_db(&db_a)
            .unwrap()
            .execute("UPDATE works SET title = 'work retitled' WHERE id = 1", [])
            .unwrap();
        let ra = bridge_library(&mut a, &db_a).unwrap();
        assert_eq!(ra.local_upserts, 1);
        assert_eq!(
            media_message_count(&transport, &mut a),
            1,
            "封面未变不应重新上传"
        );
        assert_eq!(cover_resource_rows(&db_a), 1);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!(rb.remote_upserts, 1);
        let title_b: String = store::open_db(&db_b)
            .unwrap()
            .query_row("SELECT title FROM works WHERE id = 1", [], |row| row.get(0))
            .unwrap();
        assert_eq!(title_b, "work retitled");
        assert_eq!(std::fs::read(&cover_b).unwrap(), b"fake-jpeg-bytes");

        // 5) 换封面：新内容才上传新资源；B 拿到新封面。
        std::fs::write(
            dir_a.join("covers/1/cover.jpg"),
            b"second-cover-bytes-longer",
        )
        .unwrap();
        let ra = bridge_library(&mut a, &db_a).unwrap();
        assert_eq!(ra.local_upserts, 1);
        assert_eq!(
            media_message_count(&transport, &mut a),
            2,
            "封面内容变化应上传新资源"
        );
        assert_eq!(cover_resource_rows(&db_a), 2);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!(rb.remote_upserts, 1);
        assert_eq!(
            std::fs::read(&cover_b).unwrap(),
            b"second-cover-bytes-longer"
        );
        assert_eq!(baseline_rows(&db_b), 2);
        let ra = bridge_library(&mut a, &db_a).unwrap();
        let rb = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!((ra.local_upserts, ra.remote_upserts), (0, 0));
        assert_eq!((rb.local_upserts, rb.remote_upserts), (0, 0));

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn library_cover_fetch_failure_keeps_old_cover_and_retries() {
        let db_a = temp_db("cover-fetch-a");
        let db_b = temp_db("cover-fetch-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_library(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let mut transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        bridge_library(&mut a, &db_a).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        assert_eq!(bridge_library(&mut b, &db_b).unwrap().remote_upserts, 2);
        let work_key = engine_work_key(&mut a, "work one");
        let v1_res = engine_work_cover_resource(&mut a, &work_key).unwrap();
        let cover_b: String = store::open_db(&db_b)
            .unwrap()
            .query_row("SELECT cover_path FROM works WHERE id = 1", [], |row| row.get(0))
            .unwrap();
        assert_eq!(std::fs::read(&cover_b).unwrap(), b"fake-jpeg-bytes");
        assert_eq!(baseline_rows(&db_b), 2);

        // A 改标题 + 换封面 v2。
        store::open_db(&db_a)
            .unwrap()
            .execute("UPDATE works SET title = 'work v2' WHERE id = 1", [])
            .unwrap();
        std::fs::write(dir_a.join("covers/1/cover.jpg"), b"cover-v2-bytes").unwrap();
        let ra = bridge_library(&mut a, &db_a).unwrap();
        assert_eq!(ra.local_upserts, 1);
        let v2_res = engine_work_cover_resource(&mut a, &work_key).unwrap();
        assert_ne!(v2_res.message_id, v1_res.message_id);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();

        // 模拟 v2 资源消息丢失/下载失败：B 必须保留旧封面与旧 work，不推进基线。
        transport
            .delete_message(&v2_res.channel, v2_res.message_id)
            .unwrap();
        let before_base = baseline_rows(&db_b);
        let rb = bridge_library(&mut b, &db_b).unwrap();
        assert!(rb.skipped, "下载失败应跳过该 work");
        let error = rb.error.clone().unwrap_or_default();
        assert!(error.contains("封面"), "error={error}");
        assert_eq!(rb.remote_upserts, 0);
        assert_eq!(rb.local_upserts, 0);
        assert_eq!(baseline_rows(&db_b), before_base, "下载失败不能推进基线");
        let (title_b, deleted_b, cover_path_b): (String, Option<i64>, Option<String>) =
            store::open_db(&db_b)
                .unwrap()
                .query_row(
                    "SELECT title, deleted_at, cover_path FROM works WHERE id = 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
        assert_eq!(title_b, "work one", "下载失败时整条 work 延后，保留旧数据");
        assert_eq!(deleted_b, None, "不能删 work");
        assert_eq!(cover_path_b.as_deref(), Some(cover_b.as_str()));
        assert_eq!(std::fs::read(&cover_b).unwrap(), b"fake-jpeg-bytes");
        // engine 里的 v2 实体仍在（没被删/没被回滚成旧封面）。
        let state_b = b.export_domain_state("library").unwrap();
        assert!(state_b["entities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["key"] == work_key.as_str()));

        // A 再改成 v3（新资源可用）：B 下一轮恢复并推进基线。
        store::open_db(&db_a)
            .unwrap()
            .execute("UPDATE works SET title = 'work v3' WHERE id = 1", [])
            .unwrap();
        std::fs::write(
            dir_a.join("covers/1/cover.jpg"),
            b"cover-v3-bytes-longer",
        )
        .unwrap();
        let ra = bridge_library(&mut a, &db_a).unwrap();
        assert_eq!(ra.local_upserts, 1);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!(rb.remote_upserts, 1, "err={:?}", rb.error);
        assert!(!rb.skipped);
        let (title_b, cover_path_b): (String, Option<String>) = store::open_db(&db_b)
            .unwrap()
            .query_row(
                "SELECT title, cover_path FROM works WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(title_b, "work v3");
        assert_eq!(
            std::fs::read(cover_path_b.unwrap()).unwrap(),
            b"cover-v3-bytes-longer"
        );
        assert_eq!(baseline_rows(&db_b), 2);
        let rb = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!((rb.remote_upserts, rb.local_upserts), (0, 0));

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn library_cover_upload_failure_skips_then_retries() {
        let db_a = temp_db("cover-upload-a");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        seed_library(&db_a);
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        assert_eq!(bridge_library(&mut a, &db_a).unwrap().local_upserts, 2);
        let work_key = engine_work_key(&mut a, "work one");
        let old_sha = engine_work_cover_resource(&mut a, &work_key)
            .unwrap()
            .sha256
            .unwrap();
        assert_eq!(old_sha, sha256_hex(b"fake-jpeg-bytes"));
        assert_eq!(baseline_rows(&db_a), 2);

        // 换封面，但模拟媒体文件上传失败（send_file 失败一次）。
        std::fs::write(dir_a.join("covers/1/cover.jpg"), b"upload-fail-cover").unwrap();
        transport.fail_next_file_sends(1);
        let ra = bridge_library(&mut a, &db_a).unwrap();
        assert!(ra.skipped);
        let error = ra.error.clone().unwrap_or_default();
        assert!(error.contains("封面"), "error={error}");
        assert_eq!(ra.local_upserts, 0);
        assert_eq!(ra.remote_upserts, 0);
        assert_eq!(baseline_rows(&db_a), 2, "上传失败不能推进/清空基线");
        assert_eq!(cover_resource_rows(&db_a), 1, "失败时不应写入资源缓存");
        let still_old = engine_work_cover_resource(&mut a, &work_key).unwrap();
        assert_eq!(still_old.sha256.as_deref(), Some(old_sha.as_str()));

        // 下一轮重试成功：上传新资源、提交 work、基线前进。
        let ra = bridge_library(&mut a, &db_a).unwrap();
        assert!(!ra.skipped, "err={:?}", ra.error);
        assert_eq!(ra.local_upserts, 1);
        assert_eq!(cover_resource_rows(&db_a), 2);
        assert_eq!(baseline_rows(&db_a), 2);
        let new_res = engine_work_cover_resource(&mut a, &work_key).unwrap();
        assert_eq!(
            new_res.sha256.as_deref(),
            Some(sha256_hex(b"upload-fail-cover").as_str())
        );
        assert_eq!(media_message_count(&transport, &mut a), 2);
        let ra = bridge_library(&mut a, &db_a).unwrap();
        assert_eq!((ra.local_upserts, ra.remote_upserts), (0, 0));

        let _ = std::fs::remove_dir_all(dir_a);
    }

    #[test]
    fn library_legacy_cover_thumb_is_read_and_migrated() {
        let db_b = temp_db("legacy-cover-b");
        let dir_b = db_b.parent().unwrap().to_path_buf();
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "legacy-source");
        let mut b = make_engine(&transport, "new-device");
        let bytes = b"legacy-cover-bytes";
        let data_url = format!(
            "data:image/jpeg;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        );
        // 旧 v5 实体：全尺寸 cover_thumb 在 fields，没有 resources/cover_sha256。
        a.submit_local_change(
            "library",
            vec![TaskDraft {
                key: "w-legacy".to_string(),
                op: "work.put".to_string(),
                fields: json!({
                    "kind": "work",
                    "work_type": "manga",
                    "title": "legacy work",
                    "author": "legacy author",
                    "status": "active",
                    "metadata_json": null,
                    "metadata_source": null,
                    "mangadex_id": null,
                    "ambient_color": null,
                    "cover_thumb": data_url,
                }),
                resources: Vec::new(),
            }],
        )
        .unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();

        // 第一轮：旧 cover_thumb 兼容读 → 解码写本地封面；hash 用解码后的内容指纹收敛。
        let rb = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!(rb.remote_upserts, 1, "err={:?}", rb.error);
        let cover_b: Option<String> = store::open_db(&db_b)
            .unwrap()
            .query_row(
                "SELECT cover_path FROM works WHERE title = 'legacy work'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let cover_b = cover_b.expect("旧 cover_thumb 应写出本地封面");
        assert_eq!(std::fs::read(&cover_b).unwrap(), bytes);
        assert_eq!(baseline_rows(&db_b), 1);

        // 第二轮：检测到旧实体 + 本地同内容封面 → 迁移成 cover resource 并清掉全尺寸 cover_thumb。
        let rb = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!(rb.local_upserts, 1, "err={:?}", rb.error);
        assert_eq!(cover_resource_rows(&db_b), 1);
        assert_eq!(media_message_count(&transport, &mut b), 1);
        let state = b.export_domain_state("library").unwrap();
        let work = state["entities"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["key"] == "w-legacy")
            .unwrap()
            .clone();
        assert!(
            work["data"]["cover_thumb"].is_null(),
            "迁移后旧全尺寸 cover_thumb 应被清掉：{}",
            work["data"]
        );
        assert_eq!(
            work["data"]["cover_sha256"].as_str(),
            Some(sha256_hex(bytes).as_str())
        );
        let cover_res = engine_work_cover_resource(&mut b, "w-legacy").expect("迁移后应有 cover 资源");
        assert_eq!(cover_res.sha256.as_deref(), Some(sha256_hex(bytes).as_str()));
        assert_eq!(baseline_rows(&db_b), 1);

        // 第三轮稳定，不再重复上传/提交。
        let rb = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!((rb.local_upserts, rb.remote_upserts), (0, 0));
        assert_eq!(media_message_count(&transport, &mut b), 1);

        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn library_text_mangadex_id_round_trips() {
        let db_a = temp_db("mangadex-a");
        let db_b = temp_db("mangadex-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        {
            let conn = store::open_db(&db_a).unwrap();
            // 真实库里 mangadex_id 是 UUID 文本；旧桥按 i64 读会把整行读错/丢掉。
            conn.execute(
                "INSERT INTO works (id, work_type, title, author, status, mangadex_id,
                    created_at, updated_at)
                 VALUES (1, 'manga', 'uuid work', 'author', 'active',
                    'db692d58-4b13-4174-ae8c-30c515c0689c', 1, 1)",
                [],
            )
            .unwrap();
        }
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        let ra = bridge_library(&mut a, &db_a).unwrap();
        assert_eq!(ra.local_upserts, 1, "err={:?}", ra.error);
        assert!(!ra.skipped);
        let state = a.export_domain_state("library").unwrap();
        assert_eq!(
            state["entities"][0]["data"]["mangadex_id"].as_str(),
            Some("db692d58-4b13-4174-ae8c-30c515c0689c")
        );
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!(rb.remote_upserts, 1, "err={:?}", rb.error);
        let mangadex_b: Option<String> = store::open_db(&db_b)
            .unwrap()
            .query_row("SELECT mangadex_id FROM works WHERE title = 'uuid work'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            mangadex_b.as_deref(),
            Some("db692d58-4b13-4174-ae8c-30c515c0689c")
        );
        // 第二轮稳定。
        let ra = bridge_library(&mut a, &db_a).unwrap();
        let rb = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!((ra.local_upserts, ra.remote_upserts), (0, 0));
        assert_eq!((rb.local_upserts, rb.remote_upserts), (0, 0));

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn library_cover_resource_snapshot_bootstrap() {
        let db_a = temp_db("snapshot-a");
        let db_c = temp_db("snapshot-c");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_c = db_c.parent().unwrap().to_path_buf();
        seed_library(&db_a);
        let _ = store::open_db(&db_c).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "source");
        a.set_snapshot_chunk_size(32 * 1024);
        let seed = bridge_library(&mut a, &db_a).unwrap();
        assert_eq!(seed.local_upserts, 2, "err={:?}", seed.error);
        assert_eq!(seed.baseline_rows, 2);
        a.tick(now_ms()).unwrap();
        let manifest = a.publish_manifest(now_ms()).unwrap();
        assert_eq!(
            manifest.domains.get("library").map(|domain| domain.schema),
            Some(2),
            "library 域快照 schema 应为 2"
        );

        // 新设备 bootstrap：快照里 work 只带 cover 资源引用，实体落库时按引用下载封面。
        let mut c = SyncEngine::open_in_memory(transport.clone(), "new-device", "test").unwrap();
        c.register_domain(Box::new(LibraryDomainAdapter)).unwrap();
        c.set_snapshot_chunk_size(32 * 1024);
        let onboard = c.onboard(now_ms()).unwrap();
        assert_eq!(onboard.bootstrap_gen, Some(manifest.gen));
        let applied = bridge_library(&mut c, &db_c).unwrap();
        assert_eq!(applied.remote_upserts, 2, "err={:?}", applied.error);
        let cover_c: Option<String> = store::open_db(&db_c)
            .unwrap()
            .query_row(
                "SELECT cover_path FROM works WHERE title = 'work one'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let cover_c = cover_c.expect("快照 bootstrap 后应按 cover 资源下载并写出封面");
        assert_eq!(std::fs::read(&cover_c).unwrap(), b"fake-jpeg-bytes");
        assert_eq!(baseline_rows(&db_c), 2);

        let state_a = read_main_state(&db_a).unwrap();
        let state_c = read_main_state(&db_c).unwrap();
        assert_eq!(
            state_a.entities.keys().collect::<BTreeSet<_>>(),
            state_c.entities.keys().collect::<BTreeSet<_>>()
        );
        for (key, entity_a) in &state_a.entities {
            assert_eq!(
                entity_hash(entity_a),
                entity_hash(&state_c.entities[key]),
                "snapshot entity differs: {key}"
            );
        }
        // 再对一轮稳定，不重复下载/上传。
        let applied = bridge_library(&mut c, &db_c).unwrap();
        assert_eq!((applied.remote_upserts, applied.local_upserts), (0, 0));

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_c);
    }

    #[test]
    fn library_bulk_round_trip() {
        // 与真实库副本无关的轻量回归：用两个本地 DB 模拟 24 works + 若干卷/资产并断言收敛。
        let db_a = temp_db("bulk-a");
        let db_b = temp_db("bulk-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        {
            let conn = store::open_db(&db_a).unwrap();
            for index in 1..=5 {
                conn.execute(
                    "INSERT INTO works (id, work_type, title, author, status, created_at, updated_at)
                     VALUES (?1, 'manga', ?2, 'author', 'active', 1, 1)",
                    params![index, format!("work {index}")],
                )
                .unwrap();
                for volume in 1..=3 {
                    conn.execute(
                        "INSERT INTO volumes (work_id, volume_no, title, page_count, created_at, updated_at)
                         VALUES (?1, ?2, ?3, 10, 1, 1)",
                        params![index, volume, format!("v{volume}")],
                    )
                    .unwrap();
                }
                for chapter in 1..=4 {
                    conn.execute(
                        "INSERT INTO assets (work_id, unit_type, unit_key, volume_no, chapter_no,
                            chapter_title, asset_path, asset_format, page_count, created_at, updated_at)
                         VALUES (?1, 'chapter', ?2, 1, ?3, ?4, ?5, 'cbz', 10, 1, 1)",
                        params![
                            index,
                            format!("chapter-{index}-{chapter}"),
                            chapter as f64,
                            format!("ch {chapter}"),
                            format!("local://{index}/{chapter}")
                        ],
                    )
                    .unwrap();
                }
            }
        }
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        let ra = bridge_library(&mut a, &db_a).unwrap();
        assert_eq!(ra.local_upserts, 5 + 15 + 20);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!(rb.remote_upserts, ra.local_upserts);
        assert_eq!(rb.baseline_rows, ra.local_upserts);
        let conn_b = store::open_db(&db_b).unwrap();
        let counts: (i64, i64, i64) = conn_b
            .query_row(
                "SELECT (SELECT COUNT(*) FROM works), (SELECT COUNT(*) FROM volumes), (SELECT COUNT(*) FROM assets)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(counts, (5, 15, 20));
        drop(conn_b);
        // 第二轮稳定。
        let ra = bridge_library(&mut a, &db_a).unwrap();
        let rb = bridge_library(&mut b, &db_b).unwrap();
        assert_eq!((ra.local_upserts, ra.remote_upserts), (0, 0));
        assert_eq!((rb.local_upserts, rb.remote_upserts), (0, 0));
        assert_eq!(ra.baseline_rows, 40);
        assert_eq!(rb.baseline_rows, 40);

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    #[ignore]
    fn real_library_copy_applies_all() {
        // 保留原有真实库副本测试入口（环境变量驱动，默认忽略）。
        let desktop = std::env::var("WENMAN_LIBRARY_BRIDGE_TEST_DESKTOP")
            .expect("WENMAN_LIBRARY_BRIDGE_TEST_DESKTOP");
        let root = std::env::temp_dir().join(format!(
            "wenman-v5-library-copy-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let dir_a = root.join("source");
        let dir_b = root.join("empty");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let src = format!("{desktop}{suffix}");
            if std::path::Path::new(&src).is_file() {
                std::fs::copy(&src, dir_a.join(format!("wenman.db{suffix}"))).unwrap();
            }
        }
        let db_a = dir_a.join("wenman.db");
        let db_b = dir_b.join("wenman.db");
        let _ = store::open_db(&db_b).unwrap();
        if let Ok(conn) = store::open_db(&db_a) {
            let _ = conn.execute_batch(
                "DELETE FROM sync_v5_library_bridge; DELETE FROM sync_v5_library_map;",
            );
        }
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "source");
        let mut b = make_engine(&transport, "empty");
        let r1 = bridge_library(&mut a, &db_a).unwrap();
        eprintln!("library source seed: {r1:?}");
        assert!(r1.local_upserts >= 24);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let r2 = bridge_library(&mut b, &db_b).unwrap();
        eprintln!("library empty target apply: {r2:?}");
        assert_eq!(r2.remote_upserts, r1.local_upserts);
        let main_a = read_main_state(&db_a).unwrap();
        let main_b = read_main_state(&db_b).unwrap();
        assert_eq!(
            main_a.entities.keys().collect::<BTreeSet<_>>(),
            main_b.entities.keys().collect::<BTreeSet<_>>()
        );
        for (key, entity) in &main_a.entities {
            assert_eq!(
                entity_hash(entity),
                entity_hash(&main_b.entities[key]),
                "library entity differs after apply: {key}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
