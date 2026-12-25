//! 阶段 13B（P3-A）：同步段 / 旧指针 / 已删分片的 **GC（janitor）**。
//!
//! ## 只删什么
//!
//! 1. **同步段**（`w4s`）：`msg_id < cp.basis`（已被 checkpoint 世界边界覆盖）
//!    **且** 早于 `keep_days` **且** 不在「最新 `keep_segments` 段」里；
//! 2. **旧 cp / head / root**：只保留最近 `keep_generations` 代（当前代、置顶 root、
//!    当前 head 与它的 cp 分片永远保留）；
//! 3. **本地 `sync_segment` 行**：消息删成功之后同步删（顺序反过来会留下「行没了
//!    但消息还在」的孤儿，虽然幂等但会多一轮）；
//! 4. （可选，默认关）`sync_video_part`：被删除的 key 超过 `parts_keep_days` 后清理。
//!
//! ## 绝不删什么
//!
//! - `sync_op`（这是本地待发/已发日志，不是频道的镜像）；
//! - 当前 cp / 当前 head / 置顶 root / 最新一代的 root 与 head；
//! - `cp.basis` 之后的段（还没进 checkpoint，删了读者就补不回来）；
//! - 其他设备还没 ack 的段（`ack_floor` = min(其它设备 basis, cp.basis)）；
//! - 视频 blob / 频道里的视频消息（任务书 §6.3：本轮只定策略，不批量删）。
//!
//! ## 安全阀
//!
//! - `dry_run` 默认 true：只出计划，不写库、不发删除；
//! - 真实删除必须 `confirm=true`，否则直接报错；
//! - 每批 ≤ **20** 条，批间 sleep；遇到 `FLOOD_WAIT` **停**（记录 retry_after），
//!   不重试、不刷；
//! - `max_deletes` 上限（默认 200）防止一次手滑删太多；被截断时 `truncated=true`。
//!
//! 单 janitor：本模块不自己选举，调用方（`sync_gc` 命令 / bus actor）负责用
//! `sync.publish_root_head == 1`（publisher）+ 租约持有者来保证「只有一台在跑」。

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::store;
use crate::sync::checkpoint::checkpoint_chunk_header;
use crate::sync::ports::{LogChannel, MsgId, TransportError};
use crate::sync::root_head::{parse_head, parse_root};
use crate::sync_store;

/// 每批最多删多少条（任务书 §5.2：≤20）。
pub const GC_BATCH_MAX: usize = 20;
/// 指针发现窗口（真实适配器上限 100）。
pub const GC_POINTER_SCAN: usize = 100;
/// 一次 GC 最多删多少条（防止手滑）。
pub const GC_MAX_DELETES_DEFAULT: usize = 200;

/// GC 参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcOptions {
    pub partition: String,
    /// 本机设备 id（只用于排除自己的 ack）。
    pub dev: String,
    /// 段保留天数（0 = 不做时间淘汰，只按 `keep_segments` 与 `basis` 收敛）。
    pub keep_days: i64,
    /// 无论多旧都保留的最新段数。
    pub keep_segments: usize,
    /// 保留最近几代 cp/head/root。
    pub keep_generations: usize,
    /// 每批删除条数（夹在 1..=20）。
    pub batch: usize,
    /// 批间等待（毫秒）。
    pub batch_interval_ms: i64,
    /// 一次最多删多少条。
    pub max_deletes: usize,
    /// 是否清理「已删除 key」的 `sync_video_part`（默认关）。
    pub prune_deleted_parts: bool,
    /// 已删分片的保留天数。
    pub parts_keep_days: i64,
    pub dry_run: bool,
    pub confirm: bool,
    pub now_secs: i64,
    pub now_ms: i64,
}

impl Default for GcOptions {
    fn default() -> Self {
        Self {
            partition: "video".to_string(),
            dev: String::new(),
            keep_days: 7,
            keep_segments: 200,
            keep_generations: 2,
            batch: GC_BATCH_MAX,
            batch_interval_ms: 400,
            max_deletes: GC_MAX_DELETES_DEFAULT,
            prune_deleted_parts: false,
            parts_keep_days: 7,
            dry_run: true,
            confirm: false,
            now_secs: 0,
            now_ms: 0,
        }
    }
}

