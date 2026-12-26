//! iOS 视频续播进度的本地写入。
//!
//! v5.1 的 `video_progress` 域由 `sync_v5_video::bridge_video` 从主库的
//! `sync_video_play` 本机寄存器（`settings.device.id` 行，缺省 `local`）读取并提交
//! `progress.put`。iOS 播放器的进度原本只在 Swift `UserDefaults`，这里提供一个入口
//! 把播放位置写进业务库本机寄存器；下一次桥接/`v5_tick` 就会进入 v5.1 进度域。
//!
//! 注意：这里只写本机行，不直接改 `sync_v5_video_progress`；后者由桥接按 LWW
//! 与远端实体合并，避免客户端各自实现一套优先级。

use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use std::path::Path;
use wenman_core::store;

fn normalize_video_key(key: &str) -> Result<String, String> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err("缺少 key 参数。".to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("doc:") {
        Ok(format!("doc#{rest}"))
    } else {
        Ok(trimmed.to_string())
    }
}

fn local_video_id(
    conn: &rusqlite::Connection,
    key: &str,
) -> Result<Option<i64>, String> {
    conn.query_row(
        "SELECT id FROM sync_video_local WHERE key = ?1",
        [key],
        |row| row.get(0),
    )
    .optional()
    .map_err(|error| format!("查询视频失败：{error}"))
}

/// 起播：共享观看数 +1、最近播放更新为当前时间。返回全设备累计观看数。
pub(crate) fn play_started(data_dir: &Path, key: &str) -> Result<Value, String> {
    let conn = store::open_db(&data_dir.join("wenman.db"))
        .map_err(|error| format!("打开业务库失败：{error}"))?;
    let db_key = normalize_video_key(key)?;
    let Some(video_id) = local_video_id(&conn, &db_key)? else {
        return Ok(json!({
            "saved": false,
            "reason": "视频不在本地业务库中",
        }));
    };
    let now = store::now_ms();
    let activity = wenman_core::video_local::bump_video_activity_view(&conn, video_id, now)
        .map_err(|error| format!("写入共享观看数失败：{error}"))?
        .ok_or_else(|| "视频缺少本地活动记录".to_string())?;
    // 保留旧本机投影（旧播放器/旧导出使用）；新排序和 v5 同步读共享活动表。
    let _ = wenman_core::store::touch_video_played(&conn, video_id, now);
    Ok(json!({
        "saved": true,
        "key": db_key,
        "views_total": activity.views_total,
        "last_played_at": activity.last_played_at,
    }))
}

/// 置顶/隐藏（共享偏好）：写入视频活动表，由桥接提交到 v5。
pub(crate) fn set_flags(
    data_dir: &Path,
    key: &str,
    pinned: Option<bool>,
    hidden: Option<bool>,
) -> Result<Value, String> {
    let conn = store::open_db(&data_dir.join("wenman.db"))
        .map_err(|error| format!("打开业务库失败：{error}"))?;
    let db_key = normalize_video_key(key)?;
    let Some(video_id) = local_video_id(&conn, &db_key)? else {
        return Ok(json!({
            "saved": false,
            "reason": "视频不在本地业务库中",
        }));
    };
    wenman_core::video_local::set_flags(&conn, &[video_id], pinned, hidden)
        .map_err(|error| format!("写入共享视频偏好失败：{error}"))?;
    let row = wenman_core::video_local::video_activity_for_key(&conn, &db_key)
        .map_err(|error| format!("读取共享视频偏好失败：{error}"))?;
    Ok(json!({
        "saved": true,
        "key": db_key,
        "pinned": row.as_ref().map(|row| row.pinned).unwrap_or(false),
        "hidden": row.as_ref().map(|row| row.hidden).unwrap_or(false),
    }))
}

pub(crate) fn set_progress(
    data_dir: &Path,
    key: &str,
    position_ms: i64,
) -> Result<Value, String> {
    let conn = store::open_db(&data_dir.join("wenman.db"))
        .map_err(|error| format!("打开业务库失败：{error}"))?;
    let db_key = normalize_video_key(key)?;
    let Some(video_id) = local_video_id(&conn, &db_key)? else {
        return Ok(json!({
            "saved": false,
            "reason": "视频不在本地业务库中",
        }));
    };
    let now = store::now_ms();
    let position = position_ms.max(0);
    wenman_core::video_local::set_progress_at(&conn, video_id, position, now)
        .map_err(|error| format!("写入本机视频进度失败：{error}"))?;
    conn.execute(
        "UPDATE sync_video_local SET last_played_at = ?2, updated_at = ?2 WHERE id = ?1",
        params![video_id, now],
    )
    .map_err(|error| format!("更新视频最近播放时间失败：{error}"))?;
    Ok(json!({
        "saved": true,
        "key": db_key,
        "position_ms": position,
    }))
}
