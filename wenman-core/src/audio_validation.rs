//! 音频库校验：稳定身份、版本分组、精确重复处理。
//!
//! 设计稿见 `wenman/docs/音频校验与多版本源选择方案-20261223.md`。
//!
//! 校验只在桌面端做，由音频相关事件置 dirty 后运行一次；移动端只消费
//! 同步索引里的结果（`uid` / `song_key` / `source_preferred` / 隐藏标记）。
//!
//! 这里只做“能从本机数据库/本地文件确定”的校验：
//! - 本地文件补 `content_hash` / `file_mtime`；
//! - 给每条曲目算 `song_key`；
//! - 同 `song_key` 下 `content_hash + file_size` 相同的行判为精确重复，
//!   保留最新/可播放的一条，其余写 `duplicate_of`（隐藏，不删文件）；
//! - 同 `song_key` 下不同内容的行是不同版本，全部保留并选一个默认源：
//!   FLAC 优先，多个 FLAC 取位深/采样率更高者。
//!
//! 纯远端（没有 `local_path`、也没有 `content_hash`）的行无法在这里算哈希；
//! 它们会保留为需要远端下载验证的候选，由 src-tauri 侧下载后用
//! [`set_audio_asset_content_hash`] 写入，再跑一次本模块。

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::store::{self, Connection};

pub const VALIDATION_DIRTY_KEY: &str = "audio.validation.dirty";
pub const VALIDATION_LAST_RUN_KEY: &str = "audio.validation.last_run_at";
pub const VALIDATION_LAST_ERROR_KEY: &str = "audio.validation.last_error";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AudioValidationReport {
    /// 参与本轮校验的曲目数
    pub processed: usize,
    /// 逻辑歌曲组数（按 song_key）
    pub song_groups: usize,
    /// 本地文件补算 content_hash 的数量
    pub content_hashes_filled: usize,
    /// 精确重复组数
    pub duplicate_groups: usize,
    /// 被标记为 duplicate_of 的隐藏行数
    pub hidden_duplicates: usize,
    /// 被置为 source_preferred 的行数（每个歌曲组一个）
    pub preferred_updated: usize,
    /// 缺少 content_hash 且同组存在同大小候选的远端行数（需要从 Telegram 下载验证）
    pub needs_remote_hash: usize,
    /// 上述需要下载验证的具体 `audio_assets.id`（src-tauri 用它逐条下载算哈希）
    #[serde(default)]
    pub remote_hash_candidates: Vec<i64>,
    /// 人话摘要
    pub message: String,
}

#[derive(Debug, Clone)]
struct AudioRow {
    id: i64,
    title: Option<String>,
    artist: Option<String>,
    album_artist: Option<String>,
    file_name: String,
    local_path: String,
    file_size: i64,
    content_hash: Option<String>,
    file_mtime: Option<i64>,
    remote_message_id: Option<i64>,
    remote_channel_id: Option<i64>,
    bit_depth: Option<i64>,
    sample_rate: Option<i64>,
    bitrate_kbps: Option<i64>,
    created_at: i64,
    updated_at: i64,
    uid: Option<String>,
    song_key: Option<String>,
    source_preferred: i64,
    duplicate_of: Option<i64>,
}

