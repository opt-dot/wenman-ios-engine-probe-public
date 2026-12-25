//! P2-A：视频投影落库（base 表）。
//!
//! 设计 §10.2 / §11.9：v4 的投影是**派生数据**，只由已应用 op 写；v3 的
//! `video_items` / `video_parts` / `video_progress` / `video_views` 一行不动。
//!
//! 这里只做 SQL：不认频道、不读网络、不发通知。`SyncBus` 在应用一个段时把
//! 本模块的 `apply` 和 `sync_segment` / `sync_cursor` / `sync_partition_state`
//! 放进**同一个事务**，失败整段回滚。
//!
//! 合并规则（与内存 `VideoProjection` 一致）：
//! - title / meta / cover：LWW，order 大者胜；
//! - view+：G-counter，按 dev 累加；
//! - play：per-device register，`order` 大者胜；
//! - del/undel：每 key 的 `(deleted_order, deleted)` 寄存器，remove-wins 由读者判断；
//! - part/add：OR-set/幂等插入。
//!
//! `order` 是 SQL 关键字，`sync_video_play."order"` 必须带引号。

use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde_json::Value;

use crate::sync::bus::{OpEnvelope, VideoEntry, VideoProjection};

/// SQLite 版视频投影。无状态：每次调用都读写传入的连接/事务。
pub struct SqliteVideoProjection;

impl SqliteVideoProjection {
    /// 在事务里应用一条 op（失败由调用方回滚）。
    pub fn apply(conn: &Connection, order: u64, envelope: &OpEnvelope) -> Result<(), String> {
        apply(conn, order, envelope)
    }

    /// 读一个 key 的投影。
    pub fn load(conn: &Connection, key: &str) -> Result<Option<VideoEntry>, String> {
        load(conn, key)
    }

    /// 读整张投影（快照）。
    pub fn load_all(conn: &Connection) -> Result<VideoProjection, String> {
        load_all(conn)
    }

    /// 稳定状态哈希。
    pub fn state_hash(conn: &Connection) -> Result<String, String> {
        state_hash(conn)
    }
}

fn db(error: rusqlite::Error) -> String {
    format!("投影数据库：{error}")
}

fn ensure_video(conn: &Connection, key: &str, now: i64) -> Result<(), String> {
    conn.execute(
        "INSERT INTO sync_video (key, updated_at) VALUES (?1, ?2)
         ON CONFLICT(key) DO NOTHING",
        params![key, now],
    )
    .map_err(db)?;
    Ok(())
}

