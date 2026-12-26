//! 真实视频库 <-> v5 video 域的对账桥。
//!
//! 主线视频库当前以 v4 的 `sync_video` / `sync_video_part` 为跨设备投影。
//! 本模块把这个真实投影和 v5 engine 的 video 实体对起来：
//! - 视频主信息放 fields，分片放 `video_part` / `video_part_backup` resources；
//! - 主库本地变化提成 `video.set` / `video.delete`；
//! - 远端实体回写 `sync_video`、分片表和 `sync_video_local` 投影；
//! - 每台设备保存对账基线，只在两侧一致时保留。
//!
//! 安全约束（2026-12-25 审计修复）：
//! - 读主库失败/表缺失/查询出错/主分片不完整 → 跳过本轮，绝不推导本地删除、不推进基线；
//! - 播放进度 `views_base` / `play_base_ms` 不参与实体 hash；v5.1 起它们**不再是
//!   视频主实体的同步字段**（不再随 `video.set` 下发），仅在应用旧端实体时只读
//!   兼容（MAX 合并），两端各自看视频不会触发整视频冲突；
//! - 远端 apply 每条实体一个事务，避免主库改一半；
//! - 提交 `video.set` 前在桥接层校验主分片/备份分片，只有备份或主分片不完整的视频不下发。
//!
//! ## v5.1 视频纯进度（`video_progress` 域，协议第 5 节）
//!
//! - 进度按设备独立 key：`progress:<doc_id>:<device_id>`，fields：
//!   `{kind:"video_progress", doc_id, device_id, position_ms, updated_at}`；不携带
//!   resources，也不进入 video 主实体 hash/字段；
//! - 本地业务表：`sync_v5_video_progress(doc_id, device_id, position_ms, updated_at,
//!   PK(doc_id, device_id))`。**注意**：主库已有 v3 旧表 `video_progress(video_id,
//!   position_ms, updated_at)`（`migrate_v19` 建、v3→v4 迁移还读它），不能同名，
//!   所以 v5.1 表名加 `sync_v5_video_` 前缀；语义就是协议里的本地 `video_progress`；
//! - 写入：本机播放寄存器（`sync_video_play` 本机 dev 行；缺失回退旧 `play_base_ms`）
//!   变化 → 更新本地进度表并提交 `progress.put`；`sync_v5_video_progress_sync`
//!   记录“上次看到的寄存器位置”，避免把快照/远端进度误当成本机新动作反复提交；
//! - 远端应用：不同 device_id 是不同 key 互不覆盖；同 key 按
//!   `(updated_at, position_ms)` LWW，旧值不会把新进度冲回去；
//! - 续播：每个 doc 取 `updated_at` 最大的设备进度行，镜像到 `sync_video_play`
//!   的 `v5` 行（order = MAX(order)+1），现有 v4 读路径（`video_local::progress` /
//!   列表）立刻能看到最新续播位置；
//! - 门控：只有 `engine.domain_enabled("video_progress")` 为真（RootPolicy 启用 +
//!   全部非 Retired 设备 v5.1，或 manifest 已发布过该域）才同步；门控关闭时
//!   完全不碰进度表、不提交进度任务，旧 v5 客户端不会看到未知域任务/快照；
//! - 旧兼容：旧 v5 端实体若仍带 `views_base` / `play_base_ms`，应用到主库时按
//!   MAX 合并保留（只读兼容）；新桥不再发布这两个字段，旧端忽略缺省字段即可
//!   （其旧桥逻辑对缺失字段按 0 处理并用 MAX 合并，不会回退本地进度）。

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use wenman_core::store;
use wenman_core::video_local::{self as vlocal, VideoActivityRow};
use wenman_sync_v5::domains::{
    parse_video_activity_key, parse_video_progress_key, video_activity_key, video_progress_key,
    VIDEO_ACTIVITY_DOMAIN, VIDEO_PROGRESS_DOMAIN,
};
use wenman_sync_v5::model::{
    validate_video_backup_parts, validate_video_parts, ResourceRef, TaskDraft,
};
use wenman_sync_v5::{SyncEngine, Transport};

/// 桥接结论：远端实体合法并已落库 / 远端实体非法被跳过。
#[derive(Debug)]
enum RemoteApplyOutcome {
    Applied,
    Invalid(String),
}

/// 视频主库依赖的表。缺任何一张都说明读取不健康，本轮跳过而不是当空库。
const VIDEO_TABLES: [&str; 4] = [
    "sync_video",
    "sync_video_part",
    "sync_video_part_backup",
    "sync_video_local",
];

/// v5.1 本地进度表名（协议里的逻辑 `video_progress` 表；避开主库已有 v3 旧表名）。
const PROGRESS_TABLE: &str = "sync_v5_video_progress";
/// 记录“上次看到的本机播放寄存器位置”，用于区分本机新播放与快照/远端旧进度。
const PROGRESS_SYNC_TABLE: &str = "sync_v5_video_progress_sync";
/// 镜像胜出进度时写进 `sync_video_play` 的虚拟 dev 行（不参与 v4 跨设备 op）。
const PROGRESS_MIRROR_DEV: &str = "v5";
/// 进度主库读取依赖的表。
const PROGRESS_TABLES: [&str; 3] = ["sync_video", "sync_video_local", "sync_video_play"];

/// 参与实体 hash 的稳定字段集合。
///
/// 注意：`views_base` / `play_base_ms`（播放进度）**不在**这里，v5.1 也不再把它们
/// 放进同步 fields；未知扩展字段也不参与，这样引擎里历史遗留的 `total_size` 等
/// 字段不会让两侧永远对不上。
const VIDEO_HASH_FIELDS: [&str; 11] = [
    "doc_id",
    "title",
    "duration_ms",
    "width",
    "height",
    "cover_msg",
    "cover_sha",
    "state_msg",
    "sha",
    "created_at",
    "codec",
];

#[derive(Clone, Debug)]
struct VideoEntity {
    key: String,
    fields: Value,
    resources: Vec<ResourceRef>,
}

#[derive(Default)]
struct VideoState {
    videos: HashMap<String, VideoEntity>,
    tombstones: HashSet<String>,
    /// 主库里明确标记为已删除/别名（`deleted<>0` 或 `alias_of<>''`）的 key。
    /// 用于“本地删过、但引擎里还有旧实体、且没有基线”的场景，避免把本地删除复活。
    deleted_keys: HashSet<String>,
}

