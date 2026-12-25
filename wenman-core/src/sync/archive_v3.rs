//! 阶段 14A：`sync_export_v3` —— 从 v4 投影导出 **v3 兼容快照**（切读的回滚退路）。
//!
//! ## 为什么必须有
//!
//! 14B 切读之后，v4 是真相，v3 的 `video_items / video_parts / video_progress`
//! 会慢慢变旧。要退回 v3（或让旧版本 App 还能用），必须能**从 v4 重建 v3**。
//! 没有这个导出，切读就只有单程票 —— 设计 §10.8 把这条列为切读前置。
//!
//! ## 做什么 / 不做什么
//!
//! | 做 | 不做 |
//! |---|---|
//! | 从 `sync_video / sync_video_part / sync_video_views / sync_video_play` 读 | 不读网络、不读频道 |
//! | 生成一份 JSON（`version / videos / parts / progress / tombstones`） | 不改 v4 投影 |
//! | `dry_run` 只出统计 | 默认**不写**本地 v3 表 |
//! | `confirm=true` 才把快照**写回**本地 v3 表（回滚） | 不删 v3 里导出之外的行（只 upsert + 删本 key 的分片） |
//!
//! 导出文件用 `sha256` 记录内容摘要，报告里能对得上（不落 api_hash/session）。
//!
//! ## 语义口径
//!
//! - `views_total` = `views_base + Σ(per-device n)`（和显示口径一致）；
//! - `position_ms` = per-device register 里 **order 最大**的那个位置（和 compare 一致）；
//! - `deleted` 的 key 不写进 `videos`，只进 `tombstones`（回滚时据它删本地行）；
//! - 没有 `doc#` 的 key 跳过并记 note（v3 没有稳定键可写）。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::store;

/// 导出格式版本。
pub const EXPORT_VERSION: i64 = 1;

/// 一份 v4 key 对应的视频行。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct V3Video {
    /// `doc#<doc_id>`
    pub key: String,
    pub doc_id: i64,
    pub title: String,
    pub duration_ms: i64,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub cover_message_id: Option<i64>,
    pub views_total: i64,
    pub position_ms: i64,
    /// v4 投影里最近一次写入时间（诊断）
    pub updated_at: i64,
}

/// 一个分片。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct V3Part {
    pub key: String,
    pub part_no: i64,
    pub channel_id: Option<i64>,
    pub message_id: i64,
    pub byte_start: i64,
    pub byte_len: i64,
}

/// 播放进度（每 key 一条，取 order 最大的 register）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct V3Progress {
    pub key: String,
    pub position_ms: i64,
}

/// 整份导出。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct V3Export {
    pub version: i64,
    pub exported_at: i64,
    pub partition: String,
    pub videos: Vec<V3Video>,
    pub parts: Vec<V3Part>,
    pub progress: Vec<V3Progress>,
    /// 已删除的 key（回滚时删本地行；不导出成"活"视频）
    pub tombstones: Vec<String>,
    pub notes: Vec<String>,
}

impl V3Export {
    pub fn stats(&self) -> ExportStats {
        ExportStats {
            videos: self.videos.len(),
            parts: self.parts.len(),
            progress: self.progress.len(),
            tombstones: self.tombstones.len(),
        }
    }
}

/// 计数（报告里贴）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ExportStats {
    pub videos: usize,
    pub parts: usize,
    pub progress: usize,
    pub tombstones: usize,
}

/// 一次导出的结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportReport {
    pub dry_run: bool,
    pub partition: String,
    pub stats: ExportStats,
    /// 写出的文件路径（dry_run 时是 None）
    pub file: Option<String>,
    pub bytes: usize,
    /// 文件内容的 sha256（前 16 位 hex；报告/回滚核对用）
    pub sha256: Option<String>,
    /// 是否把快照写回了本地 v3 表（只有 confirm=true 才会）
    pub applied: bool,
    pub apply: Option<ApplyReport>,
    pub notes: Vec<String>,
    pub errors: Vec<String>,
}

/// 回滚（写回 v3 表）的结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ApplyReport {
    pub videos_upserted: usize,
    pub videos_created: usize,
    pub videos_deleted: usize,
    pub parts_written: usize,
    pub progress_written: usize,
    pub skipped: Vec<String>,
}