/// 这个 key 的墓碑 order（没删过 = None）。
fn tombstone_order(conn: &Connection, key: &str) -> Result<Option<i64>, String> {
    let row: Option<(i64, i64)> = conn
        .query_row(
            "SELECT deleted, deleted_order FROM sync_video WHERE key = ?1",
            params![key],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()
        .map_err(db)?;
    Ok(row.and_then(|(deleted, order)| {
        if deleted != 0 {
            Some(order.max(0))
        } else {
            None
        }
    }))
}

fn parse_i64(value: &str, op: &str) -> Result<i64, String> {
    serde_json::from_str::<i64>(value)
        .map_err(|error| format!("{op} 值不是整数：{error}"))
}

fn parse_play(value: &str) -> Result<i64, String> {
    if let Ok(position) = serde_json::from_str::<i64>(value) {
        if position < 0 {
            return Err(format!("play 位置为负：{position}"));
        }
        return Ok(position);
    }
    let parsed: Value = serde_json::from_str(value)
        .map_err(|error| format!("play 值不是整数或对象：{error}"))?;
    let position = parsed
        .get("pos")
        .and_then(Value::as_i64)
        .ok_or_else(|| "play 对象缺少 pos".to_string())?;
    if position < 0 {
        return Err(format!("play 位置为负：{position}"));
    }
    Ok(position)
}

fn parse_object(value: &str, op: &str) -> Result<Value, String> {
    let parsed: Value = serde_json::from_str(value)
        .map_err(|error| format!("{op} 值不是 JSON 对象：{error}"))?;
    if !parsed.is_object() {
        return Err(format!("{op} 值必须是 JSON 对象"));
    }
    Ok(parsed)
}

/// 远端 `add` / `part` 到达时，确保本地有一行 `sync_video_local` 读锚点。
///
/// 17A 之后本机 id 来自 `sync_video_local.id`（v3 `video_items` 退役）。远端
/// 投影收到 v4 的 key 时，本地只补一行**空壳本机行**：
/// - 不生成分片（分片仍以 `sync_video_part` 为准）；
/// - 不写 v3 表；
/// - 不因为缺锚点让书架丢行（这正是 14J `live_without_anchor` 的根因）。
pub(crate) fn ensure_local_anchor(
    conn: &Connection,
    key: &str,
    title: Option<&str>,
    now: i64,
) -> Result<(), String> {
    if !key.starts_with("doc#") {
        return Ok(());
    }
    let existing: Option<i64> = conn
        .query_row(
            "SELECT id FROM sync_video_local WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()
        .map_err(db)?;
    if let Some(id) = existing {
        if let Some(title) = title {
            conn.execute(
                "UPDATE sync_video_local SET title = ?1, updated_at = ?2
                  WHERE id = ?3 AND (title IS NULL OR title = '' OR title LIKE 'doc#%')",
                params![title, now, id],
            )
            .map_err(db)?;
        }
        return Ok(());
    }
    conn.execute(
        "INSERT INTO sync_video_local (key, title, status, created_at, updated_at)
         VALUES (?1, ?2, 'ok', ?3, ?3)
         ON CONFLICT(key) DO NOTHING",
        params![key, title.unwrap_or(key), now],
    )
    .map_err(db)?;
    Ok(())
}

/// meta 的三个字段各自 LWW：只更新 payload 里出现的字段，各自比较自己的 order。
fn apply_meta_fields(
    conn: &Connection,
    key: &str,
    value: &Value,
    order: i64,
    now: i64,
) -> Result<(), String> {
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
        conn.execute(
            &format!(
                "UPDATE sync_video
                    SET {column} = ?1, {order_column} = ?2, updated_at = ?3
                  WHERE key = ?4 AND {order_column} < ?2"
            ),
            params![field_value, order, now, key],
        )
        .map_err(db)?;
    }
    if any {
        conn.execute(
            "UPDATE sync_video SET meta_order = ?1
              WHERE key = ?2 AND meta_order < ?1",
            params![order, key],
        )
        .map_err(db)?;
    }
    Ok(())
}

fn channel_of(value: &Value) -> i64 {
    value
        .get("channel_id")
        .or_else(|| value.get("ch"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

/// 应用一条 op。调用方必须在事务里调用；失败时由调用方回滚。
pub fn apply(conn: &Connection, order: u64, envelope: &OpEnvelope) -> Result<(), String> {
    // VSYNC-01 / VSYNC-02：本机写点已经在业务事务里落过投影，但当时只有
    // `MAX(order)+1` 这个本地占位 order；段发出后回放自身 op 要把 LWW 字段的
    // order 校准成段 order（值相同/更高者胜，保证跨端最终收敛）。
    // `view+` 是 G-counter，本地已经加过一次，回放自身仍必须跳过，否则双计。
    let already_local =
        crate::sync::local_write::is_applied(conn, &envelope.dev, envelope.seq, envelope.idx)?;
    if already_local && envelope.op == "view+" {
        return Ok(());
    }
    if envelope.entity != "video" {
        return Err(format!("未知实体：{}", envelope.entity));
    }
    let key_raw = envelope.key.trim();
    if key_raw.is_empty() {
        return Err("key 为空".to_string());
    }
    let order_i64 =
        i64::try_from(order).map_err(|_| format!("order 超出 i64：{order}"))?;
    let now = envelope.authored_at;
    ensure_video(conn, key_raw, now)?;

    /*
     * 阶段 14D：alias。
     *
     * - `add`/`part` 打到 alias 上：master 已经有同字节数据，直接忽略（否则
     *   会把重复 key 的分片/元数据再灌一遍，书架上又冒出重复项）；
     * - 其余 op：先解析到 master，再按正常 LWW 应用（老客户端写到 alias 上的
     *   标题/进度不能丢，也不能和 master 分叉）；
     * - `del`/`undel` 永远按 master 处理。
     */
    let alias_of: Option<String> = conn
        .query_row(
            "SELECT NULLIF(alias_of, '') FROM sync_video WHERE key = ?1",
            [key_raw],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(db)?
        .flatten();
    if alias_of.is_some() && matches!(envelope.op.as_str(), "add" | "part") {
        return Ok(());
    }
    let resolved = if alias_of.is_some() || matches!(envelope.op.as_str(), "del" | "undel") {
        crate::sync::content::resolve_key(conn, key_raw)?
    } else {
        key_raw.to_string()
    };
    let key = if resolved != key_raw {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sync_video WHERE key = ?1)",
                [&resolved],
                |row| row.get::<_, i64>(0),
            )
            .map_err(db)?
            != 0;
        if exists {
            ensure_video(conn, &resolved, now)?;
            resolved
        } else {
            key_raw.to_string()
        }
    } else {
        key_raw.to_string()
    };
    let key = key.as_str();

    // 阶段 14D：超过 7 天 / 已清理的 undel 直接忽略（不阻断整段）。
    if envelope.op == "undel" {
        if crate::sync::content::ensure_undel_allowed(conn, key, now).is_err() {
            return Ok(());
        }
    }

    /*
     * 阶段 13B：tombstone remove-wins。
     *
     * `add` / `part` 是「把数据塞进投影」的两类 op。删除之后**旧**的 add/part
     * 再被应用（离线设备回来重放、重复段、别的设备的积压）不能把分片塞回来 ——
     * 否则 `sync_video_part` 会凭空长出来，compare 的 parts 也会跳动。
     *
     * 判据用 order：段的 (msg_id, idx) 已经内含全序，墓碑 order 更大就说明
     * 「删除比这条 op 晚」，这条 op 属于被删之前的世界。
     * 只看**严格更新**的 op（order 比墓碑大的 add/part 仍然应用，但 `deleted`
     * 不会被清掉 —— 唯一能清它的是 `undel`）。
     */
    if matches!(envelope.op.as_str(), "add" | "part") {
        if let Some(deleted_order) = tombstone_order(conn, key)? {
            if deleted_order > order_i64 {
                return Ok(());
            }
        }
    }

    match envelope.op.as_str() {
        "title" => {
            let title: String = serde_json::from_str(&envelope.value)
                .map_err(|error| format!("title 值不是字符串：{error}"))?;
            conn.execute(
                "UPDATE sync_video
                    SET title = ?1, title_order = ?2, updated_at = ?3
                  WHERE key = ?4 AND title_order < ?2",
                params![title, order_i64, now, key],
            )
            .map_err(db)?;
        }
        "view+" => {
            let delta = parse_i64(&envelope.value, "view+")?;
            if !(1..=1000).contains(&delta) {
                return Err(format!("view+ 数量非法：{delta}"));
            }
            conn.execute(
                "INSERT INTO sync_video_views (key, dev, n)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(key, dev) DO UPDATE SET n = sync_video_views.n + excluded.n",
                params![key, envelope.dev, delta],
            )
            .map_err(db)?;
        }
        "play" => {
            let position = parse_play(&envelope.value)?;
            conn.execute(
                "INSERT INTO sync_video_play (key, dev, pos_ms, \"order\")
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(key, dev) DO UPDATE SET
                     pos_ms = excluded.pos_ms,
                     \"order\" = excluded.\"order\"
                 WHERE excluded.\"order\" > sync_video_play.\"order\"",
                params![key, envelope.dev, position, order_i64],
            )
            .map_err(db)?;
        }
        "del" | "undel" => {
            let deleted = if envelope.op == "del" { 1i64 } else { 0i64 };
            conn.execute(
                "UPDATE sync_video
                    SET deleted_order = ?1, deleted = ?2,
                        deleted_at = CASE WHEN ?2 = 1 THEN ?3 ELSE 0 END,
                        updated_at = ?3
                  WHERE key = ?4 AND deleted_order < ?1",
                params![order_i64, deleted, now, key],
            )
            .map_err(db)?;
            if deleted == 1 {
                crate::sync::content::mark_aliases_deleted(conn, key, order_i64, now)?;
            } else {
                crate::sync::content::mark_aliases_undeleted(conn, key, order_i64, now)?;
            }
        }
        "meta" => {
            let value = parse_object(&envelope.value, "meta")?;
            apply_meta_fields(conn, key, &value, order_i64, now)?;
        }
        "cover" => {
            let value = parse_object(&envelope.value, "cover")?;
            let sha = value
                .get("h")
                .and_then(Value::as_str)
                .ok_or_else(|| "cover 缺少 h".to_string())?;
            // 设计 §6.9.1：h 是 8~64 位 hex；坏值必须整段拒绝（可用于回滚测试）。
            if !(8..=64).contains(&sha.len()) || !sha.chars().all(|ch| ch.is_ascii_hexdigit()) {
                return Err(format!("cover h 不是 8~64 位 hex：{sha}"));
            }
            let msg = value.get("m").and_then(Value::as_i64);
            conn.execute(
                "UPDATE sync_video
                    SET cover_msg = ?1, cover_sha = ?2, cover_order = ?3,
                        cover_dev = ?4, updated_at = ?5
                  WHERE key = ?6 AND cover_order < ?3",
                params![msg, sha, order_i64, envelope.dev, now, key],
            )
            .map_err(db)?;
        }
        "part" => {
            let value = parse_object(&envelope.value, "part")?;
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
            let channel_id = channel_of(&value);
            ensure_local_anchor(conn, key, None, now)?;
            // 分片也要 LWW：`order` 大者做主副本，输的一方降级成备份副本。
            // 以前是 `ON CONFLICT(key, part_no) DO NOTHING` —— 先写死的永远赢，
            // 另一台设备那份更新/还能用的拷贝被直接丢掉（V (5) 就栽在这）。
            let primary_changed = crate::video_local::upsert_part(
                conn,
                key,
                part_no,
                if channel_id != 0 { Some(channel_id) } else { None },
                message_id,
                byte_start,
                byte_len,
                &envelope.dev,
                order_i64,
            )
            .map_err(|error| error.to_string())?;
            if primary_changed {
                // 源换了：之前「源缺失」的结论已经过时，清掉让播放重新判定。
                let _ = crate::video_local::clear_state_by_key(conn, key);
            }
            // 第一条 part 到达后收敛同内容 key（add 时没分片的场景）。
            let _ = crate::sync::content::merge_on_part(conn, key, now)?;
        }
        "add" => {
            let value = parse_object(&envelope.value, "add")?;
            // 内容寻址要按 doc_id 数字排序才收敛：从 key 文本精确解析（Rust i64 不丢 19 位），
            // 不用任何 f64 中间值。key 仍是唯一业务键。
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
            // 阶段 14D：add 带 sha（和 sz）时先做内容寻址；同 sha 的 key 收敛到
            // doc_id 最小的 master，本 key 若是 loser 就不再灌元数据/分片。
            let sha = value
                .get("sha")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|sha| crate::sync::content::valid_content_sha(sha))
                .map(|sha| sha.to_ascii_lowercase());
            if let Some(sha) = sha.as_deref() {
                conn.execute(
                    "UPDATE sync_video SET sha = ?1 WHERE key = ?2",
                    params![sha, key],
                )
                .map_err(db)?;
                let has_pt = value
                    .get("pt")
                    .and_then(Value::as_array)
                    .map(|parts| !parts.is_empty())
                    .unwrap_or(false);
                if let Some(outcome) =
                    crate::sync::content::merge_on_add(conn, key, sha, has_pt, now)?
                {
                    if outcome.incoming_is_alias {
                        return Ok(());
                    }
                }
            }
            apply_meta_fields(conn, key, &value, order_i64, now)?;
            // 上传完成时把标题一起带在 add 里（设计 §6.9.1 只列了媒体字段；
            // 这是向后兼容的扩展字段 `ti`，老客户端会忽略）。否则新设备只看到
            // 一条没有标题的 add，得再等一条 title op。
            let add_title = value
                .get("ti")
                .or_else(|| value.get("title"))
                .and_then(Value::as_str);
            ensure_local_anchor(conn, key, add_title, now)?;
            if let Some(title) = add_title {
                conn.execute(
                    "UPDATE sync_video
                        SET title = ?1, title_order = ?2, updated_at = ?3
                      WHERE key = ?4 AND title_order < ?2",
                    params![title, order_i64, now, key],
                )
                .map_err(db)?;
            }
            let default_channel = channel_of(&value);
            if let Some(parts) = value.get("pt").and_then(Value::as_array) {
                for (index, part) in parts.iter().enumerate() {
                    let (message_id, byte_start, byte_len, channel_id) = if let Some(entry) =
                        part.as_array()
                    {
                        if entry.len() < 3 {
                            return Err(format!("add.pt[{index}] 少于 3 项"));
                        }
                        (
                            entry[0]
                                .as_i64()
                                .ok_or_else(|| format!("add.pt[{index}][0] 不是整数"))?,
                            entry[1]
                                .as_i64()
                                .ok_or_else(|| format!("add.pt[{index}][1] 不是整数"))?,
                            entry[2]
                                .as_i64()
                                .ok_or_else(|| format!("add.pt[{index}][2] 不是整数"))?,
                            entry
                                .get(3)
                                .and_then(Value::as_i64)
                                .unwrap_or(default_channel),
                        )
                    } else if let Some(object) = part.as_object() {
                        (
                            object
                                .get("m")
                                .and_then(Value::as_i64)
                                .ok_or_else(|| format!("add.pt[{index}].m 不是整数"))?,
                            object
                                .get("st")
                                .and_then(Value::as_i64)
                                .ok_or_else(|| format!("add.pt[{index}].st 不是整数"))?,
                            object
                                .get("len")
                                .and_then(Value::as_i64)
                                .ok_or_else(|| format!("add.pt[{index}].len 不是整数"))?,
                            object
                                .get("channel_id")
                                .or_else(|| object.get("ch"))
                                .and_then(Value::as_i64)
                                .unwrap_or(default_channel),
                        )
                    } else {
                        return Err(format!("add.pt[{index}] 不是数组或对象"));
                    };
                    conn.execute(
                        "INSERT INTO sync_video_part
                            (key, part_no, channel_id, message_id, byte_start, byte_len)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                         ON CONFLICT(key, part_no) DO NOTHING",
                        params![key, index as i64, channel_id, message_id, byte_start, byte_len],
                    )
                    .map_err(db)?;
                }
            }
        }
        "bpart" => {
            // 备份副本（copy_no > 0）的跨设备传播。
            //
            // 为什么单独一种 op、而不给 `part` 加个 `cp` 字段：老设备不认识 `cp` 会把它
            // 当主分片写进去，直接把它自己的分片集搞坏。新 op 类型老设备只会**跳过**
            // （见下面的兜底分支），安全。
            let value = parse_object(&envelope.value, "bpart")?;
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
            let channel_id = channel_of(&value);
            // P01 / VSYNC-17：接收端 bpart 也要 LWW，不能"先到先得"。
            // 版本信息取自 payload：`order` 大者新、`dev` 作同级 tie-break；
            // 老发送端不带这两个字段时退回信封的 authored_at / dev（同一份 op 在
            // 各端取值一致，仍能确定收敛）；最后再按消息身份定序。
            let payload_order = value.get("order").and_then(Value::as_i64).filter(|v| *v > 0);
            let payload_dev = value
                .get("dev")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty());
            let lww_dev = payload_dev.unwrap_or(envelope.dev.trim());
            let lww_order = payload_order
                .or_else(|| (envelope.authored_at > 0).then_some(envelope.authored_at))
                .unwrap_or(order_i64);
            ensure_local_anchor(conn, key, None, now)?;
            crate::video_local::add_backup_part_lww(
                conn,
                key,
                copy_no,
                part_no,
                channel_id,
                message_id as i32,
                byte_start,
                byte_len,
                lww_dev,
                lww_order,
            )
            .map_err(|error| error.to_string())?;
        }
        other => {
            // 前向兼容：更新的设备可能写出我们还不认识的 op 类型。
            // 以前这里直接 `Err`，会让**整段**同步包失败并无限重试 —— 一台老设备
            // 就能被一个新 op 卡死在原地。现在跳过并记账，段照常前进。
            eprintln!("wenman: 跳过不认识的同步 op「{other}」key={key}（前向兼容）");
            let _ = conn.execute(
                "INSERT INTO sync_anomaly (partition, kind, detail, created_at)
                 VALUES ('video', 'unknown-op', ?1, ?2)",
                params![format!("op={other} key={key} dev={}", envelope.dev), now],
            );
        }
    }
    Ok(())
}

fn row_entry(
    conn: &Connection,
    key: &str,
    title: Option<String>,
    title_order: i64,
    views_base: i64,
    play_base_ms: i64,
    deleted: i64,
    deleted_order: i64,
) -> Result<VideoEntry, String> {
    let mut views = std::collections::BTreeMap::new();
    let mut statement = conn
        .prepare("SELECT dev, n FROM sync_video_views WHERE key = ?1 ORDER BY dev")
        .map_err(db)?;
    let rows = statement
        .query_map(params![key], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
        .map_err(db)?;
    for row in rows {
        let (dev, n) = row.map_err(db)?;
        views.insert(dev, n.max(0) as u64);
    }

    let mut play = std::collections::BTreeMap::new();
    let mut statement = conn
        .prepare(
            "SELECT dev, pos_ms, \"order\" FROM sync_video_play
              WHERE key = ?1 ORDER BY dev",
        )
        .map_err(db)?;
    let rows = statement
        .query_map(params![key], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(db)?;
    for row in rows {
        let (dev, pos, order) = row.map_err(db)?;
        play.insert(dev, (order.max(0) as u64, pos));
    }

    Ok(VideoEntry {
        title: title.map(|value| (title_order.max(0) as u64, value)),
        views,
        views_base: views_base.max(0) as u64,
        play,
        play_base_ms: play_base_ms.max(0),
        deleted: if deleted != 0 {
            Some(deleted_order.max(0) as u64)
        } else {
            None
        },
    })
}

/// 读一个 key 的投影；没有该行返回 `None`。
pub fn load(conn: &Connection, key: &str) -> Result<Option<VideoEntry>, String> {
    let row = conn
        .query_row(
            "SELECT title, title_order, views_base, play_base_ms, deleted, deleted_order
               FROM sync_video WHERE key = ?1",
            params![key],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            },
        )
        .optional()
        .map_err(db)?;
    match row {
        Some((title, title_order, views_base, play_base, deleted, deleted_order)) => Ok(Some(
            row_entry(
                conn,
                key,
                title,
                title_order,
                views_base,
                play_base,
                deleted,
                deleted_order,
            )?,
        )),
        None => Ok(None),
    }
}

/// 把整张投影读成 `VideoProjection`（给 `SyncBus::snapshot` / 测试用）。
pub fn load_all(conn: &Connection) -> Result<VideoProjection, String> {
    let mut projection = VideoProjection::default();
    let mut statement = conn
        .prepare(
            "SELECT key, title, title_order, views_base, play_base_ms, deleted, deleted_order
               FROM sync_video ORDER BY key",
        )
        .map_err(db)?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })
        .map_err(db)?;
    for row in rows {
        let (key, title, title_order, views_base, play_base, deleted, deleted_order) =
            row.map_err(db)?;
        let entry = row_entry(
            conn,
            &key,
            title,
            title_order,
            views_base,
            play_base,
            deleted,
            deleted_order,
        )?;
        projection.entries.insert(key, entry);
    }
    Ok(projection)
}

