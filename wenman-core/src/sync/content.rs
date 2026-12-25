//! 阶段 14D：视频域收口的核心规则（内容寻址 / alias / undel 7 天 / 清理选择）。
//!
//! ## 内容寻址
//!
//! 同一份文件在两台设备上传会得到两个 Telegram document id（13B 实测），
//! 键自然不同。这里用**文件 sha256**把它们收敛成一条：
//!
//! ```text
//! 同 sha 的 live key 里，doc_id 最小的是 master；其余写 alias_of -> master
//! ```
//!
//! 选 `doc_id` 而不是“先到先得”，是因为两台设备看到的顺序可能不同，而
//! `doc_id` 是全局数字，所有设备都会算出同一个 master，合并结果收敛。
//!
//! - 数据不删：alias 的 `sync_video` / `sync_video_part` 行原样保留，只是读路径
//!   用 `alias_of IS NULL` 过滤；
//! - `add`/`part` 打到 alias 上时直接忽略（master 已有同字节数据）；`del`/`undel`
//!   先解析到 master；
//! - 删除 master 时，alias 的 v3 行一起删；undel 时只恢复 master 的读锚点。
//!
//! ## undel 7 天
//!
//! `del` 写 `deleted_at`；`undel` 只允许在 `UNDEL_WINDOW_MS` 内、且分片未被物理
//! 清理。超过窗口的 undel 在投影层被忽略（不报错、不阻断整段），清理后
//! `parts_purged=1` 的 key 也拒绝撤销。
//!
//! ## 清理选择
//!
//! 只清“删除已过保留期”的 key；频道消息只删**本机上传**（`sync_video_part.dev`
//! = 本机）且没有被其它 key 共用的消息。归属不明的分片/私钥一律保留并写进报告。

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::Read;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};

use crate::store;

/// undel 窗口：删除后 7 天内可以撤销。
pub const UNDEL_WINDOW_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// 删除后的默认保留天数（parts / 频道视频消息清理）。
pub const VIDEO_RETENTION_DAYS_DEFAULT: i64 = 7;
/// 一轮清理最多删多少条消息（与 GC 对齐）。
pub const CLEANUP_BATCH_MAX: usize = 20;

/// 内容 sha 形状（新数据是 64 位 hex；兼容 8~64 位的历史/实现）。
pub fn valid_content_sha(sha: &str) -> bool {
    let sha = sha.trim();
    (8..=64).contains(&sha.len()) && sha.chars().all(|ch| ch.is_ascii_hexdigit())
}

/// 本机（或任意设备）当前协议版本是否允许写 v4（内容层只做数据形状判断）。
pub fn is_master_key(conn: &Connection, key: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT alias_of IS NULL FROM sync_video WHERE key = ?1",
        [key],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .map_err(|error| format!("读 alias 状态失败：{error}"))
    .map(|value| value.unwrap_or(0) != 0)
}

/// 解析 alias（最多 4 跳；环/坏数据直接停在当前 key）。
pub fn resolve_key(conn: &Connection, key: &str) -> Result<String, String> {
    let mut current = key.trim().to_string();
    for _ in 0..4 {
        let next: Option<String> = conn
            .query_row(
                "SELECT NULLIF(alias_of, '') FROM sync_video WHERE key = ?1",
                [&current],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(|error| format!("读 alias 链失败：{error}"))?
            .flatten();
        match next {
            Some(next) if !next.trim().is_empty() && next != current => current = next,
            _ => break,
        }
    }
    Ok(current)
}

fn has_parts(conn: &Connection, key: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sync_video_part WHERE key = ?1)",
        [key],
        |row| row.get::<_, i64>(0),
    )
    .map(|value| value != 0)
    .map_err(|error| format!("查分片失败：{error}"))
}

/// 同 sha、未删除、未 alias 的 key（附带 doc_id）。
fn live_same_sha(
    conn: &Connection,
    sha: &str,
    exclude: &str,
) -> Result<Vec<(String, i64)>, String> {
    let mut statement = conn
        .prepare(
            "SELECT key, doc_id FROM sync_video
              WHERE sha = ?1 AND key != ?2 AND alias_of IS NULL AND deleted = 0
                AND doc_id IS NOT NULL AND doc_id > 0
              ORDER BY doc_id, key",
        )
        .map_err(|error| format!("查同内容视频失败：{error}"))?;
    let rows = statement
        .query_map(params![sha, exclude], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(|error| format!("查同内容视频失败：{error}"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|error| format!("查同内容视频失败：{error}"))?);
    }
    Ok(out)
}

/// 写 alias 关系（幂等）。返回是否新建立。
fn register_alias(
    conn: &Connection,
    alias: &str,
    master: &str,
    sha: Option<&str>,
    now_ms: i64,
) -> Result<bool, String> {
    if alias == master {
        return Ok(false);
    }
    // 防止把 master 反向 alias 到自己的 alias 上（环）
    let existing: Option<Option<String>> = conn
        .query_row(
            "SELECT alias_of FROM sync_video WHERE key = ?1",
            [alias],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|error| format!("读 alias 失败：{error}"))?;
    if let Some(Some(current)) = existing {
        if current == master {
            return Ok(false);
        }
        if !current.trim().is_empty() {
            return Ok(false);
        }
    }
    conn.execute(
        "INSERT INTO sync_video_alias (alias_key, master_key, sha, created_at, reason)
         VALUES (?1, ?2, ?3, ?4, 'same-content')
         ON CONFLICT(alias_key) DO UPDATE SET
             master_key = excluded.master_key,
             sha = COALESCE(excluded.sha, sync_video_alias.sha)",
        params![alias, master, sha, now_ms],
    )
    .map_err(|error| format!("写 alias 账本失败：{error}"))?;
    conn.execute(
        "UPDATE sync_video SET alias_of = ?1 WHERE key = ?2",
        params![master, alias],
    )
    .map_err(|error| format!("写 alias 失败：{error}"))?;
    Ok(true)
}

/// 一次合并尝试的结果。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MergeOutcome {
    pub key: String,
    pub sha: String,
    /// 这条 key 自己变成了 alias（调用方应跳过 add/part 的落库）。
    pub incoming_is_alias: bool,
    pub master_key: String,
    pub aliased: Vec<String>,
}

