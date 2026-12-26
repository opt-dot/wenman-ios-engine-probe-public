//! 阶段 17A：视频读路径 = **v4 原生**。
//!
//! ## 读哪张表
//!
//! | 用途 | 表 |
//! |---|---|
//! | 书架/详情元数据、本地 id | `sync_video_local` + `sync_video` |
//! | 分片（主 + 备份） | `sync_video_part` + `sync_video_part_backup` |
//! | 播放位置 | `sync_video_play`（order 最大）→ `sync_video.play_base_ms` |
//! | 封面文件 | `sync_video_local.cover_path` |
//! | 频道封面消息 | `sync_video.cover_msg` |
//!
//! ## v3 退役
//!
//! 15E 之前 v4 只有跨设备字段，本地 id / 路径 / 置顶 / 隐藏 / 播放时间都挂在 v3
//! `video_items` 上，所以 `list_v4` 需要 JOIN v3。17A 把这些字段迁进
//! `sync_video_local`（schema v43）后，读路径不再碰 v3：
//!
//! - 本地 id = `sync_video_local.id`（迁移时沿用原 `video_items.id`，命令参数不变）；
//! - 业务键一律字符串 `doc#<19 位>`，951 的 19 位 id 不再经过 i64→f64 舍入；
//! - 读模式设置 `sync.read` 仍保留（诊断用），但只有 v4 一条路径。
//!
//! ## 边界
//!
//! - 只读；不写 Telegram。
//! - 不碰 AI / 书库 / 音频。

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::store::{self, VideoItemRow, VideoPartRow};
use crate::sync::read_mode::ReadMode;

/// 读路径来源（v3 已退役，保留枚举只为设置兼容/诊断输出）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReadSource {
    V3,
    V4,
}

impl ReadSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::V3 => "v3",
            Self::V4 => "v4",
        }
    }
}

/// 设置里的模式：v3 值不再改变实际读路径，只作为诊断显示。
pub fn source(conn: &Connection) -> ReadSource {
    match crate::sync::read_mode::read_mode(conn).0 {
        ReadMode::V4 => ReadSource::V4,
        ReadMode::V3 => ReadSource::V4,
    }
}

/// 列表（书架/海报墙）。
pub fn list_videos(conn: &Connection, mode: crate::video_rank::SortMode) -> Result<Vec<VideoItemRow>, String> {
    let mut rows = store::list_videos(conn).map_err(|error| error.to_string())?;
    crate::video_rank::sort_videos(&mut rows, mode);
    Ok(rows)
}

/// 单条（详情/播放器）。
pub fn get_video(conn: &Connection, video_id: i64) -> Result<Option<VideoItemRow>, String> {
    store::get_video(conn, video_id).map_err(|error| error.to_string())
}

/// 分片：主分片 + 15A 备份副本（`copy_no > 0`）。
pub fn video_parts(conn: &Connection, video_id: i64) -> Result<Vec<VideoPartRow>, String> {
    store::video_parts(conn, video_id).map_err(|error| error.to_string())
}

/// 播放专用分片：与 `video_parts` 相同（v4 本机层已经把备份副本带上）。
pub fn playback_parts(conn: &Connection, video_id: i64) -> Result<Vec<VideoPartRow>, String> {
    video_parts(conn, video_id)
}

// ──────────────────────────────────────────────────────────────────────────
// 分片 → 播放 的组装线
// ──────────────────────────────────────────────────────────────────────────
//
// 分片表是**多写者共享**的（同步 op、本机上传、频道导入、手动改指都能写），
// 每一条都合法不代表**这一组**拼得起来。以前每个调用点各自 `for part in parts`
// 直接拼，坏行怎么进来的、该怎么补救，全散在各处。
//
// 这里收成一个纯函数：给一组行 + 文件大小，算出「哪一份副本能播、按什么区间播、
// 其余哪些还能当备份」。调用方只管用结果，不再自己判结构。