/// 从 v4 投影收集一份快照（**只读**）。
pub fn collect(conn: &Connection, partition: &str, now_ms: i64) -> Result<V3Export, String> {
    let mut notes = Vec::new();
    let mut videos = Vec::new();
    let mut tombstones = BTreeSet::new();

    // ① views：per-device 求和
    let mut views: BTreeMap<String, i64> = BTreeMap::new();
    {
        let mut statement = conn
            .prepare(
                "SELECT key, COALESCE(SUM(n), 0) FROM sync_video_views GROUP BY key",
            )
            .map_err(|error| format!("读 v4 观看数失败：{error}"))?;
        let rows = statement
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
            .map_err(|error| format!("读 v4 观看数失败：{error}"))?;
        for row in rows {
            let (key, total) = row.map_err(|error| format!("读 v4 观看数失败：{error}"))?;
            views.insert(key, total);
        }
    }

    // ② play：order 最大的那条
    let mut play: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    {
        let mut statement = conn
            .prepare("SELECT key, pos_ms, \"order\" FROM sync_video_play")
            .map_err(|error| format!("读 v4 播放位置失败：{error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(|error| format!("读 v4 播放位置失败：{error}"))?;
        for row in rows {
            let (key, pos, order) = row.map_err(|error| format!("读 v4 播放位置失败：{error}"))?;
            let entry = play.entry(key).or_insert((order, pos));
            if order > entry.0 {
                *entry = (order, pos);
            }
        }
    }

    // ③ videos
    {
        let mut statement = conn
            .prepare(
                "SELECT key, title, duration_ms, width, height, cover_msg, views_base,
                        play_base_ms, deleted, updated_at
                   FROM sync_video ORDER BY key",
            )
            .map_err(|error| format!("读 v4 投影失败：{error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, i64>(9)?,
                ))
            })
            .map_err(|error| format!("读 v4 投影失败：{error}"))?;
        for row in rows {
            let (key, title, duration, width, height, cover, views_base, play_base, deleted, updated) =
                row.map_err(|error| format!("读 v4 投影失败：{error}"))?;
            if deleted != 0 {
                tombstones.insert(key);
                continue;
            }
            let Some(doc_id) = doc_id_of(&key) else {
                notes.push(format!("跳过 {key}：不是 doc#<id> 形状，v3 没有对应列"));
                continue;
            };
            let views_total = views_base + views.get(&key).copied().unwrap_or(0);
            let position_ms = play.get(&key).map(|(_, pos)| *pos).unwrap_or(play_base.max(0));
            videos.push(V3Video {
                key,
                doc_id,
                title: title.unwrap_or_default(),
                duration_ms: duration.unwrap_or(0).max(0),
                width,
                height,
                cover_message_id: cover,
                views_total,
                position_ms,
                updated_at: updated,
            });
        }
    }

    // ④ parts
    let mut parts = Vec::new();
    {
        let mut statement = conn
            .prepare(
                "SELECT key, part_no, channel_id, message_id, byte_start, byte_len
                   FROM sync_video_part ORDER BY key, part_no",
            )
            .map_err(|error| format!("读 v4 分片失败：{error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok(V3Part {
                    key: row.get::<_, String>(0)?,
                    part_no: row.get::<_, i64>(1)?,
                    channel_id: row.get::<_, Option<i64>>(2)?,
                    message_id: row.get::<_, i64>(3)?,
                    byte_start: row.get::<_, i64>(4)?,
                    byte_len: row.get::<_, i64>(5)?,
                })
            })
            .map_err(|error| format!("读 v4 分片失败：{error}"))?;
        for row in rows {
            parts.push(row.map_err(|error| format!("读 v4 分片失败：{error}"))?);
        }
    }

    let progress: Vec<V3Progress> = videos
        .iter()
        .filter(|video| video.position_ms > 0)
        .map(|video| V3Progress {
            key: video.key.clone(),
            position_ms: video.position_ms,
        })
        .collect();

    Ok(V3Export {
        version: EXPORT_VERSION,
        exported_at: now_ms,
        partition: partition.to_string(),
        videos,
        parts,
        progress,
        tombstones: tombstones.into_iter().collect(),
        notes,
    })
}

fn doc_id_of(key: &str) -> Option<i64> {
    key.strip_prefix("doc#")?
        .trim()
        .parse::<i64>()
        .ok()
        .filter(|doc_id| *doc_id > 0)
}

