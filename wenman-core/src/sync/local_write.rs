//! 阶段 14C：v4 本地写投影（**同一事务内**把用户写点立即落到 `sync_video*`）。
//!
//! ## 为什么需要
//!
//! 14B 的 6 个用户写点只写 `sync_op`（shadow=1 时），v4 读路径却直接读
//! `sync_video*`。于是 `sync.read=v4 + sync.shadow=0` 时：
//! 改名/删除/封面/观看数/上传/进度都不会立刻反映到 v4 书架。
//!
//! 这里做的不是“把 shadow 打开”，而是：
//!
//! ```text
//! v3 兼容写 + sync_op + 本地 v4 投影更新 + local_apply 标记
//!                  ↑ 全部在调用方同一个事务里
//! ```
//!
//! ## 防双计
//!
//! 本地写点已经直接更新了投影；这条 op 之后从频道回放时不能再应用一次
//! （`view+` 会双计，`title/cover/play` 也会产生不必要的 order 竞争）。
//! 所以写投影的同时在 `sync_local_apply(dev, seq, idx)` 留一条标记，
//! `projection::apply` 看到标记就直接跳过。
//!
//! ## order 口径
//!
//! 本地更新用 `该 key 当前 order 最大值 + 1`，不是 `now_ms`：
//! 未来从频道回来的、消息号更大的 op 仍然能覆盖本地；不会被一个
//! 巨大的本地时间戳永久压住。

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

/// 一条本地写点（字段与 `sync_op` 对齐）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalWrite<'a> {
    pub dev: &'a str,
    pub seq: i64,
    pub idx: i64,
    pub op: &'a str,
    pub key: &'a str,
    pub value: &'a str,
    pub now_ms: i64,
}

/// 这条 op 是否已经在本地应用过。
///
/// VSYNC-02：本地 op 落库时 `sync_local_apply.idx` 恒为 0，而回放信封的 `idx`
/// 是段内位置（0..n-1）。每个本地 op 有独立 `seq`，所以标记只按 `(dev, seq)`
/// 匹配，`idx` 不参与——否则同一段里第 2 条起的本地 op 标记永远对不上。
pub fn is_applied(conn: &Connection, dev: &str, seq: i64, _idx: i64) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sync_local_apply
             WHERE dev = ?1 AND seq = ?2
         )",
        params![dev, seq],
        |row| row.get::<_, i64>(0),
    )
    .map(|value| value != 0)
    .map_err(|error| format!("查本地写标记失败：{error}"))
}

fn doc_id_of(key: &str) -> Option<i64> {
    key.strip_prefix("doc#")?
        .trim()
        .parse::<i64>()
        .ok()
        .filter(|doc_id| *doc_id > 0)
}

fn ensure_video(conn: &Connection, key: &str, now_ms: i64) -> Result<(), String> {
    let doc_id = doc_id_of(key);
    conn.execute(
        "INSERT INTO sync_video (key, doc_id, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET
             doc_id = COALESCE(sync_video.doc_id, excluded.doc_id)",
        params![key, doc_id, now_ms],
    )
    .map_err(|error| format!("建本地 v4 行失败：{error}"))?;
    Ok(())
}

fn next_order(conn: &Connection, table: &str, column: &str, key: &str) -> Result<i64, String> {
    let sql = format!("SELECT COALESCE(MAX({column}), 0) + 1 FROM {table} WHERE key = ?1");
    conn.query_row(&sql, [key], |row| row.get(0))
        .map_err(|error| format!("读 {table}.{column} 下一天序失败：{error}"))
}

fn parse_i64(value: &str, op: &str) -> Result<i64, String> {
    serde_json::from_str::<i64>(value).map_err(|error| format!("{op} 值不是整数：{error}"))
}

fn parse_object(value: &str, op: &str) -> Result<Value, String> {
    let parsed: Value =
        serde_json::from_str(value).map_err(|error| format!("{op} 值不是 JSON：{error}"))?;
    if !parsed.is_object() {
        return Err(format!("{op} 值必须是 JSON 对象"));
    }
    Ok(parsed)
}