/// 一份副本（同一个 `copy_no`）拼出来是什么样。
#[derive(Debug, Clone)]
pub struct CopyLayout {
    pub copy_no: i64,
    /// 按 `part_no` 排好、且**字段合法**的分片（可能已重算 `byte_start`）。
    pub parts: Vec<VideoPartRow>,
    /// 各片长度之和。
    pub total: i64,
    /// 从 0 开始、逐段首尾相接。
    pub coherent: bool,
    /// 第一处断点：`(part_no, 记录里的 start, 按前序累计应为)`。
    pub first_break: Option<(i64, i64, i64)>,
    /// 被剔掉的行数（字段非法）。
    pub dropped: usize,
    /// 偏移是按 `part_no` 重算过的（字节没丢，只是位置记错）。
    pub offsets_rebuilt: bool,
    /// 库里记的文件大小和分片合计对不上。
    ///
    /// **以分片为准**：`size_bytes` 只是缓存，多片视频的它可能是"扫描时拿单片大小
    /// 猜的"（桌面库里有 7 部这样，分片本身完全正常）。这里只告警，不拦播放。
    pub size_mismatch: bool,
}

/// 组装结果。
#[derive(Debug, Clone)]
pub struct PlaybackLayout {
    /// 拿来播的那一份。
    pub primary: CopyLayout,
    /// 其它还有可用分片的副本（可以当备份端点）。
    pub backups: Vec<CopyLayout>,
    /// 为了能播做的调整，给人看/写日志。
    pub notes: Vec<String>,
}

impl PlaybackLayout {
    pub fn copies(&self) -> usize {
        1 + self.backups.len()
    }
}

/// 组装失败的两类原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssembleError {
    /// 一片都没有（没传完 / 被清掉）。
    NoParts(String),
    /// 有分片但结构不自洽，**而且不可安全修复**。
    Incoherent(String),
}

impl AssembleError {
    pub fn message(&self) -> &str {
        match self {
            Self::NoParts(text) | Self::Incoherent(text) => text,
        }
    }
}

fn part_is_legal(part: &VideoPartRow) -> bool {
    part.byte_len > 0 && part.message_id > 0 && part.channel_id != 0 && part.byte_start >= 0
}

/// 把一组分片行按 `copy_no` 分组、校验、必要时重算偏移。
///
/// 重算的判据是**可证明的**：各片长度之和正好等于 `size_bytes`（说明字节一个没少，
/// 只是 `byte_start` 记错了），此时按 `part_no` 顺序累加是唯一正确答案。
/// 别的任何情况都不猜 —— 瞎重算会把内容整体错位，比不播更糟。
fn layout_copies(parts: &[VideoPartRow], size_bytes: i64) -> Vec<CopyLayout> {
    let mut copy_nos: Vec<i64> = parts.iter().map(|part| part.copy_no).collect();
    copy_nos.sort_unstable();
    copy_nos.dedup();

    let mut layouts = Vec::with_capacity(copy_nos.len());
    for copy_no in copy_nos {
        let mut usable: Vec<VideoPartRow> = parts
            .iter()
            .filter(|part| part.copy_no == copy_no)
            .cloned()
            .collect();
        let total_rows = usable.len();
        usable.retain(part_is_legal);
        usable.sort_by_key(|part| part.part_no);
        let dropped = total_rows - usable.len();
        if usable.is_empty() {
            continue;
        }
        let total: i64 = usable.iter().map(|part| part.byte_len).sum();

        let mut offset = 0i64;
        let mut first_break = None;
        for part in &usable {
            if part.byte_start != offset && first_break.is_none() {
                first_break = Some((part.part_no, part.byte_start, offset));
            }
            offset += part.byte_len;
        }
        let mut coherent = first_break.is_none();
        let mut offsets_rebuilt = false;
        // `size_bytes` 只是缓存：对不上只记一笔，**不据此否定分片集**。
        // （多片视频的它可能是扫描时拿单片大小猜出来的。）
        let size_mismatch = size_bytes > 0 && total != size_bytes;
        if !coherent && size_bytes > 0 && total == size_bytes {
            // 字节齐全、只是偏移错位 → 可以安全重算。
            let mut running = 0i64;
            for part in usable.iter_mut() {
                part.byte_start = running;
                running += part.byte_len;
            }
            coherent = true;
            offsets_rebuilt = true;
            first_break = None;
        }
        layouts.push(CopyLayout {
            copy_no,
            parts: usable,
            total,
            coherent,
            first_break,
            dropped,
            offsets_rebuilt,
            size_mismatch,
        });
    }
    layouts
}

