//! 多设备同步 v4 的本地存储层：schema v30 的 `sync_*` 表 + `video_items.sync_key`。
//!
//! 这一层**只做 SQL**：不认 Telegram、不认频道、不发事件、不启动 actor。
//! 目的只有一个 —— 把 §10.1 的表按状态机暴露成可测试的 CRUD，让上面的
//! 同步引擎（P2 起）可以只依赖这几个函数，而不是到处手写 SQL。
//!
//! 另一条约定：**时间戳一律由调用方传入**（`created_at` / `authored_at` /
//! `updated_at` / `date`），本模块不调 `now_ms()`。
//! 同步逻辑里"谁的时间更晚"就是正确性本身，时钟必须能从外面注入，测试才能
//! 确定性地构造"旧 sent / 新 sent"这类用例；顺带也避免在多个线程里各取一次
//! 时间导致同一条 op 的 created_at 和 authored_at 对不上。
//!
//! 状态机（`sync_op.state`）：`pending`（本地未发）→ `sent`（有频道 msg_id）→
//! `applied`（对端/本地已落到投影）。`skipped` 留给后续的毒段处理，本层不产生。

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

/// 一条待写入 `sync_op` 的新操作。
///
/// `state` 和 `msg_id` 不在这里：新 op 永远是 `pending` + `NULL`，由
/// [`mark_op_sent`] 在真正发到频道后回填 msg_id。这样"写本地日志"和"发送"
/// 是两次独立的、可重试的动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewOp {
    pub partition: String,
    pub dev: String,
    pub seq: i64,
    pub idx: i64,
    pub op: String,
    pub entity: String,
    pub key: String,
    /// LWW 字段名；整实体操作（如 del）为 `None`。
    pub field: Option<String>,
    /// 值的 JSON 文本。同步层不解析它，原样存、原样发。
    pub value: String,
    /// 业务发生时间（仅展示，不参与合并顺序 —— 合并顺序用频道 msg_id）。
    pub authored_at: i64,
    pub created_at: i64,
}

/// `sync_op` 的一行（含发送状态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOpRow {
    pub partition: String,
    pub dev: String,
    pub seq: i64,
    pub idx: i64,
    pub op: String,
    pub entity: String,
    pub key: String,
    pub field: Option<String>,
    pub value: String,
    pub authored_at: i64,
    pub state: String,
    pub msg_id: Option<i64>,
    pub created_at: i64,
    /// B2：已 seal 的段 id（= 段内第一条 op 的 seq）；未 seal 为 None。
    pub segment_id: Option<i64>,
    /// B2：seal 时刻（毫秒，调用方注入；仅诊断/超时用）。
    pub sealed_at: Option<i64>,
}

/// `sync_segment` 的一行：一条频道消息里装着的一段 op。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentRow {
    pub partition: String,
    pub msg_id: i64,
    pub dev: String,
    pub first_seq: i64,
    pub last_seq: i64,
    pub count: i64,
    pub sha: String,
    /// 服务器时间（秒），不是本地毫秒。
    pub date: i64,
    pub applied: i64,
}

/// `sync_cursor` 的一行：某设备在某分区读到哪一段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorRow {
    pub partition: String,
    pub dev: String,
    pub last_seq: i64,
    pub last_sha: String,
    pub updated_at: i64,
}

/// `sync_head` 的一行：分区当前 head 的本地缓存。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadRow {
    pub partition: String,
    pub msg_id: Option<i64>,
    pub gen: i64,
    pub cp_msg: i64,
    pub cp_basis: i64,
    pub epoch: i64,
    pub dev: Option<String>,
    /// JSON `{dev: {s, h}}`，原样存。
    pub covers: Option<String>,
    pub state_hash: Option<String>,
    pub updated_at: i64,
}

/// `sync_partition_state` 的一行：分区级读取水位（给 GC 的 ack / 扫描进度）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionStateRow {
    pub partition: String,
    pub scan_msg: i64,
    pub basis_msg: i64,
    pub head_id: Option<i64>,
    pub head_gen: i64,
    pub head_epoch: i64,
    pub cp_msg: i64,
    pub cp_gen: i64,
    pub cp_basis: i64,
    pub cp_partial: i64,
    pub cp_incomplete: i64,
    pub state_hash: Option<String>,
    pub updated_at: i64,
}

// ─────────────────────────────────────────────────────────────────────────
// sync_op
// ─────────────────────────────────────────────────────────────────────────

fn map_sync_op(row: &rusqlite::Row<'_>) -> rusqlite::Result<SyncOpRow> {
    Ok(SyncOpRow {
        partition: row.get(0)?,
        dev: row.get(1)?,
        seq: row.get(2)?,
        idx: row.get(3)?,
        op: row.get(4)?,
        entity: row.get(5)?,
        key: row.get(6)?,
        field: row.get(7)?,
        value: row.get(8)?,
        authored_at: row.get(9)?,
        state: row.get(10)?,
        msg_id: row.get(11)?,
        created_at: row.get(12)?,
        segment_id: row.get(13)?,
        sealed_at: row.get(14)?,
    })
}

/// 追加一条本地操作。
///
/// 用 `INSERT OR IGNORE` 而不是 upsert：主键 `(partition, dev, seq, idx)` 是
/// 已 seal 的段内位置，**内容一旦分配 seq 就不能再改**（否则重发时 sha 变化，
/// 对端会当成两个不同的段）。所以重复调用只返回 `false`，不覆盖旧值。
///
/// 返回值：真的插入了才为 `true`；主键已存在（重试/重复 enqueue）为 `false`。
pub fn append_op(conn: &Connection, op: &NewOp) -> Result<bool> {
    let changed = conn.execute(
        "INSERT OR IGNORE INTO sync_op
            (partition, dev, seq, idx, op, entity, key, field, value,
             authored_at, state, msg_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'pending', NULL, ?11)",
        params![
            op.partition.as_str(),
            op.dev.as_str(),
            op.seq,
            op.idx,
            op.op.as_str(),
            op.entity.as_str(),
            op.key.as_str(),
            op.field.as_deref(),
            op.value.as_str(),
            op.authored_at,
            op.created_at,
        ],
    )?;
    Ok(changed > 0)
}

/// 某分区里还等着发送的 op，按 `(seq, idx)` 升序。
///
/// `idx` 必须参与排序：同一段里有多个 op 时，seq 相同、idx 决定应用顺序。
pub fn pending_ops(conn: &Connection, partition: &str, limit: i64) -> Result<Vec<SyncOpRow>> {
    let mut statement = conn.prepare(
        "SELECT partition, dev, seq, idx, op, entity, key, field, value,
                authored_at, state, msg_id, created_at, segment_id, sealed_at
           FROM sync_op
          WHERE partition = ?1 AND state = 'pending'
          ORDER BY seq, idx
          LIMIT ?2",
    )?;
    let rows = statement.query_map(params![partition, limit], map_sync_op)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 标记 op 已发到频道，并回填频道消息号。
///
/// 只允许 `pending → sent`：已经 `applied` 的 op 不能被一次迟到的发送回调
/// 改回 `sent`（否则本地状态机倒退，重放逻辑会重复发送）。
/// 返回受影响行数：重复调用、或该 op 已经被处理过时为 0。
pub fn mark_op_sent(
    conn: &Connection,
    partition: &str,
    dev: &str,
    seq: i64,
    idx: i64,
    msg_id: i64,
) -> Result<usize> {
    let changed = conn.execute(
        "UPDATE sync_op
            SET state = 'sent', msg_id = ?5
          WHERE partition = ?1 AND dev = ?2 AND seq = ?3 AND idx = ?4
            AND state = 'pending'",
        params![partition, dev, seq, idx, msg_id],
    )?;
    Ok(changed)
}

/// 标记 op 已应用。
///
/// 幂等：已经是 `applied` 就不再写，返回 0。这样重放/重复 ack 不会把状态
/// 或时间戳改来改去（本表没有 updated_at，但重复 UPDATE 会无谓加写锁）。
pub fn mark_op_applied(
    conn: &Connection,
    partition: &str,
    dev: &str,
    seq: i64,
    idx: i64,
) -> Result<usize> {
    let changed = conn.execute(
        "UPDATE sync_op
            SET state = 'applied'
          WHERE partition = ?1 AND dev = ?2 AND seq = ?3 AND idx = ?4
            AND state <> 'applied'",
        params![partition, dev, seq, idx],
    )?;
    Ok(changed)
}

/// 清理已经发送、且创建时间早于 `older_than_ms` 的 op，返回删除行数。
///
/// **只删 `sent`**：
/// * `pending` 是本机还没发出去的 outbox，删了就是丢用户改动；
/// * `applied` 是已经落到投影的历史记录，保留给诊断/对账（按设计文档
///   §10.1，op 表按保留期裁剪的是"已发"日志，不是应用记录）。
///
/// 时间比较用 `created_at`（入队时间）而不是 `authored_at`（业务时间）：
/// 一条离线设备补传的 op 可能 authored_at 很旧，但它刚发出去，不该被立刻裁掉。
pub fn purge_sent_ops(conn: &Connection, older_than_ms: i64) -> Result<usize> {
    let deleted = conn.execute(
        "DELETE FROM sync_op WHERE state = 'sent' AND created_at < ?1",
        params![older_than_ms],
    )?;
    Ok(deleted)
}

// ─────────────────────────────────────────────────────────────────────────
// sync_segment
// ─────────────────────────────────────────────────────────────────────────

fn map_segment(row: &rusqlite::Row<'_>) -> rusqlite::Result<SegmentRow> {
    Ok(SegmentRow {
        partition: row.get(0)?,
        msg_id: row.get(1)?,
        dev: row.get(2)?,
        first_seq: row.get(3)?,
        last_seq: row.get(4)?,
        count: row.get(5)?,
        sha: row.get(6)?,
        date: row.get(7)?,
        applied: row.get(8)?,
    })
}

/// 记录"这个段已经见过"。
///
/// 主键 `(partition, msg_id)` 冲突时返回 `false`，**不更新**原有行：
/// 同一 msg_id 再来一次，可能只是重读同一段（sha 相同），也可能是内容
/// 不一致的异常段 —— 后者应该由上层记 `sync_anomaly`，绝不能在这里
/// 悄悄覆盖掉先到的 `applied` 状态。
pub fn upsert_segment(conn: &Connection, seg: &SegmentRow) -> Result<bool> {
    let changed = conn.execute(
        "INSERT OR IGNORE INTO sync_segment
            (partition, msg_id, dev, first_seq, last_seq, count, sha, date, applied)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            seg.partition.as_str(),
            seg.msg_id,
            seg.dev.as_str(),
            seg.first_seq,
            seg.last_seq,
            seg.count,
            seg.sha.as_str(),
            seg.date,
            seg.applied,
        ],
    )?;
    Ok(changed > 0)
}

