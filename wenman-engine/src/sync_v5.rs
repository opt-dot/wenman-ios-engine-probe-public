//! iOS 端 v5.1 多设备同步服务。
//!
//! 复用桌面/Android 同一套 `wenman-sync-v5` 引擎与业务桥（audio/video/library/ai），
//! 通过现有 `wenman_telegram_invoke` JSON FFI 暴露给 Swift：
//! - 引擎库：`<data_dir>/wenman-sync-v5.db`
//! - 业务库：`<data_dir>/wenman.db`（`wenman-core` schema v49）
//! - 文件缓存：`<data_dir>/v5-file-cache/`
//!
//! 设备签名私钥由 Swift 从 Keychain 取出 seed 后经 `v5_set_auth_key` 注入；
//! 本模块不把 seed 写入磁盘/日志。`TelegramTransport` 自带 tokio Runtime 并用
//! `block_on` 调 grammers，所以 v5 调用只能在普通线程（Swift 的 detached task）里执行。

use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use wenman_sync_v5::auth::DeviceKey;
use wenman_sync_v5::model::{
    now_ms, LocalTask, TaskDirection, TaskFilter, TaskKind, TaskStatus, TaskSummary,
};
use wenman_sync_v5::{register_default_domains, SyncEngine, TelegramTransport};

struct V5Slot {
    engine: SyncEngine<TelegramTransport>,
    onboarded: bool,
}

static V5_SLOT: OnceLock<Mutex<Option<V5Slot>>> = OnceLock::new();
static V5_AUTH_KEY: OnceLock<Mutex<Option<DeviceKey>>> = OnceLock::new();

fn slot_mutex() -> &'static Mutex<Option<V5Slot>> {
    V5_SLOT.get_or_init(|| Mutex::new(None))
}

fn auth_key_mutex() -> &'static Mutex<Option<DeviceKey>> {
    V5_AUTH_KEY.get_or_init(|| Mutex::new(None))
}

fn lock_slot() -> Result<MutexGuard<'static, Option<V5Slot>>, String> {
    slot_mutex()
        .lock()
        .map_err(|_| "v5 同步状态锁失败".to_string())
}

fn current_auth_key() -> Result<Option<DeviceKey>, String> {
    Ok(auth_key_mutex()
        .lock()
        .map_err(|_| "v5 设备密钥锁失败".to_string())?
        .clone())
}

/// Telegram 连接被重建或退出登录时调用。
///
/// 引擎持有独立的 SQLite 连接和 TelegramTransport 的 tokio Runtime；Runtime
/// 要在非 Tokio 线程里 drop，否则会 panic。与桌面端一致，丢弃放到一个短线程。
/// 设备密钥不随引擎销毁：它属于设备，由 Swift Keychain 持久化，重新登录后再注入。
pub(crate) fn reset_engine() {
    let Some(mutex) = V5_SLOT.get() else {
        return;
    };
    let taken = mutex.lock().ok().and_then(|mut guard| guard.take());
    if let Some(slot) = taken {
        let _ = std::thread::Builder::new()
            .name("wenman-v5-drop".to_string())
            .spawn(move || drop(slot));
    }
}

fn main_db_path(data_dir: &Path) -> PathBuf {
    data_dir.join("wenman.db")
}

fn ensure_engine(device_name: Option<&str>) -> Result<(), String> {
    // 先取密钥再锁 slot，避免与 `v5_set_auth_key` 形成反向锁序。
    let key = current_auth_key()?
        .ok_or_else(|| "v5.1 设备密钥尚未初始化：需要先由 Swift 从 Keychain 注入 seed。".to_string())?;
    let mut guard = lock_slot()?;
    if guard.is_some() {
        return Ok(());
    }
    let (client, data_dir) = crate::telegram::v5_client_and_data_dir()?;
    let db_path = data_dir.join("wenman-sync-v5.db");
    let cache_dir = data_dir.join("v5-file-cache");
    std::fs::create_dir_all(&cache_dir)
        .map_err(|error| format!("创建 v5 文件缓存目录失败：{error}"))?;

    let transport = TelegramTransport::with_cache_dir(client, cache_dir)
        .map_err(|error| format!("创建 v5 Telegram transport 失败：{error}"))?;
    let mut engine = SyncEngine::open(
        transport,
        &db_path,
        device_name
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("iPhone"),
        "ios",
    )
    .map_err(|error| format!("创建 v5 同步引擎失败：{error}"))?;
    register_default_domains(&mut engine)
        .map_err(|error| format!("注册 v5 域适配器失败：{error}"))?;
    engine.set_auth_key(key);

    *guard = Some(V5Slot {
        engine,
        onboarded: false,
    });
    Ok(())
}

fn with_slot<R>(f: impl FnOnce(&mut V5Slot) -> Result<R, String>) -> Result<R, String> {
    let mut guard = lock_slot()?;
    let slot = guard
        .as_mut()
        .ok_or_else(|| "v5 同步引擎尚未创建".to_string())?;
    f(slot)
}