fn sha16(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// 导出（`dry_run` 只统计；否则写文件；`confirm` 才写回本地 v3 表）。
pub fn export(
    conn: &Connection,
    partition: &str,
    path: &Path,
    dry_run: bool,
    confirm: bool,
    now_ms: i64,
) -> Result<ExportReport, String> {
    let snapshot = collect(conn, partition, now_ms)?;
    let mut notes = snapshot.notes.clone();
    let stats = snapshot.stats();
    let mut report = ExportReport {
        dry_run,
        partition: partition.to_string(),
        stats,
        file: None,
        bytes: 0,
        sha256: None,
        applied: false,
        apply: None,
        notes: Vec::new(),
        errors: Vec::new(),
    };
    if dry_run {
        notes.push("dry_run：没有写文件、没有改本地 v3 表".to_string());
        report.notes = notes;
        return Ok(report);
    }

    let payload = serde_json::to_vec_pretty(&snapshot)
        .map_err(|error| format!("序列化导出失败：{error}"))?;
    write_atomic(path, &payload)?;
    report.file = Some(path.display().to_string());
    report.bytes = payload.len();
    report.sha256 = Some(sha16(&payload));

    if confirm {
        let apply = apply_to_v3(conn, &snapshot, now_ms)?;
        report.applied = true;
        report.apply = Some(apply);
        notes.push("confirm=true：已把快照写回本地 v3 表（回滚路径）".to_string());
    } else {
        notes.push(
            "只写了导出文件（confirm=false）：没有改本地 v3 表；要回滚请显式 confirm=true"
                .to_string(),
        );
    }
    report.notes = notes;
    Ok(report)
}

/// 读一份导出文件（回滚脚本/测试用）。
pub fn load_file(path: &Path) -> Result<V3Export, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("读导出文件失败 {}：{error}", path.display()))?;
    let snapshot: V3Export =
        serde_json::from_str(&text).map_err(|error| format!("导出文件不是合法 JSON：{error}"))?;
    if snapshot.version != EXPORT_VERSION {
        return Err(format!(
            "导出文件版本 {} 不受支持（本机支持 {}）",
            snapshot.version, EXPORT_VERSION
        ));
    }
    Ok(snapshot)
}