/// `add` 到达且带 sha 时尝试合并。
///
/// `incoming_has_parts` = 这条 add 本身带 `pt`，或该 key 已经有分片。没有分片的
/// 两条 key 先不合并（它们在书架上本来也不可见）；等第一条 `part` 到达时
/// [`merge_on_part`] 再收敛。
pub fn merge_on_add(
    conn: &Connection,
    key: &str,
    sha: &str,
    incoming_has_parts: bool,
    now_ms: i64,
) -> Result<Option<MergeOutcome>, String> {
    if !valid_content_sha(sha) {
        return Ok(None);
    }
    let sha = sha.trim().to_ascii_lowercase();
    let Some((incoming_doc, incoming_alias)) = conn
        .query_row(
            "SELECT doc_id, alias_of FROM sync_video WHERE key = ?1",
            [key],
            |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()
        .map_err(|error| format!("读视频行失败：{error}"))?
    else {
        return Ok(None);
    };
    if incoming_alias.is_some() {
        return Ok(None);
    }
    let Some(incoming_doc) = incoming_doc.filter(|doc| *doc > 0) else {
        return Ok(None);
    };
    if !incoming_has_parts && !has_parts(conn, key)? {
        return Ok(None);
    }
    let mut candidates = Vec::new();
    for (candidate, doc) in live_same_sha(conn, &sha, key)? {
        if has_parts(conn, &candidate)? {
            candidates.push((candidate, doc));
        }
    }
    if candidates.is_empty() {
        return Ok(None);
    }
    let master_is_incoming =
        !candidates.iter().any(|(_, doc)| *doc < incoming_doc);
    let master_key = if master_is_incoming {
        key.to_string()
    } else {
        candidates
            .iter()
            .min_by_key(|(_, doc)| *doc)
            .map(|(candidate, _)| candidate.clone())
            .expect("非空")
    };
    let mut aliased = Vec::new();
    if master_is_incoming {
        for (candidate, _) in &candidates {
            if register_alias(conn, candidate, &master_key, Some(&sha), now_ms)? {
                aliased.push(candidate.clone());
            }
        }
    } else if register_alias(conn, key, &master_key, Some(&sha), now_ms)? {
        aliased.push(key.to_string());
    }
    Ok(Some(MergeOutcome {
        key: key.to_string(),
        sha,
        incoming_is_alias: !master_is_incoming,
        master_key,
        aliased,
    }))
}

/// 第一条 `part` 到达后收敛（add 时还没有分片的场景）。
pub fn merge_on_part(
    conn: &Connection,
    key: &str,
    now_ms: i64,
) -> Result<Option<MergeOutcome>, String> {
    let (sha, alias) = conn
        .query_row(
            "SELECT sha, alias_of FROM sync_video WHERE key = ?1",
            [key],
            |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()
        .map_err(|error| format!("读视频行失败：{error}"))?
        .unwrap_or((None, None));
    if alias.is_some() {
        return Ok(None);
    }
    let Some(sha) = sha.filter(|value| valid_content_sha(value)) else {
        return Ok(None);
    };
    merge_on_add(conn, key, &sha, true, now_ms)
}

/// master 名下所有 alias key（含 master 自己）。
pub fn family_keys(conn: &Connection, master: &str) -> Result<Vec<String>, String> {
    let mut statement = conn
        .prepare(
            "SELECT key FROM sync_video
              WHERE key = ?1 OR alias_of = ?1 ORDER BY key",
        )
        .map_err(|error| format!("读 alias 家族失败：{error}"))?;
    let rows = statement
        .query_map([master], |row| row.get::<_, String>(0))
        .map_err(|error| format!("读 alias 家族失败：{error}"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|error| format!("读 alias 家族失败：{error}"))?);
    }
    Ok(out)
}

/// master 名下的 doc_id 集合（master + alias），用于删 v3 行。
pub fn family_doc_ids(conn: &Connection, master: &str) -> Result<Vec<i64>, String> {
    let mut statement = conn
        .prepare(
            "SELECT DISTINCT doc_id FROM sync_video
              WHERE (key = ?1 OR alias_of = ?1) AND doc_id IS NOT NULL AND doc_id > 0
              ORDER BY doc_id",
        )
        .map_err(|error| format!("读 alias doc 失败：{error}"))?;
    let rows = statement
        .query_map([master], |row| row.get::<_, i64>(0))
        .map_err(|error| format!("读 alias doc 失败：{error}"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|error| format!("读 alias doc 失败：{error}"))?);
    }
    Ok(out)
}

/// 删除时同步 alias 行（隐藏 + 同一个删除顺序）。
pub fn mark_aliases_deleted(
    conn: &Connection,
    master: &str,
    order: i64,
    now_ms: i64,
) -> Result<(), String> {
    conn.execute(
        "UPDATE sync_video
            SET deleted = 1, deleted_order = ?2, deleted_at = ?3, updated_at = ?3
          WHERE alias_of = ?1 AND (deleted = 0 OR deleted_order < ?2)",
        params![master, order, now_ms],
    )
    .map_err(|error| format!("写 alias 墓碑失败：{error}"))?;
    Ok(())
}

/// undel 时同步 alias 行。
pub fn mark_aliases_undeleted(
    conn: &Connection,
    master: &str,
    order: i64,
    now_ms: i64,
) -> Result<(), String> {
    conn.execute(
        "UPDATE sync_video
            SET deleted = 0, deleted_order = ?2, deleted_at = 0, updated_at = ?3
          WHERE alias_of = ?1 AND deleted_order < ?2",
        params![master, order, now_ms],
    )
    .map_err(|error| format!("撤销 alias 墓碑失败：{error}"))?;
    Ok(())
}

/// undel 的硬条件（UI 命令层和投影层共用）。
pub fn ensure_undel_allowed(conn: &Connection, key: &str, now_ms: i64) -> Result<(), String> {
    let master = resolve_key(conn, key)?;
    let row: Option<(i64, i64, i64)> = conn
        .query_row(
            "SELECT deleted, deleted_at, parts_purged FROM sync_video WHERE key = ?1",
            [&master],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|error| format!("读删除状态失败：{error}"))?;
    let Some((deleted, deleted_at, parts_purged)) = row else {
        return Err(format!("{master} 没有 v4 行，无法撤销删除"));
    };
    if deleted == 0 {
        return Ok(());
    }
    if parts_purged != 0 {
        return Err("这个视频的频道数据已经清理（超过保留期），不能再撤销删除".to_string());
    }
    if deleted_at > 0 && now_ms.saturating_sub(deleted_at) > UNDEL_WINDOW_MS {
        return Err(format!(
            "删除已超过 {} 天（deleted_at={deleted_at}），不能再撤销",
            UNDEL_WINDOW_MS / 86_400_000
        ));
    }
    Ok(())
}

/// 「最近删除」的一条。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DeletedVideo {
    pub key: String,
    pub doc_id: Option<i64>,
    pub video_id: Option<i64>,
    pub title: String,
    pub cover_path: Option<String>,
    pub deleted_at: i64,
    pub remaining_ms: i64,
    pub parts_purged: bool,
}

/// 删除后 `within_ms` 内的视频（UI 的「撤销删除」列表）。
pub fn deleted_recent(
    conn: &Connection,
    now_ms: i64,
    within_ms: i64,
) -> Result<Vec<DeletedVideo>, String> {
    let mut statement = conn
        .prepare(
            "SELECT s.key, s.doc_id, s.deleted_at, s.updated_at, s.parts_purged,
                    l.id, COALESCE(NULLIF(s.title, ''), l.title), l.cover_path
               FROM sync_video s
               LEFT JOIN sync_video_local l ON l.key = s.key
              WHERE s.deleted = 1 AND s.alias_of IS NULL
              ORDER BY COALESCE(NULLIF(s.deleted_at, 0), s.updated_at) DESC",
        )
        .map_err(|error| format!("读最近删除失败：{error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
            ))
        })
        .map_err(|error| format!("读最近删除失败：{error}"))?;
    let mut out = Vec::new();
    for row in rows {
        let (key, doc_id, deleted_at, updated_at, purged, video_id, title, cover_path) =
            row.map_err(|error| format!("读最近删除失败：{error}"))?;
        let deleted_at = if deleted_at > 0 { deleted_at } else { updated_at };
        let age = now_ms.saturating_sub(deleted_at);
        if within_ms > 0 && age > within_ms {
            continue;
        }
        out.push(DeletedVideo {
            key,
            doc_id,
            video_id,
            title: title.unwrap_or_default(),
            cover_path,
            deleted_at,
            remaining_ms: (within_ms - age).max(0),
            parts_purged: purged != 0,
        });
    }
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────
// 清理（janitor）
// ─────────────────────────────────────────────────────────────────────────

