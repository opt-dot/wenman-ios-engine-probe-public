//! v5.1 AI SQLite → 旧 `ai_sync_list` / `ai_sync_fetch` 兼容投影。
//!
//! iOS 小说页（`NovelRemoteViews`）现有逻辑是按“旧 AI 频道消息 + manifest/chapter
//! 正文”写的，缓存与阅读器都以 `message_id` 为句柄。为避免重写整套 UI，这里把
//! v5.1 SQLite 真源（`ai_projects` / `ai_chapters`）投影成同样的消息形态：
//!
//! - `list` 返回的项目/章节/封面条目带**确定性负 message_id**。项目/章节的
//!   id 只由业务 id 派生，**不随 updated_at 改变**：前端缓存的书架列表和
//!   打开的 manifest 之间不会因为一次同步把章节号变成“查不到”；
//! - 章节正文/目录的时效性由 iOS 侧对负消息号跳过磁盘缓存、每次向本地
//!   SQLite 取最新正文保证（SQLite 投影不是网络请求，代价极低）；
//! - `fetch(message_id<0)` 按同样的算法反查，返回 manifest / chapter / cover 的 JSON
//!   正文（与旧频道消息正文格式一致）；
//! - 旧 AI 频道仍只读保留：当 SQLite 里还没有任何项目时，`ai_sync_list` 回退旧频道。
//!
//! 这样 Swift 无需为 v5 AI 改模型：v5 tick 的 AI 桥先把远端 AI 域落到 SQLite，
//! 小说页再通过原 action 读到 v5 数据。

use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use wenman_core::store;

const HASH_BUCKETS: u32 = 0x1FFF_FFFF;
const CHAPTER_OFFSET: u32 = 0x2000_0000;
const COVER_OFFSET: u32 = 0x4000_0000;

fn fnv1a32(text: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in text.as_bytes() {
        hash ^= *byte as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

fn negative_id(offset: u32, key: &str) -> i32 {
    let value = offset
        .wrapping_add(1)
        .wrapping_add(fnv1a32(key) % HASH_BUCKETS);
    -(value as i32)
}

fn manifest_id(project_id: &str) -> i32 {
    negative_id(0, &format!("m|{project_id}"))
}

fn chapter_id(project_id: &str, chapter_id: &str) -> i32 {
    negative_id(CHAPTER_OFFSET, &format!("c|{project_id}|{chapter_id}"))
}

fn cover_id(project_id: &str, updated_at: i64, cover: &str) -> i32 {
    negative_id(
        COVER_OFFSET,
        &format!("v|{project_id}|{updated_at}|{}", fnv1a32(cover)),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MessageKind {
    Manifest,
    Chapter,
    Cover,
}

fn classify(message_id: i32) -> Option<MessageKind> {
    if message_id >= 0 {
        return None;
    }
    let magnitude = (-(message_id as i64)) as u64;
    if magnitude <= 0x2000_0000 {
        Some(MessageKind::Manifest)
    } else if magnitude <= 0x4000_0000 {
        Some(MessageKind::Chapter)
    } else {
        Some(MessageKind::Cover)
    }
}

fn open_db(data_dir: &Path) -> Result<Connection, String> {
    let conn = store::open_db(&data_dir.join("wenman.db"))
        .map_err(|error| format!("打开 v5 AI 业务库失败：{error}"))?;
    crate::ai::ensure_ai_schema(&conn)?;
    Ok(conn)
}

fn load_tombstones(conn: &Connection) -> Result<HashSet<String>, String> {
    let mut set = HashSet::new();
    let mut statement = conn
        .prepare("SELECT key FROM ai_tombstones")
        .map_err(|error| format!("读取 AI 墓碑失败：{error}"))?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| format!("读取 AI 墓碑失败：{error}"))?;
    for row in rows {
        set.insert(row.map_err(|error| format!("读取 AI 墓碑失败：{error}"))?);
    }
    Ok(set)
}

#[derive(Clone)]
struct ProjectRow {
    id: String,
    title: String,
    theme: Option<String>,
    cover: Option<String>,
    reading_pos_json: Option<String>,
    deleted_chapters_json: Option<String>,
    last_read_chapter_no: Option<i64>,
    created_at: i64,
    updated_at: i64,
}

#[derive(Clone)]
struct ChapterRow {
    id: String,
    project_id: String,
    no: i64,
    title: String,
    content: String,
    summary: Option<String>,
    source: String,
    created_at: i64,
    updated_at: i64,
}

fn load_projects(conn: &Connection) -> Result<Vec<ProjectRow>, String> {
    let mut statement = conn
        .prepare(
            "SELECT id, title, theme, cover, reading_pos_json, deleted_chapters_json,
                    last_read_chapter_no, created_at, updated_at
               FROM ai_projects ORDER BY updated_at DESC, id",
        )
        .map_err(|error| format!("读取 v5 AI 项目失败：{error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok(ProjectRow {
                id: row.get(0)?,
                title: row.get(1)?,
                theme: row.get(2)?,
                cover: row.get(3)?,
                reading_pos_json: row.get(4)?,
                deleted_chapters_json: row.get(5)?,
                last_read_chapter_no: row.get(6)?,
                created_at: row.get(7)?,
                updated_at: row.get(8)?,
            })
        })
        .map_err(|error| format!("查询 v5 AI 项目失败：{error}"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|error| format!("读取 v5 AI 项目失败：{error}"))?);
    }
    Ok(out)
}