/// 这个段是否已经处理过（按分区 + 频道消息号判断）。
pub fn segment_seen(conn: &Connection, partition: &str, msg_id: i64) -> Result<bool> {
    let seen: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM sync_segment WHERE partition = ?1 AND msg_id = ?2
         )",
        params![partition, msg_id],
        |row| row.get(0),
    )?;
    Ok(seen)
}

// ─────────────────────────────────────────────────────────────────────────
// sync_cursor / sync_head / sync_partition_state
// ─────────────────────────────────────────────────────────────────────────

/// 读某设备在某分区的游标；没读过返回 `None`（调用方按 0 处理）。
pub fn cursor(conn: &Connection, partition: &str, dev: &str) -> Result<Option<CursorRow>> {
    let row = conn
        .query_row(
            "SELECT partition, dev, last_seq, last_sha, updated_at
               FROM sync_cursor
              WHERE partition = ?1 AND dev = ?2",
            params![partition, dev],
            |row| {
                Ok(CursorRow {
                    partition: row.get(0)?,
                    dev: row.get(1)?,
                    last_seq: row.get(2)?,
                    last_sha: row.get(3)?,
                    updated_at: row.get(4)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

/// 写/覆盖某设备在某分区的游标。
///
/// 游标是"单调前进"的语义，但本函数只负责落库；是否允许回退由上层判断
/// （checkpoint rebase 时需要从 cp.covers 重新播种，那就是一次合法的覆盖）。
pub fn set_cursor(conn: &Connection, row: &CursorRow) -> Result<()> {
    conn.execute(
        "INSERT INTO sync_cursor (partition, dev, last_seq, last_sha, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(partition, dev) DO UPDATE SET
             last_seq   = excluded.last_seq,
             last_sha   = excluded.last_sha,
             updated_at = excluded.updated_at",
        params![
            row.partition.as_str(),
            row.dev.as_str(),
            row.last_seq,
            row.last_sha.as_str(),
            row.updated_at,
        ],
    )?;
    Ok(())
}

/// 读分区 head 缓存；没有 head 返回 `None`。
pub fn head(conn: &Connection, partition: &str) -> Result<Option<HeadRow>> {
    let row = conn
        .query_row(
            "SELECT partition, msg_id, gen, cp_msg, cp_basis, epoch, dev, covers,
                    state_hash, updated_at
               FROM sync_head
              WHERE partition = ?1",
            params![partition],
            |row| {
                Ok(HeadRow {
                    partition: row.get(0)?,
                    msg_id: row.get(1)?,
                    gen: row.get(2)?,
                    cp_msg: row.get(3)?,
                    cp_basis: row.get(4)?,
                    epoch: row.get(5)?,
                    dev: row.get(6)?,
                    covers: row.get(7)?,
                    state_hash: row.get(8)?,
                    updated_at: row.get(9)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

/// 写/覆盖分区 head 缓存。
///
/// 注意 `msg_id` / `dev` / `covers` / `state_hash` 都可空：head 刚被删除或
/// 还没发布时，必须允许把旧值显式清成 NULL（`excluded` 会照写 NULL）。
pub fn set_head(conn: &Connection, row: &HeadRow) -> Result<()> {
    conn.execute(
        "INSERT INTO sync_head
            (partition, msg_id, gen, cp_msg, cp_basis, epoch, dev, covers,
             state_hash, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(partition) DO UPDATE SET
             msg_id     = excluded.msg_id,
             gen        = excluded.gen,
             cp_msg     = excluded.cp_msg,
             cp_basis   = excluded.cp_basis,
             epoch      = excluded.epoch,
             dev        = excluded.dev,
             covers     = excluded.covers,
             state_hash = excluded.state_hash,
             updated_at = excluded.updated_at",
        params![
            row.partition.as_str(),
            row.msg_id,
            row.gen,
            row.cp_msg,
            row.cp_basis,
            row.epoch,
            row.dev.as_deref(),
            row.covers.as_deref(),
            row.state_hash.as_deref(),
            row.updated_at,
        ],
    )?;
    Ok(())
}

/// 读分区级读取状态；从没扫过返回 `None`。
pub fn partition_state(conn: &Connection, partition: &str) -> Result<Option<PartitionStateRow>> {
    let row = conn
        .query_row(
            "SELECT partition, scan_msg, basis_msg, head_id, head_gen, head_epoch,
                    cp_msg, cp_gen, cp_basis, cp_partial, cp_incomplete, state_hash,
                    updated_at
               FROM sync_partition_state
              WHERE partition = ?1",
            params![partition],
            |row| {
                Ok(PartitionStateRow {
                    partition: row.get(0)?,
                    scan_msg: row.get(1)?,
                    basis_msg: row.get(2)?,
                    head_id: row.get(3)?,
                    head_gen: row.get(4)?,
                    head_epoch: row.get(5)?,
                    cp_msg: row.get(6)?,
                    cp_gen: row.get(7)?,
                    cp_basis: row.get(8)?,
                    cp_partial: row.get(9)?,
                    cp_incomplete: row.get(10)?,
                    state_hash: row.get(11)?,
                    updated_at: row.get(12)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

/// 写/覆盖分区级读取状态。
///
/// `scan_msg` / `basis_msg` 是**单调水位**，但这里只做持久化；把水位往回拨
/// （比如 rebase 后重新扫描）是上层的决定，存储层不擅自 `max()`。
pub fn set_partition_state(conn: &Connection, row: &PartitionStateRow) -> Result<()> {
    conn.execute(
        "INSERT INTO sync_partition_state
            (partition, scan_msg, basis_msg, head_id, head_gen, head_epoch,
             cp_msg, cp_gen, cp_basis, cp_partial, cp_incomplete, state_hash, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(partition) DO UPDATE SET
             scan_msg      = excluded.scan_msg,
             basis_msg     = excluded.basis_msg,
             head_id       = excluded.head_id,
             head_gen      = excluded.head_gen,
             head_epoch    = excluded.head_epoch,
             cp_msg        = excluded.cp_msg,
             cp_gen        = excluded.cp_gen,
             cp_basis      = excluded.cp_basis,
             cp_partial    = excluded.cp_partial,
             cp_incomplete = excluded.cp_incomplete,
             state_hash    = excluded.state_hash,
             updated_at    = excluded.updated_at",
        params![
            row.partition.as_str(),
            row.scan_msg,
            row.basis_msg,
            row.head_id,
            row.head_gen,
            row.head_epoch,
            row.cp_msg,
            row.cp_gen,
            row.cp_basis,
            row.cp_partial,
            row.cp_incomplete,
            row.state_hash.as_deref(),
            row.updated_at,
        ],
    )?;
    Ok(())
}


/// 频道身份变化的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelSwitch {
    /// 第一次记录频道，或还是同一个频道：读状态保持原样。
    Unchanged,
    /// 旧频道还有 pending op：**不切换**，先让调用方 flush。
    NeedsFlush { pending: i64 },
    /// 频道 id 变了：旧频道的读状态已清掉，返回 old/new 便于日志/断言。
    Reset {
        old_channel_id: i64,
        new_channel_id: i64,
    },
}

/// 绑定/切换某个分区的频道身份（阶段 9）。
///
/// **只做 DB，不发网络请求**。msg_id 与每作者 seq 都只在**单个频道内**有效：
/// 换频道后如果继续用旧 `scan_msg` / `sync_cursor`，新频道从 1 开始的段会被
/// `read_after(old_scan)` 直接漏掉，或被 `segment_seen(old_msg_id)` 当成已见。
///
/// 规则：
/// - **没有行**：插入当前频道，返回 [`ChannelSwitch::Unchanged`]。不清理任何旧
///   读状态 —— 老库第一次升级到 v33 时，现存状态属于当前频道，清了反而丢进度。
/// - **同一频道**：返回 `Unchanged`，一个字节都不动。
/// - **频道变了**：
///   0. 先数该 partition 的 pending op；**>0 直接返回 `NeedsFlush`，不切、不清**。
///      旧频道删掉时无法 flush，本轮不实现 force/drop；
///   1. 清掉该 partition 的 `sync_segment` / `sync_cursor` /
///      `sync_partition_state` / `sync_hole` / `sync_head` / `sync_segment_draft`；
///   2. 该 partition 的 pending op 解除 seal（正常情况下此时 pending=0，保留这步
///      是防御/兼容旧调用）；**不删 op**，sent/applied 也保留；
///   3. **保留 `sync_seq`**：seq 高水位只增不减，重发/换频道都不回退；
///   4. 写一条 `sync_anomaly(kind='channel-changed')`；
///   5. upsert `sync_channel`，返回 `Reset { old, new }`。
///
/// 所有写操作在一个事务里：中途失败不会留下"清了一半"的状态。
pub fn prepare_channel(
    conn: &Connection,
    partition: &str,
    channel_id: i64,
    title: &str,
    now_ms: i64,
) -> Result<ChannelSwitch> {
    let tx = conn.unchecked_transaction()?;
    let existing: Option<i64> = tx
        .query_row(
            "SELECT channel_id FROM sync_channel WHERE partition = ?1",
            params![partition],
            |row| row.get(0),
        )
        .optional()?;

    let Some(old_channel_id) = existing else {
        tx.execute(
            "INSERT INTO sync_channel (partition, channel_id, title, updated_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![partition, channel_id, title, now_ms],
        )?;
        tx.commit()?;
        return Ok(ChannelSwitch::Unchanged);
    };

    if old_channel_id == channel_id {
        tx.commit()?;
        return Ok(ChannelSwitch::Unchanged);
    }

    // 0) 旧频道还有未发 op：先不切。否则旧 seq 会在新频道发出，对端期望
    //    seq=1 会判 Gap，新频道直接停住。调用方应先 sync_flush。
    let pending: i64 = tx.query_row(
        "SELECT COUNT(*) FROM sync_op
          WHERE partition = ?1 AND state = 'pending'",
        params![partition],
        |row| row.get(0),
    )?;
    if pending > 0 {
        tx.commit()?;
        return Ok(ChannelSwitch::NeedsFlush { pending });
    }

    // 1) 读状态只属于旧频道，全部清掉（只清本 partition）。
    for table in [
        "sync_segment",
        "sync_cursor",
        "sync_partition_state",
        "sync_hole",
        "sync_head",
        "sync_segment_draft",
    ] {
        tx.execute(
            &format!("DELETE FROM {table} WHERE partition = ?1"),
            params![partition],
        )?;
    }

    // 2) pending op 解除 seal；op 本身、seq、sent/applied 都保留。
    tx.execute(
        "UPDATE sync_op
            SET segment_id = NULL, sealed_at = NULL
          WHERE partition = ?1 AND state = 'pending'",
        params![partition],
    )?;

    // 3) 记录一次异常，排障时能看出"这里换过频道"。
    tx.execute(
        "INSERT INTO sync_anomaly (partition, kind, detail, created_at)
         VALUES (?1, 'channel-changed', ?2, ?3)",
        params![
            partition,
            format!(
                "old_channel_id={old_channel_id} new_channel_id={channel_id} title={title}"
            ),
            now_ms
        ],
    )?;

    // 4) upsert 新频道。
    tx.execute(
        "INSERT INTO sync_channel (partition, channel_id, title, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(partition) DO UPDATE SET
             channel_id = excluded.channel_id,
             title      = excluded.title,
             updated_at = excluded.updated_at",
        params![partition, channel_id, title, now_ms],
    )?;

    tx.commit()?;
    Ok(ChannelSwitch::Reset {
        old_channel_id,
        new_channel_id: channel_id,
    })
}

/// 强制切换频道的结果（只用于审计/测试）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForceChannelSwitch {
    pub old_channel_id: Option<i64>,
    pub new_channel_id: i64,
    /// 被删掉的本地 sync_op 行数（pending / sent / applied 全删）
    pub deleted_ops: i64,
}

/// **显式强制**切换频道：用于旧频道已删除、NeedsFlush 没有 flush 口的场景。
///
/// 与 [`prepare_channel`] 的区别：
/// - 必须 `confirm == true`，不做任何自动调用；
/// - 删除本 partition 的**全部** `sync_op`（不只 pending）——否则旧 sent/applied
///   的 seq 会和重置后的 seq=1 主键冲突；删了多少行写进 anomaly；
/// - 删除 `sync_seq`，新频道第一条 op 从 seq=1 开始；
/// - 清 6 张读状态表（segment/cursor/partition_state/hole/head/draft）；
/// - 更新 `sync_channel`，写 `channel-force-reset` anomaly；
/// - **不动 v3 表**。
pub fn force_channel_switch(
    conn: &Connection,
    partition: &str,
    channel_id: i64,
    title: &str,
    now_ms: i64,
    confirm: bool,
) -> Result<ForceChannelSwitch> {
    if !confirm {
        anyhow::bail!("强制切换频道需要 confirm=true（会删除本分区的本地 sync_op）");
    }
    let tx = conn.unchecked_transaction()?;
    let old_channel_id: Option<i64> = tx
        .query_row(
            "SELECT channel_id FROM sync_channel WHERE partition = ?1",
            params![partition],
            |row| row.get(0),
        )
        .optional()?;
    let deleted_ops: i64 = tx.query_row(
        "SELECT COUNT(*) FROM sync_op WHERE partition = ?1",
        params![partition],
        |row| row.get(0),
    )?;
    tx.execute("DELETE FROM sync_op WHERE partition = ?1", params![partition])?;
    tx.execute("DELETE FROM sync_seq WHERE partition = ?1", params![partition])?;
    for table in [
        "sync_segment",
        "sync_cursor",
        "sync_partition_state",
        "sync_hole",
        "sync_head",
        "sync_segment_draft",
    ] {
        tx.execute(
            &format!("DELETE FROM {table} WHERE partition = ?1"),
            params![partition],
        )?;
    }
    // P01-1 / VSYNC-19：强制换频道（显式 confirm）时，旧频道的视频投影/别名额/备份
    // 与本地回放标记必须一起清掉，否则新频道会继续看到旧频道的幽灵作品。
    // 只清强制切换，不碰普通 prepare_channel 自动路径，也不删本地扫描文件。
    if partition == "video" {
        for table in [
            "sync_video",
            "sync_video_part",
            "sync_video_part_backup",
            "sync_video_alias",
            "sync_video_views",
            "sync_video_play",
            "sync_local_apply",
        ] {
            tx.execute(&format!("DELETE FROM {table}"), [])?;
        }
    }
    tx.execute(
        "INSERT INTO sync_anomaly (partition, kind, detail, created_at)
         VALUES (?1, 'channel-force-reset', ?2, ?3)",
        params![
            partition,
            format!(
                "old_channel_id={} new_channel_id={channel_id} title={title} deleted_ops={deleted_ops}",
                old_channel_id
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "none".to_string())
            ),
            now_ms
        ],
    )?;
    tx.execute(
        "INSERT INTO sync_channel (partition, channel_id, title, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(partition) DO UPDATE SET
             channel_id = excluded.channel_id,
             title      = excluded.title,
             updated_at = excluded.updated_at",
        params![partition, channel_id, title, now_ms],
    )?;
    tx.commit()?;
    Ok(ForceChannelSwitch {
        old_channel_id,
        new_channel_id: channel_id,
        deleted_ops,
    })
}

// ─────────────────────────────────────────────────────────────────────────
// 段草稿（B2 / schema v31）
//
// 状态机：pending op →（seal）→ 写 sync_segment_draft + 回填 segment_id →
//（发送成功）→ mark_segment_sent（state=sent + 删草稿）。
//
// 为什么必须先把字节存进草稿表再发：发送失败/进程被杀后重试时，**必须复用同一份
// 字节**。重新编码会受"这期间又追加了新 op / 编码顺序变化"影响，对端会把同一条
// 段当成两个不同的段（A9 duplicate-send），去重就失效了。
// ─────────────────────────────────────────────────────────────────────────

/// `sync_segment_draft` 的一行：已 seal、可能还没发出去的段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentDraftRow {
    pub partition: String,
    pub dev: String,
    /// = 段内第一条 op 的 seq（每设备单调，天然唯一）
    pub segment_id: i64,
    pub first_seq: i64,
    pub last_seq: i64,
    pub count: i64,
    /// 编码后的段字节；重发必须原样用它
    pub bytes: Vec<u8>,
    /// 调用方给的 sha（codec 层算），本层不解释
    pub sha: String,
    pub created_at: i64,
}

/// 下一个**将要**分配的 `seq`（只读估计；真正分配用 [`allocate_seq`]）。
///
/// F6：优先读高水位（只增不减）；老库还没有高水位行时退回 `MAX(seq)+1`。
pub fn next_seq(conn: &Connection, partition: &str, dev: &str) -> Result<i64> {
    let high: Option<i64> = conn
        .query_row(
            "SELECT seq_hw FROM sync_seq WHERE partition = ?1 AND dev = ?2",
            params![partition, dev],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(high) = high {
        return Ok(high + 1);
    }
    let max: Option<i64> = conn.query_row(
        "SELECT MAX(seq) FROM sync_op WHERE partition = ?1 AND dev = ?2",
        params![partition, dev],
        |row| row.get(0),
    )?;
    Ok(max.unwrap_or(0) + 1)
}

/// 分配下一个 `seq`（F6：原子 + 高水位，purge 之后也不重用）。
///
/// 单条 UPSERT 同时处理"第一次"和"后续"：
/// - 第一次：插入 `seq_hw = MAX(seq)+1`，`RETURNING seq_hw` 就是新号；
/// - 后续：冲突时 `seq_hw = seq_hw + 1`，RETURNING 也是新号。
/// 单条语句由 SQLite 串行化，多条连接并发调用不会拿到同一个号。
pub fn allocate_seq(conn: &Connection, partition: &str, dev: &str) -> Result<i64> {
    let seq: i64 = conn.query_row(
        "INSERT INTO sync_seq (partition, dev, seq_hw)
         VALUES (?1, ?2,
                 (SELECT COALESCE(MAX(seq), 0) + 1 FROM sync_op
                   WHERE partition = ?1 AND dev = ?2))
         ON CONFLICT(partition, dev) DO UPDATE SET seq_hw = sync_seq.seq_hw + 1
         RETURNING seq_hw",
        params![partition, dev],
        |row| row.get(0),
    )?;
    Ok(seq)
}

/// 分配 seq 并插入 op —— **调用方必须已经在事务里**；本函数绝不 `BEGIN`。
///
/// `VideoSyncPort` 的契约就是「调用方已经在一个事务里」，所以写点路径必须用这个版本，
/// 否则同一连接上会出现嵌套 `BEGIN`（`cannot start a transaction within a transaction`）。
pub fn append_op_with_new_seq_in_tx(
    conn: &Connection,
    template: &NewOp,
) -> Result<(i64, bool)> {
    let seq = allocate_seq(conn, &template.partition, &template.dev)?;
    let changed = conn.execute(
        "INSERT OR IGNORE INTO sync_op
            (partition, dev, seq, idx, op, entity, key, field, value,
             authored_at, state, msg_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'pending', NULL, ?11)",
        params![
            template.partition,
            template.dev,
            seq,
            template.idx,
            template.op,
            template.entity,
            template.key,
            template.field,
            template.value,
            template.authored_at,
            template.created_at,
        ],
    )?;
    Ok((seq, changed > 0))
}

/// 分配 seq 并插入 op —— **同一事务**（F6：不允许"号领了、op 没写"）。
///
/// `template.seq` 会被忽略，用新分配的号。返回 `(seq, 是否真的插入)`。
/// 中途崩溃整笔回滚，高水位也跟着回滚，不会留下空洞或重号。
///
/// 兼容入口：autocommit 时自己开事务；已经在事务里时复用调用方事务（不再 BEGIN）。
pub fn append_op_with_new_seq(conn: &Connection, template: &NewOp) -> Result<(i64, bool)> {
    if conn.is_autocommit() {
        let tx = conn.unchecked_transaction()?;
        let result = append_op_with_new_seq_in_tx(&tx, template)?;
        tx.commit()?;
        Ok(result)
    } else {
        append_op_with_new_seq_in_tx(conn, template)
    }
}

/// 读回还没发出去的草稿（崩溃恢复/重试用）。
///
/// 按 `segment_id` 升序取最早一条：同一设备同一分区正常情况下最多一条。
pub fn pending_draft(
    conn: &Connection,
    partition: &str,
    dev: &str,
) -> Result<Option<SegmentDraftRow>> {
    let mut statement = conn.prepare(
        "SELECT partition, dev, segment_id, first_seq, last_seq, count, bytes, sha, created_at
           FROM sync_segment_draft
          WHERE partition = ?1 AND dev = ?2
          ORDER BY segment_id ASC
          LIMIT 1",
    )?;
    let draft = statement
        .query_row(params![partition, dev], |row| {
            Ok(SegmentDraftRow {
                partition: row.get(0)?,
                dev: row.get(1)?,
                segment_id: row.get(2)?,
                first_seq: row.get(3)?,
                last_seq: row.get(4)?,
                count: row.get(5)?,
                bytes: row.get(6)?,
                sha: row.get(7)?,
                created_at: row.get(8)?,
            })
        })
        .optional()?;
    Ok(draft)
}

/// 把一批 pending op 封成段：编码一次、存草稿、给这些 op 打上 `segment_id`。
///
/// - 已有草稿 → **直接返回它**（重试路径，绝不再编码一次）；
/// - 没有可封的 op → `Ok(None)`；
/// - 整个"建草稿 + 标 segment_id"在一个事务里，崩在中间不会留下"标了段却没有字节"的 op。
///
/// `encode` 由调用方注入（codec 层），返回 `(bytes, sha)`；本层不依赖 codec。
pub fn seal_ops<F>(
    conn: &Connection,
    partition: &str,
    dev: &str,
    limit: usize,
    now_ms: i64,
    encode: F,
) -> Result<Option<SegmentDraftRow>>
where
    F: FnOnce(&[SyncOpRow]) -> (Vec<u8>, String),
{
    // 重试路径：已经 seal 过就直接复用同一份字节
    if let Some(draft) = pending_draft(conn, partition, dev)? {
        return Ok(Some(draft));
    }

    let mut statement = conn.prepare(
        "SELECT partition, dev, seq, idx, op, entity, key, field, value,
                authored_at, state, msg_id, created_at, segment_id, sealed_at
           FROM sync_op
          WHERE partition = ?1 AND dev = ?2 AND state = 'pending' AND segment_id IS NULL
          ORDER BY seq, idx
          LIMIT ?3",
    )?;
    let rows = statement.query_map(params![partition, dev, limit as i64], map_sync_op)?;
    let mut ops = Vec::new();
    for row in rows {
        ops.push(row?);
    }
    drop(statement);
    if ops.is_empty() {
        return Ok(None);
    }

    let first_seq = ops[0].seq;
    let last_seq = ops[ops.len() - 1].seq;
    let segment_id = first_seq;
    let (bytes, sha) = encode(&ops);

    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO sync_segment_draft
            (partition, dev, segment_id, first_seq, last_seq, count, bytes, sha, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            partition,
            dev,
            segment_id,
            first_seq,
            last_seq,
            ops.len() as i64,
            bytes,
            sha,
            now_ms
        ],
    )?;
    for op in &ops {
        tx.execute(
            "UPDATE sync_op
                SET segment_id = ?5, sealed_at = ?6
              WHERE partition = ?1 AND dev = ?2 AND seq = ?3 AND idx = ?4
                AND segment_id IS NULL",
            params![partition, dev, op.seq, op.idx, segment_id, now_ms],
        )?;
    }
    tx.commit()?;

    Ok(Some(SegmentDraftRow {
        partition: partition.to_string(),
        dev: dev.to_string(),
        segment_id,
        first_seq,
        last_seq,
        count: ops.len() as i64,
        bytes,
        sha,
        created_at: now_ms,
    }))
}

/// 段已发到频道：把这段的 op 标成 `sent` + 回填 msg_id，并删掉草稿。
///
/// 返回真正被标记的 op 数（重复调用/已被标过为 0）。
pub fn mark_segment_sent(
    conn: &Connection,
    partition: &str,
    dev: &str,
    segment_id: i64,
    msg_id: i64,
    _sent_at_ms: i64,
) -> Result<usize> {
    let tx = conn.unchecked_transaction()?;
    let changed = tx.execute(
        "UPDATE sync_op
            SET state = 'sent', msg_id = ?4
          WHERE partition = ?1 AND dev = ?2 AND segment_id = ?3
            AND state = 'pending'",
        params![partition, dev, segment_id, msg_id],
    )?;
    tx.execute(
        "DELETE FROM sync_segment_draft
          WHERE partition = ?1 AND dev = ?2 AND segment_id = ?3",
        params![partition, dev, segment_id],
    )?;
    tx.commit()?;
    Ok(changed)
}

/// 放弃一段草稿（编码坏了/段被拒）：删草稿并把 op 退回"未 seal"，允许重新封段。
pub fn drop_draft(conn: &Connection, partition: &str, dev: &str, segment_id: i64) -> Result<usize> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE sync_op
            SET segment_id = NULL, sealed_at = NULL
          WHERE partition = ?1 AND dev = ?2 AND segment_id = ?3
            AND state = 'pending'",
        params![partition, dev, segment_id],
    )?;
    let removed = tx.execute(
        "DELETE FROM sync_segment_draft
          WHERE partition = ?1 AND dev = ?2 AND segment_id = ?3",
        params![partition, dev, segment_id],
    )?;
    tx.commit()?;
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 建一个真实的 v30 库（走 `open_db`，保证表结构与生产一致）。
    fn test_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().expect("建临时目录");
        let conn = crate::store::open_db(&dir.path().join("wenman.db")).expect("打开 v30 库");
        (dir, conn)
    }

    fn new_op(seq: i64, idx: i64) -> NewOp {
        NewOp {
            partition: "video".to_string(),
            dev: "devA".to_string(),
            seq,
            idx,
            op: "set".to_string(),
            entity: "video".to_string(),
            key: format!("doc#{seq}"),
            field: Some("title".to_string()),
            value: format!("{{\"seq\":{seq}}}"),
            authored_at: 100,
            created_at: 1000 + seq,
        }
    }

    fn state_and_msg(conn: &Connection, partition: &str, dev: &str, seq: i64, idx: i64) -> (String, Option<i64>) {
        conn.query_row(
            "SELECT state, msg_id FROM sync_op
              WHERE partition = ?1 AND dev = ?2 AND seq = ?3 AND idx = ?4",
            params![partition, dev, seq, idx],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("读 op 状态")
    }

    #[test]
    fn append_op_inserts_pending_row_with_all_fields() {
        let (_dir, conn) = test_db();
        let mut op = new_op(1, 0);
        op.field = None;
        op.value = "{\"deleted\":true}".to_string();

        assert!(append_op(&conn, &op).expect("追加 op"), "第一次必须真的插入");

        let rows = pending_ops(&conn, "video", 10).expect("读 pending");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].partition, "video");
        assert_eq!(rows[0].dev, "devA");
        assert_eq!(rows[0].seq, 1);
        assert_eq!(rows[0].idx, 0);
        assert_eq!(rows[0].op, "set");
        assert_eq!(rows[0].entity, "video");
        assert_eq!(rows[0].key, "doc#1");
        assert_eq!(rows[0].field, None);
        assert_eq!(rows[0].value, "{\"deleted\":true}");
        assert_eq!(rows[0].authored_at, 100);
        assert_eq!(rows[0].state, "pending");
        assert_eq!(rows[0].msg_id, None);
        assert_eq!(rows[0].created_at, op.created_at);
    }

    #[test]
    fn append_op_is_idempotent_by_primary_key() {
        let (_dir, conn) = test_db();
        let op = new_op(2, 1);
        assert!(append_op(&conn, &op).expect("第一次"));
        let mut same_pk = op.clone();
        same_pk.value = "{\"seq\":999}".to_string();
        assert!(
            !append_op(&conn, &same_pk).expect("第二次"),
            "主键冲突应返回 false"
        );

        let rows = pending_ops(&conn, "video", 10).expect("读 pending");
        assert_eq!(rows.len(), 1, "不能因为重复 enqueue 多出一行");
        assert_eq!(rows[0].value, "{\"seq\":2}", "已 seal 的 op 内容不许被覆盖");
    }

    #[test]
    fn pending_ops_are_ordered_by_seq_then_idx() {
        let (_dir, conn) = test_db();
        for (seq, idx) in [(2, 0), (1, 1), (1, 0), (2, 1)] {
            assert!(append_op(&conn, &new_op(seq, idx)).expect("追加"));
        }
        let order: Vec<(i64, i64)> = pending_ops(&conn, "video", 100)
            .expect("读 pending")
            .into_iter()
            .map(|row| (row.seq, row.idx))
            .collect();
        assert_eq!(order, vec![(1, 0), (1, 1), (2, 0), (2, 1)]);
    }

    #[test]
    fn pending_ops_are_scoped_to_partition_and_limit() {
        let (_dir, conn) = test_db();
        let mut other = new_op(1, 0);
        other.partition = "ai".to_string();
        append_op(&conn, &new_op(1, 0)).expect("video seq1");
        append_op(&conn, &new_op(2, 0)).expect("video seq2");
        append_op(&conn, &other).expect("ai seq1");

        let first = pending_ops(&conn, "video", 1).expect("读一条");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].seq, 1);
        let all_video = pending_ops(&conn, "video", 100).expect("读全部 video");
        assert_eq!(
            all_video.iter().map(|row| row.seq).collect::<Vec<_>>(),
            vec![1, 2]
        );
        let ai = pending_ops(&conn, "ai", 100).expect("读 ai");
        assert_eq!(ai.len(), 1);
        assert_eq!(ai[0].partition, "ai");
    }

    #[test]
    fn mark_op_sent_records_msg_id_and_is_not_repeatable() {
        let (_dir, conn) = test_db();
        append_op(&conn, &new_op(3, 0)).expect("追加");

        assert_eq!(
            mark_op_sent(&conn, "video", "devA", 3, 0, 9001).expect("标记 sent"),
            1
        );
        let (state, msg_id) = state_and_msg(&conn, "video", "devA", 3, 0);
        assert_eq!(state, "sent");
        assert_eq!(msg_id, Some(9001));
        assert!(
            pending_ops(&conn, "video", 10).expect("读 pending").is_empty(),
            "sent 的 op 不应再出现在 pending 里"
        );

        // 重复发送回调不许改回 sent / 改 msg_id。
        assert_eq!(
            mark_op_sent(&conn, "video", "devA", 3, 0, 9002).expect("重复标记"),
            0
        );
        assert_eq!(state_and_msg(&conn, "video", "devA", 3, 0), ("sent".to_string(), Some(9001)));
    }

    #[test]
    fn mark_op_applied_is_idempotent() {
        let (_dir, conn) = test_db();
        append_op(&conn, &new_op(4, 2)).expect("追加");

        assert_eq!(
            mark_op_applied(&conn, "video", "devA", 4, 2).expect("标记 applied"),
            1
        );
        assert_eq!(
            state_and_msg(&conn, "video", "devA", 4, 2).0,
            "applied".to_string()
        );
        assert_eq!(
            mark_op_applied(&conn, "video", "devA", 4, 2).expect("重复标记"),
            0,
            "已经是 applied 时不应重复写"
        );

        // applied 之后一次迟到的 mark_sent 不能把状态倒退回 sent。
        assert_eq!(
            mark_op_sent(&conn, "video", "devA", 4, 2, 123).expect("迟到的 sent"),
            0
        );
        assert_eq!(
            state_and_msg(&conn, "video", "devA", 4, 2).0,
            "applied".to_string()
        );
    }

    #[test]
    fn purge_sent_ops_deletes_only_old_sent_rows() {
        let (_dir, conn) = test_db();

        // 旧 sent（会被删）
        let mut old_sent = new_op(1, 0);
        old_sent.created_at = 100;
        append_op(&conn, &old_sent).expect("旧 sent");
        mark_op_sent(&conn, "video", "devA", 1, 0, 11).expect("标记 sent");

        // 旧 pending（必须留：还没发出去）
        let mut old_pending = new_op(2, 0);
        old_pending.created_at = 100;
        append_op(&conn, &old_pending).expect("旧 pending");

        // 旧 applied（必须留：已经落到投影，用于对账）
        let mut old_applied = new_op(3, 0);
        old_applied.created_at = 100;
        append_op(&conn, &old_applied).expect("旧 applied");
        mark_op_applied(&conn, "video", "devA", 3, 0).expect("标记 applied");

        // 新 sent（没到保留期）
        let mut new_sent = new_op(4, 0);
        new_sent.created_at = 5000;
        append_op(&conn, &new_sent).expect("新 sent");
        mark_op_sent(&conn, "video", "devA", 4, 0, 12).expect("标记 sent");

        // 只按 created_at 裁：阈值为 3000，旧的 100 被删，新的 5000 保留。
        assert_eq!(purge_sent_ops(&conn, 3000).expect("清理"), 1);
        assert_eq!(purge_sent_ops(&conn, 3000).expect("重复清理"), 0);

        let seqs: Vec<i64> = {
            let mut statement = conn
                .prepare("SELECT seq FROM sync_op ORDER BY seq")
                .expect("查剩余 op");
            statement
                .query_map([], |row| row.get(0))
                .expect("查询")
                .flatten()
                .collect()
        };
        assert_eq!(seqs, vec![2, 3, 4], "只应删掉旧的 sent 行");
    }

    #[test]
    fn upsert_segment_dedupes_by_partition_and_msg() {
        let (_dir, conn) = test_db();
        let segment = SegmentRow {
            partition: "video".to_string(),
            msg_id: 77,
            dev: "devA".to_string(),
            first_seq: 1,
            last_seq: 3,
            count: 3,
            sha: "abcd".to_string(),
            date: 1_700_000_000,
            applied: 1,
        };
        assert!(upsert_segment(&conn, &segment).expect("第一次"));
        let mut replay = segment.clone();
        replay.applied = 0;
        assert!(!upsert_segment(&conn, &replay).expect("重复"), "已存在应返回 false");

        let (count, applied): (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), MAX(applied) FROM sync_segment
                  WHERE partition = 'video' AND msg_id = 77",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("读段");
        assert_eq!(count, 1, "同一 (partition, msg_id) 只能有一行");
        assert_eq!(applied, 1, "重复段不能覆盖先到的 applied 状态");
    }

    #[test]
    fn segment_seen_reflects_stored_rows() {
        let (_dir, conn) = test_db();
        assert!(!segment_seen(&conn, "video", 88).expect("查未见过"));
        let segment = SegmentRow {
            partition: "video".to_string(),
            msg_id: 88,
            dev: "devA".to_string(),
            first_seq: 10,
            last_seq: 12,
            count: 3,
            sha: "beef".to_string(),
            date: 1,
            applied: 0,
        };
        assert!(upsert_segment(&conn, &segment).expect("插入"));
        assert!(segment_seen(&conn, "video", 88).expect("查见过"));
        assert!(!segment_seen(&conn, "ai", 88).expect("分区要隔离"));
    }

    #[test]
    fn cursor_round_trips_and_set_overwrites() {
        let (_dir, conn) = test_db();
        assert_eq!(cursor(&conn, "video", "devA").expect("初始"), None);

        let first = CursorRow {
            partition: "video".to_string(),
            dev: "devA".to_string(),
            last_seq: 10,
            last_sha: "aaa".to_string(),
            updated_at: 1000,
        };
        set_cursor(&conn, &first).expect("写游标");
        assert_eq!(
            cursor(&conn, "video", "devA").expect("读").as_ref(),
            Some(&first)
        );

        let second = CursorRow {
            last_seq: 20,
            last_sha: "bbb".to_string(),
            updated_at: 2000,
            ..first
        };
        set_cursor(&conn, &second).expect("覆盖游标");
        assert_eq!(cursor(&conn, "video", "devA").expect("读"), Some(second));
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_cursor", [], |row| row.get(0))
            .expect("数游标");
        assert_eq!(rows, 1, "覆盖写不能插出第二行");
    }

    #[test]
    fn head_round_trips_and_can_clear_nullable_fields() {
        let (_dir, conn) = test_db();
        assert_eq!(head(&conn, "video").expect("初始"), None);

        let full = HeadRow {
            partition: "video".to_string(),
            msg_id: Some(501),
            gen: 7,
            cp_msg: 400,
            cp_basis: 399,
            epoch: 3,
            dev: Some("devA".to_string()),
            covers: Some("{\"devA\":{\"s\":1,\"h\":\"aa\"}}".to_string()),
            state_hash: Some("1234".to_string()),
            updated_at: 1000,
        };
        set_head(&conn, &full).expect("写 head");
        assert_eq!(
            head(&conn, "video").expect("读").as_ref(),
            Some(&full)
        );

        // head 被删除/还没发布时，可空字段要能真的清成 NULL。
        let cleared = HeadRow {
            msg_id: None,
            dev: None,
            covers: None,
            state_hash: None,
            gen: 8,
            updated_at: 2000,
            ..full
        };
        set_head(&conn, &cleared).expect("清空 head 可空字段");
        assert_eq!(head(&conn, "video").expect("读"), Some(cleared));
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_head", [], |row| row.get(0))
            .expect("数 head");
        assert_eq!(rows, 1);
    }

    #[test]
    fn partition_state_round_trips_and_overwrites() {
        let (_dir, conn) = test_db();
        assert_eq!(partition_state(&conn, "video").expect("初始"), None);

        let first = PartitionStateRow {
            partition: "video".to_string(),
            scan_msg: 900,
            basis_msg: 850,
            head_id: Some(901),
            head_gen: 4,
            head_epoch: 2,
            cp_msg: 800,
            cp_gen: 3,
            cp_basis: 799,
            cp_partial: 0,
            cp_incomplete: 0,
            state_hash: Some("abcd".to_string()),
            updated_at: 1000,
        };
        set_partition_state(&conn, &first).expect("写状态");
        assert_eq!(
            partition_state(&conn, "video").expect("读").as_ref(),
            Some(&first)
        );

        let second = PartitionStateRow {
            scan_msg: 1200,
            basis_msg: 1100,
            head_id: None,
            cp_msg: 1000,
            cp_basis: 999,
            state_hash: None,
            updated_at: 2000,
            ..first
        };
        set_partition_state(&conn, &second).expect("覆盖状态");
        assert_eq!(
            partition_state(&conn, "video").expect("读"),
            Some(second)
        );
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_partition_state", [], |row| {
                row.get(0)
            })
            .expect("数状态");
        assert_eq!(rows, 1);
    }
}

#[cfg(test)]
mod channel_identity_tests {
    use super::*;

    fn test_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().expect("建临时目录");
        let conn = crate::store::open_db(&dir.path().join("wenman.db")).expect("打开库");
        (dir, conn)
    }

    /// 种一份"旧频道读了一半"的完整状态：scan_msg=5、5 条已见段、cursor=5、
    /// hole、head、draft、sent/applied 两种 op、seq 高水位 7。
    /// `include_pending` 控制是否再放一条 pending op（=1 时换频道应返回 NeedsFlush）。
    fn seed_read_state(conn: &Connection, include_pending: bool) {
        conn.execute_batch(
            r#"
            INSERT INTO sync_op
                (partition, dev, seq, idx, op, entity, key, field, value,
                 authored_at, state, msg_id, created_at, segment_id, sealed_at)
            VALUES
                ('video', 'devA', 2, 0, 'title', 'video', 'doc#2', 'title',
                 '"sent"', 2, 'sent', 10, 2, 2, 2),
                ('video', 'devA', 3, 0, 'title', 'video', 'doc#3', 'title',
                 '"applied"', 3, 'applied', 11, 3, NULL, NULL);
            INSERT INTO sync_seq (partition, dev, seq_hw) VALUES ('video', 'devA', 7);

            INSERT INTO sync_segment
                (partition, msg_id, dev, first_seq, last_seq, count, sha, date, applied)
            VALUES
                ('video', 1, 'devB', 1, 1, 1, 's1', 1, 1),
                ('video', 2, 'devB', 2, 2, 1, 's2', 2, 1),
                ('video', 3, 'devB', 3, 3, 1, 's3', 3, 1),
                ('video', 4, 'devB', 4, 4, 1, 's4', 4, 1),
                ('video', 5, 'devB', 5, 5, 1, 's5', 5, 1),
                ('audio', 9, 'devB', 1, 1, 1, 'a1', 1, 1);

            INSERT INTO sync_cursor (partition, dev, last_seq, last_sha, updated_at)
            VALUES ('video', 'devB', 5, 's5', 1), ('audio', 'devB', 1, 'a1', 1);

            INSERT INTO sync_partition_state
                (partition, scan_msg, basis_msg, head_id, head_gen, head_epoch,
                 cp_msg, cp_basis, state_hash, updated_at)
            VALUES
                ('video', 5, 0, NULL, 5, 0, 0, 0, NULL, 1),
                ('audio', 9, 0, NULL, 0, 0, 0, 0, NULL, 1);

            INSERT INTO sync_hole (partition, dev, expected_seq, msg_id, sha, created_at)
            VALUES ('video', 'devB', 6, 6, '', 1);

            INSERT INTO sync_head
                (partition, msg_id, gen, cp_msg, cp_basis, epoch, dev, covers,
                 state_hash, updated_at)
            VALUES ('video', 5, 1, 0, 0, 0, NULL, NULL, NULL, 1);

            INSERT INTO sync_segment_draft
                (partition, dev, segment_id, first_seq, last_seq, count, bytes, sha, created_at)
            VALUES ('video', 'devA', 1, 1, 1, 1, x'00', 'sha', 1);
            "#,
        )
        .expect("种旧频道状态");

        if include_pending {
            conn.execute(
                "INSERT INTO sync_op
                    (partition, dev, seq, idx, op, entity, key, field, value,
                     authored_at, state, msg_id, created_at, segment_id, sealed_at)
                 VALUES ('video', 'devA', 1, 0, 'title', 'video', 'doc#1',
                         'title', '\"pending\"', 1, 'pending', NULL, 1, 1, 1)",
                [],
            )
            .expect("种 pending op");
        }
    }

    fn count(conn: &Connection, table: &str, partition: &str) -> i64 {
        conn.query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE partition = ?1"),
            params![partition],
            |row| row.get(0),
        )
        .expect("数行")
    }

    fn read_counts(conn: &Connection, partition: &str) -> [i64; 6] {
        [
            count(conn, "sync_segment", partition),
            count(conn, "sync_cursor", partition),
            count(conn, "sync_partition_state", partition),
            count(conn, "sync_hole", partition),
            count(conn, "sync_head", partition),
            count(conn, "sync_segment_draft", partition),
        ]
    }

    #[test]
    fn switching_channel_clears_read_state_but_keeps_ops_and_seq() {
        let (_dir, conn) = test_db();
        assert_eq!(
            prepare_channel(&conn, "video", 100, "频道A", 1).expect("首次绑定"),
            ChannelSwitch::Unchanged
        );
        seed_read_state(&conn, false);

        let switch = prepare_channel(&conn, "video", 200, "频道B", 2).expect("切频道");
        assert_eq!(
            switch,
            ChannelSwitch::Reset {
                old_channel_id: 100,
                new_channel_id: 200
            }
        );

        // 本分区的读状态全清；其它分区不受影响。
        assert_eq!(
            read_counts(&conn, "video"),
            [0, 0, 0, 0, 0, 0],
            "旧频道的 segment/cursor/partition_state/hole/head/draft 都要清"
        );
        assert_eq!(count(&conn, "sync_segment", "audio"), 1, "别的分区不能动");
        assert_eq!(count(&conn, "sync_cursor", "audio"), 1);

        // pending=0 才允许切；sent / applied 原样保留。
        let states: Vec<(String, i64)> = {
            let mut statement = conn
                .prepare(
                    "SELECT state, COUNT(*) FROM sync_op
                      WHERE partition = 'video' AND dev = 'devA'
                      GROUP BY state ORDER BY state",
                )
                .expect("查状态");
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .expect("遍历")
                .flatten()
                .collect()
        };
        assert_eq!(
            states,
            vec![
                ("applied".to_string(), 1),
                ("sent".to_string(), 1)
            ],
            "op 业务数据不能丢"
        );

        // seq 高水位不回退。
        let hw: i64 = conn
            .query_row(
                "SELECT seq_hw FROM sync_seq WHERE partition = 'video' AND dev = 'devA'",
                [],
                |row| row.get(0),
            )
            .expect("读 seq 高水位");
        assert_eq!(hw, 7, "换频道不许回退 seq");

        // anomaly + 新频道记录。
        let (kind, detail): (String, String) = conn
            .query_row(
                "SELECT kind, detail FROM sync_anomaly
                  WHERE partition = 'video' ORDER BY id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("读 anomaly");
        assert_eq!(kind, "channel-changed");
        assert!(detail.contains("old_channel_id=100"), "{detail}");
        assert!(detail.contains("new_channel_id=200"), "{detail}");

        let (stored_id, title): (i64, String) = conn
            .query_row(
                "SELECT channel_id, title FROM sync_channel WHERE partition = 'video'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("读 sync_channel");
        assert_eq!(stored_id, 200);
        assert_eq!(title, "频道B");
    }

    #[test]
    fn pending_op_blocks_channel_switch_and_leaves_everything_untouched() {
        let (_dir, conn) = test_db();
        prepare_channel(&conn, "video", 100, "频道A", 1).expect("首次绑定");
        seed_read_state(&conn, true);
        let before = read_counts(&conn, "video");

        assert_eq!(
            prepare_channel(&conn, "video", 200, "频道B", 2).expect("切频道"),
            ChannelSwitch::NeedsFlush { pending: 1 }
        );
        assert_eq!(read_counts(&conn, "video"), before, "NeedsFlush 不许清读状态");
        let (stored_id, pending, sealed): (i64, Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT c.channel_id, o.segment_id, o.sealed_at
                   FROM sync_channel c, sync_op o
                  WHERE c.partition = 'video'
                    AND o.partition = 'video'
                    AND o.dev = 'devA' AND o.seq = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("读旧频道/pending");
        assert_eq!(stored_id, 100, "NeedsFlush 不许更新 sync_channel");
        assert_eq!(
            (pending, sealed),
            (Some(1), Some(1)),
            "pending op 应保持原样，等调用方 flush"
        );
        let anomalies: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_anomaly WHERE kind = 'channel-changed'",
                [],
                |row| row.get(0),
            )
            .expect("数 anomaly");
        assert_eq!(anomalies, 0, "NeedsFlush 不许写 channel-changed");
    }

    #[test]
    fn force_switch_drops_pending_and_restarts_seq_at_one() {
        let (_dir, conn) = test_db();
        prepare_channel(&conn, "video", 100, "旧频道", 1).expect("绑定旧频道");
        seed_read_state(&conn, true);
        let video_id = crate::store::insert_video_item(&conn, "v3 视频", 10, None)
            .expect("插 v3 行");

        assert!(
            force_channel_switch(&conn, "video", 200, "新频道", 2, false).is_err(),
            "没有 confirm 必须拒绝"
        );
        assert_eq!(count(&conn, "sync_op", "video"), 3, "未确认时不许删 op");
        assert_eq!(
            prepare_channel(&conn, "video", 200, "新频道", 2).expect("普通切换"),
            ChannelSwitch::NeedsFlush { pending: 1 }
        );

        let result =
            force_channel_switch(&conn, "video", 200, "新频道", 3, true).expect("强制切换");
        assert_eq!(result.old_channel_id, Some(100));
        assert_eq!(result.new_channel_id, 200);
        assert_eq!(result.deleted_ops, 3, "pending/sent/applied 全删");

        assert_eq!(read_counts(&conn, "video"), [0, 0, 0, 0, 0, 0]);
        assert_eq!(count(&conn, "sync_op", "video"), 0);
        assert_eq!(count(&conn, "sync_seq", "video"), 0, "seq 高水位重置");
        let channel_id: i64 = conn
            .query_row(
                "SELECT channel_id FROM sync_channel WHERE partition = 'video'",
                [],
                |row| row.get(0),
            )
            .expect("读频道");
        assert_eq!(channel_id, 200);
        let (kind, detail): (String, String) = conn
            .query_row(
                "SELECT kind, detail FROM sync_anomaly
                  WHERE partition = 'video' ORDER BY id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("读 anomaly");
        assert_eq!(kind, "channel-force-reset");
        assert!(detail.contains("deleted_ops=3"), "{detail}");

        // 新频道第一条 op 必须从 seq=1 开始。
        let op = NewOp {
            partition: "video".to_string(),
            dev: "devA".to_string(),
            seq: 0,
            idx: 0,
            op: "title".to_string(),
            entity: "video".to_string(),
            key: "doc#new".to_string(),
            field: Some("title".to_string()),
            value: "\"新\"".to_string(),
            authored_at: 1,
            created_at: 1,
        };
        let (seq, inserted) = append_op_with_new_seq(&conn, &op).expect("新 op");
        assert!(inserted);
        assert_eq!(seq, 1, "force 后新频道 seq 必须从 1 开始");

        // v3 表不动。
        assert!(
            crate::store::get_video(&conn, video_id)
                .expect("读 v3")
                .is_some(),
            "force 不许动 v3 表"
        );
    }

    #[test]
    fn same_channel_is_a_noop() {
        let (_dir, conn) = test_db();
        prepare_channel(&conn, "video", 100, "频道A", 1).expect("首次绑定");
        seed_read_state(&conn, true);
        let before = read_counts(&conn, "video");

        assert_eq!(
            prepare_channel(&conn, "video", 100, "频道A 改名", 2).expect("同频道"),
            ChannelSwitch::Unchanged
        );
        assert_eq!(read_counts(&conn, "video"), before, "同频道不许清状态");
        let anomalies: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_anomaly WHERE kind = 'channel-changed'",
                [],
                |row| row.get(0),
            )
            .expect("数 anomaly");
        assert_eq!(anomalies, 0);
    }

    #[test]
    fn first_binding_does_not_clear_existing_read_state() {
        let (_dir, conn) = test_db();
        // 老库升级：没有 sync_channel 行，但已经有当前频道的读状态。
        seed_read_state(&conn, true);
        let before = read_counts(&conn, "video");

        assert_eq!(
            prepare_channel(&conn, "video", 300, "频道C", 3).expect("首次绑定"),
            ChannelSwitch::Unchanged
        );
        assert_eq!(
            read_counts(&conn, "video"),
            before,
            "第一次记录频道时不能清老进度"
        );
        let channel_id: i64 = conn
            .query_row(
                "SELECT channel_id FROM sync_channel WHERE partition = 'video'",
                [],
                |row| row.get(0),
            )
            .expect("读频道");
        assert_eq!(channel_id, 300);
        let anomalies: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_anomaly WHERE kind = 'channel-changed'",
                [],
                |row| row.get(0),
            )
            .expect("数 anomaly");
        assert_eq!(anomalies, 0);
    }
}

#[cfg(test)]
mod draft_tests {
    use super::*;
    use std::cell::Cell;

    fn test_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().expect("建临时目录");
        let conn = crate::store::open_db(&dir.path().join("wenman.db")).expect("打开库");
        (dir, conn)
    }

    fn new_op(seq: i64, idx: i64) -> NewOp {
        NewOp {
            partition: "video".to_string(),
            dev: "devA".to_string(),
            seq,
            idx,
            op: "title".to_string(),
            entity: "video".to_string(),
            key: format!("doc#{seq}"),
            field: Some("title".to_string()),
            value: format!("\"v{seq}\""),
            authored_at: 1_000,
            created_at: 1_000,
        }
    }

    fn encode(ops: &[SyncOpRow]) -> (Vec<u8>, String) {
        let text: String = ops
            .iter()
            .map(|op| format!("{}:{}:{};", op.seq, op.idx, op.key))
            .collect();
        let sha = format!("sha-{}", text.len());
        (text.into_bytes(), sha)
    }

    #[test]
    fn next_seq_starts_at_one_and_advances() {
        let (_dir, conn) = test_db();
        assert_eq!(next_seq(&conn, "video", "devA").expect("空表"), 1);
        append_op(&conn, &new_op(1, 0)).expect("写 op");
        append_op(&conn, &new_op(1, 1)).expect("写 op");
        assert_eq!(next_seq(&conn, "video", "devA").expect("两次"), 2);
        // 别的设备互不影响
        assert_eq!(next_seq(&conn, "video", "devB").expect("别的设备"), 1);
    }

    #[test]
    fn seal_creates_draft_and_marks_ops() {
        let (_dir, conn) = test_db();
        append_op(&conn, &new_op(1, 0)).expect("op1");
        append_op(&conn, &new_op(1, 1)).expect("op2");
        append_op(&conn, &new_op(2, 0)).expect("op3");

        let draft = seal_ops(&conn, "video", "devA", 10, 5_000, |ops| encode(ops))
            .expect("seal")
            .expect("应有草稿");
        assert_eq!(draft.first_seq, 1);
        assert_eq!(draft.last_seq, 2);
        assert_eq!(draft.count, 3);
        assert_eq!(draft.segment_id, 1);
        assert!(draft.sha.starts_with("sha-"));

        let marked: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_op WHERE segment_id = ?1 AND sealed_at = 5000",
                params![draft.segment_id],
                |row| row.get(0),
            )
            .expect("数已封 op");
        assert_eq!(marked, 3);
    }

    #[test]
    fn reseal_returns_identical_bytes_without_reencoding() {
        let (_dir, conn) = test_db();
        append_op(&conn, &new_op(1, 0)).expect("op");

        let calls = Cell::new(0);
        let first = seal_ops(&conn, "video", "devA", 10, 1, |ops| {
            calls.set(calls.get() + 1);
            encode(ops)
        })
        .expect("seal1")
        .expect("draft1");
        let second = seal_ops(&conn, "video", "devA", 10, 2, |ops| {
            calls.set(calls.get() + 1);
            encode(ops)
        })
        .expect("seal2")
        .expect("draft2");

        assert_eq!(calls.get(), 1, "第二次必须直接复用草稿，不能再编码");
        assert_eq!(first.bytes, second.bytes, "重发字节必须一致");
        assert_eq!(first.sha, second.sha);
    }

    #[test]
    fn pending_draft_survives_reopen() {
        let (dir, conn) = test_db();
        append_op(&conn, &new_op(1, 0)).expect("op");
        let sealed = seal_ops(&conn, "video", "devA", 10, 1, |ops| encode(ops))
            .expect("seal")
            .expect("draft");
        drop(conn);

        // 模拟进程被杀后重启：只剩磁盘上的草稿
        let conn = crate::store::open_db(&dir.path().join("wenman.db")).expect("重开库");
        let recovered = pending_draft(&conn, "video", "devA")
            .expect("读草稿")
            .expect("崩溃后必须能恢复草稿");
        assert_eq!(recovered, sealed, "恢复出来的草稿必须逐字节一致");
    }

    #[test]
    fn new_ops_never_mix_into_a_sealed_draft() {
        let (_dir, conn) = test_db();
        for seq in 1..=3 {
            append_op(&conn, &new_op(seq, 0)).expect("旧 op");
        }
        let first = seal_ops(&conn, "video", "devA", 10, 1, |ops| encode(ops))
            .expect("seal")
            .expect("draft");
        assert_eq!(first.count, 3);

        for seq in 4..=5 {
            append_op(&conn, &new_op(seq, 0)).expect("新 op");
        }
        // 还没发出去：草稿必须还是那 3 条
        let still = pending_draft(&conn, "video", "devA")
            .expect("读草稿")
            .expect("draft");
        assert_eq!(still.count, 3);
        assert_eq!(still.bytes, first.bytes);

        mark_segment_sent(&conn, "video", "devA", first.segment_id, 9001, 2).expect("标 sent");
        let next = seal_ops(&conn, "video", "devA", 10, 3, |ops| encode(ops))
            .expect("seal2")
            .expect("新草稿");
        assert_eq!(next.count, 2, "第二段只装新 op");
        assert_eq!(next.first_seq, 4, "不能把已发的 op 再封一次");
        assert_eq!(next.last_seq, 5);
    }

    #[test]
    fn mark_segment_sent_updates_state_and_is_idempotent() {
        let (_dir, conn) = test_db();
        append_op(&conn, &new_op(1, 0)).expect("op");
        let draft = seal_ops(&conn, "video", "devA", 10, 1, |ops| encode(ops))
            .expect("seal")
            .expect("draft");

        assert_eq!(
            mark_segment_sent(&conn, "video", "devA", draft.segment_id, 777, 2).expect("sent"),
            1
        );
        let (state, msg_id): (String, Option<i64>) = conn
            .query_row(
                "SELECT state, msg_id FROM sync_op WHERE seq = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("读 op");
        assert_eq!(state, "sent");
        assert_eq!(msg_id, Some(777));
        assert!(pending_draft(&conn, "video", "devA").expect("读草稿").is_none());

        // 重复调用不再改任何东西
        assert_eq!(
            mark_segment_sent(&conn, "video", "devA", draft.segment_id, 777, 3).expect("again"),
            0
        );
    }

    #[test]
    fn drop_draft_resets_ops_for_reseal() {
        let (_dir, conn) = test_db();
        append_op(&conn, &new_op(1, 0)).expect("op");
        let draft = seal_ops(&conn, "video", "devA", 10, 1, |ops| encode(ops))
            .expect("seal")
            .expect("draft");
        assert_eq!(drop_draft(&conn, "video", "devA", draft.segment_id).expect("drop"), 1);
        assert!(pending_draft(&conn, "video", "devA").expect("读草稿").is_none());

        let reset: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_op WHERE segment_id IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .expect("数未封 op");
        assert_eq!(reset, 0, "退回未 seal，才能重新封段");

        let again = seal_ops(&conn, "video", "devA", 10, 9, |ops| encode(ops))
            .expect("reseal")
            .expect("draft");
        assert_eq!(again.bytes, draft.bytes, "同样内容重新封段字节仍应一致（编码确定）");
    }

    #[test]
    fn seal_with_no_pending_ops_is_none() {
        let (_dir, conn) = test_db();
        assert!(seal_ops(&conn, "video", "devA", 10, 1, |ops| encode(ops))
            .expect("seal")
            .is_none());
    }

    #[test]
    fn seal_respects_limit() {
        let (_dir, conn) = test_db();
        for seq in 1..=5 {
            append_op(&conn, &new_op(seq, 0)).expect("op");
        }
        let draft = seal_ops(&conn, "video", "devA", 2, 1, |ops| encode(ops))
            .expect("seal")
            .expect("draft");
        assert_eq!(draft.count, 2);
        assert_eq!(draft.last_seq, 2);
        // 剩下的还能再封一段
        mark_segment_sent(&conn, "video", "devA", draft.segment_id, 1, 2).expect("sent");
        let rest = seal_ops(&conn, "video", "devA", 10, 3, |ops| encode(ops))
            .expect("seal2")
            .expect("draft2");
        assert_eq!(rest.count, 3);
        assert_eq!(rest.first_seq, 3);
    }
}

#[cfg(test)]
mod seq_tests {
    use super::*;

    fn test_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().expect("建临时目录");
        let conn = crate::store::open_db(&dir.path().join("wenman.db")).expect("打开库");
        (dir, conn)
    }

    fn op() -> NewOp {
        NewOp {
            partition: "video".to_string(),
            dev: "devA".to_string(),
            seq: 0, // 会被 append_op_with_new_seq 覆盖
            idx: 0,
            op: "title".to_string(),
            entity: "video".to_string(),
            key: "doc#1".to_string(),
            field: Some("title".to_string()),
            value: "\"x\"".to_string(),
            authored_at: 1,
            created_at: 1,
        }
    }

    #[test]
    fn allocate_seq_is_monotonic_from_one() {
        let (_dir, conn) = test_db();
        assert_eq!(allocate_seq(&conn, "video", "devA").expect("1"), 1);
        assert_eq!(allocate_seq(&conn, "video", "devA").expect("2"), 2);
        assert_eq!(allocate_seq(&conn, "video", "devA").expect("3"), 3);
        // 别的设备独立编号
        assert_eq!(allocate_seq(&conn, "video", "devB").expect("b1"), 1);
        // next_seq 是"下一个"，不是已分配
        assert_eq!(next_seq(&conn, "video", "devA").expect("next"), 4);
    }

    #[test]
    fn append_with_new_seq_inserts_row_in_same_transaction() {
        let (_dir, conn) = test_db();
        let (seq1, inserted1) = append_op_with_new_seq(&conn, &op()).expect("append1");
        let (seq2, inserted2) = append_op_with_new_seq(&conn, &op()).expect("append2");
        assert_eq!((seq1, seq2), (1, 2));
        assert!(inserted1 && inserted2);
        let rows: Vec<(i64, String)> = {
            let mut statement = conn
                .prepare("SELECT seq, state FROM sync_op ORDER BY seq")
                .expect("查 op");
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .expect("遍历")
                .flatten()
                .collect()
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], (1, "pending".to_string()));
        assert_eq!(rows[1], (2, "pending".to_string()));
    }

    #[test]
    fn purged_ops_do_not_reuse_sequence_numbers() {
        let (_dir, conn) = test_db();
        for _ in 0..3 {
            append_op_with_new_seq(&conn, &op()).expect("append");
        }
        // 模拟 purge：把已发的 op 全删掉（MAX(seq) 会回落到 0）
        conn.execute("UPDATE sync_op SET state = 'sent'", [])
            .expect("标 sent");
        purge_sent_ops(&conn, i64::MAX).expect("purge");
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_op", [], |row| row.get(0))
            .expect("数 op");
        assert_eq!(left, 0, "purge 后表应为空");

        // 关键：新号必须继续 4，不能回到 1
        let (seq, _) = append_op_with_new_seq(&conn, &op()).expect("append after purge");
        assert_eq!(seq, 4, "高水位保证 purge 后不重用");
    }

    #[test]
    fn two_connections_never_get_the_same_seq() {
        let (dir, conn1) = test_db();
        let conn2 = crate::store::open_db(&dir.path().join("wenman.db")).expect("第二个连接");
        let mut seqs = Vec::new();
        for index in 0..50 {
            let conn = if index % 2 == 0 { &conn1 } else { &conn2 };
            let (seq, inserted) = append_op_with_new_seq(conn, &op()).expect("append");
            assert!(inserted);
            seqs.push(seq);
        }
        seqs.sort_unstable();
        assert_eq!(seqs, (1..=50).collect::<Vec<i64>>(), "50 个号必须唯一且连续");
    }

    #[test]
    fn append_rolls_back_if_insert_fails() {
        let (_dir, conn) = test_db();
        // 先占掉 (partition, dev, seq=1, idx=0)
        append_op_with_new_seq(&conn, &op()).expect("first");
        // 人为把高水位退回 0，模拟"号被回滚/外部改写"的坏状态：
        // 下一次分配会拿到 1，INSERT OR IGNORE 命中主键 → changed=false，不报错。
        conn.execute(
            "UPDATE sync_seq SET seq_hw = 0 WHERE partition = 'video' AND dev = 'devA'",
            [],
        )
        .expect("改高水位");
        let (seq, inserted) = append_op_with_new_seq(&conn, &op()).expect("second");
        assert_eq!(seq, 1);
        assert!(!inserted, "主键冲突时应返回 false（调用方可重试）");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_op", [], |row| row.get(0))
            .expect("数");
        assert_eq!(count, 1);
    }
}