/// 投影的稳定哈希：所有表按主键排序后 JSON，再 FNV-1a 64。
pub fn state_hash(conn: &Connection) -> Result<String, String> {
    let videos: Vec<Value> = {
        let mut statement = conn
            .prepare(
                "SELECT key, doc_id, sha, alias_of, title, duration_ms, width, height,
                        cover_msg, cover_sha, state_msg, deleted,
                        views_base, play_base_ms
                   FROM sync_video ORDER BY key",
            )
            .map_err(db)?;
        let rows = statement
            .query_map([], |row| {
                Ok(serde_json::json!({
                    "key": row.get::<_, String>(0)?,
                    "doc_id": row.get::<_, Option<i64>>(1)?,
                    "sha": row.get::<_, Option<String>>(2)?,
                    "alias_of": row.get::<_, Option<String>>(3)?,
                    "title": row.get::<_, Option<String>>(4)?,
                    "duration_ms": row.get::<_, Option<i64>>(5)?,
                    "width": row.get::<_, Option<i64>>(6)?,
                    "height": row.get::<_, Option<i64>>(7)?,
                    "cover_msg": row.get::<_, Option<i64>>(8)?,
                    "cover_sha": row.get::<_, Option<String>>(9)?,
                    "state_msg": row.get::<_, Option<i64>>(10)?,
                    "deleted": row.get::<_, i64>(11)?,
                    "views_base": row.get::<_, i64>(12)?,
                    "play_base_ms": row.get::<_, i64>(13)?,
                }))
            })
            .map_err(db)?;
        rows.map(|row| row.map_err(db)).collect::<Result<Vec<_>, _>>()?
    };

    let parts: Vec<Value> = {
        let mut statement = conn
            .prepare(
                "SELECT key, part_no, channel_id, message_id, byte_start, byte_len
                   FROM sync_video_part ORDER BY key, part_no",
            )
            .map_err(db)?;
        let rows = statement
            .query_map([], |row| {
                Ok(serde_json::json!({
                    "key": row.get::<_, String>(0)?,
                    "part_no": row.get::<_, i64>(1)?,
                    "channel_id": row.get::<_, Option<i64>>(2)?,
                    "message_id": row.get::<_, i64>(3)?,
                    "byte_start": row.get::<_, i64>(4)?,
                    "byte_len": row.get::<_, i64>(5)?,
                }))
            })
            .map_err(db)?;
        rows.map(|row| row.map_err(db)).collect::<Result<Vec<_>, _>>()?
    };

    let views: Vec<Value> = {
        let mut statement = conn
            .prepare("SELECT key, dev, n FROM sync_video_views ORDER BY key, dev")
            .map_err(db)?;
        let rows = statement
            .query_map([], |row| {
                Ok(serde_json::json!({
                    "key": row.get::<_, String>(0)?,
                    "dev": row.get::<_, String>(1)?,
                    "n": row.get::<_, i64>(2)?,
                }))
            })
            .map_err(db)?;
        rows.map(|row| row.map_err(db)).collect::<Result<Vec<_>, _>>()?
    };

    let play: Vec<Value> = {
        let mut statement = conn
            .prepare(
                "SELECT key, dev, pos_ms FROM sync_video_play
                  ORDER BY key, dev",
            )
            .map_err(db)?;
        let rows = statement
            .query_map([], |row| {
                Ok(serde_json::json!({
                    "key": row.get::<_, String>(0)?,
                    "dev": row.get::<_, String>(1)?,
                    "pos_ms": row.get::<_, i64>(2)?,
                }))
            })
            .map_err(db)?;
        rows.map(|row| row.map_err(db)).collect::<Result<Vec<_>, _>>()?
    };

    let json = serde_json::to_string(&serde_json::json!({
        "videos": videos,
        "parts": parts,
        "views": views,
        "play": play,
    }))
    .map_err(|error| format!("投影哈希序列化失败：{error}"))?;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in json.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    Ok(format!("{hash:016x}"))
}

