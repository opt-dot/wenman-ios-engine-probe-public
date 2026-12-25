//! 漫画详情页「更改」：把某一话/某一卷改挂到另一部作品、另一个卷号/话号。
//!
//! 这是**纠正上传识别结果**的写路径：
//!   · 话 -> 移动该话的资产行 + 页索引 + 一章封面，目标卷不存在就新建；
//!   · 卷 -> 移动该卷下的全部资产（整卷型只有一条 volume 资产；分话型是多条 chapter 资产）。
//!
//! 约束：
//!   · 目标 `(work_id, unit_key)` 已存在同一话/同一卷 -> 拒绝（不静默覆盖）；
//!   · 页在卷内用 `page_no` 排序，跨卷搬页时统一追加到目标卷末尾后重排，
//!     避免 `UNIQUE(volume_id, page_no)` 冲突；
//!   · 资产文件/封面文件跟着搬目录，并更新 `asset_remote_map`，否则旧作品一删就把文件带走；
//!   · 卷号、话号**不限制上限**——允许比现有最大号更大，方便补新卷/新话。
//!
//! 见 `docs/漫画更新管线.md`。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use crate::store::now_ms;

#[derive(Debug, Clone, Serialize)]
pub struct MangaChangeOptions {
    pub work_id: i64,
    pub title: String,
    /// 卷、话两层架构（多卷 + 有章节资产）。
    pub is_two_layer: bool,
    pub volume_numbers: Vec<i64>,
    pub chapter_numbers: Vec<f64>,
}

/// 资产/封面搬完后，上传台账（jobs 表里的 payload_json）里的识别结果也要跟着改，
/// 否则上传面板还会显示旧作品名，上传执行器拿着的也是旧路径。
struct MovedAsset {
    old_path: String,
    new_path: String,
    work_id: i64,
    volume_id: i64,
    volume_no: i64,
    chapter_no: Option<f64>,
}

fn sync_upload_jobs(conn: &Connection, moves: &[MovedAsset]) -> Result<()> {
    if moves.is_empty() {
        return Ok(());
    }
    let rows: Vec<(String, String)> = {
        let mut statement =
            conn.prepare("SELECT entity_id, payload_json FROM jobs WHERE job_type = 'upload'")?;
        let mapped = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        mapped.filter_map(Result::ok).collect()
    };
    let now = now_ms();
    for (id, payload) in rows {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&payload) else {
            continue;
        };
        let asset_path = value
            .get("asset_path")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let path = value
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mut matching = moves
            .iter()
            .filter(|moved| moved.old_path == asset_path || moved.old_path == path);
        let Some(moved) = matching.next() else {
            continue;
        };
        if matching.next().is_some() {
            // MUPD-01：多条资产共用旧路径（多卷/单包多话）时不能把上传台账串改成
            // 第一条的归属；直接回滚本次更改，避免一批 job 被污染。
            bail!("上传台账路径存在多个资产匹配（{asset_path}/{path}），拒绝串改");
        }
        let Some(object) = value.as_object_mut() else {
            continue;
        };
        object.insert("work_id".to_string(), serde_json::json!(moved.work_id));
        object.insert("volume_id".to_string(), serde_json::json!(moved.volume_id));
        object.insert("volume_no".to_string(), serde_json::json!(moved.volume_no));
        object.insert("chapter_no".to_string(), serde_json::json!(moved.chapter_no));
        if asset_path == moved.old_path {
            object.insert("asset_path".to_string(), serde_json::json!(moved.new_path));
        }
        if path == moved.old_path {
            object.insert("path".to_string(), serde_json::json!(moved.new_path));
        }
        let serialized = serde_json::to_string(&value)?;
        conn.execute(
            "UPDATE jobs SET payload_json = ?1, updated_at = ?2 WHERE job_type = 'upload' AND entity_id = ?3",
            params![serialized, now, id],
        )?;
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct MangaChangeReport {
    pub message: String,
    pub target_work_id: i64,
    pub target_work_title: String,
    pub target_volume_no: i64,
    pub target_chapter_no: Option<f64>,
    pub moved_assets: usize,
    pub moved_pages: usize,
}

fn assets_root(db: &Path) -> PathBuf {
    db.parent().unwrap_or_else(|| Path::new(".")).join("assets")
}

fn covers_root(db: &Path) -> PathBuf {
    db.parent().unwrap_or_else(|| Path::new(".")).join("covers")
}

fn work_title(conn: &Connection, work_id: i64) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT title FROM works WHERE id = ?1 AND deleted_at IS NULL",
            [work_id],
            |row| row.get(0),
        )
        .optional()?)
}

/// 目标作品可选卷号/话号（给「更改」面板做下拉建议；输入框仍允许任意新号）。
pub fn change_options(conn: &Connection, work_id: i64) -> Result<MangaChangeOptions> {
    let title = work_title(conn, work_id)?.ok_or_else(|| anyhow!("作品不存在"))?;

    let mut statement = conn.prepare(
        "SELECT volume_no FROM (
             SELECT volume_no FROM assets
             WHERE work_id = ?1 AND deleted_at IS NULL AND status != 'superseded' AND volume_no IS NOT NULL
             UNION
             SELECT volume_no FROM volumes WHERE work_id = ?1 AND deleted_at IS NULL
         ) ORDER BY volume_no",
    )?;
    let volume_numbers: Vec<i64> = statement
        .query_map([work_id], |row| row.get(0))?
        .filter_map(Result::ok)
        .collect();

    let mut statement = conn.prepare(
        "SELECT DISTINCT chapter_no FROM assets
         WHERE work_id = ?1 AND deleted_at IS NULL AND status != 'superseded'
           AND unit_type = 'chapter' AND chapter_no IS NOT NULL
         ORDER BY chapter_no",
    )?;
    let chapter_numbers: Vec<f64> = statement
        .query_map([work_id], |row| row.get(0))?
        .filter_map(Result::ok)
        .collect();

    Ok(MangaChangeOptions {
        work_id,
        title,
        is_two_layer: !chapter_numbers.is_empty() && volume_numbers.len() > 1,
        volume_numbers,
        chapter_numbers,
    })
}

