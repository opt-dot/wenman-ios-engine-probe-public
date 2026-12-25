//! 阶段 13B（P3-A）：删除链——把远端的 `del` 落到**本地 v3 行**。
//!
//! ## 为什么单独一个模块
//!
//! v4 的投影（`sync_video*`）只记「这个 key 已删除」；但 v3 的 `video_items` /
//! `video_parts` 还在，UI（书架/详情）读的是 v3，于是「A 删了，B 还看得见」。
//! P3 的删除链要求：
//!
//! ```text
//! A: del → 写 del op → 删 A 的 v3 行 → 投影 deleted=1
//! B: 应用 del op → 删 B 的 v3 行（本模块） → 投影 deleted=1 → 重启不复活
//! ```
//!
//! 这里只做 B 的那一步：`doc#<id>` → 本地 `video_items.id` → `store::delete_video_rows`。
//! **不写任何 v3 墓碑 / 不写 op**（否则会形成 A 删 → B 再删 → 新 op 的回声），也
//! **不删频道里的视频消息**（阶段 14D 交给清理 janitor，按保留期/归属删）。
//!
//! ## 14D：alias 与 undel
//!
//! 同内容的重复 key 已经被 alias 到 master。删除 master 时，alias 的 v3 行要
//! 一起删；`undel` 只恢复 master 的读锚点（alias 仍隐藏），避免书架又冒两条。
//!
//! ## 幂等
//!
//! 重复应用同一个 `del` 时本地已经没有这行 → 返回 `Ok(None)`，不报错。删除是
//! remove-wins：投影里的 `deleted_order` 只会被更大的 order 覆盖（见 `projection`）。

use rusqlite::{params, Connection, OptionalExtension};

use crate::store;

/// 一次远端删除在本机落地后的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelApplied {
    pub key: String,
    pub doc_id: i64,
    pub video_id: i64,
    /// 主 key 的 v3 行封面文件（提交后由调用方尽力删掉；删不掉不算失败）。
    pub cover_path: Option<String>,
    /// master + alias 的全部封面文件（提交后逐个删）。
    pub cover_paths: Vec<String>,
    /// 同时删掉的分片行数（诊断用）。
    pub parts: usize,
    /// 一起删掉的 alias doc / v3 行（诊断用）。
    pub alias_docs: Vec<i64>,
    pub alias_video_ids: Vec<i64>,
}

/// 一次 `undel` 在本机恢复的读锚点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndelApplied {
    pub key: String,
    pub doc_id: i64,
    pub video_id: Option<i64>,
    /// 之前是软删除、这次恢复 status 的 v3 行（A 端 7 天窗口）。
    pub restored_status: usize,
    /// 之前被硬删、这次新建的锚点。
    pub anchor_created: bool,
}

/// `doc#<doc_id>` → `doc_id`；不是这个形状返回 `None`（别的 key 不归删除链管）。
pub fn doc_id_of(key: &str) -> Option<i64> {
    key.strip_prefix("doc#")?
        .trim()
        .parse::<i64>()
        .ok()
        .filter(|doc_id| *doc_id > 0)
}

/// 按 `doc#<id>` 找本地行（**不看 `status`**：已经标 deleted 的行也要能再删一次）。
pub fn local_video_id(conn: &Connection, doc_id: i64) -> Result<Option<i64>, String> {
    crate::video_local::id_of_key(conn, &format!("doc#{doc_id}"))
        .map_err(|error| format!("按 doc_id 查本地视频失败：{error}"))
}