#[derive(Default, Debug, serde::Serialize)]
pub struct VideoBridgeReport {
    pub local_upserts: usize,
    pub local_deletes: usize,
    pub remote_upserts: usize,
    pub remote_deletes: usize,
    pub conflicts: usize,
    pub baseline_rows: usize,
    /// 本轮提交的 `video_progress` 本机进度条数（`local_` 前缀会被
    /// `sync_v5.rs::local_bridge_submitted` 自动计入，触发 tick 发送）。
    pub local_progress_upserts: usize,
    /// 本轮把远端 `video_progress` 实体按 LWW 写入本地进度表的条数。
    pub remote_progress_upserts: usize,
    /// 本轮应用远端进度墓碑、从本地进度表删除的行数。
    pub remote_progress_deletes: usize,
    /// 本轮结束后本地进度表总行数（诊断用）。
    pub progress_rows: usize,
    /// 本轮把胜出进度镜像进 `sync_video_play` 的条数（UI 续播位置变化）。
    pub progress_mirrored: usize,
    /// v5.2：本轮结束后的本地视频活动行数。
    pub activity_rows: usize,
    /// 本轮提交到 engine 的 `video_activity` 本地变更条数。
    pub local_activity_upserts: usize,
    /// 本轮从 engine 合并回本地的活动实体条数。
    pub remote_activity_upserts: usize,
    /// 本轮因远端活动墓碑删除的本地活动行数。
    pub remote_activity_deletes: usize,
    /// 本轮播种（旧 v4 字段 → 共享活动表）的行数。
    pub activity_seeded: usize,
    /// 本轮是否有实体/整轮被跳过或失败（基线保持不变或只保留旧值）。
    pub skipped: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn skipped_report(message: String) -> VideoBridgeReport {
    eprintln!("wenman: v5 视频桥跳过本轮：{message}");
    VideoBridgeReport {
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

fn norm_str(value: Option<&Value>) -> Value {
    match value.and_then(Value::as_str) {
        Some(text) => Value::String(text.to_string()),
        None => Value::Null,
    }
}

/// 只保留协议认识的视频字段，并规范化类型/缺省值。
fn canonical_video_fields(fields: &Value) -> Value {
    let mut map = Map::new();
    map.insert("kind".to_string(), Value::String("video".to_string()));
    for name in VIDEO_HASH_FIELDS {
        let value = match name {
            "title" | "cover_sha" | "sha" => norm_str(fields.get(name)),
            "created_at" => {
                let value = fields
                    .get("created_at")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if value > 0 {
                    Value::from(value)
                } else {
                    Value::Null
                }
            }
            "codec" => {
                let text = norm_str(fields.get(name));
                match text.as_str() {
                    Some(value) if !value.trim().is_empty() => text,
                    _ => Value::Null,
                }
            }
            _ => norm_int(fields.get(name)),
        };
        map.insert(name.to_string(), value);
    }
    let deleted = match fields.get("deleted") {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_i64().map(|value| value != 0).unwrap_or(false),
        _ => false,
    };
    map.insert("deleted".to_string(), Value::Bool(deleted));
    Value::Object(map)
}

/// 资源只保留分片语义字段（忽略 mime/sha256 的差异），并过滤未知 role。
fn canonical_video_resources(resources: &[ResourceRef]) -> Value {
    let mut rows: Vec<(String, u64, u64, String, i64, u64)> = Vec::new();
    for resource in resources {
        if resource.role != "video_part" && resource.role != "video_part_backup" {
            continue;
        }
        rows.push((
            resource.role.clone(),
            resource.copy_no.unwrap_or(0) as u64,
            resource.part_no.unwrap_or(0) as u64,
            resource.channel.clone(),
            resource.message_id,
            resource.size,
        ));
    }
    rows.sort();
    Value::Array(
        rows.into_iter()
            .map(|(role, copy_no, part_no, channel, message_id, size)| {
                json!({
                    "role": role,
                    "copy_no": copy_no,
                    "part_no": part_no,
                    "channel": channel,
                    "message_id": message_id,
                    "size": size,
                })
            })
            .collect(),
    )
}

fn entity_hash(entity: &VideoEntity) -> String {
    let value = json!({
        "fields": canonical_video_fields(&entity.fields),
        "resources": canonical_video_resources(&entity.resources),
    });
    sha256_hex(serde_json::to_string(&value).unwrap_or_default().as_bytes())
}

fn parse_engine_state(value: &Value) -> VideoState {
    let mut state = VideoState::default();
    if let Some(entities) = value.get("entities").and_then(Value::as_array) {
        for item in entities {
            let Some(key) = item.get("key").and_then(Value::as_str) else {
                continue;
            };
            if is_test_key(key) {
                continue;
            }
            let mut data = item
                .get("data")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let resources = data
                .remove("resources")
                .and_then(|value| serde_json::from_value::<Vec<ResourceRef>>(value).ok())
                .unwrap_or_default();
            let fields = Value::Object(data);
            state.videos.insert(
                key.to_string(),
                VideoEntity {
                    key: key.to_string(),
                    fields,
                    resources,
                },
            );
        }
    }
    if let Some(tombstones) = value.get("tombstones").and_then(Value::as_array) {
        for item in tombstones {
            if let Some(key) = item.get("key").and_then(Value::as_str) {
                if !is_test_key(key) {
                    state.tombstones.insert(key.to_string());
                }
            }
        }
    }
    state
}

fn missing_tables(conn: &Connection, tables: &[&str]) -> Result<Vec<String>, String> {
    let mut missing = Vec::new();
    for table in tables {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                params![table],
                |row| row.get(0),
            )
            .map_err(|error| format!("检查主库表 {table} 失败：{error}"))?;
        if exists == 0 {
            missing.push((*table).to_string());
        }
    }
    Ok(missing)
}

/// 读取主库视频状态。失败返回 Err（调用方跳过本轮），绝不返回“空状态”。
fn read_main_state(db_path: &Path) -> Result<VideoState, String> {
    let conn = store::open_db(db_path)
        .map_err(|error| format!("打开主库视频桥接数据库失败：{error}"))?;
    read_main_state_with_conn(&conn)
}

fn read_main_state_with_conn(conn: &Connection) -> Result<VideoState, String> {
    let missing = missing_tables(conn, &VIDEO_TABLES)?;
    if !missing.is_empty() {
        return Err(format!("主库缺少视频表：{}", missing.join("、")));
    }
    let mut state = VideoState::default();
    {
        let mut statement = conn
            .prepare(
                "SELECT key FROM sync_video
                 WHERE COALESCE(deleted, 0) <> 0 OR COALESCE(alias_of, '') <> ''",
            )
            .map_err(|error| format!("读取主库视频删除标记失败：{error}"))?;
        let mut rows = statement
            .query([])
            .map_err(|error| format!("读取主库视频删除标记失败：{error}"))?;
        while let Some(row) = rows
            .next()
            .map_err(|error| format!("读取主库视频删除标记行失败：{error}"))?
        {
            let key: String = row
                .get(0)
                .map_err(|error| format!("读取主库视频删除标记 key 失败：{error}"))?;
            if !is_test_key(&key) {
                state.deleted_keys.insert(key);
            }
        }
    }
    let mut statement = conn
        .prepare(
            "SELECT key, doc_id, title, duration_ms, width, height, cover_msg, cover_sha,
                    state_msg, sha,
                    (SELECT l.created_at FROM sync_video_local l WHERE l.key = sync_video.key),
                    (SELECT l.codec FROM sync_video_local l WHERE l.key = sync_video.key)
             FROM sync_video
             WHERE COALESCE(deleted, 0) = 0 AND COALESCE(alias_of, '') = ''
             ORDER BY key",
        )
        .map_err(|error| format!("读取主库视频行失败：{error}"))?;
    let mut rows = statement
        .query([])
        .map_err(|error| format!("读取主库视频行失败：{error}"))?;
    while let Some(row) = rows
        .next()
        .map_err(|error| format!("读取主库视频行失败：{error}"))?
    {
        let key: String = row
            .get(0)
            .map_err(|error| format!("读取主库视频 key 失败：{error}"))?;
        if is_test_key(&key) {
            continue;
        }
        let doc_id: Option<i64> = row.get(1).map_err(|e| format!("读取视频字段失败：{e}"))?;
        let title: Option<String> = row.get(2).map_err(|e| format!("读取视频字段失败：{e}"))?;
        let duration_ms: Option<i64> = row.get(3).map_err(|e| format!("读取视频字段失败：{e}"))?;
        let width: Option<i64> = row.get(4).map_err(|e| format!("读取视频字段失败：{e}"))?;
        let height: Option<i64> = row.get(5).map_err(|e| format!("读取视频字段失败：{e}"))?;
        let cover_msg: Option<i64> = row.get(6).map_err(|e| format!("读取视频字段失败：{e}"))?;
        let cover_sha: Option<String> = row.get(7).map_err(|e| format!("读取视频字段失败：{e}"))?;
        let state_msg: Option<i64> = row.get(8).map_err(|e| format!("读取视频字段失败：{e}"))?;
        let sha: Option<String> = row.get(9).map_err(|e| format!("读取视频字段失败：{e}"))?;
        let created_at: Option<i64> = row.get(10).map_err(|e| format!("读取视频字段失败：{e}"))?;
        let codec: Option<String> = row.get(11).map_err(|e| format!("读取视频字段失败：{e}"))?;
        // 主分片不完整/缺失/查询失败都算读取不健康，直接 Err 让整域跳过本轮。
        let resources = read_parts(conn, &key)?;
        // v5.1：`views_base` / `play_base_ms` 不再作为 video 主实体的同步字段
        // （进度走独立的 `video_progress` 域，见本文件顶部说明）。
        let fields = json!({
            "kind": "video",
            "doc_id": doc_id,
            "title": title,
            "duration_ms": duration_ms,
            "width": width,
            "height": height,
            "cover_msg": cover_msg,
            "cover_sha": cover_sha,
            "state_msg": state_msg,
            "deleted": false,
            "sha": sha,
            "created_at": created_at,
            "codec": codec,
        });
        state.videos.insert(
            key.clone(),
            VideoEntity {
                key,
                fields,
                resources,
            },
        );
    }
    Ok(state)
}

/// 读取一个视频的主分片与备份分片。
///
/// - 主分片缺失/不连续/地址或大小非法/查询出错 → Err（整域跳过本轮，避免把读失败当成本地删除）；
/// - 备份分片按 copy_no 分组，某组不完整或非法时只忽略该组，不影响主分片。
fn read_parts(conn: &Connection, key: &str) -> Result<Vec<ResourceRef>, String> {
    let mut resources = Vec::new();
    let mut main_parts: Vec<(i64, Option<i64>, i64, i64)> = Vec::new();
    {
        let mut statement = conn
            .prepare(
                "SELECT part_no, channel_id, message_id, byte_len FROM sync_video_part
                 WHERE key = ?1 ORDER BY part_no",
            )
            .map_err(|error| format!("读取主库视频分片失败：{error}"))?;
        let mut rows = statement
            .query(params![key])
            .map_err(|error| format!("读取主库视频分片失败：{error}"))?;
        while let Some(row) = rows
            .next()
            .map_err(|error| format!("读取主库视频分片行失败：{error}"))?
        {
            main_parts.push((
                row.get(0).map_err(|e| format!("读取视频分片字段失败：{e}"))?,
                row.get(1).map_err(|e| format!("读取视频分片字段失败：{e}"))?,
                row.get(2).map_err(|e| format!("读取视频分片字段失败：{e}"))?,
                row.get(3).map_err(|e| format!("读取视频分片字段失败：{e}"))?,
            ));
        }
    }
    if main_parts.is_empty() {
        return Err(format!("视频 {key} 缺少主分片"));
    }
    let mut main_resources = Vec::with_capacity(main_parts.len());
    for (index, (part_no, channel_id, message_id, byte_len)) in main_parts.iter().enumerate() {
        let expected = index as i64;
        let Some(channel_id) = channel_id.filter(|value| *value != 0) else {
            return Err(format!("视频 {key} 第 {index} 个主分片缺少有效 channel_id"));
        };
        if *part_no != expected || *message_id <= 0 || *byte_len <= 0 {
            return Err(format!("视频 {key} 主分片不完整（part_no={part_no}）"));
        }
        let part_no = u32::try_from(*part_no)
            .map_err(|_| format!("视频 {key} 主分片 part_no 越界：{part_no}"))?;
        main_resources.push(ResourceRef {
            role: "video_part".to_string(),
            part_no: Some(part_no),
            copy_no: None,
            channel: channel_id.to_string(),
            message_id: *message_id,
            size: *byte_len as u64,
            sha256: None,
            mime: Some("video/mp4".to_string()),
        });
    }
    resources.extend(main_resources);

    let mut backup_groups: BTreeMap<i64, Vec<(i64, Option<i64>, i64, i64)>> = BTreeMap::new();
    {
        let mut statement = conn
            .prepare(
                "SELECT copy_no, part_no, channel_id, message_id, byte_len
                 FROM sync_video_part_backup WHERE key = ?1 ORDER BY copy_no, part_no",
            )
            .map_err(|error| format!("读取主库视频备份分片失败：{error}"))?;
        let mut rows = statement
            .query(params![key])
            .map_err(|error| format!("读取主库视频备份分片失败：{error}"))?;
        while let Some(row) = rows
            .next()
            .map_err(|error| format!("读取主库视频备份分片行失败：{error}"))?
        {
            let copy_no: i64 = row.get(0).map_err(|e| format!("读取视频备份分片字段失败：{e}"))?;
            backup_groups.entry(copy_no).or_default().push((
                row.get(1).map_err(|e| format!("读取视频备份分片字段失败：{e}"))?,
                row.get(2).map_err(|e| format!("读取视频备份分片字段失败：{e}"))?,
                row.get(3).map_err(|e| format!("读取视频备份分片字段失败：{e}"))?,
                row.get(4).map_err(|e| format!("读取视频备份分片字段失败：{e}"))?,
            ));
        }
    }
    for (copy_no, parts) in backup_groups {
        // 协议要求 copy_no > 0；不合法的备份组直接忽略（不因备份历史数据阻塞整域）。
        if copy_no <= 0 {
            continue;
        }
        let ok = parts.iter().enumerate().all(|(index, (part_no, channel_id, message_id, byte_len))| {
            *part_no == index as i64
                && channel_id.map(|value| value != 0).unwrap_or(false)
                && *message_id > 0
                && *byte_len > 0
        });
        if !ok {
            continue;
        }
        for (part_no, channel_id, message_id, byte_len) in parts {
            let Ok(part_no) = u32::try_from(part_no) else {
                continue;
            };
            let Ok(copy_no) = u32::try_from(copy_no) else {
                continue;
            };
            resources.push(ResourceRef {
                role: "video_part_backup".to_string(),
                part_no: Some(part_no),
                copy_no: Some(copy_no),
                channel: channel_id.unwrap_or_default().to_string(),
                message_id,
                size: byte_len as u64,
                sha256: None,
                mime: Some("video/mp4".to_string()),
            });
        }
    }
    Ok(resources)
}

fn load_baseline(conn: &Connection) -> Result<HashMap<String, (String, String)>, String> {
    let mut out = HashMap::new();
    let mut statement = conn
        .prepare("SELECT entity_key, main_hash, engine_hash FROM sync_v5_video_bridge")
        .map_err(|error| format!("读取 v5 视频对账表失败：{error}"))?;
    let mut rows = statement
        .query([])
        .map_err(|error| format!("读取 v5 视频对账表失败：{error}"))?;
    while let Some(row) = rows
        .next()
        .map_err(|error| format!("读取 v5 视频对账行失败：{error}"))?
    {
        let key: String = row.get(0).map_err(|error| format!("读取视频对账行失败：{error}"))?;
        let main_hash: String =
            row.get(1).map_err(|error| format!("读取视频对账行失败：{error}"))?;
        let engine_hash: String =
            row.get(2).map_err(|error| format!("读取视频对账行失败：{error}"))?;
        // 旧版本留下的“各存各的 hash”不能当作共识基线，否则字段差异会被永久锁住。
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
        .map_err(|error| format!("开启 v5 视频对账表事务失败：{error}"))?;
    tx.execute("DELETE FROM sync_v5_video_bridge", [])
        .map_err(|error| format!("清空 v5 视频对账表失败：{error}"))?;
    let now = store::now_ms();
    for (key, (main_hash, engine_hash)) in values {
        if main_hash != engine_hash {
            continue;
        }
        tx.execute(
            "INSERT INTO sync_v5_video_bridge(entity_key, main_hash, engine_hash, updated_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![key, main_hash, engine_hash, now],
        )
        .map_err(|error| format!("写入 v5 视频对账行失败：{error}"))?;
    }
    tx.commit()
        .map_err(|error| format!("提交 v5 视频对账表失败：{error}"))
}

fn draft(entity: &VideoEntity, op: &str) -> TaskDraft {
    TaskDraft {
        key: entity.key.clone(),
        op: op.to_string(),
        fields: entity.fields.clone(),
        resources: if op.ends_with("delete") {
            Vec::new()
        } else {
            entity.resources.clone()
        },
    }
}

fn field_str(fields: &Value, name: &str) -> Option<String> {
    fields
        .get(name)
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn field_i64(fields: &Value, name: &str) -> Option<i64> {
    fields.get(name).and_then(Value::as_i64)
}

fn field_opt_str(fields: &Value, name: &str) -> Option<String> {
    fields.get(name).and_then(Value::as_str).map(str::to_string)
}

fn parse_channel(channel: &str) -> Result<i64, String> {
    let channel = channel.trim();
    if channel.is_empty() {
        return Err("分片 channel 为空".to_string());
    }
    let parsed: i64 = channel
        .parse()
        .map_err(|_| format!("分片 channel 非法：{channel}"))?;
    if parsed == 0 {
        return Err("分片 channel 不能为 0".to_string());
    }
    Ok(parsed)
}

struct ValidatedParts {
    main: Vec<(u32, String, i64, i64, u64)>,
    backups: Vec<(u32, u32, String, i64, i64, u64)>,
}

/// 校验并整理一份视频资源：必须存在连续合法的主分片；备份分片按协议分组校验。
fn validate_resources(resources: &[ResourceRef], context: &str) -> Result<ValidatedParts, String> {
    validate_video_parts(resources)
        .map_err(|error| format!("{context} 主分片校验失败：{error}"))?;
    validate_video_backup_parts(resources)
        .map_err(|error| format!("{context} 备份分片校验失败：{error}"))?;
    let mut main = Vec::new();
    let mut backups = Vec::new();
    for resource in resources {
        match resource.role.as_str() {
            "video_part" => {
                let part_no = resource
                    .part_no
                    .ok_or_else(|| format!("{context} 主分片缺少 part_no"))?;
                let channel = parse_channel(&resource.channel)?;
                let size = i64::try_from(resource.size)
                    .map_err(|_| format!("{context} 主分片 size 越界"))?;
                main.push((part_no, channel.to_string(), resource.message_id, size, resource.size));
            }
            "video_part_backup" => {
                let copy_no = resource
                    .copy_no
                    .filter(|value| *value > 0)
                    .ok_or_else(|| format!("{context} 备份分片缺少 copy_no"))?;
                let part_no = resource
                    .part_no
                    .ok_or_else(|| format!("{context} 备份分片缺少 part_no"))?;
                let channel = parse_channel(&resource.channel)?;
                let size = i64::try_from(resource.size)
                    .map_err(|_| format!("{context} 备份分片 size 越界"))?;
                backups.push((copy_no, part_no, channel.to_string(), resource.message_id, size, resource.size));
            }
            _ => {}
        }
    }
    main.sort_by_key(|part| part.0);
    backups.sort_by_key(|part| (part.0, part.1));
    Ok(ValidatedParts { main, backups })
}

/// 把远端视频实体写进主库；每条实体一个事务，失败整体回滚。
fn apply_remote_video(conn: &Connection, entity: &VideoEntity) -> Result<RemoteApplyOutcome, String> {
    // 只有备份、主分片缺失/不连续、channel 非法的远端实体不能当合法视频落库。
    let parts = match validate_resources(&entity.resources, &format!("远端视频 {}", entity.key)) {
        Ok(parts) => parts,
        Err(reason) => return Ok(RemoteApplyOutcome::Invalid(reason)),
    };
    let now = store::now_ms();
    let title = field_str(&entity.fields, "title");
    let doc_id = field_i64(&entity.fields, "doc_id")
        .or_else(|| entity.key.strip_prefix("doc#").and_then(|value| value.parse::<i64>().ok()));
    let duration_ms = field_i64(&entity.fields, "duration_ms");
    let width = field_i64(&entity.fields, "width");
    let height = field_i64(&entity.fields, "height");
    let cover_msg = field_i64(&entity.fields, "cover_msg");
    let cover_sha = field_opt_str(&entity.fields, "cover_sha");
    let state_msg = field_i64(&entity.fields, "state_msg");
    let created_at = field_i64(&entity.fields, "created_at").unwrap_or(0).max(0);
    let codec = field_opt_str(&entity.fields, "codec")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    // 旧 v5 端仍可能把 `views_base` / `play_base_ms` 放在 video 主实体里：只读兼容，
    // 按 MAX 合并进主库列（不会用 0 回退本地进度）；v5.1 桥自己不再发布这两个字段，
    // 新进度走 `video_progress` 域。
    let views_base = field_i64(&entity.fields, "views_base").unwrap_or(0).max(0);
    let play_base_ms = field_i64(&entity.fields, "play_base_ms").unwrap_or(0).max(0);
    let sha = field_opt_str(&entity.fields, "sha");
    let total_size: i64 = parts
        .main
        .iter()
        .try_fold(0i64, |acc, part| acc.checked_add(part.3))
        .ok_or_else(|| format!("远端视频 {} 主分片总大小溢出", entity.key))?;

    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("开启视频落库事务失败：{error}"))?;
    tx.execute(
        "INSERT INTO sync_video
            (key, doc_id, title, title_order, duration_ms, width, height, cover_msg,
             cover_sha, state_msg, deleted, meta_order, cover_order, updated_at,
             views_base, play_base_ms, sha, deleted_at, parts_purged)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0, ?4, ?4, ?11, ?12, ?13, ?14, 0, 0)
         ON CONFLICT(key) DO UPDATE SET
             doc_id = excluded.doc_id,
             title = excluded.title,
             title_order = excluded.title_order,
             duration_ms = excluded.duration_ms,
             width = excluded.width,
             height = excluded.height,
             cover_msg = excluded.cover_msg,
             cover_sha = excluded.cover_sha,
             state_msg = excluded.state_msg,
             deleted = 0,
             meta_order = excluded.meta_order,
             cover_order = excluded.cover_order,
             updated_at = excluded.updated_at,
             -- 旧字段只读兼容：远端（旧 v5 端）若带 views_base/play_base_ms，取两侧
             -- 较大值，不把本机进度冲回去；新桥下发的实体没有这两个字段（按 0 处理）。
             views_base = MAX(COALESCE(sync_video.views_base, 0), excluded.views_base),
             play_base_ms = MAX(COALESCE(sync_video.play_base_ms, 0), excluded.play_base_ms),
             sha = excluded.sha,
             deleted_at = 0,
             parts_purged = 0,
             alias_of = NULL",
        params![
            entity.key,
            doc_id,
            title,
            now,
            duration_ms,
            width,
            height,
            cover_msg,
            cover_sha,
            state_msg,
            now,
            views_base,
            play_base_ms,
            sha,
        ],
    )
    .map_err(|error| format!("写入主库视频行失败：{error}"))?;
    tx.execute(
        "DELETE FROM sync_video_part WHERE key = ?1",
        params![entity.key],
    )
    .map_err(|error| format!("清理主库视频分片失败：{error}"))?;
    tx.execute(
        "DELETE FROM sync_video_part_backup WHERE key = ?1",
        params![entity.key],
    )
    .map_err(|error| format!("清理主库视频备份分片失败：{error}"))?;
    let mut byte_start = 0i64;
    for (part_no, channel, message_id, size, _) in &parts.main {
        let next_start = byte_start
            .checked_add(*size)
            .ok_or_else(|| format!("远端视频 {} 分片偏移溢出", entity.key))?;
        tx.execute(
            "INSERT INTO sync_video_part
                (key, part_no, channel_id, message_id, byte_start, byte_len, dev, \"order\")
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, 0)",
            params![entity.key, part_no, channel, message_id, byte_start, size],
        )
        .map_err(|error| format!("写入主库视频分片失败：{error}"))?;
        byte_start = next_start;
    }
    let mut backup_starts: HashMap<u32, i64> = HashMap::new();
    for (copy_no, part_no, channel, message_id, size, _) in &parts.backups {
        let start = backup_starts.entry(*copy_no).or_insert(0);
        let next_start = start
            .checked_add(*size)
            .ok_or_else(|| format!("远端视频 {} 备份分片偏移溢出", entity.key))?;
        tx.execute(
            "INSERT INTO sync_video_part_backup
                (key, part_no, copy_no, channel_id, message_id, byte_start, byte_len, \"order\")
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
            params![entity.key, part_no, copy_no, channel, message_id, *start, size],
        )
        .map_err(|error| format!("写入主库视频备份分片失败：{error}"))?;
        *start = next_start;
    }
    tx.execute(
        "INSERT INTO sync_video_local
            (key, title, size_bytes, duration_ms, width, height, status, content_sha,
             created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'ok', ?7, ?8, ?8)
         ON CONFLICT(key) DO UPDATE SET
             title = excluded.title,
             size_bytes = excluded.size_bytes,
             duration_ms = excluded.duration_ms,
             width = excluded.width,
             height = excluded.height,
             status = 'ok',
             content_sha = excluded.content_sha,
             updated_at = excluded.updated_at",
        params![
            entity.key,
            title,
            total_size,
            duration_ms,
            width,
            height,
            sha,
            now,
        ],
    )
    .map_err(|error| format!("更新主库视频投影失败：{error}"))?;
    // v5.2 静态元数据：加入时间 / 编码。只有远端给出有效值时才覆盖本机，
    // 避免旧 v5 实体（字段缺省）把本机已有值冲掉。
    if created_at > 0 || codec.is_some() {
        tx.execute(
            "UPDATE sync_video_local
                SET created_at = CASE WHEN ?2 > 0 THEN ?2 ELSE created_at END,
                    codec = COALESCE(?3, codec)
              WHERE key = ?1",
            params![entity.key, created_at, codec],
        )
        .map_err(|error| format!("更新主库视频时间/编码失败：{error}"))?;
    }
    tx.commit()
        .map_err(|error| format!("提交视频落库事务失败：{error}"))?;
    Ok(RemoteApplyOutcome::Applied)
}

fn delete_remote_video(conn: &Connection, key: &str) -> Result<(), String> {
    let now = store::now_ms();
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("开启视频删除事务失败：{error}"))?;
    tx.execute(
        "UPDATE sync_video SET deleted = 1, deleted_at = COALESCE(deleted_at, ?2), updated_at = ?2
         WHERE key = ?1",
        params![key, now],
    )
    .map_err(|error| format!("标记主库视频删除失败：{error}"))?;
    tx.execute(
        "UPDATE sync_video_local SET status = 'deleted', updated_at = ?2 WHERE key = ?1",
        params![key, now],
    )
    .map_err(|error| format!("更新主库视频投影删除失败：{error}"))?;
    tx.commit()
        .map_err(|error| format!("提交视频删除事务失败：{error}"))
}

fn ensure_bridge_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS sync_v5_video_bridge (
            entity_key TEXT PRIMARY KEY,
            main_hash TEXT NOT NULL,
            engine_hash TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );
        -- v5.1 视频进度（协议第 5 节）。主库已有 v3 旧表 video_progress，不能同名，
        -- 所以用 sync_v5_video_progress；语义/主键与协议一致：按 (doc_id, device_id)。
        CREATE TABLE IF NOT EXISTS sync_v5_video_progress (
            doc_id      INTEGER NOT NULL,
            device_id   TEXT    NOT NULL,
            position_ms INTEGER NOT NULL,
            updated_at  INTEGER NOT NULL,
            PRIMARY KEY (doc_id, device_id)
        );
        -- 桥接簿记：每个视频“上一次看到的”本机播放寄存器位置（不是同步数据）。
        CREATE TABLE IF NOT EXISTS sync_v5_video_progress_sync (
            doc_id            INTEGER PRIMARY KEY,
            register_position INTEGER NOT NULL,
            updated_at        INTEGER NOT NULL
        );",
    )
    .map_err(|error| format!("创建 v5 视频对账表失败：{error}"))
}