/// 组装播放计划：选一份能播的副本，其余当备份。
///
/// 选择顺序：**自洽的优先，其次 `copy_no` 小的**。没有自洽的就报 `Incoherent`，
/// 由调用方决定怎么提示（**不要**当成"源缺失"打标记）。
///
/// ## 改这里之前先读 `HANDOFF.md` §5.4（分片数据规范）
///
/// 三个容易改错的地方：
/// 1. **`byte_start` 与 `size_bytes` 都是派生量**，库里存的那份只是缓存 ——
///    所以 `size_bytes` 和分片合计对不上时**以分片为准**（只记 `size_mismatch`），
///    绝不能据此判定"分片坏了"。多片视频的 `size_bytes` 曾经被猜成单片大小。
/// 2. 自愈只有一种情况可做：`total == size_bytes` 且偏移错位 → 按 `part_no` 重算。
///    其它任何情况都不能瞎重算（会把内容整体错位，比不播更糟）。
/// 3. 新增"按副本选路"的逻辑请加在这里，**不要**在调用方再写一遍 ——
///    以前播放/诊断各自拼分片，坏行的判定标准都不一样。
pub fn assemble_playback(
    parts: &[VideoPartRow],
    size_bytes: i64,
) -> Result<PlaybackLayout, AssembleError> {
    if parts.is_empty() {
        return Err(AssembleError::NoParts(
            "这个视频还没有远端分片（可能尚未上传完成）".to_string(),
        ));
    }
    let mut layouts = layout_copies(parts, size_bytes);
    if layouts.is_empty() {
        return Err(AssembleError::NoParts(format!(
            "{} 条分片全部字段非法（channel/message/长度）",
            parts.len()
        )));
    }
    layouts.sort_by_key(|layout| (if layout.coherent { 0 } else { 1 }, layout.copy_no));

    let mut notes: Vec<String> = Vec::new();
    let primary = layouts[0].clone();
    if !primary.coherent {
        let (part_no, got, want) = primary.first_break.unwrap_or((-1, 0, 0));
        return Err(AssembleError::Incoherent(format!(
            "副本 {} 区间不连续（part={part_no} 记的是 {got}，按前序累计应为 {want}；\
             各片合计 {} 与文件大小 {size_bytes} 不一致，不能安全重算）",
            primary.copy_no, primary.total
        )));
    }
    if primary.dropped > 0 {
        notes.push(format!("剔除 {} 条字段非法的分片", primary.dropped));
    }
    if primary.offsets_rebuilt {
        notes.push(format!(
            "副本 {} 的偏移按 part_no 重算（各片合计与文件大小一致 {}）",
            primary.copy_no, size_bytes
        ));
    }
    if primary.size_mismatch {
        notes.push(format!(
            "文件大小记录 {size_bytes} 与分片合计 {} 不一致，按分片为准",
            primary.total
        ));
    }

    let backups: Vec<CopyLayout> = layouts
        .into_iter()
        .filter(|layout| layout.copy_no != primary.copy_no)
        .collect();

    Ok(PlaybackLayout {
        primary,
        backups,
        notes,
    })
}