#[cfg(test)]
mod tests {
    use super::*;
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
        apply(&tx, order, envelope).expect("apply");
        tx.commit().expect("提交");
    }

    /// 备份副本（`bpart`）能跨设备落库；不认识的 op 只跳过、不拖垮整段。
    #[test]
    fn bpart_is_applied_and_unknown_ops_are_skipped_forward_compatibly() {
        let (_dir, conn) = db();
        let key = "doc#4242";
        // 先建立本机锚点 + 一条主分片
        apply_one(&conn, 1, &env("add", key, "{\"sz\":100,\"doc\":4242}", "dev-a", 0));
        apply_one(
            &conn,
            2,
            &env(
                "part",
                key,
                "{\"i\":0,\"m\":900,\"st\":0,\"len\":100,\"channel_id\":-1001}",
                "dev-a",
                1,
            ),
        );
        // 远端传来一份备份副本（copy 1）
        apply_one(
            &conn,
            3,
            &env(
                "bpart",
                key,
                "{\"c\":1,\"i\":0,\"m\":901,\"st\":0,\"len\":100,\"channel_id\":-1001}",
                "dev-b",
                0,
            ),
        );
        let backups: Vec<(i64, i64, i64)> = conn
            .prepare("SELECT copy_no, part_no, message_id FROM sync_video_part_backup WHERE key = ?1")
            .expect("准备")
            .query_map([key], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .expect("查询")
            .filter_map(Result::ok)
            .collect();
        assert_eq!(backups, vec![(1, 0, 901)], "备份副本应当落库");

        // 更新的设备写了一种我们不认识的 op：必须跳过而不是报错。
        apply_one(&conn, 4, &env("shiny-new-op", key, "{}", "dev-c", 0));
        let anomalies: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_anomaly WHERE kind = 'unknown-op'",
                [],
                |row| row.get(0),
            )
            .expect("读 anomaly");
        assert_eq!(anomalies, 1, "不认识的 op 要记账备查");
    }

    fn backup_rows(conn: &Connection, key: &str) -> Vec<(i64, i64, i64, i64, String)> {
        let mut statement = conn
            .prepare(
                "SELECT copy_no, part_no, message_id, COALESCE(\"order\", 0), COALESCE(dev, '')
                   FROM sync_video_part_backup WHERE key = ?1 ORDER BY part_no, copy_no",
            )
            .expect("准备读备份");
        statement
            .query_map([key], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .expect("查询备份")
            .map(|row| row.expect("备份行"))
            .collect()
    }

    fn bpart_value(copy_no: i64, part_no: i64, message_id: i64, order: i64, dev: &str) -> String {
        serde_json::json!({
            "c": copy_no,
            "i": part_no,
            "m": message_id,
            "st": 0,
            "len": 100,
            "channel_id": -1001,
            "order": order,
            "dev": dev,
        })
        .to_string()
    }

    /// P01 / VSYNC-17：两端并发备份都选 copy 1 时，接收端按 payload order/dev 做
    /// LWW：高版本占请求的槽位，低版本换槽保留（先到消息不能被覆盖/丢弃）；
    /// 同一消息重放只抬版本、不产生第二行。
    #[test]
    fn bpart_conflict_uses_lww_and_keeps_every_backup() {
        let (_dir, conn) = db();
        let key = "doc#4242";
        apply_one(&conn, 1, &env("add", key, "{\"sz\":100}", "dev-a", 0));
        apply_one(&conn, 2, &env("part", key, "{\"i\":0,\"m\":900,\"st\":0,\"len\":100}", "dev-a", 1));

        // A 先到：copy 1 = msg 901（order=100）。
        apply_one(&conn, 30, &env("bpart", key, &bpart_value(1, 0, 901, 100, "dev-a"), "dev-a", 0));
        assert_eq!(
            backup_rows(&conn, key),
            vec![(1, 0, 901, 100, "dev-a".to_string())]
        );

        // B 后到但 order 更大：不能因为"先到先得"被塞到 copy 2；B 占 copy 1，
        // A 的消息必须保留（换到 copy 2），不能覆盖丢失。
        apply_one(&conn, 40, &env("bpart", key, &bpart_value(1, 0, 902, 200, "dev-b"), "dev-b", 0));
        assert_eq!(
            backup_rows(&conn, key),
            vec![
                (1, 0, 902, 200, "dev-b".to_string()),
                (2, 0, 901, 100, "dev-a".to_string()),
            ],
            "高 order 占 copy 1；先到消息换槽保留"
        );

        // 更旧的第 3 份迟到：版本最低 → copy 3，同样不能丢。
        apply_one(&conn, 50, &env("bpart", key, &bpart_value(1, 0, 900, 50, "dev-c"), "dev-c", 0));
        assert_eq!(
            backup_rows(&conn, key),
            vec![
                (1, 0, 902, 200, "dev-b".to_string()),
                (2, 0, 901, 100, "dev-a".to_string()),
                (3, 0, 900, 50, "dev-c".to_string()),
            ]
        );

        // 同一消息身份重放（order 被抬高）：原地抬 order/dev，不新增行；
        // 版本超过后重新排到 copy 1。
        apply_one(&conn, 60, &env("bpart", key, &bpart_value(1, 0, 901, 300, "dev-a"), "dev-a", 0));
        assert_eq!(
            backup_rows(&conn, key),
            vec![
                (1, 0, 901, 300, "dev-a".to_string()),
                (2, 0, 902, 200, "dev-b".to_string()),
                (3, 0, 900, 50, "dev-c".to_string()),
            ],
            "同消息重放不能产生第二行；抬版本后成为最新"
        );
    }

    /// P01 / VSYNC-17：同一组 bpart 以任何顺序到达，最终 copy_no -> 消息映射一致。
    /// order 相同时按 dev 字典序大者优先，再按消息身份兜底。
    #[test]
    fn bpart_lww_is_deterministic_regardless_of_arrival_order() {
        let key = "doc#4242";
        let ops: Vec<(&str, String)> = vec![
            ("dev-a", bpart_value(1, 0, 901, 100, "dev-a")),
            ("dev-b", bpart_value(1, 0, 902, 100, "dev-b")),
            ("dev-z", bpart_value(1, 0, 903, 50, "dev-z")),
        ];
        let orderings: [[usize; 3]; 4] = [[0, 1, 2], [2, 1, 0], [1, 2, 0], [1, 0, 2]];
        let mut expected: Option<Vec<(i64, i64, i64, i64, String)>> = None;
        for (round, ordering) in orderings.iter().enumerate() {
            let (_dir, conn) = db();
            apply_one(&conn, 1, &env("add", key, "{\"sz\":100}", "dev-a", 0));
            for (step, index) in ordering.iter().enumerate() {
                let (dev, value) = &ops[*index];
                apply_one(
                    &conn,
                    10 + round as u64 * 10 + step as u64,
                    &env("bpart", key, value, dev, 0),
                );
            }
            let rows = backup_rows(&conn, key);
            // order 100 的 dev-b > dev-a，dev-z 的 order 最低。
            assert_eq!(
                rows,
                vec![
                    (1, 0, 902, 100, "dev-b".to_string()),
                    (2, 0, 901, 100, "dev-a".to_string()),
                    (3, 0, 903, 50, "dev-z".to_string()),
                ],
                "到达顺序 {ordering:?} 下结果必须一致"
            );
            if let Some(expected) = &expected {
                assert_eq!(&rows, expected, "不同到达顺序的结果必须完全一致");
            } else {
                expected = Some(rows);
            }
        }
    }

    /// P01 / VSYNC-17：本地已登记的备份（没有 order/dev 元数据）优先保留原槽位；
    /// 远端 bpart 不能顶掉它，只能拿下一个空槽。
    #[test]
    fn bpart_lww_does_not_displace_a_local_backup_without_metadata() {
        let (_dir, conn) = db();
        let key = "doc#4242";
        apply_one(&conn, 1, &env("add", key, "{\"sz\":100}", "dev-a", 0));
        // 本机上传后先由 register_backup_part 落了一行（老路径没有 order/dev）。
        crate::video_local::add_backup_part_by_key(&conn, key, 1, 0, -1001, 900, 0, 100)
            .expect("本地备份");
        // 远端并发备份也请求 copy 1、order 很大。
        apply_one(&conn, 40, &env("bpart", key, &bpart_value(1, 0, 901, 999, "dev-z"), "dev-z", 0));
        assert_eq!(
            backup_rows(&conn, key),
            vec![
                (1, 0, 900, 0, String::new()),
                (2, 0, 901, 999, "dev-z".to_string()),
            ],
            "本地备份优先保留 copy 1，远端备份保留到 copy 2"
        );
    }

    /// P01 / VSYNC-17：多片备份按 (key, part_no) 各自确定性排序；两端并发备份时
    /// 同一份备份的各片仍落在同一个 copy_no 上（copy 1 = 高版本 B，copy 2 = A）。
    #[test]
    fn bpart_lww_keeps_multipart_copies_coherent() {
        let (_dir, conn) = db();
        let key = "doc#4242";
        apply_one(&conn, 1, &env("add", key, "{\"sz\":100}", "dev-a", 0));
        apply_one(&conn, 2, &env("part", key, "{\"i\":0,\"m\":800,\"st\":0,\"len\":50}", "dev-a", 0));
        apply_one(&conn, 3, &env("part", key, "{\"i\":1,\"m\":801,\"st\":50,\"len\":50}", "dev-a", 0));

        // 到达顺序故意打乱：A 的 part0、B 的 part1、A 的 part1、B 的 part0。
        let a0 = bpart_value(1, 0, 1001, 100, "dev-a");
        let a1 = bpart_value(1, 1, 1002, 100, "dev-a");
        let b0 = bpart_value(1, 0, 2001, 200, "dev-b");
        let b1 = bpart_value(1, 1, 2002, 200, "dev-b");
        apply_one(&conn, 10, &env("bpart", key, &a0, "dev-a", 0));
        apply_one(&conn, 20, &env("bpart", key, &b1, "dev-b", 0));
        apply_one(&conn, 30, &env("bpart", key, &a1, "dev-a", 0));
        apply_one(&conn, 40, &env("bpart", key, &b0, "dev-b", 0));

        assert_eq!(
            backup_rows(&conn, key),
            vec![
                (1, 0, 2001, 200, "dev-b".to_string()),
                (2, 0, 1001, 100, "dev-a".to_string()),
                (1, 1, 2002, 200, "dev-b".to_string()),
                (2, 1, 1002, 100, "dev-a".to_string()),
            ],
            "两端并发多片备份：copy 1 整份属 B，copy 2 整份属 A"
        );
    }

    /// P01 / VSYNC-17：老发送端 bpart 不带 payload order/dev 时，用信封的
    /// authored_at / dev 兜底，仍需按同一套 LWW 收敛。
    #[test]
    fn bpart_without_payload_version_falls_back_to_envelope() {
        let (_dir, conn) = db();
        let key = "doc#4242";
        apply_one(&conn, 1, &env("add", key, "{\"sz\":100}", "dev-a", 0));
        let mut older = env(
            "bpart",
            key,
            "{\"c\":1,\"i\":0,\"m\":901,\"st\":0,\"len\":100,\"channel_id\":-1001}",
            "dev-b",
            0,
        );
        older.authored_at = 1_700_000_000_100;
        apply_one(&conn, 20, &older);
        let mut newer = env(
            "bpart",
            key,
            "{\"c\":1,\"i\":0,\"m\":902,\"st\":0,\"len\":100,\"channel_id\":-1001}",
            "dev-c",
            0,
        );
        newer.authored_at = 1_700_000_000_500;
        apply_one(&conn, 30, &newer);
        assert_eq!(
            backup_rows(&conn, key),
            vec![
                (1, 0, 902, 1_700_000_000_500, "dev-c".to_string()),
                (2, 0, 901, 1_700_000_000_100, "dev-b".to_string()),
            ],
            "缺 payload order/dev 时按 authored_at/dev 兜底"
        );
    }

    #[test]
    fn same_content_add_merges_to_one_master_and_alias_writes_go_to_master() {
        let (_dir, conn) = db();
        let sha = "e".repeat(64);
        let big = env(
            "add",
            "doc#200",
            &format!("{{\"sha\":\"{sha}\",\"ti\":\"B\",\"pt\":[[901,0,10]]}}"),
            "dev-b",
            0,
        );
        apply_one(&conn, 10, &big);
        let small = env(
            "add",
            "doc#100",
            &format!("{{\"sha\":\"{sha}\",\"ti\":\"A\",\"pt\":[[902,0,10]]}}"),
            "dev-c",
            0,
        );
        apply_one(&conn, 20, &small);
        let alias: Option<String> = conn
            .query_row(
                "SELECT alias_of FROM sync_video WHERE key = 'doc#200'",
                [],
                |row| row.get(0),
            )
            .expect("alias");
        assert_eq!(alias.as_deref(), Some("doc#100"));
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM sync_video_alias", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect("账本"),
            1
        );
        // alias 上的 title 解析到 master；alias 的 add/part 不再落库。
        apply_one(&conn, 30, &env("title", "doc#200", "\"alias 标题\"", "dev-b", 0));
        let master_title: String = conn
            .query_row(
                "SELECT title FROM sync_video WHERE key = 'doc#100'",
                [],
                |row| row.get(0),
            )
            .expect("master 标题");
        assert_eq!(master_title, "alias 标题");
        apply_one(
            &conn,
            40,
            &env("part", "doc#200", "{\"i\":9,\"m\":999,\"st\":0,\"len\":1}", "dev-b", 0),
        );
        let alias_parts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_part WHERE key = 'doc#200'",
                [],
                |row| row.get(0),
            )
            .expect("alias 分片");
        assert_eq!(alias_parts, 1, "add 带的分片还在，part op 不再新增");
    }

    #[test]
    fn undel_after_the_window_is_ignored_instead_of_blocking_the_segment() {
        let (_dir, conn) = db();
        let now = 1_700_000_000_000i64;
        let mut del = env("del", "doc#1", "null", "dev-a", 0);
        del.authored_at = now;
        apply_one(&conn, 50, &del);
        let mut late = env("undel", "doc#1", "null", "dev-b", 0);
        late.authored_at = now + crate::sync::content::UNDEL_WINDOW_MS + 1;
        // 不报错（否则整段被拒），但墓碑保持
        let tx = conn.unchecked_transaction().expect("事务");
        apply(&tx, 60, &late).expect("过期 undel 忽略");
        tx.commit().expect("提交");
        let deleted: i64 = conn
            .query_row(
                "SELECT deleted FROM sync_video WHERE key = 'doc#1'",
                [],
                |row| row.get(0),
            )
            .expect("墓碑");
        assert_eq!(deleted, 1);
    }

    #[test]
    fn part_rows_remember_the_uploading_device_for_cleanup() {
        let (_dir, conn) = db();
        apply_one(
            &conn,
            10,
            &env(
                "part",
                "doc#9",
                "{\"i\":0,\"m\":901,\"st\":0,\"len\":10}",
                "dev-uploader",
                0,
            ),
        );
        let dev: Option<String> = conn
            .query_row(
                "SELECT dev FROM sync_video_part WHERE key = 'doc#9'",
                [],
                |row| row.get(0),
            )
            .expect("dev");
        assert_eq!(dev.as_deref(), Some("dev-uploader"));
    }

    #[test]
    fn title_views_play_del_follow_their_merge_rules() {
        let (_dir, conn) = db();
        apply_one(&conn, 10, &env("title", "doc#1", "\"旧\"", "dev-a", 0));
        apply_one(&conn, 20, &env("title", "doc#1", "\"新\"", "dev-b", 0));
        // 回来的旧 order 不能覆盖
        apply_one(&conn, 15, &env("title", "doc#1", "\"更旧\"", "dev-a", 0));

        apply_one(&conn, 30, &env("view+", "doc#1", "2", "dev-a", 0));
        apply_one(&conn, 31, &env("view+", "doc#1", "3", "dev-b", 0));
        apply_one(&conn, 32, &env("view+", "doc#1", "1", "dev-a", 0));

        apply_one(&conn, 40, &env("play", "doc#1", "1000", "dev-a", 0));
        apply_one(&conn, 41, &env("play", "doc#1", "2000", "dev-b", 0));
        apply_one(&conn, 35, &env("play", "doc#1", "500", "dev-a", 0));

        let entry = load(&conn, "doc#1").expect("读").expect("有行");
        assert_eq!(entry.title.as_ref().map(|(_, value)| value.as_str()), Some("新"));
        assert_eq!(entry.views["dev-a"], 3);
        assert_eq!(entry.views["dev-b"], 3);
        assert_eq!(entry.play["dev-a"].1, 1000, "旧 order 的 play 不能覆盖");
        assert_eq!(entry.play["dev-b"].1, 2000);
        assert!(entry.deleted.is_none());

        apply_one(&conn, 50, &env("del", "doc#1", "null", "dev-a", 0));
        apply_one(&conn, 60, &env("undel", "doc#1", "null", "dev-b", 0));
        apply_one(&conn, 55, &env("del", "doc#1", "null", "dev-a", 0));
        assert!(load(&conn, "doc#1").expect("读").expect("有行").deleted.is_none());
    }

    /// 阶段 13B：tombstone remove-wins —— 删除之后到达的**旧** add/part 不能把
    /// 分片塞回来；删除之后（order 更大）的 add/part 仍然应用，但 deleted 不清。
    #[test]
    fn old_add_and_part_do_not_revive_a_deleted_key() {
        let (_dir, conn) = db();
        apply_one(&conn, 50, &env("del", "doc#1", "null", "dev-a", 0));
        // 旧 add（order 40）与旧 part（order 41）都必须被跳过
        apply_one(
            &conn,
            40,
            &env(
                "add",
                "doc#1",
                "{\"du\":1000,\"sz\":10,\"pt\":[[901,0,10]]}",
                "dev-a",
                0,
            ),
        );
        apply_one(
            &conn,
            41,
            &env("part", "doc#1", "{\"i\":5,\"m\":902,\"st\":0,\"len\":10}", "dev-a", 0),
        );
        let parts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_part WHERE key = 'doc#1'",
                [],
                |row| row.get(0),
            )
            .expect("数分片");
        assert_eq!(parts, 0, "删除之前的旧 add/part 不能复活分片");
        let entry = load(&conn, "doc#1").expect("读").expect("有行");
        assert!(entry.deleted.is_some(), "deleted 不能被旧 op 清掉");
        // 删除之后的新 part（order 60）照常应用
        apply_one(
            &conn,
            60,
            &env("part", "doc#1", "{\"i\":0,\"m\":903,\"st\":0,\"len\":10}", "dev-a", 0),
        );
        let parts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_part WHERE key = 'doc#1'",
                [],
                |row| row.get(0),
            )
            .expect("数分片");
        assert_eq!(parts, 1, "删除之后的新 part 仍然入库（诊断）");
        assert!(load(&conn, "doc#1").expect("读").expect("有行").deleted.is_some());
    }

    #[test]
    fn meta_cover_and_parts_are_idempotent() {
        let (_dir, conn) = db();
        apply_one(
            &conn,
            10,
            &env("meta", "doc#1", "{\"du\":1000,\"w\":1920,\"h\":1080}", "dev-a", 0),
        );
        apply_one(
            &conn,
            20,
            &env("cover", "doc#1", "{\"m\":99,\"h\":\"deadbeef\",\"s\":10}", "dev-a", 0),
        );
        apply_one(
            &conn,
            30,
            &env("part", "doc#1", "{\"i\":0,\"m\":901,\"st\":0,\"len\":10}", "dev-a", 0),
        );
        apply_one(
            &conn,
            31,
            &env("part", "doc#1", "{\"i\":0,\"m\":901,\"st\":0,\"len\":10}", "dev-a", 0),
        );
        apply_one(
            &conn,
            40,
            &env(
                "add",
                "doc#2",
                "{\"du\":2000,\"w\":1280,\"h\":720,\"pt\":[[902,0,100],[903,100,200]]}",
                "dev-a",
                0,
            ),
        );

        let (du, w, h, cover_msg, cover_sha): (i64, i64, i64, i64, String) = conn
            .query_row(
                "SELECT duration_ms, width, height, cover_msg, cover_sha
                   FROM sync_video WHERE key = 'doc#1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .expect("读 meta/cover");
        assert_eq!((du, w, h), (1000, 1920, 1080));
        assert_eq!(cover_msg, 99);
        assert_eq!(cover_sha, "deadbeef");

        let parts: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_video_part WHERE key = 'doc#1'", [], |row| {
                row.get(0)
            })
            .expect("数 part");
        assert_eq!(parts, 1, "同 part_no 重复写必须幂等");
        let add_parts: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_video_part WHERE key = 'doc#2'", [], |row| {
                row.get(0)
            })
            .expect("数 add part");
        assert_eq!(add_parts, 2);
    }

    /// 同一部片被两台设备各转存一次（真机 V (5)：手机 `msg 1869` / 桌面 `msg 1889`）。
    ///
    /// 旧的投影是 `ON CONFLICT DO NOTHING`，先写死的永远赢、另一份被丢掉；
    /// 现在必须：order 大者做主副本，输的那份进备份副本，行数永远只有 1。
    #[test]
    fn part_conflict_keeps_losing_copy_as_backup() {
        let (_dir, conn) = db();
        apply_one(
            &conn,
            30,
            &env("part", "doc#9", "{\"i\":0,\"m\":1869,\"st\":0,\"len\":100}", "dev-a", 0),
        );
        let (primary, order): (i64, i64) = conn
            .query_row(
                "SELECT message_id, \"order\" FROM sync_video_part
                  WHERE key = 'doc#9' AND part_no = 0",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("主副本");
        assert_eq!((primary, order), (1869, 30));

        // 后到的 order 更大 → 顶上去，先到的那份降级成备份（不能丢）
        apply_one(
            &conn,
            40,
            &env("part", "doc#9", "{\"i\":0,\"m\":1889,\"st\":0,\"len\":100}", "dev-b", 0),
        );
        let primary: i64 = conn
            .query_row(
                "SELECT message_id FROM sync_video_part WHERE key = 'doc#9' AND part_no = 0",
                [],
                |row| row.get(0),
            )
            .expect("主副本");
        assert_eq!(primary, 1889, "order 大的做主副本");
        let backup: i64 = conn
            .query_row(
                "SELECT message_id FROM sync_video_part_backup WHERE key = 'doc#9'",
                [],
                |row| row.get(0),
            )
            .expect("输掉的那份必须留下");
        assert_eq!(backup, 1869);

        // 更旧的 op 迟到 → 主副本不动，只多一条备份
        apply_one(
            &conn,
            20,
            &env("part", "doc#9", "{\"i\":0,\"m\":1700,\"st\":0,\"len\":100}", "dev-c", 0),
        );
        let primary: i64 = conn
            .query_row(
                "SELECT message_id FROM sync_video_part WHERE key = 'doc#9' AND part_no = 0",
                [],
                |row| row.get(0),
            )
            .expect("主副本");
        assert_eq!(primary, 1889, "旧 op 不能顶掉新主副本");
        let backups: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_part_backup WHERE key = 'doc#9'",
                [],
                |row| row.get(0),
            )
            .expect("数备份");
        assert_eq!(backups, 2);

        // 同一条消息重放 → 幂等，主副本不变、备份不重复
        apply_one(
            &conn,
            50,
            &env("part", "doc#9", "{\"i\":0,\"m\":1889,\"st\":0,\"len\":100}", "dev-b", 0),
        );
        let backups: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_part_backup WHERE key = 'doc#9'",
                [],
                |row| row.get(0),
            )
            .expect("数备份");
        assert_eq!(backups, 2, "重复送达不能再登记一条备份");
        let parts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_part WHERE key = 'doc#9'",
                [],
                |row| row.get(0),
            )
            .expect("数分片");
        assert_eq!(parts, 1, "冲突绝不能凭空多挂一个 part_no");
    }

    /// 主副本换了 → 「源缺失」标记必须作废，否则整部片永远显示缺源。
    #[test]
    fn part_conflict_clears_broken_marker() {
        let (_dir, conn) = db();
        apply_one(
            &conn,
            30,
            &env("part", "doc#9", "{\"i\":0,\"m\":1869,\"st\":0,\"len\":100}", "dev-a", 0),
        );
        conn.execute(
            "INSERT INTO sync_video_local_state (key, code, detail, noted_at)
             VALUES ('doc#9', 'BROKEN_NO_SOURCE', '消息缺失', 1)",
            [],
        )
        .expect("写标记");
        let before: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_local_state WHERE key = 'doc#9'",
                [],
                |row| row.get(0),
            )
            .expect("数标记");
        assert_eq!(before, 1);

        // 更旧的分片 op：源没变，标记要留着
        apply_one(
            &conn,
            10,
            &env("part", "doc#9", "{\"i\":0,\"m\":1700,\"st\":0,\"len\":100}", "dev-c", 0),
        );
        let kept: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_local_state WHERE key = 'doc#9'",
                [],
                |row| row.get(0),
            )
            .expect("数标记");
        assert_eq!(kept, 1, "源没换，结论不能被旧 op 清掉");

        // 主副本真的换了 → 标记作废
        apply_one(
            &conn,
            40,
            &env("part", "doc#9", "{\"i\":0,\"m\":1889,\"st\":0,\"len\":100}", "dev-b", 0),
        );
        let after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_local_state WHERE key = 'doc#9'",
                [],
                |row| row.get(0),
            )
            .expect("数标记");
        assert_eq!(after, 0, "主副本换了要清掉「源缺失」让播放重新判定");
    }

    #[test]
    fn meta_per_field_order_is_independent() {
        let (_dir, conn) = db();
        apply_one(
            &conn,
            20,
            &env("meta", "doc#1", "{\"du\":1000}", "dev-a", 0),
        );
        // width 的 order 更低，仍应生效（单 meta_order 会挡住它）
        apply_one(
            &conn,
            10,
            &env("meta", "doc#1", "{\"w\":1920}", "dev-a", 1),
        );
        // 同字段低 order 不能覆盖高 order
        apply_one(
            &conn,
            15,
            &env("meta", "doc#1", "{\"du\":999}", "dev-a", 2),
        );
        let (du, w, du_order, w_order): (i64, i64, i64, i64) = conn
            .query_row(
                "SELECT duration_ms, width, duration_order, width_order
                   FROM sync_video WHERE key = 'doc#1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("读 meta");
        assert_eq!((du, w), (1000, 1920));
        assert_eq!((du_order, w_order), (20, 10));
    }

    #[test]
    fn part_and_add_store_the_real_channel_id() {
        let (_dir, conn) = db();
        apply_one(
            &conn,
            10,
            &env(
                "part",
                "doc#1",
                "{\"i\":0,\"m\":901,\"st\":0,\"len\":10,\"channel_id\":-100777}",
                "dev-a",
                0,
            ),
        );
        apply_one(
            &conn,
            20,
            &env(
                "add",
                "doc#2",
                "{\"pt\":[[902,0,100,-100888],[903,100,200,-100888]]}",
                "dev-a",
                0,
            ),
        );
        let channel_1: i64 = conn
            .query_row(
                "SELECT channel_id FROM sync_video_part WHERE key = 'doc#1' AND part_no = 0",
                [],
                |row| row.get(0),
            )
            .expect("读 part channel");
        assert_eq!(channel_1, -100777);
        let channels: Vec<i64> = {
            let mut statement = conn
                .prepare(
                    "SELECT channel_id FROM sync_video_part
                      WHERE key = 'doc#2' ORDER BY part_no",
                )
                .expect("查 add parts");
            statement
                .query_map([], |row| row.get(0))
                .expect("遍历")
                .flatten()
                .collect()
        };
        assert_eq!(channels, vec![-100888, -100888]);
    }

    #[test]
    fn play_zero_register_does_not_override_base_position() {
        let (_dir, conn) = db();
        conn.execute(
            "INSERT INTO sync_video (key, views_base, play_base_ms, updated_at)
             VALUES ('doc#zero', 0, 600000, 1)",
            [],
        )
        .expect("base");
        // 新设备打开但还没播：post=0，order 更高
        apply_one(&conn, 20, &env("play", "doc#zero", "0", "dev-new", 0));
        let projection = load_all(&conn).expect("load");
        assert_eq!(
            projection.play_position("doc#zero"),
            Some(600_000),
            "play=0 不能覆盖 v3 的 10:00"
        );

        // 真正播到 12:00 才覆盖
        apply_one(&conn, 30, &env("play", "doc#zero", "720000", "dev-new", 0));
        let projection = load_all(&conn).expect("load2");
        assert_eq!(projection.play_position("doc#zero"), Some(720_000));

        // 没有 base、只有 play=0：显示 0，而不是 null/600000
        conn.execute(
            "INSERT INTO sync_video (key, updated_at) VALUES ('doc#empty', 1)",
            [],
        )
        .expect("empty");
        apply_one(&conn, 40, &env("play", "doc#empty", "0", "dev-new", 0));
        let projection = load_all(&conn).expect("load3");
        assert_eq!(projection.play_position("doc#empty"), Some(0));
    }

    #[test]
    fn add_can_carry_the_initial_title() {
        let (_dir, conn) = db();
        apply_one(
            &conn,
            10,
            &env(
                "add",
                "doc#42",
                "{\"ti\":\"上传标题\",\"du\":1000,\"pt\":[[901,0,100,-100777]]}",
                "dev-a",
                0,
            ),
        );
        let (title, duration): (String, i64) = conn
            .query_row(
                "SELECT title, duration_ms FROM sync_video WHERE key = 'doc#42'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("读 add 标题");
        assert_eq!((title.as_str(), duration), ("上传标题", 1000));
        let parts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_part WHERE key = 'doc#42'",
                [],
                |row| row.get(0),
            )
            .expect("数 part");
        assert_eq!(parts, 1);
        // 阶段 17A：远端 add 必须建本机读锚点，否则书架看不到它。
        let (anchor_key, anchor_title, anchor_parts): (String, String, i64) = conn
            .query_row(
                "SELECT key, title, (SELECT COUNT(*) FROM sync_video_part p
                                      WHERE p.key = sync_video_local.key)
                   FROM sync_video_local WHERE key = 'doc#42'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("本机锚点");
        assert_eq!(anchor_key, "doc#42");
        assert_eq!(anchor_title, "上传标题");
        assert_eq!(anchor_parts, 1, "锚点跟着 part 一起登记");
        let v4_doc: Option<i64> = conn
            .query_row("SELECT doc_id FROM sync_video WHERE key = 'doc#42'", [], |row| {
                row.get(0)
            })
            .expect("v4 doc_id");
        assert_eq!(v4_doc, Some(42), "v4 行也要回填 doc_id");
    }

    #[test]
    fn base_plus_v4_increment_and_play_fallback() {
        let (_dir, conn) = db();
        conn.execute(
            "INSERT INTO sync_video (key, views_base, play_base_ms, updated_at)
             VALUES ('doc#1', 100, 600000, 1)",
            [],
        )
        .expect("base");
        apply_one(&conn, 10, &env("view+", "doc#1", "5", "dev-a", 0));
        apply_one(&conn, 20, &env("play", "doc#1", "720000", "dev-a", 1));
        let projection = load_all(&conn).expect("load");
        let entry = &projection.entries["doc#1"];
        assert_eq!(entry.views_base, 100);
        assert_eq!(entry.views["dev-a"], 5);
        assert_eq!(entry.play_base_ms, 600_000);
        assert_eq!(entry.play["dev-a"].1, 720_000);
        assert_eq!(projection.view_count("doc#1"), 105, "显示 = base + v4");
        assert_eq!(
            projection.play_position("doc#1"),
            Some(720_000),
            "有 v4 register 时用 register"
        );

        conn.execute(
            "INSERT INTO sync_video (key, views_base, play_base_ms, updated_at)
             VALUES ('doc#2', 7, 60000, 1)",
            [],
        )
        .expect("base2");
        let projection = load_all(&conn).expect("load2");
        assert_eq!(projection.view_count("doc#2"), 7);
        assert_eq!(
            projection.play_position("doc#2"),
            Some(60_000),
            "没有 v4 register 时回退 base"
        );
    }

    #[test]
    fn bad_op_rejects_whole_apply_but_unknown_op_is_skipped() {
        let (_dir, conn) = db();
        let tx = conn.unchecked_transaction().expect("事务");
        apply(&tx, 10, &env("title", "doc#1", "\"x\"", "dev-a", 0)).expect("第一条");
        let error = apply(
            &tx,
            11,
            &env("cover", "doc#1", "{\"m\":1,\"h\":\"zz\"}", "dev-a", 1),
        )
        .expect_err("坏 cover 必须报错");
        assert!(error.contains("cover"), "{error}");
        drop(tx); // 回滚：第一条也不能留下
        assert!(load(&conn, "doc#1").expect("读").is_none());

        // 不认识的 op 现在是**跳过**（前向兼容）：新设备写的 op 不能把老设备的
        // 整段同步卡死在原地，只记一条 anomaly。
        let tx = conn.unchecked_transaction().expect("事务");
        apply(&tx, 10, &env("bogus", "doc#1", "1", "dev-a", 0)).expect("未知 op 跳过，不报错");
        tx.commit().expect("提交");
        let anomalies: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_anomaly WHERE kind = 'unknown-op'",
                [],
                |row| row.get(0),
            )
            .expect("读 anomaly");
        assert_eq!(anomalies, 1);
    }

    #[test]
    fn state_hash_is_stable_and_order_independent() {
        let (_dir, conn_a) = db();
        let (_dir_b, conn_b) = db();
        // 相同 op，不同应用顺序；title 的最终 order 更大者相同。
        apply_one(&conn_a, 20, &env("title", "doc#1", "\"新\"", "dev-b", 0));
        apply_one(&conn_a, 10, &env("title", "doc#1", "\"旧\"", "dev-a", 0));
        apply_one(&conn_b, 10, &env("title", "doc#1", "\"旧\"", "dev-a", 0));
        apply_one(&conn_b, 20, &env("title", "doc#1", "\"新\"", "dev-b", 0));
        apply_one(&conn_a, 30, &env("view+", "doc#1", "1", "dev-a", 0));
        apply_one(&conn_b, 30, &env("view+", "doc#1", "1", "dev-a", 0));

        assert_eq!(
            state_hash(&conn_a).expect("hash a"),
            state_hash(&conn_b).expect("hash b")
        );
        assert_eq!(state_hash(&conn_a).expect("hash 2"), state_hash(&conn_a).expect("hash 3"));
    }

    #[test]
    fn load_all_restores_every_entry_from_db() {
        let (_dir, conn) = db();
        apply_one(&conn, 10, &env("title", "doc#1", "\"A\"", "dev-a", 0));
        apply_one(&conn, 20, &env("title", "doc#2", "\"B\"", "dev-b", 0));
        let projection = load_all(&conn).expect("load_all");
        assert_eq!(projection.entries.len(), 2);
        assert_eq!(
            projection.entries["doc#1"].title.as_ref().map(|(_, value)| value.as_str()),
            Some("A")
        );
    }
}