/// 计划里的一条（`kind` = `segment` / `head` / `root` / `cp`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcPlanItem {
    pub msg_id: MsgId,
    pub kind: String,
    pub why: String,
}

/// GC 报告（命令层直接序列化；`plan` 只带前 `GC_PLAN_SAMPLE` 条，避免报告过大）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcReport {
    pub partition: String,
    pub dry_run: bool,
    pub confirm: bool,
    pub keep_days: i64,
    pub keep_segments: usize,
    pub keep_generations: usize,
    pub batch: usize,
    /// 当前 checkpoint 的世界边界（段只在 `< basis` 时才能删）。
    pub cp_basis: i64,
    pub cp_msg: i64,
    /// 活跃设备 ack 的最小 basis（没有其它设备时等于 `cp_basis`）。
    pub ack_floor: i64,
    pub segments_total: usize,
    pub segments_kept: usize,
    /// 计划删除的消息数（截断前）。
    pub planned_messages: usize,
    pub plan: Vec<GcPlanItem>,
    pub plan_truncated: bool,
    pub truncated_by_max_deletes: bool,
    pub deleted_messages: usize,
    pub deleted_local_rows: usize,
    pub batches: usize,
    pub pruned_parts: usize,
    pub stopped_on_flood_wait: Option<String>,
    pub errors: Vec<String>,
    pub notes: Vec<String>,
    pub ok: bool,
}

/// 计划里最多带多少条明细（报告体积控制）。
pub const GC_PLAN_SAMPLE: usize = 60;

fn now_or(options: &GcOptions) -> (i64, i64) {
    if options.now_secs > 0 || options.now_ms > 0 {
        return (options.now_secs, options.now_ms);
    }
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as i64)
        .unwrap_or(0);
    (ms / 1000, ms)
}