fn load_chapters(conn: &Connection) -> Result<Vec<ChapterRow>, String> {
    let mut statement = conn
        .prepare(
            "SELECT id, project_id, no, title, content, summary, source, created_at, updated_at
               FROM ai_chapters ORDER BY no, id",
        )
        .map_err(|error| format!("读取 v5 AI 章节失败：{error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok(ChapterRow {
                id: row.get(0)?,
                project_id: row.get(1)?,
                no: row.get(2)?,
                title: row.get(3)?,
                content: row.get(4)?,
                summary: row.get(5)?,
                source: row.get(6)?,
                created_at: row.get(7)?,
                updated_at: row.get(8)?,
            })
        })
        .map_err(|error| format!("查询 v5 AI 章节失败：{error}"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|error| format!("读取 v5 AI 章节失败：{error}"))?);
    }
    Ok(out)
}

fn active_cover(project: &ProjectRow) -> Option<&str> {
    project
        .cover
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn deleted_chapters_value(project: &ProjectRow) -> Value {
    let Some(raw) = project
        .deleted_chapters_json
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return json!([]);
    };
    let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
        return json!([]);
    };
    let Some(items) = parsed.as_array() else {
        return json!([]);
    };
    let mut out = Vec::new();
    for item in items {
        match item {
            Value::String(id) if !id.is_empty() => {
                out.push(json!({ "id": id, "at": project.updated_at }));
            }
            Value::Object(map) => {
                if let Some(id) = map.get("id").and_then(Value::as_str).filter(|v| !v.is_empty()) {
                    let at = map
                        .get("at")
                        .and_then(Value::as_i64)
                        .unwrap_or(project.updated_at);
                    out.push(json!({ "id": id, "at": at }));
                }
            }
            _ => {}
        }
    }
    Value::Array(out)
}

fn active_chapters<'a>(
    chapters: &'a [ChapterRow],
    project_id: &str,
    tombstones: &HashSet<String>,
) -> Vec<&'a ChapterRow> {
    chapters
        .iter()
        .filter(|chapter| chapter.project_id == project_id)
        .filter(|chapter| !tombstones.contains(&format!("ch-{}", chapter.id)))
        .collect()
}

fn manifest_text(
    project: &ProjectRow,
    chapters: &[ChapterRow],
    tombstones: &HashSet<String>,
) -> String {
    let mut chapter_index: Vec<Value> = active_chapters(chapters, &project.id, tombstones)
        .into_iter()
        .map(|chapter| {
            json!({
                "id": chapter.id,
                "no": chapter.no,
                "title": chapter.title,
                "hash": chapter.updated_at.to_string(),
                // 目录里直接带章节的合成消息号：iOS 详情页即使拿着旧书架
                // 列表，也能从刚取到的最新 manifest 打开新章节/更新后的章节。
                "messageId": chapter_id(&project.id, &chapter.id),
                "summary": chapter.summary.clone().unwrap_or_default(),
                "createdAt": chapter.created_at,
            })
        })
        .collect();
    chapter_index.sort_by_key(|entry| entry.get("no").and_then(Value::as_i64).unwrap_or(0));
    let reading_pos = project
        .reading_pos_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .filter(Value::is_object)
        .unwrap_or(Value::Null);
    json!({
        "id": project.id,
        "title": project.title,
        "theme": project.theme,
        "chapterIndex": chapter_index,
        "readingPos": reading_pos,
        "deletedChapters": deleted_chapters_value(project),
        "updatedAt": project.updated_at,
        "lastReadChapterNo": project.last_read_chapter_no,
    })
    .to_string()
}

fn chapter_text(chapter: &ChapterRow) -> String {
    json!({
        "projectId": chapter.project_id,
        "chapter": {
            "id": chapter.id,
            "no": chapter.no,
            "title": chapter.title,
            "content": chapter.content,
            "summary": chapter.summary,
            "createdAt": chapter.created_at,
            "updatedAt": chapter.updated_at,
            "source": chapter.source,
        }
    })
    .to_string()
}