/// 清理计划里的一条分片/消息。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CleanupPart {
    /// 这条分片属于 master 还是 alias。
    pub key: String,
    pub part_no: i64,
    /// 0 = 主分片；>0 = 备份副本（`sync_video_part_backup` / bpart）。
    pub copy_no: i64,
    pub channel_id: i64,
    pub message_id: i64,
    /// 上传这条分片的设备（老数据可能没有）。
    pub dev: Option<String>,
    pub deletable: bool,
    pub why: String,
}

/// 清理计划里的一个视频。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CleanupItem {
    pub key: String,
    pub doc_id: Option<i64>,
    pub title: String,
    pub deleted_at: i64,
    pub age_ms: i64,
    pub aliases: Vec<String>,
    pub v3_video_ids: Vec<i64>,
    pub parts: Vec<CleanupPart>,
    /// 「文漫·视频信息」里的封面消息（只在本机上传时才会删）。
    pub cover_msg: Option<i64>,
    pub cover_dev: Option<String>,
    pub cover_path: Option<String>,
    pub deletable_messages: usize,
}

/// 清理计划（dry-run 只算，不动库/不发删除）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CleanupPlan {
    pub keep_days: i64,
    pub now_ms: i64,
    pub items: Vec<CleanupItem>,
    pub total_keys: usize,
    pub total_parts: usize,
    pub deletable_messages: usize,
    pub deletable_covers: usize,
    pub skipped_other_dev: usize,
    pub skipped_unknown_dev: usize,
    pub notes: Vec<String>,
}

fn message_shared_outside_family(
    conn: &Connection,
    master: &str,
    channel_id: i64,
    message_id: i64,
) -> Result<bool, String> {
    let mut shared: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sync_video_part
              WHERE channel_id = ?1 AND message_id = ?2
                AND key != ?3 AND key NOT IN (SELECT alias_key FROM sync_video_alias WHERE master_key = ?3)",
            params![channel_id, message_id, master],
            |row| row.get(0),
        )
        .map_err(|error| format!("查重复消息失败：{error}"))?;
    if shared == 0 {
        shared = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_part_backup
                  WHERE channel_id = ?1 AND message_id = ?2
                    AND key != ?3 AND key NOT IN (SELECT alias_key FROM sync_video_alias WHERE master_key = ?3)",
                params![channel_id, message_id, master],
                |row| row.get(0),
            )
            .map_err(|error| format!("查重复备份消息失败：{error}"))?;
    }
    Ok(shared > 0)
}

/// bpart op 里带的 (part_no, message_id) → 上传设备。
///
/// 备份表本身没有 dev 列；本机发起的 bpart 会在 `sync_op` 留下 dev。远端同步来的
/// 备份在本机没有对应 bpart op，归属不明 → 按保守策略保留（不删）。
/// P01 / VSYNC-17：接收端 LWW 可能把备份重排到别的 `copy_no`，所以归属只按
/// **消息身份**（`part_no + message_id`）匹配，不能拿 payload 里的 `copy_no` 当键，
/// 否则重排后的本机备份会被误判成"归属不明"而永远不清理。
fn backup_op_devs(
    conn: &Connection,
    master: &str,
) -> Result<BTreeMap<(i64, i64), String>, String> {
    let mut out = BTreeMap::new();
    let mut statement = conn
        .prepare(
            "SELECT dev, value FROM sync_op
              WHERE op = 'bpart' AND key = ?1
              ORDER BY created_at DESC, seq DESC",
        )
        .map_err(|error| format!("读 bpart op 失败：{error}"))?;
    let rows = statement
        .query_map([master], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|error| format!("读 bpart op 失败：{error}"))?;
    for row in rows {
        let (dev, value) = row.map_err(|error| format!("读 bpart op 失败：{error}"))?;
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&value) else {
            continue;
        };
        let part_no = parsed.get("i").and_then(|v| v.as_i64()).unwrap_or(-1);
        let message_id = parsed.get("m").and_then(|v| v.as_i64()).unwrap_or(-1);
        if part_no >= 0 && message_id > 0 {
            out.entry((part_no, message_id)).or_insert(dev);
        }
    }
    Ok(out)
}