fn update_title(conn: &Connection, key: &str, title: &str, now_ms: i64) -> Result<(), String> {
    let order = next_order(conn, "sync_video", "title_order", key)?;
    conn.execute(
        "UPDATE sync_video SET title = ?1, title_order = ?2, updated_at = ?3 WHERE key = ?4",
        params![title, order, now_ms, key],
    )
    .map_err(|error| format!("写本地 v4 标题失败：{error}"))?;
    Ok(())
}

fn update_meta(conn: &Connection, key: &str, value: &Value, now_ms: i64) -> Result<(), String> {
    let order = next_order(conn, "sync_video", "meta_order", key)?;
    let mut any = false;
    for (field, column, order_column) in [
        ("du", "duration_ms", "duration_order"),
        ("w", "width", "width_order"),
        ("h", "height", "height_order"),
    ] {
        let Some(field_value) = value.get(field).and_then(Value::as_i64) else {
            continue;
        };
        any = true;
        let sql = format!(
            "UPDATE sync_video SET {column} = ?1, {order_column} = ?2, updated_at = ?3
              WHERE key = ?4"
        );
        conn.execute(&sql, params![field_value, order, now_ms, key])
            .map_err(|error| format!("写本地 v4 {field} 失败：{error}"))?;
    }
    if any {
        conn.execute(
            "UPDATE sync_video SET meta_order = ?1 WHERE key = ?2",
            params![order, key],
        )
        .map_err(|error| format!("写本地 v4 meta_order 失败：{error}"))?;
    }
    Ok(())
}

/// 应用一条本地写点并留标记。调用方负责事务；任何错误都应由调用方回滚。
pub fn apply(conn: &Connection, write: &LocalWrite<'_>) -> Result<(), String> {
    apply_inner(conn, write, true)
}

/// 只应用本地 v4 投影，不写 `sync_local_apply` 回放标记。
///
/// 用于 `sync.shadow=0`（未开启跨设备同步）时的本机写点：此时不产生 `sync_op`，
/// 也就没有远端回放需要跳过；若仍写标记，会用假的 `(dev, seq)` 污染回放去重表。
pub fn apply_local_only(conn: &Connection, write: &LocalWrite<'_>) -> Result<(), String> {
    apply_inner(conn, write, false)
}