fn ensure_volume(conn: &Connection, work_id: i64, volume_no: i64) -> Result<i64> {
    if let Some(id) = conn
        .query_row(
            "SELECT id FROM volumes WHERE work_id = ?1 AND volume_no = ?2 AND deleted_at IS NULL",
            params![work_id, volume_no],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
    {
        return Ok(id);
    }
    if let Some(id) = conn
        .query_row(
            "SELECT id FROM volumes WHERE work_id = ?1 AND volume_no = ?2",
            params![work_id, volume_no],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
    {
        conn.execute(
            "UPDATE volumes SET deleted_at = NULL, updated_at = ?1 WHERE id = ?2",
            params![now_ms(), id],
        )?;
        return Ok(id);
    }
    let now = now_ms();
    conn.execute(
        "INSERT INTO volumes(work_id, volume_no, title, page_count, created_at, updated_at) VALUES (?1, ?2, ?3, 0, ?4, ?4)",
        params![work_id, volume_no, format!("第{volume_no}卷"), now],
    )?;
    Ok(conn.last_insert_rowid())
}

fn recount_volume(conn: &Connection, volume_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE volumes SET
             page_count = (SELECT COUNT(*) FROM page_index WHERE volume_id = ?1),
             chapter_count = (SELECT COUNT(DISTINCT chapter_no) FROM page_index WHERE volume_id = ?1),
             updated_at = ?2
         WHERE id = ?1",
        params![volume_id, now_ms()],
    )?;
    Ok(())
}

/// 空卷（没有页、也没有资产引用）删掉，避免详情页留一个空容器。
fn prune_empty_volume(conn: &Connection, volume_id: i64, work_id: i64, volume_no: i64) -> Result<()> {
    let pages: i64 =
        conn.query_row("SELECT COUNT(*) FROM page_index WHERE volume_id = ?1", [volume_id], |row| row.get(0))?;
    let assets: i64 = conn.query_row(
        "SELECT COUNT(*) FROM assets WHERE work_id = ?1 AND volume_no = ?2 AND deleted_at IS NULL",
        params![work_id, volume_no],
        |row| row.get(0),
    )?;
    if pages == 0 && assets == 0 {
        conn.execute("DELETE FROM volumes WHERE id = ?1", [volume_id])?;
    }
    Ok(())
}

/// 记录本次「更改」实际发生的文件搬移；事务未提交就 drop 时自动搬回原处。
///
/// MUPD-05：`fs::rename` 不是 SQLite 事务的一部分。以前一旦搬文件后
/// 后续步骤失败，DB 回滚而文件留在新位置：源资产坏掉、重试又撞目标已存在。
struct FileMoves {
    moved: Vec<(PathBuf, PathBuf)>,
    committed: bool,
}

impl FileMoves {
    fn new() -> Self {
        Self {
            moved: Vec::new(),
            committed: false,
        }
    }

    fn record(&mut self, old: &Path, new: &Path) {
        self.moved.push((old.to_path_buf(), new.to_path_buf()));
    }

    fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for FileMoves {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for (old, new) in self.moved.drain(..).rev() {
            if !new.exists() || old.exists() {
                continue;
            }
            if let Some(parent) = old.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(error) = std::fs::rename(&new, &old) {
                // 补偿失败时留下明确日志，便于人工按 new/old 路径恢复。
                eprintln!(
                    "wenman: [更改] 文件搬移补偿失败：{} -> {}：{error}",
                    new.display(),
                    old.display()
                );
            }
        }
    }
}

/// 把文件搬到新路径（旧文件不存在时也返回新路径，保持库内路径一致）。
///
/// MUPD-01 / MREAD-03：只有位于应用数据目录内的 canonical 资产才允许搬移；
/// 用户原始压缩包/外部源文件永远不 rename、不删除。
fn relocate(
    old: Option<&str>,
    new_path: &Path,
    app_data: &Path,
    moves: &mut FileMoves,
) -> Result<Option<String>> {
    let Some(old) = old.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let old_path = Path::new(old);
    if !old_path.starts_with(app_data) {
        bail!(
            "资产文件位于应用数据目录之外（用户源文件/共享归档），拒绝搬移：{old}"
        );
    }
    if old_path == new_path {
        return Ok(Some(new_path.to_string_lossy().into_owned()));
    }
    if old_path.exists() {
        if let Some(parent) = new_path.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("创建目录失败：{}", parent.display()))?;
        }
        if new_path.exists() {
            bail!("目标文件已存在：{}", new_path.display());
        }
        std::fs::rename(old_path, new_path)
            .with_context(|| format!("移动文件失败：{} -> {}", old_path.display(), new_path.display()))?;
        moves.record(old_path, new_path);
    } else if new_path.exists() {
        // MUPD-05：旧路径已不在、目标已存在 = 上一次失败后遗留的“已完成搬移”
        // （或重试场景），按完成处理而不是当冲突卡死；本次没有新搬移，不记补偿。
        eprintln!(
            "wenman: [更改] 检测到已完成迁移：{} 已在目标位置 {}",
            old_path.display(),
            new_path.display()
        );
    }
    Ok(Some(new_path.to_string_lossy().into_owned()))
}

/// MUPD-01：同一资产文件被多个资产行共享时（多卷 ZIP / 单包多话），
/// 不能按路径搬移其中一个（会带走其他资产的文件）；拒绝并提示拆分/重导。
fn ensure_asset_not_shared(conn: &Connection, old_path: &str) -> Result<()> {
    let refs: i64 = conn.query_row(
        "SELECT COUNT(*) FROM assets WHERE asset_path = ?1",
        [old_path],
        |row| row.get(0),
    )?;
    if refs > 1 {
        bail!("多个资产共享同一文件（{old_path}），拒绝按路径搬移；请先拆分或重新导入");
    }
    Ok(())
}

