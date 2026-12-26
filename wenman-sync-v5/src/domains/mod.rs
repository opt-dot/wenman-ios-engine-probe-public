//! Concrete SQLite domain adapters for the v5 sync engine.
//!
//! Each adapter stores its current entities and tombstones inside the engine's
//! SQLite database, so a local change and its outbox entry can be committed in
//! one transaction. Media bytes are never stored here; resources are references.

use crate::auth::RootPolicy;
use crate::engine::{DomainAdapter, SyncEngine};
use crate::error::{Result, SyncError};
use crate::model::{
    validate_video_backup_parts, validate_video_parts, DeviceRecord, DeviceStatus, ResourceRef,
    TaskOp,
};
use crate::transport::Transport;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde_json::{Map, Value};

fn ensure_store_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS domain_entities (
            domain TEXT NOT NULL,
            key TEXT NOT NULL,
            kind TEXT NOT NULL,
            data TEXT NOT NULL,
            PRIMARY KEY (domain, key)
        );
        CREATE TABLE IF NOT EXISTS domain_tombstones (
            domain TEXT NOT NULL,
            key TEXT NOT NULL,
            kind TEXT NOT NULL,
            PRIMARY KEY (domain, key)
        );
        ",
    )?;
    Ok(())
}

fn is_tombstoned(conn: &Connection, domain: &str, key: &str) -> Result<bool> {
    let value: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM domain_tombstones WHERE domain = ?1 AND key = ?2",
            params![domain, key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.is_some())
}

fn put_entity(
    conn: &Connection,
    domain: &str,
    kind: &str,
    key: &str,
    fields: &Value,
    resources: &[ResourceRef],
) -> Result<()> {
    if is_tombstoned(conn, domain, key)? {
        return Err(SyncError::Conflict(format!(
            "{domain} entity {key} is tombstoned"
        )));
    }
    let existing: Option<String> = conn
        .query_row(
            "SELECT data FROM domain_entities WHERE domain = ?1 AND key = ?2",
            params![domain, key],
            |row| row.get(0),
        )
        .optional()?;
    let mut object = existing
        .as_deref()
        .and_then(|data| serde_json::from_str::<Value>(data).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_else(Map::new);
    if let Some(fields) = fields.as_object() {
        for (field, value) in fields {
            object.insert(field.clone(), value.clone());
        }
    }
    if !resources.is_empty() {
        object.insert("resources".to_string(), serde_json::to_value(resources)?);
    }
    conn.execute(
        "INSERT INTO domain_entities (domain, key, kind, data) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(domain, key) DO UPDATE SET data = excluded.data",
        params![
            domain,
            key,
            kind,
            serde_json::to_string(&Value::Object(object))?
        ],
    )?;
    Ok(())
}

fn delete_entity(conn: &Connection, domain: &str, key: &str) -> Result<()> {
    let existing_kind: Option<String> = conn
        .query_row(
            "SELECT kind FROM domain_entities WHERE domain = ?1 AND key = ?2",
            params![domain, key],
            |row| row.get(0),
        )
        .optional()?;
    conn.execute(
        "DELETE FROM domain_entities WHERE domain = ?1 AND key = ?2",
        params![domain, key],
    )?;
    conn.execute(
        "INSERT INTO domain_tombstones (domain, key, kind) VALUES (?1, ?2, ?3)
         ON CONFLICT(domain, key) DO UPDATE SET kind = excluded.kind",
        params![
            domain,
            key,
            existing_kind.unwrap_or_else(|| "unknown".to_string())
        ],
    )?;
    Ok(())
}

fn export_state(conn: &Connection, domain: &str) -> Result<Value> {
    let mut entities = Vec::new();
    {
        let mut statement = conn.prepare(
            "SELECT key, kind, data FROM domain_entities WHERE domain = ?1 ORDER BY key",
        )?;
        let rows = statement.query_map(params![domain], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (key, kind, data) = row?;
            entities.push(serde_json::json!({
                "key": key,
                "kind": kind,
                "data": serde_json::from_str::<Value>(&data)?
            }));
        }
    }
    let mut tombstones = Vec::new();
    {
        let mut statement =
            conn.prepare("SELECT key, kind FROM domain_tombstones WHERE domain = ?1 ORDER BY key")?;
        let rows = statement.query_map(params![domain], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (key, kind) = row?;
            tombstones.push(serde_json::json!({ "key": key, "kind": kind }));
        }
    }
    Ok(serde_json::json!({
        "entities": entities,
        "tombstones": tombstones
    }))
}

fn import_state(conn: &Connection, domain: &str, state: &Value) -> Result<()> {
    conn.execute(
        "DELETE FROM domain_entities WHERE domain = ?1",
        params![domain],
    )?;
    conn.execute(
        "DELETE FROM domain_tombstones WHERE domain = ?1",
        params![domain],
    )?;
    if let Some(entities) = state.get("entities").and_then(Value::as_array) {
        for entity in entities {
            let key = entity
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| SyncError::protocol("snapshot entity has no key"))?;
            let kind = entity
                .get("kind")
                .and_then(Value::as_str)
                .ok_or_else(|| SyncError::protocol("snapshot entity has no kind"))?;
            let data = entity
                .get("data")
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()));
            conn.execute(
                "INSERT INTO domain_entities (domain, key, kind, data) VALUES (?1, ?2, ?3, ?4)",
                params![domain, key, kind, serde_json::to_string(&data)?],
            )?;
        }
    }
    if let Some(tombstones) = state.get("tombstones").and_then(Value::as_array) {
        for tombstone in tombstones {
            let key = tombstone
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| SyncError::protocol("snapshot tombstone has no key"))?;
            let kind = tombstone
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            conn.execute(
                "INSERT INTO domain_tombstones (domain, key, kind) VALUES (?1, ?2, ?3)",
                params![domain, key, kind],
            )?;
        }
    }
    Ok(())
}