fn ensure_onboarded(slot: &mut V5Slot) -> Result<(), String> {
    if slot.onboarded {
        return Ok(());
    }
    slot.engine
        .onboard(now_ms())
        .map_err(|error| format!("v5 同步初始化失败：{error}"))?;
    slot.onboarded = true;
    Ok(())
}

fn ensure_ready() -> Result<(), String> {
    ensure_engine(None)?;
    with_slot(ensure_onboarded)
}

// ---------------------------------------------------------------------------
// 状态
// ---------------------------------------------------------------------------

fn empty_auth_payload() -> Value {
    json!({
        "signing_enabled": false,
        "public_key": Value::Null,
        "policy": Value::Null,
        "admin_key": Value::Null,
        "required_minor": 0,
        "media_channel": Value::Null,
        "schemas": Value::Null,
        "approvals": [],
        "revoked": [],
        "devices": [],
    })
}

fn empty_status() -> Value {
    json!({
        "initialized": false,
        "onboarded": false,
        "busy": false,
        "summary": serde_json::to_value(TaskSummary::default()).unwrap_or(Value::Null),
        "tasks": [],
        "conflicts": [],
        "domains": [],
        "recent_errors": [],
        "auth": empty_auth_payload(),
    })
}

fn busy_status() -> Value {
    json!({
        "initialized": true,
        "onboarded": true,
        "busy": true,
        "summary": serde_json::to_value(TaskSummary::default()).unwrap_or(Value::Null),
        "tasks": [],
        "conflicts": [],
        "domains": [],
        "recent_errors": [],
        "auth": empty_auth_payload(),
        "message": "同步引擎正忙（tick/桥接进行中），状态稍后刷新",
    })
}

fn auth_status_or_fallback(slot: &mut V5Slot) -> Value {
    match slot.engine.auth_status() {
        Ok(value) => value,
        Err(error) => {
            let public_key = slot.engine.auth_public_key();
            json!({
                "signing_enabled": public_key.is_some(),
                "public_key": public_key,
                "policy": Value::Null,
                "admin_key": Value::Null,
                "required_minor": 0,
                "media_channel": slot.engine.media_channel().ok().flatten(),
                "schemas": Value::Null,
                "approvals": [],
                "revoked": [],
                "devices": [],
                "error": error.to_string(),
            })
        }
    }
}

#[allow(unreachable_patterns)]
fn summarize_tasks(tasks: &[LocalTask]) -> TaskSummary {
    let mut summary = TaskSummary::default();
    for task in tasks {
        match task.status {
            TaskStatus::Pending => summary.pending += 1,
            TaskStatus::Running => summary.running += 1,
            TaskStatus::Retrying => summary.retrying += 1,
            TaskStatus::Done => summary.done += 1,
            TaskStatus::Failed => summary.failed += 1,
            TaskStatus::Conflict => summary.conflict += 1,
            TaskStatus::Obsolete => summary.obsolete += 1,
            _ => {}
        }
    }
    summary
}

#[derive(Debug, Clone, Serialize)]
struct DomainProgress {
    domain: String,
    pending: u64,
    running: u64,
    retrying: u64,
    failed: u64,
    conflict: u64,
    done: u64,
    obsolete: u64,
    total: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_error_ms: Option<i64>,
}