/// 由最终两侧状态生成新基线：
/// - 两侧都存在且 hash 相等 → 记新基线；
/// - 两侧都存在但 hash 不等（冲突/未收敛）→ 保留旧基线，避免丢失“上次共识”；
/// - 被跳过/失败的 key → 保留旧基线；
/// - 只有一侧还存在（等待下一轮删除/恢复）→ 保留旧基线；两侧都不存在才清理。
fn build_next_baseline(
    final_main: &VideoState,
    final_engine: &VideoState,
    old: &HashMap<String, (String, String)>,
    skipped: &HashSet<String>,
) -> HashMap<String, (String, String)> {
    let mut out: HashMap<String, (String, String)> = HashMap::new();
    for (key, main_entity) in &final_main.videos {
        if is_test_key(key) || skipped.contains(key) {
            continue;
        }
        if let Some(engine_entity) = final_engine.videos.get(key) {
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
        let in_main = final_main.videos.contains_key(key);
        let in_engine = final_engine.videos.contains_key(key);
        if in_main != in_engine {
            out.insert(key.clone(), base.clone());
        }
    }
    out
}

// ---------------------------------------------------------------------------
// v5.1 视频纯进度（`video_progress` 域）
// ---------------------------------------------------------------------------

/// 主库 v4 播放寄存器里的一条本机记录。
#[derive(Clone, Copy, Debug)]
struct LocalPlayback {
    /// 本机播放位置：`sync_video_play` 本机 dev 行优先，缺失时回退旧 `play_base_ms`。
    /// `None` = 本机从未写过播放位置（不能拿它去覆盖远端/快照里的进度）。
    register_position: Option<i64>,
    /// `sync_video_local.last_played_at`（0 = 没有记录）。
    last_played_at: i64,
}

/// v5.1 `video_progress` 实体（doc_id/device_id 由 key 解析，key 是权威身份）。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ProgressEntity {
    doc_id: i64,
    device_id: String,
    position_ms: i64,
    updated_at: i64,
}

#[derive(Default)]
struct ProgressState {
    /// `progress:<doc_id>:<device_id>` → 进度实体（只含校验通过的合法实体）。
    entities: BTreeMap<String, ProgressEntity>,
    tombstones: BTreeSet<String>,
}

/// 本地进度表：`(doc_id, device_id)` → `(position_ms, updated_at)`。
type ProgressRowMap = BTreeMap<(i64, String), (i64, i64)>;

/// 取视频的精确数字 `doc_id`：
/// - `doc#<digits>` 文本键优先（19 位 document id 不经过 f64，见 `video_local` 的 951 教训）；
/// - 非 `doc#` 键（如 `local#…`）才回退 `sync_video.doc_id` 列。
///
/// 注意：`sync_video.doc_id` 列在 951 历史行上可能是被 f64 舍入过的值（v44 对齐 v3
/// 归档行），所以进度 key **以文本键为准**，不能用可能舍入的列反推。
fn derive_doc_id(key: &str, column: Option<i64>) -> Option<i64> {
    if let Some(rest) = key.strip_prefix("doc#") {
        if rest.is_empty() || !rest.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        return rest.parse::<i64>().ok().filter(|value| *value >= 0);
    }
    column.filter(|value| *value >= 0)
}

/// 读本机播放寄存器：每个视频的“本机播放位置”和最近播放时间。
///
/// `sync_video_play` 是 per-dev 的 v4 表：本机播放写的是 `settings.device.id`
/// （缺失时 `vlocal::set_progress_at` 写 `"local"`）那一行；远端 v4 进度是别的
/// dev 行，不能当成本机动作。本机行缺失时才回退旧 `play_base_ms`（v3 迁移的
/// 共享 base，只在兼容读时使用）。
fn read_local_playback(conn: &Connection) -> Result<BTreeMap<i64, LocalPlayback>, String> {
    let missing = missing_tables(conn, &PROGRESS_TABLES)?;
    if !missing.is_empty() {
        return Err(format!("主库缺少视频进度表：{}", missing.join("、")));
    }
    let local_dev = store::get_setting(conn, "device.id")
        .map_err(|error| format!("读取主库 device.id 失败：{error}"))?
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "local".to_string());
    let mut statement = conn
        .prepare(
            "SELECT s.key, s.doc_id, s.play_base_ms, COALESCE(l.last_played_at, 0),
                    (SELECT p.pos_ms FROM sync_video_play p
                      WHERE p.key = s.key AND p.dev = ?1)
             FROM sync_video s
             LEFT JOIN sync_video_local l ON l.key = s.key
             WHERE COALESCE(s.deleted, 0) = 0 AND COALESCE(s.alias_of, '') = ''
             ORDER BY s.key",
        )
        .map_err(|error| format!("读取主库本机播放进度失败：{error}"))?;
    let mut rows = statement
        .query(params![local_dev])
        .map_err(|error| format!("读取主库本机播放进度失败：{error}"))?;
    let mut out: BTreeMap<i64, LocalPlayback> = BTreeMap::new();
    while let Some(row) = rows
        .next()
        .map_err(|error| format!("读取主库本机播放进度行失败：{error}"))?
    {
        let key: String = row
            .get(0)
            .map_err(|error| format!("读取本机播放进度字段失败：{error}"))?;
        if is_test_key(&key) {
            continue;
        }
        let column: Option<i64> = row
            .get(1)
            .map_err(|error| format!("读取本机播放进度字段失败：{error}"))?;
        let play_base_ms: Option<i64> = row
            .get(2)
            .map_err(|error| format!("读取本机播放进度字段失败：{error}"))?;
        let last_played_at: i64 = row
            .get(3)
            .map_err(|error| format!("读取本机播放进度字段失败：{error}"))?;
        let local_dev_pos: Option<i64> = row
            .get(4)
            .map_err(|error| format!("读取本机播放进度字段失败：{error}"))?;
        let Some(doc_id) = derive_doc_id(&key, column) else {
            continue;
        };
        let register_position = local_dev_pos
            .or_else(|| play_base_ms.filter(|value| *value > 0))
            .map(|value| value.max(0));
        let candidate = LocalPlayback {
            register_position,
            last_played_at: last_played_at.max(0),
        };
        match out.get(&doc_id) {
            None => {
                out.insert(doc_id, candidate);
            }
            Some(existing) => {
                // 同一 doc_id 有多行（历史重复/别名遗留）：优先有本机寄存器的，
                // 其次 last_played_at 更新的；仍相同保留先出现的（key 排序确定）。
                let better = (candidate.register_position.is_some(), candidate.last_played_at)
                    > (existing.register_position.is_some(), existing.last_played_at);
                if better {
                    out.insert(doc_id, candidate);
                }
            }
        }
    }
    Ok(out)
}

/// 解析 engine 导出的 `video_progress` 域状态；脏实体/墓碑直接忽略（不 panic）。
fn parse_progress_state(value: &Value) -> ProgressState {
    let mut state = ProgressState::default();
    if let Some(entities) = value.get("entities").and_then(Value::as_array) {
        for item in entities {
            let Some(key) = item.get("key").and_then(Value::as_str) else {
                continue;
            };
            if is_test_key(key) {
                continue;
            }
            let Ok((doc_id, device_id)) = parse_video_progress_key(key) else {
                continue;
            };
            let data = item.get("data").cloned().unwrap_or(Value::Null);
            // key 是权威身份：fields 里的 doc_id/device_id 必须与 key 一致。
            let field_doc = data.get("doc_id").and_then(Value::as_i64);
            let field_dev = data.get("device_id").and_then(Value::as_str);
            if field_doc != Some(doc_id) || field_dev != Some(device_id.as_str()) {
                continue;
            }
            let (Some(position_ms), Some(updated_at)) = (
                data.get("position_ms").and_then(Value::as_i64),
                data.get("updated_at").and_then(Value::as_i64),
            ) else {
                continue;
            };
            if position_ms < 0 || updated_at < 0 {
                continue;
            }
            state.entities.insert(
                key.to_string(),
                ProgressEntity {
                    doc_id,
                    device_id,
                    position_ms,
                    updated_at,
                },
            );
        }
    }
    if let Some(tombstones) = value.get("tombstones").and_then(Value::as_array) {
        for item in tombstones {
            if let Some(key) = item.get("key").and_then(Value::as_str) {
                if !is_test_key(key) && parse_video_progress_key(key).is_ok() {
                    state.tombstones.insert(key.to_string());
                }
            }
        }
    }
    state
}

/// 进度 LWW 次序：`updated_at` 优先；完全相同时用 `position_ms` 做确定性
/// tie-break（多端应用同一组实体时结果一致）。
fn progress_rank(position_ms: i64, updated_at: i64) -> (i64, i64) {
    (updated_at, position_ms)
}

/// 把一条进度合并进本地进度表（同 key 按 LWW）；返回是否真正更新了本地行。
fn merge_progress_row(
    rows: &mut ProgressRowMap,
    doc_id: i64,
    device_id: &str,
    position_ms: i64,
    updated_at: i64,
) -> bool {
    let incoming = progress_rank(position_ms, updated_at);
    let key = (doc_id, device_id.to_string());
    match rows.get(&key) {
        Some((old_position, old_updated)) if progress_rank(*old_position, *old_updated) >= incoming => {
            false
        }
        _ => {
            rows.insert(key, (position_ms, updated_at));
            true
        }
    }
}

fn load_local_progress(conn: &Connection) -> Result<ProgressRowMap, String> {
    let mut rows = BTreeMap::new();
    let mut statement = conn
        .prepare(&format!(
            "SELECT doc_id, device_id, position_ms, updated_at FROM {PROGRESS_TABLE}
             ORDER BY doc_id, device_id"
        ))
        .map_err(|error| format!("读取 v5 视频进度表失败：{error}"))?;
    let mut result = statement
        .query([])
        .map_err(|error| format!("读取 v5 视频进度表失败：{error}"))?;
    while let Some(row) = result
        .next()
        .map_err(|error| format!("读取 v5 视频进度表行失败：{error}"))?
    {
        let doc_id: i64 = row
            .get(0)
            .map_err(|error| format!("读取 v5 视频进度字段失败：{error}"))?;
        let device_id: String = row
            .get(1)
            .map_err(|error| format!("读取 v5 视频进度字段失败：{error}"))?;
        let position_ms: i64 = row
            .get(2)
            .map_err(|error| format!("读取 v5 视频进度字段失败：{error}"))?;
        let updated_at: i64 = row
            .get(3)
            .map_err(|error| format!("读取 v5 视频进度字段失败：{error}"))?;
        rows.insert((doc_id, device_id), (position_ms, updated_at));
    }
    Ok(rows)
}

fn upsert_local_progress(
    conn: &Connection,
    doc_id: i64,
    device_id: &str,
    position_ms: i64,
    updated_at: i64,
) -> Result<(), String> {
    conn.execute(
        &format!(
            "INSERT INTO {PROGRESS_TABLE} (doc_id, device_id, position_ms, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(doc_id, device_id) DO UPDATE SET
                 position_ms = excluded.position_ms,
                 updated_at = excluded.updated_at"
        ),
        params![doc_id, device_id, position_ms, updated_at],
    )
    .map_err(|error| format!("写入 v5 视频进度表失败：{error}"))?;
    Ok(())
}

fn delete_local_progress(conn: &Connection, doc_id: i64, device_id: &str) -> Result<(), String> {
    conn.execute(
        &format!("DELETE FROM {PROGRESS_TABLE} WHERE doc_id = ?1 AND device_id = ?2"),
        params![doc_id, device_id],
    )
    .map_err(|error| format!("删除 v5 视频进度表行失败：{error}"))?;
    Ok(())
}

fn load_progress_seen(conn: &Connection) -> Result<BTreeMap<i64, i64>, String> {
    let mut out = BTreeMap::new();
    let mut statement = conn
        .prepare(&format!(
            "SELECT doc_id, register_position FROM {PROGRESS_SYNC_TABLE}"
        ))
        .map_err(|error| format!("读取 v5 视频进度簿记表失败：{error}"))?;
    let mut rows = statement
        .query([])
        .map_err(|error| format!("读取 v5 视频进度簿记表失败：{error}"))?;
    while let Some(row) = rows
        .next()
        .map_err(|error| format!("读取 v5 视频进度簿记行失败：{error}"))?
    {
        let doc_id: i64 = row
            .get(0)
            .map_err(|error| format!("读取 v5 视频进度簿记字段失败：{error}"))?;
        let position: i64 = row
            .get(1)
            .map_err(|error| format!("读取 v5 视频进度簿记字段失败：{error}"))?;
        out.insert(doc_id, position);
    }
    Ok(out)
}

