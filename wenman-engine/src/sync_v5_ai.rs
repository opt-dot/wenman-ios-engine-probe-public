//! 真实 AI 创作项目 <-> v5 ai 域的对账桥。
//!
//! AI 项目目前保存在前端 localStorage（项目元数据 + chapters 数组）。
//! 前端通过 Tauri 命令把项目快照交给本模块，拆成 `p-<project_id>` 和
//! `ch-<chapter_id>` 两类 v5 ai 实体；拉取时再还原成项目/章节数组。
//!
//! 墓碑语义（2026-12-25 审计修复）：
//! - `push` 跳过 engine 里已 tombstone 的 key；项目已 tombstone 时连它的章节一起跳过，
//!   否则会把“已删项目”的章节重新塞回 engine（孤儿章节）；
//! - `pull` 原样返回 tombstones，供前端把已删项目/章节从 localStorage 清掉；
//!   同时过滤掉父项目不存在/已 tombstone 的孤儿章节；
//! - `delete_ai_project` 同时提交 project.delete + chapter.delete；
//! - 所有写操作只在 `submit_local_change` 成功后才算完成（失败由命令返回 Err 给前端处理）。

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use wenman_sync_v5::model::TaskDraft;
use wenman_sync_v5::{SyncEngine, Transport};

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    format!("{:x}", hasher.finalize())
}

fn hash_fields(fields: &Value) -> String {
    sha256_hex(
        serde_json::to_string(fields)
            .unwrap_or_default()
            .as_bytes(),
    )
}

fn is_test_key(key: &str) -> bool {
    key.starts_with("v5-test") || key.starts_with("v5all-")
}

fn project_key(id: &str) -> String {
    format!("p-{id}")
}

fn chapter_key(id: &str) -> String {
    format!("ch-{id}")
}

struct AiPushReport {
    submitted: usize,
    equal: usize,
    project_count: usize,
    chapter_count: usize,
}

fn parse_local_entities(
    projects: &Value,
) -> (
    BTreeSet<String>,
    BTreeSet<String>,
    HashMap<String, Value>,
    BTreeMap<String, String>,
) {
    let mut project_ids = BTreeSet::new();
    let mut chapter_ids = BTreeSet::new();
    let mut entities = HashMap::new();
    // `ch-<id>` -> 所属 `p-<id>`；用于跳过“父项目已 tombstone”的章节推送/删除。
    let mut deleted_chapters: BTreeMap<String, String> = BTreeMap::new();
    let Some(array) = projects.as_array() else {
        return (project_ids, chapter_ids, entities, deleted_chapters);
    };
    for project in array {
        let Some(id) = project
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let key = project_key(id);
        let mut meta = project.clone();
        if let Some(object) = meta.as_object_mut() {
            object.remove("chapters");
        }
        let fields = json!({
            "kind": "project",
            "project": meta,
        });
        entities.insert(key.clone(), fields);
        project_ids.insert(key.clone());
        if let Some(chapters) = project.get("chapters").and_then(Value::as_array) {
            for chapter in chapters {
                let Some(chapter_id) = chapter
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                else {
                    continue;
                };
                let chapter_entity_key = chapter_key(chapter_id);
                let fields = json!({
                    "kind": "chapter",
                    "project": key,
                    "chapter": chapter,
                });
                entities.insert(chapter_entity_key.clone(), fields);
                chapter_ids.insert(chapter_entity_key);
            }
        }
        if let Some(tombstones) = project.get("deletedChapters").and_then(Value::as_array) {
            for tombstone in tombstones {
                let chapter_id = tombstone
                    .as_str()
                    .or_else(|| tombstone.get("id").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|id| !id.is_empty());
                if let Some(chapter_id) = chapter_id {
                    let chapter_entity_key = chapter_key(chapter_id);
                    // 本地 chapters 里还在的章节以“存在”为准，不当作 tombstone。
                    if !entities.contains_key(&chapter_entity_key) {
                        deleted_chapters.insert(chapter_entity_key, key.clone());
                    }
                }
            }
        }
    }
    (project_ids, chapter_ids, entities, deleted_chapters)
}

fn parse_engine_state(
    engine: &mut SyncEngine<impl Transport>,
) -> Result<(HashMap<String, Value>, HashSet<String>), String> {
    let state = engine
        .export_domain_state("ai")
        .map_err(|error| format!("导出 v5 ai 状态失败：{error}"))?;
    let mut tombstones = HashSet::new();
    if let Some(array) = state.get("tombstones").and_then(Value::as_array) {
        for item in array {
            if let Some(key) = item.get("key").and_then(Value::as_str) {
                if !is_test_key(key) {
                    tombstones.insert(key.to_string());
                }
            }
        }
    }
    let mut entities = HashMap::new();
    if let Some(array) = state.get("entities").and_then(Value::as_array) {
        for item in array {
            let Some(key) = item.get("key").and_then(Value::as_str) else {
                continue;
            };
            if is_test_key(key) || tombstones.contains(key) {
                // 墓碑优先：即使快照里同时有实体，也按已删除处理。
                continue;
            }
            let mut data = item
                .get("data")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            data.remove("resources");
            entities.insert(key.to_string(), Value::Object(data));
        }
    }
    Ok((entities, tombstones))
}

fn project_is_tombstoned(key: &str, tombstones: &HashSet<String>) -> bool {
    key.starts_with("p-") && tombstones.contains(key)
}