fn apply_inner(
    conn: &Connection,
    write: &LocalWrite<'_>,
    record_marker: bool,
) -> Result<(), String> {
    if write.dev.trim().is_empty() {
        return Err("本地写点缺少 dev".to_string());
    }
    if record_marker && write.seq <= 0 {
        return Err(format!(
            "本地写点序号非法：seq={} idx={}",
            write.seq, write.idx
        ));
    }
    if write.idx < 0 {
        return Err(format!(
            "本地写点序号非法：seq={} idx={}",
            write.seq, write.idx
        ));
    }
    let original_key = write.key.trim().to_string();
    ensure_video(conn, &original_key, write.now_ms)?;

    // 阶段 14D：alias 解析。`add`/`part` 打到 alias 上直接跳过落库（master
    // 已有同字节数据），其余写点改写到 master，避免和主 key 分叉。
    let alias: Option<String> = conn
        .query_row(
            "SELECT NULLIF(alias_of, '') FROM sync_video WHERE key = ?1",
            [&original_key],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|error| format!("读本地 v4 alias 失败：{error}"))?
        .flatten();
    let mut key = original_key.clone();
    let mut skip_body = false;
    if alias.is_some() && matches!(write.op, "add" | "part") {
        skip_body = true;
    } else if alias.is_some() || matches!(write.op, "del" | "undel") {
        let resolved = crate::sync::content::resolve_key(conn, &original_key)?;
        if resolved != original_key {
            ensure_video(conn, &resolved, write.now_ms)?;
            key = resolved;
        }
    }
    if write.op == "undel" {
        crate::sync::content::ensure_undel_allowed(conn, &key, write.now_ms)?;
    }

    if !skip_body {
        match write.op {
            "title" => {
                let title: String = serde_json::from_str(write.value)
                    .map_err(|error| format!("title 值不是字符串：{error}"))?;
                update_title(conn, &key, &title, write.now_ms)?;
            }
            "cover" => {
                let value = parse_object(write.value, "cover")?;
                let sha = value
                    .get("h")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "cover 缺少 h".to_string())?;
                if !(8..=64).contains(&sha.len()) || !sha.chars().all(|ch| ch.is_ascii_hexdigit()) {
                    return Err(format!("cover h 不是 8~64 位 hex：{sha}"));
                }
                let message = value.get("m").and_then(Value::as_i64);
                let order = next_order(conn, "sync_video", "cover_order", &key)?;
                conn.execute(
                    "UPDATE sync_video
                        SET cover_msg = ?1, cover_sha = ?2, cover_order = ?3,
                            cover_dev = ?4, updated_at = ?5
                      WHERE key = ?6",
                    params![message, sha, order, write.dev, write.now_ms, key],
                )
                .map_err(|error| format!("写本地 v4 封面失败：{error}"))?;
            }
            "del" => {
                let order = next_order(conn, "sync_video", "deleted_order", &key)?;
                conn.execute(
                    "UPDATE sync_video
                        SET deleted = 1, deleted_order = ?1, deleted_at = ?2,
                            updated_at = ?2
                      WHERE key = ?3",
                    params![order, write.now_ms, key],
                )
                .map_err(|error| format!("写本地 v4 墓碑失败：{error}"))?;
                crate::sync::content::mark_aliases_deleted(
                    conn,
                    &key,
                    order,
                    write.now_ms,
                )?;
            }
            "undel" => {
                let order = next_order(conn, "sync_video", "deleted_order", &key)?;
                conn.execute(
                    "UPDATE sync_video
                        SET deleted = 0, deleted_order = ?1, deleted_at = 0,
                            updated_at = ?2
                      WHERE key = ?3",
                    params![order, write.now_ms, key],
                )
                .map_err(|error| format!("撤销本地 v4 墓碑失败：{error}"))?;
                crate::sync::content::mark_aliases_undeleted(
                    conn,
                    &key,
                    order,
                    write.now_ms,
                )?;
            }
            "view+" => {
                let delta = parse_i64(write.value, "view+")?;
                if !(1..=1000).contains(&delta) {
                    return Err(format!("view+ 数量非法：{delta}"));
                }
                conn.execute(
                    "INSERT INTO sync_video_views (key, dev, n) VALUES (?1, ?2, ?3)
                     ON CONFLICT(key, dev) DO UPDATE SET n = sync_video_views.n + excluded.n",
                    params![key, write.dev, delta],
                )
                .map_err(|error| format!("写本地 v4 观看数失败：{error}"))?;
            }
            "play" => {
                let position = if let Ok(position) = serde_json::from_str::<i64>(write.value) {
                    position
                } else {
                    let value = parse_object(write.value, "play")?;
                    value
                        .get("pos")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| "play 对象缺少 pos".to_string())?
                };
                if position < 0 {
                    return Err(format!("播放位置为负：{position}"));
                }
                let order = next_order(conn, "sync_video_play", "\"order\"", &key)?;
                conn.execute(
                    "INSERT INTO sync_video_play (key, dev, pos_ms, \"order\")
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(key, dev) DO UPDATE SET
                         pos_ms = excluded.pos_ms,
                         \"order\" = excluded.\"order\"",
                    params![key, write.dev, position, order],
                )
                .map_err(|error| format!("写本地 v4 播放位置失败：{error}"))?;
            }
            "add" => {
                let value = parse_object(write.value, "add")?;
                let sha = value
                    .get("sha")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|sha| crate::sync::content::valid_content_sha(sha))
                    .map(|sha| sha.to_ascii_lowercase());
                let mut incoming_is_alias = false;
                if let Some(sha) = sha.as_deref() {
                    if let Some(doc_id) = key
                        .strip_prefix("doc#")
                        .and_then(|value| value.trim().parse::<i64>().ok())
                        .filter(|doc_id| *doc_id > 0)
                    {
                        let _ = conn.execute(
                            "UPDATE sync_video SET doc_id = COALESCE(doc_id, ?1) WHERE key = ?2",
                            params![doc_id, key],
                        );
                    }
                    conn.execute(
                        "UPDATE sync_video SET sha = ?1 WHERE key = ?2",
                        params![sha, key],
                    )
                    .map_err(|error| format!("写本地 v4 内容 sha 失败：{error}"))?;
                    let has_pt = value
                        .get("pt")
                        .and_then(Value::as_array)
                        .map(|parts| !parts.is_empty())
                        .unwrap_or(false);
                    if let Some(outcome) = crate::sync::content::merge_on_add(
                        conn,
                        &key,
                        sha,
                        has_pt,
                        write.now_ms,
                    )? {
                        incoming_is_alias = outcome.incoming_is_alias;
                    }
                }
                if !incoming_is_alias {
                    if let Some(title) = value
                        .get("ti")
                        .or_else(|| value.get("title"))
                        .and_then(Value::as_str)
                    {
                        update_title(conn, &key, title, write.now_ms)?;
                    }
                    update_meta(conn, &key, &value, write.now_ms)?;
                }
            }
            "part" => {
                let value = parse_object(write.value, "part")?;
                let part_no = value
                    .get("i")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| "part 缺少 i".to_string())?;
                let message_id = value
                    .get("m")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| "part 缺少 m".to_string())?;
                let byte_start = value
                    .get("st")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| "part 缺少 st".to_string())?;
                let byte_len = value
                    .get("len")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| "part 缺少 len".to_string())?;
                let channel_id = value
                    .get("channel_id")
                    .or_else(|| value.get("ch"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                // 和远端投影走同一条 LWW：本机刚写的这份先按 order = 0 落库，
                // 之后哪台设备的分片 op 版本更大就顶上去，输的降级成备份副本。
                let primary_changed = crate::video_local::upsert_part(
                    conn,
                    &key,
                    part_no,
                    if channel_id != 0 { Some(channel_id) } else { None },
                    message_id,
                    byte_start,
                    byte_len,
                    write.dev,
                    0,
                )
                .map_err(|error| format!("写本地 v4 分片失败：{error}"))?;
                if primary_changed {
                    let _ = crate::video_local::clear_state_by_key(conn, &key);
                }
                let _ = crate::sync::content::merge_on_part(conn, &key, write.now_ms)?;
            }
            "bpart" => {
                // 备份副本（copy_no > 0）的本地写点：和远端投影同一套落库规则。
                let value = parse_object(write.value, "bpart")?;
                let copy_no = value.get("c").and_then(Value::as_i64).unwrap_or(0);
                let part_no = value
                    .get("i")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| "bpart 缺少 i".to_string())?;
                let message_id = value
                    .get("m")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| "bpart 缺少 m".to_string())?;
                let byte_start = value
                    .get("st")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| "bpart 缺少 st".to_string())?;
                let byte_len = value
                    .get("len")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| "bpart 缺少 len".to_string())?;
                let channel_id = value
                    .get("channel_id")
                    .or_else(|| value.get("ch"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                // P01 / VSYNC-17：本机写点也走同一套 bpart LWW/确定性合并，和接收端
                // 投影保持同一口径（否则自回放时本机行与远端行会分叉）。
                let payload_order = value
                    .get("order")
                    .and_then(Value::as_i64)
                    .filter(|v| *v > 0);
                let payload_dev = value
                    .get("dev")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty());
                crate::video_local::add_backup_part_lww(
                    conn,
                    &key,
                    copy_no,
                    part_no,
                    channel_id,
                    message_id as i32,
                    byte_start,
                    byte_len,
                    payload_dev.unwrap_or(write.dev),
                    payload_order.unwrap_or(write.now_ms.max(1)),
                )
                .map_err(|error| format!("写本地 v4 备份副本失败：{error}"))?;
            }
            "meta" => {
                let value = parse_object(write.value, "meta")?;
                update_meta(conn, &key, &value, write.now_ms)?;
            }
            other => {
                // 前向兼容：本机写点也不该被一个不认识的 op 卡死。
                eprintln!("wenman: 本地写点跳过不认识的 op「{other}」key={key}");
            }
        }
    }

    if record_marker {
        conn.execute(
            "INSERT OR REPLACE INTO sync_local_apply
                (dev, seq, idx, key, op, applied_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                write.dev,
                write.seq,
                write.idx,
                original_key,
                write.op,
                write.now_ms
            ],
        )
        .map_err(|error| format!("写本地应用标记失败：{error}"))?;
    }
    Ok(())
}