/// 把一条 `del` op 落到本地：本机行标 `deleted`（保留 7 天撤销窗口的数据）。
///
/// 17A 之后本地行本身就是读锚点：**不能**像 v3 那样立刻硬删，否则 undel
/// 只能重建一条没有路径/封面的空壳。频道消息仍由清理 janitor 在窗口后删。
///
/// 调用方必须在**应用 op 的同一个事务**里调用。
pub fn apply_del_to_v3(conn: &Connection, key: &str) -> Result<Option<DelApplied>, String> {
    let Some(_) = doc_id_of(key) else {
        return Ok(None);
    };
    let master = crate::sync::content::resolve_key(conn, key)?;
    let Some(master_doc) = doc_id_of(&master) else {
        return Ok(None);
    };
    let family_docs = crate::sync::content::family_doc_ids(conn, &master)?;
    let mut doc_ids = if family_docs.is_empty() {
        vec![master_doc]
    } else {
        family_docs
    };
    doc_ids.sort_unstable();
    doc_ids.dedup();

    // 重复应用同一个 del（本机行已经 deleted）→ 幂等返回 None。
    if let Some(id) = local_video_id(conn, master_doc)? {
        let already: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_local WHERE id = ?1 AND status = 'deleted'",
                [id],
                |row| row.get(0),
            )
            .map_err(|error| format!("读本地状态失败：{error}"))?;
        if already > 0 {
            return Ok(None);
        }
    }

    let mut primary_video_id: Option<i64> = None;
    let mut alias_docs = Vec::new();
    let mut alias_video_ids = Vec::new();
    let mut cover_paths = Vec::new();
    let mut parts = 0usize;
    for doc_id in &doc_ids {
        let Some(video_id) = local_video_id(conn, *doc_id)? else {
            continue;
        };
        if *doc_id == master_doc {
            primary_video_id = Some(video_id);
        } else {
            alias_docs.push(*doc_id);
            alias_video_ids.push(video_id);
        }
        let cover_path = conn
            .query_row(
                "SELECT cover_path FROM sync_video_local WHERE id = ?1",
                [video_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(|error| format!("读封面路径失败：{error}"))?
            .flatten()
            .filter(|path| !path.trim().is_empty());
        if let Some(path) = cover_path {
            if !cover_paths.contains(&path) {
                cover_paths.push(path);
            }
        }
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_part p
                   JOIN sync_video_local l ON l.key = p.key
                  WHERE l.id = ?1",
                [video_id],
                |row| row.get(0),
            )
            .map_err(|error| format!("数分片失败：{error}"))?;
        parts += count.max(0) as usize;
        conn.execute(
            "UPDATE sync_video_local SET status = 'deleted', updated_at = ?2 WHERE id = ?1",
            params![video_id, crate::store::now_ms()],
        )
        .map_err(|error| format!("标记本地行删除失败：{error}"))?;
    }
    let Some(video_id) = primary_video_id else {
        // 本地本来就没有 master 行（已经删过 / 从没同步过）→ 幂等成功。
        if alias_video_ids.is_empty() {
            return Ok(None);
        }
        return Ok(Some(DelApplied {
            key: master,
            doc_id: master_doc,
            video_id: 0,
            cover_path: cover_paths.first().cloned(),
            cover_paths,
            parts,
            alias_docs,
            alias_video_ids,
        }));
    };
    Ok(Some(DelApplied {
        key: master,
        doc_id: master_doc,
        video_id,
        cover_path: cover_paths.first().cloned(),
        cover_paths,
        parts,
        alias_docs,
        alias_video_ids,
    }))
}

