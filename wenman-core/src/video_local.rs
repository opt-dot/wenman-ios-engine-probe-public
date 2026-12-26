//! 阶段 17A：视频域 v4 原生本机层（schema v43）。
//!
//! ## 为什么要有这一层
//!
//! v4（`sync_video` / `sync_video_part` / `sync_video_play` / `sync_video_views`）
//! 只有**跨设备**字段；下面这些是纯本机数据，以前挂在 v3 的 `video_items` 上，
//! 导致 v4 读路径必须 JOIN v3：
//!
//! | 本机字段 | 以前（v3） | 现在（v43） |
//! |---|---|---|
//! | 本地 id（UI 命令参数） | `video_items.id` | `sync_video_local.id`（原值迁移） |
//! | 源文件路径 | `video_items.source_path` | `sync_video_local.source_path` |
//! | 封面缓存文件 | `video_items.cover_path` | `sync_video_local.cover_path` |
//! | 置顶 / 隐藏 | `video_items.pinned/hidden` | 同名列 |
//! | 本机观看次数 | `video_items.views_local` | 同名列 |
//! | 缺源/BROKEN 标记 | `video_source_state` | `sync_video_local_state` |
//! | 删除墓碑 | `video_tombstones` | `sync_video_local_tombstone` |
//! | 备份副本（copy_no>0） | `video_parts.copy_no` | `sync_video_part_backup` |
//!
//! ## 键
//!
//! 业务键一律是字符串：`doc#<十进制 document id>`（19 位也没问题，SQLite TEXT 不
//! 经过 float64）。**禁止**再用 `sync_video.doc_id` 拼 key —— 951 就踩过：
//! `doc#6197189439312108079` 被 i64→f64 舍成 `…109000`。
//!
//! 未上传的本地视频用 `local#<8 字节随机 hex>`；上传拿到 document id 时
//! `bind_doc_key` 把键改成 `doc#…` 并搬走分片/进度/观看数。
//!
//! ## 边界
//!
//! - 只读写 v4 表；v3 表只出现在 `migrate_v43`（迁移）里；
//! - `sync_video_local.title/duration_ms/width/height/size_bytes/content_sha` 是
//!   **本机兜底列**（未上传草稿、迁移旧值），有 `sync_video` 时以 `sync_video` 为准。

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

use crate::store::{now_ms, VideoItemRow, VideoPartRow, VideoSourceStateRow, VideoSyncRow};

/// v43 本机层版本（写在 `settings.video.v4.local.schema`，方便报告/诊断）。
pub const LOCAL_SCHEMA_VERSION: i64 = 1;
pub const LOCAL_SCHEMA_SETTING: &str = "video.v4.local.schema";
pub const LOCAL_MIGRATED_SETTING: &str = "video.v4.local.migrated_at";
// 历史遗留键 `video.v3.frozen` 已废弃：真正的冻结开关是 `sync.freeze_v3_system`。
// 这里不再保留常量，避免又出现「有键没读者」的假开关。

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS sync_video_local (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    key            TEXT    NOT NULL UNIQUE,
    title          TEXT,
    source_path    TEXT,
    cover_path     TEXT,
    size_bytes     INTEGER NOT NULL DEFAULT 0,
    duration_ms    INTEGER,
    width          INTEGER,
    height         INTEGER,
    pinned         INTEGER NOT NULL DEFAULT 0,
    hidden         INTEGER NOT NULL DEFAULT 0,
    views_local    INTEGER NOT NULL DEFAULT 0,
    status         TEXT    NOT NULL DEFAULT 'ok',
    source_url     TEXT,
    intro          TEXT,
    codec          TEXT,
    origin         TEXT,
    content_sha    TEXT,
    last_played_at INTEGER NOT NULL DEFAULT 0,
    created_at     INTEGER NOT NULL DEFAULT 0,
    updated_at     INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_sync_video_local_source
    ON sync_video_local(source_path);
CREATE INDEX IF NOT EXISTS idx_sync_video_local_status
    ON sync_video_local(status);

-- 本机源状态：BROKEN_NO_SOURCE / NO_BACKUP …（key 是 v4 字符串键）
CREATE TABLE IF NOT EXISTS sync_video_local_state (
    key      TEXT PRIMARY KEY,
    code     TEXT NOT NULL,
    detail   TEXT NOT NULL DEFAULT '',
    noted_at INTEGER NOT NULL
);

-- 备份副本（copy_no>0）：15A 的"主失败→回退备份"能力，v4 主分片表没有 copy 维
CREATE TABLE IF NOT EXISTS sync_video_part_backup (
    key        TEXT    NOT NULL,
    part_no    INTEGER NOT NULL,
    copy_no    INTEGER NOT NULL,
    channel_id INTEGER,
    message_id INTEGER NOT NULL,
    byte_start INTEGER NOT NULL,
    byte_len   INTEGER NOT NULL,
    PRIMARY KEY (key, copy_no, part_no)
);

-- 删除墓碑（按 source_path / msg:channel:id），扫描时跳过
CREATE TABLE IF NOT EXISTS sync_video_local_tombstone (
    source_path TEXT PRIMARY KEY,
    deleted_at  INTEGER NOT NULL
);

-- 16A 孤儿（video_items 1002–1023）隔离区：不进墙、不进 local，只留证据
CREATE TABLE IF NOT EXISTS sync_video_orphan_archive (
    id           INTEGER PRIMARY KEY,
    doc_id       INTEGER,
    title        TEXT,
    size_bytes   INTEGER NOT NULL DEFAULT 0,
    duration_ms  INTEGER NOT NULL DEFAULT 0,
    source_path  TEXT,
    cover_path   TEXT,
    status       TEXT,
    origin       TEXT,
    created_at   INTEGER NOT NULL DEFAULT 0,
    updated_at   INTEGER NOT NULL DEFAULT 0,
    archived_at  INTEGER NOT NULL
);
"#;

/// schema v43：建表 + 从 v3 迁移（唯一允许读 v3 表的地方）。
///
/// 幂等：全部 `IF NOT EXISTS` / `INSERT OR IGNORE`；迁移中途被杀，下次启动重跑
/// 不会插重。数据只搬一次（`settings.video.v4.local.schema` 存在就跳过回填）。
pub fn migrate_v43(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA)?;
    let already: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            [LOCAL_SCHEMA_SETTING],
            |row| row.get(0),
        )
        .optional()?;
    if already.as_deref() == Some("1") {
        return Ok(());
    }

    let now = now_ms();

    // ① 168 条墙上的视频：id 沿用 v3 anchor id（UI/命令参数不变），key 用 v4 文本键。
    conn.execute(
        r#"INSERT OR IGNORE INTO sync_video_local
             (id, key, title, source_path, cover_path, size_bytes, duration_ms, width, height,
              pinned, hidden, views_local, status, source_url, intro, codec, origin,
              last_played_at, created_at, updated_at)
           SELECT v.id, s.key, v.title, v.source_path, v.cover_path, v.size_bytes,
                  v.duration_ms, v.width, v.height, v.pinned, v.hidden, v.views_local,
                  CASE WHEN v.status = 'deleted' THEN 'deleted'
                       WHEN v.status = 'local'   THEN 'local'
                       ELSE 'ok' END,
                  v.source_url, v.intro, v.codec, v.origin,
                  v.last_played_at, v.created_at, v.updated_at
             FROM sync_video s
             JOIN video_items v ON v.id = (
                  SELECT MIN(x.id) FROM video_items x WHERE x.doc_id = s.doc_id)
            WHERE s.deleted = 0 AND s.alias_of IS NULL"#,
        [],
    )?;

    // ② 20 条 16A 孤儿：不进 local；整行搬进隔离区，原 v3 行不动（不删任何东西）。
    conn.execute(
        r#"INSERT OR IGNORE INTO sync_video_orphan_archive
             (id, doc_id, title, size_bytes, duration_ms, source_path, cover_path,
              status, origin, created_at, updated_at, archived_at)
           SELECT v.id, v.doc_id, v.title, v.size_bytes, v.duration_ms,
                  v.source_path, v.cover_path, v.status, v.origin,
                  v.created_at, v.updated_at, ?1
             FROM video_items v
            WHERE NOT EXISTS (SELECT 1 FROM sync_video_local l WHERE l.id = v.id)
              AND NOT EXISTS (SELECT 1 FROM sync_video s WHERE s.doc_id = v.doc_id)"#,
        params![now],
    )?;

    // ③ 951 精度修复：业务键只用文本 key（`doc#<19 位>`），不再从 i64 doc_id 反推。
    //    `doc_id` 保持归档 v3 行里的旧值（见 v44：它是给 15E 回滚看的兼容镜像，
    //    不能改成精确值，否则 15E 的 `doc_id` JOIN 会少掉这一行）。
    conn.execute(
        "INSERT OR REPLACE INTO sync_video_local_state(key, code, detail, noted_at)
         SELECT key, 'PRECISION_KEY_ONLY',
                'doc_id 19 位丢失精度，业务键只用文本 key：' || key, ?1
           FROM sync_video
          WHERE key = 'doc#6197189439312108079'",
        params![now],
    )?;

    // ④ 进度：v3 `video_progress` → `sync_video_play`（只补本机没有的，v4 已有优先）。
    let dev: Option<String> = conn
        .query_row("SELECT value FROM settings WHERE key = 'device.id'", [], |row| row.get(0))
        .optional()?;
    if let Some(dev) = dev.filter(|value| !value.trim().is_empty()) {
        conn.execute(
            r#"INSERT INTO sync_video_play (key, dev, pos_ms, "order")
               SELECT l.key, ?1, p.position_ms,
                      COALESCE((SELECT MAX("order") FROM sync_video_play x WHERE x.key = l.key), 0) + 1
                 FROM video_progress p
                 JOIN sync_video_local l ON l.id = p.video_id
                WHERE p.position_ms > 0
                  AND NOT EXISTS (SELECT 1 FROM sync_video_play y
                                   WHERE y.key = l.key AND y.dev = ?1)"#,
            params![dev],
        )?;

        // ⑤ 观看数不丢：v3 看到的总数高于 v4 计算值时，把差额记成"本机增量"。
        conn.execute(
            r#"INSERT INTO sync_video_views (key, dev, n)
               SELECT l.key, ?1,
                      MAX(0, v.views_total
                          - (COALESCE(s.views_base, 0)
                             + COALESCE((SELECT SUM(w.n) FROM sync_video_views w
                                          WHERE w.key = l.key), 0)))
                 FROM video_items v
                 JOIN sync_video_local l ON l.id = v.id
                 LEFT JOIN sync_video s ON s.key = l.key
                WHERE v.views_total > 0
                  AND v.views_total > (COALESCE(s.views_base, 0)
                       + COALESCE((SELECT SUM(w.n) FROM sync_video_views w
                                    WHERE w.key = l.key), 0))
               ON CONFLICT(key, dev) DO UPDATE SET n = n + excluded.n"#,
            params![dev],
        )?;
    }

    // ⑥ 15A 备份副本：copy_no>0 搬进本机备份表（主副本已在 sync_video_part）。
    conn.execute(
        r#"INSERT OR IGNORE INTO sync_video_part_backup
             (key, part_no, copy_no, channel_id, message_id, byte_start, byte_len)
           SELECT l.key, p.part_no, p.copy_no, p.channel_id, p.message_id,
                  p.byte_start, p.byte_len
             FROM video_parts p
             JOIN sync_video_local l ON l.id = p.video_id
            WHERE p.copy_no > 0"#,
        [],
    )?;

    // ⑦ 4 条 BROKEN：本机源状态换键。
    conn.execute(
        r#"INSERT OR REPLACE INTO sync_video_local_state (key, code, detail, noted_at)
           SELECT l.key, s.code, s.detail, s.noted_at
             FROM video_source_state s
             JOIN sync_video_local l ON l.id = s.video_id"#,
        [],
    )?;

    // ⑧ 墓碑搬家（source_path / msg: 两类都在）。
    conn.execute(
        r#"INSERT OR IGNORE INTO sync_video_local_tombstone (source_path, deleted_at)
           SELECT source_path, deleted_at FROM video_tombstones"#,
        [],
    )?;

    // ⑨ 内容 sha：v3 算过的补进 v4（只补空，跨设备去重立刻可用）。
    conn.execute(
        r#"UPDATE sync_video
              SET sha = (SELECT v.content_sha FROM video_items v
                          WHERE v.id = (SELECT l.id FROM sync_video_local l
                                         WHERE l.key = sync_video.key)
                            AND v.content_sha IS NOT NULL AND v.content_sha != '')
            WHERE (sha IS NULL OR sha = '')
              AND EXISTS (SELECT 1 FROM video_items v
                            JOIN sync_video_local l ON l.id = v.id
                           WHERE l.key = sync_video.key
                             AND v.content_sha IS NOT NULL AND v.content_sha != '')"#,
        [],
    )?;

    // ⑩ 标记：迁移只跑一次；v3 从本轮起只读。
    //
    // 注意：这里**不再写** `video.v3.frozen`。它是历史遗留键（只写不读），
    // 真正的冻结开关是 `sync.freeze_v3_system`（见 sync_shadow::v3_system_frozen）。
    // 写一个没人读的「已冻结」只会让后来的人误判状态。
    for (key, value) in [
        (LOCAL_SCHEMA_SETTING, LOCAL_SCHEMA_VERSION.to_string()),
        (LOCAL_MIGRATED_SETTING, now.to_string()),
        ("sync.read", "v4".to_string()),
        // P01-2 / VSYNC-22：新库默认 v4 读时同时冻结 v3 系统写，切读门禁自洽。
        ("sync.freeze_v3_system", "1".to_string()),
    ] {
        conn.execute(
            "INSERT INTO settings (key, value, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![key, value, now],
        )?;
    }
    Ok(())
}

/// schema v44：把 `sync_video.doc_id` 对齐到归档 v3 行的值（15E 回滚兼容）。
///
/// 为什么需要：`doc_id` 在 17A 读路径里**没有任何作用**（键是 `sync_video_local.key`
/// 文本），但 15E 的 `list_v4` 用 `s.doc_id = video_items.doc_id` JOIN。951 的
/// `sync_video.doc_id` 曾经被 f64 舍成 `…109000`，和 v3 行一致；如果 v43 把它改成
/// 精确值 `…108079`，15E 回滚后这一条会从墙上消失（实测 167/168）。
///
/// 因此 v44 只做一件事：有 v3 anchor 的 key，把 `doc_id` 写成 anchor 的旧值；
/// 没有 anchor 的 key（15E 本来也不显示）不动。17A 自己永远不读这一列。
pub fn migrate_v44(conn: &Connection) -> Result<()> {
    conn.execute(
        r#"UPDATE sync_video
              SET doc_id = (
                   SELECT v.doc_id FROM video_items v
                     JOIN sync_video_local l ON l.id = v.id
                    WHERE l.key = sync_video.key
                      AND v.doc_id IS NOT NULL AND v.doc_id > 0
                    ORDER BY v.id LIMIT 1)
            WHERE key LIKE 'doc#%'
              AND EXISTS (
                   SELECT 1 FROM video_items v
                     JOIN sync_video_local l ON l.id = v.id
                    WHERE l.key = sync_video.key
                      AND v.doc_id IS NOT NULL AND v.doc_id > 0)"#,
        [],
    )?;
    Ok(())
}