/// 把前端项目快照和 v5 ai 域比较；本地新增/变化提交为 v5 任务。
pub fn push_ai_projects<T: Transport>(
    engine: &mut SyncEngine<T>,
    projects: &Value,
) -> Result<Value, String> {
    let (project_ids, chapter_ids, local, deleted_chapters) = parse_local_entities(projects);
    let (engine_entities, engine_tombstones) = parse_engine_state(engine)?;
    let mut report = AiPushReport {
        submitted: 0,
        equal: 0,
        project_count: project_ids.len(),
        chapter_count: chapter_ids.len(),
    };
    let mut drafts = Vec::new();
    for (key, fields) in &local {
        if engine_tombstones.contains(key) {
            // 其他设备已删除该项目/章节；不要用本机旧快照把它复活，
            // 也不要把针对 tombstone 的 put 塞进批次导致整批失败。
            continue;
        }
        if key.starts_with("ch-") {
            // 父项目已删除：章节本身即使没墓碑，也不能单独复活成孤儿章节。
            if let Some(parent) = fields.get("project").and_then(Value::as_str) {
                if project_is_tombstoned(parent, &engine_tombstones) {
                    continue;
                }
            }
        }
        match engine_entities.get(key) {
            Some(engine_fields) if hash_fields(engine_fields) == hash_fields(fields) => {
                report.equal += 1;
            }
            _ => {
                let op = if key.starts_with("ch-") {
                    "chapter.put"
                } else {
                    "project.put"
                };
                drafts.push(TaskDraft {
                    key: key.clone(),
                    op: op.to_string(),
                    fields: fields.clone(),
                    resources: Vec::new(),
                });
                report.submitted += 1;
            }
        }
    }
    for (key, parent) in &deleted_chapters {
        if local.contains_key(key) {
            continue;
        }
        if engine_tombstones.contains(key) {
            // 已经有墓碑，不重复提交（重复 delete 会把整批变成冲突/失败）。
            continue;
        }
        if project_is_tombstoned(parent, &engine_tombstones) {
            // 父项目整体删除时，项目墓碑已经能覆盖这些章节。
            continue;
        }
        drafts.push(TaskDraft {
            key: key.clone(),
            op: "chapter.delete".to_string(),
            fields: Value::Object(Default::default()),
            resources: Vec::new(),
        });
        report.submitted += 1;
    }
    if !drafts.is_empty() {
        engine
            .submit_local_change("ai", drafts)
            .map_err(|error| format!("提交本地 AI 项目到 v5 失败：{error}"))?;
    }
    Ok(json!({
        "submitted": report.submitted,
        "equal": report.equal,
        "project_count": report.project_count,
        "chapter_count": report.chapter_count,
    }))
}

/// 从 v5 ai 域导出真实项目和章节，供前端回填 localStorage。
///
/// - 保留 `tombstones` 列表（删除语义，前端据此清理本地缓存）；
/// - 父项目不存在/已 tombstone 的孤儿章节不返回；
/// - 章节按 `no` 排序后挂回项目。
pub fn pull_ai_projects<T: Transport>(engine: &mut SyncEngine<T>) -> Result<Value, String> {
    let (entities, tombstones) = parse_engine_state(engine)?;
    let mut raw_projects: HashMap<String, Value> = HashMap::new();
    let mut project_order = Vec::new();
    for (key, fields) in &entities {
        let kind = fields.get("kind").and_then(Value::as_str).unwrap_or("");
        let is_project = kind == "project" || (kind.is_empty() && key.starts_with("p-"));
        if !is_project {
            continue;
        }
        let Some(project) = fields.get("project").cloned() else {
            continue;
        };
        raw_projects.insert(key.clone(), project);
        project_order.push(key.clone());
    }
    let mut project_chapters: HashMap<String, Vec<Value>> = HashMap::new();
    let mut chapters = Vec::new();
    for (key, fields) in &entities {
        let kind = fields.get("kind").and_then(Value::as_str).unwrap_or("");
        let is_chapter = kind == "chapter" || (kind.is_empty() && key.starts_with("ch-"));
        if !is_chapter {
            continue;
        }
        let Some(chapter) = fields.get("chapter").cloned() else {
            continue;
        };
        let parent = fields
            .get("project")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        // 孤儿章节（父项目不存在或已 tombstone）不返回，避免前端把删除的项目重新拼出来。
        if !raw_projects.contains_key(&parent) {
            continue;
        }
        project_chapters
            .entry(parent)
            .or_default()
            .push(chapter.clone());
        chapters.push(chapter);
    }
    project_order.sort();
    let mut projects = Vec::new();
    for key in project_order {
        if let Some(mut project) = raw_projects.remove(&key) {
            let mut project_chapter_list = project_chapters.remove(&key).unwrap_or_default();
            project_chapter_list.sort_by_key(|chapter| {
                chapter.get("no").and_then(Value::as_i64).unwrap_or(0)
            });
            if let Some(object) = project.as_object_mut() {
                object.insert("chapters".to_string(), Value::Array(project_chapter_list));
            }
            projects.push(project);
        }
    }
    Ok(json!({
        "projects": projects,
        "chapters": chapters,
        "tombstones": tombstones.into_iter().map(|key| json!({ "key": key })).collect::<Vec<_>>(),
        "project_count": projects.len(),
        "chapter_count": chapters.len(),
    }))
}

/// 按项目 id + 章号读取真实章节正文（桌面端 v5 项目的阅读器用）。
pub fn read_ai_chapter<T: Transport>(
    engine: &mut SyncEngine<T>,
    project_id: &str,
    chapter_no: i64,
) -> Result<Value, String> {
    let project_key = project_key(project_id);
    let (entities, tombstones) = parse_engine_state(engine)?;
    if tombstones.contains(&project_key) || !entities.contains_key(&project_key) {
        return Err(format!("v5 里没有项目 {project_id}"));
    }
    for fields in entities.values() {
        if fields.get("project").and_then(Value::as_str) != Some(project_key.as_str()) {
            continue;
        }
        let Some(chapter) = fields.get("chapter") else {
            continue;
        };
        if chapter.get("no").and_then(Value::as_i64) == Some(chapter_no) {
            return Ok(chapter.clone());
        }
    }
    Err(format!(
        "v5 里没有项目 {project_id} 的第 {chapter_no} 章"
    ))
}

