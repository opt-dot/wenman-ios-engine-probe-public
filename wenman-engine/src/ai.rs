//! AI 业务 SQLite 存储层（从桌面 src-tauri/src/ai.rs 的 store 部分抽取，供 v5.1 AI 桥接使用）。
#![allow(dead_code)]

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

fn ai_now() -> i64 {
    wenman_core::store::now_ms()
}

pub(crate) fn ensure_ai_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS ai_projects (
            id TEXT PRIMARY KEY,
            title TEXT NOT NULL DEFAULT '',
            theme TEXT NOT NULL DEFAULT '',
            cover TEXT,
            directive TEXT,
            primer_done INTEGER NOT NULL DEFAULT 0,
            characters TEXT,
            plot TEXT,
            last_read_chapter_no INTEGER,
            reading_pos_json TEXT,
            model TEXT,
            last_model TEXT,
            defaults_json TEXT NOT NULL DEFAULT '{}',
            deleted_chapters_json TEXT NOT NULL DEFAULT '[]',
            created_at INTEGER NOT NULL DEFAULT 0,
            updated_at INTEGER NOT NULL DEFAULT 0,
            rev INTEGER NOT NULL DEFAULT 1
        );
        CREATE TABLE IF NOT EXISTS ai_chapters (
            id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL,
            no INTEGER NOT NULL DEFAULT 0,
            title TEXT NOT NULL DEFAULT '',
            content TEXT NOT NULL DEFAULT '',
            summary TEXT,
            source TEXT NOT NULL DEFAULT 'ai',
            brief_json TEXT,
            created_at INTEGER NOT NULL DEFAULT 0,
            updated_at INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_ai_chapters_project ON ai_chapters(project_id, no);
        CREATE TABLE IF NOT EXISTS ai_messages (
            id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL,
            role TEXT NOT NULL DEFAULT 'user',
            created_at INTEGER NOT NULL DEFAULT 0,
            chapter_no INTEGER,
            brief_json TEXT,
            retry_reason TEXT,
            batch_json TEXT,
            attempt INTEGER,
            thinking TEXT,
            thinking_ms INTEGER,
            content TEXT,
            status TEXT,
            error TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_ai_messages_project ON ai_messages(project_id, created_at);
        CREATE TABLE IF NOT EXISTS ai_favorites (
            id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL,
            text TEXT NOT NULL DEFAULT '',
            kind TEXT NOT NULL DEFAULT 'like',
            chapter_no INTEGER NOT NULL DEFAULT 0,
            tags_json TEXT NOT NULL DEFAULT '[]',
            added_at INTEGER NOT NULL DEFAULT 0,
            device TEXT NOT NULL DEFAULT '',
            message_id INTEGER NOT NULL DEFAULT 0,
            message_ids_json TEXT NOT NULL DEFAULT '[]',
            updated_at INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_ai_favorites_project ON ai_favorites(project_id, added_at);
        CREATE TABLE IF NOT EXISTS ai_pending_deletes (
            kind TEXT NOT NULL,
            id TEXT NOT NULL,
            project_id TEXT NOT NULL DEFAULT '',
            title TEXT,
            at INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (kind, id, project_id)
        );
        CREATE TABLE IF NOT EXISTS ai_tombstones (
            key TEXT PRIMARY KEY,
            at INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS ai_store_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL DEFAULT ''
        );
        "#,
    )
    .map_err(|error| format!("初始化 AI 业务表失败：{error}"))
}

pub(crate) fn value_str(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

pub(crate) fn value_opt_str(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

pub(crate) fn value_i64(value: &Value, key: &str) -> i64 {
    value.get(key).and_then(Value::as_i64).unwrap_or(0)
}

pub(crate) fn value_opt_i64(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(Value::as_i64)
}

pub(crate) fn value_bool(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn parse_json_or(raw: Option<String>, fallback: Value) -> Value {
    raw.and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or(fallback)
}

fn normalize_defaults_value(raw: Option<&Value>) -> Value {
    const KEYS: [&str; 6] = ["perspective", "tone", "pace", "words", "style", "taboo"];
    let mut object = Map::new();
    for key in KEYS {
        let value = raw
            .and_then(|value| value.get(key))
            .and_then(Value::as_str)
            .unwrap_or("");
        object.insert(key.to_string(), json!(value));
    }
    Value::Object(object)
}

fn normalize_reading_pos_value(raw: Option<&Value>) -> Value {
    let Some(value) = raw.filter(|value| value.is_object()) else {
        return Value::Null;
    };
    let chapter_no = value.get("chapterNo").and_then(Value::as_i64).unwrap_or(-1);
    let paragraph_index = value.get("paragraphIndex").and_then(Value::as_i64);
    let char_in_paragraph = value.get("charInParagraph").and_then(Value::as_i64);
    let updated_at = value.get("updatedAt").and_then(Value::as_i64).unwrap_or(0);
    if chapter_no < 0 || paragraph_index.is_none() || char_in_paragraph.is_none() || updated_at <= 0 {
        return Value::Null;
    }
    let mut object = Map::new();
    object.insert("chapterNo".to_string(), json!(chapter_no));
    object.insert("paragraphIndex".to_string(), json!(paragraph_index.unwrap_or(0)));
    object.insert(
        "charInParagraph".to_string(),
        json!(char_in_paragraph.unwrap_or(0)),
    );
    object.insert("anchor".to_string(), json!(value_str(value, "anchor")));
    object.insert(
        "percent".to_string(),
        json!(value.get("percent").and_then(Value::as_f64).unwrap_or(0.0)),
    );
    object.insert("updatedAt".to_string(), json!(updated_at));
    if let Some(device) = value_opt_str(value, "device") {
        object.insert("device".to_string(), json!(device));
    }
    Value::Object(object)
}

pub(crate) fn normalize_tombstones_value(raw: Option<&Value>) -> Value {
    let mut by_id = std::collections::BTreeMap::<String, i64>::new();
    if let Some(array) = raw.and_then(Value::as_array) {
        for entry in array {
            let (id, at) = if let Some(id) = entry.as_str() {
                (id.trim().to_string(), 1i64)
            } else {
                (
                    entry
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string(),
                    entry.get("at").and_then(Value::as_i64).unwrap_or(0),
                )
            };
            if id.is_empty() || at <= 0 {
                continue;
            }
            let previous = by_id.get(&id).copied().unwrap_or(0);
            if at > previous {
                by_id.insert(id, at);
            }
        }
    }
    Value::Array(
        by_id
            .into_iter()
            .map(|(id, at)| json!({ "id": id, "at": at }))
            .collect(),
    )
}

pub(crate) fn tombstone_ids(value: &Value) -> Vec<String> {
    normalize_tombstones_value(Some(value))
        .as_array()
        .map(|array| {
            array
                .iter()
                .filter_map(|entry| entry.get("id").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn merge_tombstone_map(map: &mut std::collections::BTreeMap<String, i64>, id: &str, at: i64) {
    let id = id.trim();
    if id.is_empty() || at <= 0 {
        return;
    }
    let previous = map.get(id).copied().unwrap_or(0);
    if at > previous {
        map.insert(id.to_string(), at);
    }
}

fn tombstone_map_value(project: &Value) -> std::collections::BTreeMap<String, i64> {
    let mut map = std::collections::BTreeMap::new();
    if let Some(array) = normalize_tombstones_value(project.get("deletedChapters")).as_array() {
        for entry in array {
            if let (Some(id), Some(at)) = (
                entry.get("id").and_then(Value::as_str),
                entry.get("at").and_then(Value::as_i64),
            ) {
                merge_tombstone_map(&mut map, id, at);
            }
        }
    }
    map
}

pub(crate) fn canonical_chapter(chapter: &Value) -> Value {
    let source = {
        let source = value_str(chapter, "source");
        if source.is_empty() { "ai".to_string() } else { source }
    };
    json!({
        "id": value_str(chapter, "id"),
        "no": value_i64(chapter, "no"),
        "title": value_str(chapter, "title"),
        "content": chapter.get("content").and_then(Value::as_str).unwrap_or(""),
        "summary": value_str(chapter, "summary"),
        "source": source,
        "createdAt": value_i64(chapter, "createdAt"),
        "brief": chapter.get("brief").cloned().unwrap_or(Value::Null),
    })
}

fn canonical_messages(raw: Option<&Value>) -> Value {
    let mut list: Vec<Value> = raw
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    list.sort_by(|left, right| {
        let left_key = (value_i64(left, "createdAt"), value_str(left, "id"));
        let right_key = (value_i64(right, "createdAt"), value_str(right, "id"));
        left_key.cmp(&right_key)
    });
    Value::Array(list)
}

pub(crate) fn canonical_project_meta(project: &Value) -> Value {
    json!({
        "title": value_str(project, "title"),
        "theme": value_str(project, "theme"),
        "cover": value_str(project, "cover"),
        "directive": value_str(project, "directive"),
        "primerDone": value_bool(project, "primerDone"),
        "characters": value_str(project, "characters"),
        "plot": value_str(project, "plot"),
        "lastReadChapterNo": value_opt_i64(project, "lastReadChapterNo"),
        "readingPos": normalize_reading_pos_value(project.get("readingPos")),
        "model": value_str(project, "model"),
        "lastModel": value_str(project, "lastModel"),
        "defaults": normalize_defaults_value(project.get("defaults")),
        "deletedChapters": normalize_tombstones_value(project.get("deletedChapters")),
        "messages": canonical_messages(project.get("messages")),
    })
}

fn project_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let mut object = Map::new();
    object.insert("id".to_string(), json!(row.get::<_, String>(0)?));
    object.insert("title".to_string(), json!(row.get::<_, String>(1)?));
    object.insert("theme".to_string(), json!(row.get::<_, String>(2)?));
    if let Some(cover) = row.get::<_, Option<String>>(3)? {
        if !cover.is_empty() {
            object.insert("cover".to_string(), json!(cover));
        }
    }
    if let Some(directive) = row.get::<_, Option<String>>(4)? {
        if !directive.is_empty() {
            object.insert("directive".to_string(), json!(directive));
        }
    }
    object.insert("primerDone".to_string(), json!(row.get::<_, i64>(5)? != 0));
    if let Some(characters) = row.get::<_, Option<String>>(6)? {
        if !characters.is_empty() {
            object.insert("characters".to_string(), json!(characters));
        }
    }
    if let Some(plot) = row.get::<_, Option<String>>(7)? {
        if !plot.is_empty() {
            object.insert("plot".to_string(), json!(plot));
        }
    }
    if let Some(last_read) = row.get::<_, Option<i64>>(8)? {
        object.insert("lastReadChapterNo".to_string(), json!(last_read));
    }
    let reading_pos = parse_json_or(row.get::<_, Option<String>>(9)?, Value::Null);
    let reading_pos = normalize_reading_pos_value(Some(&reading_pos));
    if !reading_pos.is_null() {
        object.insert("readingPos".to_string(), reading_pos);
    }
    if let Some(model) = row.get::<_, Option<String>>(10)? {
        if !model.is_empty() {
            object.insert("model".to_string(), json!(model));
        }
    }
    if let Some(last_model) = row.get::<_, Option<String>>(11)? {
        if !last_model.is_empty() {
            object.insert("lastModel".to_string(), json!(last_model));
        }
    }
    let defaults = parse_json_or(row.get::<_, Option<String>>(12)?, json!({}));
    object.insert(
        "defaults".to_string(),
        normalize_defaults_value(Some(&defaults)),
    );
    let deleted = parse_json_or(row.get::<_, Option<String>>(13)?, json!([]));
    object.insert(
        "deletedChapters".to_string(),
        normalize_tombstones_value(Some(&deleted)),
    );
    object.insert("createdAt".to_string(), json!(row.get::<_, i64>(14)?));
    object.insert("updatedAt".to_string(), json!(row.get::<_, i64>(15)?));
    object.insert("rev".to_string(), json!(row.get::<_, i64>(16)?));
    Ok(Value::Object(object))
}

fn chapter_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let mut object = Map::new();
    object.insert("id".to_string(), json!(row.get::<_, String>(0)?));
    object.insert("no".to_string(), json!(row.get::<_, i64>(1)?));
    object.insert("title".to_string(), json!(row.get::<_, String>(2)?));
    object.insert("content".to_string(), json!(row.get::<_, String>(3)?));
    if let Some(summary) = row.get::<_, Option<String>>(4)? {
        if !summary.is_empty() {
            object.insert("summary".to_string(), json!(summary));
        }
    }
    object.insert("source".to_string(), json!(row.get::<_, String>(5)?));
    let brief = parse_json_or(row.get::<_, Option<String>>(6)?, Value::Null);
    if !brief.is_null() {
        object.insert("brief".to_string(), brief);
    }
    object.insert("createdAt".to_string(), json!(row.get::<_, i64>(7)?));
    let updated_at = row.get::<_, i64>(8)?;
    if updated_at > 0 {
        object.insert("updatedAt".to_string(), json!(updated_at));
    }
    Ok(Value::Object(object))
}

fn message_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let mut object = Map::new();
    object.insert("id".to_string(), json!(row.get::<_, String>(0)?));
    object.insert("role".to_string(), json!(row.get::<_, String>(1)?));
    object.insert("createdAt".to_string(), json!(row.get::<_, i64>(2)?));
    if let Some(chapter_no) = row.get::<_, Option<i64>>(3)? {
        object.insert("chapterNo".to_string(), json!(chapter_no));
    }
    let brief = parse_json_or(row.get::<_, Option<String>>(4)?, Value::Null);
    if !brief.is_null() {
        object.insert("brief".to_string(), brief);
    }
    if let Some(retry_reason) = row.get::<_, Option<String>>(5)? {
        if !retry_reason.is_empty() {
            object.insert("retryReason".to_string(), json!(retry_reason));
        }
    }
    let batch = parse_json_or(row.get::<_, Option<String>>(6)?, Value::Null);
    if !batch.is_null() {
        object.insert("batch".to_string(), batch);
    }
    if let Some(attempt) = row.get::<_, Option<i64>>(7)? {
        object.insert("attempt".to_string(), json!(attempt));
    }
    if let Some(thinking) = row.get::<_, Option<String>>(8)? {
        object.insert("thinking".to_string(), json!(thinking));
    }
    if let Some(thinking_ms) = row.get::<_, Option<i64>>(9)? {
        object.insert("thinkingMs".to_string(), json!(thinking_ms));
    }
    if let Some(content) = row.get::<_, Option<String>>(10)? {
        object.insert("content".to_string(), json!(content));
    }
    if let Some(status) = row.get::<_, Option<String>>(11)? {
        if !status.is_empty() {
            object.insert("status".to_string(), json!(status));
        }
    }
    if let Some(error) = row.get::<_, Option<String>>(12)? {
        if !error.is_empty() {
            object.insert("error".to_string(), json!(error));
        }
    }
    Ok(Value::Object(object))
}

fn load_chapters(conn: &Connection, project_id: &str) -> Result<Vec<Value>, String> {
    let mut statement = conn
        .prepare(
            "SELECT id, no, title, content, summary, source, brief_json, created_at, updated_at
             FROM ai_chapters WHERE project_id = ?1 ORDER BY no ASC, id ASC",
        )
        .map_err(|error| format!("读取 AI 章节失败：{error}"))?;
    let rows = statement
        .query_map(params![project_id], chapter_from_row)
        .map_err(|error| format!("读取 AI 章节失败：{error}"))?;
    let mut chapters = Vec::new();
    for row in rows {
        chapters.push(row.map_err(|error| format!("读取 AI 章节失败：{error}"))?);
    }
    Ok(chapters)
}

fn load_messages(conn: &Connection, project_id: &str) -> Result<Vec<Value>, String> {
    let mut statement = conn
        .prepare(
            "SELECT id, role, created_at, chapter_no, brief_json, retry_reason, batch_json,
                    attempt, thinking, thinking_ms, content, status, error
             FROM ai_messages WHERE project_id = ?1 ORDER BY created_at ASC, id ASC",
        )
        .map_err(|error| format!("读取 AI 对话失败：{error}"))?;
    let rows = statement
        .query_map(params![project_id], message_from_row)
        .map_err(|error| format!("读取 AI 对话失败：{error}"))?;
    let mut messages = Vec::new();
    for row in rows {
        messages.push(row.map_err(|error| format!("读取 AI 对话失败：{error}"))?);
    }
    Ok(messages)
}

/// 读一个完整项目（含章节/对话）—— SQLite 真源。
pub(crate) fn load_project_value(conn: &Connection, id: &str) -> Result<Option<Value>, String> {
    let mut project = conn
        .query_row(
            "SELECT id, title, theme, cover, directive, primer_done, characters, plot,
                    last_read_chapter_no, reading_pos_json, model, last_model, defaults_json,
                    deleted_chapters_json, created_at, updated_at, rev
             FROM ai_projects WHERE id = ?1",
            params![id],
            project_from_row,
        )
        .optional()
        .map_err(|error| format!("读取 AI 项目失败：{error}"))?;
    let Some(ref mut value) = project else {
        return Ok(None);
    };
    let chapters = load_chapters(conn, id)?;
    let messages = load_messages(conn, id)?;
    if let Some(object) = value.as_object_mut() {
        object.insert("chapters".to_string(), Value::Array(chapters));
        object.insert("messages".to_string(), Value::Array(messages));
    }
    Ok(project)
}

/// 列出全部项目（含章节/对话），按 updated_at 倒序。
pub(crate) fn load_all_projects(conn: &Connection) -> Result<Vec<Value>, String> {
    let mut statement = conn
        .prepare("SELECT id FROM ai_projects ORDER BY updated_at DESC, id ASC")
        .map_err(|error| format!("读取 AI 项目列表失败：{error}"))?;
    let ids = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| format!("读取 AI 项目列表失败：{error}"))?;
    let mut list = Vec::new();
    for id in ids {
        let id = id.map_err(|error| format!("读取 AI 项目列表失败：{error}"))?;
        if let Some(project) = load_project_value(conn, &id)? {
            list.push(project);
        }
    }
    Ok(list)
}

fn write_chapters(
    conn: &Connection,
    project_id: &str,
    chapters: &[Value],
    fallback_updated_at: i64,
) -> Result<(), String> {
    conn.execute(
        "DELETE FROM ai_chapters WHERE project_id = ?1",
        params![project_id],
    )
    .map_err(|error| format!("写入 AI 章节失败：{error}"))?;
    for chapter in chapters {
        let id = value_str(chapter, "id");
        if id.is_empty() {
            continue;
        }
        let created_at = value_i64(chapter, "createdAt");
        let created_at = if created_at > 0 { created_at } else { fallback_updated_at };
        let raw_updated = value_i64(chapter, "updatedAt");
        let updated_at = if raw_updated > 0 {
            raw_updated
        } else if created_at > 0 {
            created_at
        } else {
            fallback_updated_at
        };
        let brief = chapter
            .get("brief")
            .filter(|value| !value.is_null())
            .map(|value| serde_json::to_string(value).unwrap_or_default());
        let source = {
            let source = value_str(chapter, "source");
            if source.is_empty() { "ai".to_string() } else { source }
        };
        conn.execute(
            "INSERT INTO ai_chapters
                (id, project_id, no, title, content, summary, source, brief_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET
                project_id = excluded.project_id, no = excluded.no, title = excluded.title,
                content = excluded.content, summary = excluded.summary, source = excluded.source,
                brief_json = excluded.brief_json, created_at = excluded.created_at,
                updated_at = excluded.updated_at",
            params![
                id,
                project_id,
                value_i64(chapter, "no"),
                value_str(chapter, "title"),
                chapter.get("content").and_then(Value::as_str).unwrap_or(""),
                value_opt_str(chapter, "summary"),
                source,
                brief,
                created_at,
                updated_at,
            ],
        )
        .map_err(|error| format!("写入 AI 章节失败：{error}"))?;
    }
    Ok(())
}

fn write_messages(
    conn: &Connection,
    project_id: &str,
    messages: &[Value],
) -> Result<(), String> {
    conn.execute(
        "DELETE FROM ai_messages WHERE project_id = ?1",
        params![project_id],
    )
    .map_err(|error| format!("写入 AI 对话失败：{error}"))?;
    for message in messages {
        let id = value_str(message, "id");
        if id.is_empty() {
            continue;
        }
        let json_field = |key: &str| {
            message
                .get(key)
                .filter(|value| !value.is_null())
                .map(|value| serde_json::to_string(value).unwrap_or_default())
        };
        let role = {
            let role = value_str(message, "role");
            if role.is_empty() { "user".to_string() } else { role }
        };
        conn.execute(
            "INSERT OR REPLACE INTO ai_messages
                (id, project_id, role, created_at, chapter_no, brief_json, retry_reason,
                 batch_json, attempt, thinking, thinking_ms, content, status, error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                id,
                project_id,
                role,
                value_i64(message, "createdAt"),
                value_opt_i64(message, "chapterNo"),
                json_field("brief"),
                value_opt_str(message, "retryReason"),
                json_field("batch"),
                value_opt_i64(message, "attempt"),
                value_opt_str(message, "thinking"),
                value_opt_i64(message, "thinkingMs"),
                message.get("content").and_then(Value::as_str).map(str::to_string),
                value_opt_str(message, "status"),
                value_opt_str(message, "error"),
            ],
        )
        .map_err(|error| format!("写入 AI 对话失败：{error}"))?;
    }
    Ok(())
}

/// 原样写入项目（sync 合并/迁移用：updated_at、章节 updated_at、墓碑由调用方决定）。
/// 返回读回后的规范 JSON；`rev` 在旧 rev 基础上 +1。
pub(crate) fn write_project_raw(
    conn: &Connection,
    project: &Value,
    now: i64,
) -> Result<Value, String> {
    let id = value_str(project, "id");
    if id.is_empty() {
        return Err("项目缺少 id".to_string());
    }
    let previous_rev: Option<i64> = conn
        .query_row(
            "SELECT rev FROM ai_projects WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("读取 AI 项目版本失败：{error}"))?;
    let rev = previous_rev.map(|value| value.saturating_add(1)).unwrap_or(1);
    let created_at = {
        let value = value_i64(project, "createdAt");
        if value > 0 { value } else { now }
    };
    let updated_at = {
        let value = value_i64(project, "updatedAt");
        if value > 0 { value } else { now }
    };
    let defaults = normalize_defaults_value(project.get("defaults"));
    let deleted = normalize_tombstones_value(project.get("deletedChapters"));
    let reading_pos = normalize_reading_pos_value(project.get("readingPos"));
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("写入 AI 项目失败：{error}"))?;
    let primer_done: i64 = if value_bool(project, "primerDone") { 1 } else { 0 };
    let reading_pos_json: Option<String> = if reading_pos.is_null() {
        None
    } else {
        Some(serde_json::to_string(&reading_pos).unwrap_or_default())
    };
    tx.execute(
        "INSERT INTO ai_projects
            (id, title, theme, cover, directive, primer_done, characters, plot,
             last_read_chapter_no, reading_pos_json, model, last_model, defaults_json,
             deleted_chapters_json, created_at, updated_at, rev)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
         ON CONFLICT(id) DO UPDATE SET
            title = excluded.title, theme = excluded.theme, cover = excluded.cover,
            directive = excluded.directive, primer_done = excluded.primer_done,
            characters = excluded.characters, plot = excluded.plot,
            last_read_chapter_no = excluded.last_read_chapter_no,
            reading_pos_json = excluded.reading_pos_json, model = excluded.model,
            last_model = excluded.last_model, defaults_json = excluded.defaults_json,
            deleted_chapters_json = excluded.deleted_chapters_json,
            created_at = excluded.created_at, updated_at = excluded.updated_at,
            rev = excluded.rev",
        params![
            id,
            value_str(project, "title"),
            value_str(project, "theme"),
            value_opt_str(project, "cover"),
            value_opt_str(project, "directive"),
            primer_done,
            value_opt_str(project, "characters"),
            value_opt_str(project, "plot"),
            value_opt_i64(project, "lastReadChapterNo"),
            reading_pos_json,
            value_opt_str(project, "model"),
            value_opt_str(project, "lastModel"),
            serde_json::to_string(&defaults).unwrap_or_else(|_| "{}".to_string()),
            serde_json::to_string(&deleted).unwrap_or_else(|_| "[]".to_string()),
            created_at,
            updated_at,
            rev,
        ],
    )
    .map_err(|error| format!("写入 AI 项目失败：{error}"))?;
    let chapters = project
        .get("chapters")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let messages = project
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    write_chapters(&tx, &id, &chapters, updated_at)?;
    write_messages(&tx, &id, &messages)?;
    tx.commit()
        .map_err(|error| format!("写入 AI 项目失败：{error}"))?;
    load_project_value(conn, &id)?.ok_or_else(|| "写入 AI 项目后读回失败".to_string())
}

// ===================== 项目/章节/收藏/队列的读写语义 =====================

/// UI 保存项目（整份快照）：按内容变化推进 updated_at / 章节 updated_at /
/// 删除章节写墓碑与 pending 队列；SQLite 是真相，localStorage 只是缓存。
pub(crate) fn store_save_project(
    conn: &Connection,
    incoming: &Value,
    now: i64,
) -> Result<Value, String> {
    let id = value_str(incoming, "id");
    if id.is_empty() {
        return Err("项目缺少 id".to_string());
    }
    if has_tombstone(conn, &format!("p-{id}"))? {
        return Err("项目已删除（tombstone），不能保存；请新建 v5 项目".to_string());
    }
    let existing = load_project_value(conn, &id)?;
    let existing_updated = existing
        .as_ref()
        .map(|project| value_i64(project, "updatedAt"))
        .unwrap_or(0);
    let existing_created = existing
        .as_ref()
        .map(|project| value_i64(project, "createdAt"))
        .unwrap_or(0);
    let incoming_updated = value_i64(incoming, "updatedAt");
    let mut existing_chapters: std::collections::HashMap<String, Value> =
        std::collections::HashMap::new();
    let mut existing_chapter_ids = std::collections::BTreeSet::new();
    if let Some(project) = &existing {
        for chapter in project
            .get("chapters")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let chapter_id = value_str(&chapter, "id");
            if chapter_id.is_empty() {
                continue;
            }
            existing_chapter_ids.insert(chapter_id.clone());
            existing_chapters.insert(chapter_id, chapter);
        }
    }

    let mut project = incoming.clone();
    if !project.is_object() {
        return Err("项目不是 JSON 对象".to_string());
    }
    // 墓碑优先：项目已有墓碑 / 数据库墓碑里的章节不能被旧快照重新加回来。
    let mut tombstones: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    if let Some(existing) = &existing {
        for (chapter_id, at) in tombstone_map_value(existing) {
            merge_tombstone_map(&mut tombstones, &chapter_id, at);
        }
    }
    for (key, at) in load_tombstones(conn)? {
        if let Some(chapter_id) = key.strip_prefix("ch-") {
            merge_tombstone_map(&mut tombstones, chapter_id, at);
        }
    }
    for (chapter_id, at) in tombstone_map_value(&project) {
        merge_tombstone_map(&mut tombstones, &chapter_id, at);
    }
    let incoming_chapters = project
        .get("chapters")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut chapter_ids = std::collections::BTreeSet::new();
    let mut merged_chapters = Vec::new();
    for mut chapter in incoming_chapters {
        let chapter_id = value_str(&chapter, "id");
        if chapter_id.is_empty() {
            continue;
        }
        if tombstones.contains_key(&chapter_id) {
            // 这一章已经删过（本地/远端墓碑）：旧快照里的副本不许复活。
            continue;
        }
        chapter_ids.insert(chapter_id.clone());
        let created = value_i64(&chapter, "createdAt");
        let incoming_updated_at = value_i64(&chapter, "updatedAt");
        let chosen_updated = if let Some(old) = existing_chapters.get(&chapter_id) {
            let old_updated = {
                let updated = value_i64(old, "updatedAt");
                if updated > 0 { updated } else { value_i64(old, "createdAt") }
            };
            if canonical_chapter(old) != canonical_chapter(&chapter) {
                if incoming_updated_at > old_updated {
                    incoming_updated_at
                } else {
                    now.max(old_updated.saturating_add(1))
                }
            } else if incoming_updated_at > old_updated {
                incoming_updated_at
            } else if old_updated > 0 {
                old_updated
            } else {
                created.max(1)
            }
        } else if incoming_updated_at > 0 {
            incoming_updated_at
        } else if created > 0 {
            created
        } else {
            now
        };
        if let Some(object) = chapter.as_object_mut() {
            object.insert("updatedAt".to_string(), json!(chosen_updated));
        }
        merged_chapters.push(chapter);
    }
    merged_chapters.sort_by_key(|chapter| (value_i64(chapter, "no"), value_str(chapter, "id")));

    // 本机被移除的章节：写墓碑 + 加入 deletedChapters（防远端旧快照复活）。
    let mut removed_ids = Vec::new();
    for chapter_id in &existing_chapter_ids {
        if !chapter_ids.contains(chapter_id) {
            removed_ids.push(chapter_id.clone());
        }
    }
    for chapter_id in &removed_ids {
        merge_tombstone_map(&mut tombstones, chapter_id, now);
    }
    let deleted_value = normalize_tombstones_value(Some(&Value::Array(
        tombstones
            .iter()
            .map(|(id, at)| json!({ "id": id, "at": at }))
            .collect(),
    )));
    if let Some(object) = project.as_object_mut() {
        object.insert("chapters".to_string(), Value::Array(merged_chapters));
        object.insert("deletedChapters".to_string(), deleted_value);
    }

    // 项目级 updated_at：内容变化但客户端没 bump（或并发同时间戳）时推进到新 rev。
    let meta_changed = existing
        .as_ref()
        .map(|old| canonical_project_meta(old) != canonical_project_meta(&project))
        .unwrap_or(true)
        || !removed_ids.is_empty();
    let new_updated = if existing.is_none() {
        if incoming_updated > 0 { incoming_updated } else { now }
    } else if meta_changed {
        if incoming_updated > existing_updated {
            incoming_updated
        } else {
            now.max(existing_updated.saturating_add(1))
        }
    } else if incoming_updated > existing_updated {
        incoming_updated
    } else {
        existing_updated
    };
    let incoming_created = value_i64(&project, "createdAt");
    if let Some(object) = project.as_object_mut() {
        object.insert("updatedAt".to_string(), json!(new_updated));
        if existing_created > 0 {
            object.insert("createdAt".to_string(), json!(existing_created));
        } else if incoming_created <= 0 {
            object.insert("createdAt".to_string(), json!(now));
        }
    }

    let saved = write_project_raw(conn, &project, now)?;
    for chapter_id in &removed_ids {
        save_tombstone(conn, &format!("ch-{chapter_id}"), now)?;
    }
    for chapter_id in tombstone_ids(saved.get("deletedChapters").unwrap_or(&Value::Null)) {
        save_tombstone(conn, &format!("ch-{chapter_id}"), now)?;
    }
    Ok(saved)
}

fn commit_migrated_project(
    conn: &Connection,
    project: &Value,
    tombstones: &mut std::collections::HashMap<String, i64>,
    now: i64,
) -> Result<Value, String> {
    let id = value_str(project, "id");
    let saved = write_project_raw(conn, project, now)?;
    for chapter_id in tombstone_ids(saved.get("deletedChapters").unwrap_or(&Value::Null)) {
        let key = format!("ch-{chapter_id}");
        let previous = tombstones.get(&key).copied().unwrap_or(0);
        let at = now.max(previous);
        save_tombstone(conn, &key, at)?;
        tombstones.insert(key, at);
    }
    let _ = id;
    Ok(saved)
}

/// 迁移旧版 localStorage 项目到 SQLite（幂等）：
///   · 已 tombstone / 待删 / 已存在且不旧于导入数据 → 跳过；
///   · SQLite 已有但导入数据更新 → 按章节 updated_at 合并后更新；
///   · 章节墓碑优先，不会把已删章节从旧备份恢复。
pub(crate) fn store_migrate_projects(
    conn: &Connection,
    projects: &Value,
    now: i64,
) -> Result<Value, String> {
    let mut tombstones = load_tombstones(conn)?;
    let pending_projects: std::collections::HashSet<String> = load_pending_deletes(conn)?
        .into_iter()
        .filter(|entry| entry.kind == "project")
        .map(|entry| entry.id)
        .collect();
    let mut imported = 0usize;
    let mut skipped = 0usize;
    let array = projects
        .as_array()
        .cloned()
        .unwrap_or_default();
    for raw in array {
        let id = value_str(&raw, "id");
        if id.is_empty() {
            continue;
        }
        let project_tombstone = format!("p-{id}");
        if tombstones.contains_key(&project_tombstone) || pending_projects.contains(&id) {
            skipped += 1;
            continue;
        }
        let incoming_updated = value_i64(&raw, "updatedAt");
        let incoming_deleted: std::collections::BTreeMap<String, i64> =
            normalize_tombstones_value(raw.get("deletedChapters"))
                .as_array()
                .map(|array| {
                    array
                        .iter()
                        .filter_map(|entry| {
                            Some((
                                entry.get("id").and_then(Value::as_str)?.to_string(),
                                entry.get("at").and_then(Value::as_i64).unwrap_or(now),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
        let existing = load_project_value(conn, &id)?;
        if let Some(existing) = existing {
            let existing_updated = value_i64(&existing, "updatedAt");
            if incoming_updated <= existing_updated {
                skipped += 1;
                continue;
            }
            // 合并：项目元数据用更新的旧备份；章节按 id + updated_at 合并；本地独有章节保留。
            let mut chapters: std::collections::BTreeMap<String, Value> =
                std::collections::BTreeMap::new();
            for chapter in existing
                .get("chapters")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                let chapter_id = value_str(&chapter, "id");
                if !chapter_id.is_empty() {
                    chapters.insert(chapter_id, chapter);
                }
            }
            for chapter in raw
                .get("chapters")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                let chapter_id = value_str(&chapter, "id");
                if chapter_id.is_empty()
                    || tombstones.contains_key(&format!("ch-{chapter_id}"))
                    || incoming_deleted.contains_key(&chapter_id)
                {
                    continue;
                }
                let incoming_chapter_updated = {
                    let updated = value_i64(&chapter, "updatedAt");
                    if updated > 0 { updated } else { value_i64(&chapter, "createdAt") }
                };
                let keep_local = chapters
                    .get(&chapter_id)
                    .map(|old| {
                        let old_updated = {
                            let updated = value_i64(old, "updatedAt");
                            if updated > 0 { updated } else { value_i64(old, "createdAt") }
                        };
                        old_updated > incoming_chapter_updated
                    })
                    .unwrap_or(false);
                if !keep_local {
                    chapters.insert(chapter_id, chapter);
                }
            }
            let mut merged_deleted: std::collections::BTreeMap<String, i64> = incoming_deleted.clone();
            if let Some(array) = normalize_tombstones_value(existing.get("deletedChapters")).as_array() {
                for entry in array {
                    if let (Some(tombstone_id), Some(at)) = (
                        entry.get("id").and_then(Value::as_str),
                        entry.get("at").and_then(Value::as_i64),
                    ) {
                        let previous = merged_deleted.get(tombstone_id).copied().unwrap_or(0);
                        if at > previous {
                            merged_deleted.insert(tombstone_id.to_string(), at);
                        }
                    }
                }
            }
            let deleted_ids: std::collections::HashSet<String> =
                merged_deleted.keys().cloned().collect();
            chapters.retain(|chapter_id, _| {
                !deleted_ids.contains(chapter_id)
                    && !tombstones.contains_key(&format!("ch-{chapter_id}"))
            });
            let mut project = raw.clone();
            let mut chapter_list: Vec<Value> = chapters.into_values().collect();
            chapter_list.sort_by_key(|chapter| (value_i64(chapter, "no"), value_str(chapter, "id")));
            let messages = {
                let incoming_messages = raw
                    .get("messages")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if incoming_messages.is_empty() {
                    existing
                        .get("messages")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default()
                } else {
                    incoming_messages
                }
            };
            if let Some(object) = project.as_object_mut() {
                object.insert("chapters".to_string(), Value::Array(chapter_list));
                object.insert(
                    "deletedChapters".to_string(),
                    normalize_tombstones_value(Some(&Value::Array(
                        merged_deleted
                            .iter()
                            .map(|(id, at)| json!({ "id": id, "at": at }))
                            .collect(),
                    ))),
                );
                object.insert("messages".to_string(), Value::Array(messages));
                object.insert("updatedAt".to_string(), json!(incoming_updated.max(existing_updated)));
                let created = {
                    let value = value_i64(&raw, "createdAt");
                    if value > 0 { value } else { value_i64(&existing, "createdAt").max(now) }
                };
                object.insert("createdAt".to_string(), json!(created));
            }
            commit_migrated_project(conn, &project, &mut tombstones, now)?;
            imported += 1;
            continue;
        }

        // SQLite 里没有这个项目：过滤墓碑后写入。
        let deleted_ids: std::collections::HashSet<String> =
            incoming_deleted.keys().cloned().collect();
        let mut chapter_list: Vec<Value> = raw
            .get("chapters")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|chapter| {
                let chapter_id = value_str(chapter, "id");
                !chapter_id.is_empty()
                    && !deleted_ids.contains(&chapter_id)
                    && !tombstones.contains_key(&format!("ch-{chapter_id}"))
            })
            .collect();
        chapter_list.sort_by_key(|chapter| (value_i64(chapter, "no"), value_str(chapter, "id")));
        let mut project = raw.clone();
        let raw_updated_at = value_i64(&raw, "updatedAt");
        let raw_created_at = value_i64(&raw, "createdAt");
        if let Some(object) = project.as_object_mut() {
            object.insert("id".to_string(), json!(id));
            object.insert("chapters".to_string(), Value::Array(chapter_list));
            object.insert(
                "deletedChapters".to_string(),
                normalize_tombstones_value(raw.get("deletedChapters")),
            );
            if raw_updated_at <= 0 {
                object.insert("updatedAt".to_string(), json!(now));
            }
            if raw_created_at <= 0 {
                object.insert("createdAt".to_string(), json!(now));
            }
        }
        commit_migrated_project(conn, &project, &mut tombstones, now)?;
        imported += 1;
    }
    let _ = conn.execute(
        "INSERT INTO ai_store_meta (key, value) VALUES ('migrated_from_localstorage_at', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![now.to_string()],
    );
    Ok(json!({
        "imported": imported,
        "skipped": skipped,
        "projects": load_all_projects(conn)?,
    }))
}

/// 项目删除：删除本地行 + 写 pending 队列 + 写墓碑（remove-wins）。
pub(crate) fn store_delete_project(
    conn: &Connection,
    project_id: &str,
    title: &str,
    now: i64,
) -> Result<Value, String> {
    if project_id.trim().is_empty() {
        return Err("缺少项目 id".to_string());
    }
    let project = load_project_value(conn, project_id)?;
    let resolved_title = if title.trim().is_empty() {
        project
            .as_ref()
            .map(|value| value_str(value, "title"))
            .unwrap_or_default()
    } else {
        title.trim().to_string()
    };
    let chapter_ids: Vec<String> = project
        .as_ref()
        .map(|value| {
            value
                .get("chapters")
                .and_then(Value::as_array)
                .map(|array| {
                    array
                        .iter()
                        .filter_map(|chapter| {
                            let id = value_str(chapter, "id");
                            (!id.is_empty()).then_some(id)
                        })
                        .collect()
                })
                .unwrap_or_default()
        })
        .unwrap_or_default();
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("删除 AI 项目失败：{error}"))?;
    tx.execute("DELETE FROM ai_chapters WHERE project_id = ?1", params![project_id])
        .map_err(|error| format!("删除 AI 章节失败：{error}"))?;
    tx.execute("DELETE FROM ai_messages WHERE project_id = ?1", params![project_id])
        .map_err(|error| format!("删除 AI 对话失败：{error}"))?;
    tx.execute("DELETE FROM ai_favorites WHERE project_id = ?1", params![project_id])
        .map_err(|error| format!("删除 AI 收藏失败：{error}"))?;
    tx.execute("DELETE FROM ai_projects WHERE id = ?1", params![project_id])
        .map_err(|error| format!("删除 AI 项目失败：{error}"))?;
    tx.execute(
        "INSERT INTO ai_pending_deletes (kind, id, project_id, title, at)
         VALUES ('project', ?1, '', ?2, ?3)
         ON CONFLICT(kind, id, project_id) DO UPDATE SET at = excluded.at, title = excluded.title",
        params![project_id, resolved_title, now],
    )
    .map_err(|error| format!("写入 AI 待删队列失败：{error}"))?;
    tx.execute(
        "DELETE FROM ai_pending_deletes WHERE kind = 'chapter' AND project_id = ?1",
        params![project_id],
    )
    .map_err(|error| format!("清理 AI 待删队列失败：{error}"))?;
    insert_tombstone_tx(&tx, &format!("p-{project_id}"), now)?;
    for chapter_id in &chapter_ids {
        insert_tombstone_tx(&tx, &format!("ch-{chapter_id}"), now)?;
    }
    tx.commit()
        .map_err(|error| format!("删除 AI 项目失败：{error}"))?;
    Ok(json!({
        "ok": true,
        "id": project_id,
        "title": resolved_title,
        "pending": true,
        "had_local_project": project.is_some(),
    }))
}

/// 章节删除：删本地行 + 项目墓碑 + pending 队列 + ch tombstone。
pub(crate) fn store_delete_chapter(
    conn: &Connection,
    project_id: &str,
    chapter_id: &str,
    now: i64,
) -> Result<Value, String> {
    if project_id.trim().is_empty() || chapter_id.trim().is_empty() {
        return Err("缺少项目 id 或章节 id".to_string());
    }
    let mut project = load_project_value(conn, project_id)?;
    let saved = if let Some(value) = project.as_mut() {
        let mut chapters: Vec<Value> = value
            .get("chapters")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|chapter| value_str(chapter, "id") != chapter_id)
            .collect();
        chapters.sort_by_key(|chapter| (value_i64(chapter, "no"), value_str(chapter, "id")));
        let mut tombstones: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
        if let Some(array) = normalize_tombstones_value(value.get("deletedChapters")).as_array() {
            for entry in array {
                if let (Some(id), Some(at)) = (
                    entry.get("id").and_then(Value::as_str),
                    entry.get("at").and_then(Value::as_i64),
                ) {
                    let previous = tombstones.get(id).copied().unwrap_or(0);
                    if at > previous {
                        tombstones.insert(id.to_string(), at);
                    }
                }
            }
        }
        let previous = tombstones.get(chapter_id).copied().unwrap_or(0);
        if now > previous {
            tombstones.insert(chapter_id.to_string(), now);
        }
        let old_updated = value_i64(value, "updatedAt");
        let object = value
            .as_object_mut()
            .ok_or_else(|| "项目不是 JSON 对象".to_string())?;
        object.insert("chapters".to_string(), Value::Array(chapters));
        object.insert(
            "deletedChapters".to_string(),
            normalize_tombstones_value(Some(&Value::Array(
                tombstones
                    .iter()
                    .map(|(id, at)| json!({ "id": id, "at": at }))
                    .collect(),
            ))),
        );
        object.insert("updatedAt".to_string(), json!(now.max(old_updated.saturating_add(1))));
        Some(write_project_raw(conn, value, now)?)
    } else {
        None
    };
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("写入 AI 章节删除失败：{error}"))?;
    tx.execute(
        "INSERT INTO ai_pending_deletes (kind, id, project_id, title, at)
         VALUES ('chapter', ?1, ?2, '', ?3)
         ON CONFLICT(kind, id, project_id) DO UPDATE SET at = excluded.at",
        params![chapter_id, project_id, now],
    )
    .map_err(|error| format!("写入 AI 待删队列失败：{error}"))?;
    insert_tombstone_tx(&tx, &format!("ch-{chapter_id}"), now)?;
    tx.commit()
        .map_err(|error| format!("写入 AI 章节删除失败：{error}"))?;
    Ok(json!({
        "project": saved,
        "pending": true,
        "project_id": project_id,
        "chapter_id": chapter_id,
    }))
}

pub(crate) fn store_read_chapter(
    conn: &Connection,
    project_id: &str,
    chapter_no: i64,
) -> Result<Value, String> {
    let mut statement = conn
        .prepare(
            "SELECT id, no, title, content, summary, source, brief_json, created_at, updated_at
             FROM ai_chapters WHERE project_id = ?1 AND no = ?2 ORDER BY updated_at DESC LIMIT 1",
        )
        .map_err(|error| format!("读取 AI 章节失败：{error}"))?;
    statement
        .query_row(params![project_id, chapter_no], chapter_from_row)
        .optional()
        .map_err(|error| format!("读取 AI 章节失败：{error}"))?
        .ok_or_else(|| format!("AI 业务库里没有项目 {project_id} 的第 {chapter_no} 章"))
}

// ===================== 收藏（ai_favorites） =====================

pub(crate) fn store_list_favorites(
    conn: &Connection,
    project_id: &str,
) -> Result<Vec<Value>, String> {
    let mut statement = conn
        .prepare(
            "SELECT id, text, kind, chapter_no, tags_json, added_at, device, message_id, message_ids_json
             FROM ai_favorites WHERE project_id = ?1 ORDER BY added_at DESC, id ASC",
        )
        .map_err(|error| format!("读取 AI 收藏失败：{error}"))?;
    let rows = statement
        .query_map(params![project_id], |row| {
            let mut object = Map::new();
            object.insert("id".to_string(), json!(row.get::<_, String>(0)?));
            object.insert("text".to_string(), json!(row.get::<_, String>(1)?));
            object.insert("kind".to_string(), json!(row.get::<_, String>(2)?));
            object.insert("chapterNo".to_string(), json!(row.get::<_, i64>(3)?));
            let tags = parse_json_or(row.get::<_, Option<String>>(4)?, json!([]));
            object.insert("tags".to_string(), tags);
            object.insert("addedAt".to_string(), json!(row.get::<_, i64>(5)?));
            object.insert("device".to_string(), json!(row.get::<_, String>(6)?));
            object.insert("messageId".to_string(), json!(row.get::<_, i64>(7)?));
            let message_ids = parse_json_or(row.get::<_, Option<String>>(8)?, json!([]));
            object.insert("messageIds".to_string(), message_ids);
            Ok(Value::Object(object))
        })
        .map_err(|error| format!("读取 AI 收藏失败：{error}"))?;
    let mut list = Vec::new();
    for row in rows {
        list.push(row.map_err(|error| format!("读取 AI 收藏失败：{error}"))?);
    }
    Ok(list)
}

pub(crate) fn store_save_favorite(
    conn: &Connection,
    project_id: &str,
    favorite: &Value,
    now: i64,
) -> Result<Value, String> {
    let id = value_str(favorite, "id");
    if id.is_empty() {
        return Err("收藏缺少 id".to_string());
    }
    let tags = favorite
        .get("tags")
        .filter(|value| value.is_array())
        .cloned()
        .unwrap_or_else(|| json!([]));
    let message_ids = favorite
        .get("messageIds")
        .filter(|value| value.is_array())
        .cloned()
        .unwrap_or_else(|| json!([]));
    let kind = {
        let kind = value_str(favorite, "kind");
        if kind.is_empty() { "like".to_string() } else { kind }
    };
    conn.execute(
        "INSERT INTO ai_favorites
            (id, project_id, text, kind, chapter_no, tags_json, added_at, device, message_id, message_ids_json, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(id) DO UPDATE SET
            project_id = excluded.project_id, text = excluded.text, kind = excluded.kind,
            chapter_no = excluded.chapter_no, tags_json = excluded.tags_json,
            added_at = excluded.added_at, device = excluded.device,
            message_id = excluded.message_id, message_ids_json = excluded.message_ids_json,
            updated_at = excluded.updated_at",
        params![
            id,
            project_id,
            value_str(favorite, "text"),
            kind,
            value_i64(favorite, "chapterNo"),
            serde_json::to_string(&tags).unwrap_or_else(|_| "[]".to_string()),
            value_i64(favorite, "addedAt"),
            value_str(favorite, "device"),
            value_i64(favorite, "messageId"),
            serde_json::to_string(&message_ids).unwrap_or_else(|_| "[]".to_string()),
            now,
        ],
    )
    .map_err(|error| format!("写入 AI 收藏失败：{error}"))?;
    Ok(favorite.clone())
}

pub(crate) fn store_delete_favorite(
    conn: &Connection,
    project_id: &str,
    favorite_id: &str,
) -> Result<Value, String> {
    let deleted = conn
        .execute(
            "DELETE FROM ai_favorites WHERE project_id = ?1 AND id = ?2",
            params![project_id, favorite_id],
        )
        .map_err(|error| format!("删除 AI 收藏失败：{error}"))?;
    Ok(json!({ "ok": true, "deleted": deleted }))
}

// ===================== 待删队列 / 墓碑（remove-wins） =====================

#[derive(Clone, Debug)]
pub(crate) struct PendingDelete {
    pub kind: String,
    pub id: String,
    pub project_id: String,
    pub title: String,
    pub at: i64,
}

pub(crate) fn load_pending_deletes(conn: &Connection) -> Result<Vec<PendingDelete>, String> {
    let mut statement = conn
        .prepare(
            "SELECT kind, id, project_id, COALESCE(title, ''), at
             FROM ai_pending_deletes ORDER BY at ASC, kind ASC, id ASC",
        )
        .map_err(|error| format!("读取 AI 待删队列失败：{error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok(PendingDelete {
                kind: row.get(0)?,
                id: row.get(1)?,
                project_id: row.get(2)?,
                title: row.get(3)?,
                at: row.get(4)?,
            })
        })
        .map_err(|error| format!("读取 AI 待删队列失败：{error}"))?;
    let mut list = Vec::new();
    for row in rows {
        list.push(row.map_err(|error| format!("读取 AI 待删队列失败：{error}"))?);
    }
    Ok(list)
}

pub(crate) fn upsert_pending_delete(
    conn: &Connection,
    kind: &str,
    id: &str,
    project_id: &str,
    title: &str,
    at: i64,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO ai_pending_deletes (kind, id, project_id, title, at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(kind, id, project_id) DO UPDATE SET
            at = MAX(ai_pending_deletes.at, excluded.at),
            title = CASE WHEN excluded.title <> '' THEN excluded.title ELSE ai_pending_deletes.title END",
        params![kind, id, project_id, title, at],
    )
    .map_err(|error| format!("写入 AI 待删队列失败：{error}"))?;
    Ok(())
}

pub(crate) fn clear_pending_delete(
    conn: &Connection,
    kind: &str,
    id: &str,
    project_id: &str,
) -> Result<(), String> {
    conn.execute(
        "DELETE FROM ai_pending_deletes WHERE kind = ?1 AND id = ?2 AND project_id = ?3",
        params![kind, id, project_id],
    )
    .map_err(|error| format!("清理 AI 待删队列失败：{error}"))?;
    Ok(())
}

pub(crate) fn clear_pending_for_project(conn: &Connection, project_id: &str) -> Result<(), String> {
    conn.execute(
        "DELETE FROM ai_pending_deletes
         WHERE (kind = 'project' AND id = ?1) OR (kind = 'chapter' AND project_id = ?1)",
        params![project_id],
    )
    .map_err(|error| format!("清理 AI 待删队列失败：{error}"))?;
    Ok(())
}

pub(crate) fn clear_pending_chapter_by_id(conn: &Connection, chapter_id: &str) -> Result<(), String> {
    conn.execute(
        "DELETE FROM ai_pending_deletes WHERE kind = 'chapter' AND id = ?1",
        params![chapter_id],
    )
    .map_err(|error| format!("清理 AI 待删队列失败：{error}"))?;
    Ok(())
}

pub(crate) fn load_tombstones(
    conn: &Connection,
) -> Result<std::collections::HashMap<String, i64>, String> {
    let mut statement = conn
        .prepare("SELECT key, at FROM ai_tombstones")
        .map_err(|error| format!("读取 AI 墓碑失败：{error}"))?;
    let rows = statement
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
        .map_err(|error| format!("读取 AI 墓碑失败：{error}"))?;
    let mut map = std::collections::HashMap::new();
    for row in rows {
        let (key, at) = row.map_err(|error| format!("读取 AI 墓碑失败：{error}"))?;
        map.insert(key, at);
    }
    Ok(map)
}

pub(crate) fn save_tombstone(conn: &Connection, key: &str, at: i64) -> Result<(), String> {
    conn.execute(
        "INSERT INTO ai_tombstones (key, at) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET at = MAX(ai_tombstones.at, excluded.at)",
        params![key, at],
    )
    .map_err(|error| format!("写入 AI 墓碑失败：{error}"))?;
    Ok(())
}

fn insert_tombstone_tx(
    tx: &rusqlite::Transaction<'_>,
    key: &str,
    at: i64,
) -> Result<(), String> {
    tx.execute(
        "INSERT INTO ai_tombstones (key, at) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET at = MAX(ai_tombstones.at, excluded.at)",
        params![key, at],
    )
    .map_err(|error| format!("写入 AI 墓碑失败：{error}"))?;
    Ok(())
}

pub(crate) fn has_tombstone(conn: &Connection, key: &str) -> Result<bool, String> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM ai_tombstones WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("读取 AI 墓碑失败：{error}"))?;
    Ok(exists.is_some())
}

/// 只清本地项目/章节/对话/收藏行（不改 pending/tombstone；远端 tombstone 合并与测试用）。
pub(crate) fn delete_project_rows(conn: &Connection, project_id: &str) -> Result<(), String> {
    conn.execute("DELETE FROM ai_chapters WHERE project_id = ?1", params![project_id])
        .map_err(|error| format!("删除 AI 章节行失败：{error}"))?;
    conn.execute("DELETE FROM ai_messages WHERE project_id = ?1", params![project_id])
        .map_err(|error| format!("删除 AI 对话行失败：{error}"))?;
    conn.execute("DELETE FROM ai_favorites WHERE project_id = ?1", params![project_id])
        .map_err(|error| format!("删除 AI 收藏行失败：{error}"))?;
    conn.execute("DELETE FROM ai_projects WHERE id = ?1", params![project_id])
        .map_err(|error| format!("删除 AI 项目行失败：{error}"))?;
    Ok(())
}
