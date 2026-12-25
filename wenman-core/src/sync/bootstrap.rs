//! P2-B（Stage 12A）：从 v3 视频表生成 v4 base 投影，并生成首版 partial cp。
//!
//! v3 的观看数/播放位置不是 v4 op：
//! - `video_items.views_total` 写 `sync_video.views_base`；
//! - `video_progress.position_ms` 写 `play_base_ms`；
//! - 不写 `view+` / `play` op，避免伪造"某设备刚看过/刚播过"。
//!
//! 只读 v3 表；不写 op；不切读。首版 cp 是 partial=true。

use std::collections::BTreeSet;

use rusqlite::{params, Connection};

use crate::store;
use crate::sync::checkpoint::{publish_partial_checkpoint, CheckpointPublish};
use crate::sync::ports::LogChannel;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BootstrapStats {
    /// v3 有 doc_id、实际写入 base 投影的条数（INSERT OR IGNORE 真正插入）
    pub imported: i64,
    /// 已有同步行（重复执行）而没有覆盖的条数
    pub skipped_existing: i64,
    /// `doc_id IS NULL` 的 local_only 行
    pub skipped_local_only: i64,
    /// 写入的 part 行数
    pub parts: i64,
    /// v3 part 的 channel_id 为 0 / 非法的行（没有写）
    pub skipped_parts: i64,
    /// v3 里 `copy_no > 0` 的备份副本（本轮策略 A：只存主副本）
    pub skipped_copies: i64,
    /// 应用了 v3 `doc:<id>` tombstone 的 key 数（只标删除，不伪造 op）
    pub tombstones: i64,
}