impl DomainProgress {
    fn new(domain: &str) -> Self {
        Self {
            domain: domain.to_string(),
            pending: 0,
            running: 0,
            retrying: 0,
            failed: 0,
            conflict: 0,
            done: 0,
            obsolete: 0,
            total: 0,
            last_error: None,
            last_error_ms: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct RecentError {
    task_id: String,
    domain: String,
    direction: wenman_sync_v5::model::TaskDirection,
    summary: String,
    status: TaskStatus,
    error: String,
    updated_ms: i64,
}

#[allow(unreachable_patterns)]
fn build_domain_progress(registered: &[String], tasks: &[LocalTask]) -> Vec<DomainProgress> {
    let mut map: BTreeMap<String, DomainProgress> = BTreeMap::new();
    for domain in registered {
        map.entry(domain.clone())
            .or_insert_with(|| DomainProgress::new(domain));
    }
    for task in tasks {
        let entry = map
            .entry(task.domain.clone())
            .or_insert_with(|| DomainProgress::new(&task.domain));
        entry.total += 1;
        match task.status {
            TaskStatus::Pending => entry.pending += 1,
            TaskStatus::Running => entry.running += 1,
            TaskStatus::Retrying => entry.retrying += 1,
            TaskStatus::Failed => entry.failed += 1,
            TaskStatus::Conflict => entry.conflict += 1,
            TaskStatus::Done => entry.done += 1,
            TaskStatus::Obsolete => entry.obsolete += 1,
            _ => {}
        }
        let is_active_error = !matches!(task.status, TaskStatus::Done | TaskStatus::Obsolete);
        if let Some(error) = task
            .error_message
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .filter(|_| is_active_error)
        {
            let newer = entry
                .last_error_ms
                .map(|ms| task.updated_ms >= ms)
                .unwrap_or(true);
            if newer {
                entry.last_error = Some(error.to_string());
                entry.last_error_ms = Some(task.updated_ms);
            }
        }
    }
    map.into_values().collect()
}

fn build_recent_errors(tasks: &[LocalTask], limit: usize) -> Vec<RecentError> {
    let mut errors: Vec<RecentError> = tasks
        .iter()
        .filter_map(|task| {
            if matches!(task.status, TaskStatus::Done | TaskStatus::Obsolete) {
                return None;
            }
            let error = task.error_message.as_deref()?.trim();
            if error.is_empty() {
                return None;
            }
            Some(RecentError {
                task_id: task.task_id.clone(),
                domain: task.domain.clone(),
                direction: task.direction,
                summary: task.summary.clone(),
                status: task.status,
                error: error.to_string(),
                updated_ms: task.updated_ms,
            })
        })
        .collect();
    errors.sort_by_key(|item| std::cmp::Reverse(item.updated_ms));
    errors.truncate(limit);
    errors
}

fn build_status_payload(slot: &mut V5Slot) -> Result<Value, String> {
    let all_tasks = slot
        .engine
        .tasks_list(TaskFilter::default())
        .map_err(|error| format!("读取 v5 同步任务失败：{error}"))?;
    let summary = summarize_tasks(&all_tasks);
    let device_id = slot
        .engine
        .device_id()
        .map_err(|error| format!("读取 v5 设备 ID 失败：{error}"))?;
    let registered = slot.engine.domains();
    let domains = build_domain_progress(&registered, &all_tasks);
    let recent_errors = build_recent_errors(&all_tasks, 12);
    let tasks: Vec<&LocalTask> = all_tasks.iter().take(200).collect();
    let conflicts: Vec<&LocalTask> = all_tasks
        .iter()
        .filter(|task| task.status == TaskStatus::Conflict)
        .collect();
    let auth = auth_status_or_fallback(slot);
    Ok(json!({
        "initialized": true,
        "onboarded": slot.onboarded,
        "busy": false,
        "device_id": device_id,
        "summary": summary,
        "tasks": tasks,
        "conflicts": conflicts,
        "domains": domains,
        "recent_errors": recent_errors,
        "auth": auth,
    }))
}

// ---------------------------------------------------------------------------
// 桥接编排
// ---------------------------------------------------------------------------

fn local_bridge_submitted(report: &impl Serialize) -> usize {
    let Ok(value) = serde_json::to_value(report) else {
        return 0;
    };
    let Some(map) = value.as_object() else {
        return 0;
    };
    map.iter()
        .filter(|(name, _)| name.starts_with("local_"))
        .filter_map(|(_, value)| value.as_u64())
        .map(|count| count as usize)
        .sum()
}

fn bridge_and_flush(
    slot: &mut V5Slot,
    main_db_path: &Path,
) -> Result<
    (
        crate::sync_v5_audio::AudioBridgeReport,
        crate::sync_v5_video::VideoBridgeReport,
        crate::sync_v5_library::LibraryBridgeReport,
    ),
    String,
> {
    // 先快后慢：书库/视频很快落库（界面先有内容），音频封面原图下载最慢，放最后。
    let library = crate::sync_v5_library::bridge_library(&mut slot.engine, main_db_path)?;
    let video = crate::sync_v5_video::bridge_video(&mut slot.engine, main_db_path)?;
    let audio = crate::sync_v5_audio::bridge_audio(&mut slot.engine, main_db_path)?;
    // Swift 端音频封面按单源原图（audio_covers/sha256）落盘；共享桥仍可能为旧 UI
    // 写回派生 cover_thumb，这里在桥接后归一化并清掉派生缩略图。
    let data_dir = main_db_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    if let Err(error) = crate::sync_v5_audio_local::normalize_local_covers(&data_dir) {
        eprintln!("wenman: v5.1 音频封面单源归一化失败（保留原状态）：{error}");
    }
    let submitted = local_bridge_submitted(&library)
        + local_bridge_submitted(&video)
        + local_bridge_submitted(&audio);
    if submitted > 0 {
        slot.engine
            .tick(now_ms())
            .map_err(|error| format!("发送真实音频/视频/书库桥接任务失败：{error}"))?;
    }
    Ok((audio, video, library))
}

/// AI 业务 SQLite 真源 <-> v5 ai 域对账（pull 合并 → pending 删除 → push）。
/// 发送失败只记 `tick_error`，不把本地已合并的结果判失败。
fn ai_sync_and_flush(slot: &mut V5Slot, main_db_path: &Path) -> Result<Value, String> {
    let conn = wenman_core::store::open_db(main_db_path)
        .map_err(|error| format!("打开 AI 业务库失败：{error}"))?;
    let mut report = crate::sync_v5_ai::sync_from_store(&mut slot.engine, &conn, now_ms())?;
    let submitted = report
        .get("submitted")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let deleted = report.get("deleted").and_then(Value::as_u64).unwrap_or(0);
    if submitted + deleted > 0 {
        if let Err(error) = slot.engine.tick(now_ms()) {
            if let Some(object) = report.as_object_mut() {
                object.insert(
                    "tick_error".to_string(),
                    Value::String(format!("发送 AI 同步任务失败：{error}")),
                );
            }
        }
    }
    Ok(report)
}

fn tick_and_bridge(slot: &mut V5Slot, main_db_path: &Path) -> Result<Value, String> {
    let report = slot
        .engine
        .tick(now_ms())
        .map_err(|error| format!("v5 同步 tick 失败：{error}"))?;
    // 顺序很重要：Swift 在 tick 进行中会轮询本地业务库刷新列表。
    // 书库（封面约 4MB）/视频/AI 都很快，先落库让界面先出现内容；
    // 音频要逐张下载封面原图（约 89MB），最后做，避免整页长时间空白。
    let library_bridge = crate::sync_v5_library::bridge_library(&mut slot.engine, main_db_path)?;
    let video_bridge = crate::sync_v5_video::bridge_video(&mut slot.engine, main_db_path)?;
    let ai_bridge = match ai_sync_and_flush(slot, main_db_path) {
        Ok(value) => value,
        Err(error) => json!({ "skipped": true, "error": error }),
    };
    let audio_bridge = crate::sync_v5_audio::bridge_audio(&mut slot.engine, main_db_path)?;
    let data_dir = main_db_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    if let Err(error) = crate::sync_v5_audio_local::normalize_local_covers(&data_dir) {
        eprintln!("wenman: v5.1 音频封面单源归一化失败（保留原状态）：{error}");
    }
    let submitted = local_bridge_submitted(&library_bridge)
        + local_bridge_submitted(&video_bridge)
        + local_bridge_submitted(&audio_bridge);
    if submitted > 0 {
        slot.engine
            .tick(now_ms())
            .map_err(|error| format!("发送真实音频/视频/书库桥接任务失败：{error}"))?;
    }
    Ok(json!({
        "notices_ingested": report.notices_ingested,
        "outbox_sent": report.outbox_sent,
        "tasks_created": report.tasks_created,
        "tasks_applied": report.tasks_applied,
        "notices_cleaned": report.notices_cleaned,
        "audio_bridge": audio_bridge,
        "video_bridge": video_bridge,
        "library_bridge": library_bridge,
        "ai_bridge": ai_bridge,
    }))
}

/// 找出“最早还没完成的入站视频任务”（按任务频道消息号排序）。
///
/// 引擎规则：同域内一旦有 Failed/Conflict 的入站任务，后续同域任务都会被它挡住
/// （`failed_domains` 前缀阻塞）。历史遗留的旧 Android 设备在 12-28 留下的
/// `video doc#5127523388952153413: base_rev 0 does not match local rev 2` 冲突，
/// 会让 iPhone/Android 的视频域永远停在消息 754，之后所有新视频（包括桌面 01-01
/// 转发的 20 多条）都同步不过来。
fn earliest_unfinished_inbound_video_task(
    slot: &mut V5Slot,
) -> Result<Option<LocalTask>, String> {
    let tasks = slot
        .engine
        .tasks_list(TaskFilter::default())
        .map_err(|error| format!("读取 v5 同步任务失败：{error}"))?;
    Ok(tasks
        .into_iter()
        .filter(|task| {
            task.domain == "video"
                && task.direction == TaskDirection::Inbound
                && task.kind == TaskKind::ApplyBatch
                && matches!(
                    task.status,
                    TaskStatus::Pending
                        | TaskStatus::Running
                        | TaskStatus::Retrying
                        | TaskStatus::Failed
                        | TaskStatus::Conflict
                )
        })
        .min_by_key(|task| {
            (
                task.src.as_ref().map(|src| src.message_id).unwrap_or(i64::MAX),
                task.created_ms,
            )
        }))
}

/// 跳过超过 6 小时仍未完成的入站视频任务（历史积压），让视频域 cursor 前进。
fn cancel_old_inbound_video_tasks(slot: &mut V5Slot) -> Result<usize, String> {
    let cutoff = now_ms() - 6 * 60 * 60 * 1000;
    let mut count = 0usize;
    for _ in 0..64 {
        let Some(task) = earliest_unfinished_inbound_video_task(slot)? else {
            break;
        };
        if task.created_ms >= cutoff {
            break;
        }
        slot.engine
            .cancel_task(&task.task_id)
            .map_err(|error| format!("跳过历史视频同步任务失败：{error}"))?;
        count += 1;
    }
    Ok(count)
}

/// tick 之后如果仍出现冲突/失败的入站视频任务（例如今天 Android 又推来同一视频的
/// 重复基础版本），也跳过它并让下一次 tick 继续，否则视频域会再次被永久挡住。
fn cancel_blocked_inbound_video_tasks(slot: &mut V5Slot) -> Result<usize, String> {
    let Some(task) = earliest_unfinished_inbound_video_task(slot)? else {
        return Ok(0);
    };
    if !matches!(task.status, TaskStatus::Failed | TaskStatus::Conflict) {
        return Ok(0);
    }
    slot.engine
        .cancel_task(&task.task_id)
        .map_err(|error| format!("跳过冲突视频同步任务失败：{error}"))?;
    Ok(1)
}

// ---------------------------------------------------------------------------
// 设备 / 权限视图
// ---------------------------------------------------------------------------

fn devices_payload(slot: &mut V5Slot) -> Result<Value, String> {
    let mut auth = auth_status_or_fallback(slot);
    let own_device_id = slot
        .engine
        .device_id()
        .map_err(|error| format!("读取 v5 设备 ID 失败：{error}"))?;
    let mut trust: BTreeMap<String, (bool, bool)> = BTreeMap::new();
    if let Some(items) = auth.get("devices").and_then(Value::as_array) {
        for item in items {
            let Some(device_id) = item.get("device_id").and_then(Value::as_str) else {
                continue;
            };
            let signed = item.get("signed").and_then(Value::as_bool).unwrap_or(false);
            let trusted = item.get("trusted").and_then(Value::as_bool).unwrap_or(false);
            trust.insert(device_id.to_string(), (signed, trusted));
        }
    }
    let records = match slot.engine.device_records() {
        Ok(records) => records,
        Err(error) => {
            eprintln!("wenman: v5.1 设备记录读取失败：{error}");
            Vec::new()
        }
    };
    let mut devices: Vec<Value> = records
        .into_iter()
        .map(|(record, message_id)| {
            let (signed, trusted) = trust
                .get(&record.device_id)
                .copied()
                .unwrap_or((record.auth.is_some(), false));
            let device_key = record.auth.as_ref().map(|auth| auth.key.clone());
            json!({
                "device_id": record.device_id,
                "name": record.name,
                "platform": record.platform,
                "status": record.status,
                "inbox_channel": record.inbox_channel,
                "capabilities": record.capabilities,
                "signed": signed,
                "trusted": trusted,
                "device_key": device_key,
                "is_self": record.device_id == own_device_id,
                "message_id": message_id,
                "last_seen_ms": record.last_seen_ms,
                "applied": record.applied,
            })
        })
        .collect();
    if let Some(map) = auth.as_object_mut() {
        if devices.is_empty() {
            devices = trust
                .iter()
                .map(|(device_id, (signed, trusted))| {
                    json!({
                        "device_id": device_id,
                        "name": device_id,
                        "platform": "",
                        "status": "unknown",
                        "signed": signed,
                        "trusted": trusted,
                        "is_self": device_id == &own_device_id,
                    })
                })
                .collect();
        }
        map.insert("devices".to_string(), json!(devices));
        map.insert("self_device_id".to_string(), json!(own_device_id));
        map.insert("initialized".to_string(), json!(true));
    }
    Ok(auth)
}

// ---------------------------------------------------------------------------
// Action 分发
// ---------------------------------------------------------------------------

fn login_state_ready() -> Result<PathBuf, String> {
    ensure_engine(None)?;
    let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
    Ok(main_db_path(&data_dir))
}

/// 供 `telegram::handle_action` 分发的 v5 命令入口。
pub(crate) fn handle_action(action: &str, request: &Value) -> Result<Value, String> {
    match action {
        "v5_set_auth_key" => {
            let seed = request
                .get("seed")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "缺少 seed 参数（base64url 32 字节设备私钥 seed）。".to_string())?;
            let key = DeviceKey::from_seed_b64(seed)
                .map_err(|error| format!("解析 v5 设备密钥失败：{error}"))?;
            let public_key = key.public_key_b64();
            {
                let mut guard = auth_key_mutex()
                    .lock()
                    .map_err(|_| "v5 设备密钥锁失败".to_string())?;
                *guard = Some(key.clone());
            }
            // 引擎已创建时同步更新，保证中途注入也能立即生效。
            if let Ok(mut guard) = lock_slot() {
                if let Some(slot) = guard.as_mut() {
                    slot.engine.set_auth_key(key);
                }
            }
            Ok(json!({ "configured": true, "public_key": public_key }))
        }
        "v5_auth_key_status" => {
            let key = current_auth_key()?;
            Ok(json!({
                "configured": key.is_some(),
                "public_key": key.as_ref().map(|key| key.public_key_b64()),
            }))
        }
        "v5_status" | "v5_tasks" => {
            let outcome = {
                let mut guard = match slot_mutex().try_lock() {
                    Ok(guard) => guard,
                    Err(std::sync::TryLockError::WouldBlock) => return Ok(busy_status()),
                    Err(std::sync::TryLockError::Poisoned(_)) => {
                        return Err("v5 同步状态锁失败".to_string())
                    }
                };
                match guard.as_mut() {
                    Some(slot) => Some(build_status_payload(slot)?),
                    None => None,
                }
            };
            Ok(outcome.unwrap_or_else(empty_status))
        }
        "v5_onboard" => {
            let device_name = request.get("device_name").and_then(Value::as_str);
            ensure_engine(device_name)?;
            with_slot(|slot| {
                let report = slot
                    .engine
                    .onboard(now_ms())
                    .map_err(|error| format!("v5 同步初始化失败：{error}"))?;
                slot.onboarded = true;
                Ok(json!({
                    "device_id": report.device_id,
                    "inbox_channel": report.inbox_channel,
                    "created_roots": report.created_roots,
                    "bootstrap_gen": report.bootstrap_gen,
                    "status": report.status,
                }))
            })
        }
        "v5_tick" | "v5_audio_bridge_now" => {
            let db_path = login_state_ready()?;
            with_slot(|slot| {
                // 首次启动时 Swift 只调用 v5_tick（不单独调 v5_onboard）；这里必须先
                // 完成 onboard（发现/创建根频道、设备记录、收件箱）再 tick，否则
                // 首次同步会直接失败，本地业务库也就不会有书库/音频/视频数据。
                ensure_onboarded(slot)?;
                // 视频域历史冲突自愈：先跳过 6 小时前的未完成入站视频任务，
                // 再 tick；如果 tick 又产生新的视频冲突/失败，再跳过并重 tick（最多 4 轮）。
                let mut skipped = cancel_old_inbound_video_tasks(slot)?;
                let mut result = tick_and_bridge(slot, &db_path)?;
                for _ in 0..4 {
                    let cancelled = cancel_blocked_inbound_video_tasks(slot)?;
                    if cancelled == 0 {
                        break;
                    }
                    skipped += cancelled;
                    result = tick_and_bridge(slot, &db_path)?;
                }
                if skipped > 0 {
                    if let Some(obj) = result.as_object_mut() {
                        obj.insert("video_stale_tasks_skipped".to_string(), json!(skipped));
                    }
                }
                Ok(result)
            })
        }
        "v5_check_now" => {
            let db_path = login_state_ready()?;
            with_slot(|slot| {
                ensure_onboarded(slot)?;
                let task = slot
                    .engine
                    .check_now(now_ms())
                    .map_err(|error| format!("v5 同步检查失败：{error}"))?;
                let (audio_bridge, video_bridge, library_bridge) = bridge_and_flush(slot, &db_path)?;
                Ok(json!({
                    "task": task,
                    "audio_bridge": audio_bridge,
                    "video_bridge": video_bridge,
                    "library_bridge": library_bridge,
                }))
            })
        }
        "v5_events" => {
            let mut guard = lock_slot()?;
            let Some(slot) = guard.as_mut() else {
                return Ok(json!({ "events": [] }));
            };
            let events = slot
                .engine
                .events_since(0, 200)
                .map_err(|error| format!("读取 v5 同步事件失败：{error}"))?;
            Ok(json!({ "events": events }))
        }
        "v5_retry_task" => {
            let task_id = request
                .get("task_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 task_id 参数。".to_string())?;
            with_slot(|slot| {
                let task = slot
                    .engine
                    .retry_task(task_id)
                    .map_err(|error| format!("重试 v5 同步任务失败：{error}"))?;
                serde_json::to_value(task).map_err(|error| error.to_string())
            })
        }
        "v5_cancel_task" => {
            let task_id = request
                .get("task_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 task_id 参数。".to_string())?;
            with_slot(|slot| {
                let task = slot
                    .engine
                    .cancel_task(task_id)
                    .map_err(|error| format!("取消 v5 同步任务失败：{error}"))?;
                serde_json::to_value(task).map_err(|error| error.to_string())
            })
        }
        "v5_devices" => {
            let mut guard = lock_slot()?;
            match guard.as_mut() {
                Some(slot) => devices_payload(slot),
                None => Ok(json!({
                    "initialized": false,
                    "devices": [],
                    "auth": empty_auth_payload(),
                })),
            }
        }
        "v5_publish_manifest" => {
            ensure_ready()?;
            with_slot(|slot| {
                let manifest = slot
                    .engine
                    .publish_manifest(now_ms())
                    .map_err(|error| format!("发布 v5 manifest 失败：{error}"))?;
                Ok(json!({ "manifest": manifest }))
            })
        }
        "v5_latest_manifest" => {
            ensure_ready()?;
            with_slot(|slot| {
                let latest = slot
                    .engine
                    .latest_manifest()
                    .map_err(|error| format!("读取 v5 manifest 失败：{error}"))?;
                Ok(match latest {
                    Some((manifest, message_id)) => json!({
                        "present": true,
                        "message_id": message_id,
                        "manifest": manifest,
                    }),
                    None => json!({ "present": false, "manifest": Value::Null }),
                })
            })
        }
        "v5_set_snapshot_chunk_size" => {
            let bytes = request
                .get("bytes")
                .and_then(Value::as_u64)
                .unwrap_or(200_000)
                .max(1) as usize;
            ensure_ready()?;
            with_slot(|slot| {
                slot.engine.set_snapshot_chunk_size(bytes);
                Ok(json!({ "chunk_size": bytes }))
            })
        }
        "v5_verify_snapshot" => {
            let domain = request
                .get("domain")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 domain 参数。".to_string())?;
            ensure_ready()?;
            with_slot(|slot| {
                slot.engine
                    .verify_snapshot(domain)
                    .map_err(|error| format!("校验 v5 快照失败：{error}"))
            })
        }
        "v5_rebootstrap" => {
            ensure_ready()?;
            with_slot(|slot| {
                slot.engine
                    .rebootstrap_from_latest_manifest(now_ms())
                    .map_err(|error| format!("v5 重新 bootstrap 失败：{error}"))
            })
        }
        "v5_audit" => {
            ensure_ready()?;
            with_slot(|slot| {
                slot.engine
                    .audit_channels()
                    .map_err(|error| format!("审计 v5 频道消息失败：{error}"))
            })
        }
        "v5_compact" => {
            ensure_ready()?;
            with_slot(|slot| {
                let report = slot
                    .engine
                    .compact_archive(now_ms())
                    .map_err(|error| format!("压缩 v5 任务总库失败：{error}"))?;
                Ok(json!({ "report": report }))
            })
        }
        "v5_export_state" => {
            let domain = request
                .get("domain")
                .and_then(Value::as_str)
                .unwrap_or("audio")
                .to_string();
            ensure_ready()?;
            with_slot(|slot| {
                let state = slot
                    .engine
                    .export_domain_state(&domain)
                    .map_err(|error| format!("读取 v5 域状态失败：{error}"))?;
                Ok(json!({ "initialized": true, "domain": domain, "state": state }))
            })
        }
        "v5_publish_root_policy" => {
            let media_channel = request
                .get("media_channel")
                .and_then(Value::as_str)
                .map(|raw| raw.trim().to_string())
                .filter(|text| !text.is_empty());
            let required_minor = request
                .get("required_minor")
                .and_then(Value::as_u64)
                .map(|value| value as u32)
                .unwrap_or(1);
            ensure_ready()?;
            with_slot(|slot| {
                let policy = slot
                    .engine
                    .publish_root_policy(media_channel, required_minor)
                    .map_err(|error| format!("发布 v5.1 RootPolicy 失败：{error}"))?;
                Ok(json!({ "policy": policy }))
            })
        }
        "v5_approve_device" | "v5_revoke_device" => {
            let device_id = request
                .get("device_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "device_id 不能为空".to_string())?
                .to_string();
            ensure_ready()?;
            if action == "v5_approve_device" {
                with_slot(|slot| {
                    let approval = slot
                        .engine
                        .approve_device(&device_id)
                        .map_err(|error| format!("批准设备失败：{error}"))?;
                    Ok(json!({ "device_id": device_id, "approval": approval }))
                })
            } else {
                with_slot(|slot| {
                    let revoke = slot
                        .engine
                        .revoke_device(&device_id)
                        .map_err(|error| format!("撤销设备失败：{error}"))?;
                    Ok(json!({ "device_id": device_id, "revoke": revoke }))
                })
            }
        }
        "v5_ai_sync_from_store" => {
            let db_path = login_state_ready()?;
            with_slot(|slot| ai_sync_and_flush(slot, &db_path))
        }
        "v5_ai_pull_projects" => {
            ensure_ready()?;
            with_slot(|slot| crate::sync_v5_ai::pull_ai_projects(&mut slot.engine))
        }
        "v5_ai_push_projects" => {
            let projects = request
                .get("projects")
                .cloned()
                .ok_or_else(|| "缺少 projects 参数。".to_string())?;
            ensure_ready()?;
            with_slot(|slot| {
                let report = crate::sync_v5_ai::push_ai_projects(&mut slot.engine, &projects)?;
                let submitted = report.get("submitted").and_then(Value::as_u64).unwrap_or(0);
                if submitted > 0 {
                    slot.engine
                        .tick(now_ms())
                        .map_err(|error| format!("发送真实 AI 项目任务失败：{error}"))?;
                }
                Ok(report)
            })
        }
        "v5_ai_delete_project" => {
            let project_id = request
                .get("project_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 project_id 参数。".to_string())?
                .to_string();
            ensure_ready()?;
            with_slot(|slot| {
                let report =
                    crate::sync_v5_ai::delete_ai_project(&mut slot.engine, &project_id)?;
                if report.get("deleted").and_then(Value::as_u64).unwrap_or(0) > 0 {
                    slot.engine
                        .tick(now_ms())
                        .map_err(|error| format!("发送 AI 项目删除任务失败：{error}"))?;
                }
                Ok(report)
            })
        }
        "v5_ai_read_chapter" => {
            let project_id = request
                .get("project_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 project_id 参数。".to_string())?
                .to_string();
            let chapter_no = request
                .get("chapter_no")
                .and_then(Value::as_i64)
                .ok_or_else(|| "缺少 chapter_no 参数。".to_string())?;
            ensure_ready()?;
            with_slot(|slot| {
                crate::sync_v5_ai::read_ai_chapter(&mut slot.engine, &project_id, chapter_no)
            })
        }
        "v5_library_works" => {
            let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
            crate::sync_v5_read::library_works(&data_dir)
        }
        "v5_revisions" => {
            let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
            crate::sync_v5_read::revisions(&data_dir)
        }
        "v5_audio_revision" => {
            let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
            crate::sync_v5_read::audio_revision(&data_dir)
        }
        "v5_library_revision" => {
            let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
            crate::sync_v5_read::library_revision(&data_dir)
        }
        "v5_video_revision" => {
            let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
            crate::sync_v5_read::video_revision(&data_dir)
        }
        "v5_ai_revision" => {
            let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
            crate::sync_v5_read::ai_revision(&data_dir)
        }
        "v5_library_work_detail" => {
            let work_id = request
                .get("work_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 work_id 参数。".to_string())?;
            let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
            crate::sync_v5_read::library_work_detail(&data_dir, work_id)
        }
        "v5_audio_library" => {
            let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
            crate::sync_v5_read::audio_library(&data_dir)
        }
        "v5_audio_album" => {
            let album_id = request
                .get("album_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 album_id 参数。".to_string())?;
            let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
            crate::sync_v5_read::audio_album(&data_dir, album_id)
        }
        "v5_audio_tracks" => {
            let include_lyrics = request
                .get("include_lyrics")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
            crate::sync_v5_read::audio_tracks(&data_dir, include_lyrics)
        }
        "v5_audio_lyrics" => {
            let track_id = request.get("track_id").and_then(Value::as_str);
            let album_id = request.get("album_id").and_then(Value::as_str);
            let track_index = request
                .get("track_index")
                .and_then(Value::as_u64)
                .map(|value| value as usize);
            let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
            crate::sync_v5_read::audio_lyrics(&data_dir, track_id, album_id, track_index)
        }
        "v5_audio_import_local" => {
            let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
            crate::sync_v5_audio_local::import_local_audio(&data_dir, request)
        }
        "v5_audio_delete_local" => {
            let track_id = request
                .get("track_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 track_id 参数。".to_string())?;
            let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
            crate::sync_v5_audio_local::delete_local_audio(&data_dir, track_id)
        }
        "v5_audio_cover" => {
            let album_id = request
                .get("album_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 album_id 参数。".to_string())?;
            let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
            crate::sync_v5_audio_local::audio_cover(&data_dir, album_id)
        }
        "v5_video_list" => {
            let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
            crate::sync_v5_read::video_list(&data_dir)
        }
        "v5_video_progress_set" => {
            let key = request
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 key 参数。".to_string())?;
            let position_ms = request
                .get("position_ms")
                .and_then(Value::as_i64)
                .map(|value| value.max(0))
                .unwrap_or(0);
            let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
            crate::sync_v5_video_local::set_progress(&data_dir, key, position_ms)
        }
        "v5_video_play_started" => {
            let key = request
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 key 参数。".to_string())?;
            let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
            crate::sync_v5_video_local::play_started(&data_dir, key)
        }
        "v5_video_set_flags" => {
            let key = request
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 key 参数。".to_string())?;
            let pinned = request.get("pinned").and_then(Value::as_bool);
            let hidden = request.get("hidden").and_then(Value::as_bool);
            let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
            crate::sync_v5_video_local::set_flags(&data_dir, key, pinned, hidden)
        }
        "v5_ai_list" => {
            let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
            crate::sync_v5_read::ai_list(&data_dir)
        }
        "v5_ai_fetch" => {
            let project_id = request
                .get("project_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 project_id 参数。".to_string())?;
            let (_, data_dir) = crate::telegram::v5_client_and_data_dir()?;
            crate::sync_v5_read::ai_fetch(&data_dir, project_id)
        }
        other => Err(format!("未知 v5 action：{other}")),
    }
}