fn item(
    message_id: i32,
    kind: &str,
    project: &ProjectRow,
    chapter: Option<&ChapterRow>,
    updated_at: i64,
) -> Value {
    let (chapter_id_value, chapter_no, title) = match chapter {
        Some(chapter) => (
            json!(chapter.id),
            json!(chapter.no),
            chapter.title.clone(),
        ),
        None => (Value::Null, Value::Null, project.title.clone()),
    };
    json!({
        "message_id": message_id,
        "kind": kind,
        "project_id": project.id,
        "chapter_id": chapter_id_value,
        "chapter_no": chapter_no,
        "title": title,
        "device": "v5",
        "updated_at": updated_at,
        "hash": updated_at.to_string(),
        "tombstones": Value::Null,
        "quote": Value::Null,
        "quote_kind": Value::Null,
        "tags": Value::Null,
        "added_at": project.created_at,
    })
}

/// SQLite 里是否已有可投影的 v5 AI 项目（未墓碑）。
pub(crate) fn has_v5_ai(data_dir: &Path) -> Result<bool, String> {
    let conn = open_db(data_dir)?;
    let tombstones = load_tombstones(&conn)?;
    let projects = load_projects(&conn)?;
    Ok(projects
        .iter()
        .any(|project| !tombstones.contains(&format!("p-{}", project.id))))
}

pub(crate) fn list(data_dir: &Path) -> Result<Value, String> {
    let conn = open_db(data_dir)?;
    let revision = crate::sync_v5_read::ai_revision_token(&conn);
    let cache_key = format!("{}|ai_sync_list", data_dir.display());
    crate::sync_v5_read::cached_json(cache_key, &revision, || list_with_conn(&conn))
}

fn list_with_conn(conn: &Connection) -> Result<Value, String> {
    let tombstones = load_tombstones(conn)?;
    let projects = load_projects(conn)?;
    let chapters = load_chapters(conn)?;
    let mut items = Vec::new();
    for project in &projects {
        if tombstones.contains(&format!("p-{}", project.id)) {
            continue;
        }
        let updated = project.updated_at.max(0);
        items.push(item(
            manifest_id(&project.id),
            "manifest",
            project,
            None,
            updated,
        ));
        if let Some(cover) = active_cover(project) {
            items.push(item(
                cover_id(&project.id, updated, cover),
                "cover",
                project,
                None,
                updated,
            ));
        }
        for chapter in active_chapters(&chapters, &project.id, &tombstones) {
            let chapter_updated = chapter.updated_at.max(0);
            items.push(item(
                chapter_id(&project.id, &chapter.id),
                "chapter",
                project,
                Some(chapter),
                chapter_updated,
            ));
        }
    }
    Ok(Value::Array(items))
}

pub(crate) fn fetch(data_dir: &Path, message_id: i32) -> Result<String, String> {
    let Some(kind) = classify(message_id) else {
        return Err(format!("不是 v5.1 AI 合成消息号：{message_id}"));
    };
    let conn = open_db(data_dir)?;
    let revision = crate::sync_v5_read::ai_revision_token(&conn);
    let cache_key = format!("{}|ai_sync_fetch|{}", data_dir.display(), message_id);
    crate::sync_v5_read::cached_text(cache_key, &revision, || {
        fetch_with_conn(&conn, kind, message_id)
    })
}

