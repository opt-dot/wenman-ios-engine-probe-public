//! 阶段 12B-2C：切读前的**一次性 reconcile**（v3 ↔ v4 对齐）。
//!
//! ## 为什么需要它
//!
//! 12B-2B 的双读收尾是 `diff_count=5`：3 条 `unknown`（title/cover/duration 被 **v3
//! 系统写点**改了，v4 没有 op）+ 2 条 `base`（views/play 的 v3 回写）。切读前必须
//! 把这些差清零，而不是把 `unknown` 改个名字。
//!
//! 做法：**先冻结 v3 系统写点**（`sync.freeze_v3_system=1`，见 `sync_shadow`），
//! 再跑这个模块，把“冻结时还剩下的差”一次性抹平：
//!
//! | 字段 | 方向 | 手段 |
//! |---|---|---|
//! | title | v4 ← v3 | 写一条 `title` op（受 LWW order 约束，不直接改表） |
//! | cover | v4 ← v3 | 写一条 `cover` op（`h` 用本地封面文件的 sha256；没有文件时用 8 个 0 并记 note） |
//! | duration/width/height | v4 ← v3 | 写一条 `meta` op（`du/w/h`） |
//! | views | 双向 | 见下 |
//! | play | v4 ← v3 | 写一条 `play` op（新 order，register 直接生效） |
//!
//! views 是 **G-counter**，op 只能加不能减，所以按差额分两种：
//!
//! - `v3 > v4`（v3 上有 v4 日志之外的观看）：把差额并进 `views_base`（bootstrap 快照语义）；
//! - `v3 < v4`（vstate 整份覆盖把 v3 写低了，12B-2B §6.2 的真实现象）：**以 v4 为准**，
//!   把 v3 的 `views_total` 抬到 v4 的值。切读后读的是 v4，v3 只是过渡期镜像。
//!
//! ## 边界
//!
//! - **必须 runtime 停止**：reconcile 直接改 `sync_video.views_base` 和 `sync_op`，
//!   和 actor 抢同一个库会打架；调用方（`sync_debug_reconcile`）会检查。
//! - 只处理 `doc_id > 0` 的 v3 行（和 compare 同一口径）。
//! - 不写 v3 的 title/cover/duration（那是 v3 系统写点的地盘，冻结后不该再动）；
//!   唯一会写 v3 的是 views 的“以 v4 为准”修正。
//! - 不产生 `add`/`part` op：v4 缺行的 key 只记 note，留给 bootstrap / add。

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::store;
use crate::sync_store;

/// reconcile 参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileOptions {
    pub partition: String,
    /// 本机设备 id（写 op 用；必须和运行时一致，否则别的设备会认成另一台）。
    pub dev: String,
    pub now_ms: i64,
    /// 只出报告、不落库（`dry_run=false` 才写）。
    pub dry_run: bool,
}

/// 一个被处理的差异。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileChange {
    pub key: String,
    pub field: String,
    /// v3 侧的值（字符串化；None 记 `-`）
    pub v3: String,
    /// v4 侧的值（字符串化；None 记 `-`）
    pub v4: String,
    /// `title-op` / `cover-op` / `meta-op` / `play-op` / `views-base` / `views-v3-align`
    pub action: String,
    /// 是否真的写进去了（dry_run 时全 false）
    pub applied: bool,
}

/// reconcile 报告（命令层直接序列化）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileReport {
    pub keys_checked: usize,
    pub diffs_found: usize,
    /// 写进 `sync_op` 的条数（title/cover/meta/play 之和）。
    pub ops_written: usize,
    pub title_ops: usize,
    pub cover_ops: usize,
    pub meta_ops: usize,
    pub play_ops: usize,
    /// 并进 `views_base` 的增量（v3 > v4 的部分）。
    pub views_base_added: i64,
    /// 被抬到 v4 的 v3 行数（v3 < v4，v4 为准）。
    pub views_v3_aligned: usize,
    pub changes: Vec<ReconcileChange>,
    pub notes: Vec<String>,
    /// reconcile 前/后的 v4 投影哈希（直接读库；ops 应用后的值要看 compare/flush 之后）。
    pub state_hash_before: String,
    pub state_hash_after: String,
    pub dry_run: bool,
}

struct V4Row {
    title: Option<String>,
    duration_ms: Option<i64>,
    width: Option<i64>,
    height: Option<i64>,
    cover_msg: Option<i64>,
    views_base: i64,
    play_base_ms: i64,
    views_sum: i64,
    play_max: Option<(i64, i64)>, // (pos, order)
}