/// schema v45：把「迁移之后被扫描/清单回放重新灌进来的旧频道消息」重新隔离。
///
/// 背景（真机实测）：设备联网后，启动时的元数据/频道扫描会把「文漫·视频」里
/// 早期阶段留下的测试视频（13A/13B/14C/14D/14E/12B2C/视频 16xx/178x）重新登记成
/// 本机行，墙从 168 变成 188 —— 16A 孤儿的隔离就这样被“活扫描”绕过了。
///
/// 规则（一次性）：凡 `created_at > video.v4.local.migrated_at` 的本机行，都是
/// 迁移之后才出现的（本轮上传 paused，不存在合法新上传）；对它们：
/// 1. 本机行软删（`status='deleted'`），`sync_video.deleted=1`；
/// 2. 给分片消息写 `msg:<channel>:<id>` 墓碑，给 key 写 `doc:<id>` 墓碑，
///    下次扫描/清单回放直接跳过；
/// 3. **不删任何 Telegram 消息、不删用户本地文件**。
pub fn migrate_v45(conn: &Connection) -> Result<()> {
    let migrated_at: Option<i64> = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            [LOCAL_MIGRATED_SETTING],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .and_then(|value| value.trim().parse::<i64>().ok());
    let Some(migrated_at) = migrated_at.filter(|value| *value > 0) else {
        return Ok(());
    };
    let now = now_ms();
    conn.execute(
        "INSERT OR IGNORE INTO sync_video_local_tombstone(source_path, deleted_at)
         SELECT 'msg:' || p.channel_id || ':' || p.message_id, ?2
           FROM sync_video_part p
           JOIN sync_video_local l ON l.key = p.key
          WHERE l.created_at > ?1",
        params![migrated_at, now],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO sync_video_local_tombstone(source_path, deleted_at)
         SELECT 'doc:' || substr(key, 5), ?2
           FROM sync_video_local
          WHERE key LIKE 'doc#%' AND created_at > ?1",
        params![migrated_at, now],
    )?;
    conn.execute(
        "UPDATE sync_video_local SET status = 'deleted', updated_at = ?2
          WHERE created_at > ?1 AND status != 'deleted'",
        params![migrated_at, now],
    )?;
    conn.execute(
        "UPDATE sync_video SET deleted = 1
          WHERE key IN (SELECT key FROM sync_video_local
                         WHERE status = 'deleted' AND created_at > ?1)",
        params![migrated_at],
    )?;
    Ok(())
}

/// schema v46：**分片可版本化**。
///
/// 背景（真机实测，2026-12-12）：同一部视频被两台设备各转存了一次，两边都发了
/// `part` op 且都声明 `i=0`（手机 → `msg 1869`，桌面 → `msg 1889`）。旧的投影是
/// `ON CONFLICT DO NOTHING`，先写死的永远赢；后来 `msg 1869` 在频道里没了，
/// 这部片就永久「源缺失」，哪怕另一份拷贝好好的。
///
/// 这一版做三件事：
/// 1. `sync_video_part."order"`：分片的版本号（和 title/meta 一样按段序号 LWW）；
/// 2. `sync_video_part_backup."order"`：备份副本也带版本，便于扶正；
/// 3. 收拾历史遗留的**影子分片**——`part_no > 0`、起点正好在文件末尾、长度又等于
///    整个文件。它是「同一部片两台设备各转存一次、冲突后被追加上去」的产物
///    （真机桌面库实测 9 条，`V (5)` 的 `p1 = msg 1869 @101795692` 就是）。
///
/// 第 3 条**不是直接删**：形状能对上主分片（`part_no=0`、`st=0`、`len=size`）的，
/// 说明它就是同一个文件的另一份完整拷贝，只是 part_no 被记错了 —— 转成
/// `part_no=0` 的备份副本（`copy_no` 递增），白捡一份冗余；
/// 对不上的才删。
///
/// 条件故意收得很窄：正常的多分片一定 `byte_start < size_bytes`，所以就算某部片的
/// `size_bytes` 记错了，也不会误伤真分片。
pub fn migrate_v46(conn: &Connection) -> Result<()> {
    add_column_if_missing(conn, "sync_video_part", "\"order\"", "INTEGER NOT NULL DEFAULT 0")?;
    add_column_if_missing(conn, "sync_video_part_backup", "\"order\"", "INTEGER NOT NULL DEFAULT 0")?;
    // P01 / VSYNC-17：备份副本也要按 (order, dev, 消息身份) 做接收端 LWW，并把
    // 发送方请求的 copy_no 记下来（冲突重排时优先保留自己原来的槽位）。
    ensure_backup_lww_columns(conn)?;

    // ③-a 能对上的影子分片 → 转成主分片的一份备份副本。
    conn.execute(
        "INSERT INTO sync_video_part_backup
             (key, part_no, copy_no, channel_id, message_id, byte_start, byte_len, \"order\")
         SELECT p.key,
                0,
                (SELECT COALESCE(MAX(b.copy_no), 0) + 1
                   FROM sync_video_part_backup b WHERE b.key = p.key),
                p.channel_id,
                p.message_id,
                0,
                p.byte_len,
                0
           FROM sync_video_part p
           JOIN sync_video_local l ON l.key = p.key
          WHERE p.part_no > 0
            AND p.byte_start > 0
            AND l.size_bytes > 0
            AND p.byte_start >= l.size_bytes
            AND p.byte_len = l.size_bytes
            -- 真幽灵永远是**追加在最后**的那一片；中间片后面还有更大的 part_no，
            -- 那是一条合法切片的中间段（曾经因为缺这条把一部多片视频打出了洞）。
            AND p.part_no = (SELECT MAX(x.part_no) FROM sync_video_part x
                              WHERE x.key = p.key)
            AND EXISTS (SELECT 1 FROM sync_video_part m
                         WHERE m.key = p.key AND m.part_no = 0
                           AND m.byte_start = 0 AND m.byte_len = l.size_bytes)
            AND NOT EXISTS (SELECT 1 FROM sync_video_part_backup b2
                             WHERE b2.key = p.key AND b2.message_id = p.message_id)",
        [],
    )?;
    // ③-b 影子分片本身（不管有没有转成备份）从主表清掉：它永远读不到。
    //      同样只清"最后一片"，别把合法中间段也删了（会留洞）。
    conn.execute(
        "DELETE FROM sync_video_part
          WHERE part_no > 0
            AND byte_start > 0
            AND part_no = (SELECT MAX(x.part_no) FROM sync_video_part x
                            WHERE x.key = sync_video_part.key)
            AND EXISTS (SELECT 1 FROM sync_video_local l
                         WHERE l.key = sync_video_part.key
                           AND l.size_bytes > 0
                           AND sync_video_part.byte_start >= l.size_bytes
                           AND sync_video_part.byte_len = l.size_bytes)",
        [],
    )?;
    Ok(())
}

/// 备份表的 LWW/确定性合并元数据列（v46 之后新增）。
///
/// 老库（user_version 已是 46）不会再跑 `migrate_v46`，所以接收端第一次应用
/// `bpart` 时调用这里懒补；幂等、只加列，不改版本号。新库在 v46 里就补好。
fn ensure_backup_lww_columns(conn: &Connection) -> Result<()> {
    add_column_if_missing(conn, "sync_video_part_backup", "dev", "TEXT")?;
    add_column_if_missing(conn, "sync_video_part_backup", "want_copy", "INTEGER")?;
    Ok(())
}

fn add_column_if_missing(
    conn: &Connection,
    table: &str,
    column: &str,
    definition: &str,
) -> Result<()> {
    let exists: bool = conn
        .query_row(
            &format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name = ?1"),
            [column.trim_matches('"')],
            |row| Ok(row.get::<_, i64>(0)? > 0),
        )
        .unwrap_or(false);
    if !exists {
        conn.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {column} {definition};"
        ))?;
    }
    Ok(())
}

/// 迁移对账（报告/测试用）：local 行、隔离孤儿、备份副本、状态、墓碑。
#[derive(Debug, Clone, serde::Serialize)]
pub struct MigrationCounts {
    pub local_rows: i64,
    pub orphan_archived: i64,
    pub backup_parts: i64,
    pub states: i64,
    pub tombstones: i64,
    pub doc_keys: i64,
    pub local_keys: i64,
    pub parts: i64,
    pub play_rows: i64,
    pub views_rows: i64,
}

pub fn migration_counts(conn: &Connection) -> Result<MigrationCounts> {
    let one = |sql: &str| -> Result<i64> { Ok(conn.query_row(sql, [], |row| row.get(0))?) };
    Ok(MigrationCounts {
        local_rows: one("SELECT COUNT(*) FROM sync_video_local")?,
        orphan_archived: one("SELECT COUNT(*) FROM sync_video_orphan_archive")?,
        backup_parts: one("SELECT COUNT(*) FROM sync_video_part_backup")?,
        states: one("SELECT COUNT(*) FROM sync_video_local_state")?,
        tombstones: one("SELECT COUNT(*) FROM sync_video_local_tombstone")?,
        doc_keys: one("SELECT COUNT(*) FROM sync_video_local WHERE key LIKE 'doc#%'")?,
        local_keys: one("SELECT COUNT(*) FROM sync_video_local WHERE key LIKE 'local#%'")?,
        parts: one("SELECT COUNT(*) FROM sync_video_part")?,
        play_rows: one("SELECT COUNT(*) FROM sync_video_play")?,
        views_rows: one("SELECT COUNT(*) FROM sync_video_views")?,
    })
}

// ─────────────────────────────────────────────────────────────────────────
// 键
// ─────────────────────────────────────────────────────────────────────────

pub fn key_of(conn: &Connection, video_id: i64) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT key FROM sync_video_local WHERE id = ?1",
            [video_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?)
}

pub fn id_of_key(conn: &Connection, key: &str) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT id FROM sync_video_local WHERE key = ?1",
            [key],
            |row| row.get::<_, i64>(0),
        )
        .optional()?)
}

/// `doc#6197189439312108079` → `Some(6197189439312108079)`（Rust i64 不丢精度）。
pub fn doc_i64(key: &str) -> Option<i64> {
    key.strip_prefix("doc#").and_then(|digits| digits.parse::<i64>().ok())
}

pub fn is_doc_key(key: &str) -> bool {
    key.starts_with("doc#")
}

fn ensure_sync_row(conn: &Connection, key: &str) -> Result<()> {
    if !is_doc_key(key) {
        return Ok(());
    }
    let now = now_ms();
    conn.execute(
        "INSERT INTO sync_video (key, doc_id, title, deleted, updated_at)
         VALUES (?1, ?2, '', 0, ?3)
         ON CONFLICT(key) DO NOTHING",
        params![key, doc_i64(key), now],
    )?;
    Ok(())
}