/// 活跃设备（除自己）的 ack：`sync_device.basis` 里本分区的最小值。
///
/// 没有其它设备 / 字段坏掉 → 返回 `None`，调用方退回 `cp_basis`（对单机是正确
/// 的：唯一设备就是自己的 ack；多设备时坏字段宁可少删，记为 note）。
fn other_device_ack_floor(
    conn: &Connection,
    partition: &str,
    dev: &str,
) -> Result<(Option<i64>, Vec<String>), String> {
    let mut statement = conn
        .prepare("SELECT dev, basis FROM sync_device WHERE retired = 0 AND dev != ?1")
        .map_err(|error| format!("读设备 ack 失败：{error}"))?;
    let rows = statement
        .query_map([dev], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(|error| format!("读设备 ack 失败：{error}"))?;
    let mut floor: Option<i64> = None;
    let mut notes = Vec::new();
    for row in rows {
        let (other, basis) = row.map_err(|error| format!("读设备 ack 失败：{error}"))?;
        let value = basis
            .as_deref()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .and_then(|value| value.get(partition).and_then(|value| value.as_i64()));
        match value {
            Some(value) => {
                floor = Some(floor.map_or(value, |current: i64| current.min(value)));
            }
            None => {
                // 设备在册但没报过这个分区的 ack：保守当成 0（一条都不删）。
                notes.push(format!(
                    "设备 {other} 没有 {partition} 的 ack，按 0 处理（本次不会删段）"
                ));
                floor = Some(0);
            }
        }
    }
    Ok((floor, notes))
}

/// 找出旧指针（head / root / cp 分片）里可以删的。
fn plan_pointers(
    channel: &dyn LogChannel,
    conn: &Connection,
    options: &GcOptions,
    protected: &mut BTreeSet<MsgId>,
    plan: &mut Vec<GcPlanItem>,
    notes: &mut Vec<String>,
) -> Result<(), String> {
    let partition = &options.partition;
    let head = sync_store::head(conn, partition)
        .map_err(|error| format!("读本地 head 失败：{error}"))?;
    let local_gen = head.as_ref().map(|row| row.gen).unwrap_or(0);
    if let Some(row) = &head {
        if let Some(msg_id) = row.msg_id {
            protected.insert(msg_id);
        }
        if row.cp_msg > 0 {
            protected.insert(row.cp_msg);
        }
    }

    let tail = match channel.read_tail(GC_POINTER_SCAN) {
        Ok(tail) => tail,
        Err(error) => {
            notes.push(format!("读频道尾部失败，跳过旧指针清理：{error}"));
            return Ok(());
        }
    };
    let mut heads: Vec<(MsgId, i64, String)> = Vec::new();
    let mut roots: Vec<(MsgId, i64)> = Vec::new();
    let mut cps: Vec<(MsgId, i64)> = Vec::new();
    let mut max_gen = local_gen;
    for message in &tail {
        if message.text.starts_with("w4h|") {
            match parse_head(&message.text) {
                Ok(Some(head)) if head.partition == *partition => {
                    max_gen = max_gen.max(head.gen);
                    heads.push((message.id, head.gen, head.dev.clone()));
                }
                Ok(_) => {}
                Err(error) => notes.push(format!("头部指针解析失败（跳过）：{error}")),
            }
        } else if message.text.starts_with("w4r|") {
            match parse_root(&message.text) {
                Ok(Some(root)) if root.partition == *partition => {
                    max_gen = max_gen.max(root.gen);
                    roots.push((message.id, root.gen));
                }
                Ok(_) => {}
                Err(error) => notes.push(format!("root 指针解析失败（跳过）：{error}")),
            }
        } else if let Some((chunk_partition, gen, _index, _total)) =
            checkpoint_chunk_header(&message.text)
        {
            if chunk_partition == *partition {
                max_gen = max_gen.max(gen);
                cps.push((message.id, gen));
            }
        }
    }
    if let Ok(Some(pinned)) = channel.read_pinned() {
        protected.insert(pinned.id);
    }
    // 最新一代的 head/root/cp 全部保留（可能有并发发布的同代指针）。
    for (msg_id, gen, _dev) in &heads {
        if *gen >= max_gen {
            protected.insert(*msg_id);
        }
    }
    for (msg_id, gen) in &roots {
        if *gen >= max_gen {
            protected.insert(*msg_id);
        }
    }
    for (msg_id, gen) in &cps {
        if *gen >= max_gen {
            protected.insert(*msg_id);
        }
    }

    let keep_generations = options.keep_generations.max(1) as i64;
    let min_keep_gen = (max_gen - keep_generations + 1).max(1);
    let mut push = |msg_id: MsgId, kind: &str, gen: i64| {
        if protected.contains(&msg_id) {
            return;
        }
        plan.push(GcPlanItem {
            msg_id,
            kind: kind.to_string(),
            why: format!("旧指针 gen={gen} < 保留代 {min_keep_gen}"),
        });
    };
    for (msg_id, gen, _dev) in &heads {
        if *gen < min_keep_gen {
            push(*msg_id, "head", *gen);
        }
    }
    for (msg_id, gen) in &roots {
        if *gen < min_keep_gen {
            push(*msg_id, "root", *gen);
        }
    }
    for (msg_id, gen) in &cps {
        if *gen < min_keep_gen {
            push(*msg_id, "cp", *gen);
        }
    }
    Ok(())
}

/// 生成计划并（可选）执行。
pub fn run(
    channel: &dyn LogChannel,
    conn: &Connection,
    options: &GcOptions,
) -> Result<GcReport, String> {
    let (now_secs, now_ms) = now_or(options);
    let partition = options.partition.trim();
    if partition.is_empty() {
        return Err("GC 分区不能为空".to_string());
    }
    if !options.dry_run && !options.confirm {
        return Err(
            "真实删除需要 confirm=true：先跑 dry_run 看计划，确认后再执行".to_string(),
        );
    }
    let batch = options.batch.clamp(1, GC_BATCH_MAX);
    let max_deletes = options.max_deletes.max(1);
    let keep_segments = options.keep_segments;
    let keep_days = options.keep_days.max(0);

    let state = sync_store::partition_state(conn, partition)
        .map_err(|error| format!("读分区状态失败：{error}"))?;
    let cp_basis = state.as_ref().map(|row| row.cp_basis).unwrap_or(0);
    let cp_msg = state.as_ref().map(|row| row.cp_msg).unwrap_or(0);
    let (other_floor, mut notes) = other_device_ack_floor(conn, partition, &options.dev)?;
    let ack_floor = other_floor.map_or(cp_basis, |value| value.min(cp_basis));

    // ── 1) 段 ────────────────────────────────────────────────────────
    let mut segments: Vec<(MsgId, i64)> = Vec::new();
    {
        let mut statement = conn
            .prepare("SELECT msg_id, date FROM sync_segment WHERE partition = ?1 ORDER BY msg_id ASC")
            .map_err(|error| format!("读段失败：{error}"))?;
        let rows = statement
            .query_map([partition], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|error| format!("读段失败：{error}"))?;
        for row in rows {
            segments.push(row.map_err(|error| format!("读段失败：{error}"))?);
        }
    }
    let segments_total = segments.len();
    let keep_from_index = segments_total.saturating_sub(keep_segments);
    let age_cut_secs = now_secs - keep_days.saturating_mul(86_400);

    let mut plan: Vec<GcPlanItem> = Vec::new();
    let mut protected: BTreeSet<MsgId> = BTreeSet::new();
    let mut kept = 0usize;
    for (index, (msg_id, date)) in segments.iter().enumerate() {
        // 必须落在 checkpoint 世界边界内，且在任何设备 ack 之前
        if *msg_id >= ack_floor {
            kept += 1;
            continue;
        }
        if index >= keep_from_index {
            kept += 1;
            continue;
        }
        if keep_days > 0 && *date > age_cut_secs {
            kept += 1;
            continue;
        }
        plan.push(GcPlanItem {
            msg_id: *msg_id,
            kind: "segment".to_string(),
            why: format!(
                "msg={msg_id} < cp.basis={ack_floor}，date={date} 早于 {keep_days} 天"
            ),
        });
    }

    // ── 2) 旧指针 ────────────────────────────────────────────────────
    plan_pointers(
        channel,
        conn,
        options,
        &mut protected,
        &mut plan,
        &mut notes,
    )?;

    // 去重 + 按消息号升序（先删旧的；被 max_deletes 截断时保留最新的）
    plan.sort_by_key(|item| item.msg_id);
    plan.dedup_by_key(|item| item.msg_id);
    let planned_messages = plan.len();
    let mut truncated_by_max_deletes = false;
    if plan.len() > max_deletes {
        plan.truncate(max_deletes);
        truncated_by_max_deletes = true;
        notes.push(format!(
            "计划 {planned_messages} 条超过单次上限 {max_deletes}，本轮只删最早的 {max_deletes} 条"
        ));
    }

    let mut report = GcReport {
        partition: partition.to_string(),
        dry_run: options.dry_run,
        confirm: options.confirm,
        keep_days,
        keep_segments,
        keep_generations: options.keep_generations.max(1),
        batch,
        cp_basis,
        cp_msg,
        ack_floor,
        segments_total,
        segments_kept: kept,
        planned_messages,
        plan: plan.iter().take(GC_PLAN_SAMPLE).cloned().collect(),
        plan_truncated: plan.len() > GC_PLAN_SAMPLE,
        truncated_by_max_deletes,
        deleted_messages: 0,
        deleted_local_rows: 0,
        batches: 0,
        pruned_parts: 0,
        stopped_on_flood_wait: None,
        errors: Vec::new(),
        notes,
        ok: false,
    };

    if options.dry_run {
        report.ok = true;
        report.notes.push("dry_run：没有删任何消息、没有改本地行".to_string());
        return Ok(report);
    }

    // ── 3) 真删（每批 ≤20，批间等待；FLOOD_WAIT 停）─────────────────
    for (batch_index, chunk) in plan.chunks(batch).enumerate() {
        if batch_index > 0 && options.batch_interval_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(
                options.batch_interval_ms.clamp(0, 60_000) as u64,
            ));
        }
        let mut stop = false;
        for item in chunk {
            match channel.delete(item.msg_id) {
                Ok(()) => {
                    report.deleted_messages += 1;
                    if item.kind == "segment" {
                        match conn.execute(
                            "DELETE FROM sync_segment WHERE partition = ?1 AND msg_id = ?2",
                            rusqlite::params![partition, item.msg_id],
                        ) {
                            Ok(rows) => report.deleted_local_rows += rows,
                            Err(error) => {
                                report
                                    .errors
                                    .push(format!("删本地段行失败 msg={}：{error}", item.msg_id));
                                stop = true;
                                break;
                            }
                        }
                    }
                }
                Err(TransportError::FloodWait { seconds }) => {
                    report.stopped_on_flood_wait = Some(format!("retry_after={seconds}s"));
                    report.notes.push(format!(
                        "遇到 FLOOD_WAIT {seconds}s：停止本轮 GC（不重试、不刷）；下一轮请等 {} 秒后再来",
                        seconds.saturating_add(2)
                    ));
                    stop = true;
                    break;
                }
                Err(error) => {
                    report
                        .errors
                        .push(format!("删除消息 {} 失败：{error}", item.msg_id));
                    stop = true;
                    break;
                }
            }
        }
        report.batches += 1;
        if stop {
            break;
        }
    }

    // ── 4) 已删 key 的分片（可选）────────────────────────────────────
    if options.prune_deleted_parts && report.stopped_on_flood_wait.is_none() {
        let parts_keep_days = options.parts_keep_days.max(0);
        let cutoff_ms = now_ms - parts_keep_days.saturating_mul(86_400_000);
        // P01-1 / VSYNC-09：备份副本同样按已删 key + 保留期清理，避免表永久增长。
        match conn.execute(
            "DELETE FROM sync_video_part_backup
              WHERE key IN (SELECT key FROM sync_video
                             WHERE deleted != 0 AND updated_at < ?1)",
            [cutoff_ms],
        ) {
            Ok(rows) => report.pruned_parts += rows,
            Err(error) => report
                .errors
                .push(format!("清理已删备份分片失败：{error}")),
        }
        match conn.execute(
            "DELETE FROM sync_video_part
              WHERE key IN (SELECT key FROM sync_video
                             WHERE deleted != 0 AND updated_at < ?1)",
            [cutoff_ms],
        ) {
            Ok(rows) => report.pruned_parts += rows,
            Err(error) => report
                .errors
                .push(format!("清理已删分片失败：{error}")),
        }
    }

    report.ok = report.errors.is_empty() && report.stopped_on_flood_wait.is_none();
    Ok(report)
}