/// 明确删除一个项目及其章节（用户在前端点击删除时调用）。
pub fn delete_ai_project<T: Transport>(
    engine: &mut SyncEngine<T>,
    project_id: &str,
) -> Result<Value, String> {
    let project_key = project_key(project_id);
    let (entities, tombstones) = parse_engine_state(engine)?;
    let mut drafts = Vec::new();
    if !tombstones.contains(&project_key) {
        drafts.push(TaskDraft {
            key: project_key.clone(),
            op: "project.delete".to_string(),
            fields: Value::Object(Default::default()),
            resources: Vec::new(),
        });
    }
    for (key, fields) in &entities {
        if fields.get("project").and_then(Value::as_str) == Some(project_key.as_str()) {
            if !tombstones.contains(key) {
                drafts.push(TaskDraft {
                    key: key.clone(),
                    op: "chapter.delete".to_string(),
                    fields: Value::Object(Default::default()),
                    resources: Vec::new(),
                });
            }
        }
    }
    let deleted = drafts.len();
    if !drafts.is_empty() {
        engine
            .submit_local_change("ai", drafts)
            .map_err(|error| format!("提交 AI 项目删除到 v5 失败：{error}"))?;
    }
    Ok(json!({ "deleted": deleted }))
}

// ===================== v5.1：SQLite 业务真源 <-> v5 ai 域 =====================
//
// 与旧 `push_ai_projects` 的区别：
//   · 数据源不再是前端传进来的 localStorage 快照，而是本机 `wenman.db` 的 AI 业务表；
//   · 一次调用完成 **pull（合入远端）→ 处理 pending 删除 → push（提交本地）**，
//     顺序保证"先拉后推"，不会拿旧快照覆盖远端新变更；
//   · 冲突按 `updated_at` 合并：远端更新则落 SQLite；本地更新则保留并在推送上提交；
//     时间戳相同但内容不同 → 本地保留并 bump `updated_at`（新 rev）重提，远端下次收敛；
//   · 删除 remove-wins：远端 tombstone 直接删本地行并写本地墓碑；本机 pending 删除先提交，
//     失败保留队列（下次重试），成功才清队列；墓碑/删除章节不会从旧快照复活；
//   · 章节正文只存 `ai_chapters` / v5 chapter 实体；project 实体 fields 里不带 chapters 正文。

fn chapter_updated_at(chapter: &Value) -> i64 {
    let updated = crate::ai::value_i64(chapter, "updatedAt");
    if updated > 0 {
        updated
    } else {
        crate::ai::value_i64(chapter, "createdAt")
    }
}

fn project_updated_at(project: &Value) -> i64 {
    crate::ai::value_i64(project, "updatedAt")
}

fn tombstone_map(project: &Value) -> BTreeMap<String, i64> {
    let mut map = BTreeMap::new();
    if let Some(array) =
        crate::ai::normalize_tombstones_value(project.get("deletedChapters")).as_array()
    {
        for entry in array {
            let id = entry
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let at = entry.get("at").and_then(Value::as_i64).unwrap_or(0);
            if !id.is_empty() && at > 0 {
                map.insert(id, at);
            }
        }
    }
    map
}

fn set_project_tombstones(project: &mut Value, tombstones: &BTreeMap<String, i64>) {
    let array: Vec<Value> = tombstones
        .iter()
        .map(|(id, at)| json!({ "id": id, "at": at }))
        .collect();
    if let Some(object) = project.as_object_mut() {
        object.insert("deletedChapters".to_string(), Value::Array(array));
    }
}