/// 选出“删除已过保留期、可以清理”的视频。
///
/// 只把 `sync_video_part.dev == self_dev` 且没有被其它 key 共用的消息标成
/// `deletable`；其它（对端上传/老数据没有 dev）保留并写清原因。
pub fn plan_cleanup(
    conn: &Connection,
    self_dev: &str,
    keep_days: i64,
    now_ms: i64,
) -> Result<CleanupPlan, String> {
    let keep_days = keep_days.max(0);
    let cutoff = now_ms.saturating_sub(keep_days.saturating_mul(86_400_000));
    let mut statement = conn
        .prepare(
            "SELECT key, doc_id, COALESCE(NULLIF(title, ''), key),
                    COALESCE(NULLIF(deleted_at, 0), updated_at), cover_msg, cover_dev
               FROM sync_video
              WHERE deleted = 1 AND alias_of IS NULL AND parts_purged = 0
                AND COALESCE(NULLIF(deleted_at, 0), updated_at) <= ?1
              ORDER BY COALESCE(NULLIF(deleted_at, 0), updated_at) ASC, key",
        )
        .map_err(|error| format!("读待清理视频失败：{error}"))?;
    let rows = statement
        .query_map([cutoff], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })
        .map_err(|error| format!("读待清理视频失败：{error}"))?;
    let mut candidates = Vec::new();
    for row in rows {
        candidates.push(row.map_err(|error| format!("读待清理视频失败：{error}"))?);
    }

    let mut plan = CleanupPlan {
        keep_days,
        now_ms,
        items: Vec::new(),
        total_keys: 0,
        total_parts: 0,
        deletable_messages: 0,
        deletable_covers: 0,
        skipped_other_dev: 0,
        skipped_unknown_dev: 0,
        notes: Vec::new(),
    };
    for (key, doc_id, title, deleted_at, cover_msg, cover_dev) in candidates {
        let aliases: Vec<String> = family_keys(conn, &key)?
            .into_iter()
            .filter(|candidate| candidate != &key)
            .collect();
        let mut family = aliases.clone();
        family.push(key.clone());
        let mut parts = Vec::new();
        let bpart_devs = backup_op_devs(conn, &key)?;
        // master + alias 的分片都要进计划：删除主 key 时 alias 的频道消息也要
        // 按“本机上传”归属清理（对端上传的仍然保留）。
        for family_key in &family {
            let mut statement = conn
                .prepare(
                    "SELECT part_no, COALESCE(channel_id, 0), message_id, dev
                       FROM sync_video_part WHERE key = ?1 ORDER BY part_no",
                )
                .map_err(|error| format!("读待清理分片失败：{error}"))?;
            let rows = statement
                .query_map([family_key], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })
                .map_err(|error| format!("读待清理分片失败：{error}"))?;
            for row in rows {
                let (part_no, channel_id, message_id, dev) =
                    row.map_err(|error| format!("读待清理分片失败：{error}"))?;
                let (deletable, why) = match dev.as_deref() {
                    Some(owner) if owner == self_dev => {
                        if message_shared_outside_family(conn, &key, channel_id, message_id)? {
                            (false, "消息被其它视频共用（不删）".to_string())
                        } else {
                            (true, "本机上传且未被共用".to_string())
                        }
                    }
                    Some(owner) => {
                        plan.skipped_other_dev += 1;
                        (false, format!("由设备 {owner} 上传（本机不删）"))
                    }
                    None => {
                        plan.skipped_unknown_dev += 1;
                        (false, "老数据没有上传者（无法证明归属，保留）".to_string())
                    }
                };
                parts.push(CleanupPart {
                    key: family_key.clone(),
                    part_no,
                    copy_no: 0,
                    channel_id,
                    message_id,
                    dev,
                    deletable,
                    why,
                });
            }
            // P02 / VING-14：备份副本（copy_no > 0，含手动备份的 bak# 消息）同样进清理计划。
            // 归属按 bpart op 的 dev 判定；没有 op（远端同步来的/老数据）无法证明归属 → 保留。
            let mut backup_statement = conn
                .prepare(
                    "SELECT part_no, copy_no, COALESCE(channel_id, 0), message_id
                       FROM sync_video_part_backup WHERE key = ?1
                      ORDER BY copy_no, part_no",
                )
                .map_err(|error| format!("读待清理备份失败：{error}"))?;
            let backup_rows = backup_statement
                .query_map([family_key], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                })
                .map_err(|error| format!("读待清理备份失败：{error}"))?;
            for row in backup_rows {
                let (part_no, copy_no, channel_id, message_id) =
                    row.map_err(|error| format!("读待清理备份失败：{error}"))?;
                let dev = bpart_devs
                    .get(&(part_no, message_id))
                    .cloned();
                let (deletable, why) = match dev.as_deref() {
                    Some(owner) if owner == self_dev => {
                        if message_shared_outside_family(conn, &key, channel_id, message_id)? {
                            (false, "备份消息被其它视频共用（不删）".to_string())
                        } else {
                            (true, "本机上传的备份副本且未被共用".to_string())
                        }
                    }
                    Some(owner) => {
                        plan.skipped_other_dev += 1;
                        (false, format!("备份副本由设备 {owner} 上传（本机不删）"))
                    }
                    None => {
                        plan.skipped_unknown_dev += 1;
                        (
                            false,
                            "备份副本没有本机 bpart 记录（无法证明归属，保留）".to_string(),
                        )
                    }
                };
                parts.push(CleanupPart {
                    key: family_key.clone(),
                    part_no,
                    copy_no,
                    channel_id,
                    message_id,
                    dev,
                    deletable,
                    why,
                });
            }
        }
        // 兼容字段：本机行 id（v3 行已经退役，名字保留给清理报告）。
        let v3_video_ids = {
            let mut ids = Vec::new();
            for doc in family_doc_ids(conn, &key)? {
                if let Some(id) = crate::video_local::id_of_key(conn, &format!("doc#{doc}"))
                    .map_err(|error| format!("读本机行失败：{error}"))?
                {
                    ids.push(id);
                }
            }
            ids
        };
        let cover_path = conn
            .query_row(
                "SELECT cover_path FROM sync_video_local WHERE key = ?1",
                [key.clone()],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(|error| format!("读封面路径失败：{error}"))?
            .flatten();
        let deletable_messages = parts.iter().filter(|part| part.deletable).count();
        let cover_deletable = cover_msg.is_some()
            && cover_dev.as_deref() == Some(self_dev)
            && cover_msg.unwrap_or(0) > 0;
        if cover_msg.is_some() && !cover_deletable {
            plan.notes.push(format!(
                "{key} 的封面消息 {} 不是本机上传（cover_dev={:?}），保留",
                cover_msg.unwrap_or(0),
                cover_dev
            ));
        }
        plan.total_keys += 1;
        plan.total_parts += parts.len();
        plan.deletable_messages += deletable_messages;
        plan.deletable_covers += usize::from(cover_deletable);
        plan.items.push(CleanupItem {
            key,
            doc_id,
            title,
            deleted_at,
            age_ms: now_ms.saturating_sub(deleted_at),
            aliases,
            v3_video_ids,
            parts,
            cover_msg: cover_deletable.then_some(cover_msg.unwrap_or(0)),
            cover_dev,
            cover_path,
            deletable_messages,
        });
    }
    if plan.deletable_messages > CLEANUP_BATCH_MAX {
        plan.notes.push(format!(
            "本轮计划删除 {} 条消息，超过每批上限 {}；调用方应按批执行",
            plan.deletable_messages, CLEANUP_BATCH_MAX
        ));
    }
    Ok(plan)
}

/// 一条清理落地后的本地结果（频道消息由调用方先删）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CleanupApplied {
    pub key: String,
    pub v3_rows_deleted: usize,
    pub part_rows_deleted: usize,
    pub alias_rows: usize,
    pub cover_path: Option<String>,
}

/// 频道消息删除成功之后，清本地行：
/// - 硬删 v3 行（删除窗口已过，用户不会再撤销）；
/// - 删 `sync_video_part` / alias 账本；
/// - master 留墓碑 `parts_purged=1`，undel 命令会拒绝。
///
/// **不删 `sync_video` 行**：墓碑是“这个 key 已删且已清理”的证据，也是
/// 旧 op 回放时 remove-wins 的依据。`delete_video_rows` 只动 v3。
pub fn apply_cleanup_local(
    conn: &Connection,
    master: &str,
    now_ms: i64,
) -> Result<CleanupApplied, String> {
    let master = resolve_key(conn, master)?;
    let family = family_keys(conn, &master)?;
    let family_docs = family_doc_ids(conn, &master)?;
    let cover_path = conn
        .query_row(
            "SELECT l.cover_path FROM sync_video_local l
               JOIN sync_video s ON s.key = l.key
              WHERE s.key = ?1",
            [master.clone()],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|error| format!("读封面路径失败：{error}"))?
        .flatten();
    let mut part_rows = 0usize;
    for key in &family {
        part_rows += conn
            .execute("DELETE FROM sync_video_part WHERE key = ?1", [key])
            .map_err(|error| format!("删 v4 分片失败：{error}"))?;
        part_rows += conn
            .execute("DELETE FROM sync_video_part_backup WHERE key = ?1", [key])
            .map_err(|error| format!("删 v4 备份分片失败：{error}"))?;
        let _ = conn.execute("DELETE FROM sync_video_local_state WHERE key = ?1", [key]);
        let _ = conn.execute("DELETE FROM sync_video_play WHERE key = ?1", [key]);
        let _ = conn.execute("DELETE FROM sync_video_views WHERE key = ?1", [key]);
    }
    let mut v3_rows = 0usize;
    for doc in &family_docs {
        let key = format!("doc#{doc}");
        let id = crate::video_local::id_of_key(conn, &key)
            .map_err(|error| format!("读本机行失败：{error}"))?;
        if let Some(id) = id {
            store::delete_video_rows(conn, id)
                .map_err(|error| format!("删本机行失败：{error}"))?;
            v3_rows += 1;
        }
    }
    let alias_rows = conn
        .execute(
            "DELETE FROM sync_video_alias WHERE master_key = ?1 OR alias_key = ?1",
            [&master],
        )
        .map_err(|error| format!("删 alias 账本失败：{error}"))?;
    for key in &family {
        conn.execute(
            "UPDATE sync_video
                SET parts_purged = 1, alias_of = NULL, updated_at = ?2
              WHERE key = ?1 AND parts_purged = 0",
            params![key, now_ms],
        )
        .map_err(|error| format!("标记已清理失败：{error}"))?;
    }
    Ok(CleanupApplied {
        key: master,
        v3_rows_deleted: v3_rows,
        part_rows_deleted: part_rows,
        alias_rows,
        cover_path,
    })
}

// ─────────────────────────────────────────────────────────────────────────
// 迁移报告
// ─────────────────────────────────────────────────────────────────────────

/// 一个同 sha 组。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ContentGroup {
    pub sha: String,
    pub keys: Vec<String>,
    pub master: String,
    pub aliased: Vec<String>,
}

/// 无法证明重复、保留两份的候选。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UnprovenDuplicate {
    pub reason: String,
    pub keys: Vec<String>,
    pub title: String,
    pub size_bytes: i64,
}