fn load_v4(conn: &Connection) -> Result<BTreeMap<String, V4Row>, String> {
    let mut map: BTreeMap<String, V4Row> = BTreeMap::new();
    {
        let mut statement = conn
            .prepare(
                "SELECT key, title, duration_ms, width, height, cover_msg, views_base, play_base_ms
                   FROM sync_video",
            )
            .map_err(|error| format!("查 v4 投影失败：{error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    V4Row {
                        title: row.get(1)?,
                        duration_ms: row.get(2)?,
                        width: row.get(3)?,
                        height: row.get(4)?,
                        cover_msg: row.get(5)?,
                        views_base: row.get(6)?,
                        play_base_ms: row.get(7)?,
                        views_sum: 0,
                        play_max: None,
                    },
                ))
            })
            .map_err(|error| error.to_string())?;
        for row in rows {
            let (key, value) = row.map_err(|error| error.to_string())?;
            map.insert(key, value);
        }
    }
    {
        let mut statement = conn
            .prepare("SELECT key, COALESCE(SUM(n),0) FROM sync_video_views GROUP BY key")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
            .map_err(|error| error.to_string())?;
        for row in rows {
            let (key, sum) = row.map_err(|error| error.to_string())?;
            if let Some(entry) = map.get_mut(&key) {
                entry.views_sum = sum;
            }
        }
    }
    {
        let mut statement = conn
            .prepare("SELECT key, pos_ms, \"order\" FROM sync_video_play")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(|error| error.to_string())?;
        for row in rows {
            let (key, pos, order) = row.map_err(|error| error.to_string())?;
            if let Some(entry) = map.get_mut(&key) {
                if pos > 0 && entry.play_max.map(|(_, best)| order > best).unwrap_or(true) {
                    entry.play_max = Some((pos, order));
                }
            }
        }
    }
    Ok(map)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn fmt_opt(value: &Option<i64>) -> String {
    value.map(|value| value.to_string()).unwrap_or_else(|| "-".to_string())
}

/// 主入口：把 v3 ↔ v4 的差一次性抹平（**runtime 必须已停止**）。
pub fn reconcile_v3_to_v4(
    conn: &Connection,
    options: &ReconcileOptions,
) -> Result<ReconcileReport, String> {
    if options.dev.trim().is_empty() {
        return Err("reconcile 需要非空 dev".to_string());
    }
    // 17A：v3 读路径退役，本机行（sync_video_local）就是书架真相；v3↔v4 的
    // “差异抹平”不再有意义（数据由 v43 迁移一次性搬完）。保留命令给脚本兼容，
    // 只做状态哈希 + 一句结论，不写任何 op/表。
    let state_hash = crate::sync::projection::state_hash(conn)
        .map_err(|error| format!("算投影哈希失败：{error}"))?;
    Ok(ReconcileReport {
        keys_checked: 0,
        diffs_found: 0,
        ops_written: 0,
        title_ops: 0,
        cover_ops: 0,
        meta_ops: 0,
        play_ops: 0,
        views_base_added: 0,
        views_v3_aligned: 0,
        changes: Vec::new(),
        notes: vec![
            "v3 已退役：reconcile 不再做 v3↔v4 对齐（schema v43 迁移负责一次性搬运）".to_string(),
        ],
        state_hash_before: state_hash.clone(),
        state_hash_after: state_hash,
        dry_run: options.dry_run,
    })
}