fn upsert_progress_seen(
    conn: &Connection,
    doc_id: i64,
    register_position: i64,
    now_ms: i64,
) -> Result<(), String> {
    conn.execute(
        &format!(
            "INSERT INTO {PROGRESS_SYNC_TABLE} (doc_id, register_position, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(doc_id) DO UPDATE SET
                 register_position = excluded.register_position,
                 updated_at = excluded.updated_at"
        ),
        params![doc_id, register_position, now_ms],
    )
    .map_err(|error| format!("写入 v5 视频进度簿记表失败：{error}"))?;
    Ok(())
}

fn delete_progress_seen(conn: &Connection, doc_id: i64) -> Result<(), String> {
    conn.execute(
        &format!("DELETE FROM {PROGRESS_SYNC_TABLE} WHERE doc_id = ?1"),
        params![doc_id],
    )
    .map_err(|error| format!("清理 v5 视频进度簿记表失败：{error}"))?;
    Ok(())
}

/// 把每个 doc 的 LWW 胜出进度镜像到 `sync_video_play` 的 `v5` 行。
///
/// 现有 v4 读路径（`video_local::progress` / 列表 / 详情）按 `order` 最大的
/// `sync_video_play` 行读续播位置，所以胜出值变化时用 `MAX(order)+1` 写入镜像行，
/// 当前 UI 立刻看到“updated_at 最大的设备进度”。本机真正播放时
/// `mirror_local_play` / `set_progress_at` 会写更高 order 的本机 dev 行，下一次桥接
/// 再按 updated_at 重新裁决（不会回退 LWW 胜者）。
fn mirror_progress_winners(
    conn: &Connection,
    main: &VideoState,
    rows: &ProgressRowMap,
) -> Result<usize, String> {
    // 每个 doc_id 的胜出进度（updated_at 最大；tie-break position_ms）。
    let mut winners: BTreeMap<i64, (i64, i64)> = BTreeMap::new();
    for ((doc_id, _device_id), (position_ms, updated_at)) in rows {
        let candidate_rank = progress_rank(*position_ms, *updated_at);
        match winners.get(doc_id) {
            Some((old_position, old_updated))
                if progress_rank(*old_position, *old_updated) >= candidate_rank => {}
            _ => {
                winners.insert(*doc_id, (*position_ms, *updated_at));
            }
        }
    }
    if winners.is_empty() {
        return Ok(0);
    }
    // doc_id → 主库视频 key：只镜像主库当前存在的视频；同一 doc_id 多行时优先
    // `doc#` key（排序靠前），与 read_main_state 的 key 集合一致。
    let mut doc_keys: BTreeMap<i64, String> = BTreeMap::new();
    let mut keys: Vec<&String> = main.videos.keys().collect();
    keys.sort();
    for key in keys {
        let column = field_i64(&main.videos[key].fields, "doc_id");
        if let Some(doc_id) = derive_doc_id(key, column) {
            doc_keys.entry(doc_id).or_insert_with(|| key.clone());
        }
    }
    let mut mirrored = 0usize;
    for (doc_id, (position_ms, _updated_at)) in &winners {
        let Some(key) = doc_keys.get(doc_id) else {
            continue;
        };
        // 当前 UI 可见位置：order 最大的 sync_video_play 行；没有行则回退 play_base_ms。
        let visible: Option<i64> = match conn
            .query_row(
                "SELECT pos_ms FROM sync_video_play WHERE key = ?1
                 ORDER BY \"order\" DESC LIMIT 1",
                params![key],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(|error| format!("读取主库续播位置失败：{error}"))?
        {
            Some(value) => Some(value),
            None => conn
                .query_row(
                    "SELECT play_base_ms FROM sync_video WHERE key = ?1",
                    params![key],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .optional()
                .map_err(|error| format!("读取主库续播位置失败：{error}"))?
                .flatten(),
        };
        if visible == Some(*position_ms) {
            continue;
        }
        let next_order: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(\"order\"), 0) + 1 FROM sync_video_play WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .map_err(|error| format!("计算主库续播位置 order 失败：{error}"))?;
        conn.execute(
            "INSERT INTO sync_video_play (key, dev, pos_ms, \"order\")
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(key, dev) DO UPDATE SET
                 pos_ms = excluded.pos_ms,
                 \"order\" = excluded.\"order\"",
            params![key, PROGRESS_MIRROR_DEV, position_ms, next_order],
        )
        .map_err(|error| format!("镜像主库续播位置失败：{error}"))?;
        mirrored += 1;
    }
    Ok(mirrored)
}

/// 同步 v5.1 `video_progress` 域（协议第 5 节）。
///
/// 步骤：
/// 1. 门控：`engine.domain_enabled("video_progress")` 为假时直接返回（不碰表、不提交）；
/// 2. 本机播放寄存器变化 → 更新本地进度表本机设备行（`updated_at` 用当前时间；
///    第一次迁移用 `last_played_at`，避免把旧进度强行标成“刚刚更新”）；
/// 3. 远端实体 → 本地进度表：不同 device_id 是不同 key；同 key 按
///    `(updated_at, position_ms)` LWW；墓碑 remove-wins 删本地行；
/// 4. 本机设备行与 engine 实体不一致 → 提交 `progress.put`；
/// 5. 每个 doc 的胜出进度镜像进 `sync_video_play` 供现有 UI 续播。
fn sync_video_progress<T: Transport>(
    engine: &mut SyncEngine<T>,
    conn: &Connection,
    main: &VideoState,
    report: &mut VideoBridgeReport,
) -> Result<(), String> {
    let enabled = engine
        .domain_enabled(VIDEO_PROGRESS_DOMAIN)
        .map_err(|error| format!("读取 video_progress 启用状态失败：{error}"))?;
    if !enabled {
        // 门控未开（无 RootPolicy / 仍有旧 v5 设备未升级 / 引擎未注册该域）：
        // 不写进度表、不提交进度任务；旧客户端不会在任务频道看到未知域批次。
        return Ok(());
    }
    let local_device = engine
        .device_id()
        .map_err(|error| format!("读取本机 v5 设备 ID 失败：{error}"))?;
    let engine_value = engine
        .export_domain_state(VIDEO_PROGRESS_DOMAIN)
        .map_err(|error| format!("导出 v5 video_progress 状态失败：{error}"))?;
    let state = parse_progress_state(&engine_value);
    let local_playback = read_local_playback(conn)?;
    let mut rows = load_local_progress(conn)?;
    let seen = load_progress_seen(conn)?;
    let now = store::now_ms();

    // 1) 本机播放寄存器变化 → 本机设备 key 的进度行。
    let mut next_seen: BTreeMap<i64, i64> = BTreeMap::new();
    for (doc_id, playback) in &local_playback {
        let Some(register_position) = playback.register_position else {
            continue;
        };
        next_seen.insert(*doc_id, register_position);
        let own_key = video_progress_key(*doc_id, &local_device);
        if state.tombstones.contains(&own_key) {
            // 本机设备 key 已被墓碑删除（remove-wins）：不复活、不提交。
            continue;
        }
        let previous_register = seen.get(doc_id).copied();
        if previous_register == Some(register_position) {
            // 本机寄存器没变：不当作本机新动作（进度行可能来自快照/远端）。
            continue;
        }
        let row_key = (*doc_id, local_device.clone());
        let existing = rows.get(&row_key).copied();
        if register_position == 0 && existing.is_none() {
            // 本机从未有非零进度：不建空行。
            continue;
        }
        let updated_at = match (previous_register, existing) {
            // 之前见过本机寄存器、现在变了：本机刚播放/拖动，用当前时间。
            (Some(_), _) => now,
            // 第一次看到本机寄存器（升级/迁移）：优先用 last_played_at；行已存在
            // （来自快照/远端）且无 last_played_at 时保留行原时间戳，交给 LWW 裁决。
            (None, Some((_, old_updated))) => {
                if playback.last_played_at > 0 {
                    playback.last_played_at
                } else {
                    old_updated
                }
            }
            (None, None) => {
                if playback.last_played_at > 0 {
                    playback.last_played_at
                } else {
                    now
                }
            }
        };
        upsert_local_progress(conn, *doc_id, &local_device, register_position, updated_at)?;
        rows.insert(row_key, (register_position, updated_at));
    }
    // 持久化“上次看到的寄存器位置”；已不存在的视频清掉簿记行。
    let stale_seen: Vec<i64> = seen
        .keys()
        .filter(|doc_id| !next_seen.contains_key(doc_id))
        .copied()
        .collect();
    for doc_id in stale_seen {
        delete_progress_seen(conn, doc_id)?;
    }
    for (doc_id, register_position) in &next_seen {
        if seen.get(doc_id).copied() != Some(*register_position) {
            upsert_progress_seen(conn, *doc_id, *register_position, now)?;
        }
    }

    // 2) 引擎里的进度实体 → 本地进度表：按设备 key 独立 + 同 key LWW。
    //    本机行刚被步骤 1 更新时同样走 LWW：若 engine 里同 key 的值更新（时钟偏差/
    //    旧快照），让 engine 值胜出，避免本地行停在比 engine 旧的状态。
    for entity in state.entities.values() {
        if merge_progress_row(
            &mut rows,
            entity.doc_id,
            &entity.device_id,
            entity.position_ms,
            entity.updated_at,
        ) {
            upsert_local_progress(
                conn,
                entity.doc_id,
                &entity.device_id,
                entity.position_ms,
                entity.updated_at,
            )?;
            report.remote_progress_upserts += 1;
        }
    }
    // 墓碑 remove-wins：删本地行；本机 key 的墓碑已在步骤 1 阻止复活。
    for key in &state.tombstones {
        let Ok((doc_id, device_id)) = parse_video_progress_key(key) else {
            continue;
        };
        if rows.remove(&(doc_id, device_id.clone())).is_some() {
            delete_local_progress(conn, doc_id, &device_id)?;
            report.remote_progress_deletes += 1;
        }
    }

    // 3) 本机设备行与 engine 实体不一致 → 提交 progress.put。
    let mut drafts: Vec<TaskDraft> = Vec::new();
    for ((doc_id, device_id), (position_ms, updated_at)) in &rows {
        if device_id != &local_device {
            continue;
        }
        let key = video_progress_key(*doc_id, &local_device);
        if state.tombstones.contains(&key) {
            continue;
        }
        match state.entities.get(&key) {
            Some(entity)
                if entity.position_ms == *position_ms && entity.updated_at == *updated_at =>
            {
                continue;
            }
            Some(entity)
                if progress_rank(entity.position_ms, entity.updated_at)
                    > progress_rank(*position_ms, *updated_at) =>
            {
                // 防御：engine 里同 key 更新（时钟偏差/旧快照）时不用旧值回写。
                continue;
            }
            _ => {}
        }
        drafts.push(TaskDraft {
            key,
            op: "progress.put".to_string(),
            fields: json!({
                "kind": "video_progress",
                "doc_id": doc_id,
                "device_id": local_device,
                "position_ms": position_ms,
                "updated_at": updated_at,
            }),
            resources: Vec::new(),
        });
    }
    if !drafts.is_empty() {
        let submitted = drafts.len();
        engine
            .submit_local_change(VIDEO_PROGRESS_DOMAIN, drafts)
            .map_err(|error| format!("提交本地视频进度到 v5 失败：{error}"))?;
        report.local_progress_upserts += submitted;
    }

    // 4) 胜出进度镜像进 v4 读路径（UI 续播位置）。
    report.progress_mirrored = mirror_progress_winners(conn, main, &rows)?;
    report.progress_rows = rows.len();
    Ok(())
}

// ---------------------------------------------------------------------------
// v5.2 共享视频活动（video_activity）：每个视频一条，不按设备拆分
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ActivityEntity {
    doc_id: i64,
    views_total: i64,
    last_played_at: i64,
    position_ms: i64,
    position_updated_at: i64,
    pinned: bool,
    hidden: bool,
    updated_at: i64,
}

#[derive(Default)]
struct ActivityState {
    entities: BTreeMap<i64, ActivityEntity>,
    tombstones: BTreeSet<i64>,
}

fn parse_activity_state(value: &Value) -> ActivityState {
    let mut state = ActivityState::default();
    if let Some(entities) = value.get("entities").and_then(Value::as_array) {
        for item in entities {
            let Some(key) = item.get("key").and_then(Value::as_str) else {
                continue;
            };
            if is_test_key(key) {
                continue;
            }
            let Ok(doc_id) = parse_video_activity_key(key) else {
                continue;
            };
            let data = item.get("data").cloned().unwrap_or(Value::Null);
            if data.get("doc_id").and_then(Value::as_i64) != Some(doc_id) {
                continue;
            }
            let number = |name: &str| -> Option<i64> {
                let value = data.get(name).and_then(Value::as_i64).unwrap_or(0);
                (value >= 0).then_some(value)
            };
            let (Some(views_total), Some(last_played_at), Some(position_ms),
                 Some(position_updated_at), Some(updated_at)) = (
                number("views_total"),
                number("last_played_at"),
                number("position_ms"),
                number("position_updated_at"),
                number("updated_at"),
            ) else {
                continue;
            };
            state.entities.insert(
                doc_id,
                ActivityEntity {
                    doc_id,
                    views_total,
                    last_played_at,
                    position_ms,
                    position_updated_at,
                    pinned: data
                        .get("pinned")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    hidden: data
                        .get("hidden")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    updated_at,
                },
            );
        }
    }
    if let Some(tombstones) = value.get("tombstones").and_then(Value::as_array) {
        for item in tombstones {
            if let Some(key) = item.get("key").and_then(Value::as_str) {
                if let Ok(doc_id) = parse_video_activity_key(key) {
                    state.tombstones.insert(doc_id);
                }
            }
        }
    }
    state
}

fn activity_is_empty(row: &VideoActivityRow) -> bool {
    row.views_total <= 0
        && row.last_played_at <= 0
        && row.position_ms <= 0
        && !row.pinned
        && !row.hidden
}

fn activity_from_entity(_doc_id: i64, remote: &ActivityEntity) -> VideoActivityRow {
    VideoActivityRow {
        // key 由主库视频键决定，调用方填入；这里先留空。
        key: String::new(),
        views_total: remote.views_total,
        last_played_at: remote.last_played_at,
        position_ms: remote.position_ms,
        position_updated_at: remote.position_updated_at,
        pinned: remote.pinned,
        hidden: remote.hidden,
        updated_at: remote.updated_at,
        ..VideoActivityRow::default()
    }
}

/// 把 engine 活动记录合并进本地行。与 `wenman-sync-v5` 的
/// `merge_video_activity` 保持同一规则，保证两端独立合并结果一致。
fn merge_activity_row(row: &mut VideoActivityRow, remote: &ActivityEntity) -> bool {
    let before = row.clone();
    row.views_total = row.views_total.max(remote.views_total);
    row.last_played_at = row.last_played_at.max(remote.last_played_at);
    if remote.position_updated_at > row.position_updated_at
        || (remote.position_updated_at == row.position_updated_at
            && remote.position_ms > row.position_ms)
    {
        row.position_ms = remote.position_ms;
        row.position_updated_at = remote.position_updated_at;
    }
    if remote.updated_at > row.updated_at {
        row.pinned = remote.pinned;
        row.hidden = remote.hidden;
    }
    row.updated_at = row.updated_at.max(remote.updated_at);
    *row != before
}

fn activity_row_matches_entity(row: &VideoActivityRow, entity: &ActivityEntity) -> bool {
    row.views_total == entity.views_total
        && row.last_played_at == entity.last_played_at
        && row.position_ms == entity.position_ms
        && row.position_updated_at == entity.position_updated_at
        && row.pinned == entity.pinned
        && row.hidden == entity.hidden
        && row.updated_at == entity.updated_at
}

fn activity_draft(doc_id: i64, row: &VideoActivityRow) -> TaskDraft {
    TaskDraft {
        key: video_activity_key(doc_id),
        op: "activity.put".to_string(),
        fields: json!({
            "kind": "video_activity",
            "doc_id": doc_id,
            "views_total": row.views_total,
            "last_played_at": row.last_played_at,
            "position_ms": row.position_ms,
            "position_updated_at": row.position_updated_at,
            "pinned": row.pinned,
            "hidden": row.hidden,
            "updated_at": row.updated_at,
        }),
        resources: Vec::new(),
    }
}

fn sync_video_activity<T: Transport>(
    engine: &mut SyncEngine<T>,
    conn: &Connection,
    main: &VideoState,
    report: &mut VideoBridgeReport,
) -> Result<(), String> {
    let enabled = engine
        .domain_enabled(VIDEO_ACTIVITY_DOMAIN)
        .map_err(|error| format!("读取 video_activity 启用状态失败：{error}"))?;
    if !enabled {
        return Ok(());
    }
    let engine_value = engine
        .export_domain_state(VIDEO_ACTIVITY_DOMAIN)
        .map_err(|error| format!("导出 v5 video_activity 状态失败：{error}"))?;
    let state = parse_activity_state(&engine_value);

    // 只处理当前仍存在的视频；同一 doc_id 多行时优先 `doc#` 键（字典序）。
    let mut doc_keys: BTreeMap<i64, String> = BTreeMap::new();
    let mut keys: Vec<&String> = main.videos.keys().collect();
    keys.sort();
    for key in keys {
        if is_test_key(key) {
            continue;
        }
        let column = field_i64(&main.videos[key].fields, "doc_id");
        if let Some(doc_id) = derive_doc_id(key, column) {
            doc_keys.entry(doc_id).or_insert_with(|| key.clone());
        }
    }

    // 1) 播种：本地活动表没有该视频的行时，先从旧 v4 字段生成一条（用于升级时
    //    保留本机的续播/最近播放/旧观看数）。随后与 engine 的共享实体按字段合并：
    //    观看数/最近播放取大、进度按时间戳 LWW，避免覆盖另一台设备更新的记录。
    for (doc_id, key) in &doc_keys {
        if state.tombstones.contains(doc_id) {
            if vlocal::video_activity_for_key(conn, key)
                .map_err(|error| error.to_string())?
                .is_some()
            {
                vlocal::delete_video_activity(conn, key)
                    .map_err(|error| format!("清理 v5 视频活动行失败：{error}"))?;
                report.remote_activity_deletes += 1;
            }
            continue;
        }
        if vlocal::video_activity_for_key(conn, key)
            .map_err(|error| error.to_string())?
            .is_some()
        {
            continue;
        }
        if let Some(seeded) =
            vlocal::seed_video_activity(conn, key).map_err(|error| error.to_string())?
        {
            if activity_is_empty(&seeded) {
                // 完全没有任何活动数据的视频不必占一条活动实体；第一次播放时再创建。
                vlocal::delete_video_activity(conn, key)
                    .map_err(|error| format!("清理空 v5 视频活动行失败：{error}"))?;
            } else {
                report.activity_seeded += 1;
            }
        }
    }

    // 2) 远端活动 → 本地（字段级合并，保留本机更新时间更晚的本地变更）。
    for (doc_id, entity) in &state.entities {
        let Some(key) = doc_keys.get(doc_id) else {
            continue;
        };
        if state.tombstones.contains(doc_id) {
            continue;
        }
        let existing = vlocal::video_activity_for_key(conn, key)
            .map_err(|error| format!("读取 v5 视频活动行失败：{error}"))?;
        let existed = existing.is_some();
        let mut row = existing.unwrap_or_else(|| {
            let mut row = activity_from_entity(*doc_id, entity);
            row.key = key.clone();
            row
        });
        let changed = merge_activity_row(&mut row, entity);
        if changed || !existed {
            vlocal::upsert_video_activity(conn, &row)
                .map_err(|error| format!("写入 v5 视频活动行失败：{error}"))?;
            report.remote_activity_upserts += 1;
        }
    }

    // 3) 本地活动 → engine（尚未发出或比 engine 更新的本机变更）。
    let mut drafts: Vec<TaskDraft> = Vec::new();
    for (doc_id, key) in &doc_keys {
        if state.tombstones.contains(doc_id) {
            continue;
        }
        let Some(row) = vlocal::video_activity_for_key(conn, key)
            .map_err(|error| format!("读取 v5 视频活动行失败：{error}"))?
        else {
            continue;
        };
        if activity_is_empty(&row) {
            continue;
        }
        if let Some(entity) = state.entities.get(doc_id) {
            if activity_row_matches_entity(&row, entity) {
                continue;
            }
        }
        drafts.push(activity_draft(*doc_id, &row));
    }
    if !drafts.is_empty() {
        let submitted = drafts.len();
        engine
            .submit_local_change(VIDEO_ACTIVITY_DOMAIN, drafts)
            .map_err(|error| format!("提交本地视频活动到 v5 失败：{error}"))?;
        report.local_activity_upserts += submitted;
    }

    // 4) 保持旧 UI/旧回归测试能看到的 flags 与最近播放字段一致（只读兼容的镜像列）。
    //    `sync_v5_video_activity` 才是共享真源；旧 v4 的逐设备观看表不再参与新排序。
    for (doc_id, key) in &doc_keys {
        let Some(row) = vlocal::video_activity_for_key(conn, key)
            .map_err(|error| format!("读取 v5 视频活动行失败：{error}"))?
        else {
            continue;
        };
        let _ = doc_id;
        conn.execute(
            "UPDATE sync_video_local
                SET pinned = ?2, hidden = ?3, last_played_at = ?4
              WHERE key = ?1",
            params![key, row.pinned as i64, row.hidden as i64, row.last_played_at],
        )
        .map_err(|error| format!("同步视频活动到旧本机投影失败：{error}"))?;
    }

    report.activity_rows = vlocal::list_video_activity(conn)
        .map_err(|error| format!("统计 v5 视频活动行失败：{error}"))?
        .len();
    Ok(())
}

/// 把 engine 已有的 `created_at` / `codec` 反向同步到主库本机列。
///
/// v5.2 新字段不能靠旧版本生成的桥接基线直接判冲突：已升级的设备可能先从
/// 远端拿到这两个字段（它们是迁移后的权威来源），另一台设备还没有升级时
/// 本机旧值仍可能不同。规则是：**engine 已有有效新字段时以 engine 为准**；
/// engine 没有时保留本机值，由本机在下一轮提交（首次迁移由最先升级的设备播种）。
/// 这段必须在两侧 hash 对比前执行，否则第一轮会被误判成“两边都改且冲突”。
fn adopt_engine_video_extras(
    conn: &Connection,
    main: &mut VideoState,
    engine_state: &VideoState,
) -> Result<usize, String> {
    let mut updates: Vec<(String, Option<i64>, Option<String>)> = Vec::new();
    for (key, main_entity) in main.videos.iter_mut() {
        let Some(engine_entity) = engine_state.videos.get(key) else {
            continue;
        };
        let remote_created = field_i64(&engine_entity.fields, "created_at")
            .unwrap_or(0)
            .max(0);
        let remote_codec = field_opt_str(&engine_entity.fields, "codec")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let local_created = field_i64(&main_entity.fields, "created_at")
            .unwrap_or(0)
            .max(0);
        let local_codec = field_opt_str(&main_entity.fields, "codec")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let created = if remote_created > 0 {
            remote_created
        } else {
            local_created
        };
        let codec = remote_codec.clone().or(local_codec.clone());
        if created != local_created || codec != local_codec {
            if let Some(object) = main_entity.fields.as_object_mut() {
                object.insert(
                    "created_at".to_string(),
                    if created > 0 {
                        Value::from(created)
                    } else {
                        Value::Null
                    },
                );
                object.insert(
                    "codec".to_string(),
                    codec.clone().map(Value::String).unwrap_or(Value::Null),
                );
            }
            updates.push((key.clone(), Some(created), codec));
        }
    }
    for (key, created, codec) in &updates {
        conn.execute(
            "UPDATE sync_video_local
                SET created_at = CASE WHEN ?2 > 0 THEN ?2 ELSE created_at END,
                    codec = ?3
              WHERE key = ?1",
            params![key, created.unwrap_or(0), codec],
        )
        .map_err(|error| format!("同步视频时间/编码到主库失败：{error}"))?;
    }
    Ok(updates.len())
}

/// 把主线 v4 视频真实投影与 v5 video 域对账。返回本次变更统计。
///
/// 读主库失败/不完整时返回 `Ok(report)` 且 `skipped=true`：不提交删除、不推进基线。
pub fn bridge_video<T: Transport>(
    engine: &mut SyncEngine<T>,
    main_db_path: &Path,
) -> Result<VideoBridgeReport, String> {
    let conn = match store::open_db(main_db_path) {
        Ok(conn) => conn,
        Err(error) => {
            return Ok(skipped_report(format!(
                "打开主库视频桥接数据库失败：{error}"
            )))
        }
    };
    if let Err(error) = ensure_bridge_schema(&conn) {
        return Ok(skipped_report(error));
    }
    let baseline = match load_baseline(&conn) {
        Ok(baseline) => baseline,
        Err(error) => return Ok(skipped_report(error)),
    };
    let mut main = match read_main_state_with_conn(&conn) {
        Ok(state) => state,
        Err(error) => return Ok(skipped_report(format!("读取主库视频状态失败：{error}"))),
    };
    let engine_value = match engine.export_domain_state("video") {
        Ok(value) => value,
        Err(error) => {
            return Ok(skipped_report(format!("导出 v5 video 状态失败：{error}")))
        }
    };
    let engine_state = parse_engine_state(&engine_value);
    // v5.2 新元数据字段的迁移优先级：engine 已有有效值时以 engine 为准，先写回本机
    // 后再参与双方 hash 对比，避免第一步升级时被旧基线误判成整条视频冲突。
    if let Err(error) = adopt_engine_video_extras(&conn, &mut main, &engine_state) {
        return Ok(skipped_report(error));
    }

    let mut report = VideoBridgeReport::default();
    let mut local_upserts: Vec<VideoEntity> = Vec::new();
    let mut local_deletes: Vec<String> = Vec::new();
    let mut remote_upserts: Vec<VideoEntity> = Vec::new();
    let mut remote_deletes: Vec<String> = Vec::new();

    let keys: BTreeSet<String> = main
        .videos
        .keys()
        .chain(engine_state.videos.keys())
        .chain(baseline.keys())
        .chain(engine_state.tombstones.iter())
        .cloned()
        .collect();
    for key in keys {
        if is_test_key(&key) {
            continue;
        }
        let main_entity = main.videos.get(&key);
        let engine_entity = engine_state.videos.get(&key);
        let base = baseline.get(&key);
        if engine_state.tombstones.contains(&key) {
            // 墓碑优先：远端删除已进 engine，主库还有行就回写删除。
            if main_entity.is_some() {
                remote_deletes.push(key);
            }
            continue;
        }
        match (main_entity, engine_entity) {
            (Some(main_e), Some(engine_e)) => {
                let main_hash = entity_hash(main_e);
                let engine_hash = entity_hash(engine_e);
                if let Some((base_main, base_engine)) = base {
                    let main_changed = &main_hash != base_main;
                    let engine_changed = &engine_hash != base_engine;
                    if main_changed && !engine_changed {
                        local_upserts.push(main_e.clone());
                    } else if engine_changed && !main_changed {
                        remote_upserts.push(engine_e.clone());
                    } else if main_changed && engine_changed && main_hash != engine_hash {
                        report.conflicts += 1;
                        local_upserts.push(main_e.clone());
                    }
                } else if main_hash != engine_hash {
                    // 首次接入：engine 已有实体优先，回写主库。
                    remote_upserts.push(engine_e.clone());
                }
            }
            (Some(main_e), None) => {
                // 引擎里没有该实体且不是墓碑：可能是首次接入，也可能是 engine 状态被重置。
                // 主库仍明确存在 → 重新提交本地状态，绝不能反过来删本地。
                local_upserts.push(main_e.clone());
            }
            (None, Some(engine_e)) => {
                if main.deleted_keys.contains(&key) {
                    // 主库明确有删除标记：本地删除优先，提交删除（而不是把已删视频复活）。
                    local_deletes.push(key);
                } else if base.is_some() {
                    // 上次对账时两侧都有，现在主库没了：本地删除。
                    local_deletes.push(key);
                } else {
                    // 远端新视频。
                    remote_upserts.push(engine_e.clone());
                }
            }
            (None, None) => {}
        }
    }

    let mut skipped_keys: HashSet<String> = HashSet::new();
    let mut first_error: Option<String> = None;

    for entity in &remote_upserts {
        match apply_remote_video(&conn, entity) {
            Ok(RemoteApplyOutcome::Applied) => report.remote_upserts += 1,
            Ok(RemoteApplyOutcome::Invalid(reason)) => {
                skipped_keys.insert(entity.key.clone());
                first_error.get_or_insert(reason);
            }
            Err(error) => {
                skipped_keys.insert(entity.key.clone());
                first_error.get_or_insert(error);
            }
        }
    }
    for key in &remote_deletes {
        match delete_remote_video(&conn, key) {
            Ok(()) => report.remote_deletes += 1,
            Err(error) => {
                skipped_keys.insert(key.clone());
                first_error.get_or_insert(error);
            }
        }
    }

    // 提交本地 upsert 前再校验一次资源：只有备份/主分片不完整/备份组非法的实体不下发，
    // 也避免一个非法 op 让整批 submit_local_change 失败（引擎会整批回滚）。
    let mut valid_local_upserts: Vec<VideoEntity> = Vec::new();
    for entity in &local_upserts {
        match validate_resources(&entity.resources, &format!("本地视频 {}", entity.key)) {
            Ok(_) => valid_local_upserts.push(entity.clone()),
            Err(reason) => {
                skipped_keys.insert(entity.key.clone());
                first_error.get_or_insert(reason);
            }
        }
    }

    if !local_deletes.is_empty() {
        let drafts: Vec<TaskDraft> = local_deletes
            .iter()
            .map(|key| TaskDraft {
                key: key.clone(),
                op: "video.delete".to_string(),
                fields: Value::Object(Map::new()),
                resources: Vec::new(),
            })
            .collect();
        if let Err(error) = engine.submit_local_change("video", drafts) {
            report.error = Some(format!("提交本地视频删除到 v5 失败：{error}"));
            report.skipped = true;
            eprintln!("wenman: v5 视频桥：{}", report.error.as_deref().unwrap_or(""));
            // 提交失败：不更新基线（保留旧基线，下一轮重试）。
            return Ok(report);
        }
        report.local_deletes = local_deletes.len();
    }
    if !valid_local_upserts.is_empty() {
        let drafts: Vec<TaskDraft> = valid_local_upserts
            .iter()
            .map(|entity| draft(entity, "video.set"))
            .collect();
        if let Err(error) = engine.submit_local_change("video", drafts) {
            report.error = Some(format!("提交本地视频到 v5 失败：{error}"));
            report.skipped = true;
            eprintln!("wenman: v5 视频桥：{}", report.error.as_deref().unwrap_or(""));
            // 提交失败：不更新基线（保留旧基线，下一轮重试）。
            return Ok(report);
        }
        report.local_upserts = valid_local_upserts.len();
    }

    let final_main = match read_main_state_with_conn(&conn) {
        Ok(state) => state,
        Err(error) => {
            report.error = Some(format!("读取主库视频状态失败：{error}"));
            report.skipped = true;
            return Ok(report);
        }
    };
    let final_engine_value = match engine.export_domain_state("video") {
        Ok(value) => value,
        Err(error) => {
            report.error = Some(format!("导出 v5 video 状态失败：{error}"));
            report.skipped = true;
            return Ok(report);
        }
    };
    let final_engine = parse_engine_state(&final_engine_value);
    let new_baseline = build_next_baseline(&final_main, &final_engine, &baseline, &skipped_keys);
    if let Err(error) = store_baseline(&conn, &new_baseline) {
        report.error = Some(error);
        report.skipped = true;
        return Ok(report);
    }
    report.baseline_rows = new_baseline.len();
    // v5.2 共享视频活动：放在视频主实体对账之后（活动失败不影响已完成的视频基线；
    // 下一轮会重试活动）。新域无需 RootPolicy，注册后即启用。
    if let Err(error) = sync_video_activity(engine, &conn, &final_main, &mut report) {
        first_error.get_or_insert(error);
    }
    if let Some(error) = first_error {
        report.error = Some(error);
    }
    report.skipped = report.skipped || !skipped_keys.is_empty() || report.error.is_some();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wenman_sync_v5::auth::DeviceKey;
    use wenman_sync_v5::model::now_ms;
    use wenman_sync_v5::{
        MemoryTransport, SyncEngine, VideoActivityDomainAdapter, VideoDomainAdapter,
        VideoProgressDomainAdapter,
    };

    fn temp_db(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wenman-v5-video-bridge-{}-{}-{}",
            name,
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("wenman.db")
    }

    fn seed_video(path: &Path) {
        let conn = store::open_db(path).unwrap();
        let key = "doc#9001";
        conn.execute(
            "INSERT INTO sync_video (key, doc_id, title, title_order, duration_ms, cover_msg,
                cover_sha, deleted, meta_order, updated_at, views_base, play_base_ms)
             VALUES (?1, 9001, 'video one', 1, 120000, 77, 'cover-sha-1', 0, 1, 1, 3, 45)",
            params![key],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_video_part (key, part_no, channel_id, message_id, byte_start, byte_len)
             VALUES (?1, 0, -100777, 901, 0, 100), (?1, 1, -100777, 902, 100, 200)",
            params![key],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_video_local (key, title, size_bytes, duration_ms, status, created_at, updated_at)
             VALUES (?1, 'video one', 300, 120000, 'ok', 1, 1)",
            params![key],
        )
        .unwrap();
    }

    fn make_engine(transport: &MemoryTransport, name: &str) -> SyncEngine<MemoryTransport> {
        let mut engine = SyncEngine::open_in_memory(transport.clone(), name, "test").unwrap();
        engine.register_domain(Box::new(VideoDomainAdapter)).unwrap();
        engine.onboard(now_ms()).unwrap();
        engine
    }

    fn make_activity_engine(
        transport: &MemoryTransport,
        name: &str,
    ) -> SyncEngine<MemoryTransport> {
        let mut engine = SyncEngine::open_in_memory(transport.clone(), name, "test").unwrap();
        engine.register_domain(Box::new(VideoDomainAdapter)).unwrap();
        engine
            .register_domain(Box::new(VideoActivityDomainAdapter))
            .unwrap();
        engine.onboard(now_ms()).unwrap();
        engine
    }

    fn baseline_rows(path: &Path) -> i64 {
        store::open_db(path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM sync_v5_video_bridge", [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    /// 把本地视频通过 v5 同步到另一端并完成落库，返回两端引擎。
    fn sync_once(
        transport: &MemoryTransport,
        db_a: &Path,
        db_b: &Path,
    ) -> (
        SyncEngine<MemoryTransport>,
        SyncEngine<MemoryTransport>,
        VideoBridgeReport,
        VideoBridgeReport,
    ) {
        let mut a = make_engine(transport, "desktop");
        let mut b = make_engine(transport, "phone");
        let r1 = bridge_video(&mut a, db_a).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let r2 = bridge_video(&mut b, db_b).unwrap();
        (a, b, r1, r2)
    }

    // ---- v5.1 video_progress 测试辅助 ----

    /// v5.1 视频引擎：注册 video + video_progress 两个域，带签名密钥（v5.1 能力）。
    fn make_progress_engine(
        transport: &MemoryTransport,
        name: &str,
    ) -> SyncEngine<MemoryTransport> {
        let mut engine = SyncEngine::open_in_memory(transport.clone(), name, "test").unwrap();
        engine.register_domain(Box::new(VideoDomainAdapter)).unwrap();
        engine
            .register_domain(Box::new(VideoProgressDomainAdapter))
            .unwrap();
        engine.set_auth_key(DeviceKey::generate().unwrap());
        engine.onboard(now_ms()).unwrap();
        engine
    }

    /// 打开 video_progress 门控：a 发布 RootPolicy（a 注册了新域 → schemas 含
    /// video_progress）并批准 b；双方心跳把 v5.1 能力写进设备表。
    fn open_progress_gate(
        a: &mut SyncEngine<MemoryTransport>,
        b: &mut SyncEngine<MemoryTransport>,
    ) {
        let now = now_ms();
        a.publish_root_policy(None, 1).unwrap();
        a.approve_device(&b.device_id().unwrap()).unwrap();
        a.tick(now).unwrap();
        b.tick(now + 1).unwrap();
    }

    /// 写主库本机播放寄存器（v4 `sync_video_play` 本机 dev 行 + `last_played_at`）。
    fn set_local_playback(path: &Path, key: &str, position_ms: i64) {
        let conn = store::open_db(path).unwrap();
        store::set_setting(&conn, "device.id", "main-dev").unwrap();
        let next_order: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(\"order\"), 0) + 1 FROM sync_video_play WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO sync_video_play (key, dev, pos_ms, \"order\")
             VALUES (?1, 'main-dev', ?2, ?3)
             ON CONFLICT(key, dev) DO UPDATE SET
                 pos_ms = excluded.pos_ms, \"order\" = excluded.\"order\"",
            params![key, position_ms, next_order],
        )
        .unwrap();
        conn.execute(
            "UPDATE sync_video_local SET last_played_at = ?2 WHERE key = ?1",
            params![key, now_ms()],
        )
        .unwrap();
    }

    fn progress_rows(path: &Path) -> BTreeMap<(i64, String), (i64, i64)> {
        let conn = store::open_db(path).unwrap();
        load_local_progress(&conn).unwrap()
    }

    /// 现有 v4 读路径（`video_local::progress`）看到的续播位置：order 最大行，
    /// 没有则回退 `play_base_ms`。
    fn ui_resume_position(path: &Path, key: &str) -> Option<i64> {
        let conn = store::open_db(path).unwrap();
        let play: Option<i64> = conn
            .query_row(
                "SELECT pos_ms FROM sync_video_play WHERE key = ?1
                 ORDER BY \"order\" DESC LIMIT 1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        match play {
            Some(value) => Some(value),
            None => conn
                .query_row(
                    "SELECT play_base_ms FROM sync_video WHERE key = ?1",
                    params![key],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .optional()
                .unwrap()
                .flatten(),
        }
    }

    fn seeded_video_parts() -> Vec<ResourceRef> {
        vec![
            ResourceRef {
                role: "video_part".to_string(),
                part_no: Some(0),
                copy_no: None,
                channel: "-100777".to_string(),
                message_id: 901,
                size: 100,
                sha256: None,
                mime: Some("video/mp4".to_string()),
            },
            ResourceRef {
                role: "video_part".to_string(),
                part_no: Some(1),
                copy_no: None,
                channel: "-100777".to_string(),
                message_id: 902,
                size: 200,
                sha256: None,
                mime: Some("video/mp4".to_string()),
            },
        ]
    }

    #[test]
    fn real_video_bridge_round_trips_and_delete() {
        let db_a = temp_db("a");
        let db_b = temp_db("b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_video(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");

        let r1 = bridge_video(&mut a, &db_a).unwrap();
        assert_eq!(r1.local_upserts, 1);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let r2 = bridge_video(&mut b, &db_b).unwrap();
        assert_eq!(r2.remote_upserts, 1);
        let conn_b = store::open_db(&db_b).unwrap();
        let title: Option<String> = conn_b
            .query_row(
                "SELECT title FROM sync_video WHERE key = 'doc#9001'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(title.as_deref(), Some("video one"));
        let parts: i64 = conn_b
            .query_row(
                "SELECT COUNT(*) FROM sync_video_part WHERE key = 'doc#9001'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(parts, 2);
        // v5.1 起播放进度不再随 video 主实体传输；首次落库进度为 0，
        // 进度由独立的 video_progress 域/本机播放寄存器负责。
        let progress: (i64, i64) = conn_b
            .query_row(
                "SELECT views_base, play_base_ms FROM sync_video WHERE key = 'doc#9001'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(progress, (0, 0));
        drop(conn_b);

        store::open_db(&db_a)
            .unwrap()
            .execute(
                "UPDATE sync_video SET title = 'video two' WHERE key = 'doc#9001'",
                [],
            )
            .unwrap();
        let r3 = bridge_video(&mut a, &db_a).unwrap();
        assert_eq!(r3.local_upserts, 1);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let r4 = bridge_video(&mut b, &db_b).unwrap();
        assert_eq!(r4.remote_upserts, 1);
        let title_b: Option<String> = store::open_db(&db_b)
            .unwrap()
            .query_row(
                "SELECT title FROM sync_video WHERE key = 'doc#9001'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(title_b.as_deref(), Some("video two"));

        store::open_db(&db_b)
            .unwrap()
            .execute(
                "UPDATE sync_video SET deleted = 1, deleted_at = 999 WHERE key = 'doc#9001'",
                [],
            )
            .unwrap();
        let r5 = bridge_video(&mut b, &db_b).unwrap();
        assert_eq!(r5.local_deletes, 1);
        b.tick(now_ms()).unwrap();
        a.tick(now_ms()).unwrap();
        let r6 = bridge_video(&mut a, &db_a).unwrap();
        assert_eq!(r6.remote_deletes, 1);
        let deleted: i64 = store::open_db(&db_a)
            .unwrap()
            .query_row(
                "SELECT deleted FROM sync_video WHERE key = 'doc#9001'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(deleted, 1);

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn video_progress_is_mergeable_and_not_part_of_entity_hash() {
        let db_a = temp_db("progress-a");
        let db_b = temp_db("progress-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_video(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        assert_eq!(bridge_video(&mut a, &db_a).unwrap().local_upserts, 1);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        assert_eq!(bridge_video(&mut b, &db_b).unwrap().remote_upserts, 1);
        assert_eq!(baseline_rows(&db_a), 1);
        assert_eq!(baseline_rows(&db_b), 1);

        // B 本地播放进度前进：不应产生任何 upsert/冲突。
        store::open_db(&db_b)
            .unwrap()
            .execute(
                "UPDATE sync_video SET views_base = 10, play_base_ms = 500 WHERE key = 'doc#9001'",
                [],
            )
            .unwrap();
        let rb = bridge_video(&mut b, &db_b).unwrap();
        assert_eq!(rb.local_upserts, 0);
        assert_eq!(rb.conflicts, 0);
        assert_eq!(rb.local_deletes, 0);

        // A 也各自前进：同样不产生整视频冲突。
        store::open_db(&db_a)
            .unwrap()
            .execute(
                "UPDATE sync_video SET views_base = 7, play_base_ms = 300 WHERE key = 'doc#9001'",
                [],
            )
            .unwrap();
        let ra = bridge_video(&mut a, &db_a).unwrap();
        assert_eq!(ra.local_upserts, 0);
        assert_eq!(ra.conflicts, 0);
        assert_eq!(ra.local_deletes, 0);

        // 真正的元数据变化仍会同步，且进度按 MAX 合并，不回退较新进度。
        store::open_db(&db_a)
            .unwrap()
            .execute(
                "UPDATE sync_video SET title = 'video progress merged' WHERE key = 'doc#9001'",
                [],
            )
            .unwrap();
        assert_eq!(bridge_video(&mut a, &db_a).unwrap().local_upserts, 1);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb2 = bridge_video(&mut b, &db_b).unwrap();
        assert_eq!(rb2.remote_upserts, 1);
        let progress: (i64, i64, String) = store::open_db(&db_b)
            .unwrap()
            .query_row(
                "SELECT views_base, play_base_ms, title FROM sync_video WHERE key = 'doc#9001'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(progress, (10, 500, "video progress merged".to_string()));

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn video_incomplete_main_parts_skips_round_without_delete() {
        let db_a = temp_db("partial-a");
        let db_b = temp_db("partial-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_video(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        assert_eq!(bridge_video(&mut a, &db_a).unwrap().local_upserts, 1);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        assert_eq!(bridge_video(&mut b, &db_b).unwrap().remote_upserts, 1);
        assert_eq!(baseline_rows(&db_a), 1);
        assert_eq!(baseline_rows(&db_b), 1);

        // A 的主分片缺了第 0 块（只剩 part_no=1，不连续；模拟写入中途/库损坏）。
        store::open_db(&db_a)
            .unwrap()
            .execute("DELETE FROM sync_video_part WHERE key = 'doc#9001' AND part_no = 0", [])
            .unwrap();
        let before = baseline_rows(&db_a);
        let report = bridge_video(&mut a, &db_a).unwrap();
        assert!(report.skipped, "不完整主分片应跳过本轮");
        assert!(report.error.is_some());
        assert_eq!(report.local_upserts, 0);
        assert_eq!(report.local_deletes, 0);
        assert_eq!(report.remote_deletes, 0);
        assert_eq!(baseline_rows(&db_a), before, "跳过本轮不能改基线");

        // 引擎里也不能出现墓碑（否则另一端的视频会被误删）。
        let state = a.export_domain_state("video").unwrap();
        assert!(state["tombstones"].as_array().unwrap().is_empty());
        // B 没收到 delete，本地仍是在播视频。
        let deleted_b: i64 = store::open_db(&db_b)
            .unwrap()
            .query_row(
                "SELECT deleted FROM sync_video WHERE key = 'doc#9001'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(deleted_b, 0);

        // 恢复分片后，真实的本地删除仍能提交删除。
        store::open_db(&db_a)
            .unwrap()
            .execute(
                "INSERT INTO sync_video_part (key, part_no, channel_id, message_id, byte_start, byte_len)
                 VALUES ('doc#9001', 0, -100777, 901, 0, 100)",
                [],
            )
            .unwrap();
        store::open_db(&db_a)
            .unwrap()
            .execute(
                "UPDATE sync_video SET deleted = 1, deleted_at = 123 WHERE key = 'doc#9001'",
                [],
            )
            .unwrap();
        let report = bridge_video(&mut a, &db_a).unwrap();
        assert_eq!(report.local_deletes, 1);

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn video_missing_table_skips_round_without_delete() {
        let db_a = temp_db("missing-table-a");
        let db_b = temp_db("missing-table-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_video(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        bridge_video(&mut a, &db_a).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        bridge_video(&mut b, &db_b).unwrap();
        let before = baseline_rows(&db_a);
        // 表缺失（例如旧库/损坏库）不能被当成“本地全删”。
        store::open_db(&db_a)
            .unwrap()
            .execute("DROP TABLE sync_video_part", [])
            .unwrap();
        let report = bridge_video(&mut a, &db_a).unwrap();
        assert!(report.skipped);
        assert_eq!(report.local_deletes, 0);
        assert_eq!(report.local_upserts, 0);
        assert_eq!(report.remote_deletes, 0);
        assert_eq!(baseline_rows(&db_a), before);
        let state = a.export_domain_state("video").unwrap();
        assert!(state["tombstones"].as_array().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn video_deleted_row_without_baseline_is_not_resurrected() {
        let db_a = temp_db("deleted-no-base-a");
        let db_b = temp_db("deleted-no-base-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_video(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        bridge_video(&mut a, &db_a).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        bridge_video(&mut b, &db_b).unwrap();

        // B 先删本地行，再清掉基线（模拟升级/基线丢失的窗口）。
        {
            let conn_b = store::open_db(&db_b).unwrap();
            conn_b
                .execute(
                    "UPDATE sync_video SET deleted = 1, deleted_at = 555 WHERE key = 'doc#9001'",
                    [],
                )
                .unwrap();
            conn_b
                .execute("DELETE FROM sync_v5_video_bridge", [])
                .unwrap();
        }
        let report = bridge_video(&mut b, &db_b).unwrap();
        assert_eq!(report.remote_upserts, 0, "不能把已删视频复活");
        assert_eq!(report.local_deletes, 1);
        b.tick(now_ms()).unwrap();
        a.tick(now_ms()).unwrap();
        let report_a = bridge_video(&mut a, &db_a).unwrap();
        assert_eq!(report_a.remote_deletes, 1);

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn video_engine_reset_restores_local_instead_of_deleting_it() {
        let db_a = temp_db("engine-reset-a");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        seed_video(&db_a);
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        assert_eq!(bridge_video(&mut a, &db_a).unwrap().local_upserts, 1);
        assert_eq!(baseline_rows(&db_a), 1);

        // 换一个全新的 engine（模拟本地 engine 库被重置，但主库和基线还在）。
        let mut fresh = make_engine(&transport, "desktop-reinstalled");
        let report = bridge_video(&mut fresh, &db_a).unwrap();
        assert_eq!(report.local_upserts, 1, "主库存在时 engine 丢失实体应重新提交");
        assert_eq!(report.local_deletes, 0, "绝不能因为 engine 没实体就删本地");
        let state = fresh.export_domain_state("video").unwrap();
        assert!(state["tombstones"].as_array().unwrap().is_empty());
        assert_eq!(state["entities"].as_array().unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(dir_a);
    }

    #[test]
    fn video_only_backup_remote_entity_is_not_applied() {
        let db_a = temp_db("backup-only-a");
        let db_b = temp_db("backup-only-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_video(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        // 直接往 engine 塞一条“只有备份分片”的非法远端视频（正常桥不会产生，模拟旧端/脏数据）。
        a.submit_local_change(
            "video",
            vec![TaskDraft {
                key: "doc#424242".to_string(),
                // 用非 `video.set` 的旧式 op 绕过适配器对 add/set 的主分片校验，
                // 模拟旧端/脏数据里只有备份分片的实体。
                op: "video.legacy-set".to_string(),
                fields: json!({
                    "kind": "video",
                    "doc_id": 424242,
                    "title": "only backup",
                    "deleted": false,
                }),
                resources: vec![ResourceRef {
                    role: "video_part_backup".to_string(),
                    part_no: Some(0),
                    copy_no: Some(1),
                    channel: "-100777".to_string(),
                    message_id: 1001,
                    size: 64,
                    sha256: None,
                    mime: Some("video/mp4".to_string()),
                }],
            }],
        )
        .unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let report = bridge_video(&mut b, &db_b).unwrap();
        assert_eq!(report.remote_upserts, 0, "只有备份分片的远端实体不能落成合法视频");
        assert!(report.skipped);
        assert_eq!(baseline_rows(&db_b), 0);
        let row: i64 = store::open_db(&db_b)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM sync_video WHERE key = 'doc#424242'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(row, 0);

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn video_local_only_backup_or_incomplete_parts_are_not_published() {
        let db_a = temp_db("local-backup-a");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let conn = store::open_db(&db_a).unwrap();
        // 一个只有主分片 + 一个完整备份 + 一个不完整备份的视频。
        conn.execute(
            "INSERT INTO sync_video (key, doc_id, title, title_order, duration_ms, cover_msg,
                cover_sha, deleted, meta_order, updated_at, views_base, play_base_ms)
             VALUES ('doc#7001', 7001, 'with backups', 1, 1000, NULL, NULL, 0, 1, 1, 0, 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_video_part (key, part_no, channel_id, message_id, byte_start, byte_len)
             VALUES ('doc#7001', 0, -100777, 701, 0, 100)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_video_part_backup (key, part_no, copy_no, channel_id, message_id, byte_start, byte_len)
             VALUES ('doc#7001', 0, 1, -100777, 702, 0, 100),
                    ('doc#7001', 1, 2, -100777, 703, 0, 100)",
            [],
        )
        .unwrap();
        // 一个只有备份、没有主分片的视频：读取应判定不健康，不能下发。
        conn.execute(
            "INSERT INTO sync_video (key, doc_id, title, title_order, duration_ms, cover_msg,
                cover_sha, deleted, meta_order, updated_at, views_base, play_base_ms)
             VALUES ('doc#7002', 7002, 'backup only local', 2, 1000, NULL, NULL, 0, 2, 1, 0, 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_video_part_backup (key, part_no, copy_no, channel_id, message_id, byte_start, byte_len)
             VALUES ('doc#7002', 0, 1, -100777, 704, 0, 100)",
            [],
        )
        .unwrap();
        // 只有备份的视频导致整域本轮跳过，不会把任何实体下发；再修好后应只下发完整备份组。
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let report = bridge_video(&mut a, &db_a).unwrap();
        assert!(report.skipped);
        assert_eq!(report.local_upserts, 0);
        let state = a.export_domain_state("video").unwrap();
        assert!(state["entities"].as_array().unwrap().is_empty());

        // 删掉只有备份的坏行，健康的视频应能下发，且不合法的备份组不会进入 resources。
        conn.execute("DELETE FROM sync_video WHERE key = 'doc#7002'", [])
            .unwrap();
        conn.execute("DELETE FROM sync_video_part_backup WHERE key = 'doc#7002'", [])
            .unwrap();
        let report = bridge_video(&mut a, &db_a).unwrap();
        assert!(!report.skipped, "err={:?}", report.error);
        assert_eq!(report.local_upserts, 1);
        let state = a.export_domain_state("video").unwrap();
        let entity = &state["entities"][0];
        let resources = entity["data"]["resources"].as_array().unwrap();
        let main_parts = resources
            .iter()
            .filter(|item| item["role"] == "video_part")
            .count();
        let backups = resources
            .iter()
            .filter(|item| item["role"] == "video_part_backup")
            .count();
        assert_eq!(main_parts, 1, "必须带完整主分片");
        assert_eq!(backups, 1, "不完整的备份组不应下发");

        let _ = std::fs::remove_dir_all(dir_a);
    }

    #[test]
    fn video_apply_failure_rolls_back_and_keeps_baseline() {
        let db_a = temp_db("tx-a");
        let db_b = temp_db("tx-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_video(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        bridge_video(&mut a, &db_a).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        bridge_video(&mut b, &db_b).unwrap();
        assert_eq!(baseline_rows(&db_b), 1);

        // A 改标题；B 在 sync_video_local 上注入写入失败，模拟落库中途失败。
        store::open_db(&db_a)
            .unwrap()
            .execute(
                "UPDATE sync_video SET title = 'video tx' WHERE key = 'doc#9001'",
                [],
            )
            .unwrap();
        bridge_video(&mut a, &db_a).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        {
            let conn_b = store::open_db(&db_b).unwrap();
            conn_b
                .execute_batch(
                    "CREATE TRIGGER fail_video_local BEFORE INSERT ON sync_video_local
                     BEGIN SELECT RAISE(ABORT, 'injected video apply failure'); END;",
                )
                .unwrap();
        }
        let before = baseline_rows(&db_b);
        let report = bridge_video(&mut b, &db_b).unwrap();
        assert_eq!(report.remote_upserts, 0);
        assert!(report.skipped);
        assert!(report.error.is_some());
        assert_eq!(baseline_rows(&db_b), before, "落库失败不能推进/删除基线");
        // 事务回滚：sync_video 仍是旧标题，分片也没有被删掉一半。
        {
            let conn_b = store::open_db(&db_b).unwrap();
            let title: String = conn_b
                .query_row(
                    "SELECT title FROM sync_video WHERE key = 'doc#9001'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(title, "video one");
            let parts: i64 = conn_b
                .query_row(
                    "SELECT COUNT(*) FROM sync_video_part WHERE key = 'doc#9001'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(parts, 2);
            conn_b
                .execute_batch("DROP TRIGGER fail_video_local")
                .unwrap();
        }

        // 故障排除后下一轮正常落库并推进基线。
        let report = bridge_video(&mut b, &db_b).unwrap();
        assert_eq!(report.remote_upserts, 1);
        assert!(!report.skipped);
        let title: String = store::open_db(&db_b)
            .unwrap()
            .query_row(
                "SELECT title FROM sync_video WHERE key = 'doc#9001'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(title, "video tx");
        assert_eq!(baseline_rows(&db_b), 1);

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    // ---- v5.1 video_progress 测试 ----

    #[test]
    fn progress_lww_merge_keeps_newer_row_and_independent_devices() {
        let mut rows = ProgressRowMap::new();
        assert!(merge_progress_row(&mut rows, 7, "dev-a", 500, 1_000));
        // 更旧 updated_at 不回退。
        assert!(!merge_progress_row(&mut rows, 7, "dev-a", 100, 900));
        assert_eq!(rows[&(7, "dev-a".to_string())], (500, 1_000));
        // updated_at 相同：用 position_ms 做确定性 tie-break（大值胜出）。
        assert!(!merge_progress_row(&mut rows, 7, "dev-a", 100, 1_000));
        assert!(merge_progress_row(&mut rows, 7, "dev-a", 9_999, 1_000));
        assert_eq!(rows[&(7, "dev-a".to_string())], (9_999, 1_000));
        // 不同设备是不同 key：旧进度也能独立保存，互不覆盖。
        assert!(merge_progress_row(&mut rows, 7, "dev-b", 1, 1));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[&(7, "dev-b".to_string())], (1, 1));
    }

    #[test]
    #[ignore = "v5.2：共享 video_activity 取代了按设备的 video_progress"]
    fn video_progress_round_trip_lww_and_mirror() {
        let db_a = temp_db("vp-a");
        let db_b = temp_db("vp-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_video(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_progress_engine(&transport, "desktop");
        let mut b = make_progress_engine(&transport, "phone");
        open_progress_gate(&mut a, &mut b);
        let a_dev = a.device_id().unwrap();
        let b_dev = b.device_id().unwrap();
        let key_a = video_progress_key(9001, &a_dev);
        let key_b = video_progress_key(9001, &b_dev);

        // A 本机播放到 500ms：video 主实体照常下发，进度走独立域。
        set_local_playback(&db_a, "doc#9001", 500);
        let r1 = bridge_video(&mut a, &db_a).unwrap();
        assert_eq!(r1.local_upserts, 1, "video 主实体照常同步");
        assert_eq!(r1.local_progress_upserts, 1, "本机进度提交 progress.put");
        assert_eq!(r1.progress_rows, 1);
        assert_eq!(r1.progress_mirrored, 0, "本机行已是 UI 可见位置");

        // video 主实体不再带 views_base/play_base_ms；progress 实体独立、按设备 key。
        let video_state = a.export_domain_state("video").unwrap();
        let video_fields = &video_state["entities"][0]["data"];
        assert!(
            video_fields.get("views_base").is_none()
                && video_fields.get("play_base_ms").is_none(),
            "video 主实体不应再同步进度字段：{video_fields}"
        );
        let progress_state = a.export_domain_state(VIDEO_PROGRESS_DOMAIN).unwrap();
        let entities = progress_state["entities"].as_array().unwrap();
        assert_eq!(entities.len(), 1);
        assert_eq!(entities[0]["key"], json!(key_a));
        assert_eq!(entities[0]["data"]["kind"], json!("video_progress"));
        assert_eq!(entities[0]["data"]["doc_id"], json!(9001));
        assert_eq!(entities[0]["data"]["device_id"], json!(a_dev));
        assert_eq!(entities[0]["data"]["position_ms"], json!(500));

        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let r2 = bridge_video(&mut b, &db_b).unwrap();
        assert_eq!(r2.remote_upserts, 1, "video 主实体同步到 B");
        assert_eq!(r2.remote_progress_upserts, 1, "远端进度写入 B 本地进度表");
        assert_eq!(r2.local_progress_upserts, 0, "B 本机没播放过，不提交进度");
        assert_eq!(r2.progress_mirrored, 1, "胜出进度镜像给 UI 续播");
        let rows_b = progress_rows(&db_b);
        assert_eq!(rows_b.len(), 1);
        assert_eq!(rows_b[&(9001, a_dev.clone())].0, 500);
        assert_eq!(ui_resume_position(&db_b, "doc#9001"), Some(500));

        // B 本机播放到 800ms：提交 B 自己的 key；A 保留两把设备 key，胜出 800。
        set_local_playback(&db_b, "doc#9001", 800);
        let rb = bridge_video(&mut b, &db_b).unwrap();
        assert_eq!(rb.local_progress_upserts, 1);
        assert_eq!(rb.local_upserts, 0, "进度变化不应触发 video 主实体 upsert");
        b.tick(now_ms()).unwrap();
        a.tick(now_ms()).unwrap();
        let ra = bridge_video(&mut a, &db_a).unwrap();
        assert_eq!(ra.remote_progress_upserts, 1);
        assert_eq!(ra.local_upserts, 0, "进度变化不应触发 video 主实体 upsert");
        assert_eq!(ra.remote_upserts, 0);
        assert_eq!(ra.progress_mirrored, 1);
        let rows_a = progress_rows(&db_a);
        assert_eq!(rows_a.len(), 2, "按设备独立 key：{rows_a:?}");
        assert!(rows_a.contains_key(&(9001, a_dev.clone())));
        assert!(rows_a.contains_key(&(9001, b_dev.clone())));
        assert_eq!(
            ui_resume_position(&db_a, "doc#9001"),
            Some(800),
            "updated_at 更大的设备进度成为续播位置"
        );

        // 墓碑 remove-wins：A 删除 B 的进度 key 并同步；B 本地行被删且不因本机
        // 寄存器（仍停在 800）复活。
        a.submit_local_change(
            VIDEO_PROGRESS_DOMAIN,
            vec![TaskDraft {
                key: key_b.clone(),
                op: "progress.delete".to_string(),
                fields: json!({}),
                resources: Vec::new(),
            }],
        )
        .unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb2 = bridge_video(&mut b, &db_b).unwrap();
        assert_eq!(rb2.remote_progress_deletes, 1);
        assert_eq!(rb2.local_progress_upserts, 0, "本机 key 墓碑后不应复活提交");
        let rows_b = progress_rows(&db_b);
        assert_eq!(rows_b.len(), 1);
        assert!(rows_b.contains_key(&(9001, a_dev.clone())));
        assert_eq!(ui_resume_position(&db_b, "doc#9001"), Some(500));
        let ra2 = bridge_video(&mut a, &db_a).unwrap();
        assert_eq!(ra2.remote_progress_deletes, 1);
        assert_eq!(ra2.progress_rows, 1);
        assert_eq!(ui_resume_position(&db_a, "doc#9001"), Some(500));

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    #[ignore = "v5.2：共享 video_activity 不再受 RootPolicy/设备 quorum 门控"]
    fn video_progress_bridge_waits_for_policy_and_quorum() {
        let db_a = temp_db("vp-gate-a");
        let db_b = temp_db("vp-gate-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_video(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        set_local_playback(&db_a, "doc#9001", 500);
        let transport = MemoryTransport::new();
        // a：v5.1 引擎（新域已注册、有签名密钥）；b：旧 v5 引擎（只注册 video 域、
        // 没有 v5.1 能力）。
        let mut a = make_progress_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "old-phone");

        // 1) 没有 RootPolicy：门控关闭，进度不提交、不写表；video 主实体照常同步。
        let r1 = bridge_video(&mut a, &db_a).unwrap();
        assert_eq!(r1.local_upserts, 1);
        assert_eq!(
            r1.local_progress_upserts, 0,
            "无 RootPolicy 时不能启用 video_progress"
        );
        assert_eq!(r1.progress_rows, 0);
        assert!(a
            .export_domain_state(VIDEO_PROGRESS_DOMAIN)
            .unwrap()["entities"]
            .as_array()
            .unwrap()
            .is_empty());
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        assert_eq!(bridge_video(&mut b, &db_b).unwrap().remote_upserts, 1);

        // 2) admin 发布 RootPolicy，但旧 v5 设备还没升级：仍不能发布/启用新域。
        a.publish_root_policy(None, 1).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let r2 = bridge_video(&mut a, &db_a).unwrap();
        assert_eq!(
            r2.local_progress_upserts, 0,
            "旧 v5 设备未升级前不启用 video_progress"
        );
        assert_eq!(r2.progress_rows, 0);
        let manifest = a.publish_manifest(now_ms()).unwrap();
        assert!(
            !manifest.domains.contains_key(VIDEO_PROGRESS_DOMAIN),
            "旧设备未升级时 manifest 不能含新域：{:?}",
            manifest.domains.keys().collect::<Vec<_>>()
        );

        // 3) 旧设备升级：注册新域 + 配签名密钥；心跳把 v5.1 能力写回设备表。
        b.register_domain(Box::new(VideoProgressDomainAdapter))
            .unwrap();
        b.set_auth_key(DeviceKey::generate().unwrap());
        b.tick(now_ms()).unwrap();
        a.tick(now_ms()).unwrap();
        let r3 = bridge_video(&mut a, &db_a).unwrap();
        assert_eq!(r3.local_progress_upserts, 1, "全部设备 v5.1 后应提交进度");
        assert_eq!(r3.progress_rows, 1);

        // 4) 批准升级后的 b 并送达任务：B 收到远端进度并镜像给 UI。
        a.approve_device(&b.device_id().unwrap()).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb2 = bridge_video(&mut b, &db_b).unwrap();
        assert_eq!(rb2.remote_progress_upserts, 1);
        assert_eq!(rb2.progress_mirrored, 1);
        assert_eq!(ui_resume_position(&db_b, "doc#9001"), Some(500));

        // 5) 门控打开后 manifest 才包含 video_progress。
        let manifest = a.publish_manifest(now_ms()).unwrap();
        assert!(
            manifest.domains.contains_key(VIDEO_PROGRESS_DOMAIN),
            "全部设备 v5.1 后 manifest 应包含新域：{:?}",
            manifest.domains.keys().collect::<Vec<_>>()
        );

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn legacy_video_progress_fields_stay_read_only_compat() {
        let db_a = temp_db("vp-legacy-a");
        let db_b = temp_db("vp-legacy-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_video(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        bridge_video(&mut a, &db_a).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        assert_eq!(bridge_video(&mut b, &db_b).unwrap().remote_upserts, 1);
        // B 本机已有自己的进度（模拟旧设备各自看过）。
        store::open_db(&db_b)
            .unwrap()
            .execute(
                "UPDATE sync_video SET views_base = 10, play_base_ms = 500 WHERE key = 'doc#9001'",
                [],
            )
            .unwrap();

        // 旧 v5 端仍把 views_base/play_base_ms 放进 video.set 主实体（带旧字段）。
        let legacy = |views: i64, play: i64, title: &str| TaskDraft {
            key: "doc#9001".to_string(),
            op: "video.set".to_string(),
            fields: json!({
                "kind": "video",
                "doc_id": 9001,
                "title": title,
                "duration_ms": 120000,
                "width": null,
                "height": null,
                "cover_msg": 77,
                "cover_sha": "cover-sha-1",
                "state_msg": null,
                "deleted": false,
                "views_base": views,
                "play_base_ms": play,
                "sha": null,
            }),
            resources: seeded_video_parts(),
        };
        a.submit_local_change("video", vec![legacy(9, 200, "legacy lower")])
            .unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        assert_eq!(bridge_video(&mut b, &db_b).unwrap().remote_upserts, 1);
        let progress_b: (i64, i64, String) = store::open_db(&db_b)
            .unwrap()
            .query_row(
                "SELECT views_base, play_base_ms, title FROM sync_video WHERE key = 'doc#9001'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            progress_b,
            (10, 500, "legacy lower".to_string()),
            "旧端带来的更低进度不能回退本机进度（只读兼容 MAX 合并）"
        );

        a.submit_local_change("video", vec![legacy(20, 900, "legacy higher")])
            .unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        assert_eq!(bridge_video(&mut b, &db_b).unwrap().remote_upserts, 1);
        let progress_b: (i64, i64, String) = store::open_db(&db_b)
            .unwrap()
            .query_row(
                "SELECT views_base, play_base_ms, title FROM sync_video WHERE key = 'doc#9001'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(progress_b, (20, 900, "legacy higher".to_string()));

        // 新桥：B 的本地变化不再把进度放进 video 主实体；A 应用后本地进度列保持不变
        // （进度以后走 video_progress，主实体只读兼容旧字段）。
        store::open_db(&db_b)
            .unwrap()
            .execute(
                "UPDATE sync_video SET title = 'new style title' WHERE key = 'doc#9001'",
                [],
            )
            .unwrap();
        let rb = bridge_video(&mut b, &db_b).unwrap();
        assert_eq!(rb.local_upserts, 1);
        let main_b = read_main_state(&db_b).unwrap();
        let fields_b = &main_b.videos["doc#9001"].fields;
        assert!(
            fields_b.get("views_base").is_none() && fields_b.get("play_base_ms").is_none(),
            "新桥发布的主实体不带进度字段：{fields_b}"
        );
        b.tick(now_ms()).unwrap();
        a.tick(now_ms()).unwrap();
        let ra = bridge_video(&mut a, &db_a).unwrap();
        assert_eq!(ra.remote_upserts, 1);
        let progress_a: (i64, i64, String) = store::open_db(&db_a)
            .unwrap()
            .query_row(
                "SELECT views_base, play_base_ms, title FROM sync_video WHERE key = 'doc#9001'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        // 说明：A 的 engine 实体里仍残留着旧端任务合并进来的 views_base=20/play_base_ms=900
        // （put_entity 只合并字段、不删键）；桥按“旧字段只读兼容”MAX 合并回主库，因此
        // A 的进度列是 MAX(3,20)/MAX(45,900)，绝不会被新实体的缺省 0 回退。
        assert_eq!(
            progress_a,
            (20, 900, "new style title".to_string()),
            "旧字段只读兼容 MAX 合并；新桥下发的主实体本身不带进度字段（见 main_b 检查）"
        );

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    #[ignore]
    fn real_library_video_copy_applies_all() {
        let desktop = std::env::var("WENMAN_VIDEO_BRIDGE_TEST_DESKTOP")
            .expect("WENMAN_VIDEO_BRIDGE_TEST_DESKTOP");
        let root = std::env::temp_dir().join(format!(
            "wenman-v5-video-copy-{}-{}",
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
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "source");
        let mut b = make_engine(&transport, "empty");
        let r1 = bridge_video(&mut a, &db_a).unwrap();
        eprintln!("video source seed: {r1:?}");
        assert!(r1.local_upserts >= 200);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let r2 = bridge_video(&mut b, &db_b).unwrap();
        eprintln!("video empty target apply: {r2:?}");
        assert_eq!(r2.remote_upserts, r1.local_upserts);
        let main_a = read_main_state(&db_a).unwrap();
        let main_b = read_main_state(&db_b).unwrap();
        assert_eq!(
            main_a.videos.keys().collect::<BTreeSet<_>>(),
            main_b.videos.keys().collect::<BTreeSet<_>>()
        );
        for (key, entity) in &main_a.videos {
            assert_eq!(
                entity_hash(entity),
                entity_hash(&main_b.videos[key]),
                "video differs after apply: {key}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    #[ignore]
    fn real_library_video_snapshot_bootstrap() {
        let desktop = std::env::var("WENMAN_VIDEO_BRIDGE_TEST_DESKTOP")
            .expect("WENMAN_VIDEO_BRIDGE_TEST_DESKTOP");
        let root = std::env::temp_dir().join(format!(
            "wenman-v5-video-snapshot-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let dir_a = root.join("source");
        let dir_c = root.join("new-device");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_c).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let src = format!("{desktop}{suffix}");
            if std::path::Path::new(&src).is_file() {
                std::fs::copy(&src, dir_a.join(format!("wenman.db{suffix}"))).unwrap();
            }
        }
        let db_a = dir_a.join("wenman.db");
        let db_c = dir_c.join("wenman.db");
        let _ = store::open_db(&db_c).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "source");
        a.set_snapshot_chunk_size(32 * 1024);
        let seed = bridge_video(&mut a, &db_a).unwrap();
        eprintln!("video snapshot seed: {seed:?}");
        a.tick(now_ms()).unwrap();
        let manifest = a.publish_manifest(now_ms()).unwrap();
        eprintln!(
            "published video manifest gen={} chunks={}",
            manifest.gen,
            manifest
                .domains
                .get("video")
                .map(|domain| domain.snapshot.chunks)
                .unwrap_or(0)
        );
        let mut c = SyncEngine::open_in_memory(transport, "new-device", "test").unwrap();
        c.register_domain(Box::new(VideoDomainAdapter)).unwrap();
        c.set_snapshot_chunk_size(32 * 1024);
        let onboard = c.onboard(now_ms()).unwrap();
        eprintln!(
            "new device video bootstrap_gen={:?}",
            onboard.bootstrap_gen
        );
        assert_eq!(onboard.bootstrap_gen, Some(manifest.gen));
        let applied = bridge_video(&mut c, &db_c).unwrap();
        eprintln!("new device video applied: {applied:?}");
        assert_eq!(applied.remote_upserts, seed.local_upserts);
        let main_a = read_main_state(&db_a).unwrap();
        let main_c = read_main_state(&db_c).unwrap();
        assert_eq!(
            main_a.videos.keys().collect::<BTreeSet<_>>(),
            main_c.videos.keys().collect::<BTreeSet<_>>()
        );
        for (key, entity) in &main_a.videos {
            assert_eq!(
                entity_hash(entity),
                entity_hash(&main_c.videos[key]),
                "video snapshot differs: {key}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn video_activity_round_trips_as_one_shared_record_per_video() {
        let db_a = temp_db("va-a");
        let db_b = temp_db("va-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_video(&db_a);
        {
            let conn = store::open_db(&db_a).unwrap();
            conn.execute(
                "UPDATE sync_video_local
                    SET created_at = 12345, codec = 'avc1'
                  WHERE key = 'doc#9001'",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO sync_video_views (key, dev, n) VALUES ('doc#9001', 'old-device', 5)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO sync_video_play (key, dev, pos_ms, \"order\")
                 VALUES ('doc#9001', 'old-device', 500, 1)",
                [],
            )
            .unwrap();
        }
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_activity_engine(&transport, "desktop");
        let mut b = make_activity_engine(&transport, "phone");

        let r1 = bridge_video(&mut a, &db_a).unwrap();
        assert_eq!(r1.activity_seeded, 1);
        assert_eq!(r1.local_activity_upserts, 1, "活动实际值提交 activity.put");
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let r2 = bridge_video(&mut b, &db_b).unwrap();
        assert_eq!(r2.remote_activity_upserts, 1);

        let conn_b = store::open_db(&db_b).unwrap();
        let activity_b = vlocal::video_activity_for_key(&conn_b, "doc#9001")
            .unwrap()
            .expect("B 本地活动");
        assert_eq!(activity_b.views_total, 8, "views_base=3 + 旧设备 5");
        assert_eq!(activity_b.position_ms, 500);
        let (created_b, codec_b): (i64, Option<String>) = conn_b
            .query_row(
                "SELECT created_at, codec FROM sync_video_local WHERE key = 'doc#9001'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(created_b, 12345);
        assert_eq!(codec_b.as_deref(), Some("avc1"));

        // 引擎已有新字段时，本机旧值不能把共享的加入时间/编码覆盖回去。
        {
            let conn = store::open_db(&db_b).unwrap();
            conn.execute(
                "UPDATE sync_video_local SET created_at = 999, codec = 'other' WHERE key = 'doc#9001'",
                [],
            )
            .unwrap();
        }
        let _ = bridge_video(&mut b, &db_b).unwrap();
        let (created_after, codec_after): (i64, Option<String>) = store::open_db(&db_b)
            .unwrap()
            .query_row(
                "SELECT created_at, codec FROM sync_video_local WHERE key = 'doc#9001'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(created_after, 12345, "engine 的加入时间优先");
        assert_eq!(codec_after.as_deref(), Some("avc1"), "engine 的编码优先");

        // B 观看一次、播放到 800ms、置顶：全部更新同一活动实体。
        let video_b: i64 = store::open_db(&db_b)
            .unwrap()
            .query_row(
                "SELECT id FROM sync_video_local WHERE key = 'doc#9001'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let t = now_ms();
        let bumped = vlocal::bump_video_activity_view(&conn_b, video_b, t)
            .unwrap()
            .unwrap();
        assert_eq!(bumped.views_total, 9);
        vlocal::set_video_activity_progress(&conn_b, video_b, 800, t + 1).unwrap();
        vlocal::set_flags(&conn_b, &[video_b], Some(true), Some(false)).unwrap();
        drop(conn_b);

        let rb = bridge_video(&mut b, &db_b).unwrap();
        assert_eq!(rb.local_activity_upserts, 1);
        b.tick(now_ms()).unwrap();
        a.tick(now_ms()).unwrap();
        let ra = bridge_video(&mut a, &db_a).unwrap();
        assert_eq!(ra.remote_activity_upserts, 1);
        let conn_a = store::open_db(&db_a).unwrap();
        let activity_a = vlocal::video_activity_for_key(&conn_a, "doc#9001")
            .unwrap()
            .expect("A 本地活动");
        assert_eq!(activity_a.views_total, 9);
        assert_eq!(activity_a.position_ms, 800);
        assert!(activity_a.pinned);
        let rows = store::list_videos(&conn_a).unwrap();
        assert_eq!(rows[0].views_total, 9);
        assert!(rows[0].pinned);
        assert_eq!(vlocal::progress(&conn_a, rows[0].id).unwrap(), 800);
        drop(conn_a);

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    #[ignore]
    fn real_library_video_activity_seeds_from_existing_stats() {
        let desktop = std::env::var("WENMAN_VIDEO_BRIDGE_TEST_DESKTOP")
            .expect("WENMAN_VIDEO_BRIDGE_TEST_DESKTOP");
        let root = std::env::temp_dir().join(format!(
            "wenman-v5-video-activity-real-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&root).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let src = format!("{desktop}{suffix}");
            if std::path::Path::new(&src).is_file() {
                std::fs::copy(&src, root.join(format!("wenman.db{suffix}"))).unwrap();
            }
        }
        let db = root.join("wenman.db");
        let transport = MemoryTransport::new();
        let mut engine = make_activity_engine(&transport, "source");
        let report = bridge_video(&mut engine, &db).unwrap();
        eprintln!("real video activity seed report: {report:?}");
        assert!(!report.skipped, "真实库视频活动桥不应跳过：{report:?}");
        assert!(report.activity_seeded > 0, "真实库应有旧观看/进度可播种");
        let conn = store::open_db(&db).unwrap();
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_v5_video_activity", [], |row| row.get(0))
            .unwrap();
        assert!(rows > 0);
        let sample = vlocal::list_video_activity(&conn).unwrap();
        assert!(
            sample
                .iter()
                .any(|row| row.views_total > 0 || row.position_ms > 0 || row.last_played_at > 0),
            "活动行应有真实数据：{sample:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