/// 内容寻址迁移报告。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ContentMigrationReport {
    pub apply: bool,
    pub sha_groups: Vec<ContentGroup>,
    pub merged_groups: usize,
    pub aliases_created: usize,
    pub total_aliases: i64,
    pub keys_without_sha: i64,
    pub backfilled_keys: usize,
    pub unproven_duplicates: Vec<UnprovenDuplicate>,
    pub notes: Vec<String>,
    /// 阶段 14E：本次迁移顺带做的本地文件 sha 回填（没有跑就是 None）。
    pub local_sha: Option<LocalShaBackfill>,
}

/// 把 v4 行缺失的 sha 从本地 v3 anchor 回填（只回填 `sha IS NULL` 的行）。
fn backfill_sha_from_anchor(_conn: &Connection) -> Result<usize, String> {
    // 17A：v3 anchor 已退役，迁移时已经把 content_sha 并进 sync_video.sha；
    // 这里保留函数签名给老调用方，实际不需要再回填。
    Ok(0)
}

/// 阶段 14E：本地文件 sha 回填的结果（只补 NULL；不下载 Telegram 媒体）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub struct LocalShaBackfill {
    pub keys_scanned: usize,
    pub keys_backfilled: usize,
    pub keys_without_path: usize,
    pub files_hashed: usize,
    pub files_missing: usize,
    pub files_failed: usize,
    pub bytes_hashed: u64,
    /// 本地文件大小与 `video_items.size_bytes` 不一致的条数（仍按实际字节算 sha，
    /// 只是报告出来给人看；不据此删/改用户视频）。
    pub size_mismatches: usize,
    pub errors: Vec<String>,
}

fn stream_file_sha256(path: &Path) -> Result<(String, u64), String> {
    let mut file = std::fs::File::open(path).map_err(|error| format!("打开失败：{error}"))?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("读取失败：{error}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total += read as u64;
    }
    Ok((format!("{:x}", hasher.finalize()), total))
}

/// 阶段 14E Gate 2：把有本地 `source_path` 的旧视频流式算 sha256 回填到
/// `video_items.content_sha` 与 `sync_video.sha`（只补 NULL / 空）。
///
/// `hasher` 由平台层注入：桌面/普通路径用标准库流式读，Android 的
/// `content://` 走 Kotlin `MediaFetch.sha256`（同样流式、不落盘）。
///
/// 纪律：
/// - 只读本地来源；**不下载 Telegram 媒体**；
/// - `Ok(None)` = 来源不存在；`Err` = 打不开/读失败，都计数写进 `errors`，不猜、不删；
/// - 已有合法 sha 的行跳过（幂等）；
/// - 大小与 DB 不一致只记 `size_mismatches`，仍按实际字节算（内容 sha 的真相是字节）。
pub fn backfill_sha_with_hasher<F>(
    conn: &Connection,
    mut hasher: F,
) -> Result<LocalShaBackfill, String>
where
    F: FnMut(&str) -> Result<Option<(String, u64)>, String>,
{
    let mut report = LocalShaBackfill::default();
    let rows: Vec<(String, i64, String, i64, Option<String>)> = {
        let mut statement = conn
            .prepare(
                "SELECT s.key, s.doc_id, COALESCE(l.source_path, ''),
                        COALESCE(l.size_bytes, 0), l.content_sha
                   FROM sync_video s
                   JOIN sync_video_local l ON l.key = s.key
                  WHERE s.deleted = 0 AND s.alias_of IS NULL
                    AND (s.sha IS NULL OR s.sha = '')
                  ORDER BY s.key",
            )
            .map_err(|error| format!("读旧数据候选失败：{error}"))?;
        let mapped = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })
            .map_err(|error| format!("读旧数据候选失败：{error}"))?;
        mapped
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("读旧数据候选失败：{error}"))?
    };

    for (key, doc_id, source_path, size_bytes, existing_sha) in rows {
        report.keys_scanned += 1;
        if let Some(sha) = existing_sha.filter(|value| valid_content_sha(value)) {
            conn.execute(
                "UPDATE sync_video SET sha = ?1
                  WHERE key = ?2 AND (sha IS NULL OR sha = '')",
                params![sha, key],
            )
            .map_err(|error| format!("回填 v4 sha 失败：{error}"))?;
            report.keys_backfilled += 1;
            continue;
        }
        let path = source_path.trim();
        if path.is_empty() {
            report.keys_without_path += 1;
            continue;
        }
        let path = source_path.trim();
        if path.is_empty() {
            report.keys_without_path += 1;
            continue;
        }
        match hasher(path) {
            Ok(Some((sha, hashed_bytes))) => {
                if size_bytes > 0 && hashed_bytes != size_bytes as u64 {
                    report.size_mismatches += 1;
                }
                report.files_hashed += 1;
                report.bytes_hashed += hashed_bytes;
                conn.execute(
                    "UPDATE sync_video_local SET content_sha = ?1
                      WHERE key = ?2 AND (content_sha IS NULL OR content_sha = '')",
                    params![sha, key],
                )
                .map_err(|error| format!("回填本机 content_sha 失败：{error}"))?;
                let updated = conn
                    .execute(
                        "UPDATE sync_video SET sha = ?1
                          WHERE key = ?2 AND (sha IS NULL OR sha = '')",
                        params![sha, key],
                    )
                    .map_err(|error| format!("回填 v4 sha 失败：{error}"))?;
                if updated > 0 {
                    report.keys_backfilled += 1;
                }
            }
            Ok(None) => {
                report.files_missing += 1;
                report
                    .errors
                    .push(format!("{key}: 本地来源不存在（{path}）"));
            }
            Err(error) => {
                report.files_failed += 1;
                report.errors.push(format!("{key}: {error}"));
            }
        }
    }
    Ok(report)
}

/// 桌面/普通路径版本：`source_path` 必须是真实文件（`content://` 会报不存在，
/// Android 端请用 [`backfill_sha_with_hasher`] 注入 `media::source_sha256`）。
pub fn backfill_sha_from_local_files(conn: &Connection) -> Result<LocalShaBackfill, String> {
    backfill_sha_with_hasher(conn, |source| {
        let path = Path::new(source);
        if !path.is_file() {
            return Ok(None);
        }
        stream_file_sha256(path).map(Some)
    })
}