/// MUPD-05：更改后同步源/目标作品的 `works.cover_path`。
///
/// 只有当前封面正是本次被搬走的封面文件时才改（不覆盖用户自设封面）；
/// 源作品回退到剩余资产/章节封面，没有就置空；目标作品封面为空时接上搬来的封面。
fn sync_work_covers_after_move(
    conn: &Connection,
    source_work_id: i64,
    target_work_id: i64,
    cover_map: &HashMap<String, String>,
    now: i64,
) -> Result<()> {
    if cover_map.is_empty() {
        return Ok(());
    }
    let source_cover: Option<String> = conn
        .query_row(
            "SELECT cover_path FROM works WHERE id = ?1",
            [source_work_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    if let Some(current) = source_cover {
        if cover_map.contains_key(&current) {
            let mut fallback: Option<String> = conn
                .query_row(
                    "SELECT cover_path FROM assets
                      WHERE work_id = ?1 AND deleted_at IS NULL AND status != 'superseded'
                        AND cover_path IS NOT NULL AND TRIM(cover_path) != ''
                      ORDER BY id DESC LIMIT 1",
                    [source_work_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
            if fallback.is_none() {
                fallback = conn
                    .query_row(
                        "SELECT cover_path FROM chapter_covers
                          WHERE work_id = ?1 AND cover_path IS NOT NULL
                            AND TRIM(cover_path) != ''
                          ORDER BY updated_at DESC LIMIT 1",
                        [source_work_id],
                        |row| row.get::<_, Option<String>>(0),
                    )
                    .optional()?
                    .flatten();
            }
            conn.execute(
                "UPDATE works SET cover_path = ?2, updated_at = ?3 WHERE id = ?1",
                params![source_work_id, fallback, now],
            )?;
        }
    }

    let target_cover: Option<String> = conn
        .query_row(
            "SELECT cover_path FROM works WHERE id = ?1",
            [target_work_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    let target_empty = target_cover
        .as_deref()
        .map(|value| value.trim().is_empty())
        .unwrap_or(true);
    if target_empty {
        if let Some(new_cover) = cover_map.values().next() {
            conn.execute(
                "UPDATE works SET cover_path = ?2, updated_at = ?3 WHERE id = ?1",
                params![target_work_id, new_cover, now],
            )?;
        }
    }
    Ok(())
}

fn update_remote_map(
    conn: &Connection,
    old_path: &str,
    new_path: &str,
    new_work_id: i64,
) -> Result<()> {
    let has_table: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'asset_remote_map'",
            [],
            |_| Ok(()),
        )
        .optional()
        .ok()
        .flatten()
        .is_some();
    if has_table {
        // MUPD-09：远端台账跟着搬走的资产换 work_id（清理/统计不再挂在旧作品）。
        let remote: Option<(i64, i64)> = conn
            .query_row(
                "SELECT channel_id, message_id FROM asset_remote_map WHERE asset_path = ?1",
                [old_path],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let _ = conn.execute(
            "UPDATE OR REPLACE asset_remote_map
                SET asset_path = ?1, work_id = ?3
              WHERE asset_path = ?2",
            params![new_path, old_path, new_work_id],
        );
        if let Some((channel_id, message_id)) = remote {
            let _ = conn.execute(
                "UPDATE OR REPLACE remote_assets
                    SET work_id = ?3, updated_at = ?4
                  WHERE asset_type = 'cbz' AND channel_id = ?1 AND message_id = ?2",
                params![channel_id, message_id, new_work_id, now_ms()],
            );
        }
    }
    Ok(())
}

/// MUPD-10：目标作品已有资产结构（纯卷/纯话）与本次移动的层级不一致时拒绝混级。
fn ensure_target_structure_compatible(
    conn: &Connection,
    target_work_id: i64,
    moving_is_chapter: bool,
) -> Result<()> {
    let (volume_assets, chapter_assets): (i64, i64) = conn.query_row(
        "SELECT COALESCE(SUM(CASE WHEN unit_type = 'volume' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN unit_type = 'chapter' THEN 1 ELSE 0 END), 0)
           FROM assets
          WHERE work_id = ?1 AND deleted_at IS NULL AND status != 'superseded'",
        [target_work_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if moving_is_chapter && volume_assets > 0 && chapter_assets == 0 {
        bail!("目标作品是卷型结构（只有卷资产），不能直接改入话；请改用整卷更改或先确认目标结构");
    }
    if !moving_is_chapter && chapter_assets > 0 && volume_assets == 0 {
        bail!("目标作品是话型结构（只有话资产），不能直接改入卷；请改到对应话或先确认目标结构");
    }
    Ok(())
}

fn bump_work_updated(conn: &Connection, work_id: i64, now: i64) -> Result<()> {
    conn.execute(
        "UPDATE works SET updated_at = ?2 WHERE id = ?1",
        params![work_id, now],
    )?;
    Ok(())
}

/// 更新 `chapter_covers` 的行（主键含 work_id + volume_no + chapter_key，必须删旧插新）。
fn move_chapter_covers(
    conn: &Connection,
    db: &Path,
    source_work_id: i64,
    source_volume_no: i64,
    source_chapter_no: Option<f64>,
    target_work_id: i64,
    target_volume_no: i64,
    target_chapter_no: Option<f64>,
    cover_map: &HashMap<String, String>,
) -> Result<()> {
    let rows: Vec<(i64, String, Option<f64>, Option<String>, String, String)> = if let Some(ch) = source_chapter_no {
        let mut statement = conn.prepare(
            "SELECT volume_no, chapter_key, chapter_no, chapter_title, cover_path, source
             FROM chapter_covers
             WHERE work_id = ?1 AND chapter_no IS NOT NULL AND ABS(chapter_no - ?2) < 0.0005",
        )?;
        let mapped = statement.query_map(params![source_work_id, ch], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?))
        })?;
        mapped.filter_map(Result::ok).collect()
    } else {
        let mut statement = conn.prepare(
            "SELECT volume_no, chapter_key, chapter_no, chapter_title, cover_path, source
             FROM chapter_covers WHERE work_id = ?1 AND volume_no = ?2",
        )?;
        let mapped = statement.query_map(params![source_work_id, source_volume_no], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?))
        })?;
        mapped.filter_map(Result::ok).collect()
    };
    if rows.is_empty() {
        return Ok(());
    }

    if source_chapter_no.is_some() {
        conn.execute(
            "DELETE FROM chapter_covers WHERE work_id = ?1 AND chapter_no IS NOT NULL AND ABS(chapter_no - ?2) < 0.0005",
            params![source_work_id, source_chapter_no.unwrap_or(0.0)],
        )?;
    } else {
        conn.execute(
            "DELETE FROM chapter_covers WHERE work_id = ?1 AND volume_no = ?2",
            params![source_work_id, source_volume_no],
        )?;
    }

    let now = now_ms();
    for (_, chapter_key, chapter_no, chapter_title, cover_path, source) in rows {
        let new_chapter_no = target_chapter_no.or(chapter_no);
        let new_key = target_chapter_no
            .map(|value| format!("{value:.3}"))
            .unwrap_or(chapter_key);
        let new_cover = if let Some(moved) = cover_map.get(&cover_path) {
            moved.clone()
        } else if let Some(moved) = cover_map
            .get(Path::new(&cover_path).to_string_lossy().as_ref())
        {
            moved.clone()
        } else {
            // 去重后的封面（同一话不同 volume_no 的重复行）文件可能已被搬走。
            cover_path.clone()
        };
        conn.execute(
            "INSERT OR REPLACE INTO chapter_covers(
                 work_id, volume_no, chapter_key, chapter_no, chapter_title,
                 cover_path, source, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                target_work_id,
                target_volume_no,
                new_key,
                new_chapter_no,
                chapter_title,
                new_cover,
                source,
                now
            ],
        )?;
    }
    Ok(())
}

/// 把 `page_index` 里属于这一话的页搬到目标卷（同卷只改话号）。
#[allow(clippy::too_many_arguments)]
fn move_chapter_pages(
    conn: &Connection,
    asset_id: i64,
    source_volume_id: Option<i64>,
    source_chapter_no: f64,
    target_volume_id: i64,
    target_chapter_no: f64,
    chapter_title: Option<&str>,
) -> Result<usize> {
    let mut ids: Vec<i64> = Vec::new();
    if let Some(source_volume_id) = source_volume_id {
        let mut statement = conn.prepare(
            "SELECT id FROM page_index
             WHERE asset_id = ?1
                OR (volume_id = ?2 AND chapter_no IS NOT NULL AND ABS(chapter_no - ?3) < 0.0005)
             ORDER BY page_no",
        )?;
        ids = statement
            .query_map(params![asset_id, source_volume_id, source_chapter_no], |row| row.get(0))?
            .filter_map(Result::ok)
            .collect();
    }
    if ids.is_empty() {
        let mut statement = conn.prepare(
            "SELECT id FROM page_index WHERE asset_id = ?1 ORDER BY page_no",
        )?;
        ids = statement
            .query_map([asset_id], |row| row.get(0))?
            .filter_map(Result::ok)
            .collect();
    }
    if ids.is_empty() {
        return Ok(0);
    }

    let same_volume = source_volume_id == Some(target_volume_id);
    if same_volume {
        for id in &ids {
            conn.execute(
                "UPDATE page_index SET chapter_no = ?1, chapter_title = COALESCE(?2, chapter_title), asset_id = ?3 WHERE id = ?4",
                params![target_chapter_no, chapter_title, asset_id, id],
            )?;
        }
    } else {
        let base: i64 = conn.query_row(
            "SELECT COALESCE(MAX(page_no), 0) FROM page_index WHERE volume_id = ?1",
            [target_volume_id],
            |row| row.get(0),
        )?;
        for (index, id) in ids.iter().enumerate() {
            conn.execute(
                "UPDATE page_index SET volume_id = ?1, page_no = ?2, chapter_no = ?3, chapter_title = COALESCE(?4, chapter_title), asset_id = ?5 WHERE id = ?6",
                params![
                    target_volume_id,
                    base + index as i64 + 1,
                    target_chapter_no,
                    chapter_title,
                    asset_id,
                    id
                ],
            )?;
        }
    }
    Ok(ids.len())
}

/// 把一整卷的页搬到目标卷，保持 (chapter_no, page_no) 顺序。
fn move_volume_pages(
    conn: &Connection,
    source_volume_id: i64,
    target_volume_id: i64,
) -> Result<usize> {
    if source_volume_id == target_volume_id {
        return Ok(0);
    }
    let mut statement = conn.prepare(
        "SELECT id FROM page_index WHERE volume_id = ?1
         ORDER BY COALESCE(chapter_no, 0), page_no",
    )?;
    let ids: Vec<i64> = statement
        .query_map([source_volume_id], |row| row.get(0))?
        .filter_map(Result::ok)
        .collect();
    if ids.is_empty() {
        return Ok(0);
    }
    let base: i64 = conn.query_row(
        "SELECT COALESCE(MAX(page_no), 0) FROM page_index WHERE volume_id = ?1",
        [target_volume_id],
        |row| row.get(0),
    )?;
    for (index, id) in ids.iter().enumerate() {
        conn.execute(
            "UPDATE page_index SET volume_id = ?1, page_no = ?2 WHERE id = ?3",
            params![target_volume_id, base + index as i64 + 1, id],
        )?;
    }
    Ok(ids.len())
}

/// 更改一话 / 一巻的归属。`source_chapter_no = None` 表示操作对象是一整卷。
#[allow(clippy::too_many_arguments)]
pub fn change_unit(
    conn: &Connection,
    db: &Path,
    source_work_id: i64,
    source_volume_no: i64,
    source_chapter_no: Option<f64>,
    target_work_id: i64,
    target_volume_no: i64,
    target_chapter_no: Option<f64>,
) -> Result<MangaChangeReport> {
    if source_volume_no <= 0 || target_volume_no <= 0 {
        bail!("卷号必须是正整数");
    }
    if work_title(conn, source_work_id)?.is_none() {
        bail!("原作品不存在");
    }
    let target_title = work_title(conn, target_work_id)?.ok_or_else(|| anyhow!("目标作品不存在"))?;
    ensure_target_structure_compatible(conn, target_work_id, source_chapter_no.is_some())?;

    let transaction = conn.unchecked_transaction()?;
    let now = now_ms();
    let app_data = db.parent().unwrap_or_else(|| Path::new("."));
    let mut file_moves = FileMoves::new();
    let mut moved_assets = 0usize;
    let mut moved_pages = 0usize;
    let mut cover_map: HashMap<String, String> = HashMap::new();
    let mut moves: Vec<MovedAsset> = Vec::new();

    if let Some(source_chapter_no) = source_chapter_no {
        let target_chapter_no = target_chapter_no.ok_or_else(|| anyhow!("缺少目标话号"))?;
        if !(target_chapter_no.is_finite() && target_chapter_no > 0.0) {
            bail!("话号必须是正数");
        }
        let new_key = format!("chapter-{target_chapter_no:.3}");

        struct AssetRow {
            id: i64,
            unit_key: String,
            chapter_title: Option<String>,
            asset_path: Option<String>,
            cover_path: Option<String>,
        }
        let assets: Vec<AssetRow> = {
            let mut statement = transaction.prepare(
                "SELECT id, unit_key, chapter_title, asset_path, cover_path
                 FROM assets
                 WHERE work_id = ?1 AND unit_type = 'chapter' AND deleted_at IS NULL
                   AND status != 'superseded'
                   AND chapter_no IS NOT NULL AND ABS(chapter_no - ?2) < 0.0005
                 ORDER BY id DESC",
            )?;
            let mapped = statement.query_map(
                params![source_work_id, source_chapter_no],
                |row| {
                    Ok(AssetRow {
                        id: row.get(0)?,
                        unit_key: row.get(1)?,
                        chapter_title: row.get(2)?,
                        asset_path: row.get(3)?,
                        cover_path: row.get(4)?,
                    })
                },
            )?;
            mapped.filter_map(Result::ok).collect()
        };
        if assets.is_empty() {
            bail!(
                "第{}话找不到对应的本地资产（可能已清理或只存在于卷映射里）",
                fmt_number(source_chapter_no)
            );
        }
        if assets.len() > 1 {
            bail!(
                "第{}话存在 {} 条资产，无法自动更改（请先合并或清理重复资产）",
                fmt_number(source_chapter_no),
                assets.len()
            );
        }

        let moving_ids: Vec<i64> = assets.iter().map(|asset| asset.id).collect();
        for asset in &assets {
            let mut statement = transaction.prepare(
                "SELECT id, deleted_at FROM assets
                 WHERE work_id = ?1 AND unit_key = ?2",
            )?;
            let conflicts: Vec<(i64, Option<i64>)> = statement
                .query_map(params![target_work_id, new_key], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?))
                })?
                .filter_map(Result::ok)
                .collect();
            for (id, deleted_at) in conflicts {
                if moving_ids.contains(&id) {
                    continue;
                }
                if deleted_at.is_none() {
                    bail!(
                        "目标作品已有第{}话，请换一个话号",
                        fmt_number(target_chapter_no)
                    );
                }
                bail!(
                    "目标作品存在已删除的历史资产占用第{}话，请先清理后再更改",
                    fmt_number(target_chapter_no)
                );
            }
            let _ = &asset.unit_key;
        }

        let target_volume_id = ensure_volume(&transaction, target_work_id, target_volume_no)?;
        let source_volume_id: Option<i64> = transaction
            .query_row(
                "SELECT id FROM volumes WHERE work_id = ?1 AND volume_no = ?2 AND deleted_at IS NULL",
                params![source_work_id, source_volume_no],
                |row| row.get(0),
            )
            .optional()?;

        for asset in &assets {
            moved_pages += move_chapter_pages(
                &transaction,
                asset.id,
                source_volume_id,
                source_chapter_no,
                target_volume_id,
                target_chapter_no,
                asset.chapter_title.as_deref(),
            )?;

            let new_asset_path = assets_root(db)
                .join(target_work_id.to_string())
                .join(format!("{new_key}.cbz"));
            if let Some(old) = asset.asset_path.as_deref().filter(|value| !value.is_empty()) {
                ensure_asset_not_shared(&transaction, old)?;
            }
            let moved_asset_path =
                relocate(asset.asset_path.as_deref(), &new_asset_path, app_data, &mut file_moves)?;
            let new_cover_path = covers_root(db)
                .join(target_work_id.to_string())
                .join(format!("{new_key}.jpg"));
            let moved_cover_path =
                relocate(asset.cover_path.as_deref(), &new_cover_path, app_data, &mut file_moves)?;
            if let (Some(old), Some(new)) = (&asset.cover_path, &moved_cover_path) {
                cover_map.insert(old.clone(), new.clone());
            }
            let new_asset_path_text = moved_asset_path
                .unwrap_or_else(|| new_asset_path.to_string_lossy().into_owned());

            transaction.execute(
                "UPDATE assets SET
                     work_id = ?1, unit_key = ?2, volume_no = ?3, chapter_no = ?4,
                     asset_path = ?5, cover_path = ?6, updated_at = ?7
                 WHERE id = ?8",
                params![
                    target_work_id,
                    new_key,
                    target_volume_no,
                    target_chapter_no,
                    new_asset_path_text,
                    moved_cover_path,
                    now,
                    asset.id
                ],
            )?;
            if let Some(old) = &asset.asset_path {
                update_remote_map(&transaction, old, &new_asset_path_text, target_work_id)?;
                moves.push(MovedAsset {
                    old_path: old.clone(),
                    new_path: new_asset_path_text.clone(),
                    work_id: target_work_id,
                    volume_id: target_volume_id,
                    volume_no: target_volume_no,
                    chapter_no: Some(target_chapter_no),
                });
            }
            moved_assets += 1;
        }

        move_chapter_covers(
            &transaction,
            db,
            source_work_id,
            source_volume_no,
            Some(source_chapter_no),
            target_work_id,
            target_volume_no,
            Some(target_chapter_no),
            &cover_map,
        )?;
        // MUPD-03 / B1：卷话映射必须跟着「更改」走，否则下次自动排卷会把
        // 刚改走的话又按旧映射拉回去。
        transaction.execute(
            "DELETE FROM volume_chapter_map
             WHERE work_id = ?1 AND ABS(chapter_no - ?2) < 0.0005",
            params![source_work_id, source_chapter_no],
        )?;
        if target_has_volume_map(&transaction, target_work_id)? {
            upsert_change_volume_map(
                &transaction,
                target_work_id,
                target_volume_no,
                target_chapter_no,
                now,
            )?;
        }

        recount_volume(&transaction, target_volume_id)?;
        if let Some(source_volume_id) = source_volume_id {
            recount_volume(&transaction, source_volume_id)?;
            prune_empty_volume(&transaction, source_volume_id, source_work_id, source_volume_no)?;
        }
        sync_work_covers_after_move(
            &transaction,
            source_work_id,
            target_work_id,
            &cover_map,
            now,
        )?;
        sync_upload_jobs(&transaction, &moves)?;
        bump_work_updated(&transaction, source_work_id, now)?;
        bump_work_updated(&transaction, target_work_id, now)?;
        let source_left: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM assets
              WHERE work_id = ?1 AND deleted_at IS NULL AND status != 'superseded'",
            [source_work_id],
            |row| row.get(0),
        )?;

        transaction.commit()?;
        file_moves.commit();
        return Ok(MangaChangeReport {
            message: format!(
                "已把第{}话更改到「{}」第{}卷 · 第{}话{}",
                fmt_number(source_chapter_no),
                target_title,
                target_volume_no,
                fmt_number(target_chapter_no),
                if source_left == 0 { "（源作品已无内容）" } else { "" }
            ),
            target_work_id,
            target_work_title: target_title,
            target_volume_no,
            target_chapter_no: Some(target_chapter_no),
            moved_assets,
            moved_pages,
        });
    }

    // ---------------- 整卷 ----------------
    struct VolumeAssetRow {
        id: i64,
        unit_type: String,
        unit_key: String,
        chapter_no: Option<f64>,
        asset_path: Option<String>,
        cover_path: Option<String>,
    }
    let assets: Vec<VolumeAssetRow> = {
        let mut statement = transaction.prepare(
            "SELECT id, unit_type, unit_key, chapter_no, asset_path, cover_path
             FROM assets
             WHERE work_id = ?1 AND volume_no = ?2 AND deleted_at IS NULL
               AND status != 'superseded'
             ORDER BY id DESC",
        )?;
        let mapped = statement.query_map(params![source_work_id, source_volume_no], |row| {
            Ok(VolumeAssetRow {
                id: row.get(0)?,
                unit_type: row.get(1)?,
                unit_key: row.get(2)?,
                chapter_no: row.get(3)?,
                asset_path: row.get(4)?,
                cover_path: row.get(5)?,
            })
        })?;
        mapped.filter_map(Result::ok).collect()
    };
    if assets.is_empty() {
        bail!("第{source_volume_no}卷找不到对应的本地资产");
    }
    if assets.len() > 1 && assets.iter().any(|asset| asset.unit_type == "volume") {
        // 整卷型 + 分话型混在同卷时不做隐式批量迁移，避免唯一键冲突/串改。
        // 下面仍允许「分话型整卷迁移」（多条 chapter 资产各有独立 unit_key）。
        let volume_count = assets.iter().filter(|asset| asset.unit_type == "volume").count();
        if volume_count > 0 && assets.len() > 1 {
            bail!("第{source_volume_no}卷同时存在卷资产与多条分话资产，无法自动整卷更改；请先清理或逐话更改");
        }
    }

    let moving_ids: Vec<i64> = assets.iter().map(|asset| asset.id).collect();
    for asset in &assets {
        let new_key = if asset.unit_type == "volume" || asset.chapter_no.is_none() {
            format!("volume-{target_volume_no}")
        } else {
            format!("chapter-{:.3}", asset.chapter_no.unwrap_or(0.0))
        };
        if new_key == asset.unit_key && target_work_id == source_work_id && target_volume_no == source_volume_no {
            continue;
        }
        let mut statement = transaction.prepare(
            "SELECT id, deleted_at FROM assets
             WHERE work_id = ?1 AND unit_key = ?2",
        )?;
        let conflicts: Vec<(i64, Option<i64>)> = statement
            .query_map(params![target_work_id, new_key], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?))
            })?
            .filter_map(Result::ok)
            .collect();
        for (id, deleted_at) in conflicts {
            if moving_ids.contains(&id) {
                continue;
            }
            if deleted_at.is_none() {
                bail!("目标作品已有同一卷/同一话（{}），请换一个卷号或先处理冲突", new_key);
            }
            bail!("目标作品存在已删除的历史资产占用（{new_key}），请先清理后再更改");
        }
    }

    let target_volume_id = ensure_volume(&transaction, target_work_id, target_volume_no)?;
    let source_volume_id: Option<i64> = transaction
        .query_row(
            "SELECT id FROM volumes WHERE work_id = ?1 AND volume_no = ?2 AND deleted_at IS NULL",
            params![source_work_id, source_volume_no],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(source_volume_id) = source_volume_id {
        moved_pages += move_volume_pages(&transaction, source_volume_id, target_volume_id)?;
    }

    for asset in &assets {
        let new_key = if asset.unit_type == "volume" || asset.chapter_no.is_none() {
            format!("volume-{target_volume_no}")
        } else {
            format!("chapter-{:.3}", asset.chapter_no.unwrap_or(0.0))
        };
        let new_asset_path = assets_root(db)
            .join(target_work_id.to_string())
            .join(format!("{new_key}.cbz"));
        if let Some(old) = asset.asset_path.as_deref().filter(|value| !value.is_empty()) {
            ensure_asset_not_shared(&transaction, old)?;
        }
        let moved_asset =
            relocate(asset.asset_path.as_deref(), &new_asset_path, app_data, &mut file_moves)?;
        let new_cover_path = covers_root(db)
            .join(target_work_id.to_string())
            .join(format!("{new_key}.jpg"));
        let moved_cover =
            relocate(asset.cover_path.as_deref(), &new_cover_path, app_data, &mut file_moves)?;
        if let (Some(old), Some(new)) = (&asset.cover_path, &moved_cover) {
            cover_map.insert(old.clone(), new.clone());
        }
        let asset_path_text =
            moved_asset.unwrap_or_else(|| new_asset_path.to_string_lossy().into_owned());
        transaction.execute(
            "UPDATE assets SET work_id = ?1, unit_key = ?2, volume_no = ?3,
                 asset_path = ?4, cover_path = ?5, updated_at = ?6
             WHERE id = ?7",
            params![
                target_work_id,
                new_key,
                target_volume_no,
                asset_path_text,
                moved_cover,
                now,
                asset.id
            ],
        )?;
        if let Some(old) = &asset.asset_path {
            update_remote_map(&transaction, old, &asset_path_text, target_work_id)?;
            moves.push(MovedAsset {
                old_path: old.clone(),
                new_path: asset_path_text.clone(),
                work_id: target_work_id,
                volume_id: target_volume_id,
                volume_no: target_volume_no,
                chapter_no: asset.chapter_no,
            });
        }
        moved_assets += 1;
    }

    move_chapter_covers(
        &transaction,
        db,
        source_work_id,
        source_volume_no,
        None,
        target_work_id,
        target_volume_no,
        target_chapter_no,
        &cover_map,
    )?;
    // 整卷迁移：删掉源作品该卷的映射；目标作品已有映射体系时补上被搬走的话。
    transaction.execute(
        "DELETE FROM volume_chapter_map WHERE work_id = ?1 AND volume_no = ?2",
        params![source_work_id, source_volume_no],
    )?;
    if target_has_volume_map(&transaction, target_work_id)? {
        for asset in &assets {
            if let Some(chapter_no) = asset.chapter_no {
                upsert_change_volume_map(
                    &transaction,
                    target_work_id,
                    target_volume_no,
                    chapter_no,
                    now,
                )?;
            }
        }
    }

    recount_volume(&transaction, target_volume_id)?;
    if let Some(source_volume_id) = source_volume_id {
        recount_volume(&transaction, source_volume_id)?;
        prune_empty_volume(&transaction, source_volume_id, source_work_id, source_volume_no)?;
    }
    sync_work_covers_after_move(
        &transaction,
        source_work_id,
        target_work_id,
        &cover_map,
        now,
    )?;
    sync_upload_jobs(&transaction, &moves)?;
    bump_work_updated(&transaction, source_work_id, now)?;
    bump_work_updated(&transaction, target_work_id, now)?;
    let source_left: i64 = transaction.query_row(
        "SELECT COUNT(*) FROM assets
          WHERE work_id = ?1 AND deleted_at IS NULL AND status != 'superseded'",
        [source_work_id],
        |row| row.get(0),
    )?;
    transaction.commit()?;
    file_moves.commit();

    Ok(MangaChangeReport {
        message: format!(
            "已把第{}卷更改到「{}」第{}卷{}",
            source_volume_no,
            target_title,
            target_volume_no,
            if source_left == 0 { "（源作品已无内容）" } else { "" }
        ),
        target_work_id,
        target_work_title: target_title,
        target_volume_no,
        target_chapter_no,
        moved_assets,
        moved_pages,
    })
}

