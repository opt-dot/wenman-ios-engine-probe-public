//! P2-B（上半）：checkpoint 的文本分片、生成、应用与 rebase 辅助。
//!
//! checkpoint 是**某个世界边界上的投影快照**，不是 v3 数据的复制，也不是再发
//! 一次全量日志。它包含：
//! - 四张投影表 + tombstone + covers；
//! - `basis`：快照包含的最后一个**已应用段**的 msg id；
//! - `covers`：每作者 `(last_seq, last_sha)`，新设备应用 cp 后不会被首段误判 Gap；
//! - `state_hash`：与 `projection::state_hash` 一致。
//!
//! 本轮用文本分片 `w4c`（≤3800 字符/条），不依赖 BlobStore；不做 root/head/pin。
//! cp 消息只写本地 `sync_partition_state`，不上传指针。

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::{Mutex, MutexGuard};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::sync::codec;
use crate::sync::ports::LogChannel;
use crate::sync::projection;
use crate::sync_store;

pub const CHECKPOINT_PREFIX: &str = "w4c|";
pub const CHECKPOINT_VERSION: i64 = 1;
/// 每片 base64 正文的字符数；加上 header 仍远低于 3800。
pub const MAX_CHUNK_BODY_CHARS: usize = 3_000;
/// 解压后的 cp payload 上限（1000 部视频远小于此）。
pub const MAX_CHECKPOINT_PAYLOAD: usize = 8 * 1024 * 1024;

/// cp 发布/应用的世界级串行锁（Stage 12B-1 A4）。
///
/// `SyncBus` actor 命令是首选路径：同一设备的所有 cp 操作都排在同一条线程上。
/// 但 core 的 `publish_checkpoint` / `apply_checkpoint` 也可能被测试、命令层或
/// 诊断工具直接调用；没有这把锁时，“发布 cp 的同时 apply 另一段”会让
/// `state_hash` 与实际投影错位。锁只包住 cp 的读-发-写临界区，不跨 await
/// （设计 §11.9：DB 临界区不能跨 await）。
static CHECKPOINT_IO_LOCK: Mutex<()> = Mutex::new(());