/// 扫描/合并已有的同内容重复 key。
///
/// `apply=false` 只出报告；`apply=true` 会写 alias（幂等，可重复跑）。
pub fn migrate_content(
    conn: &Connection,
    apply: bool,
    now_ms: i64,
) -> Result<ContentMigrationReport, String> {
    let backfilled = backfill_sha_from_anchor(conn)?;
    let mut groups_map: BTreeMap<String, Vec<(String, i64)>> = BTreeMap::new();
    {
        let mut statement = conn
            .prepare(
                "SELECT key, sha, doc_id FROM sync_video
                  WHERE sha IS NOT NULL AND sha != '' AND alias_of IS NULL
                    AND deleted = 0 AND doc_id IS NOT NULL AND doc_id > 0
                  ORDER BY sha, doc_id, key",
            )
            .map_err(|error| format!("读同内容候选失败：{error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)?))
            })
            .map_err(|error| format!("读同内容候选失败：{error}"))?;
        for row in rows {
            let (key, sha, doc) = row.map_err(|error| format!("读同内容候选失败：{error}"))?;
            if !valid_content_sha(&sha) {
                continue;
            }
            groups_map
                .entry(sha.to_ascii_lowercase())
                .or_default()
                .push((key, doc));
        }
    }
    let mut report = ContentMigrationReport {
        apply,
        sha_groups: Vec::new(),
        merged_groups: 0,
        aliases_created: 0,
        total_aliases: 0,
        keys_without_sha: 0,
        backfilled_keys: backfilled,
        unproven_duplicates: Vec::new(),
        notes: Vec::new(),
        local_sha: None,
    };
    for (sha, keys) in groups_map {
        if keys.len() < 2 {
            continue;
        }
        let master = keys.iter().min_by_key(|(_, doc)| *doc).map(|(key, _)| key.clone());
        let Some(master) = master else { continue };
        let mut aliased = Vec::new();
        for (key, _) in &keys {
            if key == &master {
                continue;
            }
            if apply {
                if register_alias(conn, key, &master, Some(&sha), now_ms)? {
                    report.aliases_created += 1;
                }
            }
            aliased.push(key.clone());
        }
        report.merged_groups += 1;
        report.sha_groups.push(ContentGroup {
            sha,
            keys: keys.into_iter().map(|(key, _)| key).collect(),
            master,
            aliased,
        });
    }
    report.keys_without_sha = conn
        .query_row(
            "SELECT COUNT(*) FROM sync_video
              WHERE (sha IS NULL OR sha = '') AND deleted = 0 AND alias_of IS NULL",
            [],
            |row| row.get(0),
        )
        .map_err(|error| format!("统计缺 sha 失败：{error}"))?;
    report.total_aliases = conn
        .query_row("SELECT COUNT(*) FROM sync_video_alias", [], |row| row.get(0))
        .map_err(|error| format!("统计 alias 失败：{error}"))?;

    // 无法证明的重复：同大小 + 同标题但缺 sha 的 live key。只报告，不合并。
    {
        let mut statement = conn
            .prepare(
                "SELECT s.key, COALESCE(NULLIF(s.title, ''), l.title, ''),
                        COALESCE(l.size_bytes, 0)
                   FROM sync_video s
                   LEFT JOIN sync_video_local l ON l.key = s.key
                  WHERE s.deleted = 0 AND s.alias_of IS NULL
                    AND (s.sha IS NULL OR s.sha = '')
                  ORDER BY l.size_bytes DESC, s.key",
            )
            .map_err(|error| format!("读未证明重复失败：{error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(|error| format!("读未证明重复失败：{error}"))?;
        let mut buckets: BTreeMap<(i64, String), Vec<String>> = BTreeMap::new();
        for row in rows {
            let (key, title, size) = row.map_err(|error| format!("读未证明重复失败：{error}"))?;
            if size <= 0 {
                continue;
            }
            buckets
                .entry((size, title.to_lowercase()))
                .or_default()
                .push(key);
        }
        for ((size, _), keys) in buckets {
            if keys.len() < 2 {
                continue;
            }
            let title = conn
                .query_row(
                    "SELECT COALESCE(NULLIF(s.title, ''), l.title, '')
                       FROM sync_video s
                       LEFT JOIN sync_video_local l ON l.key = s.key
                      WHERE s.key = ?1",
                    [&keys[0]],
                    |row| row.get::<_, String>(0),
                )
                .unwrap_or_default();
            report.unproven_duplicates.push(UnprovenDuplicate {
                reason: "缺 sha：同大小同标题不足以证明同内容，保留两份".to_string(),
                keys,
                title,
                size_bytes: size,
            });
        }
    }
    if report.keys_without_sha > 0 {
        report.notes.push(format!(
            "还有 {} 条 live 视频没有内容 sha（旧数据）：不参与自动合并，保留并列出",
            report.keys_without_sha
        ));
    }
    if !report.unproven_duplicates.is_empty() {
        report.notes.push(format!(
            "有 {} 组“同大小同标题但缺 sha”的候选：按任务要求无法证明，未合并",
            report.unproven_duplicates.len()
        ));
    }
    Ok(report)
}

/// 当前所有 live 视频引用的封面 sha（封面缓存清理用）。
pub fn referenced_cover_shas(conn: &Connection) -> Result<HashSet<String>, String> {
    let mut statement = conn
        .prepare(
            "SELECT DISTINCT cover_sha FROM sync_video
              WHERE deleted = 0 AND alias_of IS NULL
                AND cover_sha IS NOT NULL AND cover_sha != ''",
        )
        .map_err(|error| format!("读封面 sha 失败：{error}"))?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| format!("读封面 sha 失败：{error}"))?;
    let mut out = HashSet::new();
    for row in rows {
        out.insert(
            row.map_err(|error| format!("读封面 sha 失败：{error}"))?
                .to_ascii_lowercase(),
        );
    }
    Ok(out)
}

/// UI 删除确认里展示的“还有多久可撤销”。
pub fn undo_remaining_ms(deleted_at: i64, now_ms: i64) -> i64 {
    (UNDEL_WINDOW_MS - now_ms.saturating_sub(deleted_at)).max(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::open_db;
    use tempfile::tempdir;

    fn db() -> (tempfile::TempDir, Connection) {
        let dir = tempdir().expect("临时目录");
        let conn = open_db(&dir.path().join("wenman.db")).expect("开库");
        store::set_setting(&conn, "device.id", "dev-a").expect("设备");
        (dir, conn)
    }

    fn seed_v4(
        conn: &Connection,
        key: &str,
        doc: i64,
        sha: &str,
        title: &str,
        deleted: i64,
        deleted_at: i64,
    ) {
        conn.execute(
            "INSERT INTO sync_video
                (key, doc_id, sha, title, deleted, deleted_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![key, doc, sha, title, deleted, deleted_at, deleted_at],
        )
        .expect("插 v4");
        conn.execute(
            "INSERT INTO sync_video_part
                (key, part_no, channel_id, message_id, byte_start, byte_len, dev)
             VALUES (?1, 0, -1001, ?2, 0, 100, 'dev-a')",
            params![key, doc + 10],
        )
        .expect("插分片");
    }

    #[test]
    fn same_sha_merges_to_the_smallest_doc_id_in_any_order() {
        let (_dir, conn) = db();
        let sha = "a".repeat(64);
        seed_v4(&conn, "doc#200", 200, &sha, "B", 0, 0);
        seed_v4(&conn, "doc#100", 100, &sha, "A", 0, 0);
        let outcome = merge_on_add(&conn, "doc#100", &sha, true, 1)
            .expect("合并")
            .expect("有结果");
        assert!(!outcome.incoming_is_alias);
        assert_eq!(outcome.master_key, "doc#100");
        assert_eq!(outcome.aliased, vec!["doc#200".to_string()]);
        assert_eq!(resolve_key(&conn, "doc#200").expect("解析"), "doc#100");
        assert!(is_master_key(&conn, "doc#100").expect("master"));
        assert!(!is_master_key(&conn, "doc#200").expect("alias"));
        // 幂等：再跑一次不再新增
        assert!(merge_on_add(&conn, "doc#100", &sha, true, 2)
            .expect("再合并")
            .is_none());
    }

    #[test]
    fn incoming_larger_doc_becomes_alias_and_merge_is_a_no_op_without_parts() {
        let (_dir, conn) = db();
        let sha = "b".repeat(64);
        seed_v4(&conn, "doc#100", 100, &sha, "A", 0, 0);
        // 没有分片的新 key：先不合并（书架上本来也不可见）
        conn.execute(
            "INSERT INTO sync_video (key, doc_id, sha, title, deleted, updated_at)
             VALUES ('doc#300', 300, ?1, 'C', 0, 0)",
            params![sha],
        )
        .expect("插");
        assert!(merge_on_add(&conn, "doc#300", &sha, false, 1)
            .expect("尚无分片")
            .is_none());
        // 第一条 part 到达后收敛
        conn.execute(
            "INSERT INTO sync_video_part
                (key, part_no, channel_id, message_id, byte_start, byte_len, dev)
             VALUES ('doc#300', 0, -1001, 999, 0, 100, 'dev-b')",
            [],
        )
        .expect("插分片");
        let outcome = merge_on_part(&conn, "doc#300", 2).expect("合并").expect("有结果");
        assert!(outcome.incoming_is_alias);
        assert_eq!(outcome.master_key, "doc#100");
    }

    #[test]
    fn undel_window_and_purge_flag_are_enforced() {
        let (_dir, conn) = db();
        seed_v4(&conn, "doc#1", 1, &"c".repeat(64), "A", 1, 1_000);
        ensure_undel_allowed(&conn, "doc#1", 1_000 + UNDEL_WINDOW_MS - 1).expect("窗口内");
        let error = ensure_undel_allowed(&conn, "doc#1", 1_000 + UNDEL_WINDOW_MS + 1)
            .expect_err("窗口外");
        assert!(error.contains("超过"), "{error}");
        conn.execute(
            "UPDATE sync_video SET parts_purged = 1 WHERE key = 'doc#1'",
            [],
        )
        .expect("标记清理");
        let error = ensure_undel_allowed(&conn, "doc#1", 1_001).expect_err("已清理");
        assert!(error.contains("清理"), "{error}");
    }

    #[test]
    fn recent_deleted_lists_only_inside_the_window() {
        let (_dir, conn) = db();
        let now = 1_000_000_000_000i64;
        seed_v4(&conn, "doc#1", 1, "", "新删除", 1, now - 1_000);
        seed_v4(
            &conn,
            "doc#2",
            2,
            "",
            "老删除",
            1,
            now - UNDEL_WINDOW_MS - 1_000,
        );
        let list = deleted_recent(&conn, now, UNDEL_WINDOW_MS).expect("列表");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].key, "doc#1");
        assert!(list[0].remaining_ms > 0);
    }

    #[test]
    fn cleanup_only_deletes_messages_uploaded_by_this_device() {
        let (_dir, conn) = db();
        seed_v4(&conn, "doc#1", 1, "", "已删", 1, 1_000);
        conn.execute(
            "INSERT INTO sync_video_part
                (key, part_no, channel_id, message_id, byte_start, byte_len, dev)
             VALUES ('doc#1', 1, -1001, 77, 100, 100, 'dev-b')",
            [],
        )
        .expect("对端分片");
        conn.execute(
            "INSERT INTO sync_video_part
                (key, part_no, channel_id, message_id, byte_start, byte_len, dev)
             VALUES ('doc#1', 2, -1001, 78, 200, 100, NULL)",
            [],
        )
        .expect("未知上传播");
        let plan = plan_cleanup(&conn, "dev-a", 7, 1_000 + 8 * 86_400_000).expect("计划");
        assert_eq!(plan.total_keys, 1);
        assert_eq!(plan.deletable_messages, 1);
        assert_eq!(plan.skipped_other_dev, 1);
        assert_eq!(plan.skipped_unknown_dev, 1);
        assert!(plan.items[0]
            .parts
            .iter()
            .any(|part| part.message_id == 11 && part.deletable));
    }

    #[test]
    fn cleanup_skips_messages_shared_with_another_key() {
        let (_dir, conn) = db();
        seed_v4(&conn, "doc#1", 1, "", "已删", 1, 1_000);
        seed_v4(&conn, "doc#2", 2, "", "还在", 0, 0);
        conn.execute(
            "UPDATE sync_video_part SET message_id = 11 WHERE key = 'doc#2'",
            [],
        )
        .expect("共用消息");
        let plan = plan_cleanup(&conn, "dev-a", 7, 1_000 + 8 * 86_400_000).expect("计划");
        assert_eq!(plan.deletable_messages, 0, "共用消息不能删");
    }

    #[test]
    fn cleanup_local_removes_family_rows_and_keeps_a_tombstone() {
        let (_dir, conn) = db();
        seed_v4(&conn, "doc#1", 1, "", "已删", 1, 1_000);
        seed_v4(&conn, "doc#2", 2, "", "alias", 0, 0);
        register_alias(&conn, "doc#2", "doc#1", None, 1).expect("alias");
        let id = store::insert_video_item(&conn, "v3", 10, None).expect("v3");
        store::set_video_doc_id(&conn, id, 1).expect("doc");
        let applied = apply_cleanup_local(&conn, "doc#1", 2_000).expect("清理");
        assert_eq!(applied.v3_rows_deleted, 1);
        assert!(applied.part_rows_deleted >= 2);
        let purged: i64 = conn
            .query_row("SELECT parts_purged FROM sync_video WHERE key = 'doc#1'", [], |row| {
                row.get(0)
            })
            .expect("墓碑");
        assert_eq!(purged, 1);
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_video_local WHERE key = 'doc#1'", [], |row| {
                row.get(0)
            })
            .expect("数本机行");
        assert_eq!(left, 0);
    }

    /// P02 / VING-14：备份副本（bpart）进清理计划，本机上传的备份消息会被清理，
    /// 远端上传/没有 bpart 记录的备份保留。
    #[test]
    fn cleanup_plan_includes_backup_parts_and_apply_removes_them() {
        let (_dir, conn) = db();
        seed_v4(&conn, "doc#1", 1, "", "已删", 1, 1_000);
        conn.execute(
            "INSERT INTO sync_video_part_backup
                (key, part_no, copy_no, channel_id, message_id, byte_start, byte_len)
             VALUES ('doc#1', 0, 1, -1001, 21, 0, 100),
                    ('doc#1', 0, 2, -1001, 22, 0, 100),
                    ('doc#1', 0, 3, -1001, 23, 0, 100)",
            [],
        )
        .expect("插备份");
        for (seq, dev, copy, msg) in [
            (1i64, "dev-a", 1i64, 21i64),
            (2, "dev-b", 2, 22),
        ] {
            conn.execute(
                "INSERT INTO sync_op
                    (partition, dev, seq, idx, op, entity, key, value,
                     authored_at, state, created_at)
                 VALUES ('video', ?1, ?2, 0, 'bpart', 'video', 'doc#1', ?3, 1, 'pending', 1)",
                params![
                    dev,
                    seq,
                    serde_json::json!({"c": copy, "i": 0, "m": msg, "st": 0, "len": 100, "channel_id": -1001})
                        .to_string()
                ],
            )
            .expect("插 bpart op");
        }
        let plan = plan_cleanup(&conn, "dev-a", 7, 1_000 + 8 * 86_400_000).expect("计划");
        assert_eq!(plan.total_parts, 4, "1 主 + 3 备份都进计划");
        let backups: Vec<(i64, bool)> = plan.items[0]
            .parts
            .iter()
            .filter(|part| part.copy_no > 0)
            .map(|part| (part.copy_no, part.deletable))
            .collect();
        assert_eq!(
            backups,
            vec![(1, true), (2, false), (3, false)],
            "只有本机 bpart 上传的备份可删；远端/归属不明保留"
        );
        assert_eq!(plan.deletable_messages, 2, "主分片 + 本机备份");
        assert_eq!(plan.skipped_other_dev, 1);
        assert_eq!(plan.skipped_unknown_dev, 1);

        let applied = apply_cleanup_local(&conn, "doc#1", 2_000).expect("清理");
        assert!(applied.part_rows_deleted >= 4);
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_part_backup WHERE key = 'doc#1'",
                [],
                |row| row.get(0),
            )
            .expect("数备份");
        assert_eq!(left, 0, "清理落地后备份行也要删除");
    }

    #[test]
    fn migration_is_idempotent_and_reports_unproven_duplicates() {
        let (_dir, conn) = db();
        let sha = "d".repeat(64);
        seed_v4(&conn, "doc#20", 20, &sha, "同一部", 0, 0);
        seed_v4(&conn, "doc#10", 10, &sha, "同一部", 0, 0);
        // 缺 sha 的两条同大小同标题：只报告
        conn.execute(
            "INSERT INTO sync_video (key, doc_id, title, deleted, updated_at)
             VALUES ('doc#30', 30, '旧重复', 0, 0), ('doc#31', 31, '旧重复', 0, 0)",
            [],
        )
        .expect("旧行");
        for doc in [30, 31] {
            let id = store::insert_video_item(&conn, "旧重复", 4096, None).expect("v3");
            store::set_video_doc_id(&conn, id, doc).expect("doc");
        }
        let dry = migrate_content(&conn, false, 1).expect("dry");
        assert_eq!(dry.merged_groups, 1);
        assert_eq!(dry.aliases_created, 0, "dry_run 不写 alias");
        assert_eq!(dry.unproven_duplicates.len(), 1);
        assert_eq!(dry.unproven_duplicates[0].keys.len(), 2);
        let applied = migrate_content(&conn, true, 2).expect("apply");
        assert_eq!(applied.aliases_created, 1);
        let again = migrate_content(&conn, true, 3).expect("再跑");
        assert_eq!(again.aliases_created, 0, "幂等");
        assert_eq!(resolve_key(&conn, "doc#20").expect("解析"), "doc#10");
    }

    // ── 阶段 14E Gate 2：本地文件 sha 回填 ─────────────────────────

    #[test]
    fn local_sha_backfill_hashes_files_reports_missing_and_is_idempotent() {
        let (dir, conn) = db();
        let media = dir.path().join("media");
        std::fs::create_dir_all(&media).expect("建媒体目录");
        let file_a = media.join("a.mp4");
        let file_b = media.join("b.mp4");
        std::fs::write(&file_a, b"hello-a").expect("写 A");
        std::fs::write(&file_b, b"hello-b").expect("写 B");

        // 100 / 200 有本地文件；200 的 DB 大小故意写成 999（只报告，不阻止算 sha）
        for (doc, title, path, size) in [
            (100, "A", Some(file_a.to_str().unwrap()), 7i64),
            (200, "B", Some(file_b.to_str().unwrap()), 999i64),
            (300, "缺失", Some("Z:\\no-such-dir\\missing.mp4"), 7i64),
            (400, "无路径", None, 0i64),
        ] {
            let id = store::insert_video_item(&conn, title, size, path).expect("插 v3");
            store::set_video_doc_id(&conn, id, doc).expect("doc");
            conn.execute(
                "INSERT INTO sync_video (key, doc_id, title, deleted, updated_at)
                 VALUES (?1, ?2, ?3, 0, 0)
                 ON CONFLICT(key) DO UPDATE SET doc_id = excluded.doc_id, title = excluded.title",
                params![format!("doc#{doc}"), doc, title],
            )
            .expect("插 v4");
        }
        // 500：v3 anchor 已有 sha，不回读文件，直接补 v4
        let anchor_sha = "c".repeat(64);
        let id = store::insert_video_item(&conn, "anchor", 123, None).expect("插 anchor");
        store::set_video_doc_id(&conn, id, 500).expect("doc");
        conn.execute(
                "UPDATE sync_video_local SET content_sha = ?1 WHERE id = ?2",
                params![anchor_sha, id],
            )
            .expect("anchor sha");
        conn.execute(
            "INSERT INTO sync_video (key, doc_id, title, deleted, updated_at)
             VALUES ('doc#500', 500, 'anchor', 0, 0)
             ON CONFLICT(key) DO UPDATE SET doc_id = excluded.doc_id, title = excluded.title",
            [],
        )
        .expect("插 anchor v4");

        let before = std::fs::read_dir(&media).expect("读目录").count();
        let report = backfill_sha_from_local_files(&conn).expect("回填");
        assert_eq!(report.keys_scanned, 5);
        assert_eq!(report.keys_backfilled, 3, "A/B/anchor");
        assert_eq!(report.files_hashed, 2);
        assert_eq!(report.files_missing, 1);
        assert_eq!(report.keys_without_path, 1);
        assert_eq!(report.bytes_hashed, 14);
        assert_eq!(report.size_mismatches, 1, "200 的 DB 大小 999 与实际 7 不符");
        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].contains("doc#300"), "{:?}", report.errors);
        let after = std::fs::read_dir(&media).expect("读目录").count();
        assert_eq!(before, after, "回填不许创建/下载任何文件");

        let get = |key: &str| -> String {
            conn.query_row(
                "SELECT COALESCE(sha, '') FROM sync_video WHERE key = ?1",
                [key],
                |row| row.get(0),
            )
            .expect("读 sha")
        };
        let sha_a = format!("{:x}", Sha256::digest(b"hello-a"));
        let sha_b = format!("{:x}", Sha256::digest(b"hello-b"));
        assert_eq!(get("doc#100"), sha_a);
        assert_eq!(get("doc#200"), sha_b);
        assert_eq!(get("doc#500"), anchor_sha);
        assert_eq!(get("doc#300"), "");
        assert_eq!(get("doc#400"), "");
        let local_sha: String = conn
            .query_row(
                "SELECT content_sha FROM sync_video_local WHERE key = 'doc#100'",
                [],
                |row| row.get(0),
            )
            .expect("本机 sha");
        assert_eq!(local_sha, sha_a);

        // 幂等：第二次只剩缺文件/无路径两条要扫，不会重复算
        let again = backfill_sha_from_local_files(&conn).expect("再跑");
        assert_eq!(again.keys_scanned, 2);
        assert_eq!(again.keys_backfilled, 0);
        assert_eq!(again.files_hashed, 0);
        assert_eq!(again.files_missing, 1);
        assert_eq!(again.keys_without_path, 1);
    }

    #[test]
    fn backfill_accepts_an_injected_hasher_for_content_uris() {
        // Android 的 source_path 是 content://，core 不能直接 std::fs；
        // 这里用注入的 hasher 模拟 MediaFetch.sha256。
        let (_dir, conn) = db();
        for (doc, source) in [(900, "content://media/one"), (901, "content://media/missing")] {
            let id = store::insert_video_item(&conn, "uri", 5, Some(source)).expect("v3");
            store::set_video_doc_id(&conn, id, doc).expect("doc");
            conn.execute(
                "INSERT INTO sync_video (key, doc_id, title, deleted, updated_at)
                 VALUES (?1, ?2, 'uri', 0, 0)
                 ON CONFLICT(key) DO UPDATE SET doc_id = excluded.doc_id",
                params![format!("doc#{doc}"), doc],
            )
            .expect("v4");
        }
        let sha = "e".repeat(64);
        let report = backfill_sha_with_hasher(&conn, |source| match source {
            "content://media/one" => Ok(Some((sha.clone(), 5))),
            _ => Ok(None),
        })
        .expect("注入 hasher");
        assert_eq!(report.keys_scanned, 2);
        assert_eq!(report.files_hashed, 1);
        assert_eq!(report.keys_backfilled, 1);
        assert_eq!(report.files_missing, 1);
        let got: String = conn
            .query_row(
                "SELECT sha FROM sync_video WHERE key = 'doc#900'",
                [],
                |row| row.get(0),
            )
            .expect("sha");
        assert_eq!(got, sha);
    }
}