fn fmt_number(value: f64) -> String {
    if (value.fract()).abs() < f64::EPSILON {
        format!("{}", value as i64)
    } else {
        format!("{value:.2}")
    }
}

/// 目标作品是否已经有一套卷话映射（有才补映射；没有就保持本地资产卷号口径）。
fn target_has_volume_map(conn: &Connection, work_id: i64) -> Result<bool> {
    let exists: i64 = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM volume_chapter_map WHERE work_id = ?1)",
        params![work_id],
        |row| row.get(0),
    )?;
    Ok(exists != 0)
}

/// 在目标作品映射体系里登记/更新某一话的卷号（保留原有 title/provider 字段）。
fn upsert_change_volume_map(
    conn: &Connection,
    work_id: i64,
    volume_no: i64,
    chapter_no: f64,
    now: i64,
) -> Result<()> {
    let existing: Option<(Option<String>, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT title, provider, provider_id FROM volume_chapter_map
             WHERE work_id = ?1 AND ABS(chapter_no - ?2) < 0.0005
             ORDER BY volume_no LIMIT 1",
            params![work_id, chapter_no],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    conn.execute(
        "DELETE FROM volume_chapter_map
         WHERE work_id = ?1 AND ABS(chapter_no - ?2) < 0.0005",
        params![work_id, chapter_no],
    )?;
    let (title, provider, provider_id) = match existing {
        Some((title, provider, provider_id)) => (title, provider, provider_id),
        None => (None, Some("manual".to_string()), None),
    };
    conn.execute(
        "INSERT INTO volume_chapter_map(
             work_id, volume_no, chapter_no, title, provider, provider_id, fetched_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            work_id,
            volume_no,
            chapter_no,
            title,
            provider,
            provider_id,
            now
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;
    use rusqlite::params;

    fn add_volume_row(conn: &Connection, work_id: i64, volume_no: i64) -> i64 {
        let now = store::now_ms();
        conn.execute(
            "INSERT INTO volumes(work_id, volume_no, title, page_count, created_at, updated_at) VALUES (?1, ?2, ?3, 0, ?4, ?4)",
            params![work_id, volume_no, format!("第{volume_no}卷"), now],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    fn add_chapter_asset(
        conn: &Connection,
        db: &Path,
        work_id: i64,
        volume_id: i64,
        volume_no: i64,
        chapter_no: f64,
        pages: i64,
    ) -> i64 {
        let now = store::now_ms();
        let key = format!("chapter-{chapter_no:.3}");
        let asset_path = db
            .parent()
            .unwrap()
            .join("assets")
            .join(work_id.to_string())
            .join(format!("{key}.cbz"));
        conn.execute(
            "INSERT INTO assets(
                 work_id, unit_type, unit_key, volume_no, chapter_no, chapter_title,
                 asset_path, page_count, created_at, updated_at
             ) VALUES (?1, 'chapter', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
            params![
                work_id,
                key,
                volume_no,
                chapter_no,
                format!("ch {chapter_no}"),
                asset_path.to_string_lossy().to_string(),
                pages,
                now
            ],
        )
        .unwrap();
        let asset_id = conn.last_insert_rowid();
        let base: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(page_no), 0) FROM page_index WHERE volume_id = ?1",
                [volume_id],
                |row| row.get(0),
            )
            .unwrap();
        for index in 1..=pages {
            conn.execute(
                "INSERT INTO page_index(
                     volume_id, page_no, file_name, data_offset, compressed_size,
                     uncompressed_size, compression_method, crc32, chapter_no
                 ) VALUES (?1, ?2, ?3, 0, 0, 0, 0, 0, ?4)",
                params![volume_id, base + index, format!("p{index}.png"), chapter_no],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT OR REPLACE INTO chapter_covers(
                 work_id, volume_no, chapter_key, chapter_no, chapter_title,
                 cover_path, source, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'first_page', ?7)",
            params![
                work_id,
                volume_no,
                format!("{chapter_no:.3}"),
                chapter_no,
                format!("ch {chapter_no}"),
                db.parent()
                    .unwrap()
                    .join("covers")
                    .join(work_id.to_string())
                    .join(format!("chapter-{chapter_no:.3}.jpg"))
                    .to_string_lossy()
                    .to_string(),
                now
            ],
        )
        .unwrap();
        asset_id
    }

    #[test]
    fn move_chapter_to_new_work_volume_and_chapter() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("wenman.db");
        let conn = store::open_db(&db).unwrap();
        let source = store::insert_work(&conn, "manga", "源作品", None).unwrap();
        let target = store::insert_work(&conn, "manga", "目标作品", None).unwrap();
        let source_volume = add_volume_row(&conn, source, 1);
        let asset_id = add_chapter_asset(&conn, &db, source, source_volume, 1, 12.0, 3);
        let old_asset_path = db
            .parent()
            .unwrap()
            .join("assets")
            .join(source.to_string())
            .join("chapter-12.000.cbz")
            .to_string_lossy()
            .to_string();
        let job_payload = serde_json::json!({
            "id": "job-1",
            "path": old_asset_path,
            "asset_path": old_asset_path,
            "work_id": source,
            "volume_id": source_volume,
            "volume_no": 1,
            "chapter_no": 12.0,
            "category": "manga",
            "status": "pending"
        })
        .to_string();
        conn.execute(
            "INSERT INTO jobs(job_type, entity_id, status, payload_json, retry_count, error, created_at, updated_at)
             VALUES ('upload', 'job-1', 'pending', ?1, 0, NULL, 1, 1)",
            [job_payload],
        )
        .unwrap();

        let report = change_unit(
            &conn,
            &db,
            source,
            1,
            Some(12.0),
            target,
            3,
            Some(20.0),
        )
        .unwrap();
        assert_eq!(report.moved_assets, 1);
        assert_eq!(report.moved_pages, 3);

        let job_payload: String = conn
            .query_row(
                "SELECT payload_json FROM jobs WHERE job_type = 'upload' AND entity_id = 'job-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let job_value: serde_json::Value = serde_json::from_str(&job_payload).unwrap();
        assert_eq!(job_value["work_id"], serde_json::json!(target));
        assert_eq!(job_value["volume_no"], serde_json::json!(3));
        assert_eq!(job_value["chapter_no"], serde_json::json!(20.0));
        assert!(job_value["asset_path"]
            .as_str()
            .unwrap()
            .ends_with("chapter-20.000.cbz"));

        let (work_id, unit_key, volume_no, chapter_no): (i64, String, Option<i64>, Option<f64>) =
            conn.query_row(
                "SELECT work_id, unit_key, volume_no, chapter_no FROM assets WHERE id = ?1",
                [asset_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(work_id, target);
        assert_eq!(unit_key, "chapter-20.000");
        assert_eq!(volume_no, Some(3));
        assert_eq!(chapter_no, Some(20.0));

        let target_volume_id: i64 = conn
            .query_row(
                "SELECT id FROM volumes WHERE work_id = ?1 AND volume_no = 3",
                [target],
                |row| row.get(0),
            )
            .unwrap();
        let (pages, chapters): (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), COUNT(DISTINCT chapter_no) FROM page_index WHERE volume_id = ?1",
                [target_volume_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(pages, 3);
        assert_eq!(chapters, 1);

        let source_cover_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chapter_covers WHERE work_id = ?1",
                [source],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(source_cover_count, 0);
        let target_cover_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chapter_covers WHERE work_id = ?1 AND volume_no = 3 AND chapter_key = '20.000'",
                [target],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(target_cover_count, 1);

        // 同一位置再放一话 -> 必须冲突拒绝
        let source_volume_again = add_volume_row(&conn, source, 2);
        add_chapter_asset(&conn, &db, source, source_volume_again, 2, 21.0, 1);
        let error = change_unit(&conn, &db, source, 2, Some(21.0), target, 3, Some(20.0)).unwrap_err();
        assert!(format!("{error:#}").contains("目标作品已有第20话"), "{error:#}");
    }

    #[test]
    fn move_whole_volume_asset() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("wenman.db");
        let conn = store::open_db(&db).unwrap();
        let source = store::insert_work(&conn, "manga", "源作品", None).unwrap();
        let target = store::insert_work(&conn, "manga", "目标作品", None).unwrap();
        let source_volume = add_volume_row(&conn, source, 1);
        let now = store::now_ms();
        let asset_path = db.parent().unwrap().join("assets").join(source.to_string()).join("volume-1.cbz");
        conn.execute(
            "INSERT INTO assets(
                 work_id, unit_type, unit_key, volume_no, chapter_no,
                 asset_path, page_count, created_at, updated_at
             ) VALUES (?1, 'volume', 'volume-1', 1, NULL, ?2, 2, ?3, ?3)",
            params![source, asset_path.to_string_lossy().to_string(), now],
        )
        .unwrap();
        let asset_id = conn.last_insert_rowid();
        for page in 1..=2 {
            conn.execute(
                "INSERT INTO page_index(
                     volume_id, page_no, file_name, data_offset, compressed_size,
                     uncompressed_size, compression_method, crc32
                 ) VALUES (?1, ?2, ?3, 0, 0, 0, 0, 0)",
                params![source_volume, page, format!("p{page}.png")],
            )
            .unwrap();
        }

        let report = change_unit(&conn, &db, source, 1, None, target, 5, None).unwrap();
        assert_eq!(report.moved_assets, 1);
        assert_eq!(report.moved_pages, 2);
        let (work_id, unit_key, volume_no): (i64, String, Option<i64>) = conn
            .query_row(
                "SELECT work_id, unit_key, volume_no FROM assets WHERE id = ?1",
                [asset_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(work_id, target);
        assert_eq!(unit_key, "volume-5");
        assert_eq!(volume_no, Some(5));
        let target_volume_id: i64 = conn
            .query_row(
                "SELECT id FROM volumes WHERE work_id = ?1 AND volume_no = 5",
                [target],
                |row| row.get(0),
            )
            .unwrap();
        let pages: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM page_index WHERE volume_id = ?1",
                [target_volume_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pages, 2);
        let source_volumes: i64 = conn
            .query_row("SELECT COUNT(*) FROM volumes WHERE work_id = ?1", [source], |row| row.get(0))
            .unwrap();
        assert_eq!(source_volumes, 0);
    }

    #[test]
    fn change_unit_syncs_volume_chapter_map_and_finds_mismatched_asset() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("wenman.db");
        let conn = store::open_db(&db).unwrap();
        let source = store::insert_work(&conn, "manga", "源作品", None).unwrap();
        let target = store::insert_work(&conn, "manga", "目标作品", None).unwrap();
        let source_volume = add_volume_row(&conn, source, 1);
        add_volume_row(&conn, target, 3);
        // 旧数据：资产在卷 1，但映射把第 5 话排到了卷 2（卷号漂移）。
        add_chapter_asset(&conn, &db, source, source_volume, 1, 5.0, 2);
        store::upsert_volume_chapter_map(
            &conn,
            source,
            &[crate::volume_map::ChapterMapping {
                volume_no: Some(2),
                chapter_no: 5.0,
                title: None,
                provider: "test".to_string(),
                provider_id: None,
            }],
        )
        .unwrap();
        // 目标作品已有一套映射，改过去的话应补进去。
        store::upsert_volume_chapter_map(
            &conn,
            target,
            &[crate::volume_map::ChapterMapping {
                volume_no: Some(1),
                chapter_no: 1.0,
                title: None,
                provider: "test".to_string(),
                provider_id: None,
            }],
        )
        .unwrap();

        let report = change_unit(&conn, &db, source, 1, Some(5.0), target, 3, Some(5.0)).unwrap();
        assert_eq!(report.moved_assets, 1);

        let source_maps = store::load_volume_chapter_map(&conn, source).unwrap();
        assert!(
            !source_maps
                .iter()
                .any(|mapping| (mapping.chapter_no - 5.0).abs() < 0.0005),
            "源作品的旧映射应移除"
        );
        let target_maps = store::load_volume_chapter_map(&conn, target).unwrap();
        assert!(
            target_maps
                .iter()
                .any(|mapping| (mapping.chapter_no - 5.0).abs() < 0.0005
                    && mapping.volume_no == Some(3)),
            "目标作品映射应更新到目标卷: {target_maps:?}"
        );
    }

    /// MUPD-01 / MREAD-03：更改不能把 app_data 之外的用户源文件 rename 走。
    #[test]
    fn change_unit_refuses_to_move_user_source_file() {
        let app = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let db = app.path().join("wenman.db");
        let conn = store::open_db(&db).unwrap();
        let source = store::insert_work(&conn, "manga", "源作品", None).unwrap();
        let target = store::insert_work(&conn, "manga", "目标作品", None).unwrap();
        let source_volume = add_volume_row(&conn, source, 1);
        let user_zip = outside.path().join("合集.zip");
        std::fs::write(&user_zip, b"user-source").unwrap();
        let now = store::now_ms();
        conn.execute(
            "INSERT INTO assets(work_id, unit_type, unit_key, volume_no, chapter_no,
                 asset_path, page_count, created_at, updated_at)
             VALUES (?1, 'volume', 'volume-1', 1, NULL, ?2, 1, ?3, ?3)",
            params![source, user_zip.to_string_lossy().to_string(), now],
        )
        .unwrap();
        let asset_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO page_index(volume_id, page_no, file_name, data_offset,
                 compressed_size, uncompressed_size, compression_method, crc32)
             VALUES (?1, 1, 'p1.png', 0, 0, 0, 0, 0)",
            [source_volume],
        )
        .unwrap();

        let error = change_unit(&conn, &db, source, 1, None, target, 5, None).unwrap_err();
        assert!(format!("{error:#}").contains("应用数据目录之外"), "{error:#}");
        assert!(user_zip.exists(), "用户源文件必须仍在原处");
        assert_eq!(std::fs::read(&user_zip).unwrap(), b"user-source");
        let (work_id, asset_path): (i64, String) = conn
            .query_row(
                "SELECT work_id, asset_path FROM assets WHERE id = ?1",
                [asset_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(work_id, source, "失败必须回滚资产归属");
        assert_eq!(asset_path, user_zip.to_string_lossy());
    }

    /// MUPD-01：多个资产共享同一 canonical 文件时，拒绝按路径搬移其中一个。
    #[test]
    fn change_unit_refuses_shared_asset_path() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("wenman.db");
        let conn = store::open_db(&db).unwrap();
        let source = store::insert_work(&conn, "manga", "源作品", None).unwrap();
        let target = store::insert_work(&conn, "manga", "目标作品", None).unwrap();
        let source_volume = add_volume_row(&conn, source, 1);
        let first = add_chapter_asset(&conn, &db, source, source_volume, 1, 1.0, 1);
        let second = add_chapter_asset(&conn, &db, source, source_volume, 1, 2.0, 1);
        let shared_path: String = conn
            .query_row(
                "SELECT asset_path FROM assets WHERE id = ?1",
                [first],
                |row| row.get(0),
            )
            .unwrap();
        conn.execute(
            "UPDATE assets SET asset_path = ?1 WHERE id = ?2",
            params![shared_path, second],
        )
        .unwrap();

        let error = change_unit(&conn, &db, source, 1, Some(1.0), target, 2, Some(1.0))
            .unwrap_err();
        assert!(format!("{error:#}").contains("共享"), "{error:#}");
        assert!(std::path::Path::new(&shared_path).starts_with(dir.path()));
        let (work_id, asset_path): (i64, String) = conn
            .query_row(
                "SELECT work_id, asset_path FROM assets WHERE id = ?1",
                [first],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(work_id, source);
        assert_eq!(asset_path, shared_path);
    }

    /// MUPD-01：上传台账遇到同一旧路径对应多条资产位移时，必须拒绝而不是串改。
    #[test]
    fn sync_upload_jobs_rejects_ambiguous_shared_path() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("wenman.db");
        let conn = store::open_db(&db).unwrap();
        let now = store::now_ms();
        let payload = serde_json::json!({
            "id": "job-a",
            "path": "/shared/volume-1.cbz",
            "asset_path": "/shared/volume-1.cbz",
            "work_id": 1,
        })
        .to_string();
        conn.execute(
            "INSERT INTO jobs(job_type, entity_id, status, payload_json, retry_count,
                 error, created_at, updated_at)
             VALUES ('upload', 'job-a', 'pending', ?1, 0, NULL, ?2, ?2)",
            params![payload, now],
        )
        .unwrap();
        let moves = vec![
            MovedAsset {
                old_path: "/shared/volume-1.cbz".to_string(),
                new_path: "/new/a.cbz".to_string(),
                work_id: 2,
                volume_id: 3,
                volume_no: 2,
                chapter_no: Some(1.0),
            },
            MovedAsset {
                old_path: "/shared/volume-1.cbz".to_string(),
                new_path: "/new/b.cbz".to_string(),
                work_id: 2,
                volume_id: 3,
                volume_no: 2,
                chapter_no: Some(2.0),
            },
        ];
        let error = sync_upload_jobs(&conn, &moves).unwrap_err();
        assert!(format!("{error:#}").contains("多个资产匹配"), "{error:#}");
        let payload: String = conn
            .query_row(
                "SELECT payload_json FROM jobs WHERE entity_id = 'job-a'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            payload.contains("/shared/volume-1.cbz"),
            "台账不得被改写: {payload}"
        );
    }

    /// MUPD-05：文件搬移后后续步骤失败 → DB 与已搬文件一起回滚；重试可成功，
    /// 不会因为目标文件已存在而永久卡死。
    #[test]
    fn change_unit_rolls_back_files_on_failure_and_retry_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("wenman.db");
        let conn = store::open_db(&db).unwrap();
        let source = store::insert_work(&conn, "manga", "源作品", None).unwrap();
        let target = store::insert_work(&conn, "manga", "目标作品", None).unwrap();
        let source_volume = add_volume_row(&conn, source, 1);
        let asset_id = add_chapter_asset(&conn, &db, source, source_volume, 1, 12.0, 2);
        let (old_asset, old_cover): (String, String) = conn
            .query_row(
                "SELECT a.asset_path, c.cover_path
                   FROM assets a LEFT JOIN chapter_covers c
                     ON c.work_id = a.work_id AND ABS(c.chapter_no - a.chapter_no) < 0.0005
                  WHERE a.id = ?1",
                [asset_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let old_asset = PathBuf::from(old_asset);
        let old_cover = PathBuf::from(old_cover);
        std::fs::create_dir_all(old_asset.parent().unwrap()).unwrap();
        std::fs::create_dir_all(old_cover.parent().unwrap()).unwrap();
        std::fs::write(&old_asset, b"asset-bytes").unwrap();
        std::fs::write(&old_cover, b"cover-bytes").unwrap();
        conn.execute(
            "UPDATE assets SET cover_path = ?2 WHERE id = ?1",
            params![asset_id, old_cover.to_string_lossy().to_string()],
        )
        .unwrap();
        // 目标封面已存在：让流程在“资产已搬走、封面搬移”这一步失败。
        let new_asset = dir
            .path()
            .join("assets")
            .join(target.to_string())
            .join("chapter-20.000.cbz");
        let new_cover = dir
            .path()
            .join("covers")
            .join(target.to_string())
            .join("chapter-20.000.jpg");
        std::fs::create_dir_all(new_cover.parent().unwrap()).unwrap();
        std::fs::write(&new_cover, b"conflict").unwrap();

        let error = change_unit(&conn, &db, source, 1, Some(12.0), target, 3, Some(20.0))
            .unwrap_err();
        assert!(format!("{error:#}").contains("目标文件已存在"), "{error:#}");
        // 回滚：资产文件必须回到旧路径、新路径不存在；DB 仍指向源作品旧路径。
        assert!(old_asset.exists(), "失败后资产文件必须回滚到旧路径");
        assert_eq!(std::fs::read(&old_asset).unwrap(), b"asset-bytes");
        assert!(!new_asset.exists(), "失败后不得留下搬走的资产文件");
        assert!(old_cover.exists(), "失败后封面文件必须回滚");
        let (work_id, asset_path): (i64, String) = conn
            .query_row(
                "SELECT work_id, asset_path FROM assets WHERE id = ?1",
                [asset_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(work_id, source);
        assert_eq!(asset_path, old_asset.to_string_lossy());

        // 清除冲突后重试：应成功而不是“目标已存在”卡死。
        std::fs::remove_file(&new_cover).unwrap();
        let report = change_unit(&conn, &db, source, 1, Some(12.0), target, 3, Some(20.0))
            .expect("重试应成功");
        assert_eq!(report.moved_assets, 1);
        assert!(new_asset.exists());
        assert!(!old_asset.exists());
        let (work_id, asset_path): (i64, String) = conn
            .query_row(
                "SELECT work_id, asset_path FROM assets WHERE id = ?1",
                [asset_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(work_id, target);
        assert_eq!(asset_path, new_asset.to_string_lossy());
    }

    /// MUPD-05：搬走封面后源作品 cover_path 不能悬空；目标作品空封面应接上。
    #[test]
    fn change_unit_syncs_work_cover_paths_after_move() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("wenman.db");
        let conn = store::open_db(&db).unwrap();
        let source = store::insert_work(&conn, "manga", "源作品", None).unwrap();
        let target = store::insert_work(&conn, "manga", "目标作品", None).unwrap();
        let source_volume = add_volume_row(&conn, source, 1);
        let asset_id = add_chapter_asset(&conn, &db, source, source_volume, 1, 5.0, 1);
        let (asset_path, cover_path): (String, String) = conn
            .query_row(
                "SELECT a.asset_path, c.cover_path
                   FROM assets a JOIN chapter_covers c
                     ON c.work_id = a.work_id AND ABS(c.chapter_no - a.chapter_no) < 0.0005
                  WHERE a.id = ?1",
                [asset_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        conn.execute(
            "UPDATE assets SET cover_path = ?2 WHERE id = ?1",
            params![asset_id, cover_path],
        )
        .unwrap();
        conn.execute(
            "UPDATE works SET cover_path = ?2 WHERE id = ?1",
            params![source, cover_path],
        )
        .unwrap();
        for path in [PathBuf::from(&asset_path), PathBuf::from(&cover_path)] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"x").unwrap();
        }
        let new_cover = dir
            .path()
            .join("covers")
            .join(target.to_string())
            .join("chapter-7.000.jpg");

        let report = change_unit(&conn, &db, source, 1, Some(5.0), target, 2, Some(7.0))
            .expect("更改应成功");
        assert_eq!(report.moved_assets, 1);
        assert!(new_cover.exists(), "封面应搬到目标作品目录");
        let source_cover: Option<String> = conn
            .query_row(
                "SELECT cover_path FROM works WHERE id = ?1",
                [source],
                |row| row.get::<_, Option<String>>(0),
            )
            .unwrap();
        assert!(
            source_cover.is_none(),
            "源作品已无剩余资产/封面，cover_path 必须置空而不是悬空: {source_cover:?}"
        );
        let target_cover: Option<String> = conn
            .query_row(
                "SELECT cover_path FROM works WHERE id = ?1",
                [target],
                |row| row.get::<_, Option<String>>(0),
            )
            .unwrap();
        assert_eq!(target_cover.as_deref(), Some(new_cover.to_string_lossy().as_ref()));
    }

    /// P04-3 / MUPD-10：目标作品已有纯卷/纯话结构时，混级更改必须明确拒绝。
    #[test]
    fn change_unit_rejects_mixed_target_structure() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("wenman.db");
        let conn = store::open_db(&db).unwrap();
        let source = store::insert_work(&conn, "manga", "源作品", None).unwrap();
        let volume_target = store::insert_work(&conn, "manga", "纯卷作品", None).unwrap();
        let chapter_target = store::insert_work(&conn, "manga", "纯话作品", None).unwrap();
        let source_volume = add_volume_row(&conn, source, 1);
        add_chapter_asset(&conn, &db, source, source_volume, 1, 1.0, 1);
        let now = store::now_ms();
        conn.execute(
            "INSERT INTO assets(work_id, unit_type, unit_key, volume_no, asset_path,
                 page_count, created_at, updated_at)
             VALUES (?1, 'volume', 'volume-1', 1, '/tmp/v1.cbz', 1, ?2, ?2)",
            params![volume_target, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO assets(work_id, unit_type, unit_key, volume_no, chapter_no,
                 asset_path, page_count, created_at, updated_at)
             VALUES (?1, 'chapter', 'chapter-1.000', 1, 1.0, '/tmp/c1.cbz', 1, ?2, ?2)",
            params![chapter_target, now],
        )
        .unwrap();

        let error = change_unit(&conn, &db, source, 1, Some(1.0), volume_target, 2, Some(2.0))
            .unwrap_err();
        assert!(format!("{error:#}").contains("卷型结构"), "{error:#}");
        let error = change_unit(&conn, &db, source, 1, None, chapter_target, 2, None)
            .unwrap_err();
        assert!(format!("{error:#}").contains("话型结构"), "{error:#}");
    }

    /// P04-3 / MUPD-10：同一话多条资产不做隐式批量覆盖，明确拒绝。
    #[test]
    fn change_unit_rejects_multiple_assets_for_same_chapter() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("wenman.db");
        let conn = store::open_db(&db).unwrap();
        let source = store::insert_work(&conn, "manga", "源作品", None).unwrap();
        let target = store::insert_work(&conn, "manga", "目标作品", None).unwrap();
        let source_volume = add_volume_row(&conn, source, 1);
        let first = add_chapter_asset(&conn, &db, source, source_volume, 1, 1.0, 1);
        let now = store::now_ms();
        // 历史脏数据：同话号第二条资产（不同 unit_key 避开唯一约束）。
        let second_path = db
            .parent()
            .unwrap()
            .join("assets")
            .join(source.to_string())
            .join("volume-9.cbz");
        conn.execute(
            "INSERT INTO assets(work_id, unit_type, unit_key, volume_no, chapter_no,
                 asset_path, page_count, created_at, updated_at)
             VALUES (?1, 'chapter', 'volume-9', 1, 1.0, ?2, 1, ?3, ?3)",
            params![source, second_path.to_string_lossy().to_string(), now],
        )
        .unwrap();
        let _ = first;
        let error = change_unit(&conn, &db, source, 1, Some(1.0), target, 2, Some(1.0))
            .unwrap_err();
        assert!(format!("{error:#}").contains("存在 2 条资产"), "{error:#}");
    }

    /// P04-3 / MUPD-09：更改后来源/目标 works.updated_at、asset_remote_map.work_id、
    /// remote_assets.work_id 同步迁移。
    #[test]
    fn change_unit_bumps_work_updated_at_and_migrates_remote_work_id() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("wenman.db");
        let conn = store::open_db(&db).unwrap();
        let source = store::insert_work(&conn, "manga", "源作品", None).unwrap();
        let target = store::insert_work(&conn, "manga", "目标作品", None).unwrap();
        let source_volume = add_volume_row(&conn, source, 1);
        let asset_id = add_chapter_asset(&conn, &db, source, source_volume, 1, 3.0, 1);
        let old_asset: String = conn
            .query_row(
                "SELECT asset_path FROM assets WHERE id = ?1",
                [asset_id],
                |row| row.get(0),
            )
            .unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS asset_remote_map (
                asset_path TEXT PRIMARY KEY, work_id INTEGER NOT NULL,
                channel_id INTEGER NOT NULL, message_id INTEGER NOT NULL,
                file_size INTEGER NOT NULL, created_at INTEGER NOT NULL);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO asset_remote_map(asset_path, work_id, channel_id, message_id,
                 file_size, created_at) VALUES (?1, ?2, -100, 42, 10, 1)",
            params![old_asset, source],
        )
        .unwrap();
        let now = store::now_ms();
        conn.execute(
            "INSERT INTO remote_assets(work_id, asset_type, channel_id, message_id,
                 file_size, created_at, updated_at)
             VALUES (?1, 'cbz', -100, 42, 10, ?2, ?2)",
            params![source, now],
        )
        .unwrap();
        conn.execute(
            "UPDATE works SET updated_at = 1 WHERE id IN (?1, ?2)",
            params![source, target],
        )
        .unwrap();

        change_unit(&conn, &db, source, 1, Some(3.0), target, 2, Some(4.0)).unwrap();
        let (source_updated, target_updated): (i64, i64) = conn
            .query_row(
                "SELECT (SELECT updated_at FROM works WHERE id = ?1),
                        (SELECT updated_at FROM works WHERE id = ?2)",
                params![source, target],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(source_updated > 1 && target_updated > 1, "changed works need updated_at bump");
        let map_work: i64 = conn
            .query_row(
                "SELECT work_id FROM asset_remote_map WHERE channel_id = -100 AND message_id = 42",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(map_work, target);
        let remote_work: i64 = conn
            .query_row(
                "SELECT work_id FROM remote_assets WHERE channel_id = -100 AND message_id = 42",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remote_work, target);
    }
}