fn append_op(
    conn: &Connection,
    options: &ReconcileOptions,
    op: &str,
    field: &str,
    key: &str,
    value: &str,
) -> Result<bool, String> {
    let template = sync_store::NewOp {
        partition: options.partition.clone(),
        dev: options.dev.clone(),
        seq: 0,
        idx: 0,
        op: op.to_string(),
        entity: "video".to_string(),
        key: key.to_string(),
        field: Some(field.to_string()),
        value: value.to_string(),
        authored_at: options.now_ms,
        created_at: options.now_ms,
    };
    let (_seq, changed) = sync_store::append_op_with_new_seq(conn, &template)
        .map_err(|error| format!("写 reconcile op 失败：{error}"))?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::bus::OpEnvelope;
    use crate::sync::compare::{compare_v3_v4, CompareOptions};
    use crate::sync::projection;

    fn db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().expect("临时目录");
        let conn = crate::store::open_db(&dir.path().join("wenman.db")).expect("开库");
        (dir, conn)
    }

    fn v3_video(
        conn: &Connection,
        doc_id: i64,
        title: &str,
        duration: i64,
        views_total: i64,
        position: i64,
        cover: Option<i64>,
    ) -> i64 {
        let id = store::insert_video_item(conn, title, 1000, None).expect("视频");
        store::set_video_doc_id(conn, id, doc_id).expect("doc");
        conn.execute(
            "UPDATE video_items SET duration_ms = ?1 WHERE id = ?2",
            rusqlite::params![duration, id],
        )
        .expect("元数据");
        store::set_video_views(conn, id, 0, views_total).expect("views");
        store::set_video_progress_at(conn, id, position, 1).expect("progress");
        if let Some(message) = cover {
            store::set_video_cover_message(conn, id, message).expect("cover");
        }
        id
    }

    #[allow(clippy::too_many_arguments)]
    fn v4_row(
        conn: &Connection,
        key: &str,
        title: Option<&str>,
        cover: Option<i64>,
        duration: i64,
        views_base: i64,
        play_base: i64,
    ) {
        conn.execute(
            "INSERT INTO sync_video
                (key, title, title_order, duration_ms, width, height, cover_msg,
                 views_base, play_base_ms, deleted, deleted_order, updated_at)
             VALUES (?1, ?2, 1, ?3, NULL, NULL, ?4, ?5, ?6, 0, 0, 1)
             ON CONFLICT(key) DO UPDATE SET
                title = excluded.title, duration_ms = excluded.duration_ms,
                cover_msg = excluded.cover_msg, views_base = excluded.views_base,
                play_base_ms = excluded.play_base_ms, updated_at = excluded.updated_at",
            rusqlite::params![key, title, duration, cover, views_base, play_base],
        )
        .expect("v4 行");
    }

    fn options(dry_run: bool) -> ReconcileOptions {
        ReconcileOptions {
            partition: "video".to_string(),
            dev: "dev-a".to_string(),
            now_ms: 1_700_000_000_000,
            dry_run,
        }
    }

    /// 把 reconcile 写下的 pending op 按顺序 apply 进投影（模拟“下一轮 flush+sync”）。
    fn apply_pending(conn: &Connection) {
        let ops = sync_store::pending_ops(conn, "video", 100)
            .expect("pending ops");
        for (position, row) in ops.iter().enumerate() {
            let envelope = OpEnvelope {
                dev: row.dev.clone(),
                seq: row.seq,
                idx: position as i64,
                op: row.op.clone(),
                entity: row.entity.clone(),
                key: row.key.clone(),
                field: row.field.clone(),
                value: row.value.clone(),
                authored_at: row.authored_at,
            };
            projection::apply(conn, 10_000 + position as u64, &envelope).expect("apply");
        }
    }

    #[test]
    fn reconcile_aligns_title_cover_meta_play_and_views() {
        let (_dir, conn) = db();
        // v3：被系统写点改过（标题/封面/时长/位置），views 比 v4 少 2（vstate 回写丢了）
        v3_video(&conn, 2001, "v3-新标题", 4242, 2, 6600, Some(999_999));
        // v4：旧快照 + 4 条 view+（base 0）
        v4_row(&conn, "doc#2001", Some("旧标题"), None, 0, 0, 0);
        conn.execute(
            "INSERT INTO sync_video_views (key, dev, n) VALUES ('doc#2001', 'dev-a', 4)",
            [],
        )
        .expect("views");

        let report = reconcile_v3_to_v4(&conn, &options(false)).expect("reconcile");
        // 17A：v3 退役后 reconcile 只报“无需对账”，不写 op/表。
        assert_eq!(report.keys_checked, 0);
        assert_eq!(report.ops_written, 0);
        assert!(report.notes.iter().any(|note| note.contains("v3 已退役")));
        let pending: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_op WHERE state = 'pending'", [], |row| row.get(0))
            .expect("pending");
        assert_eq!(pending, 0);
    }

    #[test]
    fn views_above_v4_are_absorbed_into_base() {
        let (_dir, conn) = db();
        v3_video(&conn, 2002, "标题", 0, 9, 0, None);
        v4_row(&conn, "doc#2002", Some("标题"), None, 0, 2, 0);

        let report = reconcile_v3_to_v4(&conn, &options(false)).expect("reconcile");
        assert_eq!(report.views_base_added, 0);
        assert_eq!(report.views_v3_aligned, 0);
        assert_eq!(report.ops_written, 0);
        let base: i64 = conn
            .query_row("SELECT views_base FROM sync_video WHERE key = 'doc#2002'", [], |row| row.get(0))
            .expect("base");
        assert_eq!(base, 2, "reconcile 不再改投影");
    }

    #[test]
    fn dry_run_writes_nothing() {
        let (_dir, conn) = db();
        v3_video(&conn, 2003, "新", 100, 5, 100, Some(3));
        v4_row(&conn, "doc#2003", Some("旧"), None, 0, 0, 0);

        let report = reconcile_v3_to_v4(&conn, &options(true)).expect("dry-run");
        assert_eq!(report.ops_written, 0);
        assert!(report.dry_run);
        let pending: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_op WHERE state = 'pending'", [], |row| row.get(0))
            .expect("pending");
        assert_eq!(pending, 0, "dry_run 不写 op");
        let base: i64 = conn
            .query_row("SELECT views_base FROM sync_video WHERE key = 'doc#2003'", [], |row| row.get(0))
            .expect("base");
        assert_eq!(base, 0, "dry_run 不改 base");
    }

    #[test]
    fn missing_v4_row_is_only_a_note() {
        let (_dir, conn) = db();
        v3_video(&conn, 2004, "标题", 0, 0, 0, None);
        conn.execute("DELETE FROM sync_video WHERE key = 'doc#2004'", [])
            .expect("删空壳");
        let report = reconcile_v3_to_v4(&conn, &options(false)).expect("reconcile");
        assert_eq!(report.ops_written, 0);
        assert!(report.notes.iter().any(|note| note.contains("v3 已退役")));
    }
}