/// 设备 ack 的写入口：发布/同步后把「本机已连续应用到的最大消息号」记下来，
/// GC 用 `min(ack)` 决定哪些段可以删。多设备看板（`wmdev:`）是 P3-B 的事，
/// 这里先用本地 `sync_device` 表存，属性和设计 §7.5 一致。
pub fn set_device_basis(
    conn: &Connection,
    dev: &str,
    partition: &str,
    basis_msg: i64,
    now_ms: i64,
) -> Result<(), String> {
    if dev.trim().is_empty() {
        return Err("设备 id 为空：无法记录 ack".to_string());
    }
    let existing: Option<String> = conn
        .query_row(
            "SELECT basis FROM sync_device WHERE dev = ?1",
            [dev],
            |row| row.get(0),
        )
        .ok()
        .flatten();
    let mut map: BTreeMap<String, i64> = existing
        .as_deref()
        .and_then(|text| serde_json::from_str::<BTreeMap<String, i64>>(text).ok())
        .unwrap_or_default();
    map.insert(partition.to_string(), basis_msg);
    let text = serde_json::to_string(&map).map_err(|error| format!("序列化 ack 失败：{error}"))?;
    conn.execute(
        "INSERT INTO sync_device (dev, name, cls, basis, lease, proto, last_seen, retired)
         VALUES (?1, NULL, 'desktop', ?2, NULL, 4, ?3, 0)
         ON CONFLICT(dev) DO UPDATE SET basis = excluded.basis, last_seen = excluded.last_seen",
        rusqlite::params![dev, text, now_ms],
    )
    .map_err(|error| format!("写设备 ack 失败：{error}"))?;
    Ok(())
}