/// 某条本地 op 是否在 `sync_op` 里（用于测试/诊断）。
pub fn op_exists(conn: &Connection, dev: &str, seq: i64, idx: i64) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sync_op WHERE dev = ?1 AND seq = ?2 AND idx = ?3
         )",
        params![dev, seq, idx],
        |row| row.get::<_, i64>(0),
    )
    .map(|value| value != 0)
    .map_err(|error| format!("查 sync_op 失败：{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;
    use crate::sync::bus::OpEnvelope;
    use crate::sync::projection;
    use crate::sync::read_mode;

    fn db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().expect("临时目录");
        let conn = store::open_db(&dir.path().join("wenman.db")).expect("开库");
        store::set_setting(&conn, "device.id", "dev-a").expect("设备");
        (dir, conn)
    }

    fn seed_v3_video(conn: &Connection, doc_id: i64, title: &str) -> i64 {
        let id = store::insert_video_item(conn, title, 100, None).expect("本机行");
        store::set_video_doc_id(conn, id, doc_id).expect("doc_id");
        id
    }

    fn write<'a>(op: &'a str, value: &'a str) -> LocalWrite<'a> {
        LocalWrite {
            dev: "dev-a",
            seq: 1,
            idx: 0,
            op,
            key: "doc#1",
            value,
            now_ms: 100,
        }
    }

    #[test]
    fn title_cover_play_and_delete_are_immediate() {
        let (_dir, conn) = db();
        let id = seed_v3_video(&conn, 1, "旧标题");
        apply(&conn, &write("title", "\"新标题\"")).expect("title");
        apply(&conn, &write("cover", r#"{"m":700,"h":"abcdef12"}"#)).expect("cover");
        apply(&conn, &write("play", r#"{"pos":4321,"dur":10000}"#)).expect("play");
        let (title, cover, pos): (String, Option<i64>, i64) = conn
            .query_row(
                "SELECT s.title, s.cover_msg,
                        COALESCE((SELECT pos_ms FROM sync_video_play WHERE key = s.key), 0)
                   FROM sync_video s WHERE s.key = 'doc#1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("读");
        assert_eq!(title, "新标题");
        assert_eq!(cover, Some(700));
        assert_eq!(pos, 4321);
        let v3_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM video_progress", [], |row| row.get(0))
            .expect("数 v3");
        assert_eq!(v3_rows, 0, "local_write 不写 v3 表");

        apply(&conn, &write("del", "null")).expect("del");
        let deleted: i64 = conn
            .query_row("SELECT deleted FROM sync_video WHERE key = 'doc#1'", [], |row| {
                row.get(0)
            })
            .expect("墓碑");
        assert_eq!(deleted, 1);
    }

    #[test]
    fn views_are_immediate_and_replay_is_not_double_counted() {
        let (_dir, conn) = db();
        seed_v3_video(&conn, 1, "视频");
        apply(&conn, &write("view+", "1")).expect("本地 view+");
        let views: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(n),0) FROM sync_video_views WHERE key = 'doc#1'",
                [],
                |row| row.get(0),
            )
            .expect("views");
        assert_eq!(views, 1);

        let envelope = OpEnvelope {
            dev: "dev-a".to_string(),
            seq: 1,
            idx: 0,
            op: "view+".to_string(),
            entity: "video".to_string(),
            key: "doc#1".to_string(),
            field: None,
            value: "1".to_string(),
            authored_at: 100,
        };
        projection::apply(&conn, 1000, &envelope).expect("回放同一条 op");
        let views: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(n),0) FROM sync_video_views WHERE key = 'doc#1'",
                [],
                |row| row.get(0),
            )
            .expect("views");
        assert_eq!(views, 1, "本地已应用过的 op 回放时不能双计");

        let other = OpEnvelope {
            dev: "dev-b".to_string(),
            seq: 1,
            idx: 0,
            ..envelope
        };
        projection::apply(&conn, 1001, &other).expect("另一台设备的 view+");
        let views: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(n),0) FROM sync_video_views WHERE key = 'doc#1'",
                [],
                |row| row.get(0),
            )
            .expect("views");
        assert_eq!(views, 2);
    }

    #[test]
    fn local_apply_rolls_back_with_the_caller_transaction() {
        let (_dir, conn) = db();
        seed_v3_video(&conn, 1, "旧标题");
        let tx = conn.unchecked_transaction().expect("事务");
        apply(&tx, &write("title", "\"事务里的标题\"")).expect("本地写");
        tx.rollback().expect("回滚");
        // seed 会先建一行空壳；回滚要求的是“这次写入的标题没留下”。
        let title: String = conn
            .query_row("SELECT title FROM sync_video WHERE key = 'doc#1'", [], |row| {
                row.get(0)
            })
            .expect("读行");
        assert_eq!(title, "旧标题", "回滚后投影保留 seed 标题，不留下这次写入");
        assert!(
            !is_applied(&conn, "dev-a", 1, 0).expect("标记"),
            "回滚后标记也不能留"
        );
        assert_eq!(
            store::get_video(&conn, 1)
                .expect("v3")
                .expect("行")
                .title,
            "旧标题",
            "v3 也不能被本地写点改掉"
        );
    }

    #[test]
    fn add_and_parts_make_the_video_visible_in_v4_read_mode() {
        let (_dir, conn) = db();
        let id = seed_v3_video(&conn, 7, "视频");
        store::set_setting(&conn, read_mode::READ_MODE_SETTING, "v4").expect("v4");
        apply(
            &conn,
            &LocalWrite {
                op: "add",
                value: r#"{"ti":"新上传","du":12000,"w":1920,"h":1080}"#,
                key: "doc#7",
                ..write("add", "{}")
            },
        )
        .expect("add");
        apply(
            &conn,
            &LocalWrite {
                op: "part",
                value: r#"{"i":0,"m":9001,"st":0,"len":100,"channel_id":-1001}"#,
                key: "doc#7",
                ..write("part", "{}")
            },
        )
        .expect("part");
        let list = crate::video_read::list_videos(&conn, crate::video_rank::SortMode::Default)
            .expect("v4 list");
        let row = list.iter().find(|row| row.id == id).expect("新视频");
        assert_eq!(row.title, "新上传");
        assert_eq!(row.duration_ms, 12000);
        assert_eq!(row.width, Some(1920));
        let parts = crate::video_read::video_parts(&conn, id).expect("parts");
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].message_id, 9001);
    }

    #[test]
    fn replay_of_own_ops_calibrates_order_and_never_double_counts_views() {
        let (_dir, conn) = db();
        seed_v3_video(&conn, 1, "旧标题");
        let envelope = |seq: i64, idx: i64, op: &str, value: &str| OpEnvelope {
            dev: "dev-a".to_string(),
            seq,
            idx,
            op: op.to_string(),
            entity: "video".to_string(),
            key: "doc#1".to_string(),
            field: None,
            value: value.to_string(),
            authored_at: 100,
        };
        // 本地写点：三条 op 各自 seq、idx 落库都是 0。
        apply(
            &conn,
            &LocalWrite {
                dev: "dev-a",
                seq: 11,
                idx: 0,
                op: "title",
                key: "doc#1",
                value: "\"新标题\"",
                now_ms: 100,
            },
        )
        .expect("title");
        apply(
            &conn,
            &LocalWrite {
                dev: "dev-a",
                seq: 12,
                idx: 0,
                op: "view+",
                key: "doc#1",
                value: "1",
                now_ms: 101,
            },
        )
        .expect("view+");
        apply(
            &conn,
            &LocalWrite {
                dev: "dev-a",
                seq: 13,
                idx: 0,
                op: "play",
                key: "doc#1",
                value: "{\"pos\":4321,\"dur\":10000}",
                now_ms: 102,
            },
        )
        .expect("play");

        // 回放同一段：title/view+/play 落在段内 idx 0/1/2（不是 0/0/0）。
        let base = 100_000_000u64;
        projection::apply(&conn, base, &envelope(11, 0, "title", "\"新标题\"")).expect("replay title");
        projection::apply(&conn, base + 1, &envelope(12, 1, "view+", "1")).expect("replay view+");
        projection::apply(
            &conn,
            base + 2,
            &envelope(13, 2, "play", "{\"pos\":4321,\"dur\":10000}"),
        )
        .expect("replay play");

        let (title, title_order): (String, i64) = conn
            .query_row(
                "SELECT title, title_order FROM sync_video WHERE key = 'doc#1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("title row");
        assert_eq!(title, "新标题", "重放自身不改变值");
        assert_eq!(title_order, base as i64, "LWW order 必须校准为段 order");
        let views: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(n),0) FROM sync_video_views WHERE key = 'doc#1'",
                [],
                |row| row.get(0),
            )
            .expect("views");
        assert_eq!(views, 1, "view+ 即使落在段内 idx>0 也不能双计");
        let (pos, order): (i64, i64) = conn
            .query_row(
                "SELECT pos_ms, \"order\" FROM sync_video_play
                  WHERE key = 'doc#1' AND dev = 'dev-a'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("play row");
        assert_eq!(pos, 4321);
        assert_eq!(order, (base + 2) as i64, "play order 也要校准");
    }

    #[test]
    fn state_hash_ignores_pure_order_fields() {
        let (_dir, conn) = db();
        seed_v3_video(&conn, 1, "旧标题");
        apply(&conn, &write("title", "\"新标题\"")).expect("title");
        apply(&conn, &write("play", "{\"pos\":4321,\"dur\":10000}")).expect("play");
        let before = projection::state_hash(&conn).expect("hash");
        conn.execute(
            "UPDATE sync_video
             SET title_order = 999, deleted_order = 888, meta_order = 777,
                 cover_order = 666, duration_order = 555, width_order = 444,
                 height_order = 333",
            [],
        )
        .expect("改 order");
        conn.execute("UPDATE sync_video_play SET \"order\" = 12345", [])
            .expect("改 play order");
        let after = projection::state_hash(&conn).expect("hash");
        assert_eq!(before, after, "state_hash 只应包含语义值，不包含纯顺序字段");
    }

    /// P01 / VSYNC-17：本机 bpart 写点也走接收端同一套 LWW/确定性合并：
    /// 高 order 占请求槽位、低 order 换槽保留；本地已登记的备份（无版本元数据）
    /// 仍优先保留原槽位，不被远端/本机新写点顶掉。
    #[test]
    fn bpart_local_write_uses_lww_and_keeps_conflicting_backups() {
        let (_dir, conn) = db();
        seed_v3_video(&conn, 1, "视频");
        // 本机先登记的一份备份（老路径：没有 order/dev）。
        crate::video_local::add_backup_part_by_key(&conn, "doc#1", 1, 0, -1001, 900, 0, 100)
            .expect("本地备份行");
        let write_bpart = |seq: i64, message: i64, order: i64, dev: &str| {
            let value = serde_json::json!({
                "c": 1,
                "i": 0,
                "m": message,
                "st": 0,
                "len": 100,
                "channel_id": -1001,
                "order": order,
                "dev": dev,
            })
            .to_string();
            apply(
                &conn,
                &LocalWrite {
                    dev: "dev-a",
                    seq,
                    idx: 0,
                    op: "bpart",
                    key: "doc#1",
                    value: &value,
                    now_ms: order,
                },
            )
            .expect("本地 bpart 写点");
        };
        write_bpart(21, 901, 200, "dev-b");
        write_bpart(22, 902, 300, "dev-c");
        let rows: Vec<(i64, i64)> = conn
            .prepare(
                "SELECT copy_no, message_id FROM sync_video_part_backup
                  WHERE key = 'doc#1' AND part_no = 0 ORDER BY copy_no",
            )
            .expect("查备份")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("遍历")
            .map(|row| row.expect("备份行"))
            .collect();
        assert_eq!(
            rows,
            vec![(1, 900), (2, 902), (3, 901)],
            "本地备份保留 copy 1；新来的按 order 排到空槽且一份不丢"
        );
        // 回放同一份消息（更高 order）只抬版本，不新增行。
        write_bpart(23, 901, 400, "dev-b");
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_part_backup WHERE key = 'doc#1'",
                [],
                |row| row.get(0),
            )
            .expect("数备份");
        assert_eq!(count, 3, "同一消息重放不能产生第二行");
    }
}