fn is_delete_op(op: &str) -> bool {
    op == "delete" || op.ends_with(".delete") || op == "unit.del" || op == "work.del"
}

/// 读出某实体已落库的 fields（不存在返回 `None`）；用于同 key LWW 判断。
fn load_entity_fields(tx: &Connection, domain: &str, key: &str) -> Result<Option<Value>> {
    let data: Option<String> = tx
        .query_row(
            "SELECT data FROM domain_entities WHERE domain = ?1 AND key = ?2",
            params![domain, key],
            |row| row.get(0),
        )
        .optional()?;
    match data {
        Some(data) => Ok(Some(serde_json::from_str::<Value>(&data)?)),
        None => Ok(None),
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct VideoDomainAdapter;

impl DomainAdapter for VideoDomainAdapter {
    fn domain(&self) -> &'static str {
        "video"
    }

    /// v5.2：视频元数据新增 `created_at` / `codec`（静态字段）。
    /// schema 2 需要所有活跃设备升级后才能在 manifest 中发布。
    fn schema_version(&self) -> u32 {
        2
    }

    fn ensure_schema(&self, conn: &Connection) -> Result<()> {
        ensure_store_schema(conn)
    }

    fn validate(&self, task: &TaskOp) -> Result<()> {
        if matches!(task.op.as_str(), "add" | "set" | "video.add" | "video.set")
            && !task.resources.iter().any(|r| r.role == "video_part")
        {
            return Err(SyncError::protocol(
                "video add/set requires a complete video_part resource set",
            ));
        }
        if task.resources.iter().any(|r| r.role == "video_part") {
            validate_video_parts(&task.resources)?;
        }
        if task.resources.iter().any(|r| r.role == "video_part_backup") {
            validate_video_backup_parts(&task.resources)?;
        }
        Ok(())
    }

    fn apply(&self, tx: &Transaction<'_>, task: &TaskOp) -> Result<()> {
        if is_delete_op(&task.op) {
            delete_entity(tx, "video", &task.key)?;
            return Ok(());
        }
        put_entity(
            tx,
            "video",
            "video",
            &task.key,
            &task.fields,
            &task.resources,
        )
    }

    fn export(&self, conn: &Connection) -> Result<Value> {
        export_state(conn, "video")
    }

    fn import(&self, tx: &Transaction<'_>, state: &Value) -> Result<()> {
        import_state(tx, "video", state)
    }
}

// ---------------------------------------------------------------------------
// v5.1 `video_progress` 新域（协议第 5 节）
// ---------------------------------------------------------------------------

/// v5.1 视频纯进度域。
///
/// 协议（`wenman/docs/v5.1协议与迁移设计-20261225.md` 第 5 节）：
/// - key：`progress:<doc_id>:<device_id>`，按设备独立，多设备互不覆盖；
/// - fields：`{kind:"video_progress", doc_id, device_id, position_ms, updated_at}`；
/// - 不携带 resources；不进入 `video` 主实体 hash/字段。
///
/// 该域**不能与旧 v5 客户端混用**：旧端不认识 `video_progress`，若在 manifest
/// 里看到新域可能直接失败。是否允许发布/启用由 [`domain_publishable`] /
/// [`video_progress_gate_open`]（RootPolicy 显式启用 + 全部非 Retired 设备具备
/// v5.1 能力）门控，engine 在发布 manifest 与桥接同步前都要检查。
pub const VIDEO_PROGRESS_DOMAIN: &str = "video_progress";
/// v5.1 设备能力标识（`DeviceRecord.capabilities`）。
pub const V51_CAPABILITY: &str = "v5.1";
/// `video_progress` 当前 schema（协议第 5 节固定为 1）。
pub const VIDEO_PROGRESS_SCHEMA_VERSION: u32 = 1;

/// 拼出 `progress:<doc_id>:<device_id>`。
///
/// `doc_id` 必须是**精确十进制整数**（19 位 document id 也不经过 f64）：桥接层
/// 从 `doc#<doc_id>` 文本键取数字，而不是从可能被舍入的数值字段反推。
pub fn video_progress_key(doc_id: i64, device_id: &str) -> String {
    format!("progress:{doc_id}:{device_id}")
}

/// 解析 `progress:<doc_id>:<device_id>`。
///
/// 规则（与协议第 5 节一致，另加防歧义约束）：
/// - 必须以 `progress:` 开头，`doc_id` 为规范十进制非负整数（无前导零、可解析为 i64）；
/// - `device_id` 非空且不含 `:`（UUID 满足）；
/// - 不合法的 key 一律拒绝，避免同一逻辑实体出现两种写法/跨设备串 key。
pub fn parse_video_progress_key(key: &str) -> Result<(i64, String)> {
    let rest = key
        .strip_prefix("progress:")
        .ok_or_else(|| SyncError::protocol(format!("invalid video_progress key: {key}")))?;
    let (doc, device) = rest
        .split_once(':')
        .ok_or_else(|| SyncError::protocol(format!("invalid video_progress key: {key}")))?;
    if doc.is_empty() || !doc.bytes().all(|b| b.is_ascii_digit()) {
        return Err(SyncError::protocol(format!(
            "video_progress key has invalid doc_id: {key}"
        )));
    }
    let doc_id: i64 = doc
        .parse()
        .map_err(|_| SyncError::protocol(format!("video_progress doc_id out of range: {key}")))?;
    if doc_id < 0 || doc_id.to_string() != doc {
        return Err(SyncError::protocol(format!(
            "video_progress doc_id is not canonical: {key}"
        )));
    }
    if device.is_empty() || device.contains(':') {
        return Err(SyncError::protocol(format!(
            "video_progress key has invalid device_id: {key}"
        )));
    }
    Ok((doc_id, device.to_string()))
}

/// `(updated_at, position_ms)`：同 key 的 LWW 次序（updated_at 优先；时间戳完全
/// 相同时用 position_ms 做确定性 tie-break，保证多端应用结果一致）。
fn video_progress_rank(fields: &Value) -> Option<(i64, i64)> {
    let position = fields.get("position_ms")?.as_i64()?;
    let updated = fields.get("updated_at")?.as_i64()?;
    if position < 0 || updated < 0 {
        return None;
    }
    Some((updated, position))
}

/// 校验 `video_progress` 的 fields，并返回 `(position_ms, updated_at)`。
///
/// `doc_id` / `device_id` 必须和 key 完全一致（防止 key 与 fields 互相矛盾），
/// `position_ms` / `updated_at` 必须是非负整数；`kind` 可缺省（apply 时补全），
/// 若提供则必须是 `"video_progress"`。
fn validate_video_progress_fields(
    fields: &Value,
    key: &str,
    doc_id: i64,
    device_id: &str,
) -> Result<(i64, i64)> {
    let object = fields
        .as_object()
        .ok_or_else(|| SyncError::protocol("video_progress fields must be an object"))?;
    if let Some(kind) = object.get("kind") {
        if kind.as_str() != Some("video_progress") {
            return Err(SyncError::protocol(
                "video_progress fields.kind must be \"video_progress\"",
            ));
        }
    }
    let field_doc = object
        .get("doc_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| SyncError::protocol("video_progress fields.doc_id must be an integer"))?;
    if field_doc != doc_id {
        return Err(SyncError::protocol(format!(
            "video_progress fields.doc_id {field_doc} does not match key {key}"
        )));
    }
    let field_device = object
        .get("device_id")
        .and_then(Value::as_str)
        .ok_or_else(|| SyncError::protocol("video_progress fields.device_id must be a string"))?;
    if field_device != device_id {
        return Err(SyncError::protocol(format!(
            "video_progress fields.device_id does not match key {key}"
        )));
    }
    let position = object
        .get("position_ms")
        .and_then(Value::as_i64)
        .ok_or_else(|| SyncError::protocol("video_progress fields.position_ms must be an integer"))?;
    if position < 0 {
        return Err(SyncError::protocol(
            "video_progress position_ms must be >= 0",
        ));
    }
    let updated = object
        .get("updated_at")
        .and_then(Value::as_i64)
        .ok_or_else(|| SyncError::protocol("video_progress fields.updated_at must be an integer"))?;
    if updated < 0 {
        return Err(SyncError::protocol(
            "video_progress updated_at must be >= 0",
        ));
    }
    Ok((position, updated))
}

#[derive(Clone, Copy, Debug, Default)]
pub struct VideoProgressDomainAdapter;

impl DomainAdapter for VideoProgressDomainAdapter {
    fn domain(&self) -> &'static str {
        VIDEO_PROGRESS_DOMAIN
    }

    fn schema_version(&self) -> u32 {
        VIDEO_PROGRESS_SCHEMA_VERSION
    }

    fn ensure_schema(&self, conn: &Connection) -> Result<()> {
        ensure_store_schema(conn)
    }

    fn validate(&self, task: &TaskOp) -> Result<()> {
        if task.op.trim().is_empty() {
            return Err(SyncError::protocol("video_progress task op is empty"));
        }
        let (doc_id, device_id) = parse_video_progress_key(&task.key)?;
        if !task.resources.is_empty() {
            return Err(SyncError::protocol(
                "video_progress task must not carry resources",
            ));
        }
        if is_delete_op(&task.op) {
            return Ok(());
        }
        validate_video_progress_fields(&task.fields, &task.key, doc_id, &device_id)?;
        Ok(())
    }

    fn apply(&self, tx: &Transaction<'_>, task: &TaskOp) -> Result<()> {
        if is_delete_op(&task.op) {
            delete_entity(tx, VIDEO_PROGRESS_DOMAIN, &task.key)?;
            return Ok(());
        }
        let (doc_id, device_id) = parse_video_progress_key(&task.key)?;
        let (position, updated) =
            validate_video_progress_fields(&task.fields, &task.key, doc_id, &device_id)?;
        // 同一 key 的进度按 (updated_at, position_ms) 做 LWW：乱序/重试/旧快照
        // 到达时不能把已落库的更新进度冲回去。不同 device_id 是不同 key，互不影响。
        if let Some(existing) = load_entity_fields(tx, VIDEO_PROGRESS_DOMAIN, &task.key)? {
            if let Some((old_updated, old_position)) = video_progress_rank(&existing) {
                if (old_updated, old_position) > (updated, position) {
                    return Ok(());
                }
            }
        }
        let mut map = task.fields.as_object().cloned().unwrap_or_default();
        map.insert(
            "kind".to_string(),
            Value::String("video_progress".to_string()),
        );
        map.insert("doc_id".to_string(), Value::from(doc_id));
        map.insert("device_id".to_string(), Value::String(device_id));
        map.insert("position_ms".to_string(), Value::from(position));
        map.insert("updated_at".to_string(), Value::from(updated));
        put_entity(
            tx,
            VIDEO_PROGRESS_DOMAIN,
            "video_progress",
            &task.key,
            &Value::Object(map),
            &[],
        )
    }

    fn export(&self, conn: &Connection) -> Result<Value> {
        export_state(conn, VIDEO_PROGRESS_DOMAIN)
    }

    fn import(&self, tx: &Transaction<'_>, state: &Value) -> Result<()> {
        import_state(tx, VIDEO_PROGRESS_DOMAIN, state)
    }
}

// ---------------------------------------------------------------------------
// v5.2 `video_activity` 域（每视频一条共享活动记录）
// ---------------------------------------------------------------------------

/// 每视频一条的视频活动域。
///
/// - key：`activity:<doc_id>`，同一视频只有一条，所有设备共同更新；
/// - fields：`views_total`, `last_played_at`, `position_ms`,
///   `position_updated_at`, `pinned`, `hidden`, `updated_at`；
/// - 不携带 resources；视频元数据仍在 `video` 域，删除时由桥接清理/忽略本域；
/// - 与 `video_progress` 不同：**不按设备拆 key**，也不再受 RootPolicy/门控限制。
///
/// 单用户单设备播放场景下，这是 `video` 之外第二条视频数据记录；客户端只需要
/// 维护一条共享活动，同步时按字段合并，避免后写覆盖。
pub const VIDEO_ACTIVITY_DOMAIN: &str = "video_activity";
/// `video_activity` 域 schema 版本。
pub const VIDEO_ACTIVITY_SCHEMA_VERSION: u32 = 1;

pub fn video_activity_key(doc_id: i64) -> String {
    format!("activity:{doc_id}")
}

pub fn parse_video_activity_key(key: &str) -> Result<i64> {
    let doc = key
        .strip_prefix("activity:")
        .ok_or_else(|| SyncError::protocol(format!("invalid video_activity key: {key}")))?;
    if doc.is_empty() || !doc.bytes().all(|b| b.is_ascii_digit()) {
        return Err(SyncError::protocol(format!(
            "video_activity key has invalid doc_id: {key}"
        )));
    }
    let doc_id: i64 = doc
        .parse()
        .map_err(|_| SyncError::protocol(format!("video_activity doc_id out of range: {key}")))?;
    if doc_id < 0 || doc_id.to_string() != doc {
        return Err(SyncError::protocol(format!(
            "video_activity doc_id is not canonical: {key}"
        )));
    }
    Ok(doc_id)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct VideoActivityFields {
    views_total: Option<i64>,
    last_played_at: Option<i64>,
    position_ms: Option<i64>,
    position_updated_at: Option<i64>,
    pinned: Option<bool>,
    hidden: Option<bool>,
    updated_at: Option<i64>,
}

fn validate_video_activity_fields(
    fields: &Value,
    key: &str,
    doc_id: i64,
) -> Result<VideoActivityFields> {
    let object = fields
        .as_object()
        .ok_or_else(|| SyncError::protocol("video_activity fields must be an object"))?;
    if let Some(kind) = object.get("kind") {
        if kind.as_str() != Some("video_activity") {
            return Err(SyncError::protocol(
                "video_activity fields.kind must be \"video_activity\"",
            ));
        }
    }
    let field_doc = object
        .get("doc_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| SyncError::protocol("video_activity fields.doc_id must be an integer"))?;
    if field_doc != doc_id {
        return Err(SyncError::protocol(format!(
            "video_activity fields.doc_id {field_doc} does not match key {key}"
        )));
    }
    let number = |name: &str| -> Result<Option<i64>> {
        let Some(value) = object.get(name) else {
            return Ok(None);
        };
        let number = value.as_i64().ok_or_else(|| {
            SyncError::protocol(format!("video_activity fields.{name} must be an integer"))
        })?;
        if number < 0 {
            return Err(SyncError::protocol(format!(
                "video_activity fields.{name} must be >= 0"
            )));
        }
        Ok(Some(number))
    };
    let flag = |name: &str| -> Result<Option<bool>> {
        let Some(value) = object.get(name) else {
            return Ok(None);
        };
        value.as_bool().map(Some).ok_or_else(|| {
            SyncError::protocol(format!("video_activity fields.{name} must be a boolean"))
        })
    };
    Ok(VideoActivityFields {
        views_total: number("views_total")?,
        last_played_at: number("last_played_at")?,
        position_ms: number("position_ms")?,
        position_updated_at: number("position_updated_at")?,
        pinned: flag("pinned")?,
        hidden: flag("hidden")?,
        updated_at: number("updated_at")?,
    })
}

fn existing_video_activity(fields: Option<&Value>) -> VideoActivityFields {
    let Some(object) = fields.and_then(Value::as_object) else {
        return VideoActivityFields::default();
    };
    let number = |name: &str| object.get(name).and_then(Value::as_i64).filter(|value| *value >= 0);
    VideoActivityFields {
        views_total: number("views_total"),
        last_played_at: number("last_played_at"),
        position_ms: number("position_ms"),
        position_updated_at: number("position_updated_at"),
        pinned: object.get("pinned").and_then(Value::as_bool),
        hidden: object.get("hidden").and_then(Value::as_bool),
        updated_at: number("updated_at"),
    }
}

/// 合并同一视频的活动记录：
/// - `views_total` / `last_played_at` 单调取大；
/// - 进度按 `position_updated_at` LWW（时间相同取较大的 position）；
/// - `pinned` / `hidden` 按 `updated_at` LWW（没有活动的一方为默认值）；
/// - 其余字段缺省时保留旧值。
fn merge_video_activity(
    existing: &VideoActivityFields,
    incoming: &VideoActivityFields,
) -> VideoActivityFields {
    let mut out = existing.clone();
    if let Some(value) = incoming.views_total {
        out.views_total = Some(out.views_total.unwrap_or(0).max(value));
    }
    if let Some(value) = incoming.last_played_at {
        out.last_played_at = Some(out.last_played_at.unwrap_or(0).max(value));
    }
    if let (Some(position), Some(updated)) = (incoming.position_ms, incoming.position_updated_at) {
        let old_updated = existing.position_updated_at.unwrap_or(0);
        let old_position = existing.position_ms.unwrap_or(0);
        if updated > old_updated || (updated == old_updated && position > old_position) {
            out.position_ms = Some(position);
            out.position_updated_at = Some(updated);
        }
    } else if let Some(position) = incoming.position_ms {
        // 兼容旧/手工实体：没有进度时间戳时只在旧位置更低时接受，避免倒退。
        if existing.position_updated_at.is_none() {
            out.position_ms = Some(position);
        }
    }
    let incoming_updated = incoming.updated_at.unwrap_or(0);
    let existing_updated = existing.updated_at.unwrap_or(0);
    if incoming_updated >= existing_updated {
        if let Some(value) = incoming.pinned {
            out.pinned = Some(value);
        }
        if let Some(value) = incoming.hidden {
            out.hidden = Some(value);
        }
    }
    out.updated_at = Some(existing_updated.max(incoming_updated));
    out
}

#[derive(Clone, Copy, Debug, Default)]
pub struct VideoActivityDomainAdapter;

impl DomainAdapter for VideoActivityDomainAdapter {
    fn domain(&self) -> &'static str {
        VIDEO_ACTIVITY_DOMAIN
    }

    fn schema_version(&self) -> u32 {
        VIDEO_ACTIVITY_SCHEMA_VERSION
    }

    fn ensure_schema(&self, conn: &Connection) -> Result<()> {
        ensure_store_schema(conn)
    }

    fn validate(&self, task: &TaskOp) -> Result<()> {
        if task.op.trim().is_empty() {
            return Err(SyncError::protocol("video_activity task op is empty"));
        }
        let doc_id = parse_video_activity_key(&task.key)?;
        if !task.resources.is_empty() {
            return Err(SyncError::protocol(
                "video_activity task must not carry resources",
            ));
        }
        if is_delete_op(&task.op) {
            return Ok(());
        }
        validate_video_activity_fields(&task.fields, &task.key, doc_id)?;
        Ok(())
    }

    fn apply(&self, tx: &Transaction<'_>, task: &TaskOp) -> Result<()> {
        if is_delete_op(&task.op) {
            delete_entity(tx, VIDEO_ACTIVITY_DOMAIN, &task.key)?;
            return Ok(());
        }
        let doc_id = parse_video_activity_key(&task.key)?;
        let incoming = validate_video_activity_fields(&task.fields, &task.key, doc_id)?;
        let existing_value = load_entity_fields(tx, VIDEO_ACTIVITY_DOMAIN, &task.key)?;
        let existing = existing_video_activity(existing_value.as_ref());
        let merged = merge_video_activity(&existing, &incoming);
        let fields = Value::Object(
            [
                ("kind".to_string(), Value::String("video_activity".to_string())),
                ("doc_id".to_string(), Value::from(doc_id)),
                ("views_total".to_string(), Value::from(merged.views_total.unwrap_or(0))),
                ("last_played_at".to_string(), Value::from(merged.last_played_at.unwrap_or(0))),
                ("position_ms".to_string(), Value::from(merged.position_ms.unwrap_or(0))),
                (
                    "position_updated_at".to_string(),
                    Value::from(merged.position_updated_at.unwrap_or(0)),
                ),
                ("pinned".to_string(), Value::Bool(merged.pinned.unwrap_or(false))),
                ("hidden".to_string(), Value::Bool(merged.hidden.unwrap_or(false))),
                ("updated_at".to_string(), Value::from(merged.updated_at.unwrap_or(0))),
            ]
            .into_iter()
            .collect(),
        );
        put_entity(
            tx,
            VIDEO_ACTIVITY_DOMAIN,
            "video_activity",
            &task.key,
            &fields,
            &[],
        )
    }

    fn export(&self, conn: &Connection) -> Result<Value> {
        export_state(conn, VIDEO_ACTIVITY_DOMAIN)
    }

    fn import(&self, tx: &Transaction<'_>, state: &Value) -> Result<()> {
        import_state(tx, VIDEO_ACTIVITY_DOMAIN, state)
    }
}

/// 该域是否受 v5.1 quorum 门控（目前只有 `video_progress`）。
pub fn domain_is_v51_gated(domain: &str) -> bool {
    domain == VIDEO_PROGRESS_DOMAIN
}

/// 设备能力是否支持 `video_progress`：capabilities 里要有 `"v5.1"` 或
/// `"video_progress"`（前者是协议 2.4 的 v5.1 能力标识，后者是注册了该 adapter
/// 的域名单；两者任一即视为支持；空 capabilities 视为不支持）。
pub fn capabilities_support_video_progress(capabilities: &[String]) -> bool {
    capabilities
        .iter()
        .any(|cap| cap == V51_CAPABILITY || cap == VIDEO_PROGRESS_DOMAIN)
}

/// 任务寻址 / 压缩等待时的设备能力匹配（与旧逻辑保持兼容）：
/// - 旧 v5 规则：capabilities 为空视为“所有域都收”，非空则必须包含该域名；
/// - v5.1：capabilities 含 `"v5.1"` 也视为覆盖 `video_progress`（外部 v5.1 端
///   可能只报 `"v5.1"` 而不逐个列域名）。
pub fn capabilities_cover_domain(capabilities: &[String], domain: &str) -> bool {
    if capabilities.is_empty() {
        return true;
    }
    capabilities.iter().any(|cap| cap == domain)
        || (domain_is_v51_gated(domain)
            && capabilities.iter().any(|cap| cap == V51_CAPABILITY))
}

/// `video_progress` 的启用门控（发布 manifest / 桥接同步前检查）：
/// 1. RootPolicy 存在且 `schemas["video_progress"] >= 1`（显式启用）；
/// 2. 本机是 v5.1（本机 capabilities 含 `"v5.1"` 或 `"video_progress"`）；
/// 3. **所有**非 Retired 设备记录都具备 v5.1 能力。
///
/// 第 3 条必须检查全部设备记录（包括未签名/未批准的旧设备），不能只看 trusted：
/// 旧 v5 设备收到带未知域的 manifest/任务批次可能失败，必须等它们都升级后才开。
pub fn video_progress_gate_open(
    policy: Option<&RootPolicy>,
    device_records: &[DeviceRecord],
    own_capabilities: &[String],
) -> bool {
    let Some(policy) = policy else {
        return false;
    };
    if policy
        .schemas
        .get(VIDEO_PROGRESS_DOMAIN)
        .copied()
        .unwrap_or(0)
        < VIDEO_PROGRESS_SCHEMA_VERSION
    {
        return false;
    }
    if !capabilities_support_video_progress(own_capabilities) {
        return false;
    }
    device_records
        .iter()
        .filter(|record| record.status != DeviceStatus::Retired)
        .all(|record| capabilities_support_video_progress(&record.capabilities))
}

/// 某个已注册域是否允许出现在下一份 manifest。
///
/// - 已出现在上一份 manifest 的域必须保留（不允许静默丢域）；
/// - 非 gated 域照旧发布；
/// - gated 域（`video_progress`）必须通过 [`video_progress_gate_open`]。
pub fn domain_publishable(
    domain: &str,
    policy: Option<&RootPolicy>,
    device_records: &[DeviceRecord],
    own_capabilities: &[String],
    already_in_manifest: bool,
) -> bool {
    if already_in_manifest || !domain_is_v51_gated(domain) {
        return true;
    }
    video_progress_gate_open(policy, device_records, own_capabilities)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LibraryDomainAdapter;

impl DomainAdapter for LibraryDomainAdapter {
    fn domain(&self) -> &'static str {
        "library"
    }

    /// v5.1：work 封面改为 `resources` 的 `role:"cover"` 资源引用，fields 不再承载全尺寸
    /// cover_thumb（旧实体仍可由兼容读取迁移）。schema 2 需要所有活跃设备升级后才能发布。
    fn schema_version(&self) -> u32 {
        2
    }

    fn ensure_schema(&self, conn: &Connection) -> Result<()> {
        ensure_store_schema(conn)
    }

    fn validate(&self, task: &TaskOp) -> Result<()> {
        if task.op.trim().is_empty() {
            return Err(SyncError::protocol("library task op is empty"));
        }
        Ok(())
    }

    fn apply(&self, tx: &Transaction<'_>, task: &TaskOp) -> Result<()> {
        if is_delete_op(&task.op) {
            delete_entity(tx, "library", &task.key)?;
            return Ok(());
        }
        let kind = if task.op.starts_with("unit.") || task.key.starts_with("u-") {
            "unit"
        } else {
            "work"
        };
        put_entity(
            tx,
            "library",
            kind,
            &task.key,
            &task.fields,
            &task.resources,
        )
    }

    fn export(&self, conn: &Connection) -> Result<Value> {
        export_state(conn, "library")
    }

    fn import(&self, tx: &Transaction<'_>, state: &Value) -> Result<()> {
        import_state(tx, "library", state)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AudioDomainAdapter;

impl DomainAdapter for AudioDomainAdapter {
    fn domain(&self) -> &'static str {
        "audio"
    }

    /// v5.1：专辑实体 key 改为稳定 `album:<album_uid>`，fields 带 `album_uid`/`legacy_key`；
    /// 曲目 fields 带 `album_uid`/`album_key`（旧 `album_key=album:<hash>` 只读兼容迁移）。
    /// schema 2 不能与旧 v5 客户端混用：切换前必须所有活跃设备升级并完成旧 key 迁移
    /// （由 RootPolicy.schemas 的 audio=2 与发布前的全设备 v5.1 检查约束）。
    fn schema_version(&self) -> u32 {
        2
    }

    fn ensure_schema(&self, conn: &Connection) -> Result<()> {
        ensure_store_schema(conn)
    }

    fn validate(&self, task: &TaskOp) -> Result<()> {
        if task.op.trim().is_empty() {
            return Err(SyncError::protocol("audio task op is empty"));
        }
        // 删除（album.delete / track.delete）沿用既有墓碑语义，不校验封面资源。
        if is_delete_op(&task.op) {
            return Ok(());
        }
        // v5.1 音频封面资源（audio schema 2 补充）：
        // - 只允许 role="cover"；最多一条；channel/message_id/size/sha256 必填；
        // - 曲目实体不重复携带 cover 资源（曲目通过所属专辑取封面）；
        // - 专辑 fields.cover_sha256 非空时必须与 cover 资源 sha256 完全一致；
        // - 专辑没有 cover 资源时 cover_sha256 只能是 null/缺省；声明了非空 sha 必须有资源；
        // - 有 cover 资源时 cover_sha256 必须显式写出且一致（清空封面应省略资源）；
        // - 旧 v5 / 旧 v5.1 实体（无 cover_sha256、无 resources）仍然按迁移兼容接受。
        let is_album = task.fields.get("kind").and_then(Value::as_str) == Some("album")
            || task.key.starts_with("album:")
            || task.op.starts_with("album.");
        // 封面资源最多一条（只允许专辑携带）；曲目既有协议仍可携带
        // `audio_file` 等多版本音频资源，历史兼容，不在此限制（但禁止 cover）。
        let mut cover: Option<String> = None;
        for resource in &task.resources {
            if resource.role != "cover" {
                if is_album {
                    return Err(SyncError::protocol(format!(
                        "audio album task {} has unsupported resource role {:?}; only \"cover\" is allowed",
                        task.key, resource.role
                    )));
                }
                // 曲目：保留旧协议资源（audio_file 等），仅禁止把封面挂到曲目上。
                continue;
            }
            if cover.is_some() {
                return Err(SyncError::protocol(format!(
                    "audio task {} carries multiple role=cover resources; at most one is allowed",
                    task.key
                )));
            }
            if !is_album {
                return Err(SyncError::protocol(format!(
                    "audio track task {} must not carry cover resources; tracks use their album's cover",
                    task.key
                )));
            }
            if resource.channel.trim().is_empty() {
                return Err(SyncError::protocol(format!(
                    "audio cover resource for {} has empty channel",
                    task.key
                )));
            }
            if resource.message_id <= 0 {
                return Err(SyncError::protocol(format!(
                    "audio cover resource for {} has invalid message_id {}",
                    task.key, resource.message_id
                )));
            }
            if resource.size == 0 {
                return Err(SyncError::protocol(format!(
                    "audio cover resource for {} has zero size",
                    task.key
                )));
            }
            let sha256 = resource
                .sha256
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    SyncError::protocol(format!(
                        "audio cover resource for {} is missing sha256",
                        task.key
                    ))
                })?;
            cover = Some(sha256.to_string());
        }
        // 曲目实体不校验封面字段；只有专辑需要 cover_sha256 与资源一致。
        if !is_album {
            // 曲目实体没有封面字段约束（旧字段/新字段都不携带封面）。
            return Ok(());
        }
        match task.fields.get("cover_sha256") {
            None | Some(Value::Null) => {
                if let Some(sha256) = cover {
                    return Err(SyncError::protocol(format!(
                        "album {} carries cover resource sha256={sha256} but fields.cover_sha256 is null/missing; \
                         an explicit clear must omit the cover resource",
                        task.key
                    )));
                }
            }
            Some(Value::String(value)) => {
                let declared = value.trim();
                if declared.is_empty() {
                    return Err(SyncError::protocol(format!(
                        "album {} has empty cover_sha256; use null to clear the cover",
                        task.key
                    )));
                }
                let Some(resource_sha256) = cover else {
                    return Err(SyncError::protocol(format!(
                        "album {} declares cover_sha256={declared} but carries no cover ResourceRef",
                        task.key
                    )));
                };
                if resource_sha256 != declared {
                    return Err(SyncError::protocol(format!(
                        "album {} cover_sha256={declared} does not match cover resource sha256={resource_sha256}",
                        task.key
                    )));
                }
            }
            Some(other) => {
                return Err(SyncError::protocol(format!(
                    "album {} cover_sha256 must be a non-empty string or null, got {other}",
                    task.key
                )));
            }
        }
        Ok(())
    }

    fn apply(&self, tx: &Transaction<'_>, task: &TaskOp) -> Result<()> {
        if is_delete_op(&task.op) {
            delete_entity(tx, "audio", &task.key)?;
            return Ok(());
        }
        put_entity(
            tx,
            "audio",
            "track",
            &task.key,
            &task.fields,
            &task.resources,
        )
    }

    fn export(&self, conn: &Connection) -> Result<Value> {
        export_state(conn, "audio")
    }

    fn import(&self, tx: &Transaction<'_>, state: &Value) -> Result<()> {
        import_state(tx, "audio", state)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AiDomainAdapter;

impl DomainAdapter for AiDomainAdapter {
    fn domain(&self) -> &'static str {
        "ai"
    }

    fn ensure_schema(&self, conn: &Connection) -> Result<()> {
        ensure_store_schema(conn)
    }

    fn validate(&self, task: &TaskOp) -> Result<()> {
        if task.op.trim().is_empty() {
            return Err(SyncError::protocol("ai task op is empty"));
        }
        Ok(())
    }

    fn apply(&self, tx: &Transaction<'_>, task: &TaskOp) -> Result<()> {
        if is_delete_op(&task.op) {
            delete_entity(tx, "ai", &task.key)?;
            return Ok(());
        }
        let kind = if task.op.starts_with("chapter.")
            || task.op == "chapter.put"
            || task.op == "chapter.delete"
            || task.key.starts_with("ch-")
        {
            "chapter"
        } else {
            "project"
        };
        put_entity(tx, "ai", kind, &task.key, &task.fields, &task.resources)
    }

    fn export(&self, conn: &Connection) -> Result<Value> {
        export_state(conn, "ai")
    }

    fn import(&self, tx: &Transaction<'_>, state: &Value) -> Result<()> {
        import_state(tx, "ai", state)
    }
}

/// Register all concrete domain adapters on an engine.
///
/// `video_progress`（v5.1）始终注册，但**是否发布/启用由 engine 门控**：只有
/// RootPolicy 显式启用且全部非 Retired 设备都具备 v5.1 能力后才进 manifest、
/// 才收发该域任务（见 `domain_publishable` / `SyncEngine::domain_enabled`）。
/// 因此旧 v5 设备不会在 manifest 里遇到未知域；初始 manifest 也不含该域。
pub fn register_default_domains<T: Transport>(engine: &mut SyncEngine<T>) -> Result<()> {
    engine.register_domain(Box::new(VideoDomainAdapter))?;
    engine.register_domain(Box::new(VideoActivityDomainAdapter))?;
    engine.register_domain(Box::new(LibraryDomainAdapter))?;
    engine.register_domain(Box::new(AudioDomainAdapter))?;
    engine.register_domain(Box::new(AiDomainAdapter))?;
    engine.register_domain(Box::new(VideoProgressDomainAdapter))?;
    Ok(())
}