/// 读自己的 ack 里本分区的值（诊断）。
pub fn device_basis(conn: &Connection, dev: &str, partition: &str) -> Option<i64> {
    let text: Option<String> = conn
        .query_row("SELECT basis FROM sync_device WHERE dev = ?1", [dev], |row| {
            row.get(0)
        })
        .ok()
        .flatten();
    let map: BTreeMap<String, i64> = text
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default();
    map.get(partition).copied()
}

/// 未被 GC 的段里最大的消息号（给 runtime 写 ack 用）。
pub fn max_applied_segment_msg(conn: &Connection, partition: &str) -> i64 {
    conn.query_row(
        "SELECT COALESCE(MAX(msg_id), 0) FROM sync_segment WHERE partition = ?1",
        [partition],
        |row| row.get(0),
    )
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::checkpoint::publish_partial_checkpoint;
    use crate::sync::memory::{MemoryChannel, MemoryConfig};
    use crate::sync::ports::RawMsg;
    use crate::sync::projection;
    use crate::sync::{bus::OpEnvelope, root_head::publish_root_head};
    use crate::sync_store;
    use tempfile::tempdir;

    fn db() -> (tempfile::TempDir, Connection) {
        let dir = tempdir().expect("临时目录");
        let conn = store::open_db(&dir.path().join("wenman.db")).expect("开库");
        (dir, conn)
    }

    /// 往频道塞 `count` 条消息（id 从 1 开始），本地登记成 `sync_segment`。
    fn seed_segments(
        conn: &Connection,
        channel: &MemoryChannel,
        count: usize,
        date: i64,
    ) -> Vec<i64> {
        let mut ids = Vec::new();
        for index in 0..count {
            let id = channel
                .send_segment(format!("w4s|1|video|dev-a|{index}|{index}|1|x|y").as_bytes())
                .expect("发段");
            sync_store::upsert_segment(
                conn,
                &sync_store::SegmentRow {
                    partition: "video".to_string(),
                    msg_id: id,
                    dev: "dev-a".to_string(),
                    first_seq: index as i64 + 1,
                    last_seq: index as i64 + 1,
                    count: 1,
                    sha: "0000000000000000".to_string(),
                    date,
                    applied: 1,
                },
            )
            .expect("登记段");
            ids.push(id);
        }
        ids
    }

    fn set_partition(conn: &Connection, cp_basis: i64, cp_msg: i64) {
        sync_store::set_partition_state(
            conn,
            &sync_store::PartitionStateRow {
                partition: "video".to_string(),
                scan_msg: cp_basis,
                basis_msg: cp_basis,
                head_id: None,
                head_gen: 1,
                head_epoch: 1,
                cp_msg,
                cp_gen: 1,
                cp_basis,
                cp_partial: 0,
                cp_incomplete: 0,
                state_hash: None,
                updated_at: 1,
            },
        )
        .expect("写分区状态");
    }

    fn options(dry_run: bool) -> GcOptions {
        GcOptions {
            partition: "video".to_string(),
            dev: "dev-a".to_string(),
            keep_days: 1,
            keep_segments: 100,
            keep_generations: 2,
            batch: GC_BATCH_MAX,
            batch_interval_ms: 0,
            max_deletes: 5_000,
            prune_deleted_parts: false,
            parts_keep_days: 7,
            dry_run,
            confirm: !dry_run,
            now_secs: 1_700_000_000,
            now_ms: 1_700_000_000_000,
        }
    }

    #[test]
    fn dry_run_reports_the_plan_without_writing_anything() {
        let (_dir, conn) = db();
        let channel = MemoryChannel::new(MemoryConfig::default());
        let ids = seed_segments(&conn, &channel, 300, 1_690_000_000);
        set_partition(&conn, 300, *ids.last().unwrap());
        let before_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_segment", [], |row| row.get(0))
            .expect("数段");
        assert_eq!(before_rows, 300);

        let report = run(&channel, &conn, &options(true)).expect("dry_run");
        assert!(report.dry_run);
        assert!(report.ok);
        assert_eq!(report.segments_total, 300);
        assert_eq!(report.segments_kept, 100);
        assert_eq!(report.deleted_messages, 0);
        assert_eq!(report.deleted_local_rows, 0);
        assert_eq!(report.planned_messages, 200, "{report:?}");
        assert_eq!(channel.read_tail(2_000).expect("读频道").len(), 300);
        let after_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_segment", [], |row| row.get(0))
            .expect("数段");
        assert_eq!(after_rows, 300, "dry_run 不许改本地行");
    }

    #[test]
    fn thousand_segments_are_gc_ed_to_the_keep_window_on_both_sides() {
        let (_dir, conn) = db();
        let channel = MemoryChannel::new(MemoryConfig::default());
        let ids = seed_segments(&conn, &channel, 1_000, 1_690_000_000);
        set_partition(&conn, 900, *ids.last().unwrap());
        let report = run(&channel, &conn, &options(false)).expect("GC");
        assert!(report.ok, "{report:?}");
        // 段：msg < 900 且不在最新 100 段里 → 1..899
        assert_eq!(report.deleted_messages, 899, "{report:?}");
        assert_eq!(report.deleted_local_rows, 899);
        assert_eq!(channel.read_tail(2_000).expect("读频道").len(), 101);
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_segment", [], |row| row.get(0))
            .expect("数段");
        assert_eq!(left, 101);
        let min_left: i64 = conn
            .query_row("SELECT MIN(msg_id) FROM sync_segment", [], |row| row.get(0))
            .expect("最小");
        assert_eq!(min_left, 900, "保留窗口是 msg>=900");
    }

    #[test]
    fn segments_after_the_checkpoint_basis_are_never_deleted() {
        let (_dir, conn) = db();
        let channel = MemoryChannel::new(MemoryConfig::default());
        let ids = seed_segments(&conn, &channel, 400, 1_690_000_000);
        set_partition(&conn, 200, *ids.last().unwrap());
        let mut config = options(false);
        config.keep_segments = 10;
        let report = run(&channel, &conn, &config).expect("GC");
        let deleted_ids: Vec<MsgId> = report.plan.iter().map(|item| item.msg_id).collect();
        // 计划里不能出现 basis 之后的段
        assert!(
            report
                .plan
                .iter()
                .all(|item| item.kind != "segment" || item.msg_id < 200),
            "计划里有 basis 之后的段：{deleted_ids:?}"
        );
        assert!(report.deleted_messages <= 199);
        let left_after_200: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_segment WHERE msg_id >= 200",
                [],
                |row| row.get(0),
            )
            .expect("数段");
        assert_eq!(left_after_200, 201, "200..400 一段都不能少");
    }

    #[test]
    fn another_device_ack_floor_blocks_segment_gc() {
        let (_dir, conn) = db();
        let channel = MemoryChannel::new(MemoryConfig::default());
        let ids = seed_segments(&conn, &channel, 200, 1_690_000_000);
        set_partition(&conn, 100, *ids.last().unwrap());
        // B 只 ack 到 50：100 之前的段里，50..99 已经覆盖了但 B 还没读
        set_device_basis(&conn, "dev-b", "video", 50, 1_700_000_000_000).expect("写 ack");
        let report = run(&channel, &conn, &options(false)).expect("GC");
        assert_eq!(report.ack_floor, 50, "ack_floor 必须取 min(cp.basis, 设备 ack)");
        assert!(report.plan.iter().all(|item| item.msg_id < 50));
    }

    #[test]
    fn real_deletes_require_confirm() {
        let (_dir, conn) = db();
        let channel = MemoryChannel::new(MemoryConfig::default());
        seed_segments(&conn, &channel, 10, 1_690_000_000);
        set_partition(&conn, 10, 10);
        let mut options = options(false);
        options.confirm = false;
        let error = run(&channel, &conn, &options).expect_err("没 confirm 不许删");
        assert!(error.contains("confirm=true"), "{error}");
    }

    #[test]
    fn old_pointers_are_trimmed_but_the_current_generation_survives() {
        let (_dir, conn) = db();
        let channel = MemoryChannel::new(MemoryConfig::default());
        // 每代：一条 cp 分片 + head + root（用真实发布，字段才合法）
        let tx = conn.unchecked_transaction().expect("事务");
        projection::apply(
            &tx,
            10,
            &OpEnvelope {
                dev: "dev-a".to_string(),
                seq: 1,
                idx: 0,
                op: "title".to_string(),
                entity: "video".to_string(),
                key: "doc#1".to_string(),
                field: Some("title".to_string()),
                value: serde_json::to_string("标题").expect("json"),
                authored_at: 1,
            },
        )
        .expect("apply");
        tx.commit().expect("提交");
        let mut last = None;
        for gen in 1..=5 {
            let cp = publish_partial_checkpoint(&channel, &conn, "video").expect("cp");
            assert_eq!(cp.gen, gen);
            last = Some(
                publish_root_head(&channel, &conn, "video", "dev-a", cp, gen * 100, 1)
                    .expect("指针"),
            );
        }
        let last = last.expect("最后一版");
        let before = channel.read_tail(1_000).expect("tail").len();
        let report = run(&channel, &conn, &options(false)).expect("GC");
        assert!(report.ok, "{report:?}");
        assert!(report.deleted_messages > 0, "旧代指针应该被清掉：{report:?}");
        // 当前 head / 当前 cp / 置顶 root 必须还在
        let tail = channel.read_tail(1_000).expect("tail");
        for needed in [last.head_msg, last.cp_msg, last.root_msg] {
            assert!(
                tail.iter().any(|message| message.id == needed),
                "当前代的指针 {needed} 被删了"
            );
        }
        assert!(channel.read_tail(1_000).expect("tail").len() < before);
    }

    #[test]
    fn flood_wait_stops_the_gc_instead_of_retrying() {
        struct FloodOnDelete {
            inner: MemoryChannel,
            allowed: std::sync::atomic::AtomicUsize,
        }
        impl LogChannel for FloodOnDelete {
            fn send_segment(&self, bytes: &[u8]) -> Result<MsgId, TransportError> {
                self.inner.send_segment(bytes)
            }
            fn read_after(&self, after: MsgId, limit: usize) -> Result<Vec<RawMsg>, TransportError> {
                self.inner.read_after(after, limit)
            }
            fn read_tail(&self, limit: usize) -> Result<Vec<RawMsg>, TransportError> {
                self.inner.read_tail(limit)
            }
            fn delete(&self, id: MsgId) -> Result<(), TransportError> {
                let done = self
                    .allowed
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if done >= 5 {
                    return Err(TransportError::FloodWait { seconds: 42 });
                }
                self.inner.delete(id)
            }
        }
        let (_dir, conn) = db();
        let inner = MemoryChannel::new(MemoryConfig::default());
        let ids = seed_segments(&conn, &inner, 100, 1_690_000_000);
        set_partition(&conn, 100, *ids.last().unwrap());
        let channel = FloodOnDelete {
            inner,
            allowed: std::sync::atomic::AtomicUsize::new(0),
        };
        let mut options = options(false);
        options.keep_segments = 10; // 留 10 条，其余 90 条进计划
        let report = run(&channel, &conn, &options).expect("GC");
        assert_eq!(report.stopped_on_flood_wait.as_deref(), Some("retry_after=42s"));
        assert_eq!(report.deleted_messages, 5, "限流前只删了 5 条");
        assert!(!report.ok, "有限流时 ok=false");
    }

    #[test]
    fn max_deletes_caps_the_batch_and_keeps_the_newest_segments() {
        let (_dir, conn) = db();
        let channel = MemoryChannel::new(MemoryConfig::default());
        let ids = seed_segments(&conn, &channel, 100, 1_690_000_000);
        set_partition(&conn, 100, *ids.last().unwrap());
        let mut options = options(false);
        options.keep_segments = 1;
        options.max_deletes = 10;
        let report = run(&channel, &conn, &options).expect("GC");
        assert_eq!(report.deleted_messages, 10);
        assert!(report.truncated_by_max_deletes);
        assert_eq!(report.planned_messages, 99);
    }

    #[test]
    fn pruning_deleted_parts_respects_the_retention_window() {
        let (_dir, conn) = db();
        let channel = MemoryChannel::new(MemoryConfig::default());
        seed_segments(&conn, &channel, 1, 1_690_000_000);
        set_partition(&conn, 0, 0);
        // 一个已删的旧 key + 一个已删的新 key（只有旧的过保留期）
        for (key, updated_at) in [("doc#1", 1_000_000i64), ("doc#2", 1_699_900_000_000)] {
            conn.execute(
                "INSERT INTO sync_video (key, deleted, deleted_order, updated_at)
                 VALUES (?1, 1, 10, ?2)",
                rusqlite::params![key, updated_at],
            )
            .expect("插投影");
            conn.execute(
                "INSERT INTO sync_video_part (key, part_no, channel_id, message_id, byte_start, byte_len)
                 VALUES (?1, 0, -1001, 1, 0, 10)",
                [key],
            )
            .expect("插分片");
        }
        let mut options = options(false);
        options.prune_deleted_parts = true;
        options.parts_keep_days = 7;
        let report = run(&channel, &conn, &options).expect("GC");
        assert_eq!(report.pruned_parts, 1, "只清过保留期的那个 key");
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_video_part", [], |row| row.get(0))
            .expect("数分片");
        assert_eq!(left, 1);
    }
}