/// 播放位置：`sync_video_play` 里 order 最大的那条，没有就落 `play_base_ms`。
pub fn video_progress(conn: &Connection, video_id: i64) -> Result<i64, String> {
    store::video_progress(conn, video_id).map_err(|error| error.to_string())
}

/// 详情页元数据（时长/分辨率）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoMeta {
    pub duration_ms: i64,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

pub fn video_meta(conn: &Connection, video_id: i64) -> Result<Option<VideoMeta>, String> {
    Ok(get_video(conn, video_id)?.map(|row| VideoMeta {
        duration_ms: row.duration_ms,
        width: row.width,
        height: row.height,
    }))
}

/// 本地写入播放位置后，把 v4 的**本设备寄存器**也更新到同一个值。
///
/// 这不是发 op（发 op 仍由 shadow 负责），只是让读路径立刻看到本机进度；
/// order 取该 key 当前最大值 + 1，后面真正更晚的远端 op 仍然能覆盖它。
pub fn mirror_local_play(
    conn: &Connection,
    video_id: i64,
    position_ms: i64,
    now_ms: i64,
) -> Result<bool, String> {
    if position_ms < 0 {
        return Err(format!("播放位置为负：{position_ms}"));
    }
    let Some(key) = crate::video_local::key_of(conn, video_id).map_err(|e| e.to_string())? else {
        return Ok(false);
    };
    let Some(dev) = store::get_setting(conn, "device.id")
        .ok()
        .flatten()
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(false);
    };
    let next_order: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(\"order\"), 0) + 1 FROM sync_video_play WHERE key = ?1",
            [&key],
            |row| row.get(0),
        )
        .map_err(|error| format!("读 v4 播放 order 失败：{error}"))?;
    conn.execute(
        "INSERT INTO sync_video_play (key, dev, pos_ms, \"order\")
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(key, dev) DO UPDATE SET
             pos_ms = excluded.pos_ms,
             \"order\" = excluded.\"order\"
         WHERE excluded.\"order\" >= sync_video_play.\"order\"",
        rusqlite::params![key, dev, position_ms, next_order],
    )
    .map_err(|error| format!("写 v4 本机播放位置失败：{error}"))?;
    let _ = conn.execute(
        "UPDATE sync_video SET updated_at = ?2 WHERE key = ?1",
        rusqlite::params![key, now_ms],
    );
    // v5.2：同步写共享活动表，`video_progress`/列表读路径优先读它。
    crate::video_local::set_video_activity_progress(conn, video_id, position_ms, now_ms)
        .map_err(|error| error.to_string())?;
    Ok(true)
}

/// 诊断：v4 live 但没有本机行（迁移后应为 0）。
pub fn live_without_anchor(conn: &Connection) -> Result<i64, String> {
    conn.query_row(
        "SELECT COUNT(*) FROM sync_video s
          WHERE s.deleted = 0 AND s.alias_of IS NULL
            AND NOT EXISTS (SELECT 1 FROM sync_video_local l WHERE l.key = s.key)",
        [],
        |row| row.get(0),
    )
    .map_err(|error| format!("读 live_without_anchor 失败：{error}"))
}

/// 诊断：本机行没有分片（墙上不会出现，但数据还在）。
pub fn local_without_parts(conn: &Connection) -> Result<i64, String> {
    conn.query_row(
        "SELECT COUNT(*) FROM sync_video_local l
          WHERE l.status != 'deleted'
            AND NOT EXISTS (SELECT 1 FROM sync_video_part p WHERE p.key = l.key)",
        [],
        |row| row.get(0),
    )
    .map_err(|error| format!("读 local_without_parts 失败：{error}"))
}