fn checkpoint_io_guard() -> MutexGuard<'static, ()> {
    CHECKPOINT_IO_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointCover {
    pub s: i64,
    pub h: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointVideo {
    pub key: String,
    pub doc_id: Option<i64>,
    pub title: Option<String>,
    pub title_order: i64,
    pub duration_ms: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub cover_msg: Option<i64>,
    pub cover_sha: Option<String>,
    pub state_msg: Option<i64>,
    pub deleted_order: i64,
    pub deleted: i64,
    pub meta_order: i64,
    pub cover_order: i64,
    pub duration_order: i64,
    pub width_order: i64,
    pub height_order: i64,
    #[serde(default)]
    pub views_base: i64,
    #[serde(default)]
    pub play_base_ms: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointPart {
    pub key: String,
    pub part_no: i64,
    pub channel_id: Option<i64>,
    pub message_id: i64,
    pub byte_start: i64,
    pub byte_len: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointView {
    pub key: String,
    pub dev: String,
    pub n: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointPlay {
    pub key: String,
    pub dev: String,
    pub pos_ms: i64,
    #[serde(rename = "order")]
    pub order: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointTombstone {
    pub key: String,
    pub order: i64,
    pub deleted: i64,
}

/// cp payload；字段顺序就是稳定 JSON 的顺序。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CheckpointPayload {
    pub partition: String,
    pub gen: i64,
    pub basis: i64,
    pub partial: bool,
    pub incomplete: bool,
    pub holes: Vec<String>,
    pub state_hash: String,
    pub covers: BTreeMap<String, CheckpointCover>,
    pub videos: Vec<CheckpointVideo>,
    pub parts: Vec<CheckpointPart>,
    pub views: Vec<CheckpointView>,
    pub play: Vec<CheckpointPlay>,
    pub tombstones: Vec<CheckpointTombstone>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointPublish {
    pub gen: i64,
    pub basis: i64,
    pub partial: bool,
    pub chunks: usize,
    pub bytes: usize,
    pub msg_ids: Vec<i64>,
    /// 正文（解压前的 JSON）的 `sha8`；head 用它做 `cp_sha` 校验。
    pub sha: String,
    /// 生成时的投影哈希；head 用它做 `state_hash`。
    pub state_hash: String,
    /// 每作者 `(last_seq, last_sha)`；head 的 `covers` 直接来自这里。
    pub covers: BTreeMap<String, CheckpointCover>,
}

/// payload 正文的 `sha8`。
///
/// 必须和 [`encode_checkpoint`] 写入 header 的 sha 完全一致：两者都是
/// `sha8(serde_json::to_vec(payload))`。head 的 `cp_sha` 用的就是这个值，
/// 读者在应用 cp 前先比对它，坏链在下载/应用之前就报错。
pub fn payload_sha(payload: &CheckpointPayload) -> Result<String, String> {
    let raw = serde_json::to_vec(payload)
        .map_err(|error| format!("cp payload 序列化失败：{error}"))?;
    Ok(codec::sha8(&raw))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointApply {
    pub gen: i64,
    pub basis: i64,
    pub partial: bool,
    pub videos: usize,
    pub parts: usize,
    pub views: usize,
    pub play: usize,
}

/// cp 应用错误：pending 需要单独的语义，调用方才能提示“先 flush”。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckpointError {
    NeedsFlush { pending: i64 },
    Rejected(String),
}

impl std::fmt::Display for CheckpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NeedsFlush { pending } => {
                write!(f, "NeedsFlush: 还有 {pending} 条未发 op，先 sync_flush")
            }
            Self::Rejected(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for CheckpointError {}

impl From<String> for CheckpointError {
    fn from(value: String) -> Self {
        Self::Rejected(value)
    }
}

impl From<rusqlite::Error> for CheckpointError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Rejected(format!("DB：{value}"))
    }
}

#[derive(Debug)]
struct ChunkHeader {
    partition: String,
    gen: i64,
    basis: i64,
    rows: usize,
    partial: bool,
    incomplete: bool,
    chunks: usize,
    sha: String,
    index: usize,
    body: String,
}

fn parse_chunk(text: &str) -> Result<ChunkHeader, String> {
    if text.chars().count() > codec::MAX_SEGMENT_CHARS {
        return Err(format!(
            "cp 分片超过 {} 字符",
            codec::MAX_SEGMENT_CHARS
        ));
    }
    let rest = text
        .strip_prefix(CHECKPOINT_PREFIX)
        .ok_or_else(|| "cp 前缀不是 w4c|".to_string())?;
    let mut parts = rest.splitn(11, '|');
    let version = parts.next().ok_or_else(|| "cp 缺版本".to_string())?;
    if version != CHECKPOINT_VERSION.to_string() {
        return Err(format!("不支持的 cp 版本：{version}"));
    }
    let partition = parts.next().ok_or_else(|| "cp 缺 partition".to_string())?;
    let gen = parts
        .next()
        .and_then(|value| value.parse::<i64>().ok())
        .ok_or_else(|| "cp gen 不是整数".to_string())?;
    let basis = parts
        .next()
        .and_then(|value| value.parse::<i64>().ok())
        .ok_or_else(|| "cp basis 不是整数".to_string())?;
    let rows = parts
        .next()
        .and_then(|value| value.parse::<usize>().ok())
        .ok_or_else(|| "cp rows 不是整数".to_string())?;
    let partial = parts
        .next()
        .and_then(|value| value.parse::<u8>().ok())
        .ok_or_else(|| "cp partial 不是 0/1".to_string())?
        != 0;
    let incomplete = parts
        .next()
        .and_then(|value| value.parse::<u8>().ok())
        .ok_or_else(|| "cp incomplete 不是 0/1".to_string())?
        != 0;
    let chunks = parts
        .next()
        .and_then(|value| value.parse::<usize>().ok())
        .ok_or_else(|| "cp chunks 不是整数".to_string())?;
    if chunks == 0 || chunks > 10_000 {
        return Err(format!("cp 分片数不合法：{chunks}"));
    }
    let sha = parts.next().ok_or_else(|| "cp 缺 sha".to_string())?;
    if sha.len() != codec::SHA8_LEN || !sha.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Err(format!("cp sha 不合法：{sha}"));
    }
    let index_field = parts.next().ok_or_else(|| "cp 缺 i/n".to_string())?;
    let mut index_parts = index_field.splitn(2, '/');
    let index = index_parts
        .next()
        .and_then(|value| value.parse::<usize>().ok())
        .ok_or_else(|| "cp i 不是整数".to_string())?;
    let total = index_parts
        .next()
        .and_then(|value| value.parse::<usize>().ok())
        .ok_or_else(|| "cp n 不是整数".to_string())?;
    if total != chunks {
        return Err(format!("cp 分片总数不一致：n={total} chunks={chunks}"));
    }
    if index == 0 || index > total {
        return Err(format!("cp 分片下标越界：{index}/{total}"));
    }
    let body = parts.next().ok_or_else(|| "cp 缺正文".to_string())?;
    if body.is_empty() {
        return Err("cp 正文为空".to_string());
    }
    Ok(ChunkHeader {
        partition: partition.to_string(),
        gen,
        basis,
        rows,
        partial,
        incomplete,
        chunks,
        sha: sha.to_string(),
        index,
        body: body.to_string(),
    })
}

/// 解析一条 `w4c` 的 header（不碰正文）：`(partition, gen, index, chunks)`。
///
/// root/head 的读者需要按 `(gen, index)` 在频道里收齐 cp 分片，但不想把
/// 每一片都解压一遍。`parse_chunk` 仍会校验 header 的完整性，所以坏片不会被
/// 当成“合法分片”收集。
pub fn checkpoint_chunk_header(text: &str) -> Option<(String, i64, usize, usize)> {
    parse_chunk(text)
        .ok()
        .map(|header| (header.partition, header.gen, header.index, header.chunks))
}

/// 把 payload 编码为一条或多条 `w4c` 文本。
pub fn encode_checkpoint(payload: &CheckpointPayload) -> Result<Vec<String>, String> {
    let raw = serde_json::to_vec(payload)
        .map_err(|error| format!("cp payload 序列化失败：{error}"))?;
    if raw.len() > MAX_CHECKPOINT_PAYLOAD {
        return Err(format!("cp payload 超过上限：{} bytes", raw.len()));
    }
    let sha = payload_sha(payload)?;
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(&raw)
        .map_err(|error| format!("cp 压缩失败：{error}"))?;
    let compressed = encoder
        .finish()
        .map_err(|error| format!("cp 压缩失败：{error}"))?;
    let body = URL_SAFE_NO_PAD.encode(&compressed);
    let chunks: Vec<String> = body
        .as_bytes()
        .chunks(MAX_CHUNK_BODY_CHARS)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect();
    let total = chunks.len().max(1);
    let mut messages = Vec::with_capacity(total);
    for (offset, chunk) in chunks.iter().enumerate() {
        let text = format!(
            "w4c|{CHECKPOINT_VERSION}|{}|{}|{}|{}|{}|{}|{}|{}|{}/{}|{}",
            payload.partition,
            payload.gen,
            payload.basis,
            payload.videos.len(),
            if payload.partial { 1 } else { 0 },
            if payload.incomplete { 1 } else { 0 },
            total,
            sha,
            offset + 1,
            total,
            chunk
        );
        if text.chars().count() > codec::MAX_SEGMENT_CHARS {
            return Err(format!("cp 分片超过 {} 字符", codec::MAX_SEGMENT_CHARS));
        }
        messages.push(text);
    }
    Ok(messages)
}

/// 解析一组 cp 分片；缺片/重复/header 不一致/sha 不符都拒绝，不返回半份。
pub fn decode_checkpoint(messages: &[String]) -> Result<CheckpointPayload, String> {
    if messages.is_empty() {
        return Err("cp 没有分片".to_string());
    }
    let mut headers = Vec::with_capacity(messages.len());
    for message in messages {
        headers.push(parse_chunk(message)?);
    }
    let first = &headers[0];
    if headers.len() != first.chunks {
        return Err(format!(
            "cp 缺片：收到 {}，应为 {}",
            headers.len(),
            first.chunks
        ));
    }
    for header in &headers {
        if header.partition != first.partition
            || header.gen != first.gen
            || header.basis != first.basis
            || header.rows != first.rows
            || header.partial != first.partial
            || header.incomplete != first.incomplete
            || header.chunks != first.chunks
            || !header.sha.eq_ignore_ascii_case(&first.sha)
        {
            return Err("cp 分片 header 不一致".to_string());
        }
    }
    let mut bodies: Vec<Option<&str>> = vec![None; first.chunks];
    for header in &headers {
        let slot = &mut bodies[header.index - 1];
        if slot.is_some() {
            return Err(format!("cp 重复分片：{}", header.index));
        }
        *slot = Some(header.body.as_str());
    }
    let joined: String = bodies
        .into_iter()
        .enumerate()
        .map(|(index, body)| {
            body.ok_or_else(|| format!("cp 缺第 {} 片", index + 1))
        })
        .collect::<Result<Vec<_>, _>>()?
        .join("");

    let compressed = URL_SAFE_NO_PAD
        .decode(joined.as_bytes())
        .map_err(|_| "cp 正文不是合法 base64url".to_string())?;
    let mut decoder = DeflateDecoder::new(compressed.as_slice());
    let mut raw = Vec::new();
    (&mut decoder)
        .take((MAX_CHECKPOINT_PAYLOAD + 1) as u64)
        .read_to_end(&mut raw)
        .map_err(|error| format!("cp 解压失败：{error}"))?;
    if raw.len() > MAX_CHECKPOINT_PAYLOAD {
        return Err("cp payload 超过上限".to_string());
    }
    let actual_sha = codec::sha8(&raw);
    if !actual_sha.eq_ignore_ascii_case(&first.sha) {
        return Err("cp sha 校验失败".to_string());
    }
    let payload: CheckpointPayload = serde_json::from_slice(&raw)
        .map_err(|error| format!("cp JSON 无法解析：{error}"))?;
    if payload.partition != first.partition
        || payload.gen != first.gen
        || payload.basis != first.basis
        || payload.videos.len() != first.rows
        || payload.partial != first.partial
        || payload.incomplete != first.incomplete
    {
        return Err("cp payload 与 header 不一致".to_string());
    }
    if payload.state_hash.is_empty() {
        return Err("cp 缺 state_hash".to_string());
    }
    Ok(payload)
}

fn covers_of(conn: &Connection, partition: &str) -> Result<BTreeMap<String, CheckpointCover>, String> {
    let mut statement = conn
        .prepare(
            "SELECT dev, last_seq, last_sha FROM sync_cursor
              WHERE partition = ?1 ORDER BY dev",
        )
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map(params![partition], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|error| error.to_string())?;
    let mut covers = BTreeMap::new();
    for row in rows {
        let (dev, s, h) = row.map_err(|error| error.to_string())?;
        covers.insert(dev, CheckpointCover { s, h });
    }
    Ok(covers)
}

/// 在一个一致读事务里生成 payload（不发送、不写 cp 字段）。
pub fn build_checkpoint_with_flags(
    conn: &Connection,
    partition: &str,
    gen: i64,
    partial: bool,
    incomplete: bool,
) -> Result<CheckpointPayload, String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| error.to_string())?;
    let last_segment: Option<i64> = tx
        .query_row(
            "SELECT MAX(msg_id) FROM sync_segment
              WHERE partition = ?1 AND applied = 1",
            params![partition],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    let cp_basis: i64 = tx
        .query_row(
            "SELECT cp_basis FROM sync_partition_state WHERE partition = ?1",
            params![partition],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .unwrap_or(0);
    // 已应用段最大 msg_id；如果段已被 GC 但有 cp，至少从 cp_basis 起。
    let basis = last_segment.unwrap_or(0).max(cp_basis);

    let covers = covers_of(&tx, partition)?;
    let mut videos = Vec::new();
    {
        let mut statement = tx
            .prepare(
                "SELECT key, doc_id, title, title_order, duration_ms, width, height,
                        cover_msg, cover_sha, state_msg, deleted_order, deleted,
                        meta_order, cover_order, duration_order, width_order,
                        height_order, views_base, play_base_ms, updated_at
                   FROM sync_video ORDER BY key",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok(CheckpointVideo {
                    key: row.get(0)?,
                    doc_id: row.get(1)?,
                    title: row.get(2)?,
                    title_order: row.get(3)?,
                    duration_ms: row.get(4)?,
                    width: row.get(5)?,
                    height: row.get(6)?,
                    cover_msg: row.get(7)?,
                    cover_sha: row.get(8)?,
                    state_msg: row.get(9)?,
                    deleted_order: row.get(10)?,
                    deleted: row.get(11)?,
                    meta_order: row.get(12)?,
                    cover_order: row.get(13)?,
                    duration_order: row.get(14)?,
                    width_order: row.get(15)?,
                    height_order: row.get(16)?,
                    views_base: row.get(17)?,
                    play_base_ms: row.get(18)?,
                    updated_at: row.get(19)?,
                })
            })
            .map_err(|error| error.to_string())?;
        for row in rows {
            videos.push(row.map_err(|error| error.to_string())?);
        }
    }
    let mut parts = Vec::new();
    {
        let mut statement = tx
            .prepare(
                "SELECT key, part_no, channel_id, message_id, byte_start, byte_len
                   FROM sync_video_part ORDER BY key, part_no",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok(CheckpointPart {
                    key: row.get(0)?,
                    part_no: row.get(1)?,
                    channel_id: row.get(2)?,
                    message_id: row.get(3)?,
                    byte_start: row.get(4)?,
                    byte_len: row.get(5)?,
                })
            })
            .map_err(|error| error.to_string())?;
        for row in rows {
            parts.push(row.map_err(|error| error.to_string())?);
        }
    }
    let mut views = Vec::new();
    {
        let mut statement = tx
            .prepare("SELECT key, dev, n FROM sync_video_views ORDER BY key, dev")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok(CheckpointView {
                    key: row.get(0)?,
                    dev: row.get(1)?,
                    n: row.get(2)?,
                })
            })
            .map_err(|error| error.to_string())?;
        for row in rows {
            views.push(row.map_err(|error| error.to_string())?);
        }
    }
    let mut play = Vec::new();
    {
        let mut statement = tx
            .prepare(
                "SELECT key, dev, pos_ms, \"order\" FROM sync_video_play
                  ORDER BY key, dev",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok(CheckpointPlay {
                    key: row.get(0)?,
                    dev: row.get(1)?,
                    pos_ms: row.get(2)?,
                    order: row.get(3)?,
                })
            })
            .map_err(|error| error.to_string())?;
        for row in rows {
            play.push(row.map_err(|error| error.to_string())?);
        }
    }
    let tombstones = videos
        .iter()
        .filter(|video| video.deleted_order > 0)
        .map(|video| CheckpointTombstone {
            key: video.key.clone(),
            order: video.deleted_order,
            deleted: video.deleted,
        })
        .collect();
    let state_hash = projection::state_hash(&tx)?;
    let payload = CheckpointPayload {
        partition: partition.to_string(),
        gen,
        basis,
        partial,
        incomplete,
        holes: Vec::new(),
        state_hash,
        covers,
        videos,
        parts,
        views,
        play,
        tombstones,
    };
    tx.commit().map_err(|error| error.to_string())?;
    Ok(payload)
}