/// 把一份快照写回本地 v3 表（回滚）。幂等：重复执行不会多行。
pub fn apply_to_v3(
    conn: &Connection,
    snapshot: &V3Export,
    now_ms: i64,
) -> Result<ApplyReport, String> {
    let mut report = ApplyReport::default();
    let parts_by_key: BTreeMap<&str, Vec<&V3Part>> = {
        let mut map: BTreeMap<&str, Vec<&V3Part>> = BTreeMap::new();
        for part in &snapshot.parts {
            map.entry(part.key.as_str()).or_default().push(part);
        }
        map
    };

    for video in &snapshot.videos {
        // 按 doc_id 找本地 v3 行；没有就建一条（`insert_video_item` 会给默认 status）
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM video_items WHERE doc_id = ?1 ORDER BY id LIMIT 1",
                [video.doc_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| format!("查本地 v3 行失败：{error}"))?;
        let video_id = match existing {
            Some(id) => {
                report.videos_upserted += 1;
                id
            }
            None => {
                // 归档工具必须写 v3 表本身（store 的写点已经切到 v4 本机层）。
                conn.execute(
                    "INSERT INTO video_items
                        (title, size_bytes, doc_id, status, created_at, updated_at)
                     VALUES (?1, 0, ?2, 'remote', ?3, ?3)",
                    rusqlite::params![video.title, video.doc_id, now_ms],
                )
                .map_err(|error| format!("建本地 v3 行失败：{error}"))?;
                report.videos_created += 1;
                conn.last_insert_rowid()
            }
        };
        conn.execute(
            "UPDATE video_items
                SET title = ?1, duration_ms = ?2, width = ?3, height = ?4,
                    cover_message_id = ?5, views_total = ?6, updated_at = ?7
              WHERE id = ?8",
            rusqlite::params![
                video.title,
                video.duration_ms,
                video.width,
                video.height,
                video.cover_message_id,
                video.views_total,
                now_ms.max(video.updated_at),
                video_id,
            ],
        )
        .map_err(|error| format!("写本地 v3 行失败：{error}"))?;

        // 分片：先清这个视频的旧片，避免导出里删掉的片留在本地
        conn.execute("DELETE FROM video_parts WHERE video_id = ?1", [video_id])
            .map_err(|error| format!("清旧分片失败：{error}"))?;
        if let Some(parts) = parts_by_key.get(video.key.as_str()) {
            for part in parts {
                let message_id = i32::try_from(part.message_id).unwrap_or(0);
                if message_id <= 0 {
                    report
                        .skipped
                        .push(format!("{} 片 {} 消息号越界", video.key, part.part_no));
                    continue;
                }
                conn.execute(
                    "INSERT INTO video_parts
                        (video_id, part_no, copy_no, channel_id, message_id,
                         byte_start, byte_len, created_at)
                     VALUES (?1, ?2, 0, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(video_id, copy_no, part_no) DO UPDATE SET
                        channel_id = excluded.channel_id,
                        message_id = excluded.message_id,
                        byte_start = excluded.byte_start,
                        byte_len   = excluded.byte_len",
                    rusqlite::params![
                        video_id,
                        part.part_no,
                        part.channel_id.unwrap_or(0),
                        message_id,
                        part.byte_start,
                        part.byte_len,
                        now_ms,
                    ],
                )
                .map_err(|error| format!("写分片失败：{error}"))?;
                report.parts_written += 1;
            }
        }
        if video.position_ms > 0 {
            conn.execute(
                "INSERT INTO video_progress (video_id, position_ms, updated_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(video_id) DO UPDATE SET
                    position_ms = excluded.position_ms, updated_at = excluded.updated_at",
                rusqlite::params![video_id, video.position_ms, now_ms],
            )
            .map_err(|error| format!("写播放位置失败：{error}"))?;
            report.progress_written += 1;
        }
    }

    // 墓碑：导出里明确删掉的 key，本地有行就删（回滚时"回到导出的世界"）
    for key in &snapshot.tombstones {
        let Some(doc_id) = doc_id_of(key) else {
            continue;
        };
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM video_items WHERE doc_id = ?1",
                [doc_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| format!("查墓碑行失败：{error}"))?;
        if let Some(video_id) = existing {
            conn.execute("DELETE FROM video_items WHERE id = ?1", [video_id])
                .map_err(|error| format!("删墓碑行失败：{error}"))?;
            report.videos_deleted += 1;
        }
    }
    Ok(report)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("建导出目录失败 {}：{error}", parent.display()))?;
    }
    let tmp: PathBuf = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)
        .map_err(|error| format!("写导出临时文件失败 {}：{error}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .map_err(|error| format!("替换导出文件失败 {}：{error}", path.display()))?;
    Ok(())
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

    /// 造两份 v4 投影：doc#1（2 片、views 7、play 600、有封面）与 doc#2（已删）。
    fn seed(conn: &Connection) {
        conn.execute(
            "INSERT INTO sync_video
                (key, title, duration_ms, width, height, cover_msg, views_base,
                 play_base_ms, deleted, deleted_order, updated_at)
             VALUES ('doc#1', '标题一', 240000, 1920, 1080, 55, 2, 100, 0, 0, 1000)",
            [],
        )
        .expect("v4 1");
        conn.execute(
            "INSERT INTO sync_video
                (key, title, deleted, deleted_order, updated_at)
             VALUES ('doc#2', '已删的', 1, 70_000_000, 2000)",
            [],
        )
        .expect("v4 2");
        conn.execute(
            "INSERT INTO sync_video_views (key, dev, n) VALUES ('doc#1', 'dev-a', 3), ('doc#1', 'dev-b', 2)",
            [],
        )
        .expect("views");
        conn.execute(
            "INSERT INTO sync_video_play (key, dev, pos_ms, \"order\")
             VALUES ('doc#1', 'dev-a', 400, 10), ('doc#1', 'dev-b', 600, 20)",
            [],
        )
        .expect("play");
        conn.execute(
            "INSERT INTO sync_video_part (key, part_no, channel_id, message_id, byte_start, byte_len)
             VALUES ('doc#1', 0, -1001, 900, 0, 1000), ('doc#1', 1, -1001, 901, 1000, 500),
                    ('doc#2', 0, -1001, 902, 0, 10)",
            [],
        )
        .expect("parts");
    }

    #[test]
    fn export_matches_the_v4_projection() {
        let (_dir, conn) = db();
        seed(&conn);
        let snapshot = collect(&conn, "video", 5_000).expect("收集");
        assert_eq!(snapshot.stats().videos, 1);
        assert_eq!(snapshot.stats().parts, 3, "分片按 key 全导（含已删 key 的）");
        assert_eq!(snapshot.stats().tombstones, 1);
        assert_eq!(snapshot.tombstones, vec!["doc#2".to_string()]);
        let video = &snapshot.videos[0];
        assert_eq!(video.key, "doc#1");
        assert_eq!(video.doc_id, 1);
        assert_eq!(video.title, "标题一");
        assert_eq!(video.views_total, 7, "views_base(2) + 3 + 2");
        assert_eq!(video.position_ms, 600, "取 order 最大的 register");
        assert_eq!(video.cover_message_id, Some(55));
        assert_eq!(snapshot.progress.len(), 1);
    }

    #[test]
    fn dry_run_writes_no_file_and_no_v3_rows() {
        let (_dir, conn) = db();
        seed(&conn);
        let out = _dir.path().join("export.json");
        let report = export(&conn, "video", &out, true, false, 5_000).expect("dry_run");
        assert!(report.dry_run);
        assert!(report.file.is_none());
        assert!(!out.exists(), "dry_run 不能写文件");
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM video_items", [], |row| row.get(0))
            .expect("数行");
        assert_eq!(rows, 0, "dry_run 不能碰 v3");
    }

    #[test]
    fn export_file_round_trips_and_rolls_back_into_a_fresh_v3() {
        let (_dir, conn) = db();
        seed(&conn);
        let out = _dir.path().join("export.json");
        let report = export(&conn, "video", &out, false, false, 5_000).expect("导出");
        assert!(out.exists());
        assert!(report.bytes > 0);
        assert!(report.sha256.is_some());
        assert!(!report.applied, "confirm=false 不写 v3");

        // 另一份空库：读文件 → 写回 v3
        let (_dir2, conn2) = db();
        let snapshot = load_file(&out).expect("读文件");
        let applied = apply_to_v3(&conn2, &snapshot, 6_000).expect("回滚");
        assert_eq!(applied.videos_created, 1);
        assert_eq!(applied.parts_written, 2, "只写活着的那个 key 的分片");
        assert_eq!(applied.progress_written, 1);

        let (title, views, duration): (String, i64, i64) = conn2
            .query_row(
                "SELECT title, views_total, duration_ms FROM video_items WHERE doc_id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("v3 行");
        assert_eq!(title, "标题一");
        assert_eq!(views, 7);
        assert_eq!(duration, 240_000);
        let position: i64 = conn2
            .query_row(
                "SELECT p.position_ms FROM video_progress p
                   JOIN video_items v ON v.id = p.video_id WHERE v.doc_id = 1",
                [],
                |row| row.get(0),
            )
            .expect("进度");
        assert_eq!(position, 600);
        let parts: i64 = conn2
            .query_row(
                "SELECT COUNT(*) FROM video_parts p JOIN video_items v ON v.id = p.video_id
                  WHERE v.doc_id = 1",
                [],
                |row| row.get(0),
            )
            .expect("分片");
        assert_eq!(parts, 2);

        // 幂等：再回滚一次，行数不变
        let again = apply_to_v3(&conn2, &snapshot, 7_000).expect("再回滚");
        assert_eq!(again.videos_created, 0);
        assert_eq!(again.videos_upserted, 1);
        let rows: i64 = conn2
            .query_row("SELECT COUNT(*) FROM video_items", [], |row| row.get(0))
            .expect("数行");
        assert_eq!(rows, 1);
    }

    #[test]
    fn confirm_writes_the_snapshot_back_into_the_same_db() {
        let (_dir, conn) = db();
        seed(&conn);
        let out = _dir.path().join("export.json");
        let report = export(&conn, "video", &out, false, true, 5_000).expect("导出+回滚");
        assert!(report.applied);
        let apply = report.apply.expect("apply 报告");
        assert_eq!(apply.videos_created, 1);
        assert_eq!(apply.videos_deleted, 0, "doc#2 本地没有行");
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM video_items", [], |row| row.get(0))
            .expect("数行");
        assert_eq!(rows, 1);
    }

    #[test]
    fn tombstones_delete_local_rows_during_rollback() {
        let (_dir, conn) = db();
        seed(&conn);
        // 本地先有一条 doc#2 的 v3 行（模拟"导出的世界之外"）
        conn.execute(
            "INSERT INTO video_items (title, size_bytes, doc_id, status, created_at, updated_at)
             VALUES ('旧的', 0, 2, 'remote', 0, 0)",
            [],
        )
        .expect("插归档 v3 行");
        let snapshot = collect(&conn, "video", 1).expect("收集");
        let applied = apply_to_v3(&conn, &snapshot, 2).expect("回滚");
        assert_eq!(applied.videos_deleted, 1, "墓碑 key 的本地行要删掉");
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM video_items WHERE doc_id = 2", [], |row| {
                row.get(0)
            })
            .expect("数行");
        assert_eq!(left, 0);
    }

    #[test]
    fn bad_export_file_is_rejected_without_touching_v3() {
        let (_dir, conn) = db();
        seed(&conn);
        let path = _dir.path().join("bad.json");
        std::fs::write(&path, "{\"version\": 99}").expect("写坏文件");
        assert!(load_file(&path).is_err());
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM video_items", [], |row| row.get(0))
            .expect("数行");
        assert_eq!(rows, 0);
    }
}