/// 诊断：墙上行数。
pub fn wall_count(conn: &Connection) -> Result<i64, String> {
    conn.query_row(
        "SELECT COUNT(*) FROM sync_video_local l
          LEFT JOIN sync_video s ON s.key = l.key
          WHERE l.status != 'deleted' AND COALESCE(s.deleted, 0) = 0
            AND EXISTS (SELECT 1 FROM sync_video_part p WHERE p.key = l.key)",
        [],
        |row| row.get(0),
    )
    .map_err(|error| format!("读墙计数失败：{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;
    use crate::sync::read_mode::READ_MODE_SETTING;

    fn db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().expect("临时目录");
        let conn = store::open_db(&dir.path().join("wenman.db")).expect("开库");
        (dir, conn)
    }

    fn seed(conn: &Connection) {
        let one = store::insert_video_item(conn, "v4 标题", 1000, Some("E:/v/one.mp4")).expect("1");
        store::set_video_doc_id(conn, one, 1).expect("doc");
        store::set_video_meta(conn, one, 240000, Some(1920), Some(1080), Some("h264")).expect("meta");
        store::add_video_part(conn, one, 0, -1001, 700, 0, 1000).expect("part");
        store::set_video_cover(conn, one, Some("E:/tmp/cover.jpg")).expect("cover");
        store::set_video_progress_at(conn, one, 600, 1000).expect("play");

        let local = store::insert_video_item(conn, "本地-only", 500, Some("E:/v/two.mp4")).expect("2");
        store::add_video_part(conn, local, 0, -1001, 701, 0, 500).expect("part2");
    }

    // ── 组装线：分片 → 播放计划 ──────────────────────────────────────────

    fn part(copy_no: i64, part_no: i64, msg: i32, start: i64, len: i64) -> VideoPartRow {
        VideoPartRow {
            part_no,
            copy_no,
            channel_id: -1001,
            message_id: msg,
            byte_start: start,
            byte_len: len,
        }
    }

    #[test]
    fn assemble_picks_coherent_primary_and_keeps_backups() {
        let parts = vec![
            part(0, 0, 700, 0, 1000),
            part(0, 1, 701, 1000, 2000),
            part(1, 0, 900, 0, 3000),
        ];
        let layout = assemble_playback(&parts, 3000).expect("能拼");
        assert_eq!(layout.primary.copy_no, 0);
        assert_eq!(layout.primary.total, 3000);
        assert_eq!(layout.primary.parts.len(), 2);
        assert_eq!(layout.backups.len(), 1);
        assert_eq!(layout.backups[0].copy_no, 1);
        assert!(layout.notes.is_empty(), "结构正常不该有告警：{:?}", layout.notes);
    }

    /// 分片集连续、但库里记的文件大小对不上 —— 桌面库里 7 部多片视频就是这样
    /// （`size_bytes` 是扫描时拿单片大小猜的）。**以分片为准**，只记一条 note。
    #[test]
    fn assemble_notes_size_mismatch_and_trusts_parts() {
        let parts = vec![part(0, 0, 700, 0, 1000), part(0, 1, 701, 1000, 1000)];
        let layout = assemble_playback(&parts, 1000).expect("分片连续就该能播");
        assert_eq!(layout.primary.total, 2000, "长度以分片合计为准");
        assert!(layout.primary.size_mismatch);
        assert!(
            layout.notes.iter().any(|note| note.contains("按分片为准")),
            "要说清楚以谁为准：{:?}",
            layout.notes
        );
    }

    /// 字节齐全、只是 byte_start 记错 → 可证明的安全重算。
    #[test]
    fn assemble_rebuilds_offsets_when_lengths_match_size() {
        let parts = vec![part(0, 0, 700, 0, 1000), part(0, 1, 701, 1200, 2000)];
        let layout = assemble_playback(&parts, 3000).expect("总长对得上就能修");
        assert!(layout.primary.offsets_rebuilt);
        let spans: Vec<(i64, i64)> = layout
            .primary
            .parts
            .iter()
            .map(|part| (part.byte_start, part.byte_len))
            .collect();
        assert_eq!(spans, vec![(0, 1000), (1000, 2000)]);
    }

    /// 字段非法的行被剔除，其余照常组装。
    #[test]
    fn assemble_drops_illegal_rows() {
        let mut bad = part(0, 1, 0, 1000, 500); // message_id = 0
        bad.channel_id = -1001;
        let parts = vec![part(0, 0, 700, 0, 1000), bad];
        let layout = assemble_playback(&parts, 0).expect("主片还在");
        assert_eq!(layout.primary.parts.len(), 1);
        assert_eq!(layout.primary.dropped, 1);
        assert!(layout.notes.iter().any(|note| note.contains("剔除")));
    }

    /// 一条分片都没有 → NoParts（这和"结构坏了"是两码事）。
    #[test]
    fn assemble_reports_no_parts_distinctly() {
        assert!(matches!(
            assemble_playback(&[], 0),
            Err(AssembleError::NoParts(_))
        ));
    }

    /// 主副本有**真缺口**（既接不上、合计又对不上大小，无法证明能重算）→ 换自洽的备份。
    #[test]
    fn assemble_falls_back_to_coherent_backup_copy() {
        let parts = vec![
            part(0, 0, 700, 0, 1000),
            part(0, 1, 701, 1500, 1000), // 中间空 500 字节
            part(1, 0, 900, 0, 2000),    // 干净的一份备份
        ];
        let layout = assemble_playback(&parts, 3000).expect("备份能救");
        assert_eq!(layout.primary.copy_no, 1, "换成自洽的备份");
        assert_eq!(layout.primary.total, 2000);
    }

    #[test]
    fn reads_v4_local_without_v3_anchor() {
        let (_dir, conn) = db();
        seed(&conn);
        store::set_setting(&conn, READ_MODE_SETTING, "v4").expect("切 v4");
        let rows = list_videos(&conn, crate::video_rank::SortMode::Default).expect("列表");
        assert_eq!(rows.len(), 2);
        let one = rows.iter().find(|row| row.id == 1).expect("doc1");
        assert_eq!(one.title, "v4 标题");
        assert_eq!(one.duration_ms, 240000);
        assert_eq!(one.cover_path.as_deref(), Some("E:/tmp/cover.jpg"));
        assert_eq!(one.position_ms, 600);
        assert_eq!(one.size_bytes, 1000, "大小由分片字节和算出来");
        assert!(rows.iter().any(|row| row.title == "本地-only"));
        assert_eq!(live_without_anchor(&conn).expect("diag"), 0);
    }

    #[test]
    fn parts_and_progress_come_from_sync_tables() {
        let (_dir, conn) = db();
        seed(&conn);
        let parts = video_parts(&conn, 1).expect("parts");
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].message_id, 700);
        assert_eq!(video_progress(&conn, 1).expect("play"), 600);
        assert_eq!(video_meta(&conn, 1).expect("meta").unwrap().duration_ms, 240000);
    }

    #[test]
    fn backup_copies_are_appended_for_playback() {
        let (_dir, conn) = db();
        seed(&conn);
        store::add_video_part_copy(&conn, 1, 1, 0, -1001, 900, 0, 1500).expect("backup");
        let parts = playback_parts(&conn, 1).expect("playback");
        let copy_nos: Vec<i64> = parts.iter().map(|part| part.copy_no).collect();
        assert_eq!(copy_nos, vec![0, 1], "主分片 + 备份副本");
        assert_eq!(parts[1].message_id, 900);
    }

    #[test]
    fn mirror_local_play_updates_the_local_register() {
        let (_dir, conn) = db();
        seed(&conn);
        store::set_setting(&conn, "device.id", "dev-a").expect("dev");
        assert!(mirror_local_play(&conn, 1, 1234, 5000).expect("mirror"));
        assert_eq!(video_progress(&conn, 1).expect("play"), 1234);
    }
}