/// 完整 cp（partial=false）。
pub fn build_checkpoint(
    conn: &Connection,
    partition: &str,
    gen: i64,
) -> Result<CheckpointPayload, String> {
    build_checkpoint_with_flags(conn, partition, gen, false, false)
}

/// 首版/bootstrap 的 partial cp：不是所有设备都 seed 完。
pub fn build_partial_checkpoint(
    conn: &Connection,
    partition: &str,
    gen: i64,
) -> Result<CheckpointPayload, String> {
    build_checkpoint_with_flags(conn, partition, gen, true, false)
}

/// 生成并发送 cp；全部分片发送成功后才把 cp 字段写进 partition_state。
pub fn publish_checkpoint_with_flags(
    channel: &dyn LogChannel,
    conn: &Connection,
    partition: &str,
    partial: bool,
    incomplete: bool,
) -> Result<CheckpointPublish, String> {
    // 发布期间禁止另一个线程 apply/publish：否则发送分片的中途投影可能变化，
    // cp 的 state_hash 与当前投影不再对应（A4）。
    let _guard = checkpoint_io_guard();
    // VSYNC-13：cp 是投影快照，不能包含还没发送/未回放的本地 op（I9）。
    let pending: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sync_op WHERE partition = ?1 AND state = 'pending'",
            params![partition],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if pending > 0 {
        return Err(format!(
            "还有 {pending} 条 pending op：先 sync_flush / sync_all 再发布 checkpoint（cp 不得包含未回放 op）"
        ));
    }
    let current_gen: i64 = conn
        .query_row(
            "SELECT cp_gen FROM sync_partition_state WHERE partition = ?1",
            params![partition],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .unwrap_or(0);
    let gen = current_gen.saturating_add(1);
    let payload = build_checkpoint_with_flags(conn, partition, gen, partial, incomplete)?;
    // 生成后复核一次：如果 build 期间有并发写入，宁可放弃这次 cp。
    let current_hash = projection::state_hash(conn).map_err(|error| error.to_string())?;
    if current_hash != payload.state_hash {
        return Err(format!(
            "cp 生成后 state_hash 不一致：built={} current={current_hash}",
            payload.state_hash
        ));
    }
    let messages = encode_checkpoint(&payload)?;
    let mut msg_ids = Vec::with_capacity(messages.len());
    for message in &messages {
        let id = channel
            .send_segment(message.as_bytes())
            .map_err(|error| format!("发送 cp 分片失败：{error}"))?;
        msg_ids.push(id);
    }
    let cp_msg = msg_ids.last().copied().unwrap_or(0);
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| error.to_string())?;
    let mut state = sync_store::partition_state(&tx, partition)
        .map_err(|error| error.to_string())?
        .unwrap_or(sync_store::PartitionStateRow {
            partition: partition.to_string(),
            scan_msg: 0,
            basis_msg: 0,
            head_id: None,
            head_gen: 0,
            head_epoch: 0,
            cp_msg: 0,
            cp_gen: 0,
            cp_basis: 0,
            cp_partial: 0,
            cp_incomplete: 0,
            state_hash: None,
            updated_at: 0,
        });
    state.cp_msg = cp_msg;
    state.cp_gen = gen;
    state.cp_basis = payload.basis;
    state.cp_partial = i64::from(partial);
    state.cp_incomplete = i64::from(incomplete);
    // 本地已经拥有 cp 覆盖的世界；下一次 sync 不需要再从频道头扫这些段。
    state.scan_msg = state.scan_msg.max(payload.basis);
    state.basis_msg = state.basis_msg.max(payload.basis);
    state.state_hash = Some(payload.state_hash.clone());
    state.updated_at = payload.gen;
    sync_store::set_partition_state(&tx, &state).map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())?;
    Ok(CheckpointPublish {
        gen,
        basis: payload.basis,
        partial,
        chunks: messages.len(),
        bytes: messages.iter().map(|message| message.len()).sum(),
        msg_ids,
        sha: payload_sha(&payload)?,
        state_hash: payload.state_hash.clone(),
        covers: payload.covers.clone(),
    })
}

