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

pub(crate) fn set_progress(
    data_dir: &Path,
    key: &str,
    position_ms: i64,
) -> Result<Value, String> {
    let conn = store::open_db(&data_dir.join("wenman.db"))
        .map_err(|error| format!("打开业务库失败：{error}"))?;
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err("缺少 key 参数。".to_string());
    }
    let db_key = if let Some(rest) = trimmed.strip_prefix("doc:") {
        format!("doc#{rest}")
    } else {
        trimmed.to_string()
    };
    let row: Option<(i64,)> = conn
        .query_row(
            "SELECT id FROM sync_video_local WHERE key = ?1",
            [&db_key],
            |row| Ok((row.get(0)?,)),
        )
        .optional()
        .map_err(|error| format!("查询视频失败：{error}"))?;
    let Some((video_id,)) = row else {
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