/// 把曲名/艺术家规整成可比较的片段：小写、只保留字母数字、空白折叠。
///
/// 注意：不要把格式/大小/专辑放进来——不同格式/版本必须能归到同一个
/// `song_key` 下，供版本选择使用。
pub fn normalize_song_part(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_space = true;
    for ch in text.chars().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() {
            out.push(ch);
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    out.trim().to_string()
}

/// 逻辑歌曲 key：`标题|艺术家`。
///
/// 标题缺失时退回文件名（去扩展名）——与导入时的显示口径一致；艺术家缺失
/// 时留空，避免把「未知艺术家」本身写死成跨语言的不同 key。
pub fn song_key(title: Option<&str>, artist: Option<&str>, file_name: &str) -> String {
    let title_key = match title.map(str::trim).filter(|value| !value.is_empty()) {
        // 只对“回退到文件名”的路径去扩展名；真实标题里的点不能当扩展名切掉。
        Some(value) => normalize_song_part(value),
        None => {
            let file_name = file_name.trim();
            let stem = Path::new(file_name)
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or(file_name);
            normalize_song_part(stem)
        }
    };
    let artist_key = artist.map(normalize_song_part).unwrap_or_default();
    format!("{title_key}|{artist_key}")
}

fn format_of(file_name: &str) -> String {
    Path::new(file_name)
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default()
}

fn format_rank(file_name: &str) -> u8 {
    match format_of(file_name).as_str() {
        "flac" => 0,
        "wav" => 1,
        "aiff" | "aif" => 2,
        "mp3" => 5,
        "m4a" | "aac" | "ogg" | "opus" => 6,
        "" => 9,
        _ => 8,
    }
}

fn has_remote(row: &AudioRow) -> bool {
    row.remote_message_id.is_some() && row.remote_channel_id.is_some()
}

/// 精确重复组里“保留哪一条”的排序。
///
/// 内容相同，保留哪条对播放没影响；保留有 remote 定位、最近上传的那条，
/// 避免把唯一可播放的副本隐藏掉。远端 message_id 在同一频道内单调递增，
/// 所以越大越新；没有远端时用本地文件 mtime / updated_at / id。
fn duplicate_keep_key(row: &AudioRow) -> (u8, i64, i64, i64, i64) {
    (
        u8::from(has_remote(row)),
        row.remote_message_id.unwrap_or(0),
        row.file_mtime.unwrap_or(0),
        row.updated_at,
        row.id,
    )
}

/// 版本组默认源的排序：格式优先 → 位深 → 采样率 → 码率 → 可播放 → 新 → id。
///
/// `source_preferred` 是给客户端的“默认播哪个”提示；没有 FLAC 时按降级顺序。
fn preferred_key(row: &AudioRow) -> (Reverse<u8>, i64, i64, i64, u8, i64, i64, i64) {
    (
        Reverse(format_rank(&row.file_name)),
        row.bit_depth.unwrap_or(0),
        row.sample_rate.unwrap_or(0),
        row.bitrate_kbps.unwrap_or(0),
        u8::from(has_remote(row)),
        row.remote_message_id.unwrap_or(0),
        row.updated_at,
        row.id,
    )
}

/// 校验是否需要跑（dirty 标记）。
pub fn is_audio_validation_dirty(conn: &Connection) -> Result<bool> {
    Ok(store::get_setting(conn, VALIDATION_DIRTY_KEY)?
        .map(|value| value.trim() == "1")
        .unwrap_or(false))
}

/// 标记音频库需要重新校验。只由音频相关事件调用。
pub fn mark_audio_validation_dirty(conn: &Connection) -> Result<()> {
    store::set_setting(conn, VALIDATION_DIRTY_KEY, "1")
}

/// 清除 dirty（校验成功或显式确认后）。
pub fn clear_audio_validation_dirty(conn: &Connection) -> Result<()> {
    store::set_setting(conn, VALIDATION_DIRTY_KEY, "0")
}

/// 给远端验证流程写回算好的内容哈希。
pub fn set_audio_asset_content_hash(
    conn: &Connection,
    asset_id: i64,
    content_hash: &str,
) -> Result<()> {
    let value = content_hash.trim();
    if value.is_empty() {
        return Ok(());
    }
    conn.execute(
        "UPDATE audio_assets SET content_hash = ?2, updated_at = ?3 WHERE id = ?1",
        rusqlite::params![asset_id, value, store::now_ms()],
    )?;
    Ok(())
}

/// 远端下载校验写回：哈希与实际字节数一起写，避免旧库 `file_size` 失准导致
/// 「哈希相同但大小不同」而漏判精确重复。
pub fn set_audio_asset_remote_fingerprint(
    conn: &Connection,
    asset_id: i64,
    content_hash: &str,
    file_size: i64,
) -> Result<()> {
    let value = content_hash.trim();
    if value.is_empty() {
        return Ok(());
    }
    conn.execute(
        "UPDATE audio_assets
         SET content_hash = ?2,
             file_size = CASE WHEN ?3 > 0 THEN ?3 ELSE file_size END,
             updated_at = ?4
         WHERE id = ?1",
        rusqlite::params![asset_id, value, file_size, store::now_ms()],
    )?;
    Ok(())
}

fn load_rows(conn: &Connection) -> Result<Vec<AudioRow>> {
    let mut stmt = conn.prepare(
        "SELECT a.id, a.title, a.artist, w.album_artist, a.file_name, a.local_path,
                a.file_size, a.content_hash, a.file_mtime,
                a.remote_message_id, a.remote_channel_id,
                a.bit_depth, a.sample_rate, a.bitrate_kbps,
                a.created_at, a.updated_at, a.uid, a.song_key,
                a.source_preferred, a.duplicate_of
         FROM audio_assets a
         JOIN audio_works w ON w.id = a.audio_work_id
         WHERE a.deleted_at IS NULL
         ORDER BY a.id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(AudioRow {
            id: row.get(0)?,
            title: row.get(1)?,
            artist: row.get(2)?,
            album_artist: row.get(3)?,
            file_name: row.get(4)?,
            local_path: row.get(5)?,
            file_size: row.get(6)?,
            content_hash: row.get(7)?,
            file_mtime: row.get(8)?,
            remote_message_id: row.get(9)?,
            remote_channel_id: row.get(10)?,
            bit_depth: row.get(11)?,
            sample_rate: row.get(12)?,
            bitrate_kbps: row.get(13)?,
            created_at: row.get(14)?,
            updated_at: row.get(15)?,
            uid: row.get(16)?,
            song_key: row.get(17)?,
            source_preferred: row.get(18)?,
            duplicate_of: row.get(19)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 给本地有文件但缺 `content_hash` / `file_mtime` 的行补指纹。
///
/// 只补缺失值，不覆盖已有哈希；外部修改后的新哈希由导入/更新流程写入。
/// 文件不存在或读失败的行跳过（不当作错误，下一次音频事件还会再试）。
fn refresh_local_fingerprints(conn: &Connection) -> Result<usize> {
    let mut filled = 0usize;
    let mut pending: Vec<(i64, String)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, local_path FROM audio_assets
             WHERE deleted_at IS NULL
               AND TRIM(COALESCE(local_path, '')) <> ''
               AND (content_hash IS NULL OR TRIM(content_hash) = '' OR file_mtime IS NULL)",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            pending.push(row?);
        }
    }
    for (id, path) in pending {
        let source = Path::new(&path);
        let Ok(metadata) = std::fs::metadata(source) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let mtime = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis() as i64);
        let existing: Option<String> = conn
            .query_row(
                "SELECT content_hash FROM audio_assets WHERE id = ?1",
                rusqlite::params![id],
                |row| row.get(0),
            )
            .unwrap_or(None);
        let need_hash = existing
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .is_none();
        let hash = if need_hash {
            store::source_content_hash(source).ok()
        } else {
            None
        };
        let changed = conn.execute(
            "UPDATE audio_assets
             SET content_hash = COALESCE(?2, content_hash),
                 file_mtime   = COALESCE(?3, file_mtime)
             WHERE id = ?1",
            rusqlite::params![id, hash, mtime],
        )?;
        if changed > 0 && (hash.is_some() || mtime.is_some()) {
            filled += 1;
        }
    }
    Ok(filled)
}

/// 运行一次完整校验。
///
/// 返回的报告只包含本模块能确认的结果；纯远端候选还没有下载验证时，
/// `needs_remote_hash` 会大于 0，调用方可以下载候选、写回 hash 后再跑一次。
pub fn validate_audio_library(conn: &Connection) -> Result<AudioValidationReport> {
    let content_hashes_filled = refresh_local_fingerprints(conn)?;
    let mut rows = load_rows(conn)?;
    let original_song_keys: Vec<Option<String>> =
        rows.iter().map(|row| row.song_key.clone()).collect();

    // 先把 song_key 写回内存并统计。
    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, row) in rows.iter_mut().enumerate() {
        let artist = row
            .artist
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .or(row.album_artist.as_deref());
        let key = song_key(row.title.as_deref(), artist, &row.file_name);
        row.song_key = Some(key.clone());
        groups.entry(key).or_default().push(index);
    }

    let mut duplicate_groups = 0usize;
    let mut hidden_duplicates = 0usize;
    let mut preferred_updated = 0usize;
    let mut needs_remote_hash = 0usize;
    let mut remote_hash_candidates: Vec<i64> = Vec::new();

    // 先算隐藏标记：每个 song_key 内只有 content_hash+size 都相同才算精确重复。
    // 纯远端缺 hash 的行不猜，交给远端验证；这里只统计候选。
    let mut hidden: HashMap<usize, i64> = HashMap::new();
    for indices in groups.values() {
        let mut by_content: HashMap<(String, i64), Vec<usize>> = HashMap::new();
        let mut no_hash: Vec<usize> = Vec::new();
        for &index in indices {
            let row = &rows[index];
            match row
                .content_hash
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                Some(hash) => by_content
                    .entry((hash.to_string(), row.file_size))
                    .or_default()
                    .push(index),
                None => no_hash.push(index),
            }
        }
        for members in by_content.values() {
            if members.len() < 2 {
                continue;
            }
            duplicate_groups += 1;
            let winner = *members
                .iter()
                .max_by_key(|&&index| duplicate_keep_key(&rows[index]))
                .expect("非空重复组");
            for &member in members {
                if member != winner {
                    hidden.insert(member, rows[winner].id);
                    hidden_duplicates += 1;
                }
            }
        }
        // 同组里有“有哈希”和“没哈希”行时，无法证明没哈希的那条是不是重复；
        // 返回计数让调用方决定是否下载远端文件来验证。
        if !no_hash.is_empty() && (by_content.len() > 1 || !by_content.is_empty()) {
            let sizes: Vec<i64> = indices.iter().map(|&index| rows[index].file_size).collect();
            for index in no_hash {
                if has_remote(&rows[index])
                    && sizes
                        .iter()
                        .filter(|&&size| size == rows[index].file_size)
                        .count()
                        > 1
                {
                    needs_remote_hash += 1;
                    remote_hash_candidates.push(rows[index].id);
                }
            }
        }
    }

    // 默认源：每个 song_key 的未隐藏行里选一个。
    let mut preferred: HashMap<usize, bool> = HashMap::new();
    for indices in groups.values() {
        let candidates: Vec<usize> = indices
            .iter()
            .copied()
            .filter(|index| !hidden.contains_key(index))
            .collect();
        let Some(best) = candidates
            .iter()
            .copied()
            .max_by_key(|&index| preferred_key(&rows[index]))
        else {
            continue;
        };
        let _ = best;
        for index in candidates {
            preferred.insert(index, index == best);
        }
    }

    // 写回 DB：只在字段真的变化时更新。
    for (index, row) in rows.iter().enumerate() {
        let new_song_key = row.song_key.clone();
        let new_duplicate_of = hidden.get(&index).copied();
        let new_preferred = i64::from(*preferred.get(&index).unwrap_or(&false));
        if original_song_keys[index] != new_song_key {
            conn.execute(
                "UPDATE audio_assets SET song_key = ?2, updated_at = ?3 WHERE id = ?1",
                rusqlite::params![row.id, new_song_key, store::now_ms()],
            )?;
        }
        if row.duplicate_of != new_duplicate_of {
            conn.execute(
                "UPDATE audio_assets SET duplicate_of = ?2, updated_at = ?3 WHERE id = ?1",
                rusqlite::params![row.id, new_duplicate_of, store::now_ms()],
            )?;
        }
        if row.source_preferred != new_preferred {
            conn.execute(
                "UPDATE audio_assets SET source_preferred = ?2, updated_at = ?3 WHERE id = ?1",
                rusqlite::params![row.id, new_preferred, store::now_ms()],
            )?;
        }
        if new_preferred != 0 {
            preferred_updated += 1;
        }
    }

    let message = format!(
        "音频校验：曲目 {}，歌曲组 {}，补哈希 {}，精确重复组 {}，隐藏 {}，默认源 {}，待远端哈希验证 {}",
        rows.len(),
        groups.len(),
        content_hashes_filled,
        duplicate_groups,
        hidden_duplicates,
        preferred_updated,
        needs_remote_hash
    );
    Ok(AudioValidationReport {
        processed: rows.len(),
        song_groups: groups.len(),
        content_hashes_filled,
        duplicate_groups,
        hidden_duplicates,
        preferred_updated,
        needs_remote_hash,
        remote_hash_candidates,
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;
    use tempfile::tempdir;

    fn open() -> (tempfile::TempDir, Connection) {
        let dir = tempdir().expect("tempdir");
        let conn = store::open_db(&dir.path().join("wenman.db")).expect("open");
        (dir, conn)
    }

    fn add_asset(
        conn: &Connection,
        title: &str,
        artist: &str,
        file_name: &str,
        file_size: i64,
        content_hash: Option<&str>,
        remote_message_id: Option<i64>,
    ) -> i64 {
        let (work_id, _) = store::get_or_create_audio_work(
            conn,
            store::AUDIO_KIND_MUSIC,
            "测试专辑",
            Some(artist),
        )
        .expect("work");
        let id = store::upsert_audio_asset(
            conn,
            work_id,
            store::AUDIO_UNIT_TRACK,
            file_name,
            "",
            file_size,
            content_hash,
            None,
            None,
            None,
            None,
            None,
            Some(artist),
            Some(title),
            None,
            None,
        )
        .expect("asset");
        if let Some(message_id) = remote_message_id {
            store::set_audio_asset_remote(conn, id, -100, message_id).expect("remote");
        }
        id
    }

    #[test]
    fn song_key_normalizes_title_and_artist() {
        assert_eq!(
            song_key(Some(" 句号 "), Some("G.E.M.邓紫棋"), "x.flac"),
            song_key(Some("句号"), Some("g.e.m. 邓紫棋"), "y.mp3")
        );
        assert_eq!(song_key(Some("A Song"), Some("Artist"), "x.flac"), "a song|artist");
        assert_eq!(song_key(None, None, "foo - bar.flac"), "foo bar|");
    }

    #[test]
    fn exact_duplicate_keeps_latest_remote_and_marks_older_hidden() {
        let (_dir, conn) = open();
        let older = add_asset(&conn, "句号", "G.E.M.邓紫棋", "句号.flac", 100, Some("hash-a"), Some(10));
        let newer = add_asset(&conn, "句号", "G.E.M.邓紫棋", "句号 - copy.flac", 100, Some("hash-a"), Some(20));
        let report = validate_audio_library(&conn).expect("validate");
        assert_eq!(report.duplicate_groups, 1);
        assert_eq!(report.hidden_duplicates, 1);
        let older_dup: Option<i64> = conn
            .query_row("SELECT duplicate_of FROM audio_assets WHERE id = ?1", [older], |row| row.get(0))
            .unwrap();
        let newer_dup: Option<i64> = conn
            .query_row("SELECT duplicate_of FROM audio_assets WHERE id = ?1", [newer], |row| row.get(0))
            .unwrap();
        assert_eq!(older_dup, Some(newer));
        assert_eq!(newer_dup, None);
    }

    #[test]
    fn different_versions_are_kept_and_flac_is_preferred() {
        let (_dir, conn) = open();
        let flac = add_asset(&conn, "句号", "G.E.M.邓紫棋", "句号.flac", 200, Some("hash-flac"), Some(10));
        let mp3 = add_asset(&conn, "句号", "G.E.M.邓紫棋", "句号.mp3", 50, Some("hash-mp3"), Some(11));
        let report = validate_audio_library(&conn).expect("validate");
        assert_eq!(report.hidden_duplicates, 0);
        let flac_pref: i64 = conn
            .query_row("SELECT source_preferred FROM audio_assets WHERE id = ?1", [flac], |row| row.get(0))
            .unwrap();
        let mp3_pref: i64 = conn
            .query_row("SELECT source_preferred FROM audio_assets WHERE id = ?1", [mp3], |row| row.get(0))
            .unwrap();
        assert_eq!(flac_pref, 1);
        assert_eq!(mp3_pref, 0);
        assert_eq!(
            conn.query_row::<String, _, _>("SELECT song_key FROM audio_assets WHERE id = ?1", [flac], |row| row.get(0)).unwrap(),
            conn.query_row::<String, _, _>("SELECT song_key FROM audio_assets WHERE id = ?1", [mp3], |row| row.get(0)).unwrap(),
        );
    }

    #[test]
    fn dirty_flag_round_trips() {
        let (_dir, conn) = open();
        assert!(is_audio_validation_dirty(&conn).expect("dirty"));
        clear_audio_validation_dirty(&conn).expect("clear");
        assert!(!is_audio_validation_dirty(&conn).expect("dirty"));
        mark_audio_validation_dirty(&conn).expect("mark");
        assert!(is_audio_validation_dirty(&conn).expect("dirty"));
    }

    #[test]
    fn remote_candidates_are_listed_and_hash_writeback_hides_duplicate() {
        let (_dir, conn) = open();
        let local = add_asset(&conn, "句号", "G.E.M.邓紫棋", "句号.flac", 100, Some("hash-x"), Some(10));
        let remote = add_asset(&conn, "句号", "G.E.M.邓紫棋", "句号-远端.flac", 100, None, Some(20));
        let report = validate_audio_library(&conn).expect("validate");
        assert_eq!(report.needs_remote_hash, 1);
        assert_eq!(report.remote_hash_candidates, vec![remote]);
        set_audio_asset_remote_fingerprint(&conn, remote, "hash-x", 100).expect("hash");
        let report = validate_audio_library(&conn).expect("validate again");
        assert_eq!(report.needs_remote_hash, 0);
        assert_eq!(report.remote_hash_candidates, Vec::<i64>::new());
        assert_eq!(report.hidden_duplicates, 1);
        let local_dup: Option<i64> = conn
            .query_row("SELECT duplicate_of FROM audio_assets WHERE id = ?1", [local], |row| row.get(0))
            .unwrap();
        assert_eq!(local_dup, Some(remote));
    }
}