/// 完整 cp 发布（兼容旧调用）。
pub fn publish_checkpoint(
    channel: &dyn LogChannel,
    conn: &Connection,
    partition: &str,
) -> Result<CheckpointPublish, String> {
    publish_checkpoint_with_flags(channel, conn, partition, false, false)
}

/// bootstrap 首版 partial cp 发布。
pub fn publish_partial_checkpoint(
    channel: &dyn LogChannel,
    conn: &Connection,
    partition: &str,
) -> Result<CheckpointPublish, String> {
    publish_checkpoint_with_flags(channel, conn, partition, true, false)
}

fn insert_payload(conn: &Connection, payload: &CheckpointPayload) -> Result<(), String> {
    conn.execute("DELETE FROM sync_video", [])
        .map_err(|error| error.to_string())?;
    conn.execute("DELETE FROM sync_video_part", [])
        .map_err(|error| error.to_string())?;
    conn.execute("DELETE FROM sync_video_views", [])
        .map_err(|error| error.to_string())?;
    conn.execute("DELETE FROM sync_video_play", [])
        .map_err(|error| error.to_string())?;

    let now = crate::store::now_ms();
    for video in &payload.videos {
        conn.execute(
            "INSERT INTO sync_video
                (key, doc_id, title, title_order, duration_ms, width, height,
                 cover_msg, cover_sha, state_msg, deleted_order, deleted,
                 meta_order, cover_order, duration_order, width_order,
                 height_order, views_base, play_base_ms, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                     ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
            params![
                video.key,
                video.doc_id,
                video.title,
                video.title_order,
                video.duration_ms,
                video.width,
                video.height,
                video.cover_msg,
                video.cover_sha,
                video.state_msg,
                video.deleted_order,
                video.deleted,
                video.meta_order,
                video.cover_order,
                video.duration_order,
                video.width_order,
                video.height_order,
                video.views_base,
                video.play_base_ms,
                video.updated_at,
            ],
        )
        .map_err(|error| error.to_string())?;
        // VSYNC-06：v4 书架读 sync_video_local；bootstrap 后必须为每部未删除视频
        // 补本机读锚点，否则投影有数据但书架为空（已有本地行时只补不覆盖）。
        if video.deleted == 0 {
            crate::sync::projection::ensure_local_anchor(
                conn,
                &video.key,
                video.title.as_deref(),
                now,
            )?;
        }
    }
    for part in &payload.parts {
        conn.execute(
            "INSERT INTO sync_video_part
                (key, part_no, channel_id, message_id, byte_start, byte_len)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                part.key,
                part.part_no,
                part.channel_id,
                part.message_id,
                part.byte_start,
                part.byte_len
            ],
        )
        .map_err(|error| error.to_string())?;
    }
    for view in &payload.views {
        conn.execute(
            "INSERT INTO sync_video_views (key, dev, n) VALUES (?1, ?2, ?3)",
            params![view.key, view.dev, view.n],
        )
        .map_err(|error| error.to_string())?;
    }
    for play in &payload.play {
        conn.execute(
            "INSERT INTO sync_video_play (key, dev, pos_ms, \"order\")
             VALUES (?1, ?2, ?3, ?4)",
            params![play.key, play.dev, play.pos_ms, play.order],
        )
        .map_err(|error| error.to_string())?;
    }
    for tombstone in &payload.tombstones {
        conn.execute(
            "UPDATE sync_video SET deleted_order = ?1, deleted = ?2 WHERE key = ?3",
            params![tombstone.order, tombstone.deleted, tombstone.key],
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// 应用一个已解析的 checkpoint（单事务）。
///
/// `cp_msg_id` 是 cp 最后一片的消息号；本地只记进 partition_state。
pub fn apply_checkpoint(
    conn: &Connection,
    payload: &CheckpointPayload,
    cp_msg_id: i64,
) -> Result<CheckpointApply, CheckpointError> {
    // 与 publish 互斥：不允许“发布 cp 的同时 apply 段”把 state_hash 弄错位。
    let _guard = checkpoint_io_guard();
    let pending: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sync_op WHERE partition = ?1 AND state = 'pending'",
            params![payload.partition],
            |row| row.get(0),
        )
        .map_err(|error| CheckpointError::Rejected(error.to_string()))?;
    if pending > 0 {
        return Err(CheckpointError::NeedsFlush { pending });
    }
    if payload.incomplete {
        return Err(CheckpointError::Rejected(
            "Stage 12A 仍只应用 incomplete=false 的 cp".to_string(),
        ));
    }

    let tx = conn
        .unchecked_transaction()
        .map_err(|error| CheckpointError::Rejected(error.to_string()))?;
    let current_gen: i64 = tx
        .query_row(
            "SELECT cp_gen FROM sync_partition_state WHERE partition = ?1",
            params![payload.partition],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| CheckpointError::Rejected(error.to_string()))?
        .unwrap_or(0);
    if payload.gen < current_gen {
        return Err(CheckpointError::Rejected(format!(
            "拒绝旧 cp：gen={} < 本地 cp_gen={current_gen}",
            payload.gen
        )));
    }

    insert_payload(&tx, payload).map_err(CheckpointError::Rejected)?;

    tx.execute(
        "DELETE FROM sync_cursor WHERE partition = ?1",
        params![payload.partition],
    )
    .map_err(|error| CheckpointError::Rejected(error.to_string()))?;
    for (dev, cover) in &payload.covers {
        sync_store::set_cursor(
            &tx,
            &sync_store::CursorRow {
                partition: payload.partition.clone(),
                dev: dev.clone(),
                last_seq: cover.s,
                last_sha: cover.h.clone(),
                updated_at: payload.gen,
            },
        )
        .map_err(|error| CheckpointError::Rejected(error.to_string()))?;
    }

    let mut state = sync_store::partition_state(&tx, &payload.partition)
        .map_err(|error| CheckpointError::Rejected(error.to_string()))?
        .unwrap_or(sync_store::PartitionStateRow {
            partition: payload.partition.clone(),
            scan_msg: 0,
            basis_msg: 0,
            head_id: None,
            head_gen: 0,
            head_epoch: 0,
            cp_msg: 0,
            cp_gen: 0,
            cp_basis: 0,
            cp_partial: 0,
            cp_incomplete: 0,
            state_hash: None,
            updated_at: 0,
        });
    state.scan_msg = payload.basis;
    state.basis_msg = payload.basis;
    state.cp_msg = cp_msg_id;
    state.cp_gen = payload.gen;
    state.cp_basis = payload.basis;
    state.cp_partial = i64::from(payload.partial);
    state.cp_incomplete = i64::from(payload.incomplete);
    state.state_hash = Some(payload.state_hash.clone());
    state.updated_at = payload.gen;
    sync_store::set_partition_state(&tx, &state)
        .map_err(|error| CheckpointError::Rejected(error.to_string()))?;

    tx.execute(
        "DELETE FROM sync_segment WHERE partition = ?1 AND msg_id <= ?2",
        params![payload.partition, payload.basis],
    )
    .map_err(|error| CheckpointError::Rejected(error.to_string()))?;
    tx.execute(
        "DELETE FROM sync_hole WHERE partition = ?1",
        params![payload.partition],
    )
    .map_err(|error| CheckpointError::Rejected(error.to_string()))?;
    tx.execute(
        "DELETE FROM sync_segment_draft WHERE partition = ?1",
        params![payload.partition],
    )
    .map_err(|error| CheckpointError::Rejected(error.to_string()))?;

    let actual = projection::state_hash(&tx).map_err(CheckpointError::Rejected)?;
    if actual != payload.state_hash {
        drop(tx);
        let _ = conn.execute(
            "INSERT INTO sync_anomaly (partition, kind, detail, created_at)
             VALUES (?1, 'checkpoint-hash-mismatch', ?2, ?3)",
            params![
                payload.partition,
                format!(
                    "gen={} expected={} actual={actual}",
                    payload.gen, payload.state_hash
                ),
                payload.gen
            ],
        );
        return Err(CheckpointError::Rejected(format!(
            "cp state_hash 不一致：expected={} actual={actual}",
            payload.state_hash
        )));
    }
    tx.commit()
        .map_err(|error| CheckpointError::Rejected(error.to_string()))?;

    // commit 后再算一次：如果并发写入/迁移导致不一致，不能假装成功。
    let after = projection::state_hash(conn).map_err(CheckpointError::Rejected)?;
    if after != payload.state_hash {
        let _ = conn.execute(
            "INSERT INTO sync_anomaly (partition, kind, detail, created_at)
             VALUES (?1, 'checkpoint-hash-mismatch', ?2, ?3)",
            params![
                payload.partition,
                format!(
                    "gen={} after_commit expected={} actual={after}",
                    payload.gen, payload.state_hash
                ),
                payload.gen
            ],
        );
        return Err(CheckpointError::Rejected(format!(
            "cp commit 后 state_hash 不一致：expected={} actual={after}",
            payload.state_hash
        )));
    }
    Ok(CheckpointApply {
        gen: payload.gen,
        basis: payload.basis,
        partial: payload.partial,
        videos: payload.videos.len(),
        parts: payload.parts.len(),
        views: payload.views.len(),
        play: payload.play.len(),
    })
}

/// 从一组 w4c 消息解码并应用。
pub fn apply_checkpoint_messages(
    conn: &Connection,
    messages: &[String],
    cp_msg_id: i64,
) -> Result<CheckpointApply, CheckpointError> {
    let payload = decode_checkpoint(messages).map_err(CheckpointError::Rejected)?;
    apply_checkpoint(conn, &payload, cp_msg_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::memory::{MemoryChannel, MemoryConfig};
    use crate::sync::projection::apply as apply_projection;
    use crate::sync::bus::OpEnvelope;

    fn db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().expect("临时目录");
        let conn = crate::store::open_db(&dir.path().join("wenman.db")).expect("开库");
        (dir, conn)
    }

    fn env(op: &str, key: &str, value: &str, dev: &str, idx: i64) -> OpEnvelope {
        OpEnvelope {
            dev: dev.to_string(),
            seq: 1,
            idx,
            op: op.to_string(),
            entity: "video".to_string(),
            key: key.to_string(),
            field: None,
            value: value.to_string(),
            authored_at: 1_700_000_000_000 + idx,
        }
    }

    fn apply_one(conn: &Connection, order: u64, envelope: &OpEnvelope) {
        let tx = conn.unchecked_transaction().expect("事务");
        apply_projection(&tx, order, envelope).expect("apply");
        tx.commit().expect("提交");
    }

    fn seed(conn: &Connection, count: usize) {
        for index in 0..count {
            apply_one(
                conn,
                10 + index as u64,
                &env(
                    "title",
                    &format!("doc#{index}"),
                    &format!("\"标题{index}\""),
                    "dev-a",
                    0,
                ),
            );
            apply_one(
                conn,
                1000 + index as u64,
                &env("view+", &format!("doc#{index}"), "1", "dev-a", 0),
            );
        }
    }

    #[test]
    fn w4c_roundtrip_and_empty_checkpoint() {
        let (_dir, conn) = db();
        seed(&conn, 3);
        let payload = build_checkpoint(&conn, "video", 1).expect("build");
        let messages = encode_checkpoint(&payload).expect("encode");
        let decoded = decode_checkpoint(&messages).expect("decode");
        assert_eq!(decoded, payload);

        let empty = CheckpointPayload {
            partition: "video".to_string(),
            gen: 2,
            basis: 0,
            state_hash: projection::state_hash(&conn).expect("hash"),
            ..Default::default()
        };
        let empty_messages = encode_checkpoint(&empty).expect("empty encode");
        assert_eq!(empty_messages.len(), 1);
        assert_eq!(decode_checkpoint(&empty_messages).expect("empty decode"), empty);
    }

    #[test]
    fn chunking_missing_duplicate_and_bad_sha_are_rejected() {
        let (_dir, conn) = db();
        seed(&conn, 400);
        let payload = build_checkpoint(&conn, "video", 1).expect("build");
        let messages = encode_checkpoint(&payload).expect("encode");
        assert!(messages.len() > 1, "大 payload 应分片");
        assert!(decode_checkpoint(&messages).is_ok());

        let mut missing = messages.clone();
        missing.pop();
        assert!(decode_checkpoint(&missing).is_err());

        let mut duplicate = messages.clone();
        duplicate.push(messages[0].clone());
        assert!(decode_checkpoint(&duplicate).is_err());

        let mut bad_sha = messages.clone();
        let mut parts: Vec<&str> = bad_sha[0].splitn(12, '|').collect();
        parts[9] = "0000000000000000";
        bad_sha[0] = parts.join("|");
        assert!(decode_checkpoint(&bad_sha).is_err());
    }

    #[test]
    fn apply_checkpoint_restores_projection_and_deletes_old_segments() {
        let (_dir, conn) = db();
        seed(&conn, 2);
        // 放一条 <= basis 的旧段，apply 后必须被删
        conn.execute(
            "INSERT INTO sync_segment
                (partition, msg_id, dev, first_seq, last_seq, count, sha, date, applied)
             VALUES ('video', 1, 'dev-a', 1, 1, 1, 'sha', 1, 1)",
            [],
        )
        .expect("旧段");
        let payload = build_checkpoint(&conn, "video", 1).expect("build");
        let messages = encode_checkpoint(&payload).expect("encode");
        let applied = apply_checkpoint_messages(&conn, &messages, 999).expect("apply");
        assert_eq!(applied.videos, 2);
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_segment WHERE partition = 'video'",
                [],
                |row| row.get(0),
            )
            .expect("数段");
        assert_eq!(count, 0, "msg_id <= basis 的旧段必须删");
        let state = crate::sync_store::partition_state(&conn, "video")
            .expect("state")
            .expect("state 存在");
        assert_eq!(state.cp_msg, 999);
        assert_eq!(state.cp_gen, 1);
        assert_eq!(state.cp_basis, payload.basis);
        assert_eq!(projection::state_hash(&conn).expect("hash"), payload.state_hash);
    }

    #[test]
    fn bad_or_pending_checkpoint_does_not_touch_projection() {
        let (_dir, conn) = db();
        apply_one(&conn, 10, &env("title", "doc#keep", "\"旧投影\"", "dev-a", 0));
        let before = projection::load_all(&conn).expect("before");
        let payload = CheckpointPayload {
            partition: "video".to_string(),
            gen: 1,
            basis: 0,
            state_hash: "0000000000000000".to_string(),
            ..Default::default()
        };
        let error = apply_checkpoint(&conn, &payload, 1).expect_err("坏 hash");
        assert!(format!("{error}").contains("state_hash"));
        assert_eq!(projection::load_all(&conn).expect("after"), before);

        // pending 时拒绝
        let op = crate::sync_store::NewOp {
            partition: "video".to_string(),
            dev: "dev-a".to_string(),
            seq: 1,
            idx: 0,
            op: "title".to_string(),
            entity: "video".to_string(),
            key: "doc#1".to_string(),
            field: Some("title".to_string()),
            value: "\"p\"".to_string(),
            authored_at: 1,
            created_at: 1,
        };
        crate::sync_store::append_op(&conn, &op).expect("pending");
        match apply_checkpoint(&conn, &payload, 1) {
            Err(CheckpointError::NeedsFlush { pending }) => assert_eq!(pending, 1),
            other => panic!("应 NeedsFlush：{other:?}"),
        }
    }

    #[test]
    fn publish_then_apply_from_channel() {
        let (_dir, conn) = db();
        seed(&conn, 1);
        let channel = MemoryChannel::new(MemoryConfig::default());
        let published = publish_checkpoint(&channel, &conn, "video").expect("publish");
        assert!(published.chunks >= 1);
        let raw = channel.read_after(0, 100).expect("读 cp 消息");
        let messages: Vec<String> = raw.iter().map(|message| message.text.clone()).collect();
        let decoded = decode_checkpoint(&messages).expect("decode channel");
        assert_eq!(decoded.gen, published.gen);
        // 新库应用同一 cp
        let (_dir2, conn2) = db();
        apply_checkpoint(&conn2, &decoded, *published.msg_ids.last().unwrap()).expect("apply");
        let local_anchors: i64 = conn2
            .query_row("SELECT COUNT(*) FROM sync_video_local", [], |row| row.get(0))
            .expect("local anchors");
        assert!(
            local_anchors > 0,
            "bootstrap/apply checkpoint 后必须建立 sync_video_local 读锚点（VSYNC-06）"
        );
        assert_eq!(
            projection::state_hash(&conn2).expect("hash"),
            decoded.state_hash
        );
    }

    #[test]
    fn publish_checkpoint_refuses_pending_ops() {
        let (_dir, conn) = db();
        seed(&conn, 1);
        let op = crate::sync_store::NewOp {
            partition: "video".to_string(),
            dev: "dev-a".to_string(),
            seq: 1,
            idx: 0,
            op: "title".to_string(),
            entity: "video".to_string(),
            key: "doc#1".to_string(),
            field: Some("title".to_string()),
            value: "\"未发\"".to_string(),
            authored_at: 1,
            created_at: 1,
        };
        crate::sync_store::append_op(&conn, &op).expect("pending");
        let channel = MemoryChannel::new(MemoryConfig::default());
        let error = publish_checkpoint(&channel, &conn, "video").expect_err("pending 时不许发布 cp");
        assert!(error.contains("pending"), "{error}");
        assert!(
            channel.read_after(0, 10).expect("读频道").is_empty(),
            "被拒绝的发布不能往频道写任何 cp 分片"
        );
    }

    #[test]
    #[ignore = "时序/性能护栏：用 npm run test:timing 串行运行"]
    fn thousand_videos_checkpoint_is_small_and_fast() {
        let (_dir, conn) = db();
        seed(&conn, 1000);
        let start = std::time::Instant::now();
        let payload = build_checkpoint(&conn, "video", 1).expect("build");
        let messages = encode_checkpoint(&payload).expect("encode");
        let bytes: usize = messages.iter().map(|message| message.len()).sum();
        assert!(bytes < 200 * 1024, "1000 部视频 cp 应 <200KB，实际 {bytes}");
        let decoded = decode_checkpoint(&messages).expect("decode");
        let apply_start = std::time::Instant::now();
        let (_dir2, conn2) = db();
        apply_checkpoint(&conn2, &decoded, 1).expect("apply");
        let apply_elapsed = apply_start.elapsed();
        println!(
            "[cp] 1000 videos: bytes={bytes} chunks={} apply={apply_elapsed:?}",
            messages.len()
        );
        /*
         * 阶段 13B：这条是**性能护栏**，不是正确性断言。
         *
         * 原来写死 `<1s`：本机单跑实测 0.87s，只留了 13% 余量 —— 而
         * `cargo test` 默认并行跑 400+ 个用例（含 1000 段 GC / 1000 条 backlog
         * 这类重活），并行时同一份工作实测 2.17s，于是这条会**偶发**失败。
         * 阶段 14D 又新增了内容寻址/alias/清理等用例，并行度更高，单跑仍是
         * ~0.9s、全量并行会到 3s 以上；护栏意图是"1000 部视频恢复不能慢到
         * 几十秒"，放宽到 6s/15s 仍能抓住 10 倍退化，又不会因调度抖动误报。
         */
        assert!(
            apply_elapsed < std::time::Duration::from_secs(6),
            "1000 部视频恢复应 <6s（并行跑时留余量），实际 {apply_elapsed:?}"
        );
        assert!(start.elapsed() < std::time::Duration::from_secs(15));
    }
}