/// 从 v3 的 `video_items` / `video_parts` / `video_progress` / `video_tombstones`
/// 导入 v4 base。
///
/// 幂等：`sync_video` 用 `INSERT OR IGNORE`；已有 key 不覆盖（避免把 v4 已应用的
/// 新投影盖回 v3 旧值）。part 同样 OR IGNORE，且**只接受 `copy_no == 0` 的主副本**：
/// 本轮策略 A 明确不保存备份副本，`copy_no > 0` 计入 `skipped_copies`，留给 P3
/// 的下载回退（届时若需要备份，必须把 copy_no 纳入主键/新表）。
///
/// v3 删除 docs 的 `doc:<id>` 墓碑映射为 `sync_video.deleted=1`，不伪造 `del` op。
/// 只读 v3 表。
pub fn bootstrap_from_v3(
    conn: &Connection,
    _partition: &str,
    _dev: &str,
    now: i64,
) -> Result<BootstrapStats, String> {
    let rows = store::video_sync_rows(conn).map_err(|error| error.to_string())?;
    let tombstoned_docs: BTreeSet<i64> = store::doc_tombstones(conn)
        .map_err(|error| error.to_string())?
        .into_iter()
        .collect();
    let mut stats = BootstrapStats::default();
    for row in rows {
        let Some(doc_id) = row.doc_id else {
            stats.skipped_local_only += 1;
            continue;
        };
        let key = format!("doc#{doc_id}");
        let deleted = i64::from(tombstoned_docs.contains(&doc_id));
        let changed = conn
            .execute(
                "INSERT OR IGNORE INTO sync_video
                    (key, doc_id, title, title_order, duration_ms, width, height,
                     cover_msg, cover_sha, state_msg, views_base, play_base_ms,
                     deleted, deleted_order, updated_at)
                 VALUES (?1, ?2, ?3, 0, ?4, ?5, ?6, ?7, NULL, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    key,
                    doc_id,
                    row.title,
                    row.duration_ms.max(0),
                    row.width,
                    row.height,
                    row.cover_message_id,
                    row.state_message_id,
                    row.views_total.max(0),
                    row.position_ms.max(0),
                    deleted,
                    if deleted != 0 { 1 } else { 0 },
                    now
                ],
            )
            .map_err(|error| format!("导入 sync_video 失败：{error}"))?;
        if changed > 0 {
            stats.imported += 1;
        } else {
            stats.skipped_existing += 1;
            // 旧 v4 行可能是“投影先建了空壳、本机行后到”的形状：
            // 只补空字段，不覆盖已有值（v4 自己的新投影优先）。
            conn.execute(
                "UPDATE sync_video SET
                    doc_id = COALESCE(doc_id, ?2),
                    title = CASE WHEN COALESCE(title, '') = '' THEN ?3 ELSE title END,
                    duration_ms = CASE WHEN COALESCE(duration_ms, 0) = 0 THEN ?4 ELSE duration_ms END,
                    width = COALESCE(width, ?5),
                    height = COALESCE(height, ?6),
                    views_base = CASE WHEN COALESCE(views_base, 0) = 0 THEN ?9 ELSE views_base END,
                    play_base_ms = CASE WHEN COALESCE(play_base_ms, 0) = 0 THEN ?10 ELSE play_base_ms END,
                    updated_at = ?13
                  WHERE key = ?1",
                params![
                    key,
                    doc_id,
                    row.title,
                    row.duration_ms.max(0),
                    row.width,
                    row.height,
                    row.cover_message_id,
                    row.state_message_id,
                    row.views_total.max(0),
                    row.position_ms.max(0),
                    deleted,
                    if deleted != 0 { 1 } else { 0 },
                    now
                ],
            )
            .map_err(|error| format!("补 sync_video 空字段失败：{error}"))?;
            if deleted != 0 {
                // 已有 v4 行只补墓碑；不覆盖已存在的更高 order（v4 自己的 del/undel 优先）。
                conn.execute(
                    "UPDATE sync_video
                        SET deleted = 1, deleted_order = 1, updated_at = ?2
                      WHERE key = ?1 AND deleted_order = 0",
                    params![key, now],
                )
                .map_err(|error| format!("补 sync_video 墓碑失败：{error}"))?;
            }
        }

        // 已删除的 v3 doc 不再带 part：它不会出现在 live 投影里，cp 只需墓碑。
        if deleted == 0 {
            let parts = store::video_parts(conn, row.id).map_err(|error| error.to_string())?;
            for part in parts {
                if part.copy_no != 0 {
                    // 策略 A：只存主副本。即使主副本缺失也不拿备份顶替，
                    // 否则两端对 part_no 的映射会悄悄指向另一份文件。
                    stats.skipped_copies += 1;
                    continue;
                }
                if part.channel_id == 0 {
                    stats.skipped_parts += 1;
                    continue;
                }
                let inserted = conn
                    .execute(
                        "INSERT OR IGNORE INTO sync_video_part
                            (key, part_no, channel_id, message_id, byte_start, byte_len)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![
                            key,
                            part.part_no,
                            part.channel_id,
                            i64::from(part.message_id),
                            part.byte_start,
                            part.byte_len
                        ],
                    )
                    .map_err(|error| format!("导入 sync_video_part 失败：{error}"))?;
                // v4 原生之后主分片可能已经在 `sync_video_part`（本地登记时写过）：
                // 无论插没插进去，这份快照里的主分片都算“已导入”。
                let _ = inserted;
                stats.parts += 1;
            }
        }
    }

    // v3 里已经删掉、video_items 里也没有行的 doc：仍然要留墓碑，
    // 否则 cp 里没有它，新设备会把它当“从未存在”而不是“已删除”。
    for doc_id in &tombstoned_docs {
        let key = format!("doc#{doc_id}");
        let inserted = conn
            .execute(
                "INSERT OR IGNORE INTO sync_video
                    (key, doc_id, deleted, deleted_order, updated_at)
                 VALUES (?1, ?2, 1, 1, ?3)",
                params![key, doc_id, now],
            )
            .map_err(|error| format!("导入 tombstone 行失败：{error}"))?;
        if inserted == 0 {
            conn.execute(
                "UPDATE sync_video
                    SET deleted = 1, deleted_order = 1, updated_at = ?2
                  WHERE key = ?1 AND deleted_order = 0",
                params![key, now],
            )
            .map_err(|error| format!("补 tombstone 行失败：{error}"))?;
        }
        stats.tombstones += 1;
    }
    Ok(stats)
}