/// 把一条 `undel` op 落到本地：恢复 master 的读锚点。
///
/// - 本机行还在（7 天窗口内）：`status='deleted'` → `ok`；
/// - 本机行已被清理：按 `sync_video` 重建一条空壳行（不生成分片，播放仍走
///   `sync_video_part`）。
///
/// 调用方必须与投影更新在同一个事务里。
pub fn apply_undel_to_v3(conn: &Connection, key: &str) -> Result<Option<UndelApplied>, String> {
    let master = crate::sync::content::resolve_key(conn, key)?;
    let Some(doc_id) = doc_id_of(&master) else {
        return Ok(None);
    };
    let (title, deleted): (Option<String>, i64) = conn
        .query_row(
            "SELECT title, deleted FROM sync_video WHERE key = ?1",
            [&master],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| format!("读 v4 行失败：{error}"))?
        .unwrap_or((None, 0));
    if deleted != 0 {
        // 调用方应该先应用 undel op；这里防御一下：没有撤销成功就不动本地行。
        return Ok(None);
    }
    let existing = local_video_id(conn, doc_id)?;
    let mut restored_status = 0usize;
    if let Some(video_id) = existing {
        restored_status = conn
            .execute(
                "UPDATE sync_video_local SET status = 'ok', updated_at = ?2
                  WHERE id = ?1 AND status = 'deleted'",
                params![video_id, crate::store::now_ms()],
            )
            .map_err(|error| format!("恢复本地状态失败：{error}"))?;
        let Some(title) = title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
        else {
            return Ok(Some(UndelApplied {
                key: master,
                doc_id,
                video_id: Some(video_id),
                restored_status,
                anchor_created: false,
            }));
        };
        conn.execute(
            "UPDATE sync_video_local SET title = ?1, updated_at = ?2
              WHERE id = ?3 AND (title IS NULL OR title = '' OR title LIKE 'doc#%')",
            params![title, crate::store::now_ms(), video_id],
        )
        .map_err(|error| format!("恢复本地标题失败：{error}"))?;
        return Ok(Some(UndelApplied {
            key: master,
            doc_id,
            video_id: Some(video_id),
            restored_status,
            anchor_created: false,
        }));
    }
    // B 端：本机行已被清理。重建一条（不生成分片）。
    crate::sync::projection::ensure_local_anchor(
        conn,
        &master,
        title.as_deref().map(str::trim).filter(|title| !title.is_empty()),
        crate::store::now_ms(),
    )?;
    let video_id = local_video_id(conn, doc_id)?;
    Ok(Some(UndelApplied {
        key: master,
        doc_id,
        video_id,
        restored_status,
        anchor_created: true,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::open_db;
    use tempfile::tempdir;

    fn db() -> (tempfile::TempDir, Connection) {
        let dir = tempdir().expect("临时目录");
        let conn = open_db(&dir.path().join("wenman.db")).expect("开库");
        (dir, conn)
    }

    fn insert_video(conn: &Connection, doc_id: i64, title: &str) -> i64 {
        let video_id = store::insert_video_item(conn, title, 1024, None).expect("插入视频");
        store::set_video_doc_id(conn, video_id, doc_id).expect("写 doc_id");
        store::set_video_cover(conn, video_id, Some("E:/tmp/cover.jpg")).expect("封面路径");
        store::add_video_part(conn, video_id, 0, -1001, 11, 0, 1024).expect("插入分片");
        video_id
    }

    #[test]
    fn doc_id_is_parsed_only_for_stable_keys() {
        assert_eq!(doc_id_of("doc#4812"), Some(4812));
        assert_eq!(doc_id_of(" doc#4812 "), None, "不许接受带空格的 key");
        assert_eq!(doc_id_of("video#4812"), None);
        assert_eq!(doc_id_of("doc#0"), None);
        assert_eq!(doc_id_of("doc#abc"), None);
    }

    #[test]
    fn deleting_a_remote_key_removes_local_v3_rows_and_is_idempotent() {
        let (_dir, conn) = db();
        let id = insert_video(&conn, 4812, "被删的视频");
        let applied = apply_del_to_v3(&conn, "doc#4812")
            .expect("应用删除")
            .expect("有这行");
        assert_eq!(applied.video_id, id);
        assert_eq!(applied.parts, 1);
        assert_eq!(applied.cover_path.as_deref(), Some("E:/tmp/cover.jpg"));
        let status: String = conn
            .query_row(
                "SELECT status FROM sync_video_local WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .expect("读行");
        assert_eq!(status, "deleted", "本机行软删（保留 7 天撤销窗口）");
        let parts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_part p
                   JOIN sync_video_local l ON l.key = p.key WHERE l.id = ?1",
                [id],
                |row| row.get(0),
            )
            .expect("数分片");
        assert_eq!(parts, 1, "del 不动分片（窗口内可撤销）");
        // 重复应用：幂等，不报错
        assert!(apply_del_to_v3(&conn, "doc#4812").expect("再删一次").is_none());
    }

    #[test]
    fn keys_without_a_local_row_are_a_no_op() {
        let (_dir, conn) = db();
        assert!(apply_del_to_v3(&conn, "doc#999999").expect("没有这行").is_none());
        assert!(apply_del_to_v3(&conn, "p-abc").expect("不是 doc 键").is_none());
    }

    #[test]
    fn deleting_master_removes_alias_v3_rows_too() {
        let (_dir, conn) = db();
        let master = insert_video(&conn, 10, "主");
        let loser = insert_video(&conn, 20, "重复");
        conn.execute(
            "INSERT INTO sync_video (key, doc_id, deleted, updated_at)
             VALUES ('doc#10', 10, 1, 1), ('doc#20', 20, 1, 1)
             ON CONFLICT(key) DO UPDATE SET deleted = 1",
            [],
        )
        .expect("v4 行");
        conn.execute(
            "UPDATE sync_video SET alias_of = 'doc#10' WHERE key = 'doc#20'",
            [],
        )
        .expect("alias");
        let applied = apply_del_to_v3(&conn, "doc#10")
            .expect("删除")
            .expect("有行");
        assert_eq!(applied.alias_docs, vec![20]);
        assert_eq!(applied.alias_video_ids, vec![loser]);
        assert_eq!(applied.video_id, master);
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_local
                  WHERE id IN (?1, ?2) AND status = 'deleted'",
                rusqlite::params![master, loser],
                |row| row.get(0),
            )
            .expect("数行");
        assert_eq!(left, 2);
    }

    #[test]
    fn undel_restores_a_soft_deleted_row_without_touching_parts() {
        let (_dir, conn) = db();
        let id = insert_video(&conn, 30, "被删");
        conn.execute(
            "INSERT INTO sync_video (key, doc_id, title, deleted, deleted_at, updated_at)
             VALUES ('doc#30', 30, '被删', 0, 0, 1)
             ON CONFLICT(key) DO UPDATE SET title = excluded.title, deleted = 0",
            [],
        )
        .expect("v4 行");
        store::soft_delete_video_rows(&conn, id).expect("软删");
        let applied = apply_undel_to_v3(&conn, "doc#30")
            .expect("恢复")
            .expect("有行");
        assert_eq!(applied.video_id, Some(id));
        assert_eq!(applied.restored_status, 1);
        assert!(!applied.anchor_created);
        let (status, parts): (String, i64) = conn
            .query_row(
                "SELECT l.status,
                        (SELECT COUNT(*) FROM sync_video_part p WHERE p.key = l.key)
                   FROM sync_video_local l WHERE l.id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("读行");
        assert_eq!(status, "ok");
        assert_eq!(parts, 1, "undel 不重建/不改分片");
    }

    #[test]
    fn undel_recreates_a_hard_deleted_anchor() {
        let (_dir, conn) = db();
        conn.execute(
            "INSERT INTO sync_video (key, doc_id, title, deleted, deleted_at, updated_at)
             VALUES ('doc#31', 31, '远端视频', 0, 0, 1)
             ON CONFLICT(key) DO UPDATE SET title = excluded.title, deleted = 0",
            [],
        )
        .expect("v4 行");
        let applied = apply_undel_to_v3(&conn, "doc#31")
            .expect("恢复")
            .expect("有行");
        assert!(applied.anchor_created);
        let (key, title, status): (String, String, String) = conn
            .query_row(
                "SELECT key, title, status FROM sync_video_local WHERE key = 'doc#31'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("anchor");
        assert_eq!((key.as_str(), title.as_str(), status.as_str()), ("doc#31", "远端视频", "ok"));
    }
}