fn project_chapters(project: &Value) -> Vec<Value> {
    project
        .get("chapters")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn set_project_chapters(project: &mut Value, mut chapters: Vec<Value>) {
    chapters.sort_by_key(|chapter| {
        (
            crate::ai::value_i64(chapter, "no"),
            crate::ai::value_str(chapter, "id"),
        )
    });
    if let Some(object) = project.as_object_mut() {
        object.insert("chapters".to_string(), Value::Array(chapters));
    }
}

/// 本机 pending / 本地墓碑先作用于 SQLite（删除意图优先于远端旧实体）。
fn normalize_local_deletions(
    conn: &rusqlite::Connection,
    local_projects: &mut BTreeMap<String, Value>,
    engine_tombstones: &HashSet<String>,
    local_tombstones: &mut HashMap<String, i64>,
    pending: &[crate::ai::PendingDelete],
    now: i64,
) -> Result<(), String> {
    let pending_project_ids: BTreeSet<String> = pending
        .iter()
        .filter(|entry| entry.kind == "project")
        .map(|entry| entry.id.clone())
        .collect();
    let pending_chapter_ids: BTreeSet<String> = pending
        .iter()
        .filter(|entry| entry.kind == "chapter")
        .map(|entry| entry.id.clone())
        .collect();
    for project_id in &pending_project_ids {
        crate::ai::delete_project_rows(conn, project_id)?;
        local_projects.remove(project_id);
        let key = format!("p-{project_id}");
        crate::ai::save_tombstone(conn, &key, now)?;
        local_tombstones.insert(key, now);
    }
    // 远端 project tombstone 的章节清理在下面单独处理；这里先把本地行里已 tombstone 的章节删掉。
    let extra_chapter_tombstones: Vec<(String, String)> = local_projects
        .iter()
        .flat_map(|(project_id, project)| {
            project_chapters(project)
                .into_iter()
                .filter_map(|chapter| {
                    let chapter_id = crate::ai::value_str(&chapter, "id");
                    if chapter_id.is_empty() {
                        return None;
                    }
                    let key = format!("ch-{chapter_id}");
                    if pending_chapter_ids.contains(&chapter_id)
                        || local_tombstones.contains_key(&key)
                        || engine_tombstones.contains(&key)
                    {
                        Some((project_id.clone(), chapter_id))
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
        })
        .collect();
    for (project_id, chapter_id) in extra_chapter_tombstones {
        let Some(project) = local_projects.get_mut(&project_id) else {
            continue;
        };
        let chapters: Vec<Value> = project_chapters(project)
            .into_iter()
            .filter(|chapter| crate::ai::value_str(chapter, "id") != chapter_id)
            .collect();
        set_project_chapters(project, chapters);
        let mut tombstones = tombstone_map(project);
        let previous = tombstones.get(&chapter_id).copied().unwrap_or(0);
        if now > previous {
            tombstones.insert(chapter_id.clone(), now);
        }
        set_project_tombstones(project, &tombstones);
        crate::ai::write_project_raw(conn, project, now)?;
    }
    // pending 章节即使本机行已经不在，也要在所属项目的 deletedChapters 里留下墓碑。
    for entry in pending.iter().filter(|entry| entry.kind == "chapter") {
        if entry.project_id.is_empty() {
            continue;
        }
        let Some(project) = local_projects.get_mut(&entry.project_id) else {
            continue;
        };
        let mut tombstones = tombstone_map(project);
        let previous = tombstones.get(&entry.id).copied().unwrap_or(0);
        if entry.at > previous || tombstones.get(&entry.id).is_none() {
            tombstones.insert(entry.id.clone(), entry.at.max(now));
        }
        set_project_tombstones(project, &tombstones);
        crate::ai::write_project_raw(conn, project, now)?;
    }
    Ok(())
}

/// SQLite 真源 <-> v5 ai 域的一次完整对账（pull 合并 → pending 删除 → push）。
pub fn sync_from_store<T: Transport>(
    engine: &mut SyncEngine<T>,
    conn: &rusqlite::Connection,
    now: i64,
) -> Result<Value, String> {
    crate::ai::ensure_ai_schema(conn)?;
    let (engine_entities, engine_tombstones) = parse_engine_state(engine)?;
    let mut local_tombstones = crate::ai::load_tombstones(conn)?;
    let mut pending = crate::ai::load_pending_deletes(conn)?;
    let pending_before = pending.len();
    let mut conflicts = 0usize;
    let mut merged_remote = 0usize;

    let mut local_projects: BTreeMap<String, Value> = crate::ai::load_all_projects(conn)?
        .into_iter()
        .filter_map(|project| {
            let id = crate::ai::value_str(&project, "id");
            (!id.is_empty()).then_some((id, project))
        })
        .collect();
    normalize_local_deletions(
        conn,
        &mut local_projects,
        &engine_tombstones,
        &mut local_tombstones,
        &pending,
        now,
    )?;

    // ---------- 1) 远端 tombstone：remove-wins ----------
    let mut deleted_projects: BTreeSet<String> = BTreeSet::new();
    let mut deleted_chapters: BTreeSet<String> = BTreeSet::new();
    for key in &engine_tombstones {
        if let Some(id) = key.strip_prefix("p-") {
            deleted_projects.insert(id.to_string());
        } else if let Some(id) = key.strip_prefix("ch-") {
            deleted_chapters.insert(id.to_string());
        }
    }
    for project_id in &deleted_projects {
        if local_projects.remove(project_id).is_some() {
            merged_remote += 1;
        }
        crate::ai::delete_project_rows(conn, project_id)?;
        crate::ai::save_tombstone(conn, &format!("p-{project_id}"), now)?;
        local_tombstones.insert(format!("p-{project_id}"), now);
        crate::ai::clear_pending_for_project(conn, project_id)?;
    }
    pending.retain(|entry| {
        !(entry.kind == "project" && deleted_projects.contains(&entry.id))
            && !(entry.kind == "chapter" && deleted_projects.contains(&entry.project_id))
    });
    for chapter_id in &deleted_chapters {
        let key = format!("ch-{chapter_id}");
        let mut parent: Option<String> = None;
        for (project_id, project) in local_projects.iter_mut() {
            let chapters = project_chapters(project);
            if chapters
                .iter()
                .any(|chapter| crate::ai::value_str(chapter, "id") == *chapter_id)
            {
                parent = Some(project_id.clone());
                let kept: Vec<Value> = chapters
                    .into_iter()
                    .filter(|chapter| crate::ai::value_str(chapter, "id") != *chapter_id)
                    .collect();
                set_project_chapters(project, kept);
                let mut tombstones = tombstone_map(project);
                let previous = tombstones.get(chapter_id).copied().unwrap_or(0);
                if now > previous {
                    tombstones.insert(chapter_id.clone(), now);
                }
                set_project_tombstones(project, &tombstones);
                break;
            }
        }
        if let Some(project_id) = &parent {
            if let Some(project) = local_projects.get(project_id) {
                crate::ai::write_project_raw(conn, project, now)?;
            }
            merged_remote += 1;
        }
        crate::ai::save_tombstone(conn, &key, now)?;
        local_tombstones.insert(key, now);
        crate::ai::clear_pending_chapter_by_id(conn, chapter_id)?;
        pending.retain(|entry| !(entry.kind == "chapter" && entry.id == *chapter_id));
    }

    // ---------- 2) 远端实体合并进 SQLite（按 updated_at；相等冲突本地保留并 bump 新 rev） ----------
    let mut remote_projects: BTreeMap<String, Value> = BTreeMap::new();
    let mut remote_chapters: HashMap<String, Vec<Value>> = HashMap::new();
    for (key, fields) in &engine_entities {
        let kind = fields.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind == "project" || (kind.is_empty() && key.starts_with("p-")) {
            let project = fields.get("project").cloned().unwrap_or(Value::Null);
            let project_id = key
                .strip_prefix("p-")
                .map(str::to_string)
                .or_else(|| project.get("id").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_default();
            if !project_id.is_empty() && !is_test_key(key) {
                remote_projects.insert(project_id, project);
            }
        } else if kind == "chapter" || (kind.is_empty() && key.starts_with("ch-")) {
            let chapter = fields.get("chapter").cloned().unwrap_or(Value::Null);
            let parent = fields
                .get("project")
                .and_then(Value::as_str)
                .unwrap_or("")
                .strip_prefix("p-")
                .unwrap_or("")
                .to_string();
            if !parent.is_empty() && !is_test_key(key) {
                remote_chapters.entry(parent).or_default().push(chapter);
            }
        }
    }

    for (project_id, remote_meta) in remote_projects {
        if engine_tombstones.contains(&format!("p-{project_id}")) {
            continue;
        }
        let project_key = format!("p-{project_id}");
        if local_tombstones.contains_key(&project_key) {
            // 本机已删除但引擎还有旧实体：补 pending 删除让远端收敛，绝不把项目合并回来。
            if !pending
                .iter()
                .any(|entry| entry.kind == "project" && entry.id == project_id)
            {
                let title = crate::ai::value_str(&remote_meta, "title");
                crate::ai::upsert_pending_delete(conn, "project", &project_id, "", &title, now)?;
                pending.push(crate::ai::PendingDelete {
                    kind: "project".to_string(),
                    id: project_id.clone(),
                    project_id: String::new(),
                    title,
                    at: now,
                });
            }
            continue;
        }
        let remote_project_updated = project_updated_at(&remote_meta);
        let remote_deleted_map = tombstone_map(&remote_meta);
        let mut project_local_tombstones: BTreeMap<String, i64> = BTreeMap::new();
        let mut remote_chapter_list: Vec<Value> = Vec::new();
        for mut chapter in remote_chapters.remove(&project_id).unwrap_or_default() {
            let chapter_id = crate::ai::value_str(&chapter, "id");
            if chapter_id.is_empty() {
                continue;
            }
            let key = format!("ch-{chapter_id}");
            if local_tombstones.contains_key(&key)
                || remote_deleted_map.contains_key(&chapter_id)
            {
                if let Some(at) = local_tombstones.get(&key).copied() {
                    let previous = project_local_tombstones.get(&chapter_id).copied().unwrap_or(0);
                    if at > previous {
                        project_local_tombstones.insert(chapter_id.clone(), at);
                    }
                }
                // 本机/远端墓碑优先：不合并这一章；若引擎还有实体，补 pending 删除。
                if let Some(object) = chapter.as_object_mut() {
                    object.insert("id".to_string(), json!(chapter_id));
                }
                if !pending
                    .iter()
                    .any(|entry| entry.kind == "chapter" && entry.id == chapter_id)
                {
                    crate::ai::upsert_pending_delete(
                        conn,
                        "chapter",
                        &chapter_id,
                        &project_id,
                        "",
                        local_tombstones
                            .get(&key)
                            .copied()
                            .unwrap_or(now),
                    )?;
                    pending.push(crate::ai::PendingDelete {
                        kind: "chapter".to_string(),
                        id: chapter_id.clone(),
                        project_id: project_id.clone(),
                        title: String::new(),
                        at: local_tombstones.get(&key).copied().unwrap_or(now),
                    });
                }
                continue;
            }
            if chapter_updated_at(&chapter) <= 0 {
                // 旧客户端/旧数据可能只带 createdAt。绝不能各设备各自用
                // 本地 now 补成不同时间——这会让章节实体在设备间反复
                // 冲突，也会让 iOS 按时间派生的合成消息号来回变化。
                let created_at = crate::ai::value_i64(&chapter, "createdAt");
                let fallback = if created_at > 0 {
                    created_at
                } else if remote_project_updated > 0 {
                    remote_project_updated
                } else {
                    now
                };
                if let Some(object) = chapter.as_object_mut() {
                    object.insert(
                        "updatedAt".to_string(),
                        json!(fallback),
                    );
                }
            }
            remote_chapter_list.push(chapter);
        }

        match local_projects.remove(&project_id) {
            None => {
                // 本地没有：直接落库（保留远端墓碑并集）。
                let mut project = remote_meta.clone();
                let remote_updated_at = crate::ai::value_i64(&project, "updatedAt");
                let remote_created_at = crate::ai::value_i64(&project, "createdAt");
                if let Some(object) = project.as_object_mut() {
                    object.insert("id".to_string(), json!(project_id));
                    if remote_updated_at <= 0 {
                        object.insert("updatedAt".to_string(), json!(now));
                    }
                    if remote_created_at <= 0 {
                        object.insert("createdAt".to_string(), json!(now));
                    }
                }
                set_project_chapters(&mut project, remote_chapter_list);
                let mut tombstones = remote_deleted_map.clone();
                for (chapter_id, at) in &project_local_tombstones {
                    let previous = tombstones.get(chapter_id).copied().unwrap_or(0);
                    if *at > previous {
                        tombstones.insert(chapter_id.clone(), *at);
                    }
                }
                set_project_tombstones(&mut project, &tombstones);
                let saved = crate::ai::write_project_raw(conn, &project, now)?;
                local_projects.insert(project_id, saved);
                merged_remote += 1;
            }
            Some(mut local) => {
                let local_updated = project_updated_at(&local);
                let mut local_chapter_list = project_chapters(&local);
                let mut local_chapter_map: BTreeMap<String, Value> = local_chapter_list
                    .drain(..)
                    .filter_map(|chapter| {
                        let id = crate::ai::value_str(&chapter, "id");
                        (!id.is_empty()).then_some((id, chapter))
                    })
                    .collect();
                let mut changed = false;
                for remote_chapter in remote_chapter_list {
                    let chapter_id = crate::ai::value_str(&remote_chapter, "id");
                    let remote_updated = chapter_updated_at(&remote_chapter);
                    match local_chapter_map.get_mut(&chapter_id) {
                        None => {
                            local_chapter_map.insert(chapter_id, remote_chapter);
                            changed = true;
                            merged_remote += 1;
                        }
                        Some(local_chapter) => {
                            let local_chapter_updated = chapter_updated_at(local_chapter);
                            if remote_updated > local_chapter_updated {
                                *local_chapter = remote_chapter;
                                changed = true;
                                merged_remote += 1;
                            } else if remote_updated == local_chapter_updated
                                && crate::ai::canonical_chapter(local_chapter)
                                    != crate::ai::canonical_chapter(&remote_chapter)
                            {
                                // 同一时间戳但内容不同：本地保留并 bump 章节 updated_at（新 rev 重提）。
                                let bumped = now.max(local_chapter_updated.saturating_add(1));
                                if let Some(object) = local_chapter.as_object_mut() {
                                    object.insert("updatedAt".to_string(), json!(bumped));
                                }
                                conflicts += 1;
                                changed = true;
                            }
                        }
                    }
                }
                let mut merged_tombstones = tombstone_map(&local);
                for (id, at) in &remote_deleted_map {
                    let previous = merged_tombstones.get(id).copied().unwrap_or(0);
                    if *at > previous {
                        merged_tombstones.insert(id.clone(), *at);
                    }
                }
                for (id, at) in &project_local_tombstones {
                    let previous = merged_tombstones.get(id).copied().unwrap_or(0);
                    if *at > previous {
                        merged_tombstones.insert(id.clone(), *at);
                    }
                }
                let chapters: Vec<Value> = local_chapter_map.into_values().collect();

                if remote_project_updated > local_updated {
                    // 远端项目更新：元数据跟远端；本机更新的章节/墓碑保留。
                    let mut merged = remote_meta.clone();
                    if let Some(object) = merged.as_object_mut() {
                        object.insert("id".to_string(), json!(project_id));
                        let local_messages = local
                            .get("messages")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        let remote_messages = remote_meta
                            .get("messages")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        if remote_messages.is_empty() && !local_messages.is_empty() {
                            object.insert("messages".to_string(), Value::Array(local_messages));
                        }
                        let created = {
                            let local_created = crate::ai::value_i64(&local, "createdAt");
                            if local_created > 0 {
                                local_created
                            } else {
                                crate::ai::value_i64(&remote_meta, "createdAt").max(now)
                            }
                        };
                        object.insert("createdAt".to_string(), json!(created));
                    }
                    set_project_chapters(&mut merged, chapters);
                    set_project_tombstones(&mut merged, &merged_tombstones);
                    let saved = crate::ai::write_project_raw(conn, &merged, now)?;
                    local_projects.insert(project_id, saved);
                    merged_remote += 1;
                } else {
                    // 本地项目不旧于远端：保留本地元数据；合并远端墓碑与章节结果。
                    let mut merged = local.clone();
                    let meta_differs = crate::ai::canonical_project_meta(&local)
                        != crate::ai::canonical_project_meta(&remote_meta);
                    if remote_project_updated == local_updated && meta_differs {
                        // 冲突：本地保留 + bump updated_at（新 rev 重提）。
                        let bumped = now.max(local_updated.saturating_add(1));
                        if let Some(object) = merged.as_object_mut() {
                            object.insert("updatedAt".to_string(), json!(bumped));
                        }
                        conflicts += 1;
                        changed = true;
                    }
                    set_project_chapters(&mut merged, chapters);
                    set_project_tombstones(&mut merged, &merged_tombstones);
                    let saved = crate::ai::write_project_raw(conn, &merged, now)?;
                    local_projects.insert(project_id, saved);
                    if changed {
                        merged_remote += 1;
                    }
                }
            }
        }
    }

    // ---------- 3) 提交 pending 删除（失败返回 Err，队列保留，下次同步重试） ----------
    let mut delete_drafts: Vec<TaskDraft> = Vec::new();
    let mut delete_keys: BTreeSet<String> = BTreeSet::new();
    let mut submitted_pending: Vec<crate::ai::PendingDelete> = Vec::new();
    for entry in &pending {
        match entry.kind.as_str() {
            "project" => {
                let key = format!("p-{}", entry.id);
                if !engine_tombstones.contains(&key) && delete_keys.insert(key.clone()) {
                    delete_drafts.push(TaskDraft {
                        key: key.clone(),
                        op: "project.delete".to_string(),
                        fields: Value::Object(Default::default()),
                        resources: Vec::new(),
                    });
                    for (entity_key, fields) in &engine_entities {
                        if fields.get("project").and_then(Value::as_str) == Some(key.as_str()) {
                            let chapter_key = entity_key.clone();
                            if !engine_tombstones.contains(&chapter_key)
                                && delete_keys.insert(chapter_key.clone())
                            {
                                delete_drafts.push(TaskDraft {
                                    key: chapter_key,
                                    op: "chapter.delete".to_string(),
                                    fields: Value::Object(Default::default()),
                                    resources: Vec::new(),
                                });
                            }
                        }
                    }
                }
                submitted_pending.push(entry.clone());
            }
            "chapter" => {
                let key = format!("ch-{}", entry.id);
                if !engine_tombstones.contains(&key) && delete_keys.insert(key.clone()) {
                    delete_drafts.push(TaskDraft {
                        key: key.clone(),
                        op: "chapter.delete".to_string(),
                        fields: Value::Object(Default::default()),
                        resources: Vec::new(),
                    });
                }
                submitted_pending.push(entry.clone());
            }
            _ => {}
        }
    }
    let deleted_count = delete_drafts.len();
    if !delete_drafts.is_empty() {
        engine
            .submit_local_change("ai", delete_drafts)
            .map_err(|error| format!("提交 AI 删除任务失败：{error}"))?;
    }
    for entry in &submitted_pending {
        crate::ai::clear_pending_delete(conn, &entry.kind, &entry.id, &entry.project_id)?;
        let key = if entry.kind == "project" {
            format!("p-{}", entry.id)
        } else {
            format!("ch-{}", entry.id)
        };
        crate::ai::save_tombstone(conn, &key, now)?;
        local_tombstones.insert(key, now);
    }
    // 删除已在引擎侧立即 apply；重新导出引擎状态再比较，避免把刚删的 key 又当成本地缺失来 put。
    let (engine_entities, engine_tombstones) = parse_engine_state(engine)?;

    // ---------- 4) 把 SQLite 里本机新增/变化提交给 v5（章节正文不进 project fields） ----------
    let mut push_projects: BTreeMap<String, Value> = BTreeMap::new();
    for (id, project) in &local_projects {
        let mut value = project.clone();
        if let Some(object) = value.as_object_mut() {
            // rev 是本地业务库的版本计数，不作为 v5 实体字段（v5 自己维护 task/entity rev）。
            object.remove("rev");
        }
        push_projects.insert(id.clone(), value);
    }
    let local_value = Value::Array(push_projects.into_values().collect());
    let (_project_ids, _chapter_ids, local_entities, local_deleted_chapters) =
        parse_local_entities(&local_value);
    let mut put_drafts: Vec<TaskDraft> = Vec::new();
    let mut submitted = 0usize;
    let mut equal = 0usize;
    for (key, fields) in &local_entities {
        if engine_tombstones.contains(key) {
            continue;
        }
        if key.starts_with("ch-") {
            if let Some(parent) = fields.get("project").and_then(Value::as_str) {
                if project_is_tombstoned(parent, &engine_tombstones) {
                    continue;
                }
            }
        }
        match engine_entities.get(key) {
            Some(engine_fields) if hash_fields(engine_fields) == hash_fields(fields) => {
                equal += 1;
            }
            _ => {
                let op = if key.starts_with("ch-") {
                    "chapter.put"
                } else {
                    "project.put"
                };
                put_drafts.push(TaskDraft {
                    key: key.clone(),
                    op: op.to_string(),
                    fields: fields.clone(),
                    resources: Vec::new(),
                });
                submitted += 1;
            }
        }
    }
    let mut pending_put_tombstones: Vec<String> = Vec::new();
    for (key, parent) in &local_deleted_chapters {
        if local_entities.contains_key(key)
            || engine_tombstones.contains(key)
            || project_is_tombstoned(parent, &engine_tombstones)
        {
            continue;
        }
        put_drafts.push(TaskDraft {
            key: key.clone(),
            op: "chapter.delete".to_string(),
            fields: Value::Object(Default::default()),
            resources: Vec::new(),
        });
        submitted += 1;
        pending_put_tombstones.push(key.clone());
    }
    if !put_drafts.is_empty() {
        engine
            .submit_local_change("ai", put_drafts)
            .map_err(|error| format!("提交本地 AI 项目到 v5 失败：{error}"))?;
    }
    for key in pending_put_tombstones {
        crate::ai::save_tombstone(conn, &key, now)?;
        local_tombstones.insert(key, now);
    }

    let projects = crate::ai::load_all_projects(conn)?;
    let chapter_total: usize = projects
        .iter()
        .map(|project| {
            project
                .get("chapters")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0)
        })
        .sum();
    let mut tombstone_keys: Vec<String> = local_tombstones.keys().cloned().collect();
    tombstone_keys.sort();
    let pending_after = crate::ai::load_pending_deletes(conn)?;
    Ok(json!({
        "projects": projects,
        "tombstones": tombstone_keys.iter().map(|key| json!({ "key": key })).collect::<Vec<_>>(),
        "pending_deletes": pending_after
            .iter()
            .map(|entry| json!({
                "kind": entry.kind,
                "id": entry.id,
                "projectId": entry.project_id,
                "title": entry.title,
                "at": entry.at,
            }))
            .collect::<Vec<_>>(),
        "project_count": projects.len(),
        "chapter_count": chapter_total,
        "submitted": submitted,
        "deleted": deleted_count,
        "equal": equal,
        "merged_remote": merged_remote,
        "conflicts": conflicts,
        "pending_before": pending_before,
        "pending_after": pending_after.len(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wenman_sync_v5::model::now_ms;
    use wenman_sync_v5::{AiDomainAdapter, MemoryTransport};

    fn projects_fixture() -> Value {
        json!([
            {
                "id": "p-one",
                "title": "项目一",
                "theme": "theme",
                "chapters": [
                    { "id": "c-one", "no": 1, "title": "第一章", "content": "正文一" },
                    { "id": "c-two", "no": 2, "title": "第二章", "content": "正文二" }
                ]
            },
            {
                "id": "p-two",
                "title": "项目二",
                "chapters": [
                    { "id": "c-three", "no": 3, "title": "第三章", "content": "正文三" }
                ]
            }
        ])
    }

    fn engine_pair() -> (
        MemoryTransport,
        SyncEngine<MemoryTransport>,
        SyncEngine<MemoryTransport>,
    ) {
        let transport = MemoryTransport::new();
        let mut a = SyncEngine::open_in_memory(transport.clone(), "a", "test").unwrap();
        a.register_domain(Box::new(AiDomainAdapter)).unwrap();
        a.onboard(now_ms()).unwrap();
        let mut b = SyncEngine::open_in_memory(transport.clone(), "b", "test").unwrap();
        b.register_domain(Box::new(AiDomainAdapter)).unwrap();
        b.onboard(now_ms()).unwrap();
        (transport, a, b)
    }

    fn tombstone_keys(pulled: &Value) -> BTreeSet<String> {
        pulled["tombstones"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item.get("key").and_then(Value::as_str))
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn ai_projects_push_and_pull_round_trip() {
        let (_transport, mut a, mut b) = engine_pair();

        let pushed = push_ai_projects(&mut a, &projects_fixture()).unwrap();
        assert_eq!(pushed["submitted"], 5);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let pulled = pull_ai_projects(&mut b).unwrap();
        assert_eq!(pulled["project_count"], 2);
        assert_eq!(pulled["chapter_count"], 3);
        let chapter = read_ai_chapter(&mut b, "p-one", 2).unwrap();
        assert!(chapter.get("content").is_some());
        let pushed_again = push_ai_projects(&mut a, &projects_fixture()).unwrap();
        assert_eq!(pushed_again["submitted"], 0);
        assert_eq!(pushed_again["equal"], 5);
        let deleted = delete_ai_project(&mut a, "p-two").unwrap();
        assert_eq!(deleted["deleted"], 2);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let pulled_after_delete = pull_ai_projects(&mut b).unwrap();
        assert_eq!(pulled_after_delete["project_count"], 1);
        assert_eq!(pulled_after_delete["chapter_count"], 2);
        let tombstoned = tombstone_keys(&pulled_after_delete);
        assert!(tombstoned.contains("p-p-two"));
        assert!(tombstoned.contains("ch-c-three"));
        // 已删除项目/章节不能再被读到。
        assert!(read_ai_chapter(&mut b, "p-two", 3).is_err());
    }

    #[test]
    fn ai_push_skips_tombstoned_project_and_its_chapters() {
        let (_transport, mut a, mut b) = engine_pair();
        push_ai_projects(&mut a, &projects_fixture()).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        // B 删除 p-two；A 收到墓碑。
        delete_ai_project(&mut b, "p-two").unwrap();
        b.tick(now_ms()).unwrap();
        a.tick(now_ms()).unwrap();

        // A 的旧快照仍含 p-two/c-three；push 必须跳过它们，不能复活。
        let pushed = push_ai_projects(&mut a, &projects_fixture()).unwrap();
        assert_eq!(pushed["submitted"], 0);
        assert_eq!(pushed["equal"], 3);

        // 即使 A 本地又给已删项目加了新章节，也不能单独把章节推回 engine。
        let with_new_chapter = json!([
            {
                "id": "p-one",
                "title": "项目一",
                "theme": "theme",
                "chapters": [
                    { "id": "c-one", "no": 1, "title": "第一章", "content": "正文一" },
                    { "id": "c-two", "no": 2, "title": "第二章", "content": "正文二" }
                ]
            },
            {
                "id": "p-two",
                "title": "项目二",
                "chapters": [
                    { "id": "c-three", "no": 3, "title": "第三章", "content": "正文三" },
                    { "id": "c-new", "no": 4, "title": "新章", "content": "新正文" }
                ]
            }
        ]);
        let pushed = push_ai_projects(&mut a, &with_new_chapter).unwrap();
        assert_eq!(pushed["submitted"], 0, "父项目已删除时不能推其章节");
        let state = a.export_domain_state("ai").unwrap();
        let keys: BTreeSet<String> = state["entities"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["key"].as_str().map(str::to_string))
            .collect();
        assert!(!keys.contains("ch-c-new"));
        assert!(!keys.contains("ch-c-three"));
        assert!(!keys.contains("p-p-two"));
    }

    #[test]
    fn ai_deleted_chapters_tombstone_and_pull() {
        let (_transport, mut a, mut b) = engine_pair();
        push_ai_projects(&mut a, &projects_fixture()).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();

        // A 删除 p-one 的第二章：chapters 移除 + deletedChapters 记录。
        let local_after_delete = json!([
            {
                "id": "p-one",
                "title": "项目一",
                "theme": "theme",
                "chapters": [
                    { "id": "c-one", "no": 1, "title": "第一章", "content": "正文一" }
                ],
                "deletedChapters": [{ "id": "c-two", "at": 123 }]
            },
            {
                "id": "p-two",
                "title": "项目二",
                "chapters": [
                    { "id": "c-three", "no": 3, "title": "第三章", "content": "正文三" }
                ]
            }
        ]);
        let pushed = push_ai_projects(&mut a, &local_after_delete).unwrap();
        // p-one 元数据变化 + chapter.delete。
        assert_eq!(pushed["submitted"], 2);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let pulled = pull_ai_projects(&mut b).unwrap();
        assert_eq!(pulled["project_count"], 2);
        assert_eq!(pulled["chapter_count"], 2);
        assert!(tombstone_keys(&pulled).contains("ch-c-two"));
        assert!(read_ai_chapter(&mut b, "p-one", 2).is_err());
        // B 再拉一次不会重复把 c-two 的 delete 提交（无本地写点），且 tombstone 仍在。
        let pulled_again = pull_ai_projects(&mut b).unwrap();
        assert!(tombstone_keys(&pulled_again).contains("ch-c-two"));
    }

    #[test]
    fn ai_pull_orphan_and_tombstoned_parent_chapters_are_filtered() {
        let (_transport, mut a, mut b) = engine_pair();
        push_ai_projects(&mut a, &projects_fixture()).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        delete_ai_project(&mut b, "p-two").unwrap();
        b.tick(now_ms()).unwrap();
        a.tick(now_ms()).unwrap();

        // 直接往 engine 写两个孤儿章节：一个父项目不存在，一个父项目已 tombstone。
        a.submit_local_change(
            "ai",
            vec![
                TaskDraft {
                    key: "ch-orphan".to_string(),
                    op: "chapter.put".to_string(),
                    fields: json!({
                        "kind": "chapter",
                        "project": "p-missing",
                        "chapter": { "id": "orphan", "no": 1, "content": "x" },
                    }),
                    resources: Vec::new(),
                },
                TaskDraft {
                    key: "ch-dead-parent".to_string(),
                    op: "chapter.put".to_string(),
                    fields: json!({
                        "kind": "chapter",
                        "project": "p-p-two",
                        "chapter": { "id": "dead-parent", "no": 2, "content": "y" },
                    }),
                    resources: Vec::new(),
                },
            ],
        )
        .unwrap();
        let pulled = pull_ai_projects(&mut a).unwrap();
        assert_eq!(pulled["project_count"], 1);
        assert_eq!(pulled["chapter_count"], 2, "只保留 p-one 的两章");
        let flat_ids: Vec<String> = pulled["chapters"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|chapter| chapter["id"].as_str().map(str::to_string))
            .collect();
        assert!(!flat_ids.contains(&"orphan".to_string()));
        assert!(!flat_ids.contains(&"dead-parent".to_string()));
        assert!(read_ai_chapter(&mut a, "p-missing", 1).is_err());
        assert!(read_ai_chapter(&mut a, "p-two", 2).is_err());
    }
}