fn fetch_with_conn(
    conn: &Connection,
    kind: MessageKind,
    message_id: i32,
) -> Result<String, String> {
    let tombstones = load_tombstones(conn)?;
    let projects = load_projects(conn)?;
    let chapters = load_chapters(conn)?;
    for project in &projects {
        if tombstones.contains(&format!("p-{}", project.id)) {
            continue;
        }
        let updated = project.updated_at.max(0);
        match kind {
            MessageKind::Manifest => {
                if manifest_id(&project.id) == message_id {
                    return Ok(manifest_text(project, &chapters, &tombstones));
                }
            }
            MessageKind::Cover => {
                if let Some(cover) = active_cover(project) {
                    if cover_id(&project.id, updated, cover) == message_id {
                        return Ok(json!({ "cover": cover }).to_string());
                    }
                }
            }
            MessageKind::Chapter => {
                for chapter in active_chapters(&chapters, &project.id, &tombstones) {
                    if chapter_id(&project.id, &chapter.id) == message_id {
                        return Ok(chapter_text(chapter));
                    }
                }
            }
        }
    }
    Err(format!("找不到 v5.1 AI 内容（合成消息号 {message_id}）"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

    fn temp_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wenman-v5-ai-compat-{}-{}",
            std::process::id(),
            store::now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn projects_are_projected_to_synthetic_manifest_chapter_and_cover_messages() {
        let dir = temp_dir();
        let conn = open_db(&dir).unwrap();
        conn.execute_batch(
             "INSERT INTO ai_projects
                (id, title, theme, cover, reading_pos_json, deleted_chapters_json,
                 last_read_chapter_no, created_at, updated_at, rev)
             VALUES ('p-1', '项目甲', 'theme甲', NULL,
                     '{\"chapterNo\":2,\"percent\":0.5,\"updatedAt\":9,\"paragraphIndex\":1}',
                     '[\"old-ch\"]', 2, 100, 200, 1);
             INSERT INTO ai_chapters (id, project_id, no, title, content, summary, source, created_at, updated_at)
             VALUES ('ch-1', 'p-1', 1, '第一章', '正文一', '摘要一', 'ai', 101, 110),
                    ('ch-2', 'p-1', 2, '第二章', '正文二', NULL, 'ai', 102, 120);
             INSERT INTO ai_tombstones (key, at) VALUES ('ch-old', 1);",
        )
        .unwrap();
        // 用参数写入 cover：execute_batch 里没有参数绑定，单独再更新一次。
        conn.execute(
            "UPDATE ai_projects SET cover = ?1 WHERE id = 'p-1'",
            [PNG],
        )
        .unwrap();

        assert!(has_v5_ai(&dir).unwrap());
        let listed = list(&dir).unwrap();
        let items = listed.as_array().unwrap();
        // manifest + cover + 2 chapters
        assert_eq!(items.len(), 4);
        let manifest_item = items
            .iter()
            .find(|item| item["kind"] == "manifest")
            .unwrap();
        let cover_item = items.iter().find(|item| item["kind"] == "cover").unwrap();
        let manifest_message = manifest_item["message_id"].as_i64().unwrap() as i32;
        let cover_message = cover_item["message_id"].as_i64().unwrap() as i32;
        assert!(manifest_message < 0 && cover_message < 0);

        let manifest: Value = serde_json::from_str(&fetch(&dir, manifest_message).unwrap()).unwrap();
        assert_eq!(manifest["id"], "p-1");
        assert_eq!(manifest["chapterIndex"].as_array().unwrap().len(), 2);
        assert_eq!(manifest["chapterIndex"][0]["id"], "ch-1");
        let listed_chapter = items
            .iter()
            .find(|item| item["kind"] == "chapter" && item["chapter_id"] == "ch-1")
            .unwrap();
        assert_eq!(
            manifest["chapterIndex"][0]["messageId"].as_i64(),
            listed_chapter["message_id"].as_i64(),
            "manifest 目录必须携带与 list 一致的章节合成消息号"
        );
        assert_eq!(manifest["readingPos"]["chapterNo"], 2);
        assert_eq!(manifest["deletedChapters"][0]["id"], "old-ch");

        let cover_body: Value = serde_json::from_str(&fetch(&dir, cover_message).unwrap()).unwrap();
        assert_eq!(cover_body["cover"], PNG);

        let chapter_item = items
            .iter()
            .find(|item| item["kind"] == "chapter" && item["chapter_id"] == "ch-1")
            .unwrap();
        let chapter_message = chapter_item["message_id"].as_i64().unwrap() as i32;
        let chapter_body: Value =
            serde_json::from_str(&fetch(&dir, chapter_message).unwrap()).unwrap();
        assert_eq!(chapter_body["chapter"]["content"], "正文一");
        assert_eq!(chapter_body["projectId"], "p-1");

        // 同步把章节/项目 updated_at 改掉后，合成消息号必须保持稳定；
        // 否则 iOS 缓存的目录消息号会在下一次同步后全部查不到。
        conn.execute(
            "UPDATE ai_chapters SET updated_at = updated_at + 5 WHERE id = 'ch-1'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE ai_projects SET updated_at = updated_at + 7 WHERE id = 'p-1'",
            [],
        )
        .unwrap();
        let listed_after = list(&dir).unwrap();
        let chapter_after = listed_after
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["kind"] == "chapter" && item["chapter_id"] == "ch-1")
            .unwrap();
        assert_eq!(
            chapter_after["message_id"].as_i64(),
            chapter_item["message_id"].as_i64(),
            "章节 updated_at 变化不应更换合成消息号"
        );
        let manifest_after = listed_after
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["kind"] == "manifest")
            .unwrap();
        assert_eq!(
            manifest_after["message_id"].as_i64(),
            manifest_item["message_id"].as_i64(),
            "项目 updated_at 变化不应更换合成消息号"
        );
        assert!(fetch(&dir, chapter_message).is_ok());

        // 不存在的合成号报错，旧频道正数消息号不由本模块处理。
        assert!(fetch(&dir, -1).is_err());
        assert!(classify(42).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