/// 本地草稿拿到 document id：键 `local#…` → `doc#…`，分片/进度/观看数一起搬。
pub fn bind_doc_key(conn: &Connection, video_id: i64, doc_id: i64) -> Result<()> {
    let Some(old) = key_of(conn, video_id)? else {
        return Ok(());
    };
    let new = format!("doc#{doc_id}");
    if old == new {
        return Ok(());
    }
    if is_doc_key(&old) {
        // 已经有 v4 键，不回退、不覆盖（等同于旧 `AND doc_id IS NULL`）。
        return Ok(());
    }
    let now = now_ms();
    conn.execute("UPDATE sync_video_part SET key = ?2 WHERE key = ?1", params![old, new])?;
    conn.execute(
        "UPDATE sync_video_part_backup SET key = ?2 WHERE key = ?1",
        params![old, new],
    )?;
    conn.execute(
        "UPDATE sync_video_play SET key = ?2 WHERE key = ?1",
        params![old, new],
    )?;
    conn.execute(
        "UPDATE sync_video_views SET key = ?2 WHERE key = ?1",
        params![old, new],
    )?;
    conn.execute(
        "UPDATE sync_video_local_state SET key = ?2 WHERE key = ?1",
        params![old, new],
    )?;
    conn.execute(
        "UPDATE sync_video_local SET key = ?2, updated_at = ?3 WHERE id = ?1",
        params![video_id, new, now],
    )?;
    ensure_sync_row(conn, &new)?;
    conn.execute(
        "UPDATE sync_video
            SET title = CASE WHEN COALESCE(title, '') = ''
                             THEN COALESCE((SELECT title FROM sync_video_local WHERE id = ?1), title)
                             ELSE title END,
                duration_ms = COALESCE(NULLIF((SELECT duration_ms FROM sync_video_local WHERE id = ?1), 0),
                                       duration_ms),
                width = COALESCE((SELECT width FROM sync_video_local WHERE id = ?1), width),
                height = COALESCE((SELECT height FROM sync_video_local WHERE id = ?1), height),
                updated_at = ?2
          WHERE key = ?3",
        params![video_id, now, new],
    )?;
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────
// 读
// ─────────────────────────────────────────────────────────────────────────

const ITEM_SELECT: &str = r#"
SELECT l.id,
       COALESCE(NULLIF(s.title, ''), NULLIF(l.title, ''), '') AS title,
       l.intro,
       l.cover_path,
       CASE WHEN COALESCE(s.duration_ms, 0) > 0 THEN s.duration_ms ELSE COALESCE(l.duration_ms, 0) END,
       COALESCE(NULLIF(s.width, 0), l.width),
       COALESCE(NULLIF(s.height, 0), l.height),
       l.codec,
       COALESCE((SELECT SUM(p.byte_len) FROM sync_video_part p WHERE p.key = l.key), l.size_bytes, 0),
       l.source_path,
       (SELECT MAX(p.channel_id) FROM sync_video_part p WHERE p.key = l.key),
       CASE WHEN COALESCE(s.deleted, 0) != 0 OR l.status = 'deleted' THEN 'deleted' ELSE l.status END,
       l.created_at,
       COALESCE(a.position_ms,
                (SELECT p.pos_ms FROM sync_video_play p
                  WHERE p.key = l.key ORDER BY p."order" DESC LIMIT 1),
                s.play_base_ms, 0),
       COALESCE(a.views_total,
                COALESCE(s.views_base, 0)
                  + COALESCE((SELECT SUM(w.n) FROM sync_video_views w WHERE w.key = l.key), 0)),
       COALESCE(a.pinned, l.pinned),
       COALESCE(a.hidden, l.hidden),
       COALESCE(a.last_played_at, l.last_played_at),
       s.cover_msg,
       s.doc_id,
       l.key
  FROM sync_video_local l
  LEFT JOIN sync_video s ON s.key = l.key
  LEFT JOIN sync_v5_video_activity a ON a.key = l.key
"#;

fn map_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<VideoItemRow> {
    Ok(VideoItemRow {
        id: row.get(0)?,
        title: row.get(1)?,
        intro: row.get(2)?,
        cover_path: row.get(3)?,
        duration_ms: row.get(4)?,
        width: row.get(5)?,
        height: row.get(6)?,
        codec: row.get(7)?,
        size_bytes: row.get(8)?,
        source_path: row.get(9)?,
        remote_channel_id: row.get(10)?,
        status: row.get(11)?,
        created_at: row.get(12)?,
        position_ms: row.get(13)?,
        views_total: row.get(14)?,
        pinned: row.get::<_, i64>(15)? != 0,
        hidden: row.get::<_, i64>(16)? != 0,
        last_played_at: row.get(17)?,
        cover_msg: row.get(18)?,
        doc_id: {
            let key: String = row.get(20)?;
            key.strip_prefix("doc#")
                .and_then(|value| value.parse::<i64>().ok())
                .or(row.get::<_, Option<i64>>(19)?)
        },
    })
}

pub fn list(conn: &Connection) -> Result<Vec<VideoItemRow>> {
    let sql = format!(
        "{ITEM_SELECT}
         WHERE l.status != 'deleted'
           AND COALESCE(s.deleted, 0) = 0
           AND COALESCE(s.alias_of, '') = ''
           AND EXISTS (SELECT 1 FROM sync_video_part p WHERE p.key = l.key)
         ORDER BY l.id"
    );
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map([], map_item)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn get(conn: &Connection, video_id: i64) -> Result<Option<VideoItemRow>> {
    let sql = format!(
        "{ITEM_SELECT}
         WHERE l.id = ?1 AND l.status != 'deleted' AND COALESCE(s.deleted, 0) = 0
           AND COALESCE(s.alias_of, '') = ''"
    );
    let mut statement = conn.prepare(&sql)?;
    Ok(statement.query_row([video_id], map_item).optional()?)
}

pub fn parts(conn: &Connection, video_id: i64) -> Result<Vec<VideoPartRow>> {
    let mut statement = conn.prepare(
        "SELECT p.part_no, COALESCE(p.channel_id, 0), p.message_id, p.byte_start, p.byte_len
           FROM sync_video_part p
           JOIN sync_video_local l ON l.key = p.key
          WHERE l.id = ?1
          ORDER BY p.part_no",
    )?;
    let rows = statement.query_map([video_id], |row| {
        let message_id: i64 = row.get(2)?;
        Ok(VideoPartRow {
            part_no: row.get(0)?,
            copy_no: 0,
            channel_id: row.get(1)?,
            message_id: i32::try_from(message_id).unwrap_or(0),
            byte_start: row.get(3)?,
            byte_len: row.get(4)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn backup_parts(conn: &Connection, video_id: i64) -> Result<Vec<VideoPartRow>> {
    let mut statement = conn.prepare(
        "SELECT b.part_no, b.copy_no, COALESCE(b.channel_id, 0), b.message_id,
                b.byte_start, b.byte_len
           FROM sync_video_part_backup b
           JOIN sync_video_local l ON l.key = b.key
          WHERE l.id = ?1
          ORDER BY b.copy_no, b.part_no",
    )?;
    let rows = statement.query_map([video_id], |row| {
        let message_id: i64 = row.get(3)?;
        Ok(VideoPartRow {
            part_no: row.get(0)?,
            copy_no: row.get(1)?,
            channel_id: row.get(2)?,
            message_id: i32::try_from(message_id).unwrap_or(0),
            byte_start: row.get(4)?,
            byte_len: row.get(5)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 写一条分片，按 `order` 做 LWW；**输掉的那一份降级成备份副本**，不会凭空多出一个
/// part_no，也不会被静默丢掉。
///
/// ## 为什么需要这个（真机踩到的）
///
/// 以前这里（以及 `property::apply`、`local_write::apply`）都是
/// `ON CONFLICT(key, part_no) DO NOTHING` —— 先写进来的永远赢。结果是同一部视频被
/// 两台设备各转存一次（手机 → `msg 1869`，桌面 → `msg 1889`）时：
///
/// 1. 手机先写自己的，桌面那条 op 同步过来直接被丢掉 → 手机永远只用自己那条；
/// 2. 那条消息后来在 Telegram 上没了 → 整部片永久「源缺失」，哪怕桌面还有一份好的。
///
/// 现在改成：`order` 大者做主副本，输的一方进 `sync_video_part_backup`（`copy_no ≥ 1`），
/// 读路径本来就认识备份副本（`store::video_parts` = 主 + 备份），于是一份坏了还能用另一份。
///
/// 返回 `true` 表示**主副本换了**（调用方要作废「源缺失」标记重新判定）。
pub fn upsert_part(
    conn: &Connection,
    key: &str,
    part_no: i64,
    channel_id: Option<i64>,
    message_id: i64,
    byte_start: i64,
    byte_len: i64,
    dev: &str,
    order: i64,
) -> Result<bool> {
    // ── 写入门禁 ────────────────────────────────────────────────────────
    // 分片表是多写者共享的（同步 op / 本机写点 / 手动改指都能写）。一条结构性
    // 坏行会让播放退化成"读一半卡住""随机报网络错"，事后极难查。这里在**入口**
    // 就把不可能播的行挡掉，并记一条 anomaly 备查。
    if part_no < 0 {
        return reject_part(conn, key, &format!("part_no={part_no} 为负"));
    }
    if message_id <= 0 {
        return reject_part(conn, key, &format!("message_id={message_id} 非法"));
    }
    if byte_len <= 0 {
        return reject_part(conn, key, &format!("byte_len={byte_len} 非法"));
    }
    if byte_start < 0 {
        return reject_part(conn, key, &format!("byte_start={byte_start} 为负"));
    }
    if let Some(channel) = channel_id {
        if channel == 0 {
            return reject_part(conn, key, "channel_id=0（未知频道）");
        }
    }
    // 影子分片：起点在文件末尾之后、长度又正好等于整个文件（两台设备各转存一次的产物）。
    if let Some(size) = size_bytes_of(conn, key)? {
        if size > 0 && byte_start > 0 && byte_start >= size && byte_len == size {
            return reject_part(
                conn,
                key,
                &format!("影子分片 st={byte_start} len={byte_len} size={size}（越界且整文件长）"),
            );
        }
    }

    let existing = conn
        .query_row(
            "SELECT COALESCE(channel_id, 0), message_id, byte_start, byte_len,
                    COALESCE(\"order\", 0)
               FROM sync_video_part WHERE key = ?1 AND part_no = ?2",
            params![key, part_no],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        )
        .optional()?;

    let Some((old_channel, old_message, old_start, old_len, old_order)) = existing else {
        conn.execute(
            "INSERT INTO sync_video_part
                 (key, part_no, channel_id, message_id, byte_start, byte_len, dev, \"order\")
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![key, part_no, channel_id, message_id, byte_start, byte_len, dev, order],
        )?;
        return Ok(true);
    };

    // 同一条消息重复送达（幂等重放）：只把版本号抬到最大，不动主副本。
    let same = old_message == message_id
        && old_channel == channel_id.unwrap_or(0)
        && old_start == byte_start
        && old_len == byte_len;
    if same {
        conn.execute(
            "UPDATE sync_video_part
                SET \"order\" = MAX(COALESCE(\"order\", 0), ?3)
              WHERE key = ?1 AND part_no = ?2",
            params![key, part_no, order],
        )?;
        return Ok(false);
    }

    if order > old_order {
        // 新的赢：把老主副本降级成备份，再覆盖主副本。
        push_part_backup(
            conn, key, part_no, Some(old_channel), old_message, old_start, old_len, old_order,
        )?;
        conn.execute(
            "UPDATE sync_video_part
                SET channel_id = ?3, message_id = ?4, byte_start = ?5, byte_len = ?6,
                    dev = ?7, \"order\" = ?8
              WHERE key = ?1 AND part_no = ?2",
            params![key, part_no, channel_id, message_id, byte_start, byte_len, dev, order],
        )?;
        Ok(true)
    } else {
        // 老的赢：把新来的留作备份，主副本不动。
        push_part_backup(
            conn, key, part_no, channel_id, message_id, byte_start, byte_len, order,
        )?;
        Ok(false)
    }
}

/// 按 key 读文件总长（没有 = None）。
fn size_bytes_of(conn: &Connection, key: &str) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT size_bytes FROM sync_video_local WHERE key = ?1",
            params![key],
            |row| row.get::<_, i64>(0),
        )
        .optional()?)
}

/// 拒绝一条结构性非法的分片：打日志 + 记 anomaly（`kind='part-rejected'`）。
fn reject_part(conn: &Connection, key: &str, why: &str) -> Result<bool> {
    eprintln!("wenman: 拒绝写入分片 key={key}：{why}");
    let _ = conn.execute(
        "INSERT INTO sync_anomaly (partition, kind, detail, created_at)
         VALUES ('video', 'part-rejected', ?1, ?2)",
        params![format!("{key} {why}"), now_ms()],
    );
    Ok(false)
}

/// 把一份「没抢到主副本」的分片写进备份表（同一条消息不重复登记）。
fn push_part_backup(
    conn: &Connection,
    key: &str,
    part_no: i64,
    channel_id: Option<i64>,
    message_id: i64,
    byte_start: i64,
    byte_len: i64,
    order: i64,
) -> Result<()> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT copy_no FROM sync_video_part_backup
              WHERE key = ?1 AND part_no = ?2 AND message_id = ?3
                AND byte_start = ?4 AND byte_len = ?5
              LIMIT 1",
            params![key, part_no, message_id, byte_start, byte_len],
            |row| row.get(0),
        )
        .optional()?;
    if exists.is_some() {
        return Ok(());
    }
    // 复制份号按 (key, part_no) 递增：同一份内容的多个备份各占一号。
    let next: i64 = conn.query_row(
        "SELECT COALESCE(MAX(copy_no), 0) + 1 FROM sync_video_part_backup
          WHERE key = ?1 AND part_no = ?2",
        params![key, part_no],
        |row| row.get(0),
    )?;
    conn.execute(
        "INSERT INTO sync_video_part_backup
             (key, part_no, copy_no, channel_id, message_id, byte_start, byte_len, \"order\")
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![key, part_no, next, channel_id, message_id, byte_start, byte_len, order],
    )?;
    Ok(())
}

/// 把一条备份副本「扶正」成主副本（主副本反过来降级成备份）。
///
/// 用于：主副本那条 Telegram 消息真的没了、而另一份拷贝还能读。
pub fn promote_part_backup(conn: &Connection, key: &str, part_no: i64, copy_no: i64) -> Result<bool> {
    let backup = conn
        .query_row(
            "SELECT COALESCE(channel_id, 0), message_id, byte_start, byte_len,
                    COALESCE(\"order\", 0)
               FROM sync_video_part_backup
              WHERE key = ?1 AND part_no = ?2 AND copy_no = ?3",
            params![key, part_no, copy_no],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((channel, message_id, start, len, order)) = backup else {
        return Ok(false);
    };
    // 原主副本降级成备份，然后把备份扶正。
    if let Some((old_channel, old_message, old_start, old_len, old_order)) = conn
        .query_row(
            "SELECT COALESCE(channel_id, 0), message_id, byte_start, byte_len,
                    COALESCE(\"order\", 0)
               FROM sync_video_part WHERE key = ?1 AND part_no = ?2",
            params![key, part_no],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        )
        .optional()?
    {
        push_part_backup(
            conn,
            key,
            part_no,
            Some(old_channel),
            old_message,
            old_start,
            old_len,
            old_order,
        )?;
    }
    conn.execute(
        "DELETE FROM sync_video_part_backup WHERE key = ?1 AND part_no = ?2 AND copy_no = ?3",
        params![key, part_no, copy_no],
    )?;
    // 扶正时把版本号抬到「比现存所有版本都新」，否则下一轮同步又会被旧 op 顶回去。
    let bumped = conn.query_row(
        "SELECT COALESCE(MAX(COALESCE(\"order\", 0)), 0) + 1 FROM sync_video_part WHERE key = ?1",
        params![key],
        |row| row.get::<_, i64>(0),
    )?;
    let new_order = order.max(bumped);
    conn.execute(
        "UPDATE sync_video_part
            SET channel_id = ?3, message_id = ?4, byte_start = ?5, byte_len = ?6, \"order\" = ?7
          WHERE key = ?1 AND part_no = ?2",
        params![key, part_no, channel, message_id, start, len, new_order],
    )?;
    Ok(true)
}

/// 把某个 part 改指到另一条消息（同一个 document 的另一份副本）。
///
/// 场景：`sync_video_part` 记的那条消息在频道里没了，但同一个文件还有别的副本
/// （收件箱里当初转发进来的那条）。只改 `channel_id/message_id`，字节范围不动；
/// 原来那条不是删，而是照常降级成备份副本（万一以后又活了）。
pub fn repoint_part(
    conn: &Connection,
    key: &str,
    part_no: i64,
    channel_id: Option<i64>,
    message_id: i64,
) -> Result<bool> {
    let existing = conn
        .query_row(
            "SELECT byte_start, byte_len, COALESCE(\"order\", 0)
               FROM sync_video_part WHERE key = ?1 AND part_no = ?2",
            params![key, part_no],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((start, len, order)) = existing else {
        return Ok(false);
    };
    // 版本号必须**压过频道里已经发出去的 part op**：同步段里 op 的 order 是
    // `msg_id * 1_000_000`（sync 频道消息号两位数到四位数 → 量级 1e8~1e9）。
    // 手动改指如果只 +1，下一次同步回放就会把死掉的那条又顶回来（V (5) 就差点这样）。
    // 用当前毫秒（~1.79e12）既压过所有历史 op，又保持"手动修复按时间先后覆盖"。
    let new_order = order.max(crate::store::now_ms());
    upsert_part(
        conn,
        key,
        part_no,
        channel_id,
        message_id,
        start,
        len,
        "",
        new_order,
    )
}

/// 库里记的文件总长（没记录 = None）。播放计划要拿它校验分片区间。
pub fn size_bytes(conn: &Connection, video_id: i64) -> Result<Option<i64>> {
    let Some(key) = key_of(conn, video_id)? else {
        return Ok(None);
    };
    Ok(conn
        .query_row(
            "SELECT size_bytes FROM sync_video_local WHERE key = ?1",
            params![key],
            |row| row.get::<_, i64>(0),
        )
        .optional()?)
}

/// 某个 part_no 在不在（`repoint_part` 区分"指标不存在"和"本来就指这条"用）。
pub fn part_exists(conn: &Connection, key: &str, part_no: i64) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sync_video_part WHERE key = ?1 AND part_no = ?2",
        params![key, part_no],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

pub fn progress(conn: &Connection, video_id: i64) -> Result<i64> {
    let key = match key_of(conn, video_id)? {
        Some(key) => key,
        None => return Ok(0),
    };
    Ok(conn.query_row(
        r#"SELECT COALESCE(
                  (SELECT position_ms FROM sync_v5_video_activity WHERE key = ?1),
                  (SELECT pos_ms FROM sync_video_play p WHERE p.key = ?1
                    ORDER BY p."order" DESC LIMIT 1),
                  (SELECT play_base_ms FROM sync_video WHERE key = ?1), 0)"#,
        [key],
        |row| row.get(0),
    )?)
}

pub fn progress_updated_at(conn: &Connection, video_id: i64) -> Result<i64> {
    let Some(key) = key_of(conn, video_id)? else {
        return Ok(0);
    };
    Ok(conn.query_row(
        r#"SELECT COALESCE(
                  (SELECT NULLIF(position_updated_at, 0)
                     FROM sync_v5_video_activity WHERE key = ?1),
                  (SELECT MAX("order") FROM sync_video_play WHERE key = ?1),
                  0)"#,
        [key],
        |row| row.get(0),
    )?)
}

pub fn content_sha(conn: &Connection, video_id: i64) -> Result<Option<String>> {
    let Some(key) = key_of(conn, video_id)? else {
        return Ok(None);
    };
    Ok(conn
        .query_row("SELECT sha FROM sync_video WHERE key = ?1", [key], |row| {
            row.get::<_, Option<String>>(0)
        })
        .optional()?
        .flatten()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            // v3 迁过来的本机兜底
            conn.query_row(
                "SELECT content_sha FROM sync_video_local WHERE id = ?1",
                [video_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten()
            .filter(|value| !value.trim().is_empty())
        }))
}

pub fn state(conn: &Connection, video_id: i64) -> Result<Option<VideoSourceStateRow>> {
    Ok(conn
        .query_row(
            "SELECT l.id, s.code, s.detail,
                    CASE WHEN s.key LIKE 'doc#%' THEN s.key ELSE NULL END, s.noted_at
               FROM sync_video_local_state s
               JOIN sync_video_local l ON l.key = s.key
              WHERE l.id = ?1",
            [video_id],
            |row| {
                Ok(VideoSourceStateRow {
                    video_id: row.get(0)?,
                    code: row.get(1)?,
                    detail: row.get(2)?,
                    doc_key: row.get(3)?,
                    noted_at: row.get(4)?,
                })
            },
        )
        .optional()?)
}

pub fn states(conn: &Connection) -> Result<Vec<VideoSourceStateRow>> {
    let mut statement = conn.prepare(
        "SELECT l.id, s.code, s.detail,
                    CASE WHEN s.key LIKE 'doc#%' THEN s.key ELSE NULL END, s.noted_at
           FROM sync_video_local_state s
           JOIN sync_video_local l ON l.key = s.key
          ORDER BY l.id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(VideoSourceStateRow {
            video_id: row.get(0)?,
            code: row.get(1)?,
            detail: row.get(2)?,
            doc_key: row.get(3)?,
            noted_at: row.get(4)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn source_paths(conn: &Connection) -> Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT source_path FROM sync_video_local
          WHERE source_path IS NOT NULL AND source_path != ''",
    )?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn id_by_source_path(conn: &Connection, path: &str) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT id FROM sync_video_local
              WHERE source_path = ?1 AND status != 'deleted' LIMIT 1",
            [path],
            |row| row.get::<_, i64>(0),
        )
        .optional()?)
}

pub fn id_by_source_url(conn: &Connection, url: &str) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT id FROM sync_video_local
              WHERE source_url = ?1 AND status != 'deleted' LIMIT 1",
            [url],
            |row| row.get::<_, i64>(0),
        )
        .optional()?)
}

pub fn id_by_sha(conn: &Connection, sha: &str) -> Result<Option<i64>> {
    let sha = sha.trim();
    if sha.is_empty() {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT l.id FROM sync_video_local l
               JOIN sync_video s ON s.key = l.key
              WHERE s.sha = ?1 AND l.status != 'deleted'
                AND COALESCE(s.deleted, 0) = 0
                AND COALESCE(s.alias_of, '') = ''
                AND EXISTS (SELECT 1 FROM sync_video_part p WHERE p.key = l.key)
              ORDER BY l.id LIMIT 1",
            [sha],
            |row| row.get::<_, i64>(0),
        )
        .optional()?)
}

pub fn id_by_part_message(conn: &Connection, message_id: i32) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT l.id FROM sync_video_part p
               JOIN sync_video_local l ON l.key = p.key
              WHERE p.message_id = ?1 ORDER BY l.id LIMIT 1",
            [message_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?)
}

pub fn part_shared(conn: &Connection, video_id: i64, message_id: i32) -> Result<bool> {
    let Some(key) = key_of(conn, video_id)? else {
        return Ok(false);
    };
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sync_video_part p
          WHERE p.message_id = ?1 AND p.key != ?2",
        params![message_id, key],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

pub fn exists(conn: &Connection, video_id: i64) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sync_video_local WHERE id = ?1 AND status != 'deleted'",
        [video_id],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

pub fn copy_count(conn: &Connection, video_id: i64) -> Result<i64> {
    let Some(key) = key_of(conn, video_id)? else {
        return Ok(0);
    };
    let primary: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sync_video_part WHERE key = ?1",
        [&key],
        |row| row.get(0),
    )?;
    if primary == 0 {
        return Ok(0);
    }
    let backup: i64 = conn.query_row(
        "SELECT COALESCE(MAX(copy_no), 0) FROM sync_video_part_backup WHERE key = ?1",
        [key],
        |row| row.get(0),
    )?;
    Ok(1 + backup)
}

pub fn duplicate_groups(conn: &Connection) -> Result<Vec<(i64, Vec<i64>)>> {
    // 14D 的口径：同标题 + 同大小（sha 未知时的“无法证明重复”候选）。
    // P02 / VING-12：保留最新一条（最大 id），其余作为候选；真正自动合并前
    // video.rs 还会校验 content_sha 相同，缺 sha / 不同内容只报告。
    // v4 时代 doc_id 只做排序，不能当身份；同 sha 的 merge 在 sync 层完成。
    let mut statement = conn.prepare(
        "SELECT GROUP_CONCAT(l.id) FROM sync_video_local l
          WHERE l.status != 'deleted'
          GROUP BY l.title, l.size_bytes HAVING COUNT(*) > 1",
    )?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        let text = row?;
        let mut ids: Vec<i64> = text
            .split(',')
            .filter_map(|value| value.parse::<i64>().ok())
            .collect();
        ids.sort_unstable();
        if ids.len() > 1 {
            let master = *ids.last().unwrap_or(&ids[0]);
            let duplicates: Vec<i64> = ids.into_iter().filter(|id| *id != master).collect();
            out.push((master, duplicates));
        }
    }
    Ok(out)
}

pub fn tombstone_paths(conn: &Connection) -> Result<Vec<String>> {
    let mut statement = conn.prepare("SELECT source_path FROM sync_video_local_tombstone")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn doc_tombstones(conn: &Connection) -> Result<Vec<i64>> {
    let mut statement = conn.prepare(
        "SELECT source_path FROM sync_video_local_tombstone WHERE source_path LIKE 'doc:%'",
    )?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        let text = row?;
        if let Some(id) = text.strip_prefix("doc:").and_then(|v| v.parse::<i64>().ok()) {
            out.push(id);
        }
    }
    Ok(out)
}

pub fn message_tombstones(conn: &Connection) -> Result<Vec<(i64, i32)>> {
    let mut statement = conn.prepare(
        "SELECT source_path FROM sync_video_local_tombstone WHERE source_path LIKE 'msg:%'",
    )?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        let text = row?;
        let parts: Vec<&str> = text.split(':').collect();
        if parts.len() == 3 {
            if let (Ok(channel), Ok(message)) = (parts[1].parse::<i64>(), parts[2].parse::<i32>()) {
                out.push((channel, message));
            }
        }
    }
    Ok(out)
}

pub fn list_intake_missing_meta(
    conn: &Connection,
    limit: usize,
) -> Result<Vec<(i64, String, i64, i32, bool)>> {
    let mut statement = conn.prepare(
        "SELECT l.id, COALESCE(l.title, ''), p.channel_id, p.message_id,
                CASE WHEN l.cover_path IS NULL OR l.cover_path = '' THEN 0 ELSE 1 END
           FROM sync_video_local l
           JOIN sync_video_part p ON p.key = l.key
          WHERE l.origin = 'intake'
            AND (l.duration_ms IS NULL OR l.duration_ms = 0
                 OR l.cover_path IS NULL OR l.cover_path = '')
          ORDER BY l.id DESC LIMIT ?1",
    )?;
    let rows = statement.query_map([limit as i64], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i32>(3)?,
            row.get::<_, i64>(4)? != 0,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn sync_row(conn: &Connection, video_id: i64) -> Result<Option<VideoSyncRow>> {
    let mut rows = sync_rows_where(conn, Some(video_id))?;
    Ok(rows.pop())
}

pub fn sync_rows(conn: &Connection) -> Result<Vec<VideoSyncRow>> {
    sync_rows_where(conn, None)
}

fn sync_rows_where(conn: &Connection, only: Option<i64>) -> Result<Vec<VideoSyncRow>> {
    let sql = format!(
        r#"SELECT l.id,
                  COALESCE(NULLIF(l.title, ''), NULLIF(s.title, ''), ''),
                  l.key,
                  CASE WHEN COALESCE(l.duration_ms, 0) > 0 THEN l.duration_ms ELSE COALESCE(s.duration_ms, 0) END,
                  COALESCE(NULLIF(s.width, 0), l.width),
                  COALESCE(NULLIF(s.height, 0), l.height),
                  l.views_local,
                  COALESCE(s.views_base, 0)
                    + COALESCE((SELECT SUM(w.n) FROM sync_video_views w WHERE w.key = l.key), 0),
                  s.state_msg,
                  s.cover_msg,
                  COALESCE((SELECT p.pos_ms FROM sync_video_play p WHERE p.key = l.key
                             ORDER BY p."order" DESC LIMIT 1), s.play_base_ms, 0),
                  COALESCE((SELECT SUM(p.byte_len) FROM sync_video_part p WHERE p.key = l.key),
                           l.size_bytes, 0),
                  l.created_at,
                  l.last_played_at,
                  COALESCE((SELECT MAX(p."order") FROM sync_video_play p WHERE p.key = l.key), 0)
             FROM sync_video_local l
             LEFT JOIN sync_video s ON s.key = l.key
             {}
            ORDER BY l.id"#,
        if only.is_some() { "WHERE l.id = ?1" } else { "" }
    );
    let mut statement = conn.prepare(&sql)?;
    let mut out = Vec::new();
    let collect = |row: &rusqlite::Row<'_>| -> rusqlite::Result<VideoSyncRow> {
        let key: String = row.get(2)?;
        Ok(VideoSyncRow {
            id: row.get(0)?,
            title: row.get(1)?,
            doc_id: doc_i64(&key),
            duration_ms: row.get(3)?,
            width: row.get(4)?,
            height: row.get(5)?,
            views_local: row.get(6)?,
            views_total: row.get(7)?,
            state_message_id: row.get(8)?,
            cover_message_id: row.get(9)?,
            position_ms: row.get(10)?,
            progress_updated_at: row.get(14)?,
            size_bytes: row.get(11)?,
            created_at: row.get(12)?,
            last_played_at: row.get(13)?,
        })
    };
    if let Some(id) = only {
        if let Some(row) = statement.query_row([id], collect).optional()? {
            out.push(row);
        }
    } else {
        let rows = statement.query_map([], collect)?;
        for row in rows {
            out.push(row?);
        }
    }
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────
// 写
// ─────────────────────────────────────────────────────────────────────────

pub fn insert_draft(
    conn: &Connection,
    title: &str,
    size_bytes: i64,
    source_path: Option<&str>,
) -> Result<i64> {
    let now = now_ms();
    conn.execute(
        "INSERT INTO sync_video_local
            (key, title, size_bytes, source_path, status, created_at, updated_at)
         VALUES ('local#' || lower(hex(randomblob(8))), ?1, ?2, ?3, 'local', ?4, ?4)",
        params![title, size_bytes, source_path, now],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn set_title(conn: &Connection, video_id: i64, title: &str) -> Result<()> {
    set_title_inner(conn, video_id, title, false).map(|_| ())
}

pub fn set_title_if_changed(conn: &Connection, video_id: i64, title: &str) -> Result<bool> {
    set_title_inner(conn, video_id, title, true)
}

fn set_title_inner(conn: &Connection, video_id: i64, title: &str, only_changed: bool) -> Result<bool> {
    let Some(key) = key_of(conn, video_id)? else {
        return Ok(false);
    };
    let now = now_ms();
    let mut changed = 0usize;
    if is_doc_key(&key) {
        ensure_sync_row(conn, &key)?;
        changed += conn.execute(
            if only_changed {
                "UPDATE sync_video SET title = ?2, updated_at = ?3 WHERE key = ?1 AND title != ?2"
            } else {
                "UPDATE sync_video SET title = ?2, updated_at = ?3 WHERE key = ?1"
            },
            params![key, title, now],
        )?;
    }
    if !only_changed || changed == 0 {
        changed += conn.execute(
            if only_changed {
                "UPDATE sync_video_local SET title = ?2, updated_at = ?3 WHERE id = ?1 AND title != ?2"
            } else {
                "UPDATE sync_video_local SET title = ?2, updated_at = ?3 WHERE id = ?1"
            },
            params![video_id, title, now],
        )?;
    }
    Ok(changed > 0)
}

pub fn set_meta(
    conn: &Connection,
    video_id: i64,
    duration_ms: i64,
    width: Option<i64>,
    height: Option<i64>,
    codec: Option<&str>,
) -> Result<()> {
    let now = now_ms();
    conn.execute(
        "UPDATE sync_video_local
            SET duration_ms = ?2, width = ?3, height = ?4, codec = ?5, updated_at = ?6
          WHERE id = ?1",
        params![video_id, duration_ms, width, height, codec, now],
    )?;
    if let Some(key) = key_of(conn, video_id)? {
        if is_doc_key(&key) {
            ensure_sync_row(conn, &key)?;
            conn.execute(
                "UPDATE sync_video
                    SET duration_ms = CASE WHEN ?2 > 0 THEN ?2 ELSE duration_ms END,
                        width = COALESCE(?3, width),
                        height = COALESCE(?4, height),
                        updated_at = ?5
                  WHERE key = ?1",
                params![key, duration_ms, width, height, now],
            )?;
        }
    }
    Ok(())
}

pub fn set_cover(conn: &Connection, video_id: i64, cover_path: Option<&str>) -> Result<()> {
    conn.execute(
        "UPDATE sync_video_local SET cover_path = ?2, updated_at = ?3 WHERE id = ?1",
        params![video_id, cover_path, now_ms()],
    )?;
    Ok(())
}

pub fn set_origin(
    conn: &Connection,
    video_id: i64,
    origin: &str,
    doc_id: Option<i64>,
    source_url: Option<&str>,
) -> Result<()> {
    conn.execute(
        "UPDATE sync_video_local
            SET origin = ?2,
                source_url = COALESCE(?3, source_url),
                updated_at = ?4
          WHERE id = ?1",
        params![video_id, origin, source_url, now_ms()],
    )?;
    if let Some(doc_id) = doc_id {
        bind_doc_key(conn, video_id, doc_id)?;
    }
    Ok(())
}

pub fn set_flags(
    conn: &Connection,
    video_ids: &[i64],
    pinned: Option<bool>,
    hidden: Option<bool>,
) -> Result<usize> {
    let mut changed = 0usize;
    for video_id in video_ids {
        if let Some(value) = pinned {
            changed += conn.execute(
                "UPDATE sync_video_local SET pinned = ?2, updated_at = ?3 WHERE id = ?1",
                params![video_id, value as i64, now_ms()],
            )?;
        }
        if let Some(value) = hidden {
            changed += conn.execute(
                "UPDATE sync_video_local SET hidden = ?2, updated_at = ?3 WHERE id = ?1",
                params![video_id, value as i64, now_ms()],
            )?;
        }
    }
    // v5.2：置顶/隐藏是共享偏好，写入视频活动表，桥接下一次 tick 会提交。
    set_video_activity_flags(conn, video_ids, pinned, hidden, now_ms())?;
    Ok(changed)
}

pub fn touch_played(conn: &Connection, video_id: i64, at_ms: i64) -> Result<()> {
    conn.execute(
        "UPDATE sync_video_local SET last_played_at = MAX(last_played_at, ?2) WHERE id = ?1",
        params![video_id, at_ms.max(0)],
    )?;
    Ok(())
}

pub fn set_added_at(conn: &Connection, video_id: i64, at_ms: i64) -> Result<()> {
    if at_ms <= 0 {
        return Ok(());
    }
    conn.execute(
        "UPDATE sync_video_local SET created_at = ?2 WHERE id = ?1 AND created_at != ?2",
        params![video_id, at_ms],
    )?;
    Ok(())
}

pub fn set_content_sha(conn: &Connection, video_id: i64, sha: &str) -> Result<()> {
    let sha = sha.trim().to_ascii_lowercase();
    if sha.len() != 64 || !sha.chars().all(|ch| ch.is_ascii_hexdigit()) {
        anyhow::bail!("内容 sha 不是 64 位 hex：{sha}");
    }
    let now = now_ms();
    conn.execute(
        "UPDATE sync_video_local SET content_sha = ?2, updated_at = ?3 WHERE id = ?1",
        params![video_id, sha, now],
    )?;
    if let Some(key) = key_of(conn, video_id)? {
        if is_doc_key(&key) {
            ensure_sync_row(conn, &key)?;
            conn.execute(
                "UPDATE sync_video SET sha = ?2, updated_at = ?3 WHERE key = ?1",
                params![key, sha, now],
            )?;
        }
    }
    Ok(())
}

// ──────────────────────────────────────────────────────────────────────────
// 分片集：唯一的写入规范
// ──────────────────────────────────────────────────────────────────────────
//
// ## 真相模型
//
// 一部视频的远端内容 = **一个分片集**（part set）：
//
//     part_set(key) = { size_bytes, parts: [ (part_no, channel, message, byte_len) ] }
//
// **`byte_start` 不是真相，是派生量**：`byte_start[i] = Σ_{j<i} byte_len[j]`。
// 以前把它当独立字段到处传，于是出现了"起点 0、长度 1000、第二片起点 1000、
// 长度又是整份"这种**每片都合法、拼起来不合法**的组合 —— 反复出现的幽灵分片、
// 偏移错位，根子都在"允许一个派生量被外部随意赋值"。
//
// ## 不变式（违反任何一条就不许落库）
//
//   I1  parts 非空
//   I2  part_no == 下标（0..n-1 连续）
//   I3  每片 channel_id != 0 / message_id > 0 / byte_len > 0
//   I4  `size_bytes` **由分片集派生**（Σ byte_len），不信任外部传入的值
//   I5  写入是**整集替换**：要么全部生效，要么一条都不落（事务）
//
// 注意 I4 的立场：`size_bytes` 跟 `byte_start` 一样是**派生量**。库里那份只是缓存，
// 多片视频的它曾经被"扫描时拿单片大小猜"过（桌面库有 7 部这样），所以不能拿它
// 去否定一套连续完整的分片集 —— 播放以分片为准。

/// 一片的规格。**故意不包含 `byte_start`** —— 偏移由 `commit_parts` 派生。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartSpec {
    pub part_no: i64,
    pub channel_id: i64,
    pub message_id: i32,
    pub byte_len: i64,
}

impl PartSpec {
    pub fn new(part_no: i64, channel_id: i64, message_id: i32, byte_len: i64) -> Self {
        Self {
            part_no,
            channel_id,
            message_id,
            byte_len,
        }
    }
}

/// 拒绝提交的原因（对应上面那几条不变式）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartSetError {
    /// I1
    Empty,
    /// I2
    NotSequential { expected: i64, got: i64 },
    /// I3
    BadField {
        part_no: i64,
        field: &'static str,
        value: i64,
    },
}
impl std::fmt::Display for PartSetError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(formatter, "分片集为空"),
            Self::NotSequential { expected, got } => {
                write!(formatter, "part_no 不连续：期望 {expected}，实际 {got}")
            }
            Self::BadField {
                part_no,
                field,
                value,
            } => write!(formatter, "第 {part_no} 片的 {field}={value} 非法"),
        }
    }
}

impl std::error::Error for PartSetError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitReport {
    pub parts: usize,
    pub total: i64,
}

/// 提交结果：结构非法时**不写库**，返回原因。
#[derive(Debug, Clone)]
pub enum CommitOutcome {
    Committed(CommitReport),
    Rejected(PartSetError),
}

/// **分片集的唯一写入口**。
///
/// 所有"产生主分片"的路径（上传完成、频道导入、重建）都必须走这里。
/// 逐片 `INSERT`（`add_part` / `upsert_part`）只用于同步 op 的**增量投影**：
/// 那是别的设备已经提交过的整集被拆成 op 传过来，落库时再由
/// `video_read::assemble_playback` 在读取侧校验整体一致性。
///
/// ⚠️ 改这里之前先读 `HANDOFF.md` §5.4。三个坑：
/// - **不要**再从外部收 `byte_start`：它是派生量，由本函数按 `part_no` 累加；
/// - **不要**用外部传的 `size_bytes` 去否定分片集：以 `Σ byte_len` 为准并回填；
/// - 新增调用方时确认它在**整集就绪**后才提交（上传中途不要落一半）。
pub fn commit_parts(
    conn: &Connection,
    key: &str,
    size_bytes: i64,
    parts: &[PartSpec],
) -> Result<CommitOutcome> {
    // ── I1 / I2 / I3 ──
    if parts.is_empty() {
        return Ok(CommitOutcome::Rejected(PartSetError::Empty));
    }
    let mut total = 0i64;
    for (index, part) in parts.iter().enumerate() {
        let expected = index as i64;
        if part.part_no != expected {
            return Ok(CommitOutcome::Rejected(PartSetError::NotSequential {
                expected,
                got: part.part_no,
            }));
        }
        if part.channel_id == 0 {
            return Ok(CommitOutcome::Rejected(PartSetError::BadField {
                part_no: part.part_no,
                field: "channel_id",
                value: part.channel_id,
            }));
        }
        if part.message_id <= 0 {
            return Ok(CommitOutcome::Rejected(PartSetError::BadField {
                part_no: part.part_no,
                field: "message_id",
                value: part.message_id as i64,
            }));
        }
        if part.byte_len <= 0 {
            return Ok(CommitOutcome::Rejected(PartSetError::BadField {
                part_no: part.part_no,
                field: "byte_len",
                value: part.byte_len,
            }));
        }
        total += part.byte_len;
    }
    // ── I4：size_bytes 是派生量 ──
    // 外部传进来的 `size_bytes` 只当交叉校验用；对不上就记一笔，**以分片为准**。
    if size_bytes > 0 && total != size_bytes {
        eprintln!(
            "wenman: 提交分片集 key={key} 时外部 size={size_bytes} 与分片合计 {total} 不一致，按分片为准"
        );
    }
    let derived_size = total;

    // ── I5：整集替换，事务内 ──
    let device: String = conn
        .query_row(
            "SELECT value FROM settings WHERE key = 'device.id'",
            [],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_default();
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM sync_video_part WHERE key = ?1", params![key])?;
    let mut byte_start = 0i64;
    for part in parts {
        tx.execute(
            "INSERT INTO sync_video_part
                (key, part_no, channel_id, message_id, byte_start, byte_len, dev)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                key,
                part.part_no,
                part.channel_id,
                part.message_id,
                byte_start,
                part.byte_len,
                device
            ],
        )?;
        byte_start += part.byte_len;
    }
    tx.execute(
        "UPDATE sync_video_local
            SET status = 'ok', size_bytes = ?2, updated_at = ?3
          WHERE key = ?1",
        params![key, derived_size, now_ms()],
    )?;
    // 有了完整分片集就不再是 BROKEN（重传/修复成功后角标要消失）。
    tx.execute(
        "DELETE FROM sync_video_local_state WHERE key = ?1 AND code = 'BROKEN_NO_SOURCE'",
        params![key],
    )?;
    tx.commit()?;
    Ok(CommitOutcome::Committed(CommitReport {
        parts: parts.len(),
        total,
    }))
}

pub fn add_part(
    conn: &Connection,
    video_id: i64,
    part_no: i64,
    channel_id: i64,
    message_id: i32,
    byte_start: i64,
    byte_len: i64,
) -> Result<()> {
    let Some(key) = key_of(conn, video_id)? else {
        anyhow::bail!("视频 {video_id} 没有本机行，不能登记分片");
    };
    let now = now_ms();
    conn.execute(
        "INSERT INTO sync_video_part
            (key, part_no, channel_id, message_id, byte_start, byte_len, dev)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6,
                 (SELECT value FROM settings WHERE key = 'device.id'))
         ON CONFLICT(key, part_no) DO UPDATE SET
            channel_id = excluded.channel_id,
            message_id = excluded.message_id,
            byte_start = excluded.byte_start,
            byte_len   = excluded.byte_len",
        params![key, part_no, channel_id, message_id, byte_start, byte_len],
    )?;
    conn.execute(
        "UPDATE sync_video_local SET status = 'ok', updated_at = ?2 WHERE id = ?1",
        params![video_id, now],
    )?;
    // 有了主分片就不再是 BROKEN（重传/修复成功后角标要消失）。
    conn.execute(
        "DELETE FROM sync_video_local_state WHERE key = ?1 AND code = 'BROKEN_NO_SOURCE'",
        params![key],
    )?;
    Ok(())
}

pub fn add_backup_part(
    conn: &Connection,
    video_id: i64,
    copy_no: i64,
    part_no: i64,
    channel_id: i64,
    message_id: i32,
    byte_start: i64,
    byte_len: i64,
) -> Result<()> {
    if copy_no <= 0 {
        return add_part(conn, video_id, part_no, channel_id, message_id, byte_start, byte_len);
    }
    let Some(key) = key_of(conn, video_id)? else {
        anyhow::bail!("视频 {video_id} 没有本机行，不能登记备份分片");
    };
    add_backup_part_by_key(
        conn,
        &key,
        copy_no,
        part_no,
        channel_id,
        message_id,
        byte_start,
        byte_len,
    )
}

/// 按 key 登记一份备份副本（同步投影用：远端 op 只带 key，不带本机 id）。
pub fn add_backup_part_by_key(
    conn: &Connection,
    key: &str,
    copy_no: i64,
    part_no: i64,
    channel_id: i64,
    message_id: i32,
    byte_start: i64,
    byte_len: i64,
) -> Result<()> {
    if copy_no <= 0 || part_no < 0 || message_id <= 0 || byte_len <= 0 || channel_id == 0 {
        // 结构上不可能用的备份行直接不收（和主分片同一套字段门禁）。
        return Ok(());
    }
    // P02 残余 / VSYNC-17：备份的唯一身份是 (key, part_no, channel_id, message_id,
    // byte_start, byte_len)，不是 copy_no。两端并发备份可能都选了 copy 1；
    // 同一条消息重复送达（bpart 重放/多路径投影）直接幂等返回，不能产生第二行。
    let already: Option<i64> = conn
        .query_row(
            "SELECT copy_no FROM sync_video_part_backup
              WHERE key = ?1 AND part_no = ?2 AND channel_id = ?3 AND message_id = ?4
                AND byte_start = ?5 AND byte_len = ?6
              LIMIT 1",
            params![key, part_no, channel_id, message_id, byte_start, byte_len],
            |row| row.get(0),
        )
        .optional()?;
    if already.is_some() {
        // 消息身份相同：即使 copy_no 因并发不同，也保留已有行，避免同一消息占多份。
        return Ok(());
    }
    // 规范：**备份必须来自不同消息**。
    // 同一条消息既当主分片又当备份（实测有这种行：copy 1 和主分片都是 msg 1339）
    // 等于零冗余 —— 主消息一坏它跟着坏，却让"有备份"的假象掩盖了真实的单点。
    let same_message_on_primary: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sync_video_part
          WHERE key = ?1 AND channel_id = ?2 AND message_id = ?3",
        params![key, channel_id, message_id],
        |row| row.get(0),
    )?;
    if same_message_on_primary > 0 {
        eprintln!(
            "wenman: 跳过自我备份 key={key} part={part_no} copy={copy_no}（与主分片同一条消息 msg={message_id}）"
        );
        return Ok(());
    }
    // 同一 (key, copy_no, part_no) 已被另一条消息占用（跨端并发备份都选了 copy 1）：
    // 不覆盖先到的副本（覆盖会让先到消息失联），给新来的这份分配下一个空 copy_no。
    let occupied: Option<i64> = conn
        .query_row(
            "SELECT message_id FROM sync_video_part_backup
              WHERE key = ?1 AND copy_no = ?2 AND part_no = ?3",
            params![key, copy_no, part_no],
            |row| row.get(0),
        )
        .optional()?;
    let target_copy = match occupied {
        Some(existing_message) if existing_message != message_id as i64 => {
            conn.query_row(
                "SELECT COALESCE(MAX(copy_no), 0) + 1 FROM sync_video_part_backup WHERE key = ?1",
                [key],
                |row| row.get::<_, i64>(0),
            )?
        }
        _ => copy_no,
    };
    conn.execute(
        "INSERT INTO sync_video_part_backup
            (key, part_no, copy_no, channel_id, message_id, byte_start, byte_len)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(key, copy_no, part_no) DO UPDATE SET
            channel_id = excluded.channel_id,
            message_id = excluded.message_id,
            byte_start = excluded.byte_start,
            byte_len   = excluded.byte_len",
        params![key, part_no, target_copy, channel_id, message_id, byte_start, byte_len],
    )?;
    Ok(())
}

/// bpart 接收端 LWW 的版本号（确定性全序）。
///
/// 比较优先级：`order`（发送端 payload.order；缺失时由调用方退回 authored_at/段 order）
/// 大者新；`order` 相同看 `dev`（字典序大者优先）；再相同按消息身份
/// `(message_id, channel_id, byte_start, byte_len)` 定序。这样同一组 `bpart` 在任何
/// 到达顺序下都会得到同一份 `copy_no -> 消息` 映射。
fn backup_version_key(
    order: i64,
    dev: &str,
    message_id: i64,
    channel_id: i64,
    byte_start: i64,
    byte_len: i64,
) -> (i64, String, i64, i64, i64, i64) {
    (
        order,
        dev.to_string(),
        message_id,
        channel_id,
        byte_start,
        byte_len,
    )
}

#[derive(Debug, Clone)]
struct BackupSlotRow {
    copy_no: i64,
    order: i64,
    dev: String,
    want_copy: Option<i64>,
    message_id: i64,
    channel_id: i64,
    byte_start: i64,
    byte_len: i64,
}

impl BackupSlotRow {
    /// 本地/老数据（没有 order/dev 元数据）：不参与重排，保留它先到的槽位。
    fn is_pinned(&self) -> bool {
        self.order <= 0 && self.dev.is_empty()
    }

    fn version_key(&self) -> (i64, String, i64, i64, i64, i64) {
        backup_version_key(
            self.order,
            &self.dev,
            self.message_id,
            self.channel_id,
            self.byte_start,
            self.byte_len,
        )
    }
}

/// 按 LWW 版本重排某个 `(key, part_no)` 下的备份槽位（确定性合并）。
///
/// - 没有版本元数据的本地/老行固定在原 `copy_no`（本地备份优先，不被远端顶走）；
/// - 有版本的行按 `(order, dev, 消息身份)` 从高到低依次挑槽：优先挑自己请求的
///   `want_copy`，被占用时拿最小的空槽；**任何消息都不会被丢掉**，只是换一个
///   `copy_no`。到达顺序不同也得到同一份结果。
fn rerank_backup_slots(conn: &Connection, key: &str, part_no: i64) -> Result<()> {
    use std::collections::BTreeSet;

    let rows: Vec<BackupSlotRow> = {
        let mut statement = conn.prepare(
            "SELECT copy_no, COALESCE(\"order\", 0), COALESCE(dev, ''), want_copy,
                    message_id, COALESCE(channel_id, 0), byte_start, byte_len
               FROM sync_video_part_backup
              WHERE key = ?1 AND part_no = ?2
              ORDER BY copy_no",
        )?;
        let mapped = statement.query_map(params![key, part_no], |row| {
            Ok(BackupSlotRow {
                copy_no: row.get(0)?,
                order: row.get(1)?,
                dev: row.get(2)?,
                want_copy: row.get(3)?,
                message_id: row.get(4)?,
                channel_id: row.get(5)?,
                byte_start: row.get(6)?,
                byte_len: row.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for row in mapped {
            out.push(row?);
        }
        out
    };

    let mut used: BTreeSet<i64> = rows
        .iter()
        .filter(|row| row.is_pinned())
        .map(|row| row.copy_no)
        .collect();
    let mut movable: Vec<BackupSlotRow> =
        rows.iter().filter(|row| !row.is_pinned()).cloned().collect();
    movable.sort_by(|left, right| right.version_key().cmp(&left.version_key()));

    let mut changes: Vec<(i64, i64)> = Vec::new();
    for row in &movable {
        let target = match row.want_copy.filter(|value| *value > 0) {
            Some(slot) if !used.contains(&slot) => slot,
            _ => {
                let mut slot = 1i64;
                while used.contains(&slot) {
                    slot += 1;
                }
                slot
            }
        };
        used.insert(target);
        if target != row.copy_no {
            changes.push((row.copy_no, target));
        }
    }
    if changes.is_empty() {
        return Ok(());
    }
    // 两阶段改主键，避免两个槽位互换时撞 `(key, copy_no, part_no)` 主键。
    for (old, new) in &changes {
        conn.execute(
            "UPDATE sync_video_part_backup SET copy_no = ?3
              WHERE key = ?1 AND part_no = ?2 AND copy_no = ?4",
            params![key, part_no, -new, old],
        )?;
    }
    for (_, new) in &changes {
        conn.execute(
            "UPDATE sync_video_part_backup SET copy_no = ?3
              WHERE key = ?1 AND part_no = ?2 AND copy_no = ?4",
            params![key, part_no, new, -new],
        )?;
    }
    Ok(())
}

/// 接收端 `bpart` 的 LWW / 确定性合并落库（P01 / VSYNC-17）。
///
/// 与本地写点路径 [`add_backup_part_by_key`] 的区别：
/// - 身份（`key, part_no, channel_id, message_id, byte_start, byte_len`）相同：
///   只把版本号抬到 `max(旧, 新)`，不新增行、不换 `copy_no`；
/// - 不同消息抢同一个 `copy_no`：按 `(order, dev, 消息身份)` 排序，高版本先挑；
///   抢不到请求槽位的行放到最小空槽，**两份都保留**（不覆盖先到消息、不丢备份）；
/// - 没有版本元数据的本地/老行（`order <= 0` 且 `dev` 为空）钉在原槽位，
///   远端 `bpart` 不会把它们顶走（本地备份优先级）。
/// - 同一组 bpart 无论以什么顺序到达，最终 `copy_no -> 消息` 映射一致。
pub fn add_backup_part_lww(
    conn: &Connection,
    key: &str,
    copy_no: i64,
    part_no: i64,
    channel_id: i64,
    message_id: i32,
    byte_start: i64,
    byte_len: i64,
    dev: &str,
    order: i64,
) -> Result<()> {
    ensure_backup_lww_columns(conn)?;
    if copy_no <= 0 || part_no < 0 || message_id <= 0 || byte_len <= 0 || channel_id == 0 {
        // 结构上不可能用的备份行直接不收（和主分片同一套字段门禁）。
        return Ok(());
    }
    let dev = dev.trim();
    let order = order.max(0);
    // ① 同一消息身份重复送达（bpart 重放 / 本机写点回放 / 多路径投影）：
    //    幂等，只按 LWW 抬 order/dev，不产生第二行。
    let existing: Option<(i64, i64, String, Option<i64>)> = conn
        .query_row(
            "SELECT copy_no, COALESCE(\"order\", 0), COALESCE(dev, ''), want_copy
               FROM sync_video_part_backup
              WHERE key = ?1 AND part_no = ?2 AND channel_id = ?3 AND message_id = ?4
                AND byte_start = ?5 AND byte_len = ?6
              LIMIT 1",
            params![key, part_no, channel_id, message_id, byte_start, byte_len],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    if let Some((current_copy, old_order, old_dev, old_want)) = existing {
        let pinned = old_order <= 0 && old_dev.is_empty();
        let (new_order, new_dev) = if order > old_order {
            (order, dev.to_string())
        } else if order == old_order && dev > old_dev.as_str() {
            (order, dev.to_string())
        } else {
            (old_order, old_dev)
        };
        // 本地行第一次拿到 LWW 元数据时，把它当前槽位当成“请求槽位”，
        // 这样自回放不会把本机登记好的 copy_no 挪走。
        let want = if pinned {
            Some(current_copy)
        } else {
            old_want.or(Some(copy_no))
        };
        conn.execute(
            "UPDATE sync_video_part_backup
                SET \"order\" = ?3, dev = ?4, want_copy = ?5
              WHERE key = ?1 AND part_no = ?2 AND copy_no = ?6",
            params![key, part_no, new_order, new_dev, want, current_copy],
        )?;
        rerank_backup_slots(conn, key, part_no)?;
        return Ok(());
    }
    // 规范：**备份必须来自不同消息**。
    // 同一条消息既当主分片又当备份（实测有这种行：copy 1 和主分片都是 msg 1339）
    // 等于零冗余 —— 主消息一坏它跟着坏，却让"有备份"的假象掩盖了真实的单点。
    let same_message_on_primary: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sync_video_part
          WHERE key = ?1 AND channel_id = ?2 AND message_id = ?3",
        params![key, channel_id, message_id],
        |row| row.get(0),
    )?;
    if same_message_on_primary > 0 {
        eprintln!(
            "wenman: 跳过自我备份 key={key} part={part_no} copy={copy_no}（与主分片同一条消息 msg={message_id}）"
        );
        return Ok(());
    }
    // ② 先落到一个空槽（保证不覆盖任何已存在消息），再由 `rerank_backup_slots`
    //    按版本号重排成确定性的 copy_no。
    let temp_copy: i64 = conn.query_row(
        "SELECT COALESCE(MAX(copy_no), 0) + 1 FROM sync_video_part_backup WHERE key = ?1",
        [key],
        |row| row.get(0),
    )?;
    conn.execute(
        "INSERT INTO sync_video_part_backup
            (key, part_no, copy_no, channel_id, message_id, byte_start, byte_len,
             \"order\", dev, want_copy)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            key,
            part_no,
            temp_copy,
            channel_id,
            message_id,
            byte_start,
            byte_len,
            order,
            dev,
            Some(copy_no),
        ],
    )?;
    rerank_backup_slots(conn, key, part_no)?;
    Ok(())
}

/// 把一份备份副本（copy_no）整份扶正为主副本，原主副本降级回备份。
///
/// 用于 repair 命中同内容去重时：上传实际上只登记了备份副本，主分片仍然指向
/// 已经失效的旧消息。扶正后返回**新的主分片行**（按 part_no 排序），调用方
/// 负责发 `part` op 与清播放缓存。
pub fn promote_backup_copy(
    conn: &Connection,
    video_id: i64,
    copy_no: i64,
) -> Result<Vec<VideoPartRow>> {
    if copy_no <= 0 {
        return Ok(Vec::new());
    }
    let Some(key) = key_of(conn, video_id)? else {
        return Ok(Vec::new());
    };
    let part_nos: Vec<i64> = {
        let mut statement = conn.prepare(
            "SELECT part_no FROM sync_video_part_backup
              WHERE key = ?1 AND copy_no = ?2 ORDER BY part_no",
        )?;
        let rows = statement.query_map(params![key, copy_no], |row| row.get::<_, i64>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        out
    };
    let mut promoted = Vec::new();
    for part_no in part_nos {
        if promote_part_backup(conn, &key, part_no, copy_no)? {
            promoted.push(part_no);
        }
    }
    if promoted.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for part_no in promoted {
        if let Some(row) = conn
            .query_row(
                "SELECT part_no, COALESCE(channel_id, 0), message_id, byte_start, byte_len
                   FROM sync_video_part WHERE key = ?1 AND part_no = ?2",
                params![key, part_no],
                |row| {
                    let message_id: i64 = row.get(2)?;
                    Ok(VideoPartRow {
                        part_no: row.get(0)?,
                        copy_no: 0,
                        channel_id: row.get(1)?,
                        message_id: i32::try_from(message_id).unwrap_or(0),
                        byte_start: row.get(3)?,
                        byte_len: row.get(4)?,
                    })
                },
            )
            .optional()?
        {
            out.push(row);
        }
    }
    Ok(out)
}

pub fn replace_parts(
    conn: &Connection,
    video_id: i64,
    parts: &[(i64, i64, i32, i64, i64)],
) -> Result<()> {
    if let Some(key) = key_of(conn, video_id)? {
        conn.execute("DELETE FROM sync_video_part WHERE key = ?1", params![key])?;
        conn.execute(
            "DELETE FROM sync_video_part_backup WHERE key = ?1",
            params![key],
        )?;
    }
    for (part_no, channel_id, message_id, byte_start, byte_len) in parts {
        add_part(
            conn,
            video_id,
            *part_no,
            *channel_id,
            *message_id,
            *byte_start,
            *byte_len,
        )?;
    }
    Ok(())
}

pub fn set_progress_at(
    conn: &Connection,
    video_id: i64,
    position_ms: i64,
    updated_at_ms: i64,
) -> Result<()> {
    let Some(key) = key_of(conn, video_id)? else {
        return Ok(());
    };
    let dev: String = conn
        .query_row("SELECT value FROM settings WHERE key = 'device.id'", [], |row| row.get(0))
        .optional()?
        .unwrap_or_else(|| "local".to_string());
    let next_order: i64 = conn.query_row(
        r#"SELECT COALESCE(MAX("order"), 0) + 1 FROM sync_video_play WHERE key = ?1"#,
        [&key],
        |row| row.get(0),
    )?;
    conn.execute(
        r#"INSERT INTO sync_video_play (key, dev, pos_ms, "order")
           VALUES (?1, ?2, ?3, ?4)
           ON CONFLICT(key, dev) DO UPDATE SET
               pos_ms = excluded.pos_ms,
               "order" = excluded."order"
            WHERE excluded."order" >= sync_video_play."order""#,
        params![key, dev, position_ms.max(0), next_order],
    )?;
    // v5.2：同时写共享活动表的续播位置（单视频一条，不再按设备）。
    set_video_activity_progress(
        conn,
        video_id,
        position_ms,
        if updated_at_ms > 0 { updated_at_ms } else { now_ms() },
    )?;
    Ok(())
}

pub fn set_progress(conn: &Connection, video_id: i64, position_ms: i64) -> Result<()> {
    set_progress_at(conn, video_id, position_ms, now_ms())
}

pub fn soft_delete(conn: &Connection, video_id: i64) -> Result<()> {
    let now = now_ms();
    conn.execute(
        "UPDATE sync_video_local SET status = 'deleted', updated_at = ?2 WHERE id = ?1",
        params![video_id, now],
    )?;
    // sync_video.deleted 由投影层（del op / 本地写点）负责；本机软删只改本机状态，
    // 否则 undel 会因为投影还标着 deleted 而拒绝恢复。
    let _ = now;
    Ok(())
}

pub fn restore(conn: &Connection, video_id: i64) -> Result<bool> {
    let changed = conn.execute(
        "UPDATE sync_video_local SET status = 'ok', updated_at = ?2
          WHERE id = ?1 AND status = 'deleted'",
        params![video_id, now_ms()],
    )?;
    Ok(changed > 0)
}

pub fn hard_delete(conn: &Connection, video_id: i64) -> Result<()> {
    if let Some(key) = key_of(conn, video_id)? {
        conn.execute("DELETE FROM sync_video_part WHERE key = ?1", params![key])?;
        conn.execute(
            "DELETE FROM sync_video_part_backup WHERE key = ?1",
            params![key],
        )?;
        conn.execute("DELETE FROM sync_video_play WHERE key = ?1", params![key])?;
        conn.execute("DELETE FROM sync_video_views WHERE key = ?1", params![key])?;
        conn.execute("DELETE FROM sync_video_local_state WHERE key = ?1", params![key])?;
    }
    conn.execute("DELETE FROM sync_video_local WHERE id = ?1", params![video_id])?;
    Ok(())
}

pub fn set_state(conn: &Connection, video_id: i64, code: &str, detail: &str) -> Result<()> {
    let Some(key) = key_of(conn, video_id)? else {
        return Ok(());
    };
    conn.execute(
        "INSERT INTO sync_video_local_state (key, code, detail, noted_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(key) DO UPDATE SET
             code = excluded.code,
             detail = excluded.detail,
             noted_at = excluded.noted_at",
        params![key, code, detail, now_ms()],
    )?;
    Ok(())
}

pub fn clear_state(conn: &Connection, video_id: i64) -> Result<usize> {
    let Some(key) = key_of(conn, video_id)? else {
        return Ok(0);
    };
    Ok(conn.execute(
        "DELETE FROM sync_video_local_state WHERE key = ?1",
        params![key],
    )?)
}

/// 按业务键清标记（同步投影里拿到的是 key，没有本地 id）。
pub fn clear_state_by_key(conn: &Connection, key: &str) -> Result<usize> {
    Ok(conn.execute(
        "DELETE FROM sync_video_local_state WHERE key = ?1",
        params![key],
    )?)
}

pub fn set_sync_message(conn: &Connection, video_id: i64, kind: &str, message_id: i64) -> Result<()> {
    let Some(key) = key_of(conn, video_id)? else {
        return Ok(());
    };
    if !is_doc_key(&key) {
        return Ok(());
    }
    ensure_sync_row(conn, &key)?;
    let column = match kind {
        "state" => "state_msg",
        "cover" => "cover_msg",
        _ => anyhow::bail!("未知的同步消息类型：{kind}"),
    };
    conn.execute(
        &format!("UPDATE sync_video SET {column} = ?2, updated_at = ?3 WHERE key = ?1"),
        params![key, message_id, now_ms()],
    )?;
    Ok(())
}

pub fn set_views(conn: &Connection, video_id: i64, local: i64, total: i64) -> Result<()> {
    conn.execute(
        "UPDATE sync_video_local SET views_local = ?2, updated_at = ?3 WHERE id = ?1",
        params![video_id, local.max(0), now_ms()],
    )?;
    if total > 0 {
        if let Some(key) = key_of(conn, video_id)? {
            if is_doc_key(&key) {
                let device_sum: i64 = conn.query_row(
                    "SELECT COALESCE(SUM(n), 0) FROM sync_video_views WHERE key = ?1",
                    [&key],
                    |row| row.get(0),
                )?;
                conn.execute(
                    "UPDATE sync_video SET views_base = MAX(0, ?2 - ?3) WHERE key = ?1",
                    params![key, total, device_sum],
                )?;
            }
        }
    }
    Ok(())
}

pub fn bump_views(conn: &Connection, video_id: i64) -> Result<i64> {
    // 只累加“本机观看数”：v4 的跨设备计数由 iew+ op（shadow/local_write）维护，
    // 这里再写一次 sync_video_views 会双计。
    conn.execute(
        "UPDATE sync_video_local SET views_local = views_local + 1, updated_at = ?2 WHERE id = ?1",
        params![video_id, now_ms()],
    )?;
    Ok(conn.query_row(
        "SELECT views_local FROM sync_video_local WHERE id = ?1",
        [video_id],
        |row| row.get(0),
    )?)
}

/// v5.2 共享视频活动行（一个视频一条；全设备共同使用）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VideoActivityRow {
    pub key: String,
    pub views_total: i64,
    pub last_played_at: i64,
    pub position_ms: i64,
    pub position_updated_at: i64,
    pub pinned: bool,
    pub hidden: bool,
    pub updated_at: i64,
}

fn row_to_activity(row: &rusqlite::Row<'_>) -> rusqlite::Result<VideoActivityRow> {
    Ok(VideoActivityRow {
        key: row.get(0)?,
        views_total: row.get(1)?,
        last_played_at: row.get(2)?,
        position_ms: row.get(3)?,
        position_updated_at: row.get(4)?,
        pinned: row.get::<_, i64>(5)? != 0,
        hidden: row.get::<_, i64>(6)? != 0,
        updated_at: row.get(7)?,
    })
}

pub fn video_activity_for_key(
    conn: &Connection,
    key: &str,
) -> Result<Option<VideoActivityRow>> {
    Ok(conn
        .query_row(
            "SELECT key, views_total, last_played_at, position_ms, position_updated_at,
                    pinned, hidden, updated_at
               FROM sync_v5_video_activity WHERE key = ?1",
            [key],
            row_to_activity,
        )
        .optional()?)
}

pub fn list_video_activity(conn: &Connection) -> Result<Vec<VideoActivityRow>> {
    let mut statement = conn.prepare(
        "SELECT key, views_total, last_played_at, position_ms, position_updated_at,
                pinned, hidden, updated_at
           FROM sync_v5_video_activity ORDER BY key",
    )?;
    let rows = statement.query_map([], row_to_activity)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn upsert_video_activity(conn: &Connection, activity: &VideoActivityRow) -> Result<()> {
    conn.execute(
        "INSERT INTO sync_v5_video_activity
            (key, views_total, last_played_at, position_ms, position_updated_at,
             pinned, hidden, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(key) DO UPDATE SET
             views_total = excluded.views_total,
             last_played_at = excluded.last_played_at,
             position_ms = excluded.position_ms,
             position_updated_at = excluded.position_updated_at,
             pinned = excluded.pinned,
             hidden = excluded.hidden,
             updated_at = excluded.updated_at",
        params![
            activity.key,
            activity.views_total.max(0),
            activity.last_played_at.max(0),
            activity.position_ms.max(0),
            activity.position_updated_at.max(0),
            activity.pinned as i64,
            activity.hidden as i64,
            activity.updated_at.max(0),
        ],
    )?;
    Ok(())
}

pub fn delete_video_activity(conn: &Connection, key: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM sync_v5_video_activity WHERE key = ?1",
        [key],
    )?;
    Ok(())
}

/// 首次为某条视频生成共享活动行：从旧 v4 字段播种（只在本表尚无行时执行）。
///
/// 观看数 = `views_base + SUM(sync_video_views.n)`；续播 = 旧播放表最新一条；
/// 最近播放、置顶/隐藏取本机旧值；时间戳取旧值中可见的最大时间，绝不写成“刚刚”。
pub fn seed_video_activity(
    conn: &Connection,
    key: &str,
) -> Result<Option<VideoActivityRow>> {
    if let Some(existing) = video_activity_for_key(conn, key)? {
        return Ok(Some(existing));
    }
    let legacy: Option<(i64, i64, i64, i64, i64, i64)> = conn
        .query_row(
            "SELECT
                CASE WHEN s.key IS NULL
                     THEN COALESCE(l.views_local, 0)
                     ELSE COALESCE(s.views_base, 0)
                          + COALESCE((SELECT SUM(w.n) FROM sync_video_views w WHERE w.key = l.key), 0)
                END,
                COALESCE(l.last_played_at, 0),
                COALESCE((SELECT pos_ms FROM sync_video_play p
                           WHERE p.key = l.key ORDER BY p.\"order\" DESC LIMIT 1),
                         s.play_base_ms, 0),
                COALESCE(l.pinned, 0),
                COALESCE(l.hidden, 0),
                MAX(COALESCE(l.updated_at, 0), COALESCE(l.last_played_at, 0))
              FROM sync_video_local l
              LEFT JOIN sync_video s ON s.key = l.key
             WHERE l.key = ?1",
            [key],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((views, last_played, position, pinned, hidden, updated)) = legacy else {
        return Ok(None);
    };
    let activity = VideoActivityRow {
        key: key.to_string(),
        views_total: views.max(0),
        last_played_at: last_played.max(0),
        position_ms: position.max(0),
        // 旧表没有进度更新时间：用最近播放时间做迁移时间；没有播放时间则保持 0，
        // 让后续能由任意一台真实设备的新进度覆盖。
        position_updated_at: last_played.max(0),
        pinned: pinned != 0,
        hidden: hidden != 0,
        updated_at: updated.max(0),
    };
    upsert_video_activity(conn, &activity)?;
    Ok(Some(activity))
}

pub fn ensure_video_activity(
    conn: &Connection,
    key: &str,
) -> Result<Option<VideoActivityRow>> {
    seed_video_activity(conn, key)
}

/// 记一次播放开始：共享观看数 +1、最近播放更新为 `at_ms`。
pub fn bump_video_activity_view(
    conn: &Connection,
    video_id: i64,
    at_ms: i64,
) -> Result<Option<VideoActivityRow>> {
    let Some(key) = key_of(conn, video_id)? else {
        return Ok(None);
    };
    let Some(mut activity) = seed_video_activity(conn, &key)? else {
        return Ok(None);
    };
    let at = at_ms.max(0);
    activity.views_total = activity.views_total.saturating_add(1);
    activity.last_played_at = activity.last_played_at.max(at);
    activity.updated_at = activity.updated_at.max(at);
    upsert_video_activity(conn, &activity)?;
    Ok(Some(activity))
}

/// 保存共享续播位置。`at_ms` 比旧进度时间更早时仍更新本地位置，但时间戳不倒退；
/// 同步层会按时间戳做 LWW。
pub fn set_video_activity_progress(
    conn: &Connection,
    video_id: i64,
    position_ms: i64,
    at_ms: i64,
) -> Result<Option<VideoActivityRow>> {
    let Some(key) = key_of(conn, video_id)? else {
        return Ok(None);
    };
    let Some(mut activity) = seed_video_activity(conn, &key)? else {
        return Ok(None);
    };
    let at = at_ms.max(0);
    activity.position_ms = position_ms.max(0);
    activity.position_updated_at = activity.position_updated_at.max(at);
    if activity.position_updated_at == 0 {
        activity.position_updated_at = at;
    }
    // 进度回写也算最近一次播放活动（iOS 旧路径只在进度回写时更新 last_played_at）。
    activity.last_played_at = activity.last_played_at.max(at);
    activity.updated_at = activity.updated_at.max(at);
    upsert_video_activity(conn, &activity)?;
    Ok(Some(activity))
}

/// 更新共享置顶/隐藏。`None` 表示该项不动。`at_ms` 用于让本次修改压过旧时间戳。
pub fn set_video_activity_flags(
    conn: &Connection,
    video_ids: &[i64],
    pinned: Option<bool>,
    hidden: Option<bool>,
    at_ms: i64,
) -> Result<usize> {
    let mut changed = 0usize;
    for video_id in video_ids {
        let Some(key) = key_of(conn, *video_id)? else {
            continue;
        };
        let Some(mut activity) = seed_video_activity(conn, &key)? else {
            continue;
        };
        if let Some(value) = pinned {
            activity.pinned = value;
        }
        if let Some(value) = hidden {
            activity.hidden = value;
        }
        let at = at_ms.max(0);
        activity.updated_at = activity.updated_at.max(at);
        if activity.position_updated_at > 0 {
            activity.updated_at = activity.updated_at.max(activity.position_updated_at);
        }
        upsert_video_activity(conn, &activity)?;
        changed += 1;
    }
    Ok(changed)
}

pub fn mark_tombstone(conn: &Connection, source_path: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO sync_video_local_tombstone (source_path, deleted_at) VALUES (?1, ?2)
         ON CONFLICT(source_path) DO UPDATE SET deleted_at = excluded.deleted_at",
        params![source_path, now_ms()],
    )?;
    Ok(())
}

pub fn copy_stats(conn: &Connection, from_id: i64, to_id: i64) -> Result<()> {
    let now = now_ms();
    conn.execute(
        "UPDATE sync_video_local
            SET views_local = (SELECT views_local FROM sync_video_local WHERE id = ?1),
                cover_path = COALESCE(cover_path, (SELECT cover_path FROM sync_video_local WHERE id = ?1)),
                duration_ms = CASE WHEN duration_ms > 0 THEN duration_ms
                                   ELSE (SELECT duration_ms FROM sync_video_local WHERE id = ?1) END,
                width = COALESCE(width, (SELECT width FROM sync_video_local WHERE id = ?1)),
                height = COALESCE(height, (SELECT height FROM sync_video_local WHERE id = ?1)),
                created_at = (SELECT created_at FROM sync_video_local WHERE id = ?1),
                last_played_at = (SELECT last_played_at FROM sync_video_local WHERE id = ?1),
                pinned = (SELECT pinned FROM sync_video_local WHERE id = ?1),
                hidden = (SELECT hidden FROM sync_video_local WHERE id = ?1),
                updated_at = ?3
          WHERE id = ?2",
        params![from_id, to_id, now],
    )?;
    let position: Option<i64> = conn
        .query_row(
            "SELECT pos_ms FROM sync_video_play WHERE key = (SELECT key FROM sync_video_local WHERE id = ?1)
              ORDER BY \"order\" DESC LIMIT 1",
            [from_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(position) = position {
        set_progress(conn, to_id, position)?;
    }
    Ok(())
}

/// 启动裁剪（只清理确定没用的中间态）。
pub fn prune(conn: &Connection) -> Result<()> {
    conn.execute("DELETE FROM sync_video_part WHERE byte_len <= 0", [])?;
    // P02 / VING-14 / VSYNC-17：备份副本里字段非法的行、以及所属 key 已经不存在
    // 的孤儿行一并裁掉；正常备份（含删除后 7 天撤销窗口内）保持不动。
    conn.execute("DELETE FROM sync_video_part_backup WHERE byte_len <= 0 OR message_id <= 0 OR copy_no <= 0", [])?;
    conn.execute(
        "DELETE FROM sync_video_part_backup
          WHERE key NOT IN (SELECT key FROM sync_video)
             OR (key, part_no, channel_id, message_id, byte_start, byte_len) IN (
                 SELECT key, part_no, channel_id, message_id, byte_start, byte_len
                   FROM sync_video_part)",
        [],
    )?;
    // P02 / VING-09：已完成/已取消的上传任务只留最近 7 天（store.rs 的注释承诺）。
    let cutoff = now_ms().saturating_sub(7 * 24 * 60 * 60 * 1000);
    conn.execute(
        "DELETE FROM upload_tasks
          WHERE state IN ('done', 'canceled')
            AND COALESCE(updated_at, created_at, 0) < ?1",
        params![cutoff],
    )?;
    conn.execute(
        "DELETE FROM sync_video_local
          WHERE key LIKE 'local#%' AND COALESCE(size_bytes, 0) <= 0
            AND NOT EXISTS (SELECT 1 FROM sync_video_part p WHERE p.key = sync_video_local.key)",
        [],
    )?;
    conn.execute(
        "DELETE FROM sync_video_local_state
          WHERE NOT EXISTS (SELECT 1 FROM sync_video_local l WHERE l.key = sync_video_local_state.key)",
        [],
    )?;
    conn.execute(
        "DELETE FROM sync_video_play
          WHERE NOT EXISTS (SELECT 1 FROM sync_video_local l WHERE l.key = sync_video_play.key)",
        [],
    )?;
    conn.execute(
        "DELETE FROM sync_video_views
          WHERE NOT EXISTS (SELECT 1 FROM sync_video_local l WHERE l.key = sync_video_views.key)",
        [],
    )?;
    // P02 / VING-15：doc:/msg: 墓碑是“旧消息不可复活”的证据，体量小，不能按条数
    // 裁掉（裁掉后旧频道消息会被扫描重新登记）；只裁来源路径墓碑，保留最新 2000 条。
    conn.execute(
        "DELETE FROM sync_video_local_tombstone
          WHERE source_path NOT LIKE 'doc:%' AND source_path NOT LIKE 'msg:%'
            AND source_path IN (
                SELECT source_path FROM sync_video_local_tombstone
                 WHERE source_path NOT LIKE 'doc:%' AND source_path NOT LIKE 'msg:%'
                 ORDER BY deleted_at DESC LIMIT -1 OFFSET 2000)",
        [],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── 分片集规范（commit_parts 的不变式）──────────────────────────────

    fn db_with_video(tag: &str, size: i64) -> (tempfile::TempDir, Connection, i64) {
        let dir = tempfile::tempdir().expect("临时目录");
        let conn = crate::store::open_db(&dir.path().join(format!("{tag}.db"))).expect("开库");
        let id = crate::store::insert_video_item(&conn, "分片集", size, None).expect("插行");
        let _ = crate::store::set_video_doc_id(&conn, id, 1);
        (dir, conn, id)
    }

    fn specs(rows: &[(i64, i64)]) -> Vec<PartSpec> {
        rows.iter()
            .enumerate()
            .map(|(index, (len, message))| PartSpec::new(index as i64, -1001, *message as i32, *len))
            .collect()
    }

    #[test]
    fn commit_parts_derives_offsets_and_replaces_atomically() {
        let (_dir, conn, id) = db_with_video("commit-ok", 3000);
        let key = key_of(&conn, id).expect("key").expect("有 key");
        let outcome = commit_parts(&conn, &key, 3000, &specs(&[(1000, 700), (2000, 701)]))
            .expect("提交");
        match outcome {
            CommitOutcome::Committed(report) => {
                assert_eq!(report.parts, 2);
                assert_eq!(report.total, 3000);
            }
            other => panic!("应当提交成功：{other:?}"),
        }
        let rows = crate::store::video_parts(&conn, id).expect("读回");
        let spans: Vec<(i64, i64)> = rows.iter().map(|p| (p.byte_start, p.byte_len)).collect();
        assert_eq!(spans, vec![(0, 1000), (1000, 2000)], "byte_start 由系统派生");

        // 再提交一次更短的集：旧集必须被整体替换，不留残余。
        let outcome = commit_parts(&conn, &key, 500, &specs(&[(500, 800)])).expect("再提交");
        assert!(matches!(outcome, CommitOutcome::Committed(_)));
        let rows = crate::store::video_parts(&conn, id).expect("读回");
        assert_eq!(rows.len(), 1, "整集替换，不留旧片");
        assert_eq!(rows[0].message_id, 800);
    }

    /// 自我备份没有意义：和主分片同一条消息的"备份"救不了任何东西，还会让人误以为有冗余。
    #[test]
    fn refuses_a_backup_that_points_at_the_primary_message() {
        let (_dir, conn, id) = db_with_video("self-backup", 1000);
        crate::store::add_video_part(&conn, id, 0, -1001, 700, 0, 1000).expect("主分片");
        // 同一条消息想登记成 copy 1 → 被拒
        crate::store::add_video_part_copy(&conn, id, 1, 0, -1001, 700, 0, 1000).expect("调用成功但不落库");
        let rows = backup_parts(&conn, id).expect("读备份");
        assert!(rows.is_empty(), "自我备份不该落库：{rows:?}");
        // 换一条真正不同的消息 → 正常登记
        crate::store::add_video_part_copy(&conn, id, 1, 0, -1001, 701, 0, 1000).expect("登记备份");
        let rows = backup_parts(&conn, id).expect("读备份");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].message_id, 701);
    }

    #[test]
    fn commit_parts_rejects_empty_set() {
        let (_dir, conn, id) = db_with_video("commit-empty", 100);
        let key = key_of(&conn, id).expect("key").expect("有 key");
        let outcome = commit_parts(&conn, &key, 100, &[]).expect("提交");
        assert!(matches!(
            outcome,
            CommitOutcome::Rejected(PartSetError::Empty)
        ));
        assert!(crate::store::video_parts(&conn, id).expect("读回").is_empty());
    }

    #[test]
    fn commit_parts_rejects_non_sequential_part_numbers() {
        let (_dir, conn, id) = db_with_video("commit-seq", 200);
        let key = key_of(&conn, id).expect("key").expect("有 key");
        let bad = vec![PartSpec::new(0, -1001, 700, 100), PartSpec::new(2, -1001, 701, 100)];
        let outcome = commit_parts(&conn, &key, 200, &bad).expect("提交");
        match outcome {
            CommitOutcome::Rejected(PartSetError::NotSequential { expected, got }) => {
                assert_eq!((expected, got), (1, 2));
            }
            other => panic!("应当拒绝：{other:?}"),
        }
    }

    #[test]
    fn commit_parts_rejects_illegal_fields() {
        let (_dir, conn, id) = db_with_video("commit-fields", 100);
        let key = key_of(&conn, id).expect("key").expect("有 key");
        for (spec, field) in [
            (PartSpec::new(0, 0, 700, 100), "channel_id"),
            (PartSpec::new(0, -1001, 0, 100), "message_id"),
            (PartSpec::new(0, -1001, 700, 0), "byte_len"),
        ] {
            match commit_parts(&conn, &key, 100, &[spec]).expect("提交") {
                CommitOutcome::Rejected(PartSetError::BadField { field: got, .. }) => {
                    assert_eq!(got, field)
                }
                other => panic!("{field} 应当被拒绝：{other:?}"),
            }
        }
    }

    /// **size_bytes 由分片集派生**：外部传错也不影响落库，库里存的是 Σ byte_len。
    #[test]
    fn commit_parts_derives_size_from_the_set() {
        let (_dir, conn, id) = db_with_video("commit-derive", 999);
        let key = key_of(&conn, id).expect("key").expect("有 key");
        // 外部说 999，实际两片合计 2000 —— 以分片为准。
        let outcome = commit_parts(&conn, &key, 999, &specs(&[(1000, 700), (1000, 701)])).expect("提交");
        assert!(
            matches!(outcome, CommitOutcome::Committed(ref report) if report.total == 2000),
            "应当按 2000 提交：{outcome:?}"
        );
        let size: i64 = conn
            .query_row(
                "SELECT size_bytes FROM sync_video_local WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .expect("读 size");
        assert_eq!(size, 2000, "库里的 size_bytes 必须等于分片合计");
        let rows = crate::store::video_parts(&conn, id).expect("读回");
        assert_eq!(rows.len(), 2);
    }

    /// 只给阶段 17A 证据用：迁移一份真实快照（`WENMAN_MIGRATE_DB`），打印对账。
    /// 默认 ignore，避免在 CI/日常测试里碰真实数据。
    #[test]
    #[ignore]
    fn migrate_snapshot_file() {
        let path = std::env::var("WENMAN_MIGRATE_DB").expect("WENMAN_MIGRATE_DB");
        let conn = crate::store::open_db(std::path::Path::new(&path)).expect("打开快照");
        let counts = migration_counts(&conn).expect("对账");
        println!("MIGRATION_COUNTS={}", serde_json::to_string(&counts).unwrap());
        let wall = list(&conn).expect("列表");
        println!("WALL={}", wall.len());
        assert_eq!(counts.local_rows, 168);
        assert_eq!(counts.orphan_archived, 20);
        assert_eq!(wall.len(), 168);
        // 15E 回滚兼容：sync_video.doc_id 必须还能和归档 video_items 的旧值 JOIN 上
        // （951 的 19 位 id 在 SQLite 里是 i64，但两边必须逐字相等）。
        let legacy_join: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video s
                   JOIN video_items v ON v.doc_id = s.doc_id
                  WHERE s.deleted = 0 AND s.alias_of IS NULL
                    AND EXISTS (SELECT 1 FROM sync_video_part p WHERE p.key = s.key)",
                [],
                |row| row.get(0),
            )
            .expect("15E join");
        println!("LEGACY_JOIN={legacy_join}");
        assert_eq!(legacy_join, 168, "15E 回滚 JOIN 必须仍是 168");
    }

    #[test]
    fn v43_round_trips_local_rows_without_v3_tables() {
        let dir = tempfile::tempdir().expect("临时目录");
        let conn = crate::store::open_db(&dir.path().join("wenman.db")).expect("开库");
        let id = crate::store::insert_video_item(&conn, "本地视频", 1234, Some("E:/v/a.mp4"))
            .expect("插入");
        assert!(crate::store::get_video(&conn, id).expect("读").is_some());
        crate::store::add_video_part(&conn, id, 0, -1001, 42, 0, 1234).expect("分片");
        let row = crate::store::get_video(&conn, id).expect("读").expect("有行");
        assert_eq!(row.size_bytes, 1234);
        assert_eq!(row.status, "ok");
        assert_eq!(crate::store::video_parts(&conn, id).expect("分片").len(), 1);
        assert!(crate::store::video_key(&conn, id).expect("键").is_none(), "未上传没有 doc#");
        crate::store::set_video_doc_id(&conn, id, 9001).expect("绑 doc");
        assert_eq!(
            crate::store::video_key(&conn, id).expect("键").as_deref(),
            Some("doc#9001")
        );
        let row = crate::store::get_video(&conn, id).expect("读").expect("有行");
        assert_eq!(row.title, "本地视频");
        assert_eq!(crate::store::video_parts(&conn, id).expect("分片").len(), 1);
    }

    /// P02 / VING-09：7 天前的 done/canceled 上传任务被清掉，queued/failed 与近期完成保留。
    #[test]
    fn prune_removes_only_old_done_and_canceled_upload_tasks() {
        let (_dir, conn, _id) = db_with_video("prune-upload-tasks", 100);
        let now = crate::store::now_ms();
        let old = now - 8 * 24 * 60 * 60 * 1000;
        let recent = now - 1_000;
        for (title, state, updated) in [
            ("旧完成", "done", old),
            ("旧取消", "canceled", old),
            ("旧失败", "failed", old),
            ("旧排队", "queued", old),
            ("新完成", "done", recent),
        ] {
            conn.execute(
                "INSERT INTO upload_tasks
                    (kind, mode, source_path, title, size_bytes, state, created_at, updated_at)
                 VALUES ('video', 'new', ?1, ?2, 10, ?3, ?4, ?4)",
                params![format!("source-{title}"), title, state, updated],
            )
            .expect("插任务");
        }
        prune(&conn).expect("裁剪");
        let left: Vec<String> = conn
            .prepare("SELECT title FROM upload_tasks ORDER BY title")
            .expect("查")
            .query_map([], |row| row.get::<_, String>(0))
            .expect("map")
            .flatten()
            .collect();
        assert_eq!(
            left,
            vec!["新完成", "旧失败", "旧排队"],
            "只删 7 天前的 done/canceled"
        );
    }

    /// P02 / VING-15：doc:/msg: 墓碑不随 2000 条上限被裁掉，来源墓碑仍受上限约束。
    #[test]
    fn prune_keeps_doc_and_message_tombstones_but_caps_source_paths() {
        let (_dir, conn, _id) = db_with_video("prune-tombstones", 100);
        for index in 0..2005 {
            conn.execute(
                "INSERT INTO sync_video_local_tombstone (source_path, deleted_at)
                 VALUES (?1, ?2)",
                params![format!("E:/old-video-{index}.mp4"), index as i64],
            )
            .expect("插来源墓碑");
        }
        conn.execute(
            "INSERT INTO sync_video_local_tombstone (source_path, deleted_at)
             VALUES ('doc:42', 1), ('msg:-1001:77', 1)",
            [],
        )
        .expect("插 doc/msg 墓碑");
        prune(&conn).expect("裁剪");
        let doc: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_local_tombstone
                  WHERE source_path LIKE 'doc:%' OR source_path LIKE 'msg:%'",
                [],
                |row| row.get(0),
            )
            .expect("数 doc 墓碑");
        assert_eq!(doc, 2, "doc/msg 墓碑必须一直保留，否则旧消息可复活");
        let sources: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_local_tombstone
                  WHERE source_path NOT LIKE 'doc:%' AND source_path NOT LIKE 'msg:%'",
                [],
                |row| row.get(0),
            )
            .expect("数来源墓碑");
        assert_eq!(sources, 2000, "来源墓碑保留最新 2000 条");
        let newest: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_local_tombstone
                  WHERE source_path = 'E:/old-video-2004.mp4'",
                [],
                |row| row.get(0),
            )
            .expect("查最新");
        assert_eq!(newest, 1, "最新来源墓碑必须还在");
    }

    /// P02 / VING-13 / VSYNC-17：备份副本的唯一身份与跨端并发 copy_no 冲突不覆盖先到者。
    #[test]
    fn backup_parts_dedupe_by_identity_and_do_not_overwrite_same_copy_no() {
        let (_dir, conn, id) = db_with_video("backup-identity", 300);
        let key = key_of(&conn, id).expect("key").expect("有 key");
        add_backup_part_by_key(&conn, &key, 1, 0, -1001, 900, 0, 100).expect("先到备份");
        // 同一条消息换 copy_no 重放：幂等，不新增行
        add_backup_part_by_key(&conn, &key, 2, 0, -1001, 900, 0, 100).expect("重放");
        // 另一台设备也选了 copy 1、但消息不同：不能覆盖先到的 900
        add_backup_part_by_key(&conn, &key, 1, 0, -1001, 901, 0, 100).expect("并发备份");
        let rows: Vec<(i64, i64)> = conn
            .prepare(
                "SELECT copy_no, message_id FROM sync_video_part_backup
                  WHERE key = ?1 ORDER BY message_id",
            )
            .expect("查")
            .query_map(params![key], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("map")
            .flatten()
            .collect();
        assert_eq!(rows, vec![(1, 900), (2, 901)], "两份消息都必须保留");
    }

    /// P02 / VING-13：把一个 copy 扶正后主分片指向新消息，旧主分片降级回备份。
    #[test]
    fn promote_backup_copy_swaps_primary_and_backup_without_losing_old_message() {
        let (_dir, conn, id) = db_with_video("promote-backup", 300);
        add_part(&conn, id, 0, -1001, 700, 0, 300).expect("主分片");
        add_backup_part(&conn, id, 1, 0, -1001, 900, 0, 300).expect("备份");
        let promoted = promote_backup_copy(&conn, id, 1).expect("扶正");
        assert_eq!(promoted.len(), 1);
        assert_eq!(promoted[0].message_id, 900);
        let primary = parts(&conn, id).expect("主分片");
        assert_eq!(primary.len(), 1);
        assert_eq!(primary[0].message_id, 900);
        let backups = backup_parts(&conn, id).expect("备份");
        assert!(
            backups.iter().any(|part| part.message_id == 700),
            "旧主分片必须降级保留：{backups:?}"
        );
        // 再扶正同一个 copy 已经不存在：幂等返回空
        assert!(promote_backup_copy(&conn, id, 1).expect("再扶正").is_empty());
    }

    /// P02 / VSYNC-17：prune 清掉备份表里的孤儿 key / 重复主分片消息，正常备份保留。
    #[test]
    fn prune_cleans_orphan_and_primary_duplicate_backups() {
        let (_dir, conn, id) = db_with_video("prune-backups", 300);
        add_part(&conn, id, 0, -1001, 700, 0, 300).expect("主分片");
        add_backup_part(&conn, id, 1, 0, -1001, 900, 0, 300).expect("正常备份");
        // 孤儿 key 的备份
        conn.execute(
            "INSERT INTO sync_video_part_backup
                (key, part_no, copy_no, channel_id, message_id, byte_start, byte_len)
             VALUES ('doc#999', 0, 1, -1001, 901, 0, 300)",
            [],
        )
        .expect("插孤儿备份");
        // 与主分片同消息的假的备份
        conn.execute(
            "INSERT INTO sync_video_part_backup
                (key, part_no, copy_no, channel_id, message_id, byte_start, byte_len)
             VALUES ('doc#1', 0, 2, -1001, 700, 0, 300)",
            [],
        )
        .expect("插重复备份");
        prune(&conn).expect("裁剪");
        let rows: Vec<(i64, i64)> = conn
            .prepare(
                "SELECT copy_no, message_id FROM sync_video_part_backup
                  WHERE key = 'doc#1' ORDER BY copy_no",
            )
            .expect("查")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("map")
            .flatten()
            .collect();
        assert_eq!(rows, vec![(1, 900)], "只保留真正的独立备份");
    }
}