/// 导入首版 base + 发送 partial cp；返回导入统计与 cp 发布信息。
pub fn bootstrap_and_publish(
    channel: &dyn LogChannel,
    conn: &Connection,
    partition: &str,
    dev: &str,
    now: i64,
) -> Result<(BootstrapStats, CheckpointPublish), String> {
    let stats = bootstrap_from_v3(conn, partition, dev, now)?;
    let published = publish_partial_checkpoint(channel, conn, partition)?;
    Ok((stats, published))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::checkpoint::decode_checkpoint;
    use crate::sync::memory::{MemoryChannel, MemoryConfig};
    use crate::sync::ports::LogChannel;
    use crate::store::{add_video_part, insert_video_item, set_video_progress_at, set_video_views};

    fn db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().expect("临时目录");
        let conn = crate::store::open_db(&dir.path().join("wenman.db")).expect("开库");
        (dir, conn)
    }

    #[test]
    fn imports_views_and_progress_as_base_not_ops() {
        let (_dir, conn) = db();
        let id = insert_video_item(&conn, "片名", 1234, None).expect("视频");
        crate::store::set_video_doc_id(&conn, id, 777).expect("doc");
        set_video_views(&conn, id, 0, 100).expect("views");
        set_video_progress_at(&conn, id, 600_000, 1).expect("progress");
        add_video_part(&conn, id, 0, -100123, 901, 0, 100).expect("part");

        let stats = bootstrap_from_v3(&conn, "video", "dev-a", 10).expect("bootstrap");
        assert!(stats.imported + stats.skipped_existing >= 1, "{stats:?}");
        assert_eq!(stats.parts, 1);

        let (title, views, play, base, cover): (String, i64, i64, i64, Option<i64>) = conn
            .query_row(
                "SELECT title, views_base, play_base_ms, doc_id, cover_msg
                   FROM sync_video WHERE key = 'doc#777'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .expect("读投影");
        assert_eq!(title, "片名");
        assert_eq!(views, 100);
        assert_eq!(play, 600_000);
        assert_eq!(base, 777);
        assert_eq!(cover, None);

        let ops: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_op", [], |row| row.get(0))
            .expect("数 op");
        assert_eq!(ops, 0, "bootstrap 不许伪造 v4 op");

        let (channel_id, message_id): (i64, i64) = conn
            .query_row(
                "SELECT channel_id, message_id FROM sync_video_part
                  WHERE key = 'doc#777' AND part_no = 0",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("读 part");
        assert_eq!((channel_id, message_id), (-100123, 901));
    }

    #[test]
    fn local_only_rows_are_skipped_and_v3_is_unchanged() {
        let (_dir, conn) = db();
        let id = insert_video_item(&conn, "local", 5, None).expect("视频");
        // 不加 doc_id → local_only
        let before = crate::store::get_video(&conn, id).expect("读").expect("存在");
        let stats = bootstrap_from_v3(&conn, "video", "dev-a", 1).expect("bootstrap");
        assert_eq!(stats.skipped_local_only, 1);
        assert_eq!(stats.imported, 0);
        let after = crate::store::get_video(&conn, id).expect("读").expect("存在");
        assert_eq!(before.title, after.title);
        assert_eq!(before.size_bytes, after.size_bytes);
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_video", [], |row| row.get(0))
            .expect("数投影");
        assert_eq!(count, 0);
    }

    #[test]
    fn bootstrap_is_idempotent_and_does_not_overwrite_v4_value() {
        let (_dir, conn) = db();
        let id = insert_video_item(&conn, "v3 标题", 10, None).expect("视频");
        crate::store::set_video_doc_id(&conn, id, 55).expect("doc");
        set_video_views(&conn, id, 0, 7).expect("views");
        bootstrap_from_v3(&conn, "video", "dev-a", 1).expect("第一次");
        conn.execute(
            "UPDATE sync_video SET title = 'v4 新标题', views_base = 9 WHERE key = 'doc#55'",
            [],
        )
        .expect("改 v4");
        let stats = bootstrap_from_v3(&conn, "video", "dev-a", 2).expect("第二次");
        assert_eq!(stats.skipped_existing, 1);
        let (title, base): (String, i64) = conn
            .query_row(
                "SELECT title, views_base FROM sync_video WHERE key = 'doc#55'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("读");
        assert_eq!((title.as_str(), base), ("v4 新标题", 9), "幂等不许覆盖 v4");
    }

    #[test]
    fn existing_null_doc_id_is_backfilled_from_v3_anchor() {
        let (_dir, conn) = db();
        // v4 先建了 key，但 doc_id 还没回填（vmanifest 先到、v3 anchor 后到）。
        conn.execute(
            "INSERT INTO sync_video (key, doc_id, title, deleted, updated_at)
             VALUES ('doc#42', NULL, 'v4 标题', 0, 1)",
            [],
        )
        .expect("v4 行");
        let id = insert_video_item(&conn, "v3 标题", 10, None).expect("v3");
        crate::store::set_video_doc_id(&conn, id, 42).expect("doc_id");
        let stats = bootstrap_from_v3(&conn, "video", "dev-a", 2).expect("bootstrap");
        assert_eq!(stats.skipped_existing, 1);
        let (doc_id, title): (Option<i64>, String) = conn
            .query_row(
                "SELECT doc_id, title FROM sync_video WHERE key = 'doc#42'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("读");
        assert_eq!(doc_id, Some(42), "空 doc_id 要回填");
        assert_eq!(title, "v4 标题", "只补 doc_id，不覆盖 v4 字段");
    }

    #[test]
    fn backup_copies_are_skipped_and_missing_main_stays_missing() {
        let (_dir, conn) = db();
        let id = insert_video_item(&conn, "双副本", 100, None).expect("视频");
        crate::store::set_video_doc_id(&conn, id, 1001).expect("doc");
        crate::store::add_video_part(&conn, id, 0, -100123, 900, 0, 100).expect("主副本");
        crate::store::add_video_part_copy(&conn, id, 1, 0, -100123, 901, 0, 100)
            .expect("备份副本");

        // 只有备份、没有主副本：策略 A 明确不拿备份顶替
        let id2 = insert_video_item(&conn, "只有备份", 100, None).expect("视频2");
        crate::store::set_video_doc_id(&conn, id2, 1002).expect("doc2");
        crate::store::add_video_part_copy(&conn, id2, 1, 0, -100123, 902, 0, 100)
            .expect("备份副本2");

        let stats = bootstrap_from_v3(&conn, "video", "dev-a", 1).expect("bootstrap");
        assert_eq!(stats.parts, 1, "只导主副本");
        assert_eq!(stats.skipped_copies, 2, "两个备份副本都必须显式跳过");
        let main_message: i64 = conn
            .query_row(
                "SELECT message_id FROM sync_video_part
                  WHERE key = 'doc#1001' AND part_no = 0",
                [],
                |row| row.get(0),
            )
            .expect("主副本消息");
        assert_eq!(main_message, 900);
        let backup_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_part WHERE key = 'doc#1002'",
                [],
                |row| row.get(0),
            )
            .expect("备份行数");
        assert_eq!(backup_rows, 0, "主副本缺失时宁可不导入，也不指向备份");
    }

    #[test]
    fn v3_doc_tombstones_are_imported_without_fake_ops() {
        let (_dir, conn) = db();
        let id = insert_video_item(&conn, "待删", 100, None).expect("视频");
        crate::store::set_video_doc_id(&conn, id, 2001).expect("doc");
        crate::store::add_video_part(&conn, id, 0, -100123, 900, 0, 100).expect("part");
        crate::store::mark_doc_tombstone(&conn, 2001).expect("v3 墓碑");
        // 只在 v3 tombstone 里、video_items 已经没有的 doc
        crate::store::mark_doc_tombstone(&conn, 2999).expect("v3 孤儿墓碑");

        let stats = bootstrap_from_v3(&conn, "video", "dev-a", 1).expect("bootstrap");
        assert_eq!(stats.tombstones, 2);
        assert_eq!(stats.parts, 0, "已删除 doc 不再带 part");
        let ops: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_op", [], |row| row.get(0))
            .expect("数 op");
        assert_eq!(ops, 0, "墓碑导入不能伪造 del op");

        let (deleted, order): (i64, i64) = conn
            .query_row(
                "SELECT deleted, deleted_order FROM sync_video WHERE key = 'doc#2001'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("读墓碑");
        assert_eq!((deleted, order), (1, 1));

        let payload =
            crate::sync::checkpoint::build_partial_checkpoint(&conn, "video", 1).expect("cp");
        let keys: Vec<&str> = payload
            .tombstones
            .iter()
            .map(|tombstone| tombstone.key.as_str())
            .collect();
        assert!(keys.contains(&"doc#2001"));
        assert!(keys.contains(&"doc#2999"), "v3 孤儿墓碑也必须进 cp");

        let messages =
            crate::sync::checkpoint::encode_checkpoint(&payload).expect("encode cp");
        let dir_b = tempfile::tempdir().expect("B 目录");
        let conn_b = crate::store::open_db(&dir_b.path().join("wenman.db")).expect("B 库");
        crate::sync::checkpoint::apply_checkpoint_messages(&conn_b, &messages, 1)
            .expect("apply cp");
        for key in ["doc#2001", "doc#2999"] {
            let (deleted, order): (i64, i64) = conn_b
                .query_row(
                    "SELECT deleted, deleted_order FROM sync_video WHERE key = ?1",
                    [key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("B 墓碑");
            assert_eq!((deleted, order), (1, 1), "{key} 必须保持删除");
        }
        // 重启（同一 DB 重新打开）不能复活
        drop(conn_b);
        let conn_b = crate::store::open_db(&dir_b.path().join("wenman.db")).expect("B 重开");
        let alive: i64 = conn_b
            .query_row(
                "SELECT COUNT(*) FROM sync_video WHERE key = 'doc#2001' AND deleted = 0",
                [],
                |row| row.get(0),
            )
            .expect("重开检查");
        assert_eq!(alive, 0, "重启后墓碑不能复活");
    }

    #[test]
    fn empty_v3_bootstrap_produces_a_valid_partial_cp() {
        let (_dir, conn) = db();
        let stats = bootstrap_from_v3(&conn, "video", "dev-a", 1).expect("empty bootstrap");
        assert_eq!(stats.imported, 0);
        let payload =
            crate::sync::checkpoint::build_partial_checkpoint(&conn, "video", 1).expect("cp");
        assert!(payload.videos.is_empty());
        assert!(payload.partial);
        let messages = crate::sync::checkpoint::encode_checkpoint(&payload).expect("encode");
        let decoded = decode_checkpoint(&messages).expect("decode");
        assert_eq!(decoded.videos.len(), 0);
        assert!(decoded.partial);
    }

    #[test]
    fn bootstrap_and_publish_sends_a_partial_cp() {
        let (_dir, conn) = db();
        let id = insert_video_item(&conn, "v3", 10, None).expect("视频");
        crate::store::set_video_doc_id(&conn, id, 42).expect("doc");
        let channel = MemoryChannel::new(MemoryConfig::default());
        let (stats, published) =
            bootstrap_and_publish(&channel, &conn, "video", "dev-a", 1).expect("bootstrap+publish");
        assert!(stats.imported + stats.skipped_existing >= 1, "{stats:?}");
        assert!(published.partial);
        let messages: Vec<String> = channel
            .read_after(0, 100)
            .expect("读频道")
            .into_iter()
            .map(|message| message.text)
            .collect();
        let decoded = decode_checkpoint(&messages).expect("decode channel");
        assert_eq!(decoded.gen, published.gen);
        assert!(decoded.partial);
        assert_eq!(decoded.videos.len(), 1);
    }
}
