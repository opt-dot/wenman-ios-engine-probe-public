#![allow(dead_code, unused_imports)]

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env,
    fs::{self, File},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, bail, Context, Result};

use crate::video_local as vlocal;
use regex::Regex;
use rusqlite::{params, DatabaseName, OptionalExtension};
use sha2::{Digest, Sha256};
/// 让外部（Tauri 层）也能拿到同一个连接类型，避免各处各自依赖 rusqlite。
pub use rusqlite::Connection;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use wenman_convert_poc::{
    make_test_7z, make_test_pdf, pdf_page_count, pdf_to_cbz, pdf_to_cbz_with_progress,
    pdfs_to_cbz, pdfs_to_cbz_with_progress, sevenz_to_cbz, ExtractMode,
};

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn user_version(conn: &Connection) -> Result<i32> {
    Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

/// 当前的 schema 版本。**加迁移时只改这一个数字。**
///
/// 以前这个值散在 `open_db` 的注册块、以及 `cmd_selftest` 里各处写死的断言中
/// （"应为 7"、"应为 11"），于是每加一次迁移，那些断言就会失效 ——
/// 而它们**从来没有被执行过**（当时没有任何调用者），所以这个坑一直没暴露。
/// 现在 `cmd_selftest` 有了 `migration_suite_runs` 这个入口，写死数字会立刻变红，
/// 所以统一收敛到这里。
///
/// ## ⚠️ 已经跑过的迁移**不能改**，只能加新的
///
/// v12 就踩过一次：给 `audio_assets` 补 `title` 列时，我图省事把
/// `migrate_v12` 本身改了（那会儿 v12 还没提交出去，以为"没发布就能改"）。
/// 结果开发机上那个库**已经跑过 v12**，`user_version` 已经是 12，
/// 于是 `if user_version < 12` 不成立、`migrate_v12` 再也不会执行 ——
/// 真机上导入音频直接报 `table audio_assets has no column named title`。
///
/// 教训：**判断"能不能改一个迁移"的依据是"有没有库跑过它"，不是"有没有提交过"。**
/// 开发机上反复跑测试就会留下跑过的库。所以规则就一条：加列/改表一律新开一个版本号。
pub const SCHEMA_VERSION: i32 = 50;

fn set_user_version(conn: &Connection, version: i32) -> Result<()> {
    conn.execute_batch(&format!("PRAGMA user_version = {version};"))?;
    Ok(())
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn schema_v1(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS works (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            work_type   TEXT NOT NULL CHECK (work_type IN ('manga', 'novel')),
            title       TEXT NOT NULL,
            author      TEXT,
            cover_path  TEXT,
            status      TEXT NOT NULL DEFAULT 'active',
            created_at  INTEGER NOT NULL,
            updated_at  INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS volumes (
            id                INTEGER PRIMARY KEY AUTOINCREMENT,
            work_id           INTEGER NOT NULL REFERENCES works(id) ON DELETE CASCADE,
            volume_no         INTEGER NOT NULL,
            title             TEXT,
            page_count        INTEGER NOT NULL DEFAULT 0,
            reading_asset_id  INTEGER,
            original_asset_id INTEGER,
            created_at        INTEGER NOT NULL,
            updated_at        INTEGER NOT NULL,
            UNIQUE(work_id, volume_no)
        );

        CREATE TABLE IF NOT EXISTS chapters (
            id                INTEGER PRIMARY KEY AUTOINCREMENT,
            work_id           INTEGER NOT NULL REFERENCES works(id) ON DELETE CASCADE,
            chapter_no        INTEGER NOT NULL,
            title             TEXT NOT NULL,
            word_count        INTEGER NOT NULL DEFAULT 0,
            reading_asset_id  INTEGER,
            original_asset_id INTEGER,
            created_at        INTEGER NOT NULL,
            updated_at        INTEGER NOT NULL,
            UNIQUE(work_id, chapter_no)
        );

        CREATE TABLE IF NOT EXISTS page_index (
            id                 INTEGER PRIMARY KEY AUTOINCREMENT,
            volume_id          INTEGER NOT NULL REFERENCES volumes(id) ON DELETE CASCADE,
            page_no            INTEGER NOT NULL,
            file_name          TEXT NOT NULL,
            data_offset        INTEGER NOT NULL,
            compressed_size    INTEGER NOT NULL,
            uncompressed_size  INTEGER NOT NULL,
            compression_method INTEGER NOT NULL,
            crc32              INTEGER NOT NULL,
            UNIQUE(volume_id, page_no)
        );

        CREATE TABLE IF NOT EXISTS remote_assets (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            work_id      INTEGER NOT NULL REFERENCES works(id) ON DELETE CASCADE,
            asset_type   TEXT NOT NULL,
            channel_id   INTEGER NOT NULL,
            message_id   INTEGER NOT NULL,
            file_id      TEXT,
            access_hash  INTEGER,
            file_size    INTEGER NOT NULL DEFAULT 0,
            status       TEXT NOT NULL DEFAULT 'active',
            created_at   INTEGER NOT NULL,
            updated_at   INTEGER NOT NULL,
            UNIQUE(work_id, asset_type, channel_id, message_id)
        );

        CREATE TABLE IF NOT EXISTS reading_progress (
            work_id       INTEGER NOT NULL REFERENCES works(id) ON DELETE CASCADE,
            device_id     TEXT NOT NULL,
            position_json TEXT NOT NULL,
            updated_at    INTEGER NOT NULL,
            PRIMARY KEY (work_id, device_id)
        );

        CREATE TABLE IF NOT EXISTS sync_events (
            id                INTEGER PRIMARY KEY AUTOINCREMENT,
            event_type        TEXT NOT NULL,
            entity_id         TEXT NOT NULL,
            payload_json      TEXT NOT NULL,
            device_id         TEXT NOT NULL,
            created_at        INTEGER NOT NULL,
            remote_message_id INTEGER
        );

        CREATE TABLE IF NOT EXISTS jobs (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            job_type     TEXT NOT NULL,
            entity_id    TEXT,
            status       TEXT NOT NULL DEFAULT 'pending',
            payload_json TEXT,
            retry_count  INTEGER NOT NULL DEFAULT 0,
            max_retry    INTEGER NOT NULL DEFAULT 5,
            next_run_at  INTEGER,
            error        TEXT,
            created_at   INTEGER NOT NULL,
            updated_at   INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS settings (
            key        TEXT PRIMARY KEY,
            value      TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );
        "#,
    )?;
    Ok(())
}

fn migrate_v2(conn: &Connection) -> Result<()> {
    for table in ["works", "volumes", "chapters", "remote_assets"] {
        if !column_exists(conn, table, "deleted_at")? {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN deleted_at INTEGER;"))?;
        }
    }

    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS tombstones (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            entity_type TEXT NOT NULL,
            entity_id   TEXT NOT NULL,
            device_id   TEXT NOT NULL,
            deleted_at  INTEGER NOT NULL,
            UNIQUE(entity_type, entity_id)
        );
        "#,
    )?;
    Ok(())
}

fn migrate_v3(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS bookmarks (
            id            TEXT PRIMARY KEY,
            work_id       INTEGER NOT NULL REFERENCES works(id) ON DELETE CASCADE,
            entity_type   TEXT NOT NULL,
            entity_id     TEXT NOT NULL,
            position_json TEXT NOT NULL,
            label         TEXT,
            device_id     TEXT NOT NULL,
            created_at    INTEGER NOT NULL,
            updated_at    INTEGER NOT NULL,
            deleted_at    INTEGER
        );

        CREATE TABLE IF NOT EXISTS annotations (
            id            TEXT PRIMARY KEY,
            work_id       INTEGER NOT NULL REFERENCES works(id) ON DELETE CASCADE,
            entity_type   TEXT NOT NULL,
            entity_id     TEXT NOT NULL,
            position_json TEXT NOT NULL,
            selected_text TEXT,
            note          TEXT,
            device_id     TEXT NOT NULL,
            created_at    INTEGER NOT NULL,
            updated_at    INTEGER NOT NULL,
            deleted_at    INTEGER
        );

        CREATE INDEX IF NOT EXISTS idx_bookmarks_work ON bookmarks(work_id);
        CREATE INDEX IF NOT EXISTS idx_annotations_work ON annotations(work_id);
        "#,
    )?;
    Ok(())
}

fn migrate_v4(conn: &Connection) -> Result<()> {
    if !column_exists(conn, "chapters", "content")? {
        conn.execute_batch(
            "ALTER TABLE chapters ADD COLUMN content TEXT NOT NULL DEFAULT '';",
        )?;
    }
    conn.execute_batch(
        r#"
        CREATE VIRTUAL TABLE IF NOT EXISTS chapters_fts USING fts5(
            title,
            content,
            tokenize='trigram'
        );
        "#,
    )?;
    Ok(())
}

fn migrate_v5(conn: &Connection) -> Result<()> {
    if !column_exists(conn, "works", "metadata_json")? {
        conn.execute_batch("ALTER TABLE works ADD COLUMN metadata_json TEXT;")?;
    }
    if !column_exists(conn, "works", "metadata_source")? {
        conn.execute_batch("ALTER TABLE works ADD COLUMN metadata_source TEXT;")?;
    }
    if !column_exists(conn, "volumes", "metadata_json")? {
        conn.execute_batch("ALTER TABLE volumes ADD COLUMN metadata_json TEXT;")?;
    }
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS metadata_cache (
            query         TEXT NOT NULL,
            provider      TEXT NOT NULL,
            response_json TEXT NOT NULL,
            fetched_at    INTEGER NOT NULL,
            PRIMARY KEY (query, provider)
        );
        "#,
    )?;
    Ok(())
}

fn migrate_v6(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS volume_metadata (
            work_id       INTEGER NOT NULL,
            volume_no     INTEGER NOT NULL,
            title         TEXT,
            cover_url     TEXT,
            provider      TEXT,
            provider_id   TEXT,
            metadata_json TEXT,
            fetched_at    INTEGER NOT NULL,
            PRIMARY KEY (work_id, volume_no)
        );
        "#,
    )?;
    Ok(())
}

fn migrate_v7(conn: &Connection) -> Result<()> {
    if !column_exists(conn, "works", "mangadex_id")? {
        conn.execute_batch("ALTER TABLE works ADD COLUMN mangadex_id TEXT;")?;
    }
    if !column_exists(conn, "works", "chapter_mapping_updated_at")? {
        conn.execute_batch("ALTER TABLE works ADD COLUMN chapter_mapping_updated_at INTEGER;")?;
    }
    if !column_exists(conn, "volumes", "completeness")? {
        conn.execute_batch(
            "ALTER TABLE volumes ADD COLUMN completeness TEXT NOT NULL DEFAULT 'unknown';",
        )?;
    }
    if !column_exists(conn, "volumes", "chapter_count")? {
        conn.execute_batch(
            "ALTER TABLE volumes ADD COLUMN chapter_count INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    if !column_exists(conn, "volumes", "expected_chapter_count")? {
        conn.execute_batch(
            "ALTER TABLE volumes ADD COLUMN expected_chapter_count INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    if !column_exists(conn, "page_index", "chapter_no")? {
        conn.execute_batch("ALTER TABLE page_index ADD COLUMN chapter_no REAL;")?;
    }
    if !column_exists(conn, "page_index", "chapter_title")? {
        conn.execute_batch("ALTER TABLE page_index ADD COLUMN chapter_title TEXT;")?;
    }
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS volume_chapter_map (
            work_id    INTEGER NOT NULL,
            volume_no  INTEGER NOT NULL,
            chapter_no REAL NOT NULL,
            title      TEXT,
            provider   TEXT,
            provider_id TEXT,
            fetched_at INTEGER NOT NULL,
            PRIMARY KEY (work_id, volume_no, chapter_no)
        );
        CREATE INDEX IF NOT EXISTS idx_volume_chapter_map_work
            ON volume_chapter_map(work_id, chapter_no);
        "#,
    )?;
    Ok(())
}

fn migrate_v8(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS assets (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            work_id       INTEGER NOT NULL REFERENCES works(id) ON DELETE CASCADE,
            unit_type     TEXT NOT NULL CHECK (unit_type IN ('volume', 'chapter')),
            unit_key      TEXT NOT NULL,
            volume_no     INTEGER,
            chapter_no    REAL,
            chapter_title TEXT,
            source_path   TEXT,
            asset_path    TEXT NOT NULL,
            asset_format  TEXT NOT NULL DEFAULT 'cbz',
            page_count    INTEGER NOT NULL DEFAULT 0,
            cover_page    INTEGER NOT NULL DEFAULT 0,
            cover_path    TEXT,
            content_hash  TEXT,
            metadata_json TEXT,
            status        TEXT NOT NULL DEFAULT 'local',
            created_at    INTEGER NOT NULL,
            updated_at    INTEGER NOT NULL,
            deleted_at    INTEGER,
            UNIQUE(work_id, unit_key)
        );

        CREATE TABLE IF NOT EXISTS asset_chapters (
            asset_id      INTEGER NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
            chapter_no    REAL NOT NULL,
            chapter_title TEXT,
            page_start    INTEGER NOT NULL,
            page_end      INTEGER NOT NULL,
            PRIMARY KEY (asset_id, chapter_no)
        );

        CREATE TABLE IF NOT EXISTS chapter_covers (
            work_id       INTEGER NOT NULL REFERENCES works(id) ON DELETE CASCADE,
            volume_no     INTEGER NOT NULL,
            chapter_key   TEXT NOT NULL,
            chapter_no    REAL,
            chapter_title TEXT,
            cover_path    TEXT NOT NULL,
            source        TEXT NOT NULL DEFAULT 'first_page',
            updated_at    INTEGER NOT NULL,
            PRIMARY KEY (work_id, volume_no, chapter_key)
        );
        "#,
    )?;

    if !column_exists(conn, "page_index", "asset_id")? {
        conn.execute_batch("ALTER TABLE page_index ADD COLUMN asset_id INTEGER REFERENCES assets(id);")?;
    }

    conn.execute_batch(
        r#"
        CREATE INDEX IF NOT EXISTS idx_assets_work ON assets(work_id);
        CREATE INDEX IF NOT EXISTS idx_assets_unit ON assets(work_id, unit_type);
        CREATE INDEX IF NOT EXISTS idx_asset_chapters_asset ON asset_chapters(asset_id);
        CREATE INDEX IF NOT EXISTS idx_chapter_covers_work ON chapter_covers(work_id);
        CREATE INDEX IF NOT EXISTS idx_page_index_asset ON page_index(asset_id);
        "#,
    )?;
    Ok(())
}

fn table_exists(conn: &Connection, table: &str) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        params![table],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// v9：把"检索到的元数据"按**字段**存下来，而不是按"整套候选"存。
///
/// 用户的想法（原话大意）：检索到的元数据都要保存，但按套存会有很多重复数据，
/// 应该按类存 —— 封面一类、作者一类、页数/卷数/简介各一类，
/// 这样想换哪一部分就单独换哪一部分。
///
/// 去重规则：
/// * 封面：同一个字段值可能来自不同源，用 `hash`（图片内容哈希）判重，同一张图只存一份；
/// * 文本：按 (work_id, field, value) 唯一。
fn migrate_v9(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS metadata_options (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            work_id     INTEGER NOT NULL,
            field       TEXT NOT NULL,
            value       TEXT NOT NULL,
            source      TEXT NOT NULL DEFAULT '',
            score       REAL NOT NULL DEFAULT 0,
            hash        TEXT,
            local_path  TEXT,
            message_id  INTEGER,
            is_current  INTEGER NOT NULL DEFAULT 0,
            updated_at  INTEGER NOT NULL,
            UNIQUE(work_id, field, value)
        );
        CREATE INDEX IF NOT EXISTS idx_metadata_options_work
            ON metadata_options(work_id, field);
        "#,
    )?;
    Ok(())
}

fn ensure_indexes(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE INDEX IF NOT EXISTS idx_volumes_work ON volumes(work_id);
        CREATE INDEX IF NOT EXISTS idx_chapters_work ON chapters(work_id);
        CREATE INDEX IF NOT EXISTS idx_page_index_volume ON page_index(volume_id);
        CREATE INDEX IF NOT EXISTS idx_remote_assets_work ON remote_assets(work_id);
        CREATE INDEX IF NOT EXISTS idx_sync_events_id ON sync_events(id);
        CREATE INDEX IF NOT EXISTS idx_jobs_status ON jobs(status, job_type);
        CREATE INDEX IF NOT EXISTS idx_works_deleted ON works(deleted_at);
        CREATE INDEX IF NOT EXISTS idx_volumes_deleted ON volumes(deleted_at);
        CREATE INDEX IF NOT EXISTS idx_jobs_type ON jobs(job_type);
        CREATE INDEX IF NOT EXISTS idx_jobs_entity ON jobs(job_type, entity_id);
        "#,
    )?;
    // P08-2 / META-16：历史上重复的 jobs 行会让唯一索引静默创建失败，随后所有
    // ON CONFLICT(job_type, entity_id) 写入都失效。先尝试建；失败时按最新行去重再建，
    // 仍然失败则显式报错，绝不继续运行在“看起来有索引、其实没有”的状态。
    let unique_index = conn.execute_batch(
        "DROP INDEX IF EXISTS idx_jobs_upload_unique;
         CREATE UNIQUE INDEX IF NOT EXISTS idx_jobs_unique ON jobs(job_type, entity_id);",
    );
    if unique_index.is_err() {
        let _ = conn.execute(
            "DELETE FROM jobs
              WHERE id NOT IN (
                  SELECT MAX(id) FROM jobs GROUP BY job_type, entity_id
              )",
            [],
        );
        conn.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_jobs_unique ON jobs(job_type, entity_id);",
        )?;
    }
    Ok(())
}

/// v10：每一页的真实像素尺寸（前端量到就写回来，下次直接读 —— 不用再估）
fn migrate_v10(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS page_metrics (
            asset_path TEXT NOT NULL,
            page_name  TEXT NOT NULL,
            width      INTEGER NOT NULL,
            height     INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (asset_path, page_name)
        );
        "#,
    )?;
    Ok(())
}

/// v11：音频支持（第一步 —— 纯附加，不重建任何表）。
///
/// 音频功能需要两处 schema 变化，按风险从低到高分两步做：
///
/// 1. **本迁移（v11）**：给 `works` 加 `ambient_color` 列，存封面主色。
///    环境光是播放界面最核心的视觉机制，而它需要"每首歌一个主色"。
///    放在独立列而不是 `metadata_json` 里，因为它是**渲染路径上的高频读取**
///    （每次切曲都要），单独一列便于索引、也避免每次解析 JSON。
///    计算时机与封面缩略图生成同一步（`covers/<work_id>/`），成本几乎为零。
///
/// 2. **`assets.unit_type` 的 CHECK 约束**：现有取值是 `('volume','chapter')`，
///    音频需要 `('track','episode')`。SQLite 改不了 CHECK，必须重建 `assets` 表
///    （它没有 CASCADE 子表，重建安全）。
///
/// **本次刻意不动 `works.work_type` 的 CHECK**（取值仍是 `('manga','novel')`）：
/// `works` 有 `volumes` / `chapters` / `assets` 等带 `ON DELETE CASCADE` 的子表，
/// 重建它一旦 `PRAGMA foreign_keys` 处于开启状态，会**连子表数据一起删掉**。
/// 风险远大于收益，所以音频作品先用 `work_type='novel'` 表示，
/// 音乐与播客靠 `assets.asset_format`（自由字段，已有）区分。
/// 若将来确实需要区分作品类型，应单独设计一次带完整性校验的迁移。
fn migrate_v11(conn: &Connection) -> Result<()> {
    if !column_exists(conn, "works", "ambient_color")? {
        conn.execute_batch("ALTER TABLE works ADD COLUMN ambient_color TEXT;")?;
    }
    Ok(())
}

/// v12：音频单开两张表（`audio_works` + `audio_assets`）。
///
/// ## 为什么单开表，而不是复用 `works` / `assets`
///
/// 三条路都评估过，选这条的理由：
///
/// 1. **改 `works.work_type` 的 CHECK** —— 要重建 `works`，而它有 `volumes` /
///    `chapters` / `assets` 等带 `ON DELETE CASCADE` 的子表。重建时只要
///    `PRAGMA foreign_keys` 是开的，**子表数据会被一起删掉**。风险不可接受。
/// 2. **塞进现有表、音频写成 `work_type='novel'`**（v11 当时的权宜做法）——
///    不用迁移，但会让音频作品**以"小说"的身份出现在书架里**：前端多处按
///    `work_type !== 'manga'` 就渲染成小说（`PosterWall.tsx` / `WorkDetail.tsx` /
///    `MobileRemoteLibrary.tsx`），而且 `assets.unit_type` 的 CHECK 只认
///    `('volume','chapter')`，音频的"曲目/单集"仍然塞不进去。
/// 3. ✅ **音频单开两张表** —— 本迁移只做 `CREATE TABLE`，**一行既有数据都不碰**，
///    所以既没有重建表的 CASCADE 风险，也不会污染漫画/小说的语义。
///
/// ## 与既有表的关系（刻意不复用的地方）
///
/// - **不复用 `remote_assets`**：它按 work_id + asset_type 组织，唯一键是
///   `(work_id, asset_type, channel_id, message_id)`，而远程回写处把 asset_type
///   写死成 `'cbz'`。音频硬塞进去会撞唯一键。所以远程定位内联在
///   `audio_assets.remote_channel_id` / `remote_message_id` 两列。
/// - **封面不放 `covers/<id>/`**：那个目录按 work_id 命名，两张表的 id 会撞
///   （漫画的 5 号与音频的 5 号会落进同一个目录）。改用独立的
///   `audio_covers/<audio_work_id>/`，与既有的 `novel_covers/` / `remote_covers/`
///   同一思路。
/// - **播客不建章节模型**：产品形态是"单集音频、同一个组合连续出"，
///   所以 `unit_type='episode'` + `series_key` 分组即可。
/// - **不做转码**：原始无损文件直传（192kHz/24bit 原样保留），
///   本迁移不引入任何码率/目标格式字段。
fn migrate_v12(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS audio_works (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            content_kind  TEXT NOT NULL CHECK (content_kind IN ('music', 'podcast')),
            title         TEXT NOT NULL,
            album_artist  TEXT,
            year          INTEGER,
            genre         TEXT,
            series_key    TEXT,
            ambient_color TEXT,
            cover_path    TEXT,
            metadata_json TEXT,
            created_at    INTEGER NOT NULL,
            updated_at    INTEGER NOT NULL,
            deleted_at    INTEGER
        );

        CREATE INDEX IF NOT EXISTS idx_audio_works_kind
            ON audio_works(content_kind, deleted_at);

        CREATE TABLE IF NOT EXISTS audio_assets (
            id                INTEGER PRIMARY KEY AUTOINCREMENT,
            audio_work_id     INTEGER NOT NULL
                              REFERENCES audio_works(id) ON DELETE CASCADE,
            unit_type         TEXT NOT NULL CHECK (unit_type IN ('track', 'episode')),
            artist            TEXT,
            -- 显示用曲名。**可以为空**：文件名才是身份（UNIQUE 靠它），
            -- 标题只是给人看的，缺标签时回退到文件名即可。
            title             TEXT,
            disc_no           INTEGER,
            track_no          INTEGER,
            duration_secs     REAL,
            sample_rate       INTEGER,
            bit_depth         INTEGER,
            channels          INTEGER,
            bitrate_kbps      INTEGER,
            local_path        TEXT NOT NULL,
            file_name         TEXT NOT NULL,
            file_size         INTEGER NOT NULL,
            content_hash      TEXT,
            cover_mime        TEXT,
            cover_bytes       INTEGER,
            lyrics_json       TEXT,
            remote_channel_id INTEGER,
            remote_message_id INTEGER,
            status            TEXT NOT NULL DEFAULT 'local',
            created_at        INTEGER NOT NULL,
            updated_at        INTEGER NOT NULL,
            deleted_at        INTEGER,
            UNIQUE(audio_work_id, file_name)
        );

        CREATE INDEX IF NOT EXISTS idx_audio_assets_work
            ON audio_assets(audio_work_id, deleted_at);
        -- 排序用，**刻意不做 UNIQUE**：真实素材里"缺曲号"和"曲号重复"都是常态
        -- （实测 207 个文件里标题/艺术家就各有 2 个缺失），一旦加了唯一约束，
        -- 这些文件连导入都不进去。曲号是给人看的排序依据，不是身份。
        CREATE INDEX IF NOT EXISTS idx_audio_assets_order
            ON audio_assets(audio_work_id, disc_no, track_no);
        CREATE INDEX IF NOT EXISTS idx_audio_assets_remote
            ON audio_assets(remote_channel_id, remote_message_id);
        "#,
    )?;
    // ⚠️ 这里**不要**再 ALTER 补 title：上面那条 CREATE TABLE 已经带 title 了。
    //
    // 同一列补两次是这次真机事故的根源。补列只放在**新开的版本号**里（见 v13）。
    Ok(())
}

/// v13：给 `audio_assets` 补 `title` 列（显示用曲名）。
///
/// 为什么需要单独一个版本，而不是改 v12：开发机上的库**已经跑过 v12**，
/// `user_version` 已是 12，`migrate_v12` 再也不会执行 ——
/// 真机导入音频时报 `table audio_assets has no column named title`。
///
/// `title` 与 `file_name` 的分工：**文件名是身份**（`UNIQUE(audio_work_id,
/// file_name)` 靠它），`title` 只是给人看的显示名，可以为空
/// （缺标签时回退到文件名）。
fn migrate_v13(conn: &Connection) -> Result<()> {
    if !column_exists(conn, "audio_assets", "title")? {
        conn.execute_batch("ALTER TABLE audio_assets ADD COLUMN title TEXT;")?;
    }
    Ok(())
}

/// v14：音频专辑加 `cover_thumb`（封面缩略图，数据 URL）。
///
/// ## 为什么把缩略图存进库
///
/// 封面文件是**磁盘上的路径**，而路径在两端的含义不同（桌面端有原文件、
/// 手机上有这个路径也没有文件）。要让手机也显示封面，要么同步文件、
/// 要么走 Tauri 的 asset 协议、要么把图**塞进数据本身**。
///
/// 前两条都要动基础设施；第三条最直接：一张 160px 的 JPEG 缩略图约 6–10KB，
/// base64 后约 8–14KB。存成列之后：
///   · UI 直接 `<img src={dataUrl}>` —— 不碰文件系统、不碰协议、不碰权限
///   · 跟着同步索引一起走，手机自动就有（**不用单独传文件**）
///   · 列表滚动时不用等磁盘 I/O
///
/// 原图仍然保留在 `audio_covers/<id>/cover.jpg`（播放页要看大图时用），
/// 这一列只是给列表用的缩略图。
fn migrate_v14(conn: &Connection) -> Result<()> {
    if !column_exists(conn, "audio_works", "cover_thumb")? {
        conn.execute_batch("ALTER TABLE audio_works ADD COLUMN cover_thumb TEXT;")?;
    }
    Ok(())
}

/// v15：曲目加 `lyrics`（内嵌歌词正文）。
///
/// ## 为什么歌词存在**曲目**上，而缩略图存在**专辑**上
///
/// 因为数据本来就是这么来的：歌词是每个音频文件自己的标签（FLAC 的
/// `LYRICS` Vorbis comment / MP3 的 `USLT` 帧），一首一个；
/// 而封面我们只取「专辑封面」，同专辑所有曲目共用一张。
///
/// `audio::lyrics()` 实测在 `E:\音频\慢` 上 **203 / 209** 命中，
/// 平均 1202 字符 —— 都是 LRC 格式（`[00:12.34]词`），所以存原文即可，
/// 解析时间轴的活放在 UI 侧（列表/歌词页各取所需，也不用为格式变化改库）。
///
/// ⚠️ 大小：203 条 × 1.2 KB ≈ 244 KB 纯文本。**跟着同步索引走是可以接受的**，
/// 但如果以后歌词量级上到万首，就要改成"按需从 Telegram 拉"而不是下发。
fn migrate_v15(conn: &Connection) -> Result<()> {
    if !column_exists(conn, "audio_assets", "lyrics")? {
        conn.execute_batch("ALTER TABLE audio_assets ADD COLUMN lyrics TEXT;")?;
    }
    Ok(())
}

/// v47：音频校验基础字段。
///
/// - `uid`：跨设备稳定身份。替换上传会换 remote_message_id，但 uid 不变；
///   设备同步先按 uid 认人，避免“同一个文件更新”被当成新文件。
/// - `song_key`：逻辑歌曲规范化标识，用于把同一首歌的不同版本分组；
///   只参与版本展示/默认源选择，不用于删除。
/// - `source_preferred`：版本组默认源标记（FLAC 优先）。
/// - `duplicate_of`：精确重复的保留目标；非空行不进入同步索引。
/// - `file_mtime`：本地文件修改时间，用于识别外部修改后的更新。
///
/// 迁移必须幂等：旧库可能已经部分补过列。
fn migrate_v47(conn: &Connection) -> Result<()> {
    for (column, ddl) in [
        ("uid", "ALTER TABLE audio_assets ADD COLUMN uid TEXT;"),
        (
            "song_key",
            "ALTER TABLE audio_assets ADD COLUMN song_key TEXT;",
        ),
        (
            "source_preferred",
            "ALTER TABLE audio_assets ADD COLUMN source_preferred INTEGER NOT NULL DEFAULT 0;",
        ),
        (
            "duplicate_of",
            "ALTER TABLE audio_assets ADD COLUMN duplicate_of INTEGER;",
        ),
        (
            "file_mtime",
            "ALTER TABLE audio_assets ADD COLUMN file_mtime INTEGER;",
        ),
    ] {
        if !column_exists(conn, "audio_assets", column)? {
            // 多个启动线程可能同时 open_db()，列的检查和 ALTER 之间存在竞态。
            // 另一条连接先补上同一列时 SQLite 会报 duplicate column name；
            // 这等价于“列已存在”，不能拿它当启动失败抛出（v47 曾因此在真机日志里刷
            // duplicate column name: duplicate_of，随后跳过 telegram.json 迁移）。
            match conn.execute_batch(ddl) {
                Ok(()) => {}
                Err(error) if error.to_string().contains("duplicate column name") => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    // 用 randomblob 补 uid；后缀拼上 id，保证老库里每行都不会撞唯一索引。
    conn.execute(
        "UPDATE audio_assets
            SET uid = lower(hex(randomblob(12))) || printf('%08x', id)
          WHERE uid IS NULL OR TRIM(uid) = ''",
        [],
    )?;
    conn.execute_batch(
        r#"
        CREATE UNIQUE INDEX IF NOT EXISTS idx_audio_assets_uid
            ON audio_assets(uid);
        CREATE INDEX IF NOT EXISTS idx_audio_assets_song_key
            ON audio_assets(song_key);
        "#,
    )?;

    // 升级后的第一次校验要跑一次；之后由音频事件置 dirty。
    conn.execute(
        "INSERT INTO settings(key, value, updated_at) VALUES (?1, '1', ?2)
         ON CONFLICT(key) DO NOTHING",
        params!["audio.validation.dirty", now_ms()],
    )?;
    Ok(())
}

// ============================================================================
// v5.1 音频专辑稳定身份（audio schema 2）
// ============================================================================
//
// ## 为什么需要稳定专辑 ID
//
// v5 的专辑 key 是内容哈希：`album:sha256(content_kind \x1f title \x1f album_artist)`。
// 只要改名/换艺术家，key 就变了 —— 旧 key 要么被删成永久墓碑（改回原名就复活不了），
// 要么永久滞留在 engine 里；删除后重建同名专辑还会撞上旧 key 的墓碑。
//
// v5.1 起：
// - `audio_works.album_uid` 是专辑的稳定身份（UUID），改名/换艺术家不动它；
// - engine 里的专辑实体 key 改为 `album:<album_uid>`；
// - 旧 key 只在迁移/诊断时出现：`audio_album_ids(legacy_key -> album_uid)` 是旧 key
//   的迁移映射表。旧 key → uid 用**确定性**派生（同一旧 key 在任何设备/任何次数都
//   得到同一个 uid），这样多台设备各自离线迁移同一张旧专辑也能落到同一个新 key；
// - 删除后重建 / v48 之后新导入的专辑拿**随机** UUIDv4：绝不复用已删除专辑的 uid，
//   旧 key 的墓碑不会被新专辑“复活”。

/// 旧 v5 专辑 key：`album:<sha256(content_kind \x1f title \x1f album_artist)>`。
///
/// v5.1 起它只作为 `legacy_key`（迁移/诊断）存在；新专辑实体 key 一律 `album:<album_uid>`。
pub fn audio_album_legacy_key(content_kind: &str, title: &str, album_artist: Option<&str>) -> String {
    let canonical = format!(
        "{}\u{1f}{}\u{1f}{}",
        content_kind,
        title,
        album_artist.unwrap_or("")
    );
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    format!("album:{:x}", hasher.finalize())
}

fn format_uuid_bytes(bytes: &[u8], version: u8) -> String {
    let mut b = [0u8; 16];
    for (slot, value) in b.iter_mut().zip(bytes.iter()) {
        *slot = *value;
    }
    b[6] = (b[6] & 0x0f) | (version << 4);
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|value| format!("{value:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// 旧 key → 固定 `album_uid`（确定性 UUIDv5 风格，sha256 派生）。
///
/// 同一 `legacy_key` 永远得到同一 uid；不依赖随机数，所以不同设备各自迁移同一张
/// 旧专辑时会得到同一个新 key（`album:<uid>`）。
pub fn audio_album_uid_from_legacy_key(legacy_key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"wenman.audio.album.uid.v5.1\0");
    hasher.update(legacy_key.as_bytes());
    let digest = hasher.finalize();
    format_uuid_bytes(&digest[..16], 5)
}

/// 新专辑的随机 `album_uid`（UUIDv4）。
///
/// 只给 v48 之后新建的作品、以及同一旧 key 下多出来的作品用：删除后重建必须拿到
/// 新 uid，不能复用旧 key 的 uid（否则会撞旧 key 墓碑 / 让已删除专辑复活）。
/// 用 SQLite `randomblob` 生成，避免给 wenman-core 增加 uuid 依赖。
pub fn new_audio_album_uid(conn: &Connection) -> Result<String> {
    let bytes: Vec<u8> = conn.query_row("SELECT randomblob(16)", [], |row| row.get(0))?;
    Ok(format_uuid_bytes(&bytes, 4))
}

/// `album:<uuid>` 形式的新 key 判定（旧 key 是 64 位 hex，没有连字符）。
pub fn is_audio_album_uid_key(key: &str) -> bool {
    let Some(rest) = key.strip_prefix("album:") else {
        return false;
    };
    rest.len() == 36
        && rest.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// 查旧 key 当前映射的 `album_uid`（`audio_album_ids` 是唯一权威）。
pub fn audio_album_uid_by_legacy_key(conn: &Connection, legacy_key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT album_uid FROM audio_album_ids WHERE legacy_key = ?1",
            params![legacy_key],
            |row| row.get(0),
        )
        .optional()?)
}

/// 查某个 `album_uid` 对应的旧 key（逆查，用于实体 fields 的 `legacy_key`）。
pub fn audio_album_legacy_key_by_uid(conn: &Connection, album_uid: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT legacy_key FROM audio_album_ids WHERE album_uid = ?1",
            params![album_uid],
            |row| row.get(0),
        )
        .optional()?)
}

/// 列出所有已登记的旧 key（v5.1 音频桥判断“旧 key 已有主/已删”用）。
pub fn audio_album_legacy_keys(conn: &Connection) -> Result<Vec<String>> {
    let mut statement = conn.prepare("SELECT legacy_key FROM audio_album_ids ORDER BY legacy_key")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// `album_uid -> legacy_key` 逆查表（构建 v5.1 基线时回退旧基线用）。
pub fn audio_album_uid_to_legacy_map(conn: &Connection) -> Result<HashMap<String, String>> {
    let mut statement = conn.prepare("SELECT album_uid, legacy_key FROM audio_album_ids")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (uid, legacy_key) = row?;
        out.insert(uid, legacy_key);
    }
    Ok(out)
}

/// 记一条旧 key → uid 映射（只插不改：同一旧 key 永远映射同一 uid）。
///
/// 返回映射表里的权威 uid；如果旧 key 已有映射，返回已有值、不覆盖。
pub fn record_audio_album_legacy_mapping(
    conn: &Connection,
    legacy_key: &str,
    album_uid: &str,
) -> Result<String> {
    if let Some(existing) = audio_album_uid_by_legacy_key(conn, legacy_key)? {
        return Ok(existing);
    }
    conn.execute(
        "INSERT OR IGNORE INTO audio_album_ids(legacy_key, album_uid, created_ms)
         VALUES (?1, ?2, ?3)",
        params![legacy_key, album_uid, now_ms()],
    )?;
    audio_album_uid_by_legacy_key(conn, legacy_key)?
        .ok_or_else(|| anyhow!("audio_album_ids 写入后读不到旧 key {legacy_key}"))
}

/// 查旧 key 的固定 uid；没有映射就按确定性算法生成并落表（跨设备一致）。
pub fn ensure_audio_album_legacy_mapping(conn: &Connection, legacy_key: &str) -> Result<String> {
    if let Some(uid) = audio_album_uid_by_legacy_key(conn, legacy_key)? {
        return Ok(uid);
    }
    let uid = audio_album_uid_from_legacy_key(legacy_key);
    record_audio_album_legacy_mapping(conn, legacy_key, &uid)
}

/// 按稳定 `album_uid` 找本地作品行：返回 `(work_id, 是否已软删)`。
///
/// 同一 uid 正常只有一行（部分唯一索引保证）；防御性地把活跃行排前面。
pub fn audio_work_row_by_album_uid(conn: &Connection, album_uid: &str) -> Result<Option<(i64, bool)>> {
    Ok(conn
        .query_row(
            "SELECT id, deleted_at FROM audio_works WHERE album_uid = ?1
             ORDER BY (deleted_at IS NULL) DESC, id LIMIT 1",
            params![album_uid],
            |row| {
                let id: i64 = row.get(0)?;
                let deleted: Option<i64> = row.get(1)?;
                Ok((id, deleted.is_some()))
            },
        )
        .optional()?)
}

/// 读作品的稳定 `album_uid`（旧行可能为 NULL，桥接层会在读取前补齐）。
pub fn audio_work_album_uid(conn: &Connection, audio_work_id: i64) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT album_uid FROM audio_works WHERE id = ?1",
            params![audio_work_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty()))
}

/// 新建一张带稳定 `album_uid` 的音频作品（远端应用/迁移采纳用；不做自然键查重）。
pub fn insert_audio_work_with_album_uid(
    conn: &Connection,
    content_kind: &str,
    title: &str,
    album_artist: Option<&str>,
    album_uid: &str,
) -> Result<i64> {
    let now = now_ms();
    conn.execute(
        "INSERT INTO audio_works(content_kind, title, album_artist, album_uid, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
        params![content_kind, title, album_artist, album_uid, now],
    )?;
    Ok(conn.last_insert_rowid())
}

/// v48：音频专辑稳定身份（v5.1 audio schema 2）。
///
/// 迁移内容（只加列/表 + 给存量作品补 uid，绝不删改业务字段）：
/// 1. `audio_works.album_uid TEXT`；部分唯一索引 `idx_audio_works_album_uid`；
/// 2. `audio_album_ids(legacy_key PK, album_uid UNIQUE, created_ms)`：旧 key → uid；
/// 3. 对打开库时**已经存在**的作品（含软删行）按当前旧 key 分组分配 uid：
///    - 每组第一行（同组里已软删的更早存在优先，其次 id 最小）拿旧 key 的确定性 uid，
///      并写入 `audio_album_ids`；这就是“旧 key 固定 uid”；
///    - 同一旧 key 下多出来的行（旧 v5 的“删除后重建”/重复活跃）拿独立确定性 uid
///      （`legacy_key#work:<id>`），既满足 `album_uid` 唯一，又保证删除后重建不复用旧 uid；
/// 4. 之后新建的作品 `album_uid` 保持 NULL，由 v5.1 音频桥在下一轮对账时分配随机
///    UUIDv4 —— 那是“新专辑/重建专辑”，必须拿新 uid。
///
/// 幂等：只处理 `album_uid` 为空的行；重复执行不会改已分配的 uid。
fn migrate_v48(conn: &Connection) -> Result<()> {
    if !column_exists(conn, "audio_works", "album_uid")? {
        match conn.execute_batch("ALTER TABLE audio_works ADD COLUMN album_uid TEXT;") {
            Ok(()) => {}
            Err(error) if error.to_string().contains("duplicate column name") => {}
            Err(error) => return Err(error.into()),
        }
    }
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS audio_album_ids (
            legacy_key TEXT PRIMARY KEY,
            album_uid  TEXT UNIQUE NOT NULL,
            created_ms INTEGER NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_audio_works_album_uid
            ON audio_works(album_uid) WHERE album_uid IS NOT NULL;
        "#,
    )?;

    let mut pending: Vec<(i64, String, String, Option<String>, bool)> = Vec::new();
    {
        let mut statement = conn.prepare(
            "SELECT id, content_kind, title, album_artist, deleted_at FROM audio_works
             WHERE album_uid IS NULL OR TRIM(album_uid) = ''",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let content_kind: String = row.get(1)?;
            let title: String = row.get(2)?;
            let album_artist: Option<String> = row.get(3)?;
            let deleted_at: Option<i64> = row.get(4)?;
            pending.push((id, content_kind, title, album_artist, deleted_at.is_some()));
        }
    }
    if pending.is_empty() {
        return Ok(());
    }

    let tx = conn.unchecked_transaction()?;
    let mut groups: BTreeMap<String, Vec<(i64, bool)>> = BTreeMap::new();
    for (id, content_kind, title, album_artist, deleted) in pending {
        let legacy_key = audio_album_legacy_key(&content_kind, &title, album_artist.as_deref());
        groups.entry(legacy_key).or_default().push((id, deleted));
    }
    let now = now_ms();
    for (legacy_key, mut members) in groups {
        // 同组：已软删的更早存在（旧 v5 删除后重建），排在前面拿旧 key 的 uid；
        // 活跃的/后来的拿独立 uid。
        members.sort_by_key(|(id, deleted)| (!*deleted, *id));
        let mapped: Option<String> = tx
            .query_row(
                "SELECT album_uid FROM audio_album_ids WHERE legacy_key = ?1",
                params![legacy_key],
                |row| row.get(0),
            )
            .optional()?;
        // 映射指向的 uid 是否已经被别的作品占用（迁移中断后重跑/异常数据）。
        let mapped_taken = match &mapped {
            Some(uid) => tx
                .query_row(
                    "SELECT id FROM audio_works WHERE album_uid = ?1 LIMIT 1",
                    params![uid],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .is_some(),
            None => false,
        };
        for (index, (id, _deleted)) in members.iter().enumerate() {
            let uid = if index == 0 && !mapped_taken {
                mapped
                    .clone()
                    .unwrap_or_else(|| audio_album_uid_from_legacy_key(&legacy_key))
            } else {
                audio_album_uid_from_legacy_key(&format!("{legacy_key}#work:{id}"))
            };
            tx.execute(
                "UPDATE audio_works SET album_uid = ?2 WHERE id = ?1",
                params![id, uid],
            )?;
            if index == 0 && !mapped_taken && mapped.is_none() {
                tx.execute(
                    "INSERT OR IGNORE INTO audio_album_ids(legacy_key, album_uid, created_ms)
                     VALUES (?1, ?2, ?3)",
                    params![legacy_key, uid, now],
                )?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

/// v49：音频实体增加本地来源标签（`sync_origin`: local = 本机创建，remote = 远端同步落地）。
///
/// v5.1 音频桥会让两端各自为缺专辑的音轨生成专辑投影；如果远端同步落地产物
/// 被接收端再次当作本地新建发布，两端会同时用 `base_rev 0` 创建同一个专辑，
/// 触发乐观并发冲突。来源标签只存本机、不进入同步字段，由音频桥识别是否应
/// 发布“创建”。
///
/// 旧数据只做一次回填：没有本地文件的音轨视为远端落地；全部活跃音轨都没有
/// 本地文件的专辑视为远端投影。此后由导入（默认 local）和远端应用（显式 remote）
/// 写入，不再依赖 local_path 推断。
fn migrate_v49(conn: &Connection) -> Result<()> {
    if !column_exists(conn, "audio_works", "sync_origin")? {
        match conn.execute_batch(
            "ALTER TABLE audio_works ADD COLUMN sync_origin TEXT NOT NULL DEFAULT 'local';",
        ) {
            Ok(()) => {}
            Err(error) if error.to_string().contains("duplicate column name") => {}
            Err(error) => return Err(error.into()),
        }
    }
    if !column_exists(conn, "audio_assets", "sync_origin")? {
        match conn.execute_batch(
            "ALTER TABLE audio_assets ADD COLUMN sync_origin TEXT NOT NULL DEFAULT 'local';",
        ) {
            Ok(()) => {}
            Err(error) if error.to_string().contains("duplicate column name") => {}
            Err(error) => return Err(error.into()),
        }
    }
    conn.execute_batch(
        r#"
        UPDATE audio_assets
           SET sync_origin = 'remote'
         WHERE sync_origin = 'local'
           AND TRIM(IFNULL(local_path, '')) = '';

        UPDATE audio_works
           SET sync_origin = 'remote'
         WHERE sync_origin = 'local'
           AND EXISTS (
               SELECT 1 FROM audio_assets a
                WHERE a.audio_work_id = audio_works.id
                  AND a.deleted_at IS NULL
           )
           AND NOT EXISTS (
               SELECT 1 FROM audio_assets a
                WHERE a.audio_work_id = audio_works.id
                  AND a.deleted_at IS NULL
                  AND TRIM(IFNULL(a.local_path, '')) <> ''
           );
        "#,
    )?;
    Ok(())
}

/// v5.2：视频共享活动表。一个视频一行，供 v5 `video_activity` 域桥接和 UI 读取。
///
/// `sync_video_views` / `sync_video_play` / `sync_video_local` 只作为首次播种来源，
/// 之后共享观看数、续播、最近播放与置顶/隐藏均以本表为准。
fn migrate_v50(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS sync_v5_video_activity (
            key                 TEXT PRIMARY KEY,
            views_total         INTEGER NOT NULL DEFAULT 0,
            last_played_at      INTEGER NOT NULL DEFAULT 0,
            position_ms         INTEGER NOT NULL DEFAULT 0,
            position_updated_at INTEGER NOT NULL DEFAULT 0,
            pinned              INTEGER NOT NULL DEFAULT 0,
            hidden              INTEGER NOT NULL DEFAULT 0,
            updated_at          INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_sync_v5_video_activity_updated
            ON sync_v5_video_activity(updated_at);
        "#,
    )?;
    Ok(())
}

// ============================================================================
// 音频：读写
// ============================================================================

/// `audio_works.content_kind` 的两个合法取值。
pub const AUDIO_KIND_MUSIC: &str = "music";
/// 音频元数据刮削任务的 job_type。
pub const AUDIO_ENRICH_JOB_TYPE: &str = "audio-enrich";
pub const AUDIO_KIND_PODCAST: &str = "podcast";
/// `audio_assets.unit_type` 的两个合法取值。
pub const AUDIO_UNIT_TRACK: &str = "track";
pub const AUDIO_UNIT_EPISODE: &str = "episode";

/// 音频实体的本地来源标签：本机导入/新建 vs 远端同步落地。
///
/// 只存在本机 `audio_works.sync_origin` / `audio_assets.sync_origin`，
/// 不进入 v5 实体的 `fields`/`resources`，不随同步发送。
pub const AUDIO_SYNC_ORIGIN_LOCAL: &str = "local";
pub const AUDIO_SYNC_ORIGIN_REMOTE: &str = "remote";

pub fn set_audio_work_sync_origin(conn: &Connection, work_id: i64, origin: &str) -> Result<()> {
    if origin != AUDIO_SYNC_ORIGIN_LOCAL && origin != AUDIO_SYNC_ORIGIN_REMOTE {
        bail!("未知的音频作品来源标签：{origin}");
    }
    conn.execute(
        "UPDATE audio_works SET sync_origin = ?2 WHERE id = ?1",
        params![work_id, origin],
    )?;
    Ok(())
}

pub fn set_audio_asset_sync_origin(conn: &Connection, asset_id: i64, origin: &str) -> Result<()> {
    if origin != AUDIO_SYNC_ORIGIN_LOCAL && origin != AUDIO_SYNC_ORIGIN_REMOTE {
        bail!("未知的音频曲目来源标签：{origin}");
    }
    conn.execute(
        "UPDATE audio_assets SET sync_origin = ?2 WHERE id = ?1",
        params![asset_id, origin],
    )?;
    Ok(())
}

/// 新建一张音频作品（专辑 / 播客组合）。
///
/// `content_kind` 只能是 `music` / `podcast`（表上有 CHECK，传别的会被 SQLite 拒绝）。
pub fn insert_audio_work(
    conn: &Connection,
    content_kind: &str,
    title: &str,
    album_artist: Option<&str>,
) -> Result<i64> {
    let now = now_ms();
    conn.execute(
        "INSERT INTO audio_works(content_kind, title, album_artist, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?4)",
        params![content_kind, title, album_artist, now],
    )?;
    Ok(conn.last_insert_rowid())
}

/// 按 (content_kind, title, album_artist) 找已有的音频作品，没有就建一个。
///
/// 匹配 `album_artist` 是为了避免不同艺术家的同名专辑被并成一张。
/// 按 (content_kind, title, album_artist) 找已有的音频作品，没有就建一个。
///
/// 返回 `(id, 是否本次新建)`。第二个值不是装饰 —— 调用方在写曲目失败时
/// 需要知道"这个专辑是我刚建的、可以撤掉"还是"本来就有的、绝不能删"。
/// 先建专辑再写曲目这个顺序本身没法避免（曲目要外键），所以只能靠它补偿。
pub fn get_or_create_audio_work(
    conn: &Connection,
    content_kind: &str,
    title: &str,
    album_artist: Option<&str>,
) -> Result<(i64, bool)> {
    // 先试取，再用"真的插入了才用新 id"兜住并发/竞态：
    // 这里不用 `.optional()`，避免把"查询出错"和"没查到"混在一起。
    let mut stmt = conn.prepare(
        "SELECT id FROM audio_works
         WHERE content_kind = ?1 AND title = ?2 AND deleted_at IS NULL
           AND IFNULL(album_artist, '') = IFNULL(?3, '')
         LIMIT 1",
    )?;
    let mut rows = stmt.query(params![content_kind, title, album_artist])?;
    if let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        drop(rows);
        drop(stmt);
        return Ok((id, false));
    }
    drop(rows);
    drop(stmt);
    Ok((insert_audio_work(conn, content_kind, title, album_artist)?, true))
}

/// 写入一条曲目 / 单集。`UNIQUE(audio_work_id, disc_no, track_no)` 冲突时覆盖。
///
/// 返回 `audio_assets.id`。
#[allow(clippy::too_many_arguments)]
pub fn upsert_audio_asset(
    conn: &Connection,
    audio_work_id: i64,
    unit_type: &str,
    file_name: &str,
    local_path: &str,
    file_size: i64,
    content_hash: Option<&str>,
    duration_secs: Option<f64>,
    sample_rate: Option<i64>,
    bit_depth: Option<i64>,
    channels: Option<i64>,
    bitrate_kbps: Option<i64>,
    artist: Option<&str>,
    title: Option<&str>,
    disc_no: Option<i64>,
    track_no: Option<i64>,
) -> Result<i64> {
    let now = now_ms();
    // 排序键在**写入时**算好（照 Poweramp：`Lׅ/ub;.<init>` @ 0x5efb76 剥冠词后写 `*_sort` 列）。
    // 界面因此永远不用排序，新导入的歌一进库就在正确位置。
    let sort_key = crate::audio_sort::sort_key_title(title, file_name);
    // ⚠️ `local_path` 不能跟别的字段一样用 `COALESCE` —— 这里是**真事故的根因**，别改回去。
    //
    // 其它列是 `Option`，"没有"由 **NULL** 表示，所以 `COALESCE(excluded.X, 原值)` 就够：
    // 有值才覆盖、没值保留。
    // 但 `local_path` 是 `String`，"没有"用的是**空串**，而 **`COALESCE` 拦不住空串**
    // （`COALESCE('', '/x/a.mp3')` 的结果是 `''`）。
    // 而索引同步那条路（`apply_synced_audio`）传进来的 `local_path` 就是空串
    // （那条路的注释写着"所以传空串。播放走的是 `remote_channel_id` / `remote_message_id`"）——
    // 于是**每同步一次索引，本地扫描写进去的路径就被抹成空**。
    // 用户看到的就是"本地明明有这首歌，点开却说要联网 / 提示本机没有文件"，
    // 而"本地优先播放"这条设计整个失效。
    //
    // 所以这里必须用 `CASE`：**非空才覆盖**（重扫 / 换目录要能更新），**空值保留原路径**。
    conn.execute(
        "INSERT INTO audio_assets(
             audio_work_id, unit_type, file_name, local_path, file_size, content_hash,
             duration_secs, sample_rate, bit_depth, channels, bitrate_kbps,
             artist, title, disc_no, track_no, sort_key, uid, created_at, updated_at
         )
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                 lower(hex(randomblob(16))), ?17, ?17)
         ON CONFLICT(audio_work_id, file_name) DO UPDATE SET
             unit_type     = excluded.unit_type,
             local_path    = CASE WHEN TRIM(EXCLUDED.local_path) <> ''
                                  THEN EXCLUDED.local_path
                                  ELSE audio_assets.local_path END,
             file_size     = excluded.file_size,
             content_hash  = COALESCE(excluded.content_hash, audio_assets.content_hash),
             duration_secs = COALESCE(excluded.duration_secs, audio_assets.duration_secs),
             sample_rate   = COALESCE(excluded.sample_rate, audio_assets.sample_rate),
             bit_depth     = COALESCE(excluded.bit_depth, audio_assets.bit_depth),
             channels      = COALESCE(excluded.channels, audio_assets.channels),
             bitrate_kbps  = COALESCE(excluded.bitrate_kbps, audio_assets.bitrate_kbps),
             artist        = COALESCE(excluded.artist, audio_assets.artist),
             title         = COALESCE(excluded.title, audio_assets.title),
             disc_no       = excluded.disc_no,
             track_no      = excluded.track_no,
             sort_key      = excluded.sort_key,
             updated_at    = excluded.updated_at,
             deleted_at    = NULL",
        params![
            audio_work_id,
            unit_type,
            file_name,
            local_path,
            file_size,
            content_hash,
            duration_secs,
            sample_rate,
            bit_depth,
            channels,
            bitrate_kbps,
            artist,
            title,
            disc_no,
            track_no,
            sort_key,
            now
        ],
    )?;
    Ok(conn.query_row(
        "SELECT id FROM audio_assets WHERE audio_work_id = ?1 AND file_name = ?2",
        params![audio_work_id, file_name],
        |row| row.get(0),
    )?)
}

/// 记录某条曲目已上传到 Telegram 的位置（供播放时按区间取字节）。
///
/// 返回"是否真的改到了行"。这个返回值是有用的：上传执行器先上传再写回，
/// 如果 id 对不上（比如曲目已被删除），它需要知道**没写进去** ——
/// 否则会出现"上传成功、却永远找不到它在哪"的黑洞。
pub fn set_audio_asset_remote(
    conn: &Connection,
    audio_asset_id: i64,
    channel_id: i64,
    message_id: i64,
) -> Result<bool> {
    let affected = conn.execute(
        "UPDATE audio_assets
         SET remote_channel_id = ?2, remote_message_id = ?3, status = 'remote', updated_at = ?4
         WHERE id = ?1",
        params![audio_asset_id, channel_id, message_id, now_ms()],
    )?;
    Ok(affected > 0)
}

/// 读出某条曲目的远程定位。`None` 表示还没上传过。
pub fn audio_asset_remote(
    conn: &Connection,
    audio_asset_id: i64,
) -> Result<Option<(i64, i64)>> {
    let row: Option<(Option<i64>, Option<i64>)> = conn
        .query_row(
            "SELECT remote_channel_id, remote_message_id FROM audio_assets WHERE id = ?1",
            params![audio_asset_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(match row {
        Some((Some(channel_id), Some(message_id))) => Some((channel_id, message_id)),
        _ => None,
    })
}

/// 读出某条曲目的显示信息：`(title, artist)`。
///
/// 给上传执行器用 —— 它要用"艺术家 - 曲名"作为 Telegram 上的显示名与说明，
/// 而 `src-tauri` **没有**直接依赖 rusqlite（`store` 只 re-export 了
/// `Connection`），所以这类查询统一收在 core 里，调用方不用碰 SQL。
pub fn audio_asset_display(
    conn: &Connection,
    audio_asset_id: i64,
) -> Result<Option<(Option<String>, Option<String>)>> {
    Ok(conn
        .query_row(
            "SELECT title, artist FROM audio_assets WHERE id = ?1",
            params![audio_asset_id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .optional()?)
}

/// 从同步索引灌进来的一条音频曲目。
///
/// 刻意**不依赖** `src-tauri` 的同步结构体：core 不该认识"同步包"这个概念，
/// 它只知道"有这么一条曲目信息要落库"。转换在调用方做。
#[derive(Debug, Clone, Default)]
pub struct SyncedAudioTrack {
    /// 跨设备稳定身份。设备同步时先按它认人；旧索引没有这个字段时回退。
    pub uid: Option<String>,
    /// 逻辑歌曲 key（桌面校验算好的版本分组键）。
    pub song_key: Option<String>,
    /// 版本组默认播放源。
    pub source_preferred: bool,
    pub file_name: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub disc_no: Option<i64>,
    pub track_no: Option<i64>,
    pub duration_secs: Option<f64>,
    pub sample_rate: Option<i64>,
    pub bit_depth: Option<i64>,
    pub channels: Option<i64>,
    pub bitrate_kbps: Option<i64>,
    pub file_size: i64,
    /// 播放靠这两个
    pub remote_channel_id: Option<i64>,
    pub remote_message_id: Option<i64>,
    /// P07 残余：歌词与内容哈希随索引同步（空值不覆盖本地已有值）。
    pub lyrics: Option<String>,
    pub content_hash: Option<String>,
}

/// 从同步索引灌进来的一张音频专辑。
#[derive(Debug, Clone, Default)]
pub struct SyncedAudioAlbum {
    pub content_kind: String,
    pub title: String,
    pub album_artist: Option<String>,
    pub year: Option<i64>,
    pub genre: Option<String>,
    pub ambient_color: Option<String>,
    /// 封面缩略图的数据 URL（跟着索引来的，手机不用单独下封面文件）
    pub cover_thumb: Option<String>,
    pub tracks: Vec<SyncedAudioTrack>,
}

/// 按**云端定位**找本地那条曲目（`(channel_id, message_id)` 在频道内唯一）。
///
/// 这是跨设备**真正稳定的身份** —— 见 [`apply_synced_audio`] 里那段注释：
/// 索引和本地扫描对"同一首歌"的叫法可能完全不同（`冷艳师姐.mp3` vs `jok - 定制 R 冷艳师姐`），
/// 只有云端定位两边都一致。
///
/// **排序有意让"本机真有文件的那一行"排前面**：同一首可能既有本地行、又有旧的纯云端行，
/// 更新时应当更新**用户看得见、能播**的那一条（本地行），而不是去动那条空壳。
pub fn audio_asset_id_by_remote(
    conn: &Connection,
    channel_id: i64,
    message_id: i64,
) -> Result<Option<i64>> {
    let mut stmt = conn.prepare(
        "SELECT id FROM audio_assets
         WHERE remote_channel_id = ?1 AND remote_message_id = ?2 AND deleted_at IS NULL
         ORDER BY (local_path IS NOT NULL AND TRIM(local_path) <> '') DESC, id
         LIMIT 1",
    )?;
    let mut rows = stmt.query(params![channel_id, message_id])?;
    if let Some(row) = rows.next()? {
        return Ok(Some(row.get(0)?));
    }
    Ok(None)
}

/// 按稳定 `uid` 找本地曲目。跨设备更新（替换上传、标签/封面修正）都靠它认人，
/// 不能按会变的 remote_message_id 或位置 `album-{i}-track-{j}` 认。
pub fn audio_asset_id_by_uid(conn: &Connection, uid: &str) -> Result<Option<i64>> {
    let uid = uid.trim();
    if uid.is_empty() {
        return Ok(None);
    }
    let mut stmt = conn.prepare(
        "SELECT id FROM audio_assets
         WHERE uid = ?1 AND deleted_at IS NULL
         ORDER BY id LIMIT 1",
    )?;
    let mut rows = stmt.query(params![uid])?;
    if let Some(row) = rows.next()? {
        return Ok(Some(row.get(0)?));
    }
    Ok(None)
}

/// 把索引里的 `uid` 写到一条还没有 uid 的本地行上（不覆盖已有 uid）。
pub fn ensure_audio_asset_uid(conn: &Connection, asset_id: i64, uid: &str) -> Result<()> {
    let uid = uid.trim();
    if uid.is_empty() {
        return Ok(());
    }
    conn.execute(
        "UPDATE audio_assets
         SET uid = ?2
         WHERE id = ?1 AND (uid IS NULL OR TRIM(uid) = '')",
        params![asset_id, uid],
    )?;
    Ok(())
}

/// 把一条曲目的 uid 改为索引里的稳定 uid（用于首次同步到本地的新行/冲突收敛）。
pub fn set_audio_asset_uid(conn: &Connection, asset_id: i64, uid: &str) -> Result<()> {
    let uid = uid.trim();
    if uid.is_empty() {
        return Ok(());
    }
    conn.execute(
        "UPDATE audio_assets SET uid = ?2 WHERE id = ?1",
        params![asset_id, uid],
    )?;
    Ok(())
}

/// 把同步索引里的音频落进本地音频两张表。返回 `(新增曲目数, 更新曲目数)`。
///
/// ## 为什么手机需要这个
///
/// 手机上要能播一首歌，必须知道"它在哪个频道的哪条消息"，
/// 而这个信息只存在桌面端的库里 —— 索引是唯一的传递通道。
///
/// ## 已经听过的曲目不会被清掉
///
/// 只做 upsert，**不删任何东西**：索引里没有的曲目（比如桌面端刚删掉、
/// 或者过滤掉了未上传的）在手机这儿保持原样。同步是单向补充，
/// 不是镜像 —— 手机上的删除该由用户自己决定。
pub fn apply_synced_audio(
    conn: &Connection,
    albums: &[SyncedAudioAlbum],
) -> Result<(usize, usize)> {
    let mut inserted = 0usize;
    let mut updated = 0usize;

    for album in albums {
        if album.title.trim().is_empty() {
            continue;
        }
        let (work_id, _) = get_or_create_audio_work(
            conn,
            &album.content_kind,
            &album.title,
            album.album_artist.as_deref(),
        )?;

        // P07-1 / AUDIO-08：同步是远端为准的更新，重打标/换封面/换环境色要能传导。
        if album.year.is_some()
            || album.genre.is_some()
            || album.ambient_color.is_some()
            || album.cover_thumb.is_some()
        {
            conn.execute(
                "UPDATE audio_works
                 SET year          = CASE WHEN ?2 IS NOT NULL THEN ?2 ELSE year END,
                     genre         = CASE WHEN ?3 IS NOT NULL THEN ?3 ELSE genre END,
                     ambient_color = CASE WHEN ?4 IS NOT NULL THEN ?4 ELSE ambient_color END,
                     cover_thumb   = CASE WHEN ?5 IS NOT NULL THEN ?5 ELSE cover_thumb END,
                     updated_at    = ?6
                 WHERE id = ?1",
                params![
                    work_id,
                    album.year,
                    album.genre,
                    album.ambient_color,
                    album.cover_thumb,
                    now_ms()
                ],
            )?;
        }

        for track in &album.tracks {
            if track.file_name.trim().is_empty() {
                continue;
            }
            let unit_type = if album.content_kind == AUDIO_KIND_PODCAST {
                AUDIO_UNIT_EPISODE
            } else {
                AUDIO_UNIT_TRACK
            };

            /* ⭐ **先按"云端定位"找一遍**，这一条已经在本地的话就更新它、不要再建一行。
             *
             * 为什么必须这样：同步索引认人的键是 `(work, file_name)`，而**本地扫描认的是文件**，
             * 两边的名字经常不一样 —— 最典型的就是电话那段：
             * 本地上传时用的显示名是 `jok - 定制 R 冷艳师姐`（裸标题、无扩展名），
             * 而手机本地扫出来的是 `冷艳师姐.mp3`。
             * 于是 `(work, file_name)` 对不上 → **同一首歌在库里出现两行**
             * （一行有本地文件、一行只有云端定位），用户在「所有歌曲」里会看到重复。
             *
             * `(remote_channel_id, remote_message_id)` 才是跨设备**唯一且稳定**的身份，
             * 所以先拿它认。命中时**只补缺的字段**，`work_id` / `file_name` / `local_path`
             * **一律不动** —— 本地扫描那条要原样留在它自己的专辑里，不能被拽进「手机上传」。
             */
            // 稳定身份优先：uid 在跨设备替换上传时保持不变，remote_message_id 会变。
            let mut existing_id: Option<i64> = None;
            if let Some(uid) = track.uid.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                existing_id = audio_asset_id_by_uid(conn, uid)?;
            }
            if existing_id.is_none() {
                if let (Some(channel_id), Some(message_id)) =
                    (track.remote_channel_id, track.remote_message_id)
                {
                    existing_id = audio_asset_id_by_remote(conn, channel_id, message_id)?;
                }
            }
            if let Some(existing_id) = existing_id {
                conn.execute(
                    "UPDATE audio_assets
                     SET duration_secs = CASE WHEN ?2 IS NOT NULL THEN ?2 ELSE duration_secs END,
                         sample_rate   = CASE WHEN ?3 IS NOT NULL THEN ?3 ELSE sample_rate END,
                         bit_depth     = CASE WHEN ?4 IS NOT NULL THEN ?4 ELSE bit_depth END,
                         channels      = CASE WHEN ?5 IS NOT NULL THEN ?5 ELSE channels END,
                         bitrate_kbps  = CASE WHEN ?6 IS NOT NULL THEN ?6 ELSE bitrate_kbps END,
                         artist        = CASE WHEN ?7 IS NOT NULL THEN ?7 ELSE artist END,
                         title         = CASE WHEN ?8 IS NOT NULL THEN ?8 ELSE title END,
                         disc_no       = CASE WHEN ?9 IS NOT NULL THEN ?9 ELSE disc_no END,
                         track_no      = CASE WHEN ?10 IS NOT NULL THEN ?10 ELSE track_no END,
                         file_size     = CASE
                                           WHEN file_size IS NULL OR file_size = 0 THEN ?11
                                           ELSE file_size
                                         END,
                         lyrics        = CASE WHEN ?13 IS NOT NULL AND TRIM(?13) <> '' THEN ?13 ELSE lyrics END,
                         content_hash  = CASE WHEN ?14 IS NOT NULL AND TRIM(?14) <> '' THEN ?14 ELSE content_hash END,
                         uid           = CASE WHEN ?15 IS NOT NULL AND TRIM(?15) <> '' THEN ?15 ELSE uid END,
                         song_key      = CASE WHEN ?16 IS NOT NULL AND TRIM(?16) <> '' THEN ?16 ELSE song_key END,
                         source_preferred = ?17,
                         remote_channel_id = CASE WHEN ?18 IS NOT NULL THEN ?18 ELSE remote_channel_id END,
                         remote_message_id = CASE WHEN ?19 IS NOT NULL THEN ?19 ELSE remote_message_id END,
                         status        = CASE WHEN ?19 IS NOT NULL THEN 'remote' ELSE status END,
                         updated_at    = ?12
                     WHERE id = ?1",
                    params![
                        existing_id,
                        track.duration_secs,
                        track.sample_rate,
                        track.bit_depth,
                        track.channels,
                        track.bitrate_kbps,
                        track.artist,
                        track.title,
                        track.disc_no,
                        track.track_no,
                        track.file_size,
                        now_ms(),
                        track.lyrics,
                        track.content_hash,
                        track.uid,
                        track.song_key,
                        track.source_preferred as i64,
                        track.remote_channel_id,
                        track.remote_message_id,
                    ],
                )?;
                updated += 1;
                continue;
            }

            let existed: bool = conn
                .query_row(
                    "SELECT 1 FROM audio_assets
                     WHERE audio_work_id = ?1 AND file_name = ?2",
                    params![work_id, track.file_name],
                    |_| Ok(()),
                )
                .is_ok();

            // ⚠️ `local_path` 在手机上**没有意义**（文件在 Telegram 上，不在本地），
            // 所以传空串。播放走的是 `remote_channel_id` / `remote_message_id`。
            let asset_id = upsert_audio_asset(
                conn,
                work_id,
                unit_type,
                &track.file_name,
                "",
                track.file_size,
                None,
                track.duration_secs,
                track.sample_rate,
                track.bit_depth,
                track.channels,
                track.bitrate_kbps,
                track.artist.as_deref(),
                track.title.as_deref(),
                track.disc_no,
                track.track_no,
            )?;

            if let (Some(channel_id), Some(message_id)) =
                (track.remote_channel_id, track.remote_message_id)
            {
                set_audio_asset_remote(conn, asset_id, channel_id, message_id)?;
            }
            if track.lyrics.as_deref().map(str::trim).unwrap_or("").is_empty() == false {
                let _ = conn.execute(
                    "UPDATE audio_assets SET lyrics = ?2 WHERE id = ?1",
                    params![asset_id, track.lyrics],
                );
            }
            if track
                .content_hash
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
                == false
            {
                let _ = conn.execute(
                    "UPDATE audio_assets SET content_hash = ?2 WHERE id = ?1",
                    params![asset_id, track.content_hash],
                );
            }
            if let Some(uid) = track.uid.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                let _ = set_audio_asset_uid(conn, asset_id, uid);
            }
            if let Some(song_key) = track.song_key.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                let _ = conn.execute(
                    "UPDATE audio_assets SET song_key = ?2 WHERE id = ?1",
                    params![asset_id, song_key],
                );
            }
            let _ = conn.execute(
                "UPDATE audio_assets SET source_preferred = ?2 WHERE id = ?1",
                params![asset_id, track.source_preferred as i64],
            );

            if existed {
                updated += 1;
            } else {
                inserted += 1;
            }
        }
    }

    // P07-1 / AUDIO-08：纯远端行在云端索引里消失（删除/改名换身份）后，手机不再永久留 stale 行。
    if !albums.is_empty() {
        let mut keep = std::collections::HashSet::new();
        for album in albums {
            for track in &album.tracks {
                if let (Some(channel), Some(message)) =
                    (track.remote_channel_id, track.remote_message_id)
                {
                    keep.insert((channel, message));
                }
            }
        }
        let mut stale = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT id, remote_channel_id, remote_message_id FROM audio_assets
                  WHERE COALESCE(local_path, '') = ''
                    AND remote_message_id IS NOT NULL
                    AND deleted_at IS NULL",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            })?;
            for row in rows.flatten() {
                let known = match (row.1, row.2) {
                    (Some(channel), Some(message)) => keep.contains(&(channel, message)),
                    _ => true,
                };
                if !known {
                    stale.push(row.0);
                }
            }
        }
        for id in stale {
            conn.execute("DELETE FROM audio_assets WHERE id = ?1", params![id])?;
        }
    }

    Ok((inserted, updated))
}

/// 一张专辑的曲目清单（带远程定位），供音频模式的列表页使用。///
/// 返回 `(audio_asset_id, title, artist, duration_secs, remote_message_id)`。
pub fn list_audio_tracks_for_ui(
    conn: &Connection,
    audio_work_id: i64,
) -> Result<Vec<(i64, Option<String>, Option<String>, Option<f64>, Option<i64>)>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, artist, duration_secs, remote_message_id
         FROM audio_assets
         WHERE audio_work_id = ?1 AND deleted_at IS NULL
         ORDER BY IFNULL(disc_no, 9999), IFNULL(track_no, 9999), file_name",
    )?;
    let rows = stmt.query_map(params![audio_work_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<f64>>(3)?,
            row.get::<_, Option<i64>>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 写入音频作品的环境色（`#RRGGBB`，或 `NULL` 清除）。
pub fn set_audio_work_ambient_color(
    conn: &Connection,
    audio_work_id: i64,
    color: Option<&str>,
) -> Result<()> {
    conn.execute(
        "UPDATE audio_works SET ambient_color = ?2, updated_at = ?3 WHERE id = ?1",
        params![audio_work_id, color, now_ms()],
    )?;
    Ok(())
}

/// 读音频作品的环境色（空白视为"没算过"）。
pub fn audio_work_ambient_color(conn: &Connection, audio_work_id: i64) -> Result<Option<String>> {
    let value: Option<String> = conn.query_row(
        "SELECT ambient_color FROM audio_works WHERE id = ?1",
        params![audio_work_id],
        |row| row.get(0),
    )?;
    Ok(value.filter(|s| !s.trim().is_empty()))
}

/// 一张专辑下所有曲目（按碟号、曲号排序，未标号的排在最后）。
pub fn list_audio_assets(
    conn: &Connection,
    audio_work_id: i64,
) -> Result<Vec<(i64, String, String, Option<f64>, Option<i64>)>> {
    let mut stmt = conn.prepare(
        "SELECT id, file_name, local_path, duration_secs, remote_message_id
         FROM audio_assets
         WHERE audio_work_id = ?1 AND deleted_at IS NULL
         ORDER BY IFNULL(disc_no, 9999), IFNULL(track_no, 9999), file_name",
    )?;
    let rows = stmt.query_map(params![audio_work_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<f64>>(3)?,
            row.get::<_, Option<i64>>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 删除一张音频作品（子表按 CASCADE 一起删；调用方负责删 AppData 里的封面文件）。
pub fn delete_audio_work(conn: &Connection, audio_work_id: i64) -> Result<()> {
    let now = now_ms();
    conn.execute(
        "UPDATE audio_works SET deleted_at = ?2, updated_at = ?2 WHERE id = ?1",
        params![audio_work_id, now],
    )?;
    conn.execute(
        "UPDATE audio_assets SET deleted_at = ?2, updated_at = ?2 WHERE audio_work_id = ?1",
        params![audio_work_id, now],
    )?;
    Ok(())
}

/// 把一张音频作品**彻底删掉**（真 DELETE，不是软删）。
///
/// 只给"刚建出来就发现用不上"的补偿路径用 —— 例如写曲目失败时撤掉刚建的专辑。
/// 正常删除请走 [`delete_audio_work`]（软删，留墓碑）。
///
/// ⚠️ 只在确认它**没有任何曲目**时才会删。否则宁可留一条空专辑，
/// 也不能把用户已经传上去的曲目的归属删掉。
pub fn purge_empty_audio_work(conn: &Connection, audio_work_id: i64) -> Result<bool> {
    let tracks: i64 = conn.query_row(
        "SELECT COUNT(*) FROM audio_assets WHERE audio_work_id = ?1",
        params![audio_work_id],
        |row| row.get(0),
    )?;
    if tracks > 0 {
        return Ok(false);
    }
    let removed = conn.execute("DELETE FROM audio_works WHERE id = ?1", params![audio_work_id])?;
    Ok(removed > 0)
}

/// 记下一批页面的真实尺寸（upsert：量到就覆盖，写空值/非法值直接跳过）
pub fn upsert_page_metrics(
    conn: &Connection,
    asset_path: &str,
    entries: &[(String, i64, i64)],
) -> Result<()> {
    let now = now_ms();
    let mut stmt = conn.prepare(
        "INSERT INTO page_metrics(asset_path, page_name, width, height, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(asset_path, page_name) DO UPDATE SET
             width = excluded.width,
             height = excluded.height,
             updated_at = excluded.updated_at",
    )?;
    for (name, width, height) in entries {
        if *width <= 0 || *height <= 0 {
            continue;
        }
        stmt.execute(params![asset_path, name, width, height, now])?;
    }
    Ok(())
}

/// 读出某个资产下已知的全部页面尺寸（首屏就能按真实比例排版 ✓）
pub fn list_page_metrics(conn: &Connection, asset_path: &str) -> Result<Vec<(String, i64, i64)>> {
    let mut stmt =
        conn.prepare("SELECT page_name, width, height FROM page_metrics WHERE asset_path = ?1")?;
    let rows = stmt.query_map(params![asset_path], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn open_db(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        r#"
        PRAGMA foreign_keys = ON;
        PRAGMA journal_mode = WAL;
        PRAGMA busy_timeout = 5000;
        "#,
    )?;

    if user_version(&conn)? < 1 {
        schema_v1(&conn)?;
        set_user_version(&conn, 1)?;
    }
    if user_version(&conn)? < 2 {
        migrate_v2(&conn)?;
        set_user_version(&conn, 2)?;
    }
    if user_version(&conn)? < 3 {
        migrate_v3(&conn)?;
        set_user_version(&conn, 3)?;
    }
    if user_version(&conn)? < 4 {
        migrate_v4(&conn)?;
        set_user_version(&conn, 4)?;
    }
    if user_version(&conn)? < 5 {
        migrate_v5(&conn)?;
        set_user_version(&conn, 5)?;
    }
    if user_version(&conn)? < 6 {
        migrate_v6(&conn)?;
        set_user_version(&conn, 6)?;
    }
    if user_version(&conn)? < 7 {
        migrate_v7(&conn)?;
        set_user_version(&conn, 7)?;
    }
    if user_version(&conn)? < 8 {
        migrate_v8(&conn)?;
        set_user_version(&conn, 8)?;
    }
    if user_version(&conn)? < 9 {
        migrate_v9(&conn)?;
        set_user_version(&conn, 9)?;
    }
    if user_version(&conn)? < 10 {
        migrate_v10(&conn)?;
        set_user_version(&conn, 10)?;
    }
    if user_version(&conn)? < 11 {
        migrate_v11(&conn)?;
        set_user_version(&conn, 11)?;
    }
    if user_version(&conn)? < 12 {
        migrate_v12(&conn)?;
        set_user_version(&conn, 12)?;
    }
    if user_version(&conn)? < 13 {
        migrate_v13(&conn)?;
        set_user_version(&conn, 13)?;
    }
    if user_version(&conn)? < 14 {
        migrate_v14(&conn)?;
        set_user_version(&conn, 14)?;
    }
    if user_version(&conn)? < 15 {
        migrate_v15(&conn)?;
        set_user_version(&conn, 15)?;
    }
    // v16：「音乐文件夹」—— 用户选定的本地目录（照 Poweramp：选目录 + 只扫这些）
    if user_version(&conn)? < 16 {
        migrate_v16(&conn)?;
        set_user_version(&conn, 16)?;
    }
    // v17：目录树 —— 每块存储一个根不变，根下面多一份"勾中的子目录集合"（照原版的 TreeSet）
    if user_version(&conn)? < 17 {
        migrate_v17(&conn)?;
        set_user_version(&conn, 17)?;
    }
    // v18：列表排序键 —— 排序键存列 + 查询 ORDER BY（照 Poweramp，见 `migrate_v18`）
    if user_version(&conn)? < 18 {
        migrate_v18(&conn)?;
        set_user_version(&conn, 18)?;
    }
    // v19：视频 —— 作品 / 分片（一条分片 = 一条 Telegram 消息 + 它在文件里的字节区间）/ 播放进度。
    if user_version(&conn)? < 19 {
        migrate_v19(&conn)?;
        set_user_version(&conn, 19)?;
    }
    // v20：视频文件夹（选一个目录，之后自动扫描并上传里面所有视频，含子目录）。
    if user_version(&conn)? < 20 {
        migrate_v20(&conn)?;
        set_user_version(&conn, 20)?;
    }
    // v21：接收频道 —— 转存任务表 + 视频来源/去重字段。
    if user_version(&conn)? < 21 {
        migrate_v21(&conn)?;
        set_user_version(&conn, 21)?;
    }
    // v22：删除墓碑 —— 用户删掉的视频，文件夹扫描不要再传回来。
    if user_version(&conn)? < 22 {
        migrate_v22(&conn)?;
        set_user_version(&conn, 22)?;
    }
    // v23：多副本 —— 同一部视频可以在频道里存多份（主 + 备份）。
    if user_version(&conn)? < 23 {
        migrate_v23(&conn)?;
        set_user_version(&conn, 23)?;
    }
    // v24：外部频道缓存 —— 收件箱链接解析到的频道（不是我们自己的），
    // 记下 access_hash，转存下载时才能读它。
    if user_version(&conn)? < 24 {
        migrate_v24(&conn)?;
        set_user_version(&conn, 24)?;
    }
    // v25：收件箱失败记录 —— 链接解析不了 / 不在会话 / 转发失败时留一行，
    // 设置页和转存页能直接看到原因，不用再翻 logcat。
    if user_version(&conn)? < 25 {
        migrate_v25(&conn)?;
        set_user_version(&conn, 25)?;
    }
    // v27：上传队列 —— 新视频/丢失重传都先入队，由后台 worker 串行上传，
    // 设置页可以看到等待中/上传中/失败和进度速度。
    if user_version(&conn)? < 27 {
        migrate_v27(&conn)?;
        set_user_version(&conn, 27)?;
    }

    // v28：视频墙排序 —— 最近播放 la、置顶/隐藏。
    if user_version(&conn)? < 28 {
        migrate_v28(&conn)?;
        set_user_version(&conn, 28)?;
    }

    // v29：同步包确认水位（对账用）。
    if user_version(&conn)? < 29 {
        migrate_v29(&conn)?;
        set_user_version(&conn, 29)?;
    }

    // v30：多设备同步 v4 的本地表（sync_op / segment / cursor / ...）+ 视频稳定键。
    // 插在 v29 之后、下面那段无条件 v26 之前 —— 只追加，不重排既有版本块。
    if user_version(&conn)? < 30 {
        migrate_v30(&conn)?;
        set_user_version(&conn, 30)?;
    }

    // v31：段草稿（B2）—— sync_op 记录 segment_id/sealed_at，sync_segment_draft 保存
    // 已 seal、可能还没发出去的段字节；崩溃后重发必须逐字节一致。
    if user_version(&conn)? < 31 {
        migrate_v31(&conn)?;
        set_user_version(&conn, 31)?;
    }

    // v32：seq 高水位（F6）—— 分配过的 seq 永不重用，purge 已发 op 也不会让新 op 撞号。
    if user_version(&conn)? < 32 {
        migrate_v32(&conn)?;
        set_user_version(&conn, 32)?;
    }

    // v33：频道身份（阶段 9）—— 记住每个分区当前连的是哪个频道；换频道时
    // `sync_store::prepare_channel` 会清掉只属于旧频道的读状态（msg_id/seq 都
    // 只在单个频道内有效），但保留 sync_op 与 sync_seq。
    if user_version(&conn)? < 33 {
        migrate_v33(&conn)?;
        set_user_version(&conn, 33)?;
    }

    // v34：P2-A 视频投影落库（base 表，只由已应用 op 写）。v3 的 video_* 表
    // 一行不动；这里也不建 checkpoint/root/head。
    if user_version(&conn)? < 34 {
        migrate_v34(&conn)?;
        set_user_version(&conn, 34)?;
    }

    // v35：P2-B 前置 —— meta 三字段各自 order、partition_state.cp_gen。
    if user_version(&conn)? < 35 {
        migrate_v35(&conn)?;
        set_user_version(&conn, 35)?;
    }

    // v36：P2-B bootstrap —— v3 观看数/播放位置的 base、partial cp 标记。
    if user_version(&conn)? < 36 {
        migrate_v36(&conn)?;
        set_user_version(&conn, 36)?;
    }

    // v37：阶段 14A —— Telegram 配置内置化（`telegram_config` 单行表）。
    // 以前凭据只在 `telegram.json` 文件里；测试/清理把文件删掉就"尚未配置"，
    // 现在 DB 是权威源，文件降级成兼容导入/导出。
    if user_version(&conn)? < 37 {
        migrate_v37(&conn)?;
        set_user_version(&conn, 37)?;
    }

    // v38：阶段 14A-补 —— 代理候选（主代理不可用时自动回退到备用/直连）。
    if user_version(&conn)? < 38 {
        migrate_v38(&conn)?;
        set_user_version(&conn, 38)?;
    }

    // v39：阶段 14C —— 本地写点已直接更新 v4 投影的标记；频道回放时跳过，
    // 防止 view+ 双计、title/cover/play 重复抢 order。
    if user_version(&conn)? < 39 {
        migrate_v39(&conn)?;
        set_user_version(&conn, 39)?;
    }

    // v40：阶段 14D —— 内容寻址 / alias / undel 7 天 / 视频消息清理。
    if user_version(&conn)? < 40 {
        migrate_v40(&conn)?;
        set_user_version(&conn, 40)?;
    }

    // v41：阶段 15E —— 本机「源文件缺失」标记（只新增本机表，不参与同步）。
    if user_version(&conn)? < 41 {
        migrate_v41(&conn)?;
        set_user_version(&conn, 41)?;
    }

    // v26：视频跨设备状态 —— 观看数、播放位置、共享封面消息号。
    //
    // ⚠️ 这里**故意不按 `user_version` 判**（2026-11-03 实测踩到）：
    // 这一版原来写成 `if user_version < 26`，但它被注册在 v29 之后 ——
    //   · 新装库：0 → 27 → 28 → 29，走到这里时 29 > 26，永远不执行；
    //   · 桌面旧库：25 → 27 → 28 → 29，同样跳过。
    // 结果是 `video_items` 缺 `views_total` / `views_local` / `state_message_id` /
    // `cover_message_id`，任何一次 `video_list` / `get_video` 都会报
    // `no such column: v.views_total`（整页视频墙打不开）。
    // `migrate_v26` 内部本来就按"列是否存在"加（幂等），所以每次打开库都跑一遍最稳，
    // 代价只是几条 PRAGMA 查询。顺序上放在 v27~v29 之后也无所谓：只补列、不改版本号。
    migrate_v26(&conn)?;

    // v43：阶段 17A —— 视频域 v4 原生（本机锚点/路径/封面/进度/观看数/墓碑）。
    // 纯新增：只建新表 + 从 v3 搬一次数据；v3 表原样保留（归档只读）。
    // 注意 v42 是 16A 分支的表（video_container / remux_tasks），本分支没有它，
    // 老库 user_version 可能已经是 42；这里按 < 43 判断，跳过即可。
    // 必须放在 `migrate_v26` 之后：v43 要读 v26 补出来的 views_local 等列。
    if user_version(&conn)? < 43 {
        crate::video_local::migrate_v43(&conn)?;
        set_user_version(&conn, 43)?;
    }

    // v44：把 sync_video.doc_id 对齐归档 v3 行（15E 回滚 JOIN 兼容；17A 不读它）。
    if user_version(&conn)? < 44 {
        crate::video_local::migrate_v44(&conn)?;
        set_user_version(&conn, 44)?;
    }

    // v45：迁移后被活扫描重新灌进来的旧频道测试消息 → 重新隔离（软删 + 墓碑）。
    if user_version(&conn)? < 45 {
        crate::video_local::migrate_v45(&conn)?;
        set_user_version(&conn, 45)?;
    }

    // v46：分片可版本化（`order`）+ 清幽灵分片。修的是「同一部片两台设备各转存一次、
    // 先写死的永远赢、坏掉一份整部永久缺源」。
    if user_version(&conn)? < 46 {
        crate::video_local::migrate_v46(&conn)?;
        set_user_version(&conn, 46)?;
    }

    // v47：音频稳定身份/版本分组/重复隐藏基础字段。
    if user_version(&conn)? < 47 {
        migrate_v47(&conn)?;
        set_user_version(&conn, 47)?;
    }

    // v48：音频专辑稳定身份（v5.1 audio schema 2）——
    // `audio_works.album_uid` + 旧 key → uid 迁移表 `audio_album_ids`。
    // 存量作品在打开库时一次性拿到旧 key 的确定性 uid；之后新建的作品保持 NULL，
    // 由 v5.1 音频桥分配随机 uid（删除后重建必须用新 uid，不能复活旧 key）。
    if user_version(&conn)? < 48 {
        migrate_v48(&conn)?;
        set_user_version(&conn, 48)?;
    }

    // v49：音频实体本地来源标签（本机创建 / 远端同步落地）。只落本机，
    // 不进入 v5 同步字段；桥接器据此避免把远端投影再次当作本地新建发布。
    if user_version(&conn)? < 49 {
        migrate_v49(&conn)?;
        set_user_version(&conn, 49)?;
    }
    // v5.2 视频共享活动表：每个视频一条（观看数、续播、最近播放、置顶/隐藏）。
    // 只建表；初次数据由 v5 视频桥从旧字段一次性播种，避免把本机旧值直接当全局值。
    if user_version(&conn)? < 50 {
        migrate_v50(&conn)?;
        set_user_version(&conn, 50)?;
    }

    ensure_indexes(&conn)?;
    // 老库补一次排序键（幂等：只补 `sort_key = ''` 的行）。
    // 放在这里而不是 v18 里，是因为算键要拼音表 —— SQL 写不出来。
    let filled = backfill_audio_sort_keys(&conn)?;
    if filled > 0 {
        eprintln!("wenman: 已为 {filled} 条曲目补算列表排序键（sort_key）");
    }
    debug_assert_eq!(
        user_version(&conn)?,
        SCHEMA_VERSION,
        "加迁移时忘了同步 SCHEMA_VERSION"
    );
    Ok(conn)
}

/// 写入作品的封面主色（`#RRGGBB` 形式，或 `NULL` 清除）。
///
/// 环境光用的。由导入流程在生成封面缩略图时顺带算出并写入。
pub fn set_work_ambient_color(
    conn: &Connection,
    work_id: i64,
    color: Option<&str>,
) -> Result<()> {
    conn.execute(
        "UPDATE works SET ambient_color = ?2, updated_at = ?3 WHERE id = ?1",
        params![work_id, color, now_ms()],
    )?;
    Ok(())
}

/// 读作品的封面主色。没算过就返回 `None`（UI 应回退到默认主题色）。
pub fn work_ambient_color(conn: &Connection, work_id: i64) -> Result<Option<String>> {
    let value: Option<String> = conn.query_row(
        "SELECT ambient_color FROM works WHERE id = ?1",
        params![work_id],
        |row| row.get(0),
    )?;
    Ok(value.filter(|s| !s.trim().is_empty()))
}

pub fn insert_work(conn: &Connection, work_type: &str, title: &str, author: Option<&str>) -> Result<i64> {
    let now = now_ms();
    conn.execute(
        "INSERT INTO works(work_type, title, author, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?4)",
        params![work_type, title, author, now],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn insert_volume(
    conn: &Connection,
    work_id: i64,
    volume_no: i64,
    title: &str,
    page_count: i64,
) -> Result<i64> {
    let now = now_ms();
    conn.execute(
        "INSERT INTO volumes(work_id, volume_no, title, page_count, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
        params![work_id, volume_no, title, page_count, now],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn insert_chapter(
    conn: &Connection,
    work_id: i64,
    chapter_no: i64,
    title: &str,
    content: &str,
    word_count: i64,
) -> Result<i64> {
    let now = now_ms();
    conn.execute(
        "INSERT INTO chapters(work_id, chapter_no, title, content, word_count, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        params![work_id, chapter_no, title, content, word_count, now],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn insert_page_index(
    conn: &Connection,
    volume_id: i64,
    page_no: i64,
    file_name: &str,
    data_offset: i64,
    compressed_size: i64,
    uncompressed_size: i64,
    compression_method: i64,
    crc32: i64,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO page_index(volume_id, page_no, file_name, data_offset, compressed_size, uncompressed_size, compression_method, crc32)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            volume_id,
            page_no,
            file_name,
            data_offset,
            compressed_size,
            uncompressed_size,
            compression_method,
            crc32
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

fn insert_remote_asset(
    conn: &Connection,
    work_id: i64,
    asset_type: &str,
    channel_id: i64,
    message_id: i64,
    file_id: Option<&str>,
    access_hash: Option<i64>,
    file_size: i64,
) -> Result<i64> {
    let now = now_ms();
    conn.execute(
        "INSERT INTO remote_assets(work_id, asset_type, channel_id, message_id, file_id, access_hash, file_size, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
        params![
            work_id,
            asset_type,
            channel_id,
            message_id,
            file_id,
            access_hash,
            file_size,
            now
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// 记录一个已经上传到 Telegram 的资产。
pub fn record_remote_asset(
    conn: &Connection,
    work_id: i64,
    asset_type: &str,
    channel_id: i64,
    message_id: i64,
    file_size: i64,
) -> Result<i64> {
    insert_remote_asset(
        conn,
        work_id,
        asset_type,
        channel_id,
        message_id,
        None,
        None,
        file_size,
    )
}

fn set_progress_at(
    conn: &Connection,
    work_id: i64,
    device_id: &str,
    position: &Value,
    updated_at: i64,
) -> Result<()> {
    conn.execute(
        r#"
        INSERT INTO reading_progress(work_id, device_id, position_json, updated_at)
        VALUES (?1, ?2, ?3, ?4)
        ON CONFLICT(work_id, device_id)
        DO UPDATE SET position_json = excluded.position_json, updated_at = excluded.updated_at
        "#,
        params![work_id, device_id, position.to_string(), updated_at],
    )?;
    Ok(())
}

fn set_progress(conn: &Connection, work_id: i64, device_id: &str, position: &Value) -> Result<()> {
    set_progress_at(conn, work_id, device_id, position, now_ms())
}

fn latest_progress(conn: &Connection, work_id: i64) -> Result<Option<(String, String, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT device_id, position_json, updated_at FROM reading_progress WHERE work_id = ?1 ORDER BY updated_at DESC LIMIT 1",
    )?;
    let mut rows = stmt.query(params![work_id])?;
    match rows.next()? {
        Some(row) => Ok(Some((row.get(0)?, row.get(1)?, row.get(2)?))),
        None => Ok(None),
    }
}

#[derive(Debug, Clone)]
struct SyncEvent {
    #[allow(dead_code)]
    id: i64,
    event_type: String,
    entity_id: String,
    payload_json: String,
    device_id: String,
}

fn append_sync_event(
    conn: &Connection,
    event_type: &str,
    entity_id: &str,
    payload: &Value,
    device_id: &str,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO sync_events(event_type, entity_id, payload_json, device_id, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![event_type, entity_id, payload.to_string(), device_id, now_ms()],
    )?;
    Ok(conn.last_insert_rowid())
}

fn sync_events_after(conn: &Connection, after_id: i64) -> Result<Vec<SyncEvent>> {
    let mut stmt = conn.prepare(
        "SELECT id, event_type, entity_id, payload_json, device_id FROM sync_events WHERE id > ?1 ORDER BY id ASC",
    )?;
    let rows = stmt.query_map(params![after_id], |row| {
        Ok(SyncEvent {
            id: row.get(0)?,
            event_type: row.get(1)?,
            entity_id: row.get(2)?,
            payload_json: row.get(3)?,
            device_id: row.get(4)?,
        })
    })?;
    let mut result = Vec::new();
    for row in rows {
        result.push(row?);
    }
    Ok(result)
}

fn add_tombstone(
    conn: &Connection,
    entity_type: &str,
    entity_id: &str,
    device_id: &str,
    deleted_at: i64,
) -> Result<()> {
    conn.execute(
        r#"
        INSERT INTO tombstones(entity_type, entity_id, device_id, deleted_at)
        VALUES (?1, ?2, ?3, ?4)
        ON CONFLICT(entity_type, entity_id)
        DO UPDATE SET device_id = excluded.device_id, deleted_at = excluded.deleted_at
        "#,
        params![entity_type, entity_id, device_id, deleted_at],
    )?;
    Ok(())
}

fn soft_delete_work_at(conn: &Connection, work_id: i64, device_id: &str, at: i64) -> Result<()> {
    conn.execute(
        "UPDATE works SET deleted_at = ?1, updated_at = ?1 WHERE id = ?2",
        params![at, work_id],
    )?;
    add_tombstone(conn, "work", &work_id.to_string(), device_id, at)?;
    Ok(())
}

fn soft_delete_work(conn: &Connection, work_id: i64, device_id: &str) -> Result<()> {
    soft_delete_work_at(conn, work_id, device_id, now_ms())
}

/// 删除作品：软删除 + 写墓碑（同步会据此把手机端那份也移除），
/// 并把它的资产标成 superseded（队列不会再传，上传台账会被调用方清理）。
pub fn delete_works(conn: &Connection, work_ids: &[i64], device_id: &str) -> Result<usize> {
    let now = now_ms();
    let mut deleted = 0usize;
    for work_id in work_ids {
        soft_delete_work(conn, *work_id, device_id)?;
        // P06-1 / NOVEL-14：书库小说没有 assets，章节与 FTS 是它们的正文唯一落点；
        // 软删作品时必须一并清掉，否则搜索结果里仍会命中已删除的书。
        conn.execute("DELETE FROM chapters WHERE work_id = ?1", params![work_id])?;
        conn.execute(
            "UPDATE assets SET status = 'superseded', deleted_at = ?1, updated_at = ?1
             WHERE work_id = ?2 AND deleted_at IS NULL",
            params![now, work_id],
        )?;
        /*
         * ⚠️ **卷也要软删**（2026-10-17 补）。
         *
         * 原来这里只软删了 `works` 和 `assets`，`volumes` 原样留着 ——
         * 结果"已删除"的作品在 `volumes` 表里还有一堆活着的行：
         *
         * ```text
         *   works          9 条 → 已软删 ✅
         *   assets         9 条 → 已软删 ✅
         *   volumes        9 条 → **还活着** ❌   ← 就是这里漏的
         * ```
         *
         * 实测发现（删掉用户那 9 个被拆开的作品时）：删完 `works` 查不到了，
         * 但 `volumes` 里 9 行 `deleted_at IS NULL`，属于**孤儿数据**。
         *
         * 目前不会立刻出症状（读 `volumes` 的地方都按 `work_id` 过滤，
         * 而界面只列未删除的作品），但会**一直累积**：
         * 每次删作品都留一批，久了 `volumes` 表里全是幽灵行。
         *
         * 下面正好有个 `soft_delete_volume_at` 辅助函数（连墓碑一起处理），
         * 之前**没被调用** —— 用它。
         */
        let volume_ids: Vec<i64> = {
            let mut statement = conn
                .prepare("SELECT id FROM volumes WHERE work_id = ?1 AND deleted_at IS NULL")?;
            let rows = statement.query_map(params![work_id], |row| row.get::<_, i64>(0))?;
            rows.filter_map(Result::ok).collect()
        };
        for volume_id in volume_ids {
            soft_delete_volume_at(conn, volume_id, device_id, now)?;
        }
        deleted += 1;
    }
    if deleted > 0 {
        reindex_search(conn)?;
    }
    Ok(deleted)
}

/// 这部作品还有没有"未上传/未处理"的任务（界面用来提示"正在上传中"）。
pub fn work_has_pending_jobs(conn: &Connection, work_id: i64) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM jobs
         WHERE status IN ('pending', 'in_progress')
           AND (entity_id = ?1 OR payload_json LIKE '%\"work_id\":' || ?1 || '%')",
        params![work_id.to_string()],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

fn soft_delete_volume_at(conn: &Connection, volume_id: i64, device_id: &str, at: i64) -> Result<()> {
    conn.execute(
        "UPDATE volumes SET deleted_at = ?1, updated_at = ?1 WHERE id = ?2",
        params![at, volume_id],
    )?;
    add_tombstone(conn, "volume", &volume_id.to_string(), device_id, at)?;
    Ok(())
}

fn restore_work(conn: &Connection, work_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE works SET deleted_at = NULL, updated_at = ?1 WHERE id = ?2",
        params![now_ms(), work_id],
    )?;
    conn.execute(
        "DELETE FROM tombstones WHERE entity_type = 'work' AND entity_id = ?1",
        params![work_id.to_string()],
    )?;
    Ok(())
}

fn restore_volume(conn: &Connection, volume_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE volumes SET deleted_at = NULL, updated_at = ?1 WHERE id = ?2",
        params![now_ms(), volume_id],
    )?;
    conn.execute(
        "DELETE FROM tombstones WHERE entity_type = 'volume' AND entity_id = ?1",
        params![volume_id.to_string()],
    )?;
    Ok(())
}

fn cleanup_tombstones(conn: &Connection, older_than_ms: i64) -> Result<usize> {
    let changed = conn.execute(
        "DELETE FROM tombstones WHERE deleted_at < ?1",
        params![older_than_ms],
    )?;
    Ok(changed)
}

fn bookmark_row(
    conn: &Connection,
    id: &str,
) -> Result<Option<(Option<String>, Option<i64>)>> {
    let mut stmt = conn.prepare("SELECT label, deleted_at FROM bookmarks WHERE id = ?1")?;
    let mut rows = stmt.query(params![id])?;
    match rows.next()? {
        Some(row) => Ok(Some((row.get(0)?, row.get(1)?))),
        None => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
fn upsert_bookmark(
    conn: &Connection,
    id: &str,
    work_id: i64,
    entity_type: &str,
    entity_id: &str,
    position: &Value,
    label: Option<&str>,
    device_id: &str,
    updated_at: i64,
    deleted_at: Option<i64>,
) -> Result<()> {
    conn.execute(
        r#"
        INSERT INTO bookmarks(id, work_id, entity_type, entity_id, position_json, label, device_id, created_at, updated_at, deleted_at)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9)
        ON CONFLICT(id) DO UPDATE SET
            work_id = excluded.work_id,
            entity_type = excluded.entity_type,
            entity_id = excluded.entity_id,
            position_json = excluded.position_json,
            label = excluded.label,
            device_id = excluded.device_id,
            updated_at = excluded.updated_at,
            deleted_at = excluded.deleted_at
        "#,
        params![
            id,
            work_id,
            entity_type,
            entity_id,
            position.to_string(),
            label,
            device_id,
            updated_at,
            deleted_at
        ],
    )?;
    Ok(())
}

fn annotation_row(
    conn: &Connection,
    id: &str,
) -> Result<Option<(Option<String>, Option<i64>)>> {
    let mut stmt = conn.prepare("SELECT note, deleted_at FROM annotations WHERE id = ?1")?;
    let mut rows = stmt.query(params![id])?;
    match rows.next()? {
        Some(row) => Ok(Some((row.get(0)?, row.get(1)?))),
        None => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
fn upsert_annotation(
    conn: &Connection,
    id: &str,
    work_id: i64,
    entity_type: &str,
    entity_id: &str,
    position: &Value,
    selected_text: Option<&str>,
    note: Option<&str>,
    device_id: &str,
    updated_at: i64,
    deleted_at: Option<i64>,
) -> Result<()> {
    conn.execute(
        r#"
        INSERT INTO annotations(id, work_id, entity_type, entity_id, position_json, selected_text, note, device_id, created_at, updated_at, deleted_at)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?10)
        ON CONFLICT(id) DO UPDATE SET
            work_id = excluded.work_id,
            entity_type = excluded.entity_type,
            entity_id = excluded.entity_id,
            position_json = excluded.position_json,
            selected_text = excluded.selected_text,
            note = excluded.note,
            device_id = excluded.device_id,
            updated_at = excluded.updated_at,
            deleted_at = excluded.deleted_at
        "#,
        params![
            id,
            work_id,
            entity_type,
            entity_id,
            position.to_string(),
            selected_text,
            note,
            device_id,
            updated_at,
            deleted_at
        ],
    )?;
    Ok(())
}

fn apply_sync_events(conn: &Connection, events: &[SyncEvent]) -> Result<usize> {
    let mut applied = 0usize;

    for event in events {
        let payload: Value = serde_json::from_str(&event.payload_json).unwrap_or_else(|_| json!({}));
        let incoming_updated = payload
            .get("updatedAt")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);

        match event.event_type.as_str() {
            "progress_updated" => {
                let work_id: i64 = event.entity_id.parse()?;
                let position = payload.get("position").cloned().unwrap_or_else(|| json!({}));
                let local_updated: Option<i64> = conn
                    .query_row(
                        "SELECT updated_at FROM reading_progress WHERE work_id = ?1 AND device_id = ?2",
                        params![work_id, event.device_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if local_updated.unwrap_or(0) < incoming_updated {
                    set_progress_at(conn, work_id, &event.device_id, &position, incoming_updated)?;
                    applied += 1;
                }
            }
            "setting_updated" => {
                let key = payload
                    .get("key")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&event.entity_id);
                let value = payload.get("value").and_then(|v| v.as_str()).unwrap_or("");
                let local_updated: Option<i64> = conn
                    .query_row(
                        "SELECT updated_at FROM settings WHERE key = ?1",
                        params![key],
                        |row| row.get(0),
                    )
                    .optional()?;
                if local_updated.unwrap_or(0) < incoming_updated {
                    conn.execute(
                        "INSERT INTO settings(key, value, updated_at) VALUES (?1, ?2, ?3)
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                        params![key, value, incoming_updated],
                    )?;
                    applied += 1;
                }
            }
            "work_deleted" => {
                let work_id: i64 = event.entity_id.parse()?;
                let local_updated: Option<i64> = conn
                    .query_row(
                        "SELECT updated_at FROM works WHERE id = ?1",
                        params![work_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if local_updated.unwrap_or(0) < incoming_updated {
                    soft_delete_work_at(conn, work_id, &event.device_id, incoming_updated)?;
                    applied += 1;
                }
            }
            "volume_deleted" => {
                let volume_id: i64 = event.entity_id.parse()?;
                let local_updated: Option<i64> = conn
                    .query_row(
                        "SELECT updated_at FROM volumes WHERE id = ?1",
                        params![volume_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if local_updated.unwrap_or(0) < incoming_updated {
                    soft_delete_volume_at(conn, volume_id, &event.device_id, incoming_updated)?;
                    applied += 1;
                }
            }
            "bookmark_added" | "bookmark_updated" => {
                let id = payload
                    .get("bookmarkId")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&event.entity_id);
                let work_id = payload.get("workId").and_then(|v| v.as_i64()).unwrap_or(0);
                let entity_type = payload
                    .get("entityType")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let entity_id = payload
                    .get("entityId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let position = payload.get("position").cloned().unwrap_or_else(|| json!({}));
                let label = payload.get("label").and_then(|v| v.as_str());
                let local_updated: Option<i64> = conn
                    .query_row(
                        "SELECT updated_at FROM bookmarks WHERE id = ?1",
                        params![id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if local_updated.unwrap_or(0) < incoming_updated {
                    upsert_bookmark(
                        conn,
                        id,
                        work_id,
                        entity_type,
                        entity_id,
                        &position,
                        label,
                        &event.device_id,
                        incoming_updated,
                        None,
                    )?;
                    applied += 1;
                }
            }
            "bookmark_removed" => {
                let id = payload
                    .get("bookmarkId")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&event.entity_id);
                let work_id = payload.get("workId").and_then(|v| v.as_i64()).unwrap_or(0);
                let entity_type = payload
                    .get("entityType")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let entity_id = payload
                    .get("entityId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let position = payload.get("position").cloned().unwrap_or_else(|| json!({}));
                let label = payload.get("label").and_then(|v| v.as_str());
                let local_updated: Option<i64> = conn
                    .query_row(
                        "SELECT updated_at FROM bookmarks WHERE id = ?1",
                        params![id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if local_updated.unwrap_or(0) < incoming_updated {
                    upsert_bookmark(
                        conn,
                        id,
                        work_id,
                        entity_type,
                        entity_id,
                        &position,
                        label,
                        &event.device_id,
                        incoming_updated,
                        Some(incoming_updated),
                    )?;
                    applied += 1;
                }
            }
            "annotation_added" | "annotation_updated" => {
                let id = payload
                    .get("annotationId")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&event.entity_id);
                let work_id = payload.get("workId").and_then(|v| v.as_i64()).unwrap_or(0);
                let entity_type = payload
                    .get("entityType")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let entity_id = payload
                    .get("entityId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let position = payload.get("position").cloned().unwrap_or_else(|| json!({}));
                let selected_text = payload.get("selectedText").and_then(|v| v.as_str());
                let note = payload.get("note").and_then(|v| v.as_str());
                let local_updated: Option<i64> = conn
                    .query_row(
                        "SELECT updated_at FROM annotations WHERE id = ?1",
                        params![id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if local_updated.unwrap_or(0) < incoming_updated {
                    upsert_annotation(
                        conn,
                        id,
                        work_id,
                        entity_type,
                        entity_id,
                        &position,
                        selected_text,
                        note,
                        &event.device_id,
                        incoming_updated,
                        None,
                    )?;
                    applied += 1;
                }
            }
            "annotation_removed" => {
                let id = payload
                    .get("annotationId")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&event.entity_id);
                let work_id = payload.get("workId").and_then(|v| v.as_i64()).unwrap_or(0);
                let entity_type = payload
                    .get("entityType")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let entity_id = payload
                    .get("entityId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let position = payload.get("position").cloned().unwrap_or_else(|| json!({}));
                let selected_text = payload.get("selectedText").and_then(|v| v.as_str());
                let note = payload.get("note").and_then(|v| v.as_str());
                let local_updated: Option<i64> = conn
                    .query_row(
                        "SELECT updated_at FROM annotations WHERE id = ?1",
                        params![id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if local_updated.unwrap_or(0) < incoming_updated {
                    upsert_annotation(
                        conn,
                        id,
                        work_id,
                        entity_type,
                        entity_id,
                        &position,
                        selected_text,
                        note,
                        &event.device_id,
                        incoming_updated,
                        Some(incoming_updated),
                    )?;
                    applied += 1;
                }
            }
            _ => {}
        }
    }

    Ok(applied)
}

pub fn insert_job(conn: &Connection, job_type: &str, entity_id: &str, payload: &Value) -> Result<i64> {
    let now = now_ms();
    conn.execute(
        "INSERT INTO jobs(job_type, entity_id, payload_json, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?4)",
        params![job_type, entity_id, payload.to_string(), now],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn mark_job_done(conn: &Connection, job_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE jobs SET status = 'done', updated_at = ?1 WHERE id = ?2",
        params![now_ms(), job_id],
    )?;
    Ok(())
}

pub fn mark_job_failed(conn: &Connection, job_id: i64, error: &str) -> Result<()> {
    conn.execute(
        "UPDATE jobs SET status = 'failed', error = ?1, retry_count = retry_count + 1, updated_at = ?2 WHERE id = ?3",
        params![error, now_ms(), job_id],
    )?;
    Ok(())
}

pub fn set_setting(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        r#"
        INSERT INTO settings(key, value, updated_at) VALUES (?1, ?2, ?3)
        ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
        "#,
        params![key, value, now_ms()],
    )?;
    Ok(())
}

pub fn get_setting(conn: &Connection, key: &str) -> Result<Option<String>> {
    let mut stmt = conn.prepare("SELECT value FROM settings WHERE key = ?1")?;
    let mut rows = stmt.query(params![key])?;
    match rows.next()? {
        Some(row) => Ok(Some(row.get(0)?)),
        None => Ok(None),
    }
}

fn active_works(conn: &Connection) -> Result<Vec<(i64, String, String)>> {
    let mut stmt =
        conn.prepare("SELECT id, work_type, title FROM works WHERE deleted_at IS NULL ORDER BY id")?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    let mut result = Vec::new();
    for row in rows {
        result.push(row?);
    }
    Ok(result)
}

fn tombstone_count(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("SELECT COUNT(*) FROM tombstones", [], |row| row.get(0))?)
}

fn table_counts(conn: &Connection) -> Result<Vec<(String, i64)>> {
    let tables = [
        "works",
        "volumes",
        "chapters",
        "page_index",
        "remote_assets",
        "reading_progress",
        "sync_events",
        "jobs",
        "settings",
        "tombstones",
        "bookmarks",
        "annotations",
        "chapters_fts",
    ];
    let mut counts = Vec::new();
    for table in tables {
        let count: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get(0))?;
        counts.push((table.to_string(), count));
    }
    Ok(counts)
}

fn integrity_check(conn: &Connection) -> Result<()> {
    let result: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if result != "ok" {
        bail!("数据库完整性检查失败: {result}");
    }
    Ok(())
}

fn cmd_backup(db: &Path, backup_dir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(backup_dir)?;
    let backup_path = backup_dir.join(format!("wenman-backup-{}.db", now_ms()));

    let conn = open_db(db)?;
    integrity_check(&conn)?;
    conn.backup(DatabaseName::Main, &backup_path, None)?;

    let backup_conn = Connection::open(&backup_path)?;
    integrity_check(&backup_conn)?;
    let size = fs::metadata(&backup_path)?.len();
    println!(
        "备份完成: {}（{:.2} MB）",
        backup_path.display(),
        size as f64 / 1024.0 / 1024.0
    );
    Ok(backup_path)
}

fn cmd_restore(backup_db: &Path, target_db: &Path) -> Result<()> {
    if !backup_db.exists() {
        bail!("备份文件不存在: {}", backup_db.display());
    }

    let backup_conn = Connection::open(backup_db)?;
    integrity_check(&backup_conn)?;
    drop(backup_conn);

    let mut target = Connection::open(target_db)?;
    target.restore(DatabaseName::Main, backup_db, None::<fn(rusqlite::backup::Progress)>)?;
    integrity_check(&target)?;
    println!(
        "恢复完成: {} → {}",
        backup_db.display(),
        target_db.display()
    );
    Ok(())
}

#[derive(Debug)]
pub struct ChapterSearchHit {
    pub work_title: String,
    pub chapter_no: i64,
    pub chapter_title: String,
    pub char_offset: usize,
    pub snippet: String,
}

pub fn reindex_search(conn: &Connection) -> Result<usize> {
    conn.execute("DELETE FROM chapters_fts", [])?;
    let count = conn.execute(
        // P06-1 / NOVEL-14：已软删作品不再进入 FTS；否则删过的书还能被搜出来。
        "INSERT INTO chapters_fts(rowid, title, content)
         SELECT c.id, c.title, c.content FROM chapters c
         JOIN works w ON w.id = c.work_id
         WHERE w.deleted_at IS NULL",
        [],
    )?;
    Ok(count)
}

pub fn search_chapters(conn: &Connection, query: &str) -> Result<Vec<ChapterSearchHit>> {
    let mut hits = Vec::new();

    if query.chars().count() >= 3 {
        let escaped = query.replace('"', "\"\"");
        let fts_query = format!("\"{escaped}\"");
        let mut stmt = conn.prepare(
            r#"
            SELECT w.title, c.chapter_no, c.title, c.content
            FROM chapters_fts
            JOIN chapters c ON c.id = chapters_fts.rowid
            JOIN works w ON w.id = c.work_id
            WHERE chapters_fts MATCH ?1 AND w.deleted_at IS NULL
            ORDER BY rank
            LIMIT 50
            "#,
        )?;
        let rows = stmt.query_map(params![fts_query], |row| {
            let content: String = row.get(3)?;
            let needle = query.trim_matches('"');
            let byte_index = content.find(needle).unwrap_or(0);
            let char_offset = content[..byte_index].chars().count();
            let start = content[..byte_index]
                .char_indices()
                .rev()
                .nth(20)
                .map(|(i, _)| i)
                .unwrap_or(0);
            let end = content[byte_index..]
                .char_indices()
                .nth(needle.chars().count() + 30)
                .map(|(i, _)| byte_index + i)
                .unwrap_or(content.len());
            Ok(ChapterSearchHit {
                work_title: row.get(0)?,
                chapter_no: row.get(1)?,
                chapter_title: row.get(2)?,
                char_offset,
                snippet: content[start..end].replace('\n', " "),
            })
        })?;
        for row in rows {
            hits.push(row?);
        }
    } else {
        let like = format!("%{query}%");
        let mut stmt = conn.prepare(
            r#"
            SELECT w.title, c.chapter_no, c.title, c.content
            FROM chapters c
            JOIN works w ON w.id = c.work_id
            WHERE w.deleted_at IS NULL AND (c.content LIKE ?1 OR c.title LIKE ?1)
            ORDER BY w.id, c.chapter_no
            LIMIT 50
            "#,
        )?;
        let rows = stmt.query_map(params![like], |row| {
            let content: String = row.get(3)?;
            let byte_index = content.find(query).unwrap_or(0);
            let char_offset = content[..byte_index].chars().count();
            let start = content[..byte_index]
                .char_indices()
                .rev()
                .nth(20)
                .map(|(i, _)| i)
                .unwrap_or(0);
            let end = content[byte_index..]
                .char_indices()
                .nth(query.chars().count() + 30)
                .map(|(i, _)| byte_index + i)
                .unwrap_or(content.len());
            Ok(ChapterSearchHit {
                work_title: row.get(0)?,
                chapter_no: row.get(1)?,
                chapter_title: row.get(2)?,
                char_offset,
                snippet: content[start..end].replace('\n', " "),
            })
        })?;
        for row in rows {
            hits.push(row?);
        }
    }

    Ok(hits)
}

/// P06-1 / NOVEL-02：书库小说的章节目录（只取元数据，不搬正文）。
pub fn list_novel_chapters(
    conn: &Connection,
    work_id: i64,
) -> Result<Vec<(i64, String, i64)>> {
    let mut statement = conn.prepare(
        "SELECT c.chapter_no, c.title, COALESCE(NULLIF(c.word_count, 0), length(c.content))
         FROM chapters c JOIN works w ON w.id = c.work_id
         WHERE c.work_id = ?1 AND w.deleted_at IS NULL
         ORDER BY c.chapter_no",
    )?;
    let rows = statement.query_map(params![work_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    let mut chapters = Vec::new();
    for row in rows {
        chapters.push(row?);
    }
    Ok(chapters)
}

/// P06-1 / NOVEL-02：读书库小说的某一章正文（已删除作品返回 None）。
pub fn novel_chapter_content(
    conn: &Connection,
    work_id: i64,
    chapter_no: i64,
) -> Result<Option<(String, String)>> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT c.title, c.content FROM chapters c
             JOIN works w ON w.id = c.work_id
             WHERE c.work_id = ?1 AND c.chapter_no = ?2 AND w.deleted_at IS NULL",
            params![work_id, chapter_no],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(row)
}

fn cmd_search(db: &Path, query: &str) -> Result<()> {
    let conn = open_db(db)?;
    reindex_search(&conn)?;
    let hits = search_chapters(&conn, query)?;
    if hits.is_empty() {
        println!("没有找到: {query}");
        return Ok(());
    }
    for hit in hits {
        println!(
            "《{}》第{}章 {:?}（章内第 {} 字）\n  {}\n",
            hit.work_title, hit.chapter_no, hit.chapter_title, hit.char_offset, hit.snippet
        );
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ImportedPage {
    pub file_name: String,
    pub data_offset: i64,
    pub compressed_size: i64,
    pub uncompressed_size: i64,
    pub compression_method: i64,
    pub crc32: i64,
}

pub fn get_or_create_work(conn: &Connection, work_type: &str, title: &str) -> Result<i64> {
    let existing: Option<i64> = conn
        .query_row(
            "SELECT id FROM works WHERE work_type = ?1 AND title = ?2 AND deleted_at IS NULL",
            params![work_type, title],
            |row| row.get(0),
        )
        .optional()?;
    match existing {
        Some(id) => {
            // 重新导入同一部作品时，只往"按类存"的候选表里补一条导入名，
            // **不动 is_current** —— 否则用户手改过的书名会被导入名挤下去。
            if let Err(error) =
                upsert_metadata_option(conn, id, "title", title, "import", 0.9, None, None, None)
            {
                eprintln!("wenman: 记录导入书名失败：{error}");
            }
            Ok(id)
        }
        None => {
            let id = insert_work(conn, work_type, title, None)?;
            // 新作品的导入名就是当前值（之后检索到 / 手改的名字都由 is_current 决定用哪个）。
            if let Err(error) =
                upsert_metadata_option(conn, id, "title", title, "import", 0.9, None, None, None)
            {
                eprintln!("wenman: 记录导入书名失败：{error}");
            }
            let _ = set_current_metadata_option(conn, id, "title", title);
            Ok(id)
        }
    }
}

fn decode_zip_entry_name(raw: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(raw) {
        return text.to_string();
    }
    let (decoded, _, _) = encoding_rs::GBK.decode(raw);
    decoded.to_string()
}

fn is_image_entry(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        ".jpg", ".jpeg", ".png", ".webp", ".bmp", ".gif", ".avif", ".tif", ".tiff",
    ]
    .iter()
    .any(|extension| lower.ends_with(extension))
}

fn volume_number_from_folder(name: &str) -> Option<i64> {
    let regex = Regex::new(
        r"(?i)^(?:第\s*(\d+)\s*[卷册部巻]|vol[._ -]?(\d+)|v(\d+)|(\d+))(?:\s|$|[（(._\-])",
    )
    .ok()?;
    let captures = regex.captures(name.trim())?;
    for index in 1..=4 {
        if let Some(value) = captures.get(index) {
            if let Ok(number) = value.as_str().parse::<i64>() {
                return Some(number);
            }
        }
    }
    None
}

fn parent_components(name: &str) -> Vec<String> {
    let mut parts: Vec<String> = name
        .replace('\\', "/")
        .split('/')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect();
    if !parts.is_empty() {
        parts.pop();
    }
    parts
}

/// 解析 CBZ/ZIP。若压缩包是「系列/第1卷/...」这种多卷结构，会按卷分组；
/// 否则返回一个 `None` 分组，由调用方按文件名里的卷号导入。
fn parse_cbz_volume_groups(path: &Path) -> Result<Vec<(Option<i64>, Vec<ImportedPage>)>> {
    let file = File::open(path)?;
    let mut archive = zip::ZipArchive::new(file)?;
    let mut entries: Vec<(String, ImportedPage)> = Vec::new();

    for index in 0..archive.len() {
        let entry = archive.by_index(index)?;
        if entry.is_dir() {
            continue;
        }
        let name = decode_zip_entry_name(entry.name_raw()).replace('\\', "/");
        let compression_method = match entry.compression() {
            zip::CompressionMethod::Stored => 0,
            zip::CompressionMethod::Deflated => 8,
            other => bail!("不支持的 ZIP 压缩方法: {other:?}（{}）", name),
        };
        entries.push((
            name.clone(),
            ImportedPage {
                file_name: name,
                data_offset: entry.data_start() as i64,
                compressed_size: entry.compressed_size() as i64,
                uncompressed_size: entry.size() as i64,
                compression_method,
                crc32: entry.crc32() as i64,
            },
        ));
    }

    if entries.is_empty() {
        return Ok(Vec::new());
    }

    // 优先只保留图片；如果整个压缩包没有图片扩展名（少见），再退回全部文件。
    let image_entries: Vec<(String, ImportedPage)> = entries
        .iter()
        .filter(|(name, _)| is_image_entry(name))
        .map(|(name, page)| (name.clone(), page.clone()))
        .collect();
    let entries = if image_entries.is_empty() {
        entries
    } else {
        image_entries
    };

    // 计算所有页面父目录的公共前缀，判断是否存在「系列/第X卷」结构。
    let parents: Vec<Vec<String>> = entries
        .iter()
        .map(|(name, _)| parent_components(name))
        .collect();
    let min_len = parents.iter().map(Vec::len).min().unwrap_or(0);
    let mut common_len = min_len;
    for index in 0..min_len {
        let first = &parents[0][index];
        if parents.iter().any(|parts| &parts[index] != first) {
            common_len = index;
            break;
        }
    }

    let mut candidates = BTreeMap::<String, i64>::new();
    for parts in &parents {
        if parts.len() <= common_len {
            continue;
        }
        let folder = parts[common_len].clone();
        if let Some(volume_no) = volume_number_from_folder(&folder) {
            candidates.insert(folder, volume_no);
        }
    }

    // 至少两个卷目录才拆分；否则保持「整包一卷」的旧行为。
    let mut distinct_volume_numbers: Vec<i64> = candidates.values().copied().collect();
    distinct_volume_numbers.sort_unstable();
    distinct_volume_numbers.dedup();
    if distinct_volume_numbers.len() < 2 {
        let mut pages: Vec<ImportedPage> =
            entries.into_iter().map(|(_, page)| page).collect();
        pages.sort_by(|a, b| natord::compare(&a.file_name, &b.file_name));
        return Ok(vec![(None, pages)]);
    }

    let mut groups = BTreeMap::<i64, Vec<ImportedPage>>::new();
    for (name, page) in entries {
        let parts = parent_components(&name);
        let Some(folder) = parts.get(common_len) else {
            continue;
        };
        let Some(volume_no) = volume_number_from_folder(folder) else {
            continue;
        };
        groups.entry(volume_no).or_default().push(page);
    }

    let mut result: Vec<(Option<i64>, Vec<ImportedPage>)> = Vec::new();
    for (volume_no, mut pages) in groups {
        pages.sort_by(|a, b| natord::compare(&a.file_name, &b.file_name));
        result.push((Some(volume_no), pages));
    }
    Ok(result)
}

pub fn parse_cbz_pages(path: &Path) -> Result<Vec<ImportedPage>> {
    let groups = parse_cbz_volume_groups(path)?;
    Ok(groups
        .into_iter()
        .flat_map(|(_, pages)| pages)
        .collect())
}

/// MUPD-06：ZIP 里只有 PDF、没有图片页时，不能当 CBZ 漫画导入；
/// 返回 true 让主流程路由到 PDF 合集按卷渲染。
pub fn zip_is_pdf_only(path: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    let Ok(mut archive) = zip::ZipArchive::new(file) else {
        return false;
    };
    let mut pdf_count = 0usize;
    let mut image_count = 0usize;
    for index in 0..archive.len() {
        let Ok(entry) = archive.by_index(index) else {
            continue;
        };
        if entry.is_dir() {
            continue;
        }
        let name = decode_zip_entry_name(entry.name_raw()).replace('\\', "/");
        if name.to_ascii_lowercase().ends_with(".pdf") {
            pdf_count += 1;
        } else if is_image_entry(&name) {
            image_count += 1;
        }
    }
    pdf_count > 0 && image_count == 0
}

fn read_zip_text(archive: &mut zip::ZipArchive<File>, name: &str) -> Result<String> {
    let mut file = archive
        .by_name(name)
        .with_context(|| format!("ZIP 中找不到 {name}"))?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    // P06-1 / NOVEL-15：EPUB 里的 XHTML 可能是 GBK/UTF-16 编码，直接 from_utf8 会让
    // 整本中文书导入失败。复用 TXT 那套 BOM + UTF-8 + GBK 回退。
    let (text, _encoding) =
        decode_text(&buf).with_context(|| format!("{name} 编码无法识别（UTF-8/GBK/UTF-16）"))?;
    Ok(text)
}

fn element_text(node: roxmltree::Node<'_, '_>) -> String {
    node.descendants()
        .filter(|n| n.is_text())
        .filter_map(|n| n.text())
        .collect::<String>()
        .trim()
        .to_string()
}

fn resolve_href(base_file: &str, href: &str) -> String {
    let base = Path::new(base_file)
        .parent()
        .unwrap_or_else(|| Path::new(""));
    let joined = base.join(href);
    let mut parts: Vec<String> = Vec::new();
    for component in joined.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().to_string()),
            Component::ParentDir => {
                parts.pop();
            }
            _ => {}
        }
    }
    parts.join("/")
}

fn strip_tags(input: &str) -> String {
    // P06-1 / NOVEL-15：正文只取 body；head/title、nav 目录、script/style 都不进正文。
    let heads = Regex::new(r"(?is)<head[^>]*>.*?</head>").unwrap();
    let without_heads = heads.replace_all(input, " ");
    let navs = Regex::new(r"(?is)<nav[^>]*>.*?</nav>").unwrap();
    let without_navs = navs.replace_all(&without_heads, " ");
    let scripts = Regex::new(r"(?is)<script[^>]*>.*?</script>").unwrap();
    let without_scripts = scripts.replace_all(&without_navs, " ");
    let styles = Regex::new(r"(?is)<style[^>]*>.*?</style>").unwrap();
    let without_blocks = styles.replace_all(&without_scripts, " ");
    // 块级元素之间用空行分隔：阅读器按 /\n{2,}/ 分段，单换行会让整章退化成一个段落
    // （文本锚也会退化成整章粒度）。<br> 只是行内换行，保留单换行。
    let paragraph_breaks =
        Regex::new(r"(?i)</(?:p|div|h[1-6]|li|blockquote|section|article|tr)>").unwrap();
    let with_paragraphs = paragraph_breaks.replace_all(&without_blocks, "\n\n");
    let line_breaks = Regex::new(r"(?i)<br\s*/?>").unwrap();
    let with_breaks = line_breaks.replace_all(&with_paragraphs, "\n");
    let tags = Regex::new(r"(?is)<[^>]+>").unwrap();
    let text = tags.replace_all(&with_breaks, "");
    let named = text
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&hellip;", "…")
        .replace("&mdash;", "—")
        .replace("&ldquo;", "“")
        .replace("&rdquo;", "”");
    // 数字实体（&#20013; / &#x4e2d;）一并解码，否则会原样显示在正文里。
    let numeric = Regex::new(r"&#(x?[0-9A-Fa-f]+);").unwrap();
    let text = numeric.replace_all(&named, |caps: &regex::Captures| {
        let raw = &caps[1];
        let parsed = if let Some(hex) = raw.strip_prefix('x') {
            u32::from_str_radix(hex, 16).ok()
        } else {
            raw.parse::<u32>().ok()
        };
        parsed
            .and_then(char::from_u32)
            .map(|ch| ch.to_string())
            .unwrap_or_else(|| caps[0].to_string())
    });
    text.lines()
        .map(|line| line.trim())
        .fold(Vec::<String>::new(), |mut lines, line| {
            // 段内单换行保留；连续空行压成一个（保证段落之间是空行）。
            if line.is_empty() && lines.last().map(|last| last.is_empty()).unwrap_or(false) {
                return lines;
            }
            lines.push(line.to_string());
            lines
        })
        .join("\n")
        .trim()
        .to_string()
}

/// 去掉正文开头的章节标题行：TXT 切片把标题行也算进正文，会和章节标题重复。
fn drop_leading_title_line(content: &str, title: &str) -> String {
    let trimmed = content.trim_start_matches(['\r', '\n']);
    let mut lines = trimmed.lines();
    let Some(first) = lines.next() else {
        return String::new();
    };
    if first.trim() == title.trim() {
        return lines.collect::<Vec<_>>().join("\n").trim().to_string();
    }
    trimmed.to_string()
}

pub fn parse_epub_chapters(path: &Path) -> Result<Vec<(String, String)>> {
    let file = File::open(path)?;
    let mut archive = zip::ZipArchive::new(file)?;

    let container = read_zip_text(&mut archive, "META-INF/container.xml")?;
    let container_doc = roxmltree::Document::parse(&container)?;
    let rootfile = container_doc
        .descendants()
        .find(|n| n.tag_name().name() == "rootfile")
        .ok_or_else(|| anyhow!("container.xml 中没有 rootfile"))?;
    let opf_path = rootfile
        .attribute("full-path")
        .ok_or_else(|| anyhow!("rootfile 缺少 full-path"))?
        .to_string();

    let opf = read_zip_text(&mut archive, &opf_path)?;
    let opf_doc = roxmltree::Document::parse(&opf)?;

    let mut manifest = std::collections::HashMap::new();
    for item in opf_doc.descendants().filter(|n| n.tag_name().name() == "item") {
        if let (Some(id), Some(href)) = (item.attribute("id"), item.attribute("href")) {
            manifest.insert(id.to_string(), href.to_string());
        }
    }

    let parse_options = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let mut chapters = Vec::new();
    let mut chapter_no = 1usize;

    for itemref in opf_doc
        .descendants()
        .filter(|n| n.tag_name().name() == "itemref")
    {
        let Some(idref) = itemref.attribute("idref") else {
            continue;
        };
        let Some(href) = manifest.get(idref) else {
            continue;
        };
        let full_path = resolve_href(&opf_path, href);
        let xhtml = read_zip_text(&mut archive, &full_path)
            .with_context(|| format!("读取章节失败: {full_path}"))?;

        let mut title = String::new();
        if let Ok(doc) = roxmltree::Document::parse_with_options(&xhtml, parse_options) {
            // 标题优先取 body 里的 h1~h3；没有再用 head/title，避免把页眉书名当章名。
            let body = doc
                .descendants()
                .find(|n| n.tag_name().name() == "body");
            title = body
                .and_then(|body| {
                    body.descendants()
                        .find(|n| matches!(n.tag_name().name(), "h1" | "h2" | "h3"))
                        .map(element_text)
                })
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    doc.descendants()
                        .find(|n| n.tag_name().name() == "title")
                        .map(element_text)
                })
                .unwrap_or_default();
        }
        if title.is_empty() {
            title = format!("第{chapter_no}章");
        }
        let content = drop_leading_title_line(&strip_tags(&xhtml), &title);
        chapters.push((title, content));
        chapter_no += 1;
    }

    Ok(chapters)
}

fn decode_text(bytes: &[u8]) -> Result<(String, String)> {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Ok((
            String::from_utf8(bytes[3..].to_vec()).context("UTF-8 BOM 解码失败")?,
            "utf-8-bom".to_string(),
        ));
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let (text, _, had_errors) = encoding_rs::UTF_16LE.decode(bytes);
        if had_errors {
            bail!("UTF-16LE 解码出现错误");
        }
        return Ok((text.into_owned(), "utf-16le".to_string()));
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let (text, _, had_errors) = encoding_rs::UTF_16BE.decode(bytes);
        if had_errors {
            bail!("UTF-16BE 解码出现错误");
        }
        return Ok((text.into_owned(), "utf-16be".to_string()));
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => Ok((text.to_string(), "utf-8".to_string())),
        Err(_) => {
            let (text, _, had_errors) = encoding_rs::GBK.decode(bytes);
            if had_errors {
                bail!("UTF-8 解码失败，GBK 解码也出现错误");
            }
            Ok((text.into_owned(), "gbk".to_string()))
        }
    }
}

pub fn parse_txt_chapters(path: &Path) -> Result<Vec<(String, String)>> {
    let bytes = fs::read(path)?;
    let (text, _encoding) = decode_text(&bytes)?;
    let text = text.replace("\r\n", "\n").replace('\r', "\n");

    let title_re = Regex::new(
        r"^(第[0-9一二三四五六七八九十百千万零〇两]+[章回节卷部篇集].*|序章.*|楔子.*|引子.*|前言.*|后记.*|尾声.*|番外.*|终章.*|Chapter\s+\d+.*|CHAPTER\s+[IVXLCDM]+.*)$",
    )
    .unwrap();

    let mut starts: Vec<(usize, String)> = Vec::new();
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if !trimmed.is_empty() && trimmed.chars().count() <= 50 && title_re.is_match(trimmed) {
            starts.push((offset, trimmed.to_string()));
        }
        offset += line.len();
    }

    if starts.is_empty() {
        return Ok(vec![("全文".to_string(), text)]);
    }

    let mut chapters = Vec::new();
    for (i, (start, title)) in starts.iter().enumerate() {
        let end = starts.get(i + 1).map(|(s, _)| *s).unwrap_or(text.len());
        let content = drop_leading_title_line(&text[*start..end], title);
        chapters.push((title.clone(), content));
    }
    Ok(chapters)
}

fn cmd_import_cbz(db: &Path, work_title: &str, volume_no: i64, cbz: &Path) -> Result<()> {
    let groups = parse_cbz_volume_groups(cbz)?;
    let total_pages: usize = groups.iter().map(|(_, pages)| pages.len()).sum();
    if groups.is_empty() || total_pages == 0 {
        bail!("CBZ 中没有页面");
    }
    let conn = open_db(db)?;
    let work_id = get_or_create_work(&conn, "manga", work_title)?;
    let mut imported_volumes = 0usize;
    for (parsed_volume_no, pages) in groups {
        if pages.is_empty() {
            continue;
        }
        let effective_volume_no = parsed_volume_no.unwrap_or(volume_no);
        let volume_id = insert_volume(
            &conn,
            work_id,
            effective_volume_no,
            &format!("第{effective_volume_no}卷"),
            pages.len() as i64,
        )?;
        for (index, page) in pages.iter().enumerate() {
            insert_page_index(
                &conn,
                volume_id,
                (index + 1) as i64,
                &page.file_name,
                page.data_offset,
                page.compressed_size,
                page.uncompressed_size,
                page.compression_method,
                page.crc32,
            )?;
        }
        imported_volumes += 1;
    }
    println!(
        "导入 CBZ 完成：《{}》{} 卷，{} 页 → {}",
        work_title,
        imported_volumes,
        total_pages,
        db.display()
    );
    Ok(())
}

fn cmd_import_epub(db: &Path, work_title: &str, epub: &Path) -> Result<()> {
    let chapters = parse_epub_chapters(epub)?;
    if chapters.is_empty() {
        bail!("EPUB 中没有章节");
    }
    let conn = open_db(db)?;
    let work_id = get_or_create_work(&conn, "novel", work_title)?;
    for (i, (title, content)) in chapters.iter().enumerate() {
        insert_chapter(
            &conn,
            work_id,
            (i + 1) as i64,
            title,
            content,
            content.chars().count() as i64,
        )?;
    }
    reindex_search(&conn)?;
    println!(
        "导入 EPUB 完成：《{}》{} 章 → {}",
        work_title,
        chapters.len(),
        db.display()
    );
    Ok(())
}

fn cmd_import_txt(db: &Path, work_title: &str, txt: &Path) -> Result<()> {
    let chapters = parse_txt_chapters(txt)?;
    if chapters.is_empty() {
        bail!("TXT 中没有章节");
    }
    let conn = open_db(db)?;
    let work_id = get_or_create_work(&conn, "novel", work_title)?;
    for (i, (title, content)) in chapters.iter().enumerate() {
        insert_chapter(
            &conn,
            work_id,
            (i + 1) as i64,
            title,
            content,
            content.chars().count() as i64,
        )?;
    }
    reindex_search(&conn)?;
    println!(
        "导入 TXT 完成：《{}》{} 章 → {}",
        work_title,
        chapters.len(),
        db.display()
    );
    Ok(())
}

fn cmd_import_pdf(
    db: &Path,
    work_title: &str,
    volume_no: i64,
    pdf: &Path,
    dpi: u32,
    quality: u8,
) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let cbz = temp.path().join("converted.cbz");
    let pages = pdf_to_cbz(pdf, &cbz, dpi, quality)?;
    cmd_import_cbz(db, work_title, volume_no, &cbz)?;
    println!("PDF 导入完成：{pages} 页");
    Ok(())
}

fn cmd_import_7z(db: &Path, work_title: &str, volume_no: i64, archive: &Path) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let cbz = temp.path().join("converted.cbz");
    let pages = sevenz_to_cbz(archive, &cbz)?;
    cmd_import_cbz(db, work_title, volume_no, &cbz)?;
    println!("7Z 导入完成：{pages} 页");
    Ok(())
}

fn cmd_convert_import_selftest() -> Result<()> {
    let db = Path::new("test-import-convert.db");
    let _ = fs::remove_file(db);
    let temp = tempfile::tempdir()?;

    let pdf = temp.path().join("test.pdf");
    make_test_pdf(&pdf, 5)?;
    cmd_import_pdf(db, "PDF 导入测试漫画", 1, &pdf, 72, 85)?;

    let images_dir = temp.path().join("images");
    let sevenz = temp.path().join("test.7z");
    make_test_7z(&images_dir, &sevenz, 4)?;
    cmd_import_7z(db, "7Z 导入测试漫画", 1, &sevenz)?;

    let conn = open_db(db)?;
    let works: i64 = conn.query_row("SELECT COUNT(*) FROM works", [], |row| row.get(0))?;
    let pages: i64 = conn.query_row("SELECT COUNT(*) FROM page_index", [], |row| row.get(0))?;
    if works != 2 || pages != 9 {
        bail!("转换导入数量错误: works={works} pages={pages}");
    }
    println!("转换导入链路 OK：works={works} pages={pages}");
    println!("\nPDF/7Z 转换 + 导入 PoC 验证通过。");
    Ok(())
}

pub fn make_test_cbz(path: &Path, page_count: usize) -> Result<()> {
    let file = File::create(path)?;
    let mut writer = zip::ZipWriter::new(file);
    for page in 0..page_count {
        let name = format!("{:04}.jpg", page + 1);
        let data: Vec<u8> = (0..(1024 + page * 17)).map(|i| ((i + page) % 256) as u8).collect();
        let method = if page % 3 == 0 {
            zip::CompressionMethod::Stored
        } else {
            zip::CompressionMethod::Deflated
        };
        writer.start_file(name, zip::write::SimpleFileOptions::default().compression_method(method))?;
        writer.write_all(&data)?;
    }
    writer.finish()?;
    Ok(())
}

pub fn make_test_epub(path: &Path) -> Result<()> {
    let file = File::create(path)?;
    let mut writer = zip::ZipWriter::new(file);
    let stored = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let deflated = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

    writer.start_file("mimetype", stored)?;
    writer.write_all(b"application/epub+zip")?;
    writer.start_file("META-INF/container.xml", deflated)?;
    writer.write_all(
        br#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#,
    )?;
    writer.start_file("OEBPS/content.opf", deflated)?;
    writer.write_all(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="book-id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="book-id">urn:uuid:wenman-import-test</dc:identifier>
    <dc:title>导入测试 EPUB</dc:title>
  </metadata>
  <manifest>
    <item id="c1" href="chapter-0001.xhtml" media-type="application/xhtml+xml"/>
    <item id="c2" href="chapter-0002.xhtml" media-type="application/xhtml+xml"/>
    <item id="c3" href="chapter-0003.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="c1"/><itemref idref="c2"/><itemref idref="c3"/></spine>
</package>"#
            .as_bytes(),
    )?;
    for i in 1..=3 {
        let xhtml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE html>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>第{i}章</title></head>
<body><h1>第{i}章 EPUB导入测试</h1><p>这是第{i}章正文，标记 EPUB_MARK_{i}。</p></body></html>"#
        );
        writer.start_file(format!("OEBPS/chapter-{i:04}.xhtml"), deflated)?;
        writer.write_all(xhtml.as_bytes())?;
    }
    writer.finish()?;
    Ok(())
}

fn cmd_import_selftest() -> Result<()> {
    // 同 cmd_selftest：产物进临时目录，不要污染仓库根。
    let _self_dir = tempfile::tempdir().context("创建导入自检临时目录")?;
    let db = _self_dir.path().join("test-import.db");
    let cbz = _self_dir.path().join("test-import.cbz");
    let epub = _self_dir.path().join("test-import.epub");
    let txt = _self_dir.path().join("test-import.txt");
    let db = db.as_path();
    let cbz = cbz.as_path();
    let epub = epub.as_path();
    let txt = txt.as_path();

    make_test_cbz(cbz, 20)?;
    cmd_import_cbz(db, "导入测试漫画", 1, cbz)?;

    make_test_epub(epub)?;
    cmd_import_epub(db, "导入测试 EPUB 小说", epub)?;

    fs::write(
        txt,
        "第1章 TXT开始\n这是第一章正文，标记 TXT_MARK_1。\n\n第2章 TXT继续\n这是第二章正文，标记 TXT_MARK_2。\n",
    )?;
    cmd_import_txt(db, "导入测试 TXT 小说", txt)?;

    let conn = open_db(db)?;
    let works: i64 = conn.query_row("SELECT COUNT(*) FROM works", [], |row| row.get(0))?;
    let pages: i64 = conn.query_row("SELECT COUNT(*) FROM page_index", [], |row| row.get(0))?;
    let chapters: i64 = conn.query_row("SELECT COUNT(*) FROM chapters", [], |row| row.get(0))?;
    if works != 3 || pages != 20 || chapters != 5 {
        bail!("导入数量错误: works={works} pages={pages} chapters={chapters}");
    }

    let hits = search_chapters(&conn, "EPUB_MARK_2")?;
    if hits.is_empty() || hits[0].chapter_no != 2 {
        bail!("EPUB 导入后搜索失败: {hits:?}");
    }
    let hits = search_chapters(&conn, "TXT_MARK_2")?;
    if hits.is_empty() || hits[0].chapter_no != 2 {
        bail!("TXT 导入后搜索失败: {hits:?}");
    }

    println!("导入链路 OK：works={works} pages={pages} chapters={chapters}");
    println!("\n导入链路 PoC 验证通过。");
    Ok(())
}

fn cmd_inspect(db: &Path) -> Result<()> {
    let conn = open_db(db)?;
    for (table, count) in table_counts(&conn)? {
        println!("{table:>18}: {count}");
    }
    Ok(())
}

fn cmd_perf_test(work_count: i64, chapters_per_work: i64) -> Result<()> {
    let db = Path::new("perf-store.db");
    let _ = fs::remove_file(db);
    let mut conn = open_db(db)?;

    let insert_start = Instant::now();
    let tx = conn.transaction()?;
    for work in 0..work_count {
        let work_id = insert_work(&tx, "novel", &format!("性能测试作品{work}"), None)?;
        for chapter in 1..=chapters_per_work {
            insert_chapter(
                &tx,
                work_id,
                chapter,
                &format!("第{chapter}章 性能测试"),
                "这是性能测试正文内容，用来填充数据库。",
                3000,
            )?;
        }
    }
    tx.commit()?;
    let insert_elapsed = insert_start.elapsed();

    let chapter_count = work_count * chapters_per_work;
    println!("插入完成：works={work_count} chapters={chapter_count}，耗时 {:.0} ms", insert_elapsed.as_millis());

    let start = Instant::now();
    let works: i64 = conn.query_row(
        "SELECT COUNT(*) FROM works WHERE deleted_at IS NULL",
        [],
        |row| row.get(0),
    )?;
    println!("查询作品总数: {works}，耗时 {:.2} ms", start.elapsed().as_secs_f64() * 1000.0);

    let mid_work: i64 = work_count / 2;
    let work_id: i64 = conn.query_row(
        "SELECT id FROM works WHERE title = ?1",
        params![format!("性能测试作品{mid_work}")],
        |row| row.get(0),
    )?;

    let start = Instant::now();
    let chapter_title: String = conn.query_row(
        "SELECT title FROM chapters WHERE work_id = ?1 AND chapter_no = ?2",
        params![work_id, chapters_per_work / 2],
        |row| row.get(0),
    )?;
    println!(
        "查询指定章节: {chapter_title:?}，耗时 {:.2} ms",
        start.elapsed().as_secs_f64() * 1000.0
    );

    set_progress(&conn, work_id, "perf-device", &json!({"type": "novel", "chapter": 50}))?;
    let start = Instant::now();
    let (device, _position, _ts) = latest_progress(&conn, work_id)?.unwrap();
    println!(
        "查询阅读进度: {device}，耗时 {:.2} ms",
        start.elapsed().as_secs_f64() * 1000.0
    );

    let start = Instant::now();
    let chapters: i64 = conn.query_row(
        "SELECT COUNT(*) FROM chapters WHERE work_id = ?1",
        params![work_id],
        |row| row.get(0),
    )?;
    println!(
        "查询作品章节数: {chapters}，耗时 {:.2} ms",
        start.elapsed().as_secs_f64() * 1000.0
    );

    let db_size = fs::metadata(db)?.len();
    println!("数据库大小: {:.2} MB", db_size as f64 / 1024.0 / 1024.0);
    Ok(())
}

fn cmd_concurrency_test(thread_count: usize, ops: usize) -> Result<()> {
    let db = PathBuf::from("concurrency-store.db");
    let _ = fs::remove_file(&db);
    let _ = fs::remove_file(db.with_extension("db-wal"));
    let _ = fs::remove_file(db.with_extension("db-shm"));

    let setup = open_db(&db)?;
    let mut work_ids = Vec::new();
    for i in 0..thread_count {
        work_ids.push(insert_work(
            &setup,
            "novel",
            &format!("并发测试作品{i}"),
            None,
        )?);
    }
    drop(setup);

    let start = Instant::now();
    let mut handles = Vec::new();
    for thread in 0..thread_count {
        let path = db.clone();
        let work_id = work_ids[thread];
        handles.push(std::thread::spawn(move || -> Result<()> {
            let conn = open_db(&path)?;
            let device = format!("device-{thread}");
            for op in 0..ops {
                append_sync_event(
                    &conn,
                    "progress_updated",
                    &work_id.to_string(),
                    &json!({"page": op, "updatedAt": now_ms()}),
                    &device,
                )?;
                set_progress(
                    &conn,
                    work_id,
                    &device,
                    &json!({"type": "novel", "chapter": op}),
                )?;
            }
            Ok(())
        }));
    }

    for handle in handles {
        handle.join().unwrap()?;
    }
    let elapsed = start.elapsed();

    let conn = open_db(&db)?;
    let events: i64 = conn.query_row("SELECT COUNT(*) FROM sync_events", [], |row| row.get(0))?;
    let progress: i64 = conn.query_row("SELECT COUNT(*) FROM reading_progress", [], |row| row.get(0))?;
    let expected_events = (thread_count * ops) as i64;
    let expected_progress = thread_count as i64;

    if events != expected_events || progress != expected_progress {
        bail!(
            "并发写入数量错误: events={events}/{expected_events} progress={progress}/{expected_progress}"
        );
    }

    println!(
        "并发测试 OK：{} 个设备 × {} 次写入，耗时 {:.0} ms",
        thread_count,
        ops,
        elapsed.as_millis()
    );
    println!("sync_events={events} reading_progress={progress}");
    Ok(())
}

fn cmd_selftest() -> Result<()> {
    // 全部自检产物都放进一个临时目录，**跑完自动删**。
    //
    // 以前这里用的是 `Path::new("test-store.db")` 这类相对路径 —— 它们相对的是
    // **cargo 的工作目录**（也就是 wenman-core/），于是每跑一次自检就在仓库里
    // 留下 5 个 311KB 的 .db 和一个 test-backup-dir/。因为 cmd_selftest 长期
    // 没有调用者，这些垃圾一直没出现过；一旦它开始跑，仓库立刻变脏。
    // 用 tempdir 后，这个目录随 `_self_dir` 一起在函数结束时被删掉。
    let _self_dir = tempfile::tempdir().context("创建自检临时目录")?;
    let dir = |name: &str| _self_dir.path().join(name);

    let db = dir("test-store.db");
    let db = db.as_path();
    let conn = open_db(db)?;

    // 漫画
    let manga_id = insert_work(&conn, "manga", "测试漫画", Some("作者A"))?;
    let volume_id = insert_volume(&conn, manga_id, 1, "第1卷", 3)?;
    insert_page_index(&conn, volume_id, 1, "0001.jpg", 1000, 500, 1200, 8, 0x1234)?;
    insert_page_index(&conn, volume_id, 2, "0002.jpg", 1600, 450, 1100, 8, 0x5678)?;
    insert_page_index(&conn, volume_id, 3, "0003.jpg", 2200, 300, 900, 0, 0x9abc)?;
    insert_remote_asset(&conn, manga_id, "manga_cbz", -100123, 10, Some("file-cbz"), Some(111), 5_000_000)?;
    insert_remote_asset(&conn, manga_id, "original", -100456, 20, Some("file-pdf"), Some(222), 12_000_000)?;

    // 小说
    let novel_id = insert_work(&conn, "novel", "测试小说", Some("作者B"))?;
    insert_chapter(
        &conn,
        novel_id,
        1,
        "第一章 开始",
        "这是第一章正文。文漫搜索标记 NOVEL_ALPHA 出现在这里。",
        3200,
    )?;
    insert_chapter(
        &conn,
        novel_id,
        2,
        "第二章 继续",
        "这是第二章正文。另一个标记 NOVEL_BETA 出现在这里。",
        2800,
    )?;
    insert_remote_asset(&conn, novel_id, "novel_epub", -100789, 30, Some("file-epub"), Some(333), 800_000)?;
    insert_remote_asset(&conn, novel_id, "original", -100456, 40, Some("file-txt"), Some(444), 300_000)?;

    // 全文搜索：统一数据库内建 FTS5
    reindex_search(&conn)?;
    let hits = search_chapters(&conn, "NOVEL_ALPHA")?;
    if hits.is_empty() || hits[0].work_title != "测试小说" || hits[0].chapter_no != 1 {
        bail!("统一数据库全文搜索失败: {hits:?}");
    }
    println!(
        "统一搜索 OK：命中《{}》第{}章，章内第 {} 字",
        hits[0].work_title, hits[0].chapter_no, hits[0].char_offset
    );

    // 阅读进度：两台设备，后更新的胜出
    set_progress(&conn, manga_id, "windows-01", &json!({"type": "manga", "volume": 1, "page": 12}))?;
    std::thread::sleep(std::time::Duration::from_millis(5));
    set_progress(&conn, manga_id, "android-01", &json!({"type": "manga", "volume": 1, "page": 27}))?;
    let (device, position, _ts) = latest_progress(&conn, manga_id)?
        .ok_or_else(|| anyhow!("没有阅读进度"))?;
    if device != "android-01" || !position.contains("\"page\":27") {
        bail!("最新进度错误: device={device} position={position}");
    }
    println!("阅读进度 OK：最新设备={device} position={position}");

    // 同步事件
    let e1 = append_sync_event(&conn, "progress_updated", &manga_id.to_string(), &json!({"page": 12}), "windows-01")?;
    let e2 = append_sync_event(&conn, "setting_updated", "reader.theme", &json!({"value": "dark"}), "android-01")?;
    if e2 <= e1 {
        bail!("同步事件 id 不递增");
    }
    let events = sync_events_after(&conn, e1)?;
    if events.len() != 1 || events[0].event_type != "setting_updated" {
        bail!("同步事件增量拉取失败: {events:?}");
    }
    println!("同步事件 OK：增量拉取 {} 条", events.len());

    // 后台任务
    let job1 = insert_job(&conn, "thumbnail", "manga:1", &json!({"page": 1}))?;
    mark_job_done(&conn, job1)?;
    let job2 = insert_job(&conn, "upload", "manga:1", &json!({"asset": "cbz"}))?;
    mark_job_failed(&conn, job2, "FLOOD_WAIT")?;
    let done: i64 = conn.query_row("SELECT COUNT(*) FROM jobs WHERE status='done'", [], |row| row.get(0))?;
    let failed: i64 = conn.query_row("SELECT COUNT(*) FROM jobs WHERE status='failed'", [], |row| row.get(0))?;
    if done != 1 || failed != 1 {
        bail!("任务状态错误: done={done} failed={failed}");
    }
    println!("后台任务 OK：done={done} failed={failed}");

    // 设置
    set_setting(&conn, "reader.theme", "dark")?;
    set_setting(&conn, "cache.limit_mb", "512")?;
    if get_setting(&conn, "reader.theme")?.as_deref() != Some("dark") {
        bail!("设置读取失败");
    }
    println!("设置 OK：reader.theme=dark");

    // 同步事件合并：进度
    let base = now_ms();
    let merge_events = vec![
        SyncEvent {
            id: 1001,
            event_type: "progress_updated".to_string(),
            entity_id: manga_id.to_string(),
            payload_json: json!({"position": {"type": "manga", "volume": 1, "page": 99}, "updatedAt": base + 1000}).to_string(),
            device_id: "android-01".to_string(),
        },
        SyncEvent {
            id: 1002,
            event_type: "progress_updated".to_string(),
            entity_id: manga_id.to_string(),
            payload_json: json!({"position": {"type": "manga", "volume": 1, "page": 1}, "updatedAt": base - 1000}).to_string(),
            device_id: "android-01".to_string(),
        },
    ];
    let applied = apply_sync_events(&conn, &merge_events)?;
    let (_device, position, _ts) = latest_progress(&conn, manga_id)?.unwrap();
    if !position.contains("\"page\":99") {
        bail!("进度合并失败: {position}");
    }
    println!("同步合并 OK：进度按 updatedAt 最新者胜，应用 {applied} 条");

    // 同步事件合并：设置
    let merge_settings = vec![
        SyncEvent {
            id: 1003,
            event_type: "setting_updated".to_string(),
            entity_id: "reader.theme".to_string(),
            payload_json: json!({"key": "reader.theme", "value": "sepia", "updatedAt": base + 2000}).to_string(),
            device_id: "android-01".to_string(),
        },
        SyncEvent {
            id: 1004,
            event_type: "setting_updated".to_string(),
            entity_id: "reader.theme".to_string(),
            payload_json: json!({"key": "reader.theme", "value": "light", "updatedAt": base - 2000}).to_string(),
            device_id: "windows-01".to_string(),
        },
    ];
    let applied = apply_sync_events(&conn, &merge_settings)?;
    if get_setting(&conn, "reader.theme")?.as_deref() != Some("sepia") {
        bail!("设置合并失败");
    }
    println!("同步合并 OK：设置按 updatedAt 最新者胜，应用 {applied} 条");

    // 软删除 + 墓碑
    let temp_id = insert_work(&conn, "manga", "待删除作品", None)?;
    soft_delete_work(&conn, temp_id, "windows-01")?;
    if active_works(&conn)?.iter().any(|(id, _, _)| *id == temp_id) {
        bail!("软删除失败：作品仍然出现在活跃列表");
    }
    if tombstone_count(&conn)? == 0 {
        bail!("墓碑记录失败");
    }
    println!("软删除 OK：作品已隐藏，墓碑已写入");

    // 删除恢复
    restore_work(&conn, temp_id)?;
    if !active_works(&conn)?.iter().any(|(id, _, _)| *id == temp_id) {
        bail!("删除恢复失败：作品没有回到活跃列表");
    }
    println!("删除恢复 OK：作品已恢复，墓碑已删除");

    // 卷删除/恢复
    let temp_volume = insert_volume(&conn, manga_id, 99, "临时卷", 0)?;
    soft_delete_volume_at(&conn, temp_volume, "windows-01", now_ms())?;
    let deleted: Option<i64> = conn.query_row(
        "SELECT deleted_at FROM volumes WHERE id = ?1",
        params![temp_volume],
        |row| row.get(0),
    )?;
    if deleted.is_none() {
        bail!("卷软删除失败");
    }
    restore_volume(&conn, temp_volume)?;
    let restored: Option<i64> = conn.query_row(
        "SELECT deleted_at FROM volumes WHERE id = ?1",
        params![temp_volume],
        |row| row.get(0),
    )?;
    if restored.is_some() {
        bail!("卷恢复失败");
    }
    println!("卷删除/恢复 OK");

    // 墓碑清理
    add_tombstone(&conn, "work", "old-entity", "windows-01", now_ms() - 10_000_000)?;
    let before = tombstone_count(&conn)?;
    let cleaned = cleanup_tombstones(&conn, now_ms() - 5_000_000)?;
    let after = tombstone_count(&conn)?;
    if cleaned == 0 || after >= before {
        bail!("墓碑清理失败: before={before} cleaned={cleaned} after={after}");
    }
    println!("墓碑清理 OK：清理 {cleaned} 条");

    // 书签同步合并
    let bookmark_id = "bookmark-1";
    let merge_bookmarks = vec![
        SyncEvent {
            id: 2001,
            event_type: "bookmark_added".to_string(),
            entity_id: bookmark_id.to_string(),
            payload_json: json!({
                "bookmarkId": bookmark_id,
                "workId": manga_id,
                "entityType": "volume",
                "entityId": volume_id.to_string(),
                "position": {"page": 12},
                "label": "旧书签",
                "updatedAt": base + 1000
            })
            .to_string(),
            device_id: "android-01".to_string(),
        },
        SyncEvent {
            id: 2002,
            event_type: "bookmark_updated".to_string(),
            entity_id: bookmark_id.to_string(),
            payload_json: json!({
                "bookmarkId": bookmark_id,
                "workId": manga_id,
                "entityType": "volume",
                "entityId": volume_id.to_string(),
                "position": {"page": 15},
                "label": "新书签",
                "updatedAt": base + 2000
            })
            .to_string(),
            device_id: "windows-01".to_string(),
        },
        SyncEvent {
            id: 2003,
            event_type: "bookmark_updated".to_string(),
            entity_id: bookmark_id.to_string(),
            payload_json: json!({
                "bookmarkId": bookmark_id,
                "workId": manga_id,
                "entityType": "volume",
                "entityId": volume_id.to_string(),
                "position": {"page": 1},
                "label": "过期书签",
                "updatedAt": base - 1000
            })
            .to_string(),
            device_id: "android-01".to_string(),
        },
    ];
    let applied = apply_sync_events(&conn, &merge_bookmarks)?;
    let (label, deleted_at) =
        bookmark_row(&conn, bookmark_id)?.ok_or_else(|| anyhow!("书签没有写入"))?;
    if label.as_deref() != Some("新书签") || deleted_at.is_some() {
        bail!("书签合并失败: label={label:?} deleted_at={deleted_at:?}");
    }
    println!("书签合并 OK：按 updatedAt 最新者胜，应用 {applied} 条");

    let remove_bookmark = vec![SyncEvent {
        id: 2004,
        event_type: "bookmark_removed".to_string(),
        entity_id: bookmark_id.to_string(),
        payload_json: json!({
            "bookmarkId": bookmark_id,
            "workId": manga_id,
            "entityType": "volume",
            "entityId": volume_id.to_string(),
            "position": {"page": 15},
            "updatedAt": base + 3000
        })
        .to_string(),
        device_id: "android-01".to_string(),
    }];
    apply_sync_events(&conn, &remove_bookmark)?;
    let (_label, deleted_at) = bookmark_row(&conn, bookmark_id)?.unwrap();
    if deleted_at.is_none() {
        bail!("书签删除事件没有生效");
    }
    println!("书签删除 OK：deleted_at 已写入");

    // 批注同步合并
    let annotation_id = "annotation-1";
    let merge_annotations = vec![
        SyncEvent {
            id: 3001,
            event_type: "annotation_added".to_string(),
            entity_id: annotation_id.to_string(),
            payload_json: json!({
                "annotationId": annotation_id,
                "workId": novel_id,
                "entityType": "chapter",
                "entityId": "1",
                "position": {"charOffset": 100},
                "selectedText": "选中的文字",
                "note": "旧批注",
                "updatedAt": base + 1000
            })
            .to_string(),
            device_id: "android-01".to_string(),
        },
        SyncEvent {
            id: 3002,
            event_type: "annotation_updated".to_string(),
            entity_id: annotation_id.to_string(),
            payload_json: json!({
                "annotationId": annotation_id,
                "workId": novel_id,
                "entityType": "chapter",
                "entityId": "1",
                "position": {"charOffset": 100},
                "selectedText": "选中的文字",
                "note": "新批注",
                "updatedAt": base + 2000
            })
            .to_string(),
            device_id: "windows-01".to_string(),
        },
    ];
    let applied = apply_sync_events(&conn, &merge_annotations)?;
    let (note, deleted_at) =
        annotation_row(&conn, annotation_id)?.ok_or_else(|| anyhow!("批注没有写入"))?;
    if note.as_deref() != Some("新批注") || deleted_at.is_some() {
        bail!("批注合并失败: note={note:?} deleted_at={deleted_at:?}");
    }
    println!("批注合并 OK：按 updatedAt 最新者胜，应用 {applied} 条");

    // migration 测试：v1 -> v3
    let migrate_db = dir("test-migrate.db");
    let migrate_db = migrate_db.as_path();
    let _ = fs::remove_file(migrate_db);
    {
        let old_conn = Connection::open(migrate_db)?;
        old_conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        schema_v1(&old_conn)?;
        set_user_version(&old_conn, 1)?;
        insert_work(&old_conn, "manga", "旧版作品", None)?;
    }
    let migrated = open_db(migrate_db)?;
    let version = user_version(&migrated)?;
    if version != SCHEMA_VERSION {
        bail!("migration 失败：user_version={version}（应为 {SCHEMA_VERSION}）");
    }
    if !column_exists(&migrated, "works", "deleted_at")? {
        bail!("migration 失败：works.deleted_at 不存在");
    }
    if !table_exists(&migrated, "bookmarks")? || !table_exists(&migrated, "annotations")? {
        bail!("migration 失败：bookmarks/annotations 表不存在");
    }
    if !column_exists(&migrated, "chapters", "content")? {
        bail!("migration 失败：chapters.content 不存在");
    }
    if !table_exists(&migrated, "chapters_fts")? {
        bail!("migration 失败：chapters_fts 不存在");
    }
    if !column_exists(&migrated, "volumes", "completeness")?
        || !table_exists(&migrated, "volume_chapter_map")?
    {
        bail!("migration 失败：v7 卷话映射结构不存在");
    }
    let old_title: String = migrated.query_row(
        "SELECT title FROM works WHERE title = '旧版作品'",
        [],
        |row| row.get(0),
    )?;
    if old_title != "旧版作品" {
        bail!("migration 失败：旧数据丢失");
    }
    println!("migration OK：v1 → v7，旧数据保留");

    // ⭐ migration 测试：v10 → v11（音频：works.ambient_color）
    //
    // 这条测试的价值在于**验证旧数据一字节不丢**。v11 是纯 ALTER TABLE，
    // 但它跑在所有历史数据库上，必须证明不会碰坏既有内容。
    let audio_db = dir("test-migrate-audio.db");
    let audio_db = audio_db.as_path();
    let _ = fs::remove_file(audio_db);
    let seeded_work_id: i64;
    {
        // 先造一个"v10 状态"的库：schema 跑到 v10，塞一条漫画作品
        let old = Connection::open(audio_db)?;
        old.execute_batch("PRAGMA foreign_keys = ON;")?;
        schema_v1(&old)?;
        set_user_version(&old, 1)?;
        migrate_v2(&old)?;
        migrate_v3(&old)?;
        migrate_v4(&old)?;
        migrate_v5(&old)?;
        migrate_v6(&old)?;
        migrate_v7(&old)?;
        migrate_v8(&old)?;
        migrate_v9(&old)?;
        migrate_v10(&old)?;
        set_user_version(&old, 10)?;
        seeded_work_id = insert_work(&old, "manga", "迁移前的漫画", Some("作者甲"))?;
        assert!(
            !column_exists(&old, "works", "ambient_color")?,
            "v10 不应有 ambient_color 列"
        );
    }

    let upgraded = open_db(audio_db)?;
    let v = user_version(&upgraded)?;
    if v != SCHEMA_VERSION {
        bail!("v11 迁移失败：user_version={v}（应为 {SCHEMA_VERSION}）");
    }
    if !column_exists(&upgraded, "works", "ambient_color")? {
        bail!("v11 迁移失败：works.ambient_color 不存在");
    }
    // 旧数据必须完好
    let (title, author, wtype): (String, Option<String>, String) = upgraded.query_row(
        "SELECT title, author, work_type FROM works WHERE id = ?1",
        params![seeded_work_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if title != "迁移前的漫画" || author.as_deref() != Some("作者甲") || wtype != "manga" {
        bail!("v11 迁移破坏了旧数据：title={title} author={author:?} work_type={wtype}");
    }
    // 新列默认为 NULL
    if work_ambient_color(&upgraded, seeded_work_id)?.is_some() {
        bail!("v11 迁移后新列应为 NULL");
    }
    // 写入 → 读回
    set_work_ambient_color(&upgraded, seeded_work_id, Some("#9b5c3f"))?;
    let got = work_ambient_color(&upgraded, seeded_work_id)?;
    if got.as_deref() != Some("#9b5c3f") {
        bail!("ambient_color 读回不一致：{got:?}");
    }
    // 清除
    set_work_ambient_color(&upgraded, seeded_work_id, None)?;
    if work_ambient_color(&upgraded, seeded_work_id)?.is_some() {
        bail!("ambient_color 清除失败");
    }
    // 空字符串应视为"没算过"
    set_work_ambient_color(&upgraded, seeded_work_id, Some("   "))?;
    if work_ambient_color(&upgraded, seeded_work_id)?.is_some() {
        bail!("空白 ambient_color 应返回 None");
    }
    drop(upgraded);
    println!("migration OK：v10 → v11（音频），旧数据保留，ambient_color 可读写");

    // ⭐ migration 测试：v11 → v12（音频单开两张表）
    //
    // 这条测试的**唯一目的**是证明"音频搬家没有碰坏漫画/小说一个字节"。
    // v12 只做 CREATE TABLE，所以被破坏的可能性理论上为零 —— 但"理论上"
    // 正是所有迁移事故的开场白，所以这里做**逐行 dump 比对**而不是抽查：
    // 迁移前后把 works / volumes / chapters / assets / remote_assets /
    // reading_progress 六张表的所有行按列值拼成字符串，排序后整体比较。
    //
    // 同时验证新表的 CHECK 真的在管事（否则"曲目/单集"之外的值会被悄悄写进去）。
    let audio2_db = dir("test-migrate-audio12.db");
    let audio2_db = audio2_db.as_path();
    let _ = fs::remove_file(audio2_db);

    /// 把一张表的所有行按列值拼成一个可比较的字符串（列序与建表一致）。
    /// 用 SQL 拼接而不是逐列取类型，是为了避免在测试里重复一遍类型定义。
    fn dump_table(conn: &Connection, table: &str, columns: &[&str]) -> Result<Vec<String>> {
        let expr = columns
            .iter()
            .map(|c| format!("IFNULL(CAST([{c}] AS TEXT), '<null>')"))
            .collect::<Vec<_>>()
            .join(" || '|' || ");
        let sql = format!("SELECT {expr} FROM [{table}] ORDER BY 1");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    let dump_all = |conn: &Connection| -> Result<Vec<(&'static str, Vec<String>)>> {
        Ok(vec![
            (
                "works",
                dump_table(conn, "works", &["id", "work_type", "title", "author", "metadata_json"])?,
            ),
            (
                "volumes",
                dump_table(conn, "volumes", &["id", "work_id", "volume_no", "title", "page_count"])?,
            ),
            (
                "chapters",
                dump_table(conn, "chapters", &["id", "work_id", "chapter_no", "title", "word_count"])?,
            ),
            (
                "assets",
                dump_table(
                    conn,
                    "assets",
                    &["id", "work_id", "unit_type", "unit_key", "asset_path", "asset_format"],
                )?,
            ),
            (
                "remote_assets",
                dump_table(
                    conn,
                    "remote_assets",
                    &["work_id", "asset_type", "channel_id", "message_id", "file_size"],
                )?,
            ),
            (
                "reading_progress",
                dump_table(conn, "reading_progress", &["work_id", "device_id", "position_json"])?,
            ),
        ])
    };

    // 类型标注留着（`dump_all` 的返回类型不短），但初值不必给：
    // 它一定会在下面那个块里被赋值一次。
    let before_v12: Vec<(&'static str, Vec<String>)>;
    let seeded_manga_id: i64;
    {
        // 造一个"v11 状态"的库，塞进漫画 + 小说两种既有数据
        let old = Connection::open(audio2_db)?;
        old.execute_batch("PRAGMA foreign_keys = ON;")?;
        schema_v1(&old)?;
        set_user_version(&old, 1)?;
        migrate_v2(&old)?;
        migrate_v3(&old)?;
        migrate_v4(&old)?;
        migrate_v5(&old)?;
        migrate_v6(&old)?;
        migrate_v7(&old)?;
        migrate_v8(&old)?;
        migrate_v9(&old)?;
        migrate_v10(&old)?;
        migrate_v11(&old)?;
        set_user_version(&old, 11)?;

        seeded_manga_id = insert_work(&old, "manga", "迁移前的漫画", Some("作者甲"))?;
        let volume_id = insert_volume(&old, seeded_manga_id, 1, "第一卷", 12)?;
        insert_chapter(&old, seeded_manga_id, 1, "第一话", "正文内容", 4)?;
        let now = now_ms();
        old.execute(
            "INSERT INTO assets(
                 work_id, unit_type, unit_key, volume_no, chapter_no, chapter_title,
                 source_path, asset_path, asset_format, page_count, cover_page, status,
                 created_at, updated_at)
             VALUES (?1, 'volume', 'v1', 1, NULL, NULL, NULL, 'C:/x/a.cbz', 'cbz', 12, 0,
                     'local', ?2, ?2)",
            params![seeded_manga_id, now],
        )?;
        insert_remote_asset(&old, seeded_manga_id, "cbz", -1001234567890, 42, None, None, 12345)?;
        let _ = volume_id;

        // 小说也塞一条：证明"两种既有 work_type"都不受影响
        let novel_id = insert_work(&old, "novel", "迁移前的小说", None)?;
        insert_chapter(&old, novel_id, 1, "第一章", "小说正文", 4)?;

        assert!(table_exists(&old, "works")?);
        assert!(
            !table_exists(&old, "audio_works")?,
            "v11 不应有 audio_works 表"
        );
        before_v12 = dump_all(&old)?;
    }

    let upgraded2 = open_db(audio2_db)?;
    let v12 = user_version(&upgraded2)?;
    // 用 SCHEMA_VERSION 而不是写死 12：这条测试只关心"v11 升上来之后
    // 音频两张表存在且既有数据没被动过"，不关心此刻的版本号是多少。
    // 写死数字的话，每加一次迁移它就会红一次（v13 加的时候就红了一次）。
    if v12 != SCHEMA_VERSION {
        bail!("v12 迁移失败：user_version={v12}（应为 {SCHEMA_VERSION}）");
    }

    // ① 新表必须存在
    if !table_exists(&upgraded2, "audio_works")? || !table_exists(&upgraded2, "audio_assets")? {
        bail!("v12 迁移失败：audio_works / audio_assets 不存在");
    }

    // ② ⭐ 既有数据逐行比对：必须**完全一致**
    let after_v12 = dump_all(&upgraded2)?;
    if before_v12.len() != after_v12.len() {
        bail!("v12 比对表数量不一致");
    }
    for ((name, before), (name2, after)) in before_v12.iter().zip(after_v12.iter()) {
        assert_eq!(name, name2);
        if before != after {
            let changed = before
                .iter()
                .zip(after.iter())
                .find(|(a, b)| a != b)
                .map(|(a, b)| format!("{a}  →  {b}"))
                .unwrap_or_else(|| {
                    format!("行数 {} → {}", before.len(), after.len())
                });
            bail!("v12 迁移改动了 {name} 表：{changed}");
        }
    }
    // 新表必须是空的（迁移不该"顺手"造数据）
    let aw_count: i64 = upgraded2.query_row("SELECT COUNT(*) FROM audio_works", [], |r| r.get(0))?;
    let aa_count: i64 = upgraded2.query_row("SELECT COUNT(*) FROM audio_assets", [], |r| r.get(0))?;
    if aw_count != 0 || aa_count != 0 {
        bail!("v12 迁移后新表应为空，实际 audio_works={aw_count} audio_assets={aa_count}");
    }

    // ③ 作品 / 曲目的读写往返
    let album_id = insert_audio_work(&upgraded2, AUDIO_KIND_MUSIC, "唱片甲", Some("歌手A"))?;
    // 同一张专辑再问一次必须复用，不能建出第二张（且必须告诉调用方"不是新建的"）
    let (again, again_created) =
        get_or_create_audio_work(&upgraded2, AUDIO_KIND_MUSIC, "唱片甲", Some("歌手A"))?;
    if again != album_id {
        bail!("get_or_create_audio_work 没有复用已有专辑：{album_id} vs {again}");
    }
    if again_created {
        bail!("复用已有专辑时不该报告成\"新建\"（补偿逻辑会误删别人的专辑）");
    }
    // 同名专辑但艺术家不同 → 必须是另一张，且要报告"是新建的"
    let (other, other_created) =
        get_or_create_audio_work(&upgraded2, AUDIO_KIND_MUSIC, "唱片甲", Some("歌手B"))?;
    if other == album_id {
        bail!("不同艺术家的同名专辑被并成了一张");
    }
    if !other_created {
        bail!("新建专辑时应该报告 created=true");
    }
    let podcast_id = insert_audio_work(&upgraded2, AUDIO_KIND_PODCAST, "播客组合", None)?;

    let asset_id = upsert_audio_asset(
        &upgraded2, album_id, AUDIO_UNIT_TRACK, "01 - 歌一.flac", "C:/m/01.flac",
        128_000_000, Some("sha256:abc"), Some(320.5), Some(192_000), Some(24), Some(2),
        Some(5894), Some("歌手A"), Some("歌一"), Some(1), Some(1),
    )?;
    upsert_audio_asset(
        &upgraded2, album_id, AUDIO_UNIT_TRACK, "02 - 歌二.flac", "C:/m/02.flac",
        20_000_000, None, Some(180.0), Some(44_100), Some(16), Some(2),
        Some(836), Some("歌手A"), Some("歌二"), Some(1), Some(2),
    )?;
    let episode_id = upsert_audio_asset(
        &upgraded2, podcast_id, AUDIO_UNIT_EPISODE, "第 1 期.flac", "C:/p/01.flac",
        30_000_000, None, Some(1800.0), Some(48_000), Some(16), Some(2),
        Some(120), None, Some("第 1 期"), None, None,
    )?;
    let tracks = list_audio_assets(&upgraded2, album_id)?;
    if tracks.len() != 2 {
        bail!("list_audio_assets 应返回 2 条，实际 {}", tracks.len());
    }
    // 排序必须是 01 → 02
    if !tracks[0].1.starts_with("01") || !tracks[1].1.starts_with("02") {
        bail!("曲目排序错误：{:?} / {:?}", tracks[0].1, tracks[1].1);
    }

    // 幂等：同一个文件名再写一次应更新而非新增
    let same = upsert_audio_asset(
        &upgraded2, album_id, AUDIO_UNIT_TRACK, "01 - 歌一.flac", "C:/m/01.flac",
        128_000_000, Some("sha256:abc"), Some(320.5), Some(192_000), Some(24), Some(2),
        Some(5894), Some("歌手A"), Some("歌一"), Some(1), Some(1),
    )?;
    if same != asset_id {
        bail!("同文件名重复写入应更新同一行，实际新增了 {same}");
    }
    let all: i64 = upgraded2.query_row(
        "SELECT COUNT(*) FROM audio_assets WHERE audio_work_id = ?1",
        params![album_id],
        |r| r.get(0),
    )?;
    if all != 2 {
        bail!("重复写入后曲目数应为 2，实际 {all}");
    }

    // ④ ⭐ 无曲号/同名曲号都必须能进库（真实素材里是常态）
    //    这条是刻意用来守住"不给 disc/track 加 UNIQUE"这个决定的。
    let mut untagged = 0usize;
    for name in ["无标签甲.flac", "无标签乙.flac"] {
        upsert_audio_asset(
            &upgraded2, album_id, AUDIO_UNIT_TRACK, name, &format!("C:/m/{name}"),
            1_000, None, None, None, None, None, None, None, None, None, None,
        )?;
        untagged += 1;
    }
    if untagged != 2 {
        bail!("无曲号的曲目写入失败");
    }

    // ⑤ CHECK 必须在管事
    for (kind, why) in [("audiobook", "非法 content_kind"), ("", "空 content_kind")] {
        let outcome = upgraded2.execute(
            "INSERT INTO audio_works(content_kind, title, created_at, updated_at)
             VALUES (?1, 'x', 0, 0)",
            params![kind],
        );
        if outcome.is_ok() {
            bail!("{why} 竟然被写进了 audio_works（CHECK 没生效）");
        }
    }
    for unit in ["volume", "chapter", "song"] {
        let outcome = upgraded2.execute(
            "INSERT INTO audio_assets(
                 audio_work_id, unit_type, file_name, local_path, file_size, created_at, updated_at)
             VALUES (?1, ?2, 'x.flac', 'C:/x', 1, 0, 0)",
            params![album_id, unit],
        );
        if outcome.is_ok() {
            bail!("audio_assets.unit_type 接受了非法值 {unit}（CHECK 没生效）");
        }
    }
    // 同一个作品里同名文件必须被拒（文件身份靠它）
    let dup = upgraded2.execute(
        "INSERT INTO audio_assets(
             audio_work_id, unit_type, file_name, local_path, file_size, created_at, updated_at)
         VALUES (?1, 'track', '01 - 歌一.flac', 'C:/m/x.flac', 1, 0, 0)",
        params![album_id],
    );
    if dup.is_ok() {
        bail!("同一作品里的同名文件竟然重复入库");
    }
    // 但**不同**作品里同名文件必须允许
    upsert_audio_asset(
        &upgraded2, other, AUDIO_UNIT_TRACK, "01 - 歌一.flac", "C:/m2/01.flac",
        1_000, None, None, None, None, None, None, None, None, None, None,
    )?;

    // ⑥ 远程定位与环境色
    set_audio_asset_remote(&upgraded2, asset_id, -1001234567890, 777)?;
    let (chan, msg): (Option<i64>, Option<i64>) = upgraded2.query_row(
        "SELECT remote_channel_id, remote_message_id FROM audio_assets WHERE id = ?1",
        params![asset_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if chan != Some(-1001234567890) || msg != Some(777) {
        bail!("远程定位回读不一致：{chan:?} / {msg:?}");
    }
    set_audio_work_ambient_color(&upgraded2, album_id, Some("#9b5c3f"))?;
    if audio_work_ambient_color(&upgraded2, album_id)?.as_deref() != Some("#9b5c3f") {
        bail!("audio_works.ambient_color 回读不一致");
    }
    set_audio_work_ambient_color(&upgraded2, album_id, Some("   "))?;
    if audio_work_ambient_color(&upgraded2, album_id)?.is_some() {
        bail!("空白 ambient_color 应返回 None");
    }
    let _ = episode_id;

    // ⑦ 删除作品后列表里不该再有它的曲目
    delete_audio_work(&upgraded2, album_id)?;
    if !list_audio_assets(&upgraded2, album_id)?.is_empty() {
        bail!("删除后仍能列出曲目");
    }

    drop(upgraded2);
    let _ = fs::remove_file(audio2_db);
    println!(
        "migration OK：v11 → v12（音频单开表），既有数据逐行一致，新表 CHECK 生效"
    );

    // ⭐ migration 测试：v12 → v13（补 audio_assets.title）
    //
    // 这条测试是有来历的：给 `audio_assets` 补 title 列时我改了 `migrate_v12`
    // 本身，以为"v12 还没提交出去，改了没关系"。结果开发机上那个库**已经跑过 v12**
    // （`user_version` 就是 12），`migrate_v12` 再也不会执行 ——
    // 真机导入音频直接报 `table audio_assets has no column named title`。
    //
    // 所以这条测试**专门造一个"已跑到 v12、但没有 title 列"的库**，
    // 证明 v13 能把它修好，并且不碰里面的数据。
    let v13_db = dir("test-migrate-audio13.db");
    let v13_db = v13_db.as_path();
    let _ = fs::remove_file(v13_db);
    let seeded_track_id: i64;
    {
        let old = Connection::open(v13_db)?;
        old.execute_batch("PRAGMA foreign_keys = ON;")?;
        schema_v1(&old)?;
        set_user_version(&old, 1)?;
        migrate_v2(&old)?;
        migrate_v3(&old)?;
        migrate_v4(&old)?;
        migrate_v5(&old)?;
        migrate_v6(&old)?;
        migrate_v7(&old)?;
        migrate_v8(&old)?;
        migrate_v9(&old)?;
        migrate_v10(&old)?;
        migrate_v11(&old)?;
        // 手工造一个"v12 的 audio_assets"：**故意不带 title 列**
        old.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS audio_works (
                id            INTEGER PRIMARY KEY AUTOINCREMENT,
                content_kind  TEXT NOT NULL CHECK (content_kind IN ('music', 'podcast')),
                title         TEXT NOT NULL,
                album_artist  TEXT,
                year          INTEGER,
                genre         TEXT,
                series_key    TEXT,
                ambient_color TEXT,
                cover_path    TEXT,
                metadata_json TEXT,
                created_at    INTEGER NOT NULL,
                updated_at    INTEGER NOT NULL,
                deleted_at    INTEGER
            );
            CREATE TABLE IF NOT EXISTS audio_assets (
                id                INTEGER PRIMARY KEY AUTOINCREMENT,
                audio_work_id     INTEGER NOT NULL
                                  REFERENCES audio_works(id) ON DELETE CASCADE,
                unit_type         TEXT NOT NULL CHECK (unit_type IN ('track', 'episode')),
                artist            TEXT,
                disc_no           INTEGER,
                track_no          INTEGER,
                duration_secs     REAL,
                sample_rate       INTEGER,
                bit_depth         INTEGER,
                channels          INTEGER,
                bitrate_kbps      INTEGER,
                local_path        TEXT NOT NULL,
                file_name         TEXT NOT NULL,
                file_size         INTEGER NOT NULL,
                content_hash      TEXT,
                cover_mime        TEXT,
                cover_bytes       INTEGER,
                lyrics_json       TEXT,
                remote_channel_id INTEGER,
                remote_message_id INTEGER,
                status            TEXT NOT NULL DEFAULT 'local',
                created_at        INTEGER NOT NULL,
                updated_at        INTEGER NOT NULL,
                deleted_at        INTEGER,
                UNIQUE(audio_work_id, file_name)
            );
            "#,
        )?;
        set_user_version(&old, 12)?;
        let now = now_ms();
        old.execute(
            "INSERT INTO audio_works(content_kind, title, created_at, updated_at)
             VALUES ('music', '迁移前的专辑', ?1, ?1)",
            params![now],
        )?;
        let work_id = old.last_insert_rowid();
        old.execute(
            "INSERT INTO audio_assets(
                 audio_work_id, unit_type, file_name, local_path, file_size, created_at, updated_at)
             VALUES (?1, 'track', '01.flac', 'C:/m/01.flac', 100, ?2, ?2)",
            params![work_id, now],
        )?;
        seeded_track_id = old.last_insert_rowid();
        assert!(
            !column_exists(&old, "audio_assets", "title")?,
            "造出来的 v12 库不该有 title 列"
        );
    }

    let upgraded3 = open_db(v13_db)?;
    let v13 = user_version(&upgraded3)?;
    if v13 != SCHEMA_VERSION {
        bail!("v13 迁移失败：user_version={v13}（应为 {SCHEMA_VERSION}）");
    }
    if !column_exists(&upgraded3, "audio_assets", "title")? {
        bail!("v13 迁移失败：audio_assets.title 仍然不存在");
    }
    // 旧行必须完好，新列默认 NULL
    let (file_name, local_path, title): (String, String, Option<String>) = upgraded3.query_row(
        "SELECT file_name, local_path, title FROM audio_assets WHERE id = ?1",
        params![seeded_track_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if file_name != "01.flac" || local_path != "C:/m/01.flac" {
        bail!("v13 迁移破坏了旧数据：file_name={file_name} local_path={local_path}");
    }
    if title.is_some() {
        bail!("v13 补的新列应为 NULL，实际 {title:?}");
    }
    // 补的列必须真的能用
    upgraded3.execute(
        "UPDATE audio_assets SET title = '无地自容' WHERE id = ?1",
        params![seeded_track_id],
    )?;
    let wrote: Option<String> = upgraded3.query_row(
        "SELECT title FROM audio_assets WHERE id = ?1",
        params![seeded_track_id],
        |row| row.get(0),
    )?;
    if wrote.as_deref() != Some("无地自容") {
        bail!("v13 补的 title 列写不进去：{wrote:?}");
    }
    drop(upgraded3);
    let _ = fs::remove_file(v13_db);
    println!("migration OK：v12 → v13（audio_assets.title），旧数据保留，新列可用");

    // 备份 / 恢复
    let source_db = dir("test-backup-source.db");
    let backup_dir = dir("test-backup-dir");
    let restore_db = dir("test-restore.db");
    let source_db = source_db.as_path();
    let backup_dir = backup_dir.as_path();
    let restore_db = restore_db.as_path();
    let _ = fs::remove_file(source_db);
    let _ = fs::remove_file(restore_db);
    let _ = fs::remove_dir_all(backup_dir);

    let source = open_db(source_db)?;
    insert_work(&source, "manga", "备份前作品", None)?;
    let backup_path = cmd_backup(source_db, backup_dir)?;
    insert_work(&source, "novel", "备份后作品", None)?;
    drop(source);

    cmd_restore(&backup_path, restore_db)?;
    let restored = open_db(restore_db)?;
    let count: i64 = restored.query_row("SELECT COUNT(*) FROM works", [], |row| row.get(0))?;
    if count != 1 {
        bail!("恢复后作品数量错误: {count}");
    }
    let title: String = restored.query_row("SELECT title FROM works LIMIT 1", [], |row| row.get(0))?;
    if title != "备份前作品" {
        bail!("恢复后内容错误: {title}");
    }
    println!("备份/恢复 OK：恢复后数据与备份时一致");

    println!("\n数据模型 PoC 验证通过。");
    cmd_inspect(db)?;
    Ok(())
}



#[derive(Debug, Clone, Serialize)]
pub struct ImportResult {
    pub work_id: i64,
    pub volume_no: i64,
    pub volume_id: Option<i64>,
    pub page_count: usize,
    pub chapter_count: usize,
    pub volume_count: usize,
    pub replaced: bool,
    #[serde(default)]
    pub local_metadata: Option<crate::local_metadata::LocalMetadata>,
    #[serde(default)]
    pub chapter_no: Option<f64>,
    #[serde(default)]
    pub chapter_title: Option<String>,
    #[serde(default)]
    pub asset_id: Option<i64>,
    #[serde(default)]
    pub asset_path: Option<String>,
    #[serde(default)]
    pub cover_path: Option<String>,
}

/// 一次导入的可选项（P04-1 / E-1/E-2）。
#[derive(Debug, Clone, Default)]
pub struct ImportOptions {
    /// 同话/同卷内容不同时是否允许覆盖（默认拒绝，避免静默覆盖）。
    pub allow_replace: bool,
    /// 用户原始来源路径（CBZ/PDF/7z/目录）：写进 `assets.source_path` 用于去重。
    pub source_path: Option<String>,
    /// 用户原始来源的内容指纹（与 `source_content_hash` 同口径）。
    pub content_hash: Option<String>,
    /// P08-2 / META-13：原始来源（PDF/7z/散图目录/EPUB）里解析出的本地元数据。
    /// 转换后的临时 CBZ 不再携带源包元数据，必须由调用方带进来参与分组/封面选择。
    pub local_metadata: Option<crate::local_metadata::LocalMetadata>,
}

fn sha256_file_bytes(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn dir_content_hash(dir: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    fn walk(root: &Path, dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, files)?;
            } else if path.is_file() {
                files.push(path);
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    walk(dir, dir, &mut files)?;
    files.sort_by(|a, b| {
        let a = a.strip_prefix(dir).unwrap_or(a).to_string_lossy().replace('\\', "/");
        let b = b.strip_prefix(dir).unwrap_or(b).to_string_lossy().replace('\\', "/");
        a.cmp(&b)
    });
    let mut hasher = Sha256::new();
    hasher.update(b"wenman-dir-v1\0");
    for file in files {
        let relative = file
            .strip_prefix(dir)
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        hasher.update(relative.as_bytes());
        hasher.update([0u8]);
        hasher.update(sha256_file_bytes(&file)?.as_bytes());
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// 计算用户源内容的稳定指纹（P04-1 / MUPD-04/08）。
///
/// * CBZ/ZIP：按页面条目（名字 + 解压后长度 + CRC32）做指纹 —— 规范化打包会原样
///   复制页面条目，所以“用户原 CBZ”和“重打包后的 canonical CBZ”指纹一致，
///   预览、导入冲突守卫和去重都共用同一口径；
/// * 其他文件（PDF/7z）：文件字节 sha256；
/// * 目录（散图）：按相对路径排序后的文件 sha256 合并。
pub fn source_content_hash(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    if path.is_dir() {
        return dir_content_hash(path);
    }
    if !path.is_file() {
        bail!("源路径不存在：{}", path.display());
    }
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(ext.as_str(), "cbz" | "zip") {
        if let Ok(pages) = parse_cbz_pages(path) {
            if !pages.is_empty() {
                let mut hasher = Sha256::new();
                hasher.update(b"wenman-pages-v1\0");
                for page in &pages {
                    hasher.update(page.file_name.as_bytes());
                    hasher.update([0u8]);
                    hasher.update(page.uncompressed_size.to_le_bytes());
                    hasher.update(page.crc32.to_le_bytes());
                }
                return Ok(format!("{:x}", hasher.finalize()));
            }
        }
    }
    sha256_file_bytes(path)
}

/// P04-1 / MUPD-11：预览与提交共用同一套页数口径（目录含 tif/tiff/avif；PDF/7z 实际解析）。
pub fn count_pages_for_preview(path: &Path) -> i64 {
    if path.is_dir() {
        let mut count = 0i64;
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                let ext = entry
                    .path()
                    .extension()
                    .map(|value| value.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                if matches!(
                    ext.as_str(),
                    "jpg" | "jpeg" | "png" | "webp" | "bmp" | "gif" | "avif" | "tif" | "tiff"
                ) {
                    count += 1;
                }
            }
        }
        return count;
    }
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(ext.as_str(), "cbz" | "zip") {
        return parse_cbz_pages(path)
            .map(|pages| pages.len() as i64)
            .unwrap_or(0);
    }
    if ext == "pdf" {
        return pdf_page_count(path).map(|pages| pages as i64).unwrap_or(0);
    }
    if ext == "7z" {
        if let Ok(temp) = tempfile::tempdir() {
            let cbz = temp.path().join("preview.cbz");
            if sevenz_to_cbz(path, &cbz).is_ok() {
                return parse_cbz_pages(&cbz)
                    .map(|pages| pages.len() as i64)
                    .unwrap_or(0);
            }
        }
    }
    0
}

fn delete_existing_volume(conn: &Connection, work_id: i64, volume_no: i64) -> Result<bool> {
    let existing: Option<i64> = conn
        .query_row(
            "SELECT id FROM volumes WHERE work_id = ?1 AND volume_no = ?2",
            params![work_id, volume_no],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(id) = existing {
        conn.execute("DELETE FROM volumes WHERE id = ?1", params![id])?;
        Ok(true)
    } else {
        Ok(false)
    }
}

fn get_volume_id(conn: &Connection, work_id: i64, volume_no: i64) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT id FROM volumes WHERE work_id = ?1 AND volume_no = ?2",
            params![work_id, volume_no],
            |row| row.get(0),
        )
        .optional()?)
}

pub fn get_volume_id_by_no(
    conn: &Connection,
    work_id: i64,
    volume_no: i64,
) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT id FROM volumes
             WHERE work_id = ?1 AND volume_no = ?2 AND deleted_at IS NULL",
            params![work_id, volume_no],
            |row| row.get(0),
        )
        .optional()?)
}

pub fn get_volume_page_names(
    conn: &Connection,
    work_id: i64,
    volume_no: i64,
) -> Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT p.file_name
         FROM page_index p
         JOIN volumes v ON v.id = p.volume_id
         WHERE v.work_id = ?1 AND v.volume_no = ?2
         ORDER BY p.page_no",
    )?;
    let rows = statement.query_map(params![work_id, volume_no], |row| row.get(0))?;
    let mut names = Vec::new();
    for row in rows {
        names.push(row?);
    }
    Ok(names)
}

/// 找到某卷/某话当前可读的本地资产路径和页面顺序。
///
/// 话级请求找不到话资产时，会退回同一卷的卷级资产；这样手机上打开
/// “卷级导入”的作品也能正常阅读。
pub fn get_unit_asset(
    conn: &Connection,
    work_id: i64,
    volume_no: i64,
    chapter_no: Option<f64>,
) -> Result<Option<(String, Vec<String>)>> {
    let volume_asset = || -> Result<Option<String>> {
        Ok(conn
            .query_row(
                "SELECT asset_path FROM assets
                 WHERE work_id = ?1 AND volume_no = ?2 AND chapter_no IS NULL
                   AND deleted_at IS NULL AND status != 'superseded'
                   AND asset_path IS NOT NULL AND asset_path != ''
                 ORDER BY id DESC LIMIT 1",
                params![work_id, volume_no],
                |row| row.get(0),
            )
            .optional()?)
    };

    let asset_path = if let Some(chapter_no) = chapter_no {
        let chapter_asset: Option<String> = conn
            .query_row(
                "SELECT asset_path FROM assets
                 WHERE work_id = ?1 AND volume_no = ?2 AND chapter_no = ?3
                   AND deleted_at IS NULL AND status != 'superseded'
                   AND asset_path IS NOT NULL AND asset_path != ''
                 ORDER BY id DESC LIMIT 1",
                params![work_id, volume_no, chapter_no],
                |row| row.get(0),
            )
            .optional()?;
        // META-01 / MUPD-03：映射卷号与资产卷号在存量库里可能还没对齐。
        // 精确命中 (work, volume, chapter) 失败时，按 (work, chapter_no) 跨卷回退，
        // 绝不因为卷号漂移就报"没有找到本地可读资产"。
        let chapter_asset = match chapter_asset {
            Some(path) => Some(path),
            None => conn
                .query_row(
                    "SELECT asset_path FROM assets
                     WHERE work_id = ?1 AND chapter_no IS NOT NULL
                       AND ABS(chapter_no - ?2) < 0.0005
                       AND deleted_at IS NULL AND status != 'superseded'
                       AND asset_path IS NOT NULL AND asset_path != ''
                     ORDER BY id DESC LIMIT 1",
                    params![work_id, chapter_no],
                    |row| row.get(0),
                )
                .optional()?,
        };
        match chapter_asset {
            Some(path) => Some(path),
            None => volume_asset()?,
        }
    } else {
        // 卷级资产的兜底：导入时如果这一卷只有"一话"（甚至只有一话资产、
        // 卷号后来又被重排过），界面上点卷就找不到可读资产，
        // 阅读器会直接报"没有找到本地可读资产"（实测「A Wolf Warning」）。
        // 规则：① 该卷只有一个资产 → 就当整卷读；② 整个作品只有一个资产 → 也用它。
        match volume_asset()? {
            Some(path) => Some(path),
            None => {
                let volume_assets: Vec<String> = {
                    let mut statement = conn.prepare(
                        "SELECT asset_path FROM assets
                         WHERE work_id = ?1 AND volume_no = ?2
                           AND deleted_at IS NULL AND status != 'superseded'
                           AND asset_path IS NOT NULL AND asset_path != ''
                         ORDER BY chapter_no ASC, id ASC",
                    )?;
                    let rows = statement.query_map(params![work_id, volume_no], |row| {
                        row.get::<_, String>(0)
                    })?;
                    rows.filter_map(Result::ok).collect()
                };
                if volume_assets.len() == 1 {
                    volume_assets.into_iter().next()
                } else {
                    let work_assets: Vec<String> = {
                        let mut statement = conn.prepare(
                            "SELECT asset_path FROM assets
                             WHERE work_id = ?1
                               AND deleted_at IS NULL AND status != 'superseded'
                               AND asset_path IS NOT NULL AND asset_path != ''
                             -- 排序以**话号**为准（连载作品的话才是真相）；整卷型
                             -- 资产没有话号时退回卷槽位。见 docs/漫画更新管线.md §4.1 I2。
                             ORDER BY COALESCE(chapter_no, volume_no) ASC, volume_no ASC, id ASC",
                        )?;
                        let rows = statement.query_map(params![work_id], |row| {
                            row.get::<_, String>(0)
                        })?;
                        rows.filter_map(Result::ok).collect()
                    };
                    if work_assets.len() == 1 {
                        work_assets.into_iter().next()
                    } else {
                        None
                    }
                }
            }
        }
    };
    let Some(asset_path) = asset_path else {
        return Ok(None);
    };

    let mut pages = if let Some(chapter_no) = chapter_no {
        let mut statement = conn.prepare(
            "SELECT p.file_name
             FROM page_index p
             JOIN volumes v ON v.id = p.volume_id
             WHERE v.work_id = ?1
               AND p.chapter_no IS NOT NULL
               AND ABS(p.chapter_no - ?2) < 0.0005
             ORDER BY v.volume_no, p.page_no",
        )?;
        let rows = statement.query_map(params![work_id, chapter_no], |row| row.get(0))?;
        let mut names = Vec::new();
        for row in rows {
            names.push(row?);
        }
        names
    } else {
        Vec::new()
    };
    if pages.is_empty() {
        pages = get_volume_page_names(conn, work_id, volume_no)?;
    }
    Ok(Some((asset_path, pages)))
}

/// 从 canonical CBZ 里读取单个页面条目的原始字节。
pub fn read_cbz_entry(path: &str, entry_name: &str) -> Result<Vec<u8>> {
    let file = File::open(path).with_context(|| format!("打开资产失败：{path}"))?;
    let mut archive = zip::ZipArchive::new(file)
        .with_context(|| format!("资产不是 ZIP/CBZ：{path}"))?;
    if let Ok(mut entry) = archive.by_name(entry_name) {
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        return Ok(bytes);
    }
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let name = decode_zip_entry_name(entry.name_raw()).replace('\\', "/");
        if name == entry_name {
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            return Ok(bytes);
        }
    }
    bail!("CBZ 中找不到页面：{entry_name}")
}

#[derive(Debug, Clone, Default)]
pub struct ImportUnit {
    pub volume_no: i64,
    pub chapter_no: Option<f64>,
    pub chapter_title: Option<String>,
}

fn asset_unit_key(unit_type: &str, volume_no: i64, chapter_no: Option<f64>) -> String {
    match (unit_type, chapter_no) {
        ("chapter", Some(chapter_no)) => format!("chapter-{chapter_no:.3}"),
        ("chapter", None) => format!("chapter-v{volume_no}"),
        _ => format!("volume-{volume_no}"),
    }
}

fn asset_file_path(db: &Path, work_id: i64, unit_key: &str) -> PathBuf {
    db.parent()
        .unwrap_or_else(|| Path::new("."))
        .join("assets")
        .join(work_id.to_string())
        .join(format!("{unit_key}.cbz"))
}

fn cover_file_path(db: &Path, work_id: i64, unit_key: &str) -> PathBuf {
    db.parent()
        .unwrap_or_else(|| Path::new("."))
        .join("covers")
        .join(work_id.to_string())
        .join(format!("{unit_key}.jpg"))
}

fn get_or_create_volume_id(
    conn: &Connection,
    work_id: i64,
    volume_no: i64,
    title: &str,
) -> Result<i64> {
    if let Some(id) = get_volume_id(conn, work_id, volume_no)? {
        return Ok(id);
    }
    insert_volume(conn, work_id, volume_no, title, 0)
}

fn insert_page_index_full(
    conn: &Connection,
    volume_id: i64,
    asset_id: Option<i64>,
    page_no: i64,
    file_name: &str,
    data_offset: i64,
    compressed_size: i64,
    uncompressed_size: i64,
    compression_method: i64,
    crc32: i64,
    chapter_no: Option<f64>,
    chapter_title: Option<&str>,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO page_index(
             volume_id, asset_id, page_no, file_name, data_offset, compressed_size,
             uncompressed_size, compression_method, crc32, chapter_no, chapter_title
         )
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            volume_id,
            asset_id,
            page_no,
            file_name,
            data_offset,
            compressed_size,
            uncompressed_size,
            compression_method,
            crc32,
            chapter_no,
            chapter_title
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

fn delete_chapter_pages(conn: &Connection, volume_id: i64, chapter_no: f64) -> Result<()> {
    conn.execute(
        "DELETE FROM page_index WHERE volume_id = ?1 AND chapter_no = ?2",
        params![volume_id, chapter_no],
    )?;
    Ok(())
}

fn recompute_volume_page_count(conn: &Connection, volume_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE volumes
         SET page_count = (SELECT COUNT(*) FROM page_index WHERE volume_id = ?1),
             updated_at = ?2
         WHERE id = ?1",
        params![volume_id, now_ms()],
    )?;
    Ok(())
}

fn renumber_volume_pages(conn: &Connection, volume_id: i64) -> Result<()> {
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS tmp_page_order (
             id INTEGER PRIMARY KEY,
             rn INTEGER NOT NULL
         );
         DELETE FROM tmp_page_order;",
    )?;
    conn.execute(
        "INSERT INTO tmp_page_order(id, rn)
         SELECT id, ROW_NUMBER() OVER (
             ORDER BY COALESCE(chapter_no, 0), page_no, file_name
         )
         FROM page_index WHERE volume_id = ?1",
        params![volume_id],
    )?;
    conn.execute(
        "UPDATE page_index SET page_no = -id WHERE volume_id = ?1",
        params![volume_id],
    )?;
    conn.execute(
        "UPDATE page_index
         SET page_no = (SELECT rn FROM tmp_page_order WHERE tmp_page_order.id = page_index.id)
         WHERE volume_id = ?1",
        params![volume_id],
    )?;
    conn.execute("DELETE FROM tmp_page_order", [])?;
    Ok(())
}

fn upsert_asset(
    conn: &Connection,
    work_id: i64,
    unit_type: &str,
    unit_key: &str,
    volume_no: Option<i64>,
    chapter_no: Option<f64>,
    chapter_title: Option<&str>,
    source_path: Option<&str>,
    asset_path: &str,
    page_count: usize,
    cover_page: usize,
    cover_path: Option<&str>,
    content_hash: Option<&str>,
    metadata_json: Option<&str>,
) -> Result<i64> {
    let now = now_ms();
    conn.execute(
        "INSERT INTO assets(
             work_id, unit_type, unit_key, volume_no, chapter_no, chapter_title,
             source_path, asset_path, asset_format, page_count, cover_page, cover_path,
             content_hash, metadata_json, status, created_at, updated_at
         )
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'cbz', ?9, ?10, ?11, ?12, ?13, 'local', ?14, ?14)
         ON CONFLICT(work_id, unit_key) DO UPDATE SET
             unit_type = excluded.unit_type,
             -- I6：槽位一经分配就不再变。以前是 `= excluded.volume_no`，
             -- 重导入换个 volume_no 就把资产改挂到新槽位，旧槽位下的 page_index
             -- 变成孤儿（阅读器按卷读页 → 会多出一卷空页）。实测见管线文档探针2/3。
             volume_no = COALESCE(assets.volume_no, excluded.volume_no),
             chapter_no = excluded.chapter_no,
             chapter_title = excluded.chapter_title,
             source_path = excluded.source_path,
             asset_path = excluded.asset_path,
             asset_format = excluded.asset_format,
             page_count = excluded.page_count,
             cover_page = excluded.cover_page,
             cover_path = COALESCE(excluded.cover_path, assets.cover_path),
             content_hash = COALESCE(excluded.content_hash, assets.content_hash),
             metadata_json = COALESCE(excluded.metadata_json, assets.metadata_json),
             status = 'local',
             updated_at = excluded.updated_at,
             deleted_at = NULL",
        params![
            work_id,
            unit_type,
            unit_key,
            volume_no,
            chapter_no,
            chapter_title,
            source_path,
            asset_path,
            page_count as i64,
            cover_page as i64,
            cover_path,
            content_hash,
            metadata_json,
            now
        ],
    )?;
    Ok(conn.query_row(
        "SELECT id FROM assets WHERE work_id = ?1 AND unit_key = ?2",
        params![work_id, unit_key],
        |row| row.get(0),
    )?)
}

fn update_asset_cover(
    conn: &Connection,
    asset_id: i64,
    cover_page: usize,
    cover_path: Option<&str>,
) -> Result<()> {
    conn.execute(
        "UPDATE assets
         SET cover_page = ?2, cover_path = COALESCE(?3, cover_path), updated_at = ?4
         WHERE id = ?1",
        params![asset_id, cover_page as i64, cover_path, now_ms()],
    )?;
    Ok(())
}

fn asset_chapter_key(chapter_no: Option<f64>) -> String {
    chapter_no
        .map(|chapter_no| format!("{chapter_no:.3}"))
        .unwrap_or_else(|| "volume".to_string())
}

fn upsert_chapter_cover(
    conn: &Connection,
    work_id: i64,
    volume_no: i64,
    chapter_no: Option<f64>,
    chapter_title: Option<&str>,
    cover_path: &str,
    source: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO chapter_covers(
             work_id, volume_no, chapter_key, chapter_no, chapter_title, cover_path, source, updated_at
         )
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(work_id, volume_no, chapter_key) DO UPDATE SET
             chapter_no = excluded.chapter_no,
             chapter_title = excluded.chapter_title,
             cover_path = excluded.cover_path,
             source = excluded.source,
             updated_at = excluded.updated_at",
        params![
            work_id,
            volume_no,
            asset_chapter_key(chapter_no),
            chapter_no,
            chapter_title,
            cover_path,
            source,
            now_ms()
        ],
    )?;
    Ok(())
}

fn extract_cover_thumbnail(cbz: &Path, entry_name: &str, dest: &Path) -> Result<()> {
    let file = File::open(cbz)?;
    let mut archive = zip::ZipArchive::new(file)?;
    let mut found_index = None;
    for index in 0..archive.len() {
        let entry = archive.by_index(index)?;
        if entry.is_dir() {
            continue;
        }
        let name = decode_zip_entry_name(entry.name_raw());
        if name == entry_name {
            found_index = Some(index);
            break;
        }
    }
    let index = found_index.with_context(|| format!("CBZ 中找不到封面页：{entry_name}"))?;
    let mut entry = archive.by_index(index)?;
    let mut bytes = Vec::new();
    entry.read_to_end(&mut bytes)?;
    let image = image::load_from_memory(&bytes).context("封面页解码失败")?;
    let thumbnail = image.thumbnail(400, 600);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    thumbnail.save(dest)?;
    Ok(())
}

fn cover_entry_name(
    pages: &[ImportedPage],
    metadata: Option<&crate::local_metadata::LocalMetadata>,
) -> Option<String> {
    if let Some(metadata) = metadata {
        if let Some(cover_file) = &metadata.cover_file {
            let cover_basename = cover_file.rsplit('/').next().unwrap_or(cover_file);
            if let Some(page) = pages.iter().find(|page| {
                page.file_name == *cover_file
                    || page.file_name.rsplit('/').next() == Some(cover_basename)
            }) {
                return Some(page.file_name.clone());
            }
        }
        if let Some(cover_page) = metadata.cover_page {
            if cover_page >= 0 && (cover_page as usize) < pages.len() {
                return Some(pages[cover_page as usize].file_name.clone());
            }
        }
    }
    pages.first().map(|page| page.file_name.clone())
}

fn build_asset_unit(
    conn: &Connection,
    work_id: i64,
    work_title: &str,
    unit_type: &str,
    volume_no: i64,
    chapter_no: Option<f64>,
    chapter_title: Option<String>,
    page_count: usize,
    local_metadata: Option<&crate::local_metadata::LocalMetadata>,
) -> crate::asset::AssetUnit {
    let basic_author = get_work_basic(conn, work_id)
        .ok()
        .flatten()
        .and_then(|(_, _, author)| author);
    let work_metadata: Value = get_work_metadata_json(conn, work_id)
        .ok()
        .flatten()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    let local = local_metadata.cloned().unwrap_or_default();

    let work_str = |key: &str| {
        work_metadata
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let work_i32 = |key: &str| {
        work_metadata
            .get(key)
            .and_then(Value::as_i64)
            .map(|value| value as i32)
    };
    let work_tags: Vec<String> = work_metadata
        .get("genres")
        .and_then(Value::as_array)
        .map(|tags| {
            tags.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let work_nsfw = work_metadata
        .get("nsfw")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut providers = Vec::new();
    if let (Some(provider), Some(provider_id)) = (work_str("provider"), work_str("provider_id")) {
        if !provider.is_empty() && !provider_id.is_empty() {
            providers.push(crate::asset::AssetProvider {
                provider,
                provider_id,
            });
        }
    }

    crate::asset::AssetUnit {
        work_title: work_title.to_string(),
        series: work_title.to_string(),
        work_type: "manga".to_string(),
        unit_type: unit_type.to_string(),
        volume_no: Some(volume_no),
        chapter_no,
        chapter_title,
        page_count,
        cover_page: local.cover_page.unwrap_or(0).max(0) as usize,
        metadata: crate::asset::AssetMetadata {
            author: local.author.or_else(|| work_str("author")).or(basic_author),
            artist: local.artist.or_else(|| work_str("artist")),
            publisher: local.publisher.or_else(|| work_str("publisher")),
            year: local.year.or_else(|| work_i32("year")),
            description: local.description.or_else(|| work_str("description")),
            tags: if local.tags.is_empty() {
                work_tags
            } else {
                local.tags
            },
            language: local.language.or_else(|| work_str("language")),
            nsfw: local.nsfw || work_nsfw,
            providers,
        },
    }
}

fn split_pages_by_chapter<'a>(
    pages: &'a [ImportedPage],
) -> BTreeMap<String, (Option<f64>, Option<String>, Vec<&'a ImportedPage>)> {
    let mut groups: BTreeMap<String, (Option<f64>, Option<String>, Vec<&ImportedPage>)> =
        BTreeMap::new();
    for page in pages {
        let chapter_no = crate::volume_map::detect_chapter_number(&page.file_name);
        let chapter_title = crate::volume_map::detect_chapter_title(&page.file_name);
        let key = asset_chapter_key(chapter_no);
        groups
            .entry(key)
            .or_insert_with(|| (chapter_no, chapter_title, Vec::new()))
            .2
            .push(page);
    }
    groups
}

pub fn import_cbz(db: &Path, work_title: &str, volume_no: i64, cbz: &Path) -> Result<ImportResult> {
    import_cbz_unit(
        db,
        work_title,
        &ImportUnit {
            volume_no,
            chapter_no: None,
            chapter_title: None,
        },
        cbz,
    )
}

pub fn import_cbz_unit(
    db: &Path,
    work_title: &str,
    unit: &ImportUnit,
    cbz: &Path,
) -> Result<ImportResult> {
    import_cbz_unit_with_options(db, work_title, unit, cbz, &ImportOptions::default())
}

/// P04-1：带冲突守卫 / 事务 / 来源指纹的 CBZ 导入。
pub fn import_cbz_unit_with_options(
    db: &Path,
    work_title: &str,
    unit: &ImportUnit,
    cbz: &Path,
    options: &ImportOptions,
) -> Result<ImportResult> {
    let parsed_local_metadata = crate::local_metadata::parse_for_file(cbz);
    let local_metadata = match (options.local_metadata.clone(), parsed_local_metadata) {
        (Some(mut from_source), Some(from_archive)) => {
            from_source.merge(from_archive);
            Some(from_source)
        }
        (Some(from_source), None) => Some(from_source),
        (None, Some(from_archive)) => Some(from_archive),
        (None, None) => None,
    };
    let source_groups = parse_cbz_volume_groups(cbz)?;
    let total_pages: usize = source_groups.iter().map(|(_, pages)| pages.len()).sum();
    if source_groups.is_empty() || total_pages == 0 {
        bail!("CBZ 中没有页面");
    }
    let incoming_hash = match options.content_hash.clone() {
        Some(hash) if !hash.trim().is_empty() => hash,
        _ => source_content_hash(cbz)?,
    };

    let db_conn = open_db(db)?;
    let transaction = db_conn.unchecked_transaction()?;
    let outcome = (|| -> Result<ImportResult> {
    let conn: &Connection = &transaction;
    let work_id = get_or_create_work(&conn, "manga", work_title)?;
    if let Some(metadata) = &local_metadata {
        apply_local_metadata(&conn, work_id, metadata)?;
    }

    let single_group = source_groups.len() == 1;
    let mut unit_chapter_no = if single_group {
        unit.chapter_no.or_else(|| {
            local_metadata
                .as_ref()
                .and_then(|metadata| metadata.chapter)
        })
    } else {
        None
    };
    let mut unit_chapter_title = unit
        .chapter_title
        .clone()
        .or_else(|| local_metadata.as_ref().and_then(|metadata| metadata.chapter_title.clone()));
    if unit_chapter_no.is_none() && single_group {
        // 单文件内部页名如果带话号，也按话本处理。
        let detected = split_pages_by_chapter(&source_groups[0].1);
        if detected.len() == 1 {
            if let Some((Some(chapter_no), title, _)) = detected.values().next() {
                unit_chapter_no = Some(*chapter_no);
                if unit_chapter_title.is_none() {
                    unit_chapter_title = title.clone();
                }
            }
        }
    }
    // ⭐ **文件名本身也是章号的来源**（2026-10-16 补，修用户报的"两个等级"）
    //
    // 前面三条路都只看**压缩包内部**（调用方参数 / 包内元数据 / 包内页名），
    // 唯独不看**文件名** —— 而"这是第 9 话"这个信息恰恰写在文件名里：
    // ```text
    // (C107) [きょくちょ局 (きょくちょ)] メイド教育。9 -没落貴族瑠璃川椿- [中国翻訳] [种植园汉化组].zip
    //                                     ↑ 就是它
    // ```
    //
    // 原文注释写的是"单文件内部页名如果带话号"，但用户从下载站拿到的文件
    // 页名往往全是 `001.jpg` 这种，章号只在**文件名**上。
    //
    // 实测后果（用户报障）：判不出章号 → `unit_type` 落到 `'volume'` →
    // 它被当成"独立一卷"，而同一系列其他 8 个文件是 `'chapter'` ——
    // 于是**同一个系列里出现两个等级**，用户的原话：
    // > 你这9个你就弄一个等级，这一个等级就可以了，你为什么还要分两个等级
    //
    // ⚠️ 两道保护，避免把真正的"第N卷"误判成话：
    //   1. 文件名里**有显式卷标记**（`第3卷` / `vol.3`）时，不抢它的身份；
    //   2. 只在能从文件名里提取出**编号**时才认（`sort_number`）。
    if unit_chapter_no.is_none() && single_group {
        let stem = cbz
            .file_stem()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        // ⚠️ **先剥掉所有括号块**（两种括号都剥），再取号。
        //
        // 为什么必须剥（2026-10-16 实测踩到）：
        // 用户的文件名是
        // ```text
        // (C107) [きょくちょ局 (きょくちょ)] メイド教育。9 [中国翻訳] [DL版]
        // ```
        // `(C107)` 是**展会标注**（Comic Market 107），不是章号。
        // 不剥的话，`sort_number` 会把 `C107` 的尾部数字 `107` 当成章号 ——
        // 实测就是这么错的（`chapter_no` 变成了 107）。
        //
        // 剥掉 `(C107)` 和 `[中国翻訳] [DL版]` 之后就只剩 `メイド教育。9`，
        // 尾部数字 `9` 才是真正的章号。
        //
        // 📌 这也是一条**命名规范**：展会/汉化组/版本这类标注请放进括号，
        //    解析器才知道该忽略它们。
        let mut cleaned = stem.clone();
        for (open, close) in [('[', ']'), ('【', '】'), ('(', ')'), ('（', '）')] {
            cleaned = crate::metadata::pipeline::strip_brackets(&cleaned, open, close);
        }
        let has_explicit_volume = crate::volume_map::detect_volume_number(&cleaned).is_some();
        if !has_explicit_volume {
            if let Some(number) = crate::grouping::sort_number(&cleaned) {
                unit_chapter_no = Some(number as f64);
                if unit_chapter_title.is_none() {
                    unit_chapter_title = Some(stem.clone());
                }
            }
        }
    }

    let unit_type = if unit_chapter_no.is_some() {
        "chapter"
    } else {
        "volume"
    };
    // ── I6：话型资产的槽位一经分配就不再变 ──────────────────────────────
    //
    // 以前重导入时用调用方新传的 `volume_no` 建卷/写页，而资产行按 unit_key 更新 ——
    // 两者一旦不一致，旧槽位下的 page_index 就成了孤儿（阅读器按卷读页，会多出一卷）。
    // 实测：699@v1 → 再导 699@v99，页数从 2 变 4（docs/漫画更新管线.md 探针2/3）。
    //
    // 只对"话型"生效：卷型资产的 volume_no 本来就是它的身份，不能沿用别的。
    // P04-2 / MUPD-12：包内 ComicInfo `<Volume>` 优先于文件名推断的卷号。
    let preferred_volume_no = local_metadata
        .as_ref()
        .and_then(|metadata| metadata.volume)
        .unwrap_or(unit.volume_no);
    let pinned_volume_no = if unit_type == "chapter" {
        conn.query_row(
            "SELECT volume_no FROM assets
              WHERE work_id = ?1 AND unit_type = 'chapter' AND chapter_no IS NOT NULL
                AND abs(chapter_no - ?2) < 0.0005 AND deleted_at IS NULL
              ORDER BY id LIMIT 1",
            params![work_id, unit_chapter_no.unwrap_or(0.0)],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten()
        .unwrap_or(preferred_volume_no)
    } else {
        preferred_volume_no
    };
    // 后面全部改用这个定死的槽位（建卷、写页、资产行）。
    let pinned_unit = ImportUnit {
        volume_no: pinned_volume_no,
        chapter_no: unit_chapter_no,
        chapter_title: unit.chapter_title.clone(),
    };
    let unit = &pinned_unit;
    let unit_key = asset_unit_key(unit_type, unit.volume_no, unit_chapter_no);
    let asset_path = asset_file_path(db, work_id, &unit_key);

    // P04-1（E-1）：同作品同槽位已有活跃资产时，先按内容指纹比对。
    // 相同 → 幂等 no-op（不重写页面）；不同 → 默认 CONFLICT，绝不静默覆盖。
    {
        let existing = conn
            .query_row(
                "SELECT id, content_hash, asset_path, deleted_at, cover_path, page_count,
                        chapter_title
                   FROM assets WHERE work_id = ?1 AND unit_key = ?2",
                params![work_id, &unit_key],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, Option<String>>(6)?,
                    ))
                },
            )
            .optional()?;
        if let Some((
            existing_id,
            old_hash,
            old_path,
            deleted_at,
            old_cover,
            old_pages,
            old_chapter_title,
        )) = existing
        {
            if deleted_at.is_none() {
                let old_hash = old_hash
                    .filter(|value| !value.trim().is_empty())
                    .or_else(|| source_content_hash(Path::new(&old_path)).ok());
                match old_hash {
                    Some(old_hash) if old_hash.eq_ignore_ascii_case(&incoming_hash) => {
                        let _ = conn.execute(
                            "UPDATE assets
                                SET content_hash = COALESCE(NULLIF(content_hash, ''), ?2)
                              WHERE id = ?1",
                            params![existing_id, incoming_hash],
                        )?;
                        let volume_id = get_volume_id(conn, work_id, unit.volume_no)?;
                        return Ok(ImportResult {
                            work_id,
                            volume_no: unit.volume_no,
                            volume_id,
                            page_count: old_pages.max(0) as usize,
                            chapter_count: 0,
                            volume_count: 1,
                            replaced: false,
                            local_metadata: local_metadata.clone(),
                            chapter_no: unit_chapter_no,
                            chapter_title: old_chapter_title
                                .or(unit_chapter_title.clone()),
                            asset_id: Some(existing_id),
                            asset_path: Some(old_path),
                            cover_path: old_cover,
                        });
                    }
                    Some(_) if !options.allow_replace => {
                        bail!(
                            "内容冲突（CONFLICT）：作品「{work_title}」的 {unit_key} 已存在且内容不同；默认不覆盖，请换话号或显式允许替换"
                        );
                    }
                    _ => {}
                }
            }
        }
    }

    let mut effective_source = cbz.to_path_buf();
    let mut packed = false;
    if single_group {
        let pages = &source_groups[0].1;
        let page_names: Vec<String> = pages.iter().map(|page| page.file_name.clone()).collect();
        let asset_unit = build_asset_unit(
            &conn,
            work_id,
            work_title,
            unit_type,
            unit.volume_no,
            unit_chapter_no,
            unit_chapter_title.clone(),
            pages.len(),
            local_metadata.as_ref(),
        );
        match crate::asset::pack_cbz(cbz, &asset_path, &asset_unit, &page_names) {
            Ok(()) => {
                effective_source = asset_path.clone();
                packed = true;
            }
            Err(error) => {
                eprintln!("wenman: 打包 CBZ 失败，回退原文件：{error:#}");
            }
        }
    }

    let groups = if packed {
        parse_cbz_volume_groups(&effective_source)?
    } else {
        source_groups
    };

    let mut first_volume_id = None;
    let mut first_asset_id = None;
    let mut first_cover_path = None;
    let mut replaced_any = false;
    let mut volume_ids = HashSet::new();

    for (parsed_volume_no, pages) in groups {
        if pages.is_empty() {
            continue;
        }
        let effective_volume_no = parsed_volume_no.unwrap_or(unit.volume_no);
        let mut chapter_groups = split_pages_by_chapter(&pages);
        if unit_chapter_no.is_some() {
            chapter_groups.clear();
            chapter_groups.insert(
                asset_chapter_key(unit_chapter_no),
                (
                    unit_chapter_no,
                    unit_chapter_title.clone(),
                    pages.iter().collect(),
                ),
            );
        }
        let has_chapter_groups = unit_chapter_no.is_some()
            || chapter_groups.keys().any(|key| key != "volume");
        let source_path = options
            .source_path
            .clone()
            .unwrap_or_else(|| cbz.to_string_lossy().to_string());
        let asset_path_text = effective_source.to_string_lossy().to_string();

        if has_chapter_groups {
            for (_, (chapter_no, chapter_title, chapter_pages)) in chapter_groups {
                if chapter_pages.is_empty() {
                    continue;
                }
                let group_chapter_no = chapter_no.or(unit_chapter_no);
                let group_chapter_no_for_title = group_chapter_no;
                let group_chapter_title = chapter_title
                    .clone()
                    .or_else(|| unit_chapter_title.clone())
                    .or_else(|| {
                        group_chapter_no_for_title
                            .map(|number| format!("第{number}话"))
                    });
                let group_unit_key =
                    asset_unit_key("chapter", effective_volume_no, group_chapter_no);
                let group_asset_path = if packed && single_group {
                    effective_source.clone()
                } else {
                    cbz.to_path_buf()
                };
                let volume_id = get_or_create_volume_id(
                    &conn,
                    work_id,
                    effective_volume_no,
                    &format!("第{effective_volume_no}卷"),
                )?;
                volume_ids.insert(volume_id);
                let existed = if let Some(chapter_no) = group_chapter_no {
                    let count: i64 = conn.query_row(
                        "SELECT COUNT(*) FROM page_index WHERE volume_id = ?1 AND chapter_no = ?2",
                        params![volume_id, chapter_no],
                        |row| row.get(0),
                    )?;
                    delete_chapter_pages(&conn, volume_id, chapter_no)?;
                    count > 0
                } else {
                    false
                };
                let start_page: i64 = conn.query_row(
                    "SELECT COALESCE(MAX(page_no), 0) FROM page_index WHERE volume_id = ?1",
                    params![volume_id],
                    |row| row.get(0),
                )?;
                let asset_id = upsert_asset(
                    &conn,
                    work_id,
                    "chapter",
                    &group_unit_key,
                    Some(effective_volume_no),
                    group_chapter_no,
                    group_chapter_title.as_deref(),
                    Some(&source_path),
                    &group_asset_path.to_string_lossy(),
                    chapter_pages.len(),
                    0,
                    None,
                    Some(incoming_hash.as_str()),
                    None,
                )?;
                for (index, page) in chapter_pages.iter().enumerate() {
                    insert_page_index_full(
                        &conn,
                        volume_id,
                        Some(asset_id),
                        start_page + index as i64 + 1,
                        &page.file_name,
                        page.data_offset,
                        page.compressed_size,
                        page.uncompressed_size,
                        page.compression_method,
                        page.crc32,
                        group_chapter_no,
                        group_chapter_title.as_deref(),
                    )?;
                }
                recompute_volume_page_count(&conn, volume_id)?;
                renumber_volume_pages(&conn, volume_id)?;
                if first_volume_id.is_none() {
                    first_volume_id = Some(volume_id);
                }
                if first_asset_id.is_none() {
                    first_asset_id = Some(asset_id);
                }
                let cover_pages: Vec<ImportedPage> =
                    chapter_pages.iter().map(|page| (*page).clone()).collect();
                if let Some(cover_entry) = cover_entry_name(&cover_pages, local_metadata.as_ref()) {
                    let cover_path = cover_file_path(db, work_id, &group_unit_key);
                    match extract_cover_thumbnail(&group_asset_path, &cover_entry, &cover_path) {
                        Ok(()) => {
                            let cover_text = cover_path.to_string_lossy().to_string();
                            let _ = upsert_chapter_cover(
                                &conn,
                                work_id,
                                effective_volume_no,
                                group_chapter_no,
                                group_chapter_title.as_deref(),
                                &cover_text,
                                "first_page",
                            );
                            let _ = update_asset_cover(&conn, asset_id, 0, Some(&cover_text));
                            if first_cover_path.is_none() {
                                first_cover_path = Some(cover_text);
                            }
                        }
                        Err(error) => {
                            eprintln!("wenman: 封面提取失败 {cover_entry}: {error:#}");
                        }
                    }
                }
                replaced_any |= existed;
            }
        } else {
            // MUPD-07：不再 DELETE 整卷（会级联清掉同卷话资产的 page_index）。
            // 只替换卷级页（chapter_no IS NULL），同卷话页原样保留。
            let existing_volume_id = get_volume_id(&conn, work_id, effective_volume_no)?;
            let replaced = existing_volume_id.is_some();
            let volume_id = if let Some(volume_id) = existing_volume_id {
                conn.execute(
                    "DELETE FROM page_index WHERE volume_id = ?1 AND chapter_no IS NULL",
                    [volume_id],
                )?;
                volume_id
            } else {
                insert_volume(
                    &conn,
                    work_id,
                    effective_volume_no,
                    &format!("第{effective_volume_no}卷"),
                    pages.len() as i64,
                )?
            };
            volume_ids.insert(volume_id);
            let group_unit_key = asset_unit_key("volume", effective_volume_no, None);
            let asset_id = upsert_asset(
                &conn,
                work_id,
                "volume",
                &group_unit_key,
                Some(effective_volume_no),
                None,
                None,
                Some(&source_path),
                &asset_path_text,
                pages.len(),
                0,
                None,
                Some(incoming_hash.as_str()),
                None,
            )?;
            let base_page: i64 = conn.query_row(
                "SELECT COALESCE(MAX(page_no), 0) FROM page_index WHERE volume_id = ?1",
                [volume_id],
                |row| row.get(0),
            )?;
            for (index, page) in pages.iter().enumerate() {
                insert_page_index_full(
                    &conn,
                    volume_id,
                    Some(asset_id),
                    base_page + index as i64 + 1,
                    &page.file_name,
                    page.data_offset,
                    page.compressed_size,
                    page.uncompressed_size,
                    page.compression_method,
                    page.crc32,
                    None,
                    None,
                )?;
            }
            recompute_volume_page_count(&conn, volume_id)?;
            renumber_volume_pages(&conn, volume_id)?;
            if first_volume_id.is_none() {
                first_volume_id = Some(volume_id);
            }
            if first_asset_id.is_none() {
                first_asset_id = Some(asset_id);
            }
            if let Some(cover_entry) = cover_entry_name(&pages, local_metadata.as_ref()) {
                let cover_path = cover_file_path(db, work_id, &group_unit_key);
                match extract_cover_thumbnail(&effective_source, &cover_entry, &cover_path) {
                    Ok(()) => {
                        let cover_text = cover_path.to_string_lossy().to_string();
                        let _ = upsert_chapter_cover(
                            &conn,
                            work_id,
                            effective_volume_no,
                            None,
                            None,
                            &cover_text,
                            "first_page",
                        );
                        let _ = update_asset_cover(&conn, asset_id, 0, Some(&cover_text));
                        if first_cover_path.is_none() {
                            first_cover_path = Some(cover_text);
                        }
                    }
                    Err(error) => {
                        eprintln!("wenman: 封面提取失败 {cover_entry}: {error:#}");
                    }
                }
            }
            replaced_any |= replaced;
        }
    }

    if let Some(cover_path) = &first_cover_path {
        conn.execute(
            "UPDATE works
             SET cover_path = COALESCE(NULLIF(cover_path, ''), ?2), updated_at = ?3
             WHERE id = ?1",
            params![work_id, cover_path, now_ms()],
        )?;
    }

    Ok(ImportResult {
        work_id,
        volume_no: unit.volume_no,
        volume_id: first_volume_id,
        page_count: total_pages,
        chapter_count: 0,
        volume_count: volume_ids.len(),
        replaced: replaced_any,
        local_metadata,
        chapter_no: unit_chapter_no,
        chapter_title: unit_chapter_title,
        asset_id: first_asset_id,
        asset_path: Some(effective_source.to_string_lossy().to_string()),
        cover_path: first_cover_path,
    })
    })();
    let result = outcome?;
    transaction.commit()?;
    Ok(result)
}


/// 把已有的一个卷从源文件重新打包成 canonical CBZ 资产，并回填 page_index.asset_id。
/// 用于旧资产迁移：页面数据 raw copy，不重新压缩。
pub fn repack_volume_asset(
    db: &Path,
    work_id: i64,
    work_title: &str,
    volume_no: i64,
    source: &Path,
    page_names: &[String],
) -> Result<i64> {
    if page_names.is_empty() {
        bail!("卷 {volume_no} 没有页面");
    }
    let conn = open_db(db)?;
    let unit_key = asset_unit_key("volume", volume_no, None);
    let asset_path = asset_file_path(db, work_id, &unit_key);
    let unit = build_asset_unit(
        &conn,
        work_id,
        work_title,
        "volume",
        volume_no,
        None,
        None,
        page_names.len(),
        None,
    );
    crate::asset::pack_cbz_filtered(source, &asset_path, &unit, page_names, page_names)?;

    let asset_id = upsert_asset(
        &conn,
        work_id,
        "volume",
        &unit_key,
        Some(volume_no),
        None,
        None,
        Some(&source.to_string_lossy()),
        &asset_path.to_string_lossy(),
        page_names.len(),
        0,
        None,
        None,
        None,
    )?;

    conn.execute(
        "UPDATE page_index
         SET asset_id = ?2
         WHERE volume_id IN (
             SELECT id FROM volumes WHERE work_id = ?1 AND volume_no = ?3
         )",
        params![work_id, asset_id, volume_no],
    )?;

    let cover_path = cover_file_path(db, work_id, &unit_key);
    if extract_cover_thumbnail(&asset_path, &page_names[0], &cover_path).is_ok() {
        let cover_text = cover_path.to_string_lossy().to_string();
        let _ = upsert_chapter_cover(
            &conn,
            work_id,
            volume_no,
            None,
            None,
            &cover_text,
            "first_page",
        );
        let _ = update_asset_cover(&conn, asset_id, 0, Some(&cover_text));
        conn.execute(
            "UPDATE works
             SET cover_path = COALESCE(NULLIF(cover_path, ''), ?2), updated_at = ?3
             WHERE id = ?1",
            params![work_id, cover_text, now_ms()],
        )?;
    }

    Ok(asset_id)
}

/// 为已有 assets 重新生成每话/每卷封面缩略图（只读每个资产的第一页）。
pub fn regenerate_asset_covers(db: &Path) -> Result<usize> {
    let conn = open_db(db)?;
    let mut statement = conn.prepare(
        "SELECT id, work_id, unit_type, volume_no, chapter_no, asset_path
         FROM assets
         WHERE deleted_at IS NULL AND status != 'superseded'
         ORDER BY work_id, volume_no, chapter_no",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<i64>>(3)?,
            row.get::<_, Option<f64>>(4)?,
            row.get::<_, String>(5)?,
        ))
    })?;
    let mut assets = Vec::new();
    for row in rows {
        assets.push(row?);
    }

    let mut count = 0usize;
    for (asset_id, work_id, unit_type, volume_no, chapter_no, asset_path) in assets {
        let Some(volume_no) = volume_no else {
            continue;
        };
        let asset_file = Path::new(&asset_path);
        if !asset_file.exists() {
            continue;
        }
        let page_name: Option<String> = if let Some(chapter_no) = chapter_no {
            conn.query_row(
                "SELECT p.file_name
                 FROM page_index p
                 JOIN volumes v ON v.id = p.volume_id
                 WHERE v.work_id = ?1 AND v.volume_no = ?2 AND p.chapter_no = ?3
                 ORDER BY p.page_no
                 LIMIT 1",
                params![work_id, volume_no, chapter_no],
                |row| row.get(0),
            )
            .ok()
        } else {
            conn.query_row(
                "SELECT p.file_name
                 FROM page_index p
                 JOIN volumes v ON v.id = p.volume_id
                 WHERE v.work_id = ?1 AND v.volume_no = ?2
                 ORDER BY p.page_no
                 LIMIT 1",
                params![work_id, volume_no],
                |row| row.get(0),
            )
            .ok()
        };
        let Some(page_name) = page_name else {
            continue;
        };
        let unit_key = asset_unit_key(&unit_type, volume_no, chapter_no);
        let cover_path = cover_file_path(db, work_id, &unit_key);
        if let Err(error) = extract_cover_thumbnail(asset_file, &page_name, &cover_path) {
            eprintln!(
                "wenman: 封面生成失败 work={work_id} volume={volume_no} page={page_name:?}: {error:#}"
            );
            continue;
        }
        let cover_text = cover_path.to_string_lossy().to_string();
        let _ = upsert_chapter_cover(
            &conn,
            work_id,
            volume_no,
            chapter_no,
            None,
            &cover_text,
            "first_page",
        );
        let _ = update_asset_cover(&conn, asset_id, 0, Some(&cover_text));
        conn.execute(
            "UPDATE works
             SET cover_path = COALESCE(NULLIF(cover_path, ''), ?2), updated_at = ?3
             WHERE id = ?1",
            params![work_id, cover_text, now_ms()],
        )?;
        count += 1;
    }
    Ok(count)
}

pub fn work_assets_total_bytes(conn: &Connection, work_id: i64) -> Result<u64> {
    let mut statement = conn.prepare(
        "SELECT asset_path FROM assets WHERE work_id = ?1 AND deleted_at IS NULL",
    )?;
    let rows = statement.query_map([work_id], |row| row.get::<_, String>(0))?;
    let mut total = 0u64;
    for row in rows {
        let path = row?;
        if let Ok(metadata) = std::fs::metadata(&path) {
            total = total.saturating_add(metadata.len());
        }
    }
    Ok(total)
}

pub fn mark_work_assets_metadata_dirty(conn: &Connection, work_id: i64) -> Result<usize> {
    Ok(conn.execute(
        "UPDATE assets
         SET status = 'metadata_dirty', updated_at = ?2
         WHERE work_id = ?1 AND deleted_at IS NULL",
        params![work_id, now_ms()],
    )?)
}

/// 用作品当前最新的元数据刷新所有 asset 内的 ComicInfo.xml / wenman.json。
/// 页面数据重新打包但不做压缩，主要用于自动元数据补全后同步到文件。
pub fn refresh_work_assets_metadata(db: &Path, work_id: i64) -> Result<usize> {
    let conn = open_db(db)?;
    let (work_title, _, _) = get_work_basic(&conn, work_id)?
        .ok_or_else(|| anyhow!("作品不存在：{work_id}"))?;
    let mut statement = conn.prepare(
        "SELECT id, unit_type, volume_no, chapter_no, chapter_title, asset_path
         FROM assets
         WHERE work_id = ?1 AND deleted_at IS NULL",
    )?;
    let rows = statement.query_map([work_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<i64>>(2)?,
            row.get::<_, Option<f64>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, String>(5)?,
        ))
    })?;
    let mut assets = Vec::new();
    for row in rows {
        assets.push(row?);
    }

    let mut count = 0usize;
    for (asset_id, unit_type, volume_no, chapter_no, chapter_title, asset_path) in assets {
        let Some(volume_no) = volume_no else {
            continue;
        };
        let asset_file = Path::new(&asset_path);
        if !asset_file.exists() {
            continue;
        }
        let page_names: Vec<String> = if let Some(chapter_no) = chapter_no {
            let mut page_statement = conn.prepare(
                "SELECT p.file_name
                 FROM page_index p
                 JOIN volumes v ON v.id = p.volume_id
                 WHERE v.work_id = ?1 AND v.volume_no = ?2 AND p.chapter_no = ?3
                 ORDER BY p.page_no",
            )?;
            let rows = page_statement.query_map(params![work_id, volume_no, chapter_no], |row| {
                row.get(0)
            })?;
            let mut names = Vec::new();
            for row in rows {
                names.push(row?);
            }
            names
        } else {
            get_volume_page_names(&conn, work_id, volume_no)?
        };
        if page_names.is_empty() {
            continue;
        }

        let unit = build_asset_unit(
            &conn,
            work_id,
            &work_title,
            &unit_type,
            volume_no,
            chapter_no,
            chapter_title,
            page_names.len(),
            None,
        );
        let temp_path = PathBuf::from(format!("{asset_path}.tmp"));
        crate::asset::pack_cbz(asset_file, &temp_path, &unit, &page_names)?;
        std::fs::remove_file(asset_file).ok();
        std::fs::rename(&temp_path, asset_file)?;
        conn.execute(
            "UPDATE assets
             SET metadata_json = ?2, status = 'local', updated_at = ?3
             WHERE id = ?1",
            params![
                asset_id,
                serde_json::to_string(&unit.metadata)?,
                now_ms()
            ],
        )?;
        count += 1;
    }
    Ok(count)
}

/// 如果作品的资产被标记为 metadata_dirty（或调用方要求强制刷新），
/// 就把最新元数据写回所有 asset；否则直接返回 0，避免重复重打包。
pub fn refresh_work_assets_metadata_if_needed(
    db: &Path,
    work_id: i64,
    force: bool,
) -> Result<usize> {
    if !force {
        let conn = open_db(db)?;
        let dirty: i64 = conn.query_row(
            "SELECT COUNT(*) FROM assets
             WHERE work_id = ?1 AND deleted_at IS NULL AND status = 'metadata_dirty'",
            params![work_id],
            |row| row.get(0),
        )?;
        if dirty == 0 {
            return Ok(0);
        }
    }
    refresh_work_assets_metadata(db, work_id)
}

pub fn list_dirty_work_ids(db: &Path) -> Result<Vec<i64>> {
    let conn = open_db(db)?;
    let mut statement = conn.prepare(
        "SELECT DISTINCT work_id FROM assets
         WHERE deleted_at IS NULL AND status = 'metadata_dirty'
         ORDER BY work_id",
    )?;
    let rows = statement.query_map([], |row| row.get(0))?;
    let mut work_ids = Vec::new();
    for row in rows {
        work_ids.push(row?);
    }
    Ok(work_ids)
}

fn import_novel_chapters(
    db: &Path,
    work_title: &str,
    chapters: Vec<(String, String)>,
    source: &str,
    source_path: Option<&Path>,
) -> Result<ImportResult> {
    if chapters.is_empty() {
        bail!("{source} 中没有章节");
    }
    let conn = open_db(db)?;
    // P06-1 / NOVEL-14：删旧 + 插新 + 重建 FTS 放进同一个事务。中途失败时旧章节完整保留，
    // 不会出现"删了一半、新章又没进来"的空书。
    let tx = conn.unchecked_transaction()?;
    let work_id = get_or_create_work(&tx, "novel", work_title)?;
    let existing: i64 = tx.query_row(
        "SELECT COUNT(*) FROM chapters WHERE work_id = ?1",
        params![work_id],
        |row| row.get(0),
    )?;
    let replaced = existing > 0;
    if replaced {
        tx.execute("DELETE FROM chapters WHERE work_id = ?1", params![work_id])?;
    }
    for (i, (title, content)) in chapters.iter().enumerate() {
        insert_chapter(
            &tx,
            work_id,
            (i + 1) as i64,
            title,
            content,
            content.chars().count() as i64,
        )?;
    }
    // 来源路径 + 内容指纹记进 works.metadata_json：小说没有 assets 行，上传前判重
    // （重复扫描同一文件不再重导）靠这里。保留既有 metadata 字段。
    if let Some(path) = source_path {
        let path_text = path.to_string_lossy().to_string();
        let hash = source_content_hash(path).ok();
        let row: Option<String> = tx
            .query_row(
                "SELECT metadata_json FROM works WHERE id = ?1",
                params![work_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let mut value: Value = row
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or_else(|| json!({}));
        if let Some(object) = value.as_object_mut() {
            object.insert("novel_source_path".to_string(), json!(path_text));
            if let Some(hash) = hash {
                object.insert("novel_source_hash".to_string(), json!(hash));
            }
        }
        tx.execute(
            "UPDATE works SET metadata_json = ?1 WHERE id = ?2",
            params![value.to_string(), work_id],
        )?;
    }
    reindex_search(&tx)?;
    tx.commit()?;
    Ok(ImportResult {
        work_id,
        volume_no: 0,
        volume_id: None,
        page_count: 0,
        chapter_count: chapters.len(),
        volume_count: 0,
        replaced,
        local_metadata: None,
        chapter_no: None,
        chapter_title: None,
        asset_id: None,
        asset_path: None,
        cover_path: None,
    })
}

pub fn import_epub(db: &Path, work_title: &str, epub: &Path) -> Result<ImportResult> {
    let chapters = parse_epub_chapters(epub)?;
    let mut result = import_novel_chapters(db, work_title, chapters, "EPUB", Some(epub))?;
    if let Some(metadata) = crate::local_metadata::parse_for_file(epub) {
        let conn = open_db(db)?;
        apply_local_metadata(&conn, result.work_id, &metadata)?;
        result.local_metadata = Some(metadata);
    }
    Ok(result)
}

pub fn import_txt(db: &Path, work_title: &str, txt: &Path) -> Result<ImportResult> {
    let chapters = parse_txt_chapters(txt)?;
    let mut result = import_novel_chapters(db, work_title, chapters, "TXT", Some(txt))?;
    if let Some(metadata) = crate::local_metadata::parse_for_file(txt) {
        let conn = open_db(db)?;
        apply_local_metadata(&conn, result.work_id, &metadata)?;
        result.local_metadata = Some(metadata);
    }
    Ok(result)
}

pub fn import_pdf(
    db: &Path,
    work_title: &str,
    volume_no: i64,
    pdf: &Path,
    dpi: u32,
    quality: u8,
) -> Result<ImportResult> {
    import_pdf_unit(
        db,
        work_title,
        &ImportUnit {
            volume_no,
            chapter_no: None,
            chapter_title: None,
        },
        pdf,
        dpi,
        quality,
    )
}

fn pdf_chapter_start(stem: &str) -> Option<f64> {
    pdf_chapter_range(stem).map(|(start, _)| start)
}

fn pdf_chapter_range(stem: &str) -> Option<(f64, f64)> {
    let numbers: Vec<f64> = stem
        .split(|ch: char| !ch.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse::<f64>().ok())
        .collect();
    match numbers.as_slice() {
        [] => None,
        [only] => Some((*only, *only)),
        [first, .., last] => Some((*first, *last)),
    }
}

fn pdf_archive_group_indices(
    pdfs: &[(PathBuf, String, usize)],
    page_target: usize,
) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    let mut current_pages = 0usize;
    let soft_limit = page_target + page_target / 5;
    for (index, (_, _, pages)) in pdfs.iter().enumerate() {
        if !current.is_empty() && current_pages + pages > soft_limit {
            groups.push(std::mem::take(&mut current));
            current_pages = 0;
        }
        current.push(index);
        current_pages += pages;
    }
    if !current.is_empty() {
        groups.push(current);
    }
    groups
}

fn pdf_archive_range_title(
    pdfs: &[(PathBuf, String, usize)],
    indices: &[usize],
) -> String {
    let first = indices
        .first()
        .and_then(|index| pdf_chapter_range(&pdfs[*index].1))
        .map(|(start, _)| start)
        .unwrap_or(1.0);
    let last = indices
        .last()
        .and_then(|index| pdf_chapter_range(&pdfs[*index].1))
        .map(|(_, end)| end)
        .unwrap_or(first);
    if (last - first).abs() < 0.5 {
        format!("第{}话", first as i64)
    } else {
        format!("第{}-{}话", first as i64, last as i64)
    }
}

/// 把一个“ZIP 里装多个 PDF”的合集按页数目标分卷，每卷渲染成一个 CBZ。
///
/// 处理要点：
/// - 同名 PDF 只保留体积最大的那个（用户可能把完整版嵌在旧目录里）；
/// - 按文件名里的起始话号排序；
/// - 用 `page_target` 做贪心分卷，避免一个巨包；
/// - 每卷调用现有 `import_cbz_unit`，所以元数据、封面、page_index
///   都和普通卷级资产完全一致。
pub fn import_pdf_archive_volumes(
    db: &Path,
    work_title: &str,
    archive: &Path,
    page_target: u32,
    dpi: u32,
    quality: u8,
) -> Result<Vec<ImportResult>> {
    import_pdf_archive_volumes_with_progress(
        db,
        work_title,
        archive,
        page_target,
        dpi,
        quality,
        true,
        None::<crate::import::NoProgress<'_>>,
    )
}

/// 带**卷内页进度**的 PDF 合集导入（见 [`import_pdf_unit_with_progress`] 的说明）。
pub fn import_pdf_archive_volumes_with_progress<F>(
    db: &Path,
    work_title: &str,
    archive: &Path,
    page_target: u32,
    dpi: u32,
    quality: u8,
    allow_replace: bool,
    mut on_page: Option<&mut F>,
) -> Result<Vec<ImportResult>>
where
    F: FnMut(usize, usize) + ?Sized,
{
    let file = File::open(archive)
        .with_context(|| format!("打开 ZIP 失败：{}", archive.display()))?;
    let mut zip = zip::ZipArchive::new(file)
        .with_context(|| format!("不是 ZIP：{}", archive.display()))?;

    // basename -> (zip index, uncompressed size, full name)
    let mut chosen: BTreeMap<String, (usize, u64, String)> = BTreeMap::new();
    for index in 0..zip.len() {
        let entry = zip.by_index(index)?;
        if entry.is_dir() {
            continue;
        }
        let name = decode_zip_entry_name(entry.name_raw()).replace('\\', "/");
        if !name.to_ascii_lowercase().ends_with(".pdf") {
            continue;
        }
        let basename = Path::new(&name)
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or(&name)
            .to_string();
        let size = entry.size();
        match chosen.get(&basename) {
            Some((_, existing_size, _)) if *existing_size >= size => {}
            _ => {
                chosen.insert(basename, (index, size, name));
            }
        }
    }
    if chosen.is_empty() {
        bail!("ZIP 里没有 PDF：{}", archive.display());
    }

    let temp = tempfile::tempdir()?;
    let mut pdfs: Vec<(PathBuf, String, usize)> = Vec::new();
    for (basename, (index, _, _)) in chosen {
        let mut entry = zip.by_index(index)?;
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        let pdf_path = temp.path().join(&basename);
        fs::write(&pdf_path, &bytes)
            .with_context(|| format!("写入临时 PDF 失败：{}", pdf_path.display()))?;
        let pages = pdf_page_count(&pdf_path)
            .with_context(|| format!("读取 PDF 页数失败：{}", basename))?;
        let stem = Path::new(&basename)
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or(&basename)
            .to_string();
        pdfs.push((pdf_path, stem, pages));
    }
    pdfs.sort_by(|left, right| {
        match (pdf_chapter_start(&left.1), pdf_chapter_start(&right.1)) {
            (Some(left_no), Some(right_no)) => left_no
                .partial_cmp(&right_no)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| natord::compare(&left.1, &right.1)),
            _ => natord::compare(&left.1, &right.1),
        }
    });

    let groups = pdf_archive_group_indices(&pdfs, page_target.max(1) as usize);
    let source_path = archive.to_string_lossy().to_string();
    let content_hash = source_content_hash(archive).ok();
    let options = ImportOptions {
        allow_replace,
        source_path: Some(source_path),
        content_hash,
        local_metadata: None,
    };
    let mut results = Vec::new();
    for (group_index, indices) in groups.iter().enumerate() {
        let volume_no = group_index as i64 + 1;
        let title = pdf_archive_range_title(&pdfs, indices);
        let group_paths: Vec<PathBuf> = indices
            .iter()
            .map(|index| pdfs[*index].0.clone())
            .collect();
        // MUPD-06：显式卷名（`第N卷`）让 import_cbz_unit 不再把 "volume-1" 的尾部数字当话号。
        let cbz = temp.path().join(format!("第{volume_no}卷.cbz"));
        // 卷内页进度：把"第 N 卷"细化成"第 N 卷 37/222 页"，
        // 否则一个几百页的合集在界面上同样是一动不动。
        let rendered_pages = pdfs_to_cbz_with_progress(
            &group_paths,
            &cbz,
            dpi,
            quality,
            on_page.as_deref_mut(),
        )
        .with_context(|| format!("渲染第 {volume_no} 卷失败"))?;
        let result = import_cbz_unit_with_options(
            db,
            work_title,
            &ImportUnit {
                volume_no,
                chapter_no: None,
                chapter_title: Some(title.clone()),
            },
            &cbz,
            &options,
        )?;
        if result.page_count != rendered_pages {
            eprintln!(
                "wenman: PDF 合集第 {volume_no} 卷页数不一致：渲染 {rendered_pages}，导入 {}",
                result.page_count
            );
        }
        if let Some(volume_id) = result.volume_id {
            let target = page_target.max(1) as usize;
            let completeness = if rendered_pages.saturating_mul(100) >= target.saturating_mul(95) {
                "complete"
            } else {
                "partial"
            };
            let _ = set_volume_completeness(db, volume_id, completeness);
        }
        results.push(result);
    }
    Ok(results)
}

pub fn set_volume_completeness(db: &Path, volume_id: i64, completeness: &str) -> Result<()> {
    let conn = open_db(db)?;
    conn.execute(
        "UPDATE volumes SET completeness = ?1, updated_at = ?2 WHERE id = ?3",
        params![completeness, now_ms(), volume_id],
    )?;
    Ok(())
}

/// 把一批旧作品标记为删除，同时把它们的资产标记为 superseded。
///
/// 用于“按文件夹重新分组”后清理旧的一话一作品记录。
pub fn mark_works_deleted(db: &Path, work_ids: &[i64]) -> Result<usize> {
    let conn = open_db(db)?;
    let now = now_ms();
    let mut count = 0usize;
    for work_id in work_ids {
        count += conn.execute(
            "UPDATE works SET status = 'deleted', deleted_at = ?1, updated_at = ?1
             WHERE id = ?2 AND deleted_at IS NULL",
            params![now, work_id],
        )?;
        conn.execute(
            "UPDATE assets SET status = 'superseded', deleted_at = ?1, updated_at = ?1
             WHERE work_id = ?2 AND deleted_at IS NULL",
            params![now, work_id],
        )?;
    }
    Ok(count)
}

/// 把该作品下不在 `keep_asset_ids` 里的旧资产标记为 superseded。
///
/// 用于 PDF 合集重导：旧的“ZIP 当 CBZ”错误资产需要下线，新生成的卷资产保留。
pub fn supersede_work_assets_except(
    db: &Path,
    work_id: i64,
    keep_asset_ids: &[i64],
) -> Result<usize> {
    let conn = open_db(db)?;
    let keep: HashSet<i64> = keep_asset_ids.iter().copied().collect();
    let mut stmt = conn.prepare(
        "SELECT id FROM assets WHERE work_id = ?1 AND deleted_at IS NULL",
    )?;
    let ids: Vec<i64> = stmt
        .query_map(params![work_id], |row| row.get(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    let now = now_ms();
    let mut count = 0usize;
    for id in ids {
        if keep.contains(&id) {
            continue;
        }
        conn.execute(
            "UPDATE assets SET status = 'superseded', deleted_at = ?1, updated_at = ?1 WHERE id = ?2",
            params![now, id],
        )?;
        count += 1;
    }
    Ok(count)
}

pub fn import_pdf_unit(
    db: &Path,
    work_title: &str,
    unit: &ImportUnit,
    pdf: &Path,
    dpi: u32,
    quality: u8,
) -> Result<ImportResult> {
    import_pdf_unit_with_progress(
        db,
        work_title,
        unit,
        pdf,
        dpi,
        quality,
        None::<crate::import::NoProgress<'_>>,
    )
}

/// 带**页进度**的 PDF 导入。
///
/// 为什么需要：`ImportProgress` 数的是"文件个数"，而一部漫画常常就是**一个** PDF。
/// 于是整个转换过程界面一直停在「已处理 1/1：1.pdf」，用户看到进度条不动 + CPU 满载，
/// 只能判断成卡死（2026-10-14 实测：415 页的重编烧了 70 分钟 CPU，期间没有任何反馈）。
///
/// `on_page(已处理页, 总页)` 由转换层每页回调一次，UI 侧据此显示「第 37/222 页」。
///
/// 用泛型 `F` 而非 `&mut dyn FnMut`：`dyn` 版本在 `import.rs` 的嵌套调用里会触发
/// "borrowed data escapes outside of closure"（闭包被迭代器捕获后再外传引用，
/// 生命周期推导跟不上）。泛型把具体类型一路传下去，零开销且借用简单。
pub fn import_pdf_unit_with_progress<F>(
    db: &Path,
    work_title: &str,
    unit: &ImportUnit,
    pdf: &Path,
    dpi: u32,
    quality: u8,
    mut on_page: Option<&mut F>,
) -> Result<ImportResult>
where
    F: FnMut(usize, usize) + ?Sized,
{
    import_pdf_unit_with_options(
        db,
        work_title,
        unit,
        pdf,
        dpi,
        quality,
        on_page,
        &ImportOptions::default(),
    )
}

/// P04-1：带来源指纹/冲突选项的 PDF 导入。
pub fn import_pdf_unit_with_options<F>(
    db: &Path,
    work_title: &str,
    unit: &ImportUnit,
    pdf: &Path,
    dpi: u32,
    quality: u8,
    mut on_page: Option<&mut F>,
    options: &ImportOptions,
) -> Result<ImportResult>
where
    F: FnMut(usize, usize) + ?Sized,
{
    let temp = tempfile::tempdir()?;
    let cbz = temp.path().join("converted.cbz");
    let _pages = pdf_to_cbz_with_progress(
        pdf,
        &cbz,
        dpi,
        quality,
        ExtractMode::Auto,
        on_page.as_deref_mut(),
    )?;
    let mut options = options.clone();
    if options.source_path.is_none() {
        options.source_path = Some(pdf.to_string_lossy().to_string());
    }
    if options.content_hash.is_none() {
        options.content_hash = source_content_hash(pdf).ok();
    }
    if options.local_metadata.is_none() {
        options.local_metadata = crate::local_metadata::parse_for_file(pdf);
    }
    import_cbz_unit_with_options(db, work_title, unit, &cbz, &options)
}

pub fn import_7z(
    db: &Path,
    work_title: &str,
    volume_no: i64,
    archive: &Path,
) -> Result<ImportResult> {
    import_7z_unit(
        db,
        work_title,
        &ImportUnit {
            volume_no,
            chapter_no: None,
            chapter_title: None,
        },
        archive,
    )
}

pub fn import_7z_unit(
    db: &Path,
    work_title: &str,
    unit: &ImportUnit,
    archive: &Path,
) -> Result<ImportResult> {
    import_7z_unit_with_options(
        db,
        work_title,
        unit,
        archive,
        &ImportOptions::default(),
    )
}

/// P04-1：带来源指纹/冲突选项的 7z 导入。
pub fn import_7z_unit_with_options(
    db: &Path,
    work_title: &str,
    unit: &ImportUnit,
    archive: &Path,
    options: &ImportOptions,
) -> Result<ImportResult> {
    let temp = tempfile::tempdir()?;
    // 同 `import_image_folder_unit`：临时 cbz 要沿用**压缩包原名**，
    // 否则"从文件名推断话号"读到的是 `converted`，话号丢失。
    let stem = keep_tail_chars(
        archive
            .file_stem()
            .map(|value| value.to_string_lossy().to_string())
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "converted".to_string()),
        120,
    );
    let cbz = temp.path().join(format!("{stem}.cbz"));
    let _pages = sevenz_to_cbz(archive, &cbz)?;
    let mut options = options.clone();
    if options.source_path.is_none() {
        options.source_path = Some(archive.to_string_lossy().to_string());
    }
    if options.content_hash.is_none() {
        options.content_hash = source_content_hash(archive).ok();
    }
    if options.local_metadata.is_none() {
        options.local_metadata = crate::local_metadata::parse_for_file(archive);
    }
    import_cbz_unit_with_options(db, work_title, unit, &cbz, &options)
}

/// 超长名称截断时保留**尾部**：话号/卷号通常在文件名末尾。
fn keep_tail_chars(value: String, max: usize) -> String {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= max {
        value
    } else {
        chars[chars.len() - max..].iter().collect()
    }
}

pub fn images_to_cbz(folder: &Path, out: &Path) -> Result<usize> {
    let mut images: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if matches!(
            ext.as_str(),
            "jpg" | "jpeg" | "png" | "webp" | "bmp" | "gif" | "avif" | "tif" | "tiff"
        ) {
            images.push(path);
        }
    }
    images.sort_by(|a, b| natord::compare(&a.to_string_lossy(), &b.to_string_lossy()));
    if images.is_empty() {
        bail!("文件夹中没有图片");
    }

    let file = File::create(out)?;
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);

    for (index, path) in images.iter().enumerate() {
        // MUPD-14：打包前校验图片头/尺寸，坏页直接报 PARSE 错误而不是入库存破图。
        match image::image_dimensions(path) {
            Ok((width, height)) if width > 0 && height > 0 => {}
            Ok(_) => bail!("图片尺寸非法（PARSE）：{}", path.display()),
            Err(error) => {
                bail!("图片无法解码（PARSE）：{}：{error}", path.display());
            }
        }
        let ext = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let out_ext = if ext == "jpeg" { "jpg" } else { ext.as_str() };
        let name = format!("{:04}.{out_ext}", index + 1);
        writer.start_file(name, options)?;

        if matches!(ext.as_str(), "jpg" | "jpeg" | "png") {
            let data = fs::read(path)?;
            writer.write_all(&data)?;
        } else {
            let image = image::open(path)?;
            let rgb = image.to_rgb8();
            let mut buffer = Vec::new();
            let mut cursor = std::io::Cursor::new(&mut buffer);
            image::DynamicImage::ImageRgb8(rgb)
                .write_to(&mut cursor, image::ImageFormat::Jpeg)?;
            writer.write_all(&buffer)?;
        }
    }

    writer.finish()?;
    Ok(images.len())
}

pub fn import_image_folder(
    db: &Path,
    work_title: &str,
    volume_no: i64,
    folder: &Path,
) -> Result<ImportResult> {
    import_image_folder_unit(
        db,
        work_title,
        &ImportUnit {
            volume_no,
            chapter_no: None,
            chapter_title: None,
        },
        folder,
    )
}

pub fn import_image_folder_unit(
    db: &Path,
    work_title: &str,
    unit: &ImportUnit,
    folder: &Path,
) -> Result<ImportResult> {
    import_image_folder_unit_with_options(
        db,
        work_title,
        unit,
        folder,
        &ImportOptions::default(),
    )
}

/// P04-1：带来源指纹/冲突选项的散图目录导入。
pub fn import_image_folder_unit_with_options(
    db: &Path,
    work_title: &str,
    unit: &ImportUnit,
    folder: &Path,
    options: &ImportOptions,
) -> Result<ImportResult> {
    let local_metadata = crate::local_metadata::parse_for_file(folder);
    let temp = tempfile::tempdir()?;
    // ⚠️ 临时 cbz 必须沿用**目录名**。
    //
    // `import_cbz_unit` 有一条"从文件名推断话号"的路径，读的是 `cbz.file_stem()`。
    // 以前这里固定叫 `images.cbz`，于是目录名「一人之下 第700话」里的 700 在转手时丢掉，
    // 导入结果 `chapter_no=None`、`unit_key=volume-N` —— 话号丢失，位置也就无从谈起
    // （实测见 docs/漫画更新管线.md 探针1）。
    let stem = keep_tail_chars(
        folder
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "images".to_string()),
        120,
    );
    let cbz = temp.path().join(format!("{stem}.cbz"));
    let page_count = images_to_cbz(folder, &cbz)?;
    let mut options = options.clone();
    if options.source_path.is_none() {
        options.source_path = Some(folder.to_string_lossy().to_string());
    }
    if options.content_hash.is_none() {
        options.content_hash = source_content_hash(folder).ok();
    }
    if options.local_metadata.is_none() {
        options.local_metadata = local_metadata.clone();
    }
    let mut result = import_cbz_unit_with_options(db, work_title, unit, &cbz, &options)?;
    result.page_count = page_count;
    if let Some(metadata) = &local_metadata {
        let conn = open_db(db)?;
        apply_local_metadata(&conn, result.work_id, metadata)?;
        result.local_metadata = Some(metadata.clone());
    }
    Ok(result)
}


fn merge_metadata_value(existing: &mut Value, local: &Value) {
    let Some(existing_object) = existing.as_object_mut() else {
        *existing = local.clone();
        return;
    };
    let Some(local_object) = local.as_object() else {
        return;
    };
    for (key, value) in local_object {
        match existing_object.get_mut(key) {
            None => {
                existing_object.insert(key.clone(), value.clone());
            }
            Some(current) => {
                let empty = current.is_null()
                    || current
                        .as_str()
                        .map(|text| text.trim().is_empty())
                        .unwrap_or(false);
                if empty {
                    *current = value.clone();
                } else if key == "nsfw" {
                    let existing_flag = current.as_bool().unwrap_or(false);
                    let local_flag = value.as_bool().unwrap_or(false);
                    *current = Value::Bool(existing_flag || local_flag);
                } else if key == "genres" {
                    if let (Some(existing_array), Some(local_array)) =
                        (current.as_array_mut(), value.as_array())
                    {
                        for item in local_array {
                            if !existing_array.iter().any(|existing| existing == item) {
                                existing_array.push(item.clone());
                            }
                        }
                    }
                }
            }
        }
    }
}

pub fn apply_local_metadata(
    conn: &Connection,
    work_id: i64,
    metadata: &crate::local_metadata::LocalMetadata,
) -> Result<()> {
    let existing_text = get_work_metadata_json(conn, work_id)?;
    let mut existing: Value = existing_text
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_else(|| json!({}));
    let local = json!({
        "provider": "local",
        "provider_id": "",
        "title": metadata.title,
        "title_original": metadata.series,
        "author": metadata.author,
        "artist": metadata.artist,
        "description": metadata.description,
        "year": metadata.year,
        "genres": metadata.tags,
        "cover_url": Value::Null,
        "url": Value::Null,
        "score": 1.0,
        "media_type": Value::Null,
        "matched_alias": false,
        "nsfw": metadata.nsfw,
        "source": "local",
        "publisher": metadata.publisher,
        "language": metadata.language
    });
    merge_metadata_value(&mut existing, &local);
    conn.execute(
        "UPDATE works
         SET author = COALESCE(NULLIF(author, ''), ?2),
             metadata_json = ?3,
             metadata_source = CASE
                 WHEN metadata_source IS NULL OR metadata_source = '' THEN 'local'
                 ELSE metadata_source
             END,
             updated_at = ?4
         WHERE id = ?1",
        params![work_id, metadata.author, existing.to_string(), now_ms()],
    )?;
    Ok(())
}

fn merge_candidate_metadata(existing: &mut Value, candidate: &Value) {
    let Some(existing_object) = existing.as_object_mut() else {
        *existing = candidate.clone();
        return;
    };
    let Some(candidate_object) = candidate.as_object() else {
        return;
    };
    for (key, value) in candidate_object {
        match key.as_str() {
            "genres" | "alt_titles" => {
                if let (Some(existing_array), Some(candidate_array)) = (
                    existing_object.get_mut(key).and_then(Value::as_array_mut),
                    value.as_array(),
                ) {
                    for item in candidate_array {
                        if !existing_array.iter().any(|existing| existing == item) {
                            existing_array.push(item.clone());
                        }
                    }
                } else {
                    existing_object.insert(key.clone(), value.clone());
                }
            }
            "nsfw" => {
                let existing_flag = existing_object
                    .get(key)
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let candidate_flag = value.as_bool().unwrap_or(false);
                existing_object.insert(key.clone(), Value::Bool(existing_flag || candidate_flag));
            }
            _ => {
                let empty = value.is_null()
                    || value
                        .as_str()
                        .map(|text| text.trim().is_empty())
                        .unwrap_or(false)
                    || value
                        .as_array()
                        .map(|array| array.is_empty())
                        .unwrap_or(false);
                if !empty || !existing_object.contains_key(key) {
                    existing_object.insert(key.clone(), value.clone());
                }
            }
        }
    }
}

/// 本地标题是不是"从文件名抠出来的"。
///
/// 导入时作品标题取自文件名，所以经常长这样：
/// `R18-nhentai-617865 - [Kyockcho] Kaede to Suzu ｜楓與鈴 (全) [Chinese] [Decensored] [Digital]`
/// 这种标题在别名匹配时不该保留 —— 渠道给出的干净标题明显更好。
/// 反过来，本地标题干净（「全职猎人」「一人之下」）时仍然保留本地名，
/// 避免被别名匹配改成更短的官方名。
fn title_looks_like_filename(title: &str) -> bool {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.chars().count() > 40 {
        return true;
    }
    if trimmed
        .chars()
        .any(|ch| matches!(ch, '[' | ']' | '_' | '|' | '｜' | '／'))
    {
        return true;
    }
    let lower = trimmed.to_lowercase();
    lower.starts_with("r18")
        || lower.contains("nhentai")
        || lower.contains("work#")
        || lower.contains("decensored")
        || lower.contains("digital)")
}

pub fn apply_metadata(
    conn: &Connection,
    work_id: i64,
    candidate: &crate::metadata::MetadataCandidate,
) -> Result<()> {
    // 写库前的最后一道闸（**不能省**）：候选可能是从缓存里读出来的
    // （`cached_lookup` 的成功结果有 7 天 TTL），那份 genres 是当时还没洗过的旧数据；
    // 新管线（`metadata/pipeline.rs`）又完全不走 `cached_lookup`。
    // 在这里按候选自己的字段再洗一遍，才能保证 `metadata_json.genres` 里
    // 不会落进作者名 / 出版社 / 年份 / 矛盾的连载状态（规则见 `metadata::tags`）。
    //
    // 在**本地副本**上洗：这个函数只读候选，不该顺手改调用方的对象。
    let mut candidate = candidate.clone();
    candidate.clean_genres();

    // 应用在线候选时保留本地/其他来源已经补上的字段：
    // 非空字段覆盖，genres/alt_titles 取并集，nsfw 取或。
    let existing_text = get_work_metadata_json(conn, work_id)?;
    let mut existing: Value = existing_text
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_else(|| json!({}));
    let candidate_value = serde_json::to_value(&candidate)?;
    merge_candidate_metadata(&mut existing, &candidate_value);

    // 「宁可留空，也不要错」：同一个人的名字同时占了 author / artist 时，只保留 author。
    //
    // 两个触发源：
    //   ① 候选自己就把同一个名字填进了两个角色（mangadex 的 author / artist
    //      relationship 同名，实测 work 218 两边都是 `Nihei Tsutomu`）；
    //   ② 跨源补字段时被判为同一个人 —— `enrich_candidate` 会置上
    //      `artist_duplicates_author`（bangumi 的 `弐瓶勉` 与 mangadex 的罗马字）。
    //
    // 为什么必须**显式写 null** 而不是"让候选的 artist 空着"：
    // 上面那条合并规则是"非空才覆盖"，候选的 artist 为空时库里那条旧值会原样留下
    // —— 实测 work 218 的 `Nihei Tsutomu` 就是这么挂着的。
    let artist_duplicates_author = candidate.artist_duplicates_author
        || match (candidate.author.as_deref(), candidate.artist.as_deref()) {
            (Some(author), Some(artist)) => crate::metadata::same_credit_person(author, artist),
            _ => false,
        };
    if artist_duplicates_author {
        if let Some(object) = existing.as_object_mut() {
            object.insert("artist".to_string(), Value::Null);
        }
    }

    // 合并之后的**整串** genres 再洗一遍（不是只洗候选人带的那一段）。
    //
    // 为什么必须洗整串：上面那条规则对 genres 是**取并集** ——
    // 库里上一次写进去的垃圾会被永久保留，只洗候选那一段的话，
    // 重跑一次"补全元数据"也洗不掉它们。实测 work 218 的 30 个值就是这么活下来的。
    // 并集语义本身不变（本地/手动标签照旧保留），只是其中"不是题材"的那些会被清掉，
    // 于是这一格**自愈**。
    // 上下文用**库里那份**（此刻已经和候选合并过）而不是候选自己的：
    // 作者 / 出版社 / 年份 / 书名在库里更全 —— 实测 work 218 的候选没有
    // publisher（bangumi 的出版社只藏在 infobox 里），只看候选的话
    // 库里的 `讲谈社` / `講談社` 会被并集留下来。
    let genre_context = crate::metadata::tags::GenreContext::from_stored(&existing);
    if let Some(array) = existing.get_mut("genres").and_then(Value::as_array_mut) {
        let stored: Vec<String> = array
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        let cleaned = crate::metadata::tags::clean_genres(&stored, &genre_context);
        *array = cleaned.into_iter().map(Value::String).collect();
    }
    let metadata_json = existing.to_string();
    // 通过中文俗称（别名）匹配时保留本地标题，例如导入「全职猎人」不要被改成「猎人」。
    // 另外：本地标题干净、而渠道给的标题是一串文件名时也保留本地标题，例如 nhentai 的
    // "[Kyockcho] Kaede to Suzu ｜楓與鈴 (全) [Chinese] [Decensored] [Digital]"。
    // 反过来，如果本地标题本身就是文件名（带方括号/下划线/超长/带 nhentai 编号），
    // 那就采用渠道给的干净标题。
    let local_title: Option<String> = conn
        .query_row(
            "SELECT title FROM works WHERE id = ?1",
            params![work_id],
            |row| row.get(0),
        )
        .optional()?;
    let local_is_filename = local_title
        .as_deref()
        .map(title_looks_like_filename)
        .unwrap_or(false);
    let candidate_is_filename = title_looks_like_filename(&candidate.title);
    let keep_local_title =
        (candidate.matched_alias || candidate_is_filename) && !local_is_filename;
    conn.execute(
        "UPDATE works
         SET title = CASE WHEN ?6 THEN title ELSE ?2 END,
             author = COALESCE(?3, author),
             metadata_json = ?4,
             metadata_source = ?5,
             updated_at = ?7
         WHERE id = ?1",
        params![
            work_id,
            candidate.title,
            candidate.author,
            metadata_json,
            candidate.provider,
            keep_local_title,
            now_ms()
        ],
    )?;
    // P08-3：元数据变更后标记资产 dirty，下一次上传/刷新会把最新元数据写回 canonical CBZ。
    let _ = conn.execute(
        "UPDATE assets SET status = 'metadata_dirty', updated_at = ?2
          WHERE work_id = ?1 AND deleted_at IS NULL AND status != 'superseded'",
        params![work_id, now_ms()],
    );
    Ok(())
}


/// 手动修改作品元数据时要写的字段。`None` = 不动这个字段。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkMetadataPatch {
    pub title: Option<String>,
    pub author: Option<String>,
    pub artist: Option<String>,
    pub year: Option<i32>,
    pub publisher: Option<String>,
    pub description: Option<String>,
    pub tags: Option<Vec<String>>,
    pub language: Option<String>,
    pub nsfw: Option<bool>,
}

/// 手动改写作品元数据。
///
/// 这条路径是"用户说了算"：直接覆盖对应字段，并打上 `source = manual` 标记。
/// 之后的自动富集不会把它冲掉 —— `merge_metadata_value` 只填空白字段，
/// 已经有值的字段自动富集碰不到，所以"手动填过"天然就等于"锁定了"。
pub fn update_work_metadata_fields(
    conn: &Connection,
    work_id: i64,
    patch: &WorkMetadataPatch,
) -> Result<()> {
    let existing_text = get_work_metadata_json(conn, work_id)?;
    let mut existing: Value = existing_text
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_else(|| json!({}));
    if !existing.is_object() {
        existing = json!({});
    }
    let object = existing
        .as_object_mut()
        .expect("metadata 一定被改成了 object");

    let mut set_string = |key: &str, value: &Option<String>| {
        if let Some(value) = value {
            let trimmed = value.trim();
            object.insert(
                key.to_string(),
                if trimmed.is_empty() {
                    Value::Null
                } else {
                    Value::String(trimmed.to_string())
                },
            );
        }
    };
    set_string("title", &patch.title);
    set_string("author", &patch.author);
    set_string("artist", &patch.artist);
    set_string("publisher", &patch.publisher);
    set_string("description", &patch.description);
    set_string("language", &patch.language);
    if let Some(year) = patch.year {
        object.insert("year".to_string(), json!(year));
    }
    if let Some(tags) = &patch.tags {
        let cleaned: Vec<String> = tags
            .iter()
            .map(|tag| tag.trim().to_string())
            .filter(|tag| !tag.is_empty())
            .collect();
        object.insert("genres".to_string(), json!(cleaned));
    }
    if let Some(nsfw) = patch.nsfw {
        object.insert("nsfw".to_string(), json!(nsfw));
    }
    object.insert("source".to_string(), json!("manual"));

    let title = patch
        .title
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    // P08-1 / META-05：区分“不改作者(None)”与“显式清空(Some(""))”。
    let author_set = patch.author.is_some();
    let author = patch
        .author
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    conn.execute(
        "UPDATE works
         SET title = COALESCE(?2, title),
             author = CASE WHEN ?3 = 1 THEN ?4 ELSE author END,
             metadata_json = ?5,
             metadata_source = 'manual',
             updated_at = ?6
         WHERE id = ?1",
        params![work_id, title, author_set as i64, author, existing.to_string(), now_ms()],
    )?;
    let _ = conn.execute(
        "UPDATE assets SET status = 'metadata_dirty', updated_at = ?2
          WHERE work_id = ?1 AND deleted_at IS NULL AND status != 'superseded'",
        params![work_id, now_ms()],
    );
    Ok(())
}

/// 清掉自动/手动填的元数据，回到"未匹配"状态，方便重新检索。
/// 只动元数据，不动作品标题和封面（标题是导入时的文件名，封面文件还在）。
pub fn reset_work_metadata(conn: &Connection, work_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE works
         SET metadata_json = NULL,
             author = NULL,
             metadata_source = NULL,
             updated_at = ?2
         WHERE id = ?1",
        params![work_id, now_ms()],
    )?;
    // P08-1 / META-02/10：重置后旧候选、卷映射、MangaDex ID 不能留着继续影响补全/排卷。
    let _ = conn.execute(
        "DELETE FROM metadata_options WHERE work_id = ?1",
        params![work_id],
    );
    let _ = conn.execute(
        "DELETE FROM volume_metadata WHERE work_id = ?1",
        params![work_id],
    );
    let _ = conn.execute(
        "DELETE FROM volume_chapter_map WHERE work_id = ?1",
        params![work_id],
    );
    let _ = conn.execute(
        "UPDATE works SET mangadex_id = NULL WHERE id = ?1",
        params![work_id],
    );
    Ok(())
}
/// 把作品的封面改成"本地文件"。
///
/// 同时把 metadata_json 里的在线 `cover_url` 清成 null —— 前端的 CoverImage
/// 是"有 remoteUrl 就用 remoteUrl"，不清掉的话本地文件永远轮不上。
/// 用到的场景：某些图源 CDN（实测 cdn.kobo.com）在 WebView 里连不通，
/// 必须先用 Rust 走代理下载下来，再让前端读本地文件。
pub fn set_work_local_cover(conn: &Connection, work_id: i64, path: &str) -> Result<()> {
    let existing_text = get_work_metadata_json(conn, work_id)?;
    let mut existing: Value = existing_text
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_else(|| json!({}));
    if let Some(object) = existing.as_object_mut() {
        // 注意：这里清掉的是"给界面用的在线地址"（界面只读本地文件了，
        // 留着反而会让旧逻辑优先走在线），但**原始地址要留一份**——
        // 图源 CDN 那次没下下来时（实测 lain.bgm.tv 被 DNS 污染），
        // 以后要靠它重试下载；不留的话每次都得重新检索（一次 1~3 分钟）。
        if let Some(online) = object
            .get("cover_url")
            .and_then(Value::as_str)
            .filter(|value| value.starts_with("http"))
            .map(str::to_string)
        {
            object.insert("cover_source_url".to_string(), Value::String(online));
        }
        object.insert("cover_url".to_string(), Value::Null);
        object.insert("cover_local".to_string(), Value::String(path.to_string()));
    }
    conn.execute(
        "UPDATE works SET cover_path = ?2, metadata_json = ?3, updated_at = ?4 WHERE id = ?1",
        params![work_id, path, existing.to_string(), now_ms()],
    )?;
    Ok(())
}

/// 改书名：**只改应用里显示的名字，源文件绝不动**（用户的硬规矩）。
///
/// 同步索引的指纹是整库算的（包含书名），所以改完名字下次调度会自动重发索引，
/// 手机端跟着更新 —— 这里不用额外标脏。
///
/// 同时把新名字按"按类存"的规矩记进 `metadata_options`（source=manual）并标成当前值，
/// 这样将来做"按字段切换"时，能看出来这个书名是人手改的、不和检索结果混在一起。
pub fn rename_work(conn: &Connection, work_id: i64, title: &str) -> Result<()> {
    let clean = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.is_empty() {
        bail!("书名不能为空");
    }
    let now = now_ms();
    let changed = conn.execute(
        "UPDATE works SET title = ?2, metadata_source = 'manual', updated_at = ?3 WHERE id = ?1",
        params![work_id, clean, now],
    )?;
    if changed == 0 {
        bail!("作品不存在（id={work_id}）");
    }
    upsert_metadata_option(conn, work_id, "title", &clean, "manual", 1.0, None, None, None)?;
    set_current_metadata_option(conn, work_id, "title", &clean)?;
    Ok(())
}

/// 一条"按类存"的元数据候选。
#[derive(Debug, Clone, PartialEq)]
pub struct MetadataOption {
    pub field: String,
    pub value: String,
    pub source: String,
    pub score: f64,
    pub hash: Option<String>,
    pub local_path: Option<String>,
    pub message_id: Option<i64>,
    pub is_current: bool,
}

/// 写入一条候选（已存在就更新来源/分数/落地信息，**不动 is_current**）。
///
/// value 的含义按字段而定：封面上是在线地址或频道消息标识；文本上就是文本本身。
#[allow(clippy::too_many_arguments)]
pub fn upsert_metadata_option(
    conn: &Connection,
    work_id: i64,
    field: &str,
    value: &str,
    source: &str,
    score: f64,
    hash: Option<&str>,
    local_path: Option<&str>,
    message_id: Option<i64>,
) -> Result<()> {
    // 注：来源为空时**不覆盖**已有的来源 —— "应用封面"那条路只知道文件、不知道是哪个源来的，
    // 写空会把列表里的"ehentai · ehgt.org"退化成"在线 · ehgt.org"。
    conn.execute(
        "INSERT INTO metadata_options
             (work_id, field, value, source, score, hash, local_path, message_id, is_current, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9)
         ON CONFLICT(work_id, field, value) DO UPDATE SET
            source = CASE WHEN excluded.source <> '' AND excluded.score >= metadata_options.score
                          THEN excluded.source ELSE metadata_options.source END,
            score = MAX(metadata_options.score, excluded.score),
            hash = COALESCE(excluded.hash, metadata_options.hash),
            local_path = COALESCE(excluded.local_path, metadata_options.local_path),
            message_id = COALESCE(excluded.message_id, metadata_options.message_id),
            updated_at = excluded.updated_at",
        params![
            work_id,
            field,
            value,
            source,
            score,
            hash,
            local_path,
            message_id,
            now_ms()
        ],
    )?;
    Ok(())
}

/// 某一类字段的全部候选（当前选中的排最前，其次按分数）。
pub fn list_metadata_options(
    conn: &Connection,
    work_id: i64,
    field: &str,
) -> Result<Vec<MetadataOption>> {
    let mut statement = conn.prepare(
        "SELECT field, value, source, score, hash, local_path, message_id, is_current
         FROM metadata_options
         WHERE work_id = ?1 AND field = ?2
         ORDER BY is_current DESC, score DESC, updated_at DESC",
    )?;
    let rows = statement.query_map(params![work_id, field], |row| {
        Ok(MetadataOption {
            field: row.get(0)?,
            value: row.get(1)?,
            source: row.get(2)?,
            score: row.get(3)?,
            hash: row.get(4)?,
            local_path: row.get(5)?,
            message_id: row.get(6)?,
            is_current: row.get::<_, i64>(7)? != 0,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 把某条候选标成"当前选中"（同字段其它候选取消标记）。
pub fn set_current_metadata_option(
    conn: &Connection,
    work_id: i64,
    field: &str,
    value: &str,
) -> Result<()> {
    let transaction = conn.unchecked_transaction()?;
    transaction.execute(
        "UPDATE metadata_options SET is_current = 0, updated_at = ?3
         WHERE work_id = ?1 AND field = ?2",
        params![work_id, field, now_ms()],
    )?;
    transaction.execute(
        "UPDATE metadata_options SET is_current = 1, updated_at = ?4
         WHERE work_id = ?1 AND field = ?2 AND value = ?3",
        params![work_id, field, value, now_ms()],
    )?;
    transaction.commit()?;
    Ok(())
}

/// 去掉某字段的"当前选中"标记（同字段全部取消）。
///
/// 用途：「宁可留空，也不要错」——当某个字段被判定为**不该留**时
/// （典型是 `artist` 与 `author` 是同一个人，见 `metadata::enrich_candidate`），
/// 库里那一格要清空，候选列表里也不该再打着一个对号假装它还在用。
pub fn clear_current_metadata_option(conn: &Connection, work_id: i64, field: &str) -> Result<()> {
    conn.execute(
        "UPDATE metadata_options SET is_current = 0, updated_at = ?3
         WHERE work_id = ?1 AND field = ?2",
        params![work_id, field, now_ms()],
    )?;
    Ok(())
}

/// 按字段把某个值写进作品（用户手动选候选时用）。标题走 `works.title`，
/// 其它字段写进 `metadata_json`；同时把该值标成这一类的"当前选中"。
///
/// 注意：这里**不是**在采纳"一整套候选"，只改这一个字段 —— 这是"按类存、按类换"的核心操作。
pub fn set_work_metadata_field(
    conn: &Connection,
    work_id: i64,
    field: &str,
    value: &str,
) -> Result<()> {
    let value = value.trim();
    if value.is_empty() {
        bail!("值不能为空");
    }
    let now = now_ms();
    if field == "title" {
        conn.execute(
            "UPDATE works SET title = ?2, metadata_source = 'manual', updated_at = ?3 WHERE id = ?1",
            params![work_id, value, now],
        )?;
    }
    if field == "author" {
        conn.execute(
            "UPDATE works SET author = ?2, metadata_source = 'manual', updated_at = ?3 WHERE id = ?1",
            params![work_id, value, now],
        )?;
    }
    let raw: Option<String> = conn
        .query_row(
            "SELECT metadata_json FROM works WHERE id = ?1",
            params![work_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let mut map: serde_json::Map<String, serde_json::Value> = raw
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default();
    // P08-1 / META-05：tags 统一写读取方使用的 genres 键；作者同时更新 works.author。
    let storage_field = if field == "tags" { "genres" } else { field };
    let json_value = match field {
        "year" | "page_count" | "volume_count" => value
            .parse::<i64>()
            .map(serde_json::Value::from)
            .unwrap_or_else(|_| serde_json::Value::from(value)),
        "tags" => serde_json::Value::Array(
            value
                .split(['、', ',', '|'])
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(serde_json::Value::from)
                .collect(),
        ),
        _ => serde_json::Value::from(value),
    };
    map.insert(storage_field.to_string(), json_value);
    map.insert("source".to_string(), serde_json::Value::from("manual"));
    let text = serde_json::to_string(&serde_json::Value::Object(map))?;
    conn.execute(
        "UPDATE works SET metadata_json = ?2, metadata_source = 'manual', updated_at = ?3 WHERE id = ?1",
        params![work_id, text, now],
    )?;
    let _ = conn.execute(
        "UPDATE assets SET status = 'metadata_dirty', updated_at = ?2
          WHERE work_id = ?1 AND deleted_at IS NULL AND status != 'superseded'",
        params![work_id, now],
    );
    set_current_metadata_option(conn, work_id, field, value)?;
    Ok(())
}

/// 清掉某部作品的**全部候选**（"重新检索"前用：旧候选可能是用错书名那会儿存下来的）。
pub fn clear_metadata_options(conn: &Connection, work_id: i64) -> Result<usize> {
    Ok(conn.execute(
        "DELETE FROM metadata_options WHERE work_id = ?1",
        params![work_id],
    )?)
}

/// 每类字段各有多少候选（界面用来说明"这一类有几个可选"）。
pub fn metadata_option_counts(conn: &Connection, work_id: i64) -> Result<Vec<(String, i64)>> {
    let mut statement = conn.prepare(
        "SELECT field, COUNT(*) FROM metadata_options WHERE work_id = ?1 GROUP BY field ORDER BY 2 DESC",
    )?;
    let rows = statement.query_map(params![work_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// **只有单册作品**才返回它的页数合计（多卷作品返回 None）。
///
/// 用途：元数据匹配的"页数合理性闸门"——一本 364 页的单册被匹配到 60 页的候选，
/// 本身就是自相矛盾（实测事故就是这么发生的）。多卷作品的本地页数是若干卷之和，
/// 和"单卷候选页数"比较没有意义，所以这里只在单册时给出页数。
pub fn single_asset_page_total(conn: &Connection, work_id: i64) -> Result<Option<i64>> {
    let (count, total): (i64, Option<i64>) = conn.query_row(
        "SELECT COUNT(*), SUM(page_count) FROM assets
         WHERE work_id = ?1 AND status = 'local' AND deleted_at IS NULL",
        params![work_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if count != 1 {
        return Ok(None);
    }
    Ok(total.filter(|value| *value > 0))
}

/// 列出"还没有在线元数据"的作品（`metadata_source` 为空或 local）。
///
/// 用途：启动时补课 —— 以前导入后如果没人在界面上点"重新检索"，
/// 这些作品就永远只有正文第一页当封面。
/// 缺在线元数据、且**还值得重试**的作品 id。
///
/// ⚠️ "还值得重试"这个条件是必须的（2026-10-14 实测事故）：
/// 后台调度每轮都会拿这个函数的结果去"补课"入队，而 `enqueue_job` 对
/// `retry_count >= max_retry` 的任务是拒绝复活的（那条 WHERE 是故意的：
/// 重试用尽就是放弃）。两个行为凑在一起就成了**永久空转**：
///
/// ```text
/// 每 20~35 秒一轮：
///   补课 → 看到 work 204「缺元数据」→ enqueue_job → 被 retry 上限拒掉（返回 false）
///        → 下一轮又是它 → 无限循环
/// ```
/// 实测日志被 `已为 N 本缺元数据的作品排队（后台自动检索）` 刷屏，
/// 而且每轮都在打十几个元数据源，纯浪费请求。界面看起来就是"一直在检索"。
///
/// 所以这里直接把"已经重试用尽"的作品排除掉 —— 放弃就是放弃，
/// 不该每半分钟再问一遍。用户想重来可以手动触发（走 force 重查）。
pub fn works_without_online_metadata(conn: &Connection, limit: usize) -> Result<Vec<i64>> {
    // SQL 里不写注释：SQLite 的 `--` 注释会一路吃到行尾，
    // 而这里字符串是逐行拼接的，容易把自己绊倒。
    // 语义：缺在线元数据 **且** 该作品的 enrich 任务还没到重试上限。
    let mut statement = conn.prepare(
        "SELECT id FROM works w
         WHERE w.deleted_at IS NULL
           AND (w.metadata_source IS NULL OR w.metadata_source = 'local')
           AND NOT EXISTS (
                 SELECT 1 FROM jobs j
                 WHERE j.job_type = 'enrich'
                   AND j.entity_id = CAST(w.id AS TEXT)
                   AND j.retry_count >= j.max_retry
           )
         ORDER BY w.id DESC LIMIT ?1",
    )?;
    let rows = statement.query_map(params![limit as i64], |row| row.get::<_, i64>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 入队一条任务。**返回值 = 这次真的产生了"待处理"的任务**。
///
/// ⚠️ 返回值语义必须严格（2026-10-14 实测事故）：
/// 调度器每轮用它判断"我排了几个"，并在 >0 时打日志。
/// 以前的 SQL 是 `ON CONFLICT DO UPDATE ... WHERE status != 'pending' AND retry < max_retry`，
/// 而 `done` 的任务**满足**这个 WHERE —— 于是每轮都把这行重写一遍
/// （status 依旧是 done、payload 和 updated_at 变了），SQLite 报 changed=1，
/// 调用方以为"又排了一条"，日志就每 20~35 秒刷一次
/// 「已为 N 本缺元数据的作品排队（后台自动检索）」——**纯空转的假象**，
/// 而且每轮都白写一次库。
///
/// 现在把条件收紧成"只在状态**真的**要变成 pending 时才动这行"：
/// - 库里没有 → INSERT，算新增；
/// - `failed` / `error` 且还有重试额度 → 翻成 pending，算新增；
/// - `done`（已经检索成功过）→ 不动，不算新增；
/// - `pending`（已在队列里）→ 不动，不算新增；
/// - 重试已用尽 → 不动，不算新增（放弃就是放弃）。
pub fn enqueue_job(
    conn: &Connection,
    job_type: &str,
    entity_id: &str,
    payload_json: &str,
) -> Result<bool> {
    let now = now_ms();
    let changed = conn.execute(
        "INSERT INTO jobs (job_type, entity_id, status, payload_json, retry_count, created_at, updated_at)
         VALUES (?1, ?2, 'pending', ?3, 0, ?4, ?4)
         ON CONFLICT(job_type, entity_id) DO UPDATE SET
            status = 'pending',
            payload_json = excluded.payload_json,
            updated_at = excluded.updated_at
         WHERE jobs.status NOT IN ('pending', 'done')
           AND jobs.retry_count < jobs.max_retry",
        params![job_type, entity_id, payload_json, now],
    )?;
    Ok(changed > 0)
}

/// 音频导入/替换/内容变化后重新排音频刮削任务。
///
/// 与 `enqueue_job` 不同：即使这条资产之前已经 `done`，新文件也需要重新刮削，
/// 所以这里显式重置状态和重试计数。
pub fn requeue_audio_enrich_job(conn: &Connection, asset_id: i64) -> Result<bool> {
    let now = now_ms();
    let changed = conn.execute(
        "INSERT INTO jobs (job_type, entity_id, status, payload_json, retry_count, created_at, updated_at)
         VALUES (?1, ?2, 'pending', '{}', 0, ?3, ?3)
         ON CONFLICT(job_type, entity_id) DO UPDATE SET
            status = 'pending',
            payload_json = '{}',
            retry_count = 0,
            error = NULL,
            next_run_at = NULL,
            updated_at = ?3",
        params![AUDIO_ENRICH_JOB_TYPE, asset_id.to_string(), now],
    )?;
    Ok(changed > 0)
}

/// 找出还没有排过音频刮削任务、且元数据有缺口的可见音乐资产。
///
/// 一旦某条资产有任意 `audio-enrich` job（pending / done / failed），这里就不再
/// 重复选它：失败的交给任务队列自己按重试规则处理，成功的不会每轮重跑。
pub fn audio_assets_missing_enrichment(
    conn: &Connection,
    limit: usize,
) -> Result<Vec<i64>> {
    let limit = limit.clamp(1, 100) as i64;
    let mut statement = conn.prepare(
        "SELECT a.id
         FROM audio_assets a
         JOIN audio_works w ON w.id = a.audio_work_id
         WHERE a.deleted_at IS NULL AND w.deleted_at IS NULL
           AND IFNULL(w.content_kind, ?1) = ?1
           AND (a.duplicate_of IS NULL OR a.duplicate_of = 0)
           AND (TRIM(IFNULL(a.local_path, '')) <> ''
                OR (a.remote_channel_id IS NOT NULL AND a.remote_message_id IS NOT NULL))
           -- 音频刮削/写标签只支持这三种容器；老远端记录里有没有扩展名的条目，
           -- 没有扩展名就无从判断缓存扩展名，不要再让后台反复排队重试烧时间。
           AND (
                LOWER(TRIM(IFNULL(a.file_name, ''))) LIKE '%.flac'
                OR LOWER(TRIM(IFNULL(a.file_name, ''))) LIKE '%.mp3'
                OR LOWER(TRIM(IFNULL(a.file_name, ''))) LIKE '%.wav'
           )
           AND (
                TRIM(IFNULL(a.title, '')) = ''
                OR TRIM(IFNULL(a.artist, '')) = ''
                OR IFNULL(a.artist, '') = '未知艺术家'
                OR w.year IS NULL
                OR TRIM(IFNULL(w.genre, '')) = ''
                OR TRIM(IFNULL(w.cover_path, '')) = ''
                OR TRIM(IFNULL(a.lyrics, '')) = ''
           )
           AND NOT EXISTS (
                SELECT 1 FROM jobs j
                WHERE j.job_type = ?2
                  AND j.entity_id = CAST(a.id AS TEXT)
           )
         ORDER BY a.id DESC
         LIMIT ?3",
    )?;
    let rows = statement.query_map(
        params![AUDIO_KIND_MUSIC, AUDIO_ENRICH_JOB_TYPE, limit],
        |row| row.get::<_, i64>(0),
    )?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 取一条可执行的任务（pending 优先，其次没超过重试上限的 failed）。
///
/// ⚠️ `next_run_at` 那道条件是 2026-10-28 加的：给"网络暂时不可用"的
/// 延迟重试用（见 [`defer_job`]）。
///
/// 之前没有它，于是"梯子没开 → bangumi 连不上"这类临时失败只能二选一：
///   · 当失败处理 → 累加 `retry_count`，5 次后**永久放弃**。
///     用户关着梯子放一晚上，第二天开梯子时元数据永远不会再补。
///   · 当没发生 → 每 20 秒重试一次，整天怼着不可用的网络打。
///
/// 现在有了延迟重试：状态回到 `pending`、**不累加** `retry_count`、
/// 只把 `next_run_at` 推到将来。网络恢复后自动接着做。
///
/// `next_run_at` 默认 `NULL`，`NULL` 视为"立刻可跑"，所以对老数据行为不变。
pub fn next_job(conn: &Connection, job_type: &str) -> Result<Option<(String, i64)>> {
    let now = now_ms();
    let row = conn
        .query_row(
            "SELECT entity_id, retry_count FROM jobs
             WHERE job_type = ?1 AND status IN ('pending', 'failed') AND retry_count < max_retry
               AND (next_run_at IS NULL OR next_run_at <= ?2)
             ORDER BY CASE status WHEN 'pending' THEN 0 ELSE 1 END, created_at ASC
             LIMIT 1",
            params![job_type, now],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?;
    Ok(row)
}

/// 标记任务结束（done / failed），失败时记录原因并累加重试次数。
pub fn finish_job(
    conn: &Connection,
    job_type: &str,
    entity_id: &str,
    ok: bool,
    error: Option<&str>,
) -> Result<()> {
    let now = now_ms();
    conn.execute(
        "UPDATE jobs SET status = ?3, error = ?4,
                retry_count = retry_count + CASE WHEN ?3 = 'failed' THEN 1 ELSE 0 END,
                updated_at = ?5
         WHERE job_type = ?1 AND entity_id = ?2",
        params![
            job_type,
            entity_id,
            if ok { "done" } else { "failed" },
            error,
            now
        ],
    )?;
    Ok(())
}

/// 标记任务"因**临时**原因失败"：回到 `pending` 等待重试，**不累加重试次数**。
///
/// # 和 [`finish_job`] 的区别（这是 2026-10-28 用户提的需求）
///
/// 用户原话：
/// > 我觉的得加上，如果因为梯子没开导致的问题，在接通梯子后要自动重试然后完善工作
///
/// | | `finish_job(ok=false)` | `defer_job` |
/// |---|---|---|
/// | 状态 | `failed` | `pending` |
/// | `retry_count` | **+1** | 不动 |
/// | 何时再跑 | 立刻（但 5 次后永久放弃） | `delay_ms` 之后 |
/// | 适用 | 数据本身有问题（永远失败） | 网络/代理不可用（临时） |
///
/// 如果不区分这两类：用户关着梯子放一晚上，`enrich` 每轮失败都 +1，
/// 很快撞到 `max_retry` → 第二天开梯子时元数据**永远不会再补**，
/// 而界面上只显示"失败"，看不出是"当时网络不通"。
///
/// `delay_ms` 给个退避（调用方一般传 1 分钟）：既不会 20 秒一次猛怼，
/// 又能在网络恢复后尽快接上。
pub fn defer_job(
    conn: &Connection,
    job_type: &str,
    entity_id: &str,
    error: &str,
    delay_ms: i64,
) -> Result<()> {
    let now = now_ms();
    conn.execute(
        "UPDATE jobs SET status = 'pending', error = ?3, next_run_at = ?4, updated_at = ?5
         WHERE job_type = ?1 AND entity_id = ?2",
        params![job_type, entity_id, error, now + delay_ms.max(0), now],
    )?;
    Ok(())
}

/// 把"历史上因临时原因被判失败"的任务救回来：`failed` → `pending`，`retry_count` 归零。
///
/// 用途：本次改动**之前**就已经因为网络问题烧光重试预算的任务。
/// 它们的 `error` 里还留着当时的文字（如"连接超时"），据此判断是否该复活。
///
/// 只动 `job_type` 指定的那一类，且**只动** `error` 匹配 `needles` 的行 ——
/// 不会把"确实没找到匹配元数据"这种永久失败重新排进来。
pub fn revive_deferred_jobs(
    conn: &Connection,
    job_type: &str,
    needles: &[&str],
) -> Result<usize> {
    if needles.is_empty() {
        return Ok(0);
    }
    let now = now_ms();
    let mut revived = 0usize;
    let candidates: Vec<(String, String)> = {
        let mut statement =
            conn.prepare("SELECT entity_id, COALESCE(error, '') FROM jobs WHERE job_type = ?1 AND status = 'failed'")?;
        let rows = statement.query_map(params![job_type], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.filter_map(Result::ok).collect()
    };
    for (entity_id, error) in candidates {
        let lower = error.to_lowercase();
        if !needles.iter().any(|needle| lower.contains(needle)) {
            continue;
        }
        revived += conn.execute(
            "UPDATE jobs SET status = 'pending', retry_count = 0, next_run_at = NULL, updated_at = ?3
             WHERE job_type = ?1 AND entity_id = ?2",
            params![job_type, entity_id, now],
        )?;
    }
    Ok(revived)
}

/// 恢复"正在处理"的任务（进程被杀时留下的 in_progress，启动时改回 pending）。
pub fn reset_stale_jobs(conn: &Connection, job_type: &str) -> Result<usize> {
    let changed = conn.execute(
        "UPDATE jobs SET status = 'pending', updated_at = ?2
         WHERE job_type = ?1 AND status = 'in_progress'",
        params![job_type, now_ms()],
    )?;
    Ok(changed)
}

/// 按状态统计某类任务。
pub fn job_status_counts(conn: &Connection, job_type: &str) -> Result<Vec<(String, i64)>> {
    let mut statement = conn.prepare(
        "SELECT status, COUNT(*) FROM jobs WHERE job_type = ?1 GROUP BY status ORDER BY 2 DESC",
    )?;
    let rows = statement.query_map(params![job_type], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 某类任务最近一条错误。
pub fn last_job_error(conn: &Connection, job_type: &str) -> Result<Option<String>> {
    let text = conn
        .query_row(
            "SELECT error FROM jobs WHERE job_type = ?1 AND error IS NOT NULL
             ORDER BY updated_at DESC LIMIT 1",
            params![job_type],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    Ok(text)
}

/// 上传台账的一行（对应 `jobs` 表里 job_type='upload' 的记录）。
#[derive(Debug, Clone, PartialEq)]
pub struct UploadJobRow {
    pub id: String,
    /// 队列条目原始 JSON（`upload.rs` 的 QueueEntry 由它反序列化而来）。
    pub payload_json: String,
    pub status: String,
    pub retry_count: i64,
    pub error: Option<String>,
    pub created_at: u64,
}

/// 全量写入上传台账：按 id upsert，并删掉不在列表里的旧行。
///
/// 为什么是全量：上传队列的写入模式本来就是"读全量→改→写回"，
/// 条目数在千级，一次 upsert 千行对 SQLite 来说是毫秒级，
/// 换来的是**只有一个真相**（不用再维护 JSON 文件的一致性）。
pub fn replace_upload_jobs(conn: &Connection, rows: &[UploadJobRow]) -> Result<()> {
    let now = now_ms();
    let transaction = conn.unchecked_transaction()?;
    {
        let mut statement = transaction.prepare(
            "INSERT INTO jobs (job_type, entity_id, status, payload_json, retry_count, error, created_at, updated_at)
             VALUES ('upload', ?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(job_type, entity_id) DO UPDATE SET
                status = excluded.status,
                payload_json = excluded.payload_json,
                retry_count = excluded.retry_count,
                error = excluded.error,
                updated_at = excluded.updated_at",
        )?;
        for row in rows {
            statement.execute(params![
                row.id,
                row.status,
                row.payload_json,
                row.retry_count,
                row.error,
                row.created_at as i64,
                now
            ])?;
        }
    }
    // 删掉已经不在队列里的行（例如用户清空了队列）。
    let keep: std::collections::HashSet<&str> = rows.iter().map(|row| row.id.as_str()).collect();
    let existing: Vec<String> = {
        let mut statement =
            transaction.prepare("SELECT entity_id FROM jobs WHERE job_type = 'upload'")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.filter_map(Result::ok).collect()
    };
    for id in existing {
        if !keep.contains(id.as_str()) {
            transaction.execute(
                "DELETE FROM jobs WHERE job_type = 'upload' AND entity_id = ?1",
                params![id],
            )?;
        }
    }
    transaction.commit()?;
    Ok(())
}

/// 读上传台账（按加入时间排序）。
pub fn list_upload_jobs(conn: &Connection) -> Result<Vec<UploadJobRow>> {
    let mut statement = conn.prepare(
        "SELECT entity_id, payload_json, status, retry_count, error, created_at
         FROM jobs WHERE job_type = 'upload' ORDER BY created_at ASC, id ASC",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(UploadJobRow {
            id: row.get(0)?,
            payload_json: row.get(1)?,
            status: row.get(2)?,
            retry_count: row.get(3)?,
            error: row.get(4)?,
            created_at: row.get::<_, i64>(5)?.max(0) as u64,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 批量取作品标题：`work_id -> title`。
///
/// # 为什么要它（2026-10-16，用户报"光写一个第9卷，谁认识这是啥"）
///
/// 上传列表原来只显示**文件名**（`QueueEntry.name`），而队列条目的
/// `payload_json` 里**根本没存作品名** —— 只有 `work_id`。
/// 结果界面上一行字就是：
///
/// ```text
///   chapter-9.000.cbz   第 1 卷   186 MB   待上传
/// ```
///
/// 用户原话：
/// > 你把这个名目写清楚了，你光写一个第9卷，这谁知道是什么玩意啊？
///
/// 所以队列读出来之后，拿这里的映射把作品名补上，界面就能显示
/// 「女仆教育 · 第 9 话 · 186 MB」。
///
/// 一次查完（一条 `IN (...)`），不要每条 entry 查一次 —— 队列有 1000+ 条。
pub fn work_titles_by_id(
    conn: &Connection,
    work_ids: &[i64],
) -> Result<std::collections::HashMap<i64, String>> {
    let mut out = std::collections::HashMap::new();
    if work_ids.is_empty() {
        return Ok(out);
    }
    // 去重：队列里同一个作品会有几十条
    let mut unique: Vec<i64> = work_ids.to_vec();
    unique.sort_unstable();
    unique.dedup();

    // SQLite 默认的变量上限是 999，分批查免得撞上（队列可能有上千个不同作品）
    for chunk in unique.chunks(500) {
        let placeholders = std::iter::repeat("?")
            .take(chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("SELECT id, title FROM works WHERE id IN ({placeholders})");
        let mut statement = conn.prepare(&sql)?;
        let rows = statement.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, title) = row?;
            out.insert(id, title);
        }
    }
    Ok(out)
}

/// 按状态统计上传台账（状态面板用）。
pub fn upload_job_status_counts(conn: &Connection) -> Result<Vec<(String, i64)>> {
    let mut statement = conn.prepare(
        "SELECT status, COUNT(*) FROM jobs WHERE job_type = 'upload' GROUP BY status ORDER BY 2 DESC",
    )?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 台账里最新一条错误（状态面板直接显示，不用再翻日志）。
pub fn last_upload_error(conn: &Connection) -> Result<Option<String>> {
    let text = conn
        .query_row(
            "SELECT error FROM jobs WHERE job_type = 'upload' AND error IS NOT NULL
             ORDER BY updated_at DESC LIMIT 1",
            [],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    Ok(text)
}

/// 记下封面的"原始在线地址"，供以后重试下载用（界面不再用它显示）。
pub fn set_work_cover_source(conn: &Connection, work_id: i64, url: &str) -> Result<()> {
    let existing_text = get_work_metadata_json(conn, work_id)?;
    let mut existing: Value = existing_text
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_else(|| json!({}));
    if let Some(object) = existing.as_object_mut() {
        object.insert(
            "cover_source_url".to_string(),
            Value::String(url.to_string()),
        );
    }
    conn.execute(
        "UPDATE works SET metadata_json = ?2, updated_at = ?3 WHERE id = ?1",
        params![work_id, existing.to_string(), now_ms()],
    )?;
    Ok(())
}

/// 作品当前的本地封面路径（没有就返回 None）。
pub fn work_local_cover(conn: &Connection, work_id: i64) -> Result<Option<String>> {
    let path = conn
        .query_row(
            "SELECT cover_path FROM works WHERE id = ?1",
            params![work_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten()
        .filter(|value| !value.trim().is_empty());
    Ok(path)
}

pub fn upsert_volume_metadata(
    conn: &Connection,
    work_id: i64,
    volumes: &[crate::metadata::VolumeMetadata],
) -> Result<usize> {
    let now = now_ms();
    let transaction = conn.unchecked_transaction()?;
    let mut count = 0usize;
    // P08-2 / META-12：调用方只在成功拉到完整列表后才写；先替换旧集合，避免换源/卷数
    // 变少后旧 volume_metadata 残留成幽灵缺卷。空列表保留旧数据（防止临时失败清空）。
    if !volumes.is_empty() {
        transaction.execute(
            "DELETE FROM volume_metadata WHERE work_id = ?1",
            params![work_id],
        )?;
    }
    for volume in volumes {
        let metadata_json = serde_json::to_string(volume)?;
        transaction.execute(
            "INSERT INTO volume_metadata(
                 work_id, volume_no, title, cover_url, provider, provider_id, metadata_json, fetched_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(work_id, volume_no) DO UPDATE SET
                 title = excluded.title,
                 cover_url = excluded.cover_url,
                 provider = excluded.provider,
                 provider_id = excluded.provider_id,
                 metadata_json = excluded.metadata_json,
                 fetched_at = excluded.fetched_at",
            params![
                work_id,
                volume.volume_no,
                volume.title,
                volume.cover_url,
                volume.provider,
                volume.provider_id,
                metadata_json,
                now
            ],
        )?;

        // 如果本地已经导入了对应卷，同步更新卷标题和元数据。
        transaction.execute(
            "UPDATE volumes
             SET title = COALESCE(?3, title),
                 metadata_json = ?4,
                 updated_at = ?5
             WHERE work_id = ?1 AND volume_no = ?2",
            params![
                work_id,
                volume.volume_no,
                volume.title,
                metadata_json,
                now
            ],
        )?;
        count += 1;
    }
    transaction.commit()?;
    Ok(count)
}

// ---------------------------------------------------------------------------
// 卷 ↔ 话映射与重分卷
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct PlannedChapter {
    pub chapter_no: f64,
    pub title: Option<String>,
    pub present: bool,
    pub page_count: usize,
    #[serde(default)]
    pub cover_path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlannedVolume {
    pub volume_no: i64,
    pub title: Option<String>,
    pub cover_url: Option<String>,
    #[serde(default)]
    pub cover_path: Option<String>,
    pub completeness: String,
    pub page_count: usize,
    pub present_chapter_count: usize,
    pub expected_chapter_count: usize,
    pub chapters: Vec<PlannedChapter>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkVolumePlan {
    pub work_id: i64,
    pub total_volumes: Option<i64>,
    pub complete_volume_count: usize,
    pub present_volume_count: usize,
    pub volumes: Vec<PlannedVolume>,
    pub unassigned_chapters: Vec<PlannedChapter>,
}

#[derive(Debug, Clone)]
struct WorkPage {
    current_volume_no: i64,
    /// 页面来自哪个资产行（写 page_index 时带上，卷迁移按资产精确回写）。
    asset_id: Option<i64>,
    file_name: String,
    data_offset: i64,
    compressed_size: i64,
    uncompressed_size: i64,
    compression_method: i64,
    crc32: i64,
    chapter_no: Option<f64>,
    chapter_title: Option<String>,
}

struct InternalVolumePlan {
    plan: WorkVolumePlan,
    volume_pages: BTreeMap<i64, Vec<WorkPage>>,
}

fn chapter_key(chapter_no: f64) -> String {
    format!("{chapter_no:.3}")
}

fn parent_folder(file_name: &str) -> String {
    file_name
        .rsplit_once('/')
        .map(|(folder, _)| folder.to_string())
        .unwrap_or_default()
}

fn next_unassigned_volume(
    max_mapped_volume: Option<i64>,
    total_volumes: Option<i64>,
) -> i64 {
    let next = max_mapped_volume.unwrap_or(0) + 1;
    match total_volumes {
        Some(total) if next > total => 0,
        _ => next,
    }
}

/// 取一部作品的**全部页面**，按卷号排序。
///
/// # ⭐ 数据来源是 `assets`，不是 `page_index`（重要修复，2026-10-16）
///
/// ## 原来的写法有什么致命问题
///
/// 第一版是 `SELECT ... FROM page_index p JOIN volumes v` —— **只从索引表读**。
/// 而调用方 [`apply_work_volumes`] 自己会先 `DELETE FROM page_index` 再写回，
/// 于是形成**自己在抄自己**的循环：
///
/// ```text
/// apply_work_volumes()
///   ├─ load_work_pages()  ← 从 page_index 读
///   ├─ DELETE FROM page_index
///   └─ 按刚读到的东西重新写回 page_index
/// ```
///
/// **索引一旦不完整，重建永远恢复不出丢失的部分** —— 因为它根本不知道丢过什么。
///
/// ## 实测事故（用户报的"前面 8 节都没了"）
///
/// 用户给《女仆教育》导入第 9 话后，界面里原来 8 话全不见了。
/// 排查发现：9 个内容文件一条没丢，但 `page_index` 只剩第 9 话的 31 页，
/// `volumes` 只剩 1 条。而 `apply_work_volumes` 重建时只读到那 31 页，
/// 于是"重建"出来还是 31 页 —— **233 页的旧索引永远回不来**。
///
/// ## 现在的写法
///
/// 从 `assets` 读：每个资产的 `asset_path` 就是一个完整 cbz，
/// 解析它就能拿回 `file_name` / `data_offset` / `crc32` 等全部页面信息。
/// 实测（`examples/check_asset_pages.py`）assets 的 `page_count` 与文件里
/// 真实页数**完全一致**（31/29/26/26/30/31/28/32/31），所以它是可信来源。
///
/// `page_index` 只作为**退路**：资产文件已不在磁盘上时，用索引里存的信息兜底
/// （索引里也有一份 offset/crc32，虽然可能不全，但总比没有好）。
fn load_work_pages(conn: &Connection, work_id: i64) -> Result<Vec<WorkPage>> {
    // ── 主路径：从 assets 解析 ────────────────────────────────────────────
    let mut statement = conn.prepare(
        "SELECT id, volume_no, chapter_no, chapter_title, asset_path, page_count
         FROM assets
         WHERE work_id = ?1
           AND deleted_at IS NULL
           AND status != 'superseded'
           AND asset_path IS NOT NULL AND asset_path != ''
         -- 同 4401：阅读顺序按话号，按卷排会让补中间话永远排到末尾。
         ORDER BY COALESCE(chapter_no, volume_no), volume_no, chapter_no",
    )?;
    let asset_rows: Vec<(i64, i64, Option<f64>, Option<String>, String, i64)> = statement
        .query_map(params![work_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?
        .filter_map(Result::ok)
        .collect();

    let mut pages: Vec<WorkPage> = Vec::new();
    let mut failed_assets = 0usize;
    for (asset_id, volume_no, chapter_no, chapter_title, asset_path, expected_pages) in &asset_rows {
        let path = std::path::Path::new(asset_path);
        if !path.exists() {
            failed_assets += 1;
            continue;
        }
        // `parse_cbz_volume_groups` 会按内部目录结构分组；
        // 这里只要**扁平的全部页面**，所以把各组合并起来。
        let groups = match parse_cbz_volume_groups(path) {
            Ok(groups) => groups,
            Err(error) => {
                eprintln!("wenman: 解析资产 {asset_path} 失败（回退索引）：{error:#}");
                failed_assets += 1;
                continue;
            }
        };
        let mut parsed = 0usize;
        for (_, group_pages) in groups {
            for page in group_pages {
                parsed += 1;
                pages.push(WorkPage {
                    current_volume_no: *volume_no,
                    asset_id: Some(*asset_id),
                    file_name: page.file_name,
                    data_offset: page.data_offset,
                    compressed_size: page.compressed_size,
                    uncompressed_size: page.uncompressed_size,
                    compression_method: page.compression_method,
                    crc32: page.crc32,
                    chapter_no: *chapter_no,
                    chapter_title: chapter_title.clone(),
                });
            }
        }
        // 解析出来的页数和库里记的不一致 → 记一笔（不影响流程，但方便排查）
        if *expected_pages > 0 && parsed as i64 != *expected_pages {
            eprintln!(
                "wenman: 资产 {asset_path} 解析出 {parsed} 页，库里记 {expected_pages} 页"
            );
        }
    }

    if failed_assets == 0 && !pages.is_empty() {
        return Ok(pages);
    }

    // ── 退路：资产文件不可读时，用 page_index 里存的信息兜底 ──────────────
    //
    // 只有"部分资产读不出来"或"一个资产都没读到"时才走这里。
    // 注意：这条路**不会**覆盖主路径已经解析出来的页面，
    // 只在主路径完全空的时候启用 —— 避免两边的卷号不一致互相污染。
    if !pages.is_empty() {
        // 部分成功：把解析失败的那些资产用索引里的记录补上
        let mut fallback = load_pages_from_index(conn, work_id)?;
        // 去掉页数能对上的资产（主路径已经解析过了），避免重复
        let parsed_volumes: std::collections::HashSet<i64> =
            pages.iter().map(|page| page.current_volume_no).collect();
        fallback.retain(|page| !parsed_volumes.contains(&page.current_volume_no));
        pages.extend(fallback);
        return Ok(pages);
    }

    load_pages_from_index(conn, work_id)
}

/// 从 `page_index` 读页面 —— **退路**，只在资产文件不可读时用。
fn load_pages_from_index(conn: &Connection, work_id: i64) -> Result<Vec<WorkPage>> {
    let mut statement = conn.prepare(
        "SELECT v.volume_no,
                p.asset_id,
                p.file_name,
                p.data_offset,
                p.compressed_size,
                p.uncompressed_size,
                p.compression_method,
                p.crc32,
                p.chapter_no,
                p.chapter_title
         FROM page_index p
         JOIN volumes v ON v.id = p.volume_id
         WHERE v.work_id = ?1
         -- 页面顺序同样以话号为准（整卷型退回卷槽位）。见 docs/漫画更新管线.md §4.1 I2。
         ORDER BY COALESCE(p.chapter_no, v.volume_no), v.volume_no, p.page_no",
    )?;
    let rows = statement.query_map(params![work_id], |row| {
        Ok(WorkPage {
            current_volume_no: row.get(0)?,
            asset_id: row.get(1)?,
            file_name: row.get(2)?,
            data_offset: row.get(3)?,
            compressed_size: row.get(4)?,
            uncompressed_size: row.get(5)?,
            compression_method: row.get(6)?,
            crc32: row.get(7)?,
            chapter_no: row.get(8)?,
            chapter_title: row.get(9)?,
        })
    })?;
    let mut pages = Vec::new();
    for row in rows {
        pages.push(row?);
    }
    Ok(pages)
}

fn load_volume_metadata_map(
    conn: &Connection,
    work_id: i64,
) -> Result<BTreeMap<i64, (Option<String>, Option<String>)>> {
    let mut statement = conn.prepare(
        "SELECT volume_no, title, cover_url FROM volume_metadata WHERE work_id = ?1",
    )?;
    let rows = statement.query_map(params![work_id], |row| {
        Ok((row.get::<_, i64>(0)?, row.get(1)?, row.get(2)?))
    })?;
    let mut map = BTreeMap::new();
    for row in rows {
        let (volume_no, title, cover_url) = row?;
        map.insert(volume_no, (title, cover_url));
    }
    Ok(map)
}

fn load_chapter_cover_maps(
    conn: &Connection,
    work_id: i64,
) -> Result<(HashMap<String, String>, HashMap<String, String>)> {
    let mut by_volume = HashMap::new();
    let mut by_chapter = HashMap::new();

    // ① 正式来源：`chapter_covers`（导入时从该话第一页生成，也可能被同步/人工替换过）
    let mut statement = conn.prepare(
        "SELECT volume_no, chapter_key, cover_path FROM chapter_covers WHERE work_id = ?1",
    )?;
    let rows = statement.query_map(params![work_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (volume_no, chapter_key, cover_path) = row?;
        by_volume.insert(format!("{volume_no}:{chapter_key}"), cover_path.clone());
        by_chapter.entry(chapter_key).or_insert(cover_path);
    }

    /*
     * ② 回落来源：`assets.cover_path`。
     *
     * # 为什么必须有不依赖 `chapter_covers` 的兜底（2026-10-28 用户报的）
     *
     * 用户看到的是：
     * > 为什么我选择了海贼王之后，章节封面全变成一样的了，我觉的找不到就
     * > 默认是第一页当封面，别全一样的
     *
     * 现场：`covers/220/chapter-1.000.jpg` … `chapter-80.000.jpg`
     * **80 个文件、80 种不同内容**（用户侧我逐个算过 sha256），
     * 但界面上 80 张卡片一模一样。
     *
     * 原因不是取不到图，而是**这张表被清空了**：当时为了回滚一次错误的元数据，
     * 我删掉了 `chapter_covers` 里的 80 行（这张表没有 `deleted_at`，只能真删）。
     * 于是 `get_work_detail` 给每一话返回 `cover_path: null`，前端只好用
     * `fallbackLocalPath`（= 作品封面）兜底 —— 80 张自然全一样。
     *
     * ## 教训
     *
     * 「同一份信息存了两个地方（`chapter_covers` 与 `assets.cover_path`），
     * 而读取只认其中一个」—— 那另一个就是定时炸弹：删/重建任何一处，
     * 界面就整片变灰，而且**看起来像是渲染坏了**，很难联想到是数据表被清。
     *
     * 所以这里把 `assets.cover_path` 作为**同级回落**：
     *   · `chapter_covers` 有记录 → 用它（它可能被替换成更好的封面）
     *   · 没有 → 用 `assets.cover_path`（导入时从该话第一页生成，且每条不同）
     *   · 两个都没有 → 保持 `None`，前端才走作品封面兜底
     *
     * 这正好实现了用户的诉求：**"找不到就默认是第一页当封面，别全一样的"**。
     */
    let mut fallback = conn.prepare(
        "SELECT volume_no, chapter_no, cover_path FROM assets
         WHERE work_id = ?1
           AND deleted_at IS NULL
           AND chapter_no IS NOT NULL
           AND cover_path IS NOT NULL
           AND cover_path != ''",
    )?;
    let rows = fallback.query_map(params![work_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, f64>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (volume_no, chapter_no, cover_path) = row?;
        let key = chapter_key(chapter_no);
        by_volume
            .entry(format!("{volume_no}:{key}"))
            .or_insert_with(|| cover_path.clone());
        by_chapter.entry(key).or_insert(cover_path);
    }

    Ok((by_volume, by_chapter))
}

fn chapter_cover_for(
    volume_no: i64,
    chapter_no: f64,
    by_volume: &HashMap<String, String>,
    by_chapter: &HashMap<String, String>,
) -> Option<String> {
    let key = chapter_key(chapter_no);
    by_volume
        .get(&format!("{volume_no}:{key}"))
        .cloned()
        .or_else(|| by_chapter.get(&key).cloned())
}

fn dedupe_volume_pages(pages: Vec<WorkPage>) -> Vec<WorkPage> {
    let mut by_chapter: BTreeMap<String, Vec<WorkPage>> = BTreeMap::new();
    let mut without_chapter = Vec::new();
    for page in pages {
        match page.chapter_no {
            Some(chapter_no) => {
                by_chapter
                    .entry(chapter_key(chapter_no))
                    .or_default()
                    .push(page);
            }
            None => without_chapter.push(page),
        }
    }

    let mut result = without_chapter;
    for (_, chapter_pages) in by_chapter {
        let mut by_folder: HashMap<String, Vec<WorkPage>> = HashMap::new();
        for page in chapter_pages {
            by_folder
                .entry(parent_folder(&page.file_name))
                .or_default()
                .push(page);
        }
        if by_folder.len() <= 1 {
            for (_, mut group) in by_folder {
                result.append(&mut group);
            }
            continue;
        }
        // 同一话出现多次（常见于不同来源/重复文件夹），保留页数最多的那一组。
        let mut best: Option<Vec<WorkPage>> = None;
        for (_, mut group) in by_folder {
            match &best {
                Some(existing) if existing.len() >= group.len() => {}
                _ => best = Some(std::mem::take(&mut group)),
            }
        }
        if let Some(mut group) = best {
            result.append(&mut group);
        }
    }

    result.sort_by(|a, b| match (a.chapter_no, b.chapter_no) {
        (Some(a_no), Some(b_no)) => a_no
            .partial_cmp(&b_no)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| natord::compare(&a.file_name, &b.file_name)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => natord::compare(&a.file_name, &b.file_name),
    });
    result
}

fn plan_work_volumes_internal(conn: &Connection, work_id: i64) -> Result<InternalVolumePlan> {
    let pages = load_work_pages(conn, work_id)?;
    let mappings = load_volume_chapter_map(conn, work_id)?;
    let metadata = load_volume_metadata_map(conn, work_id)?;
    let (covers_by_volume, covers_by_chapter) = load_chapter_cover_maps(conn, work_id)?;

    let mut mapping_by_chapter: HashMap<String, &crate::volume_map::ChapterMapping> =
        HashMap::new();
    let mut mapping_by_volume: BTreeMap<i64, Vec<&crate::volume_map::ChapterMapping>> =
        BTreeMap::new();
    for mapping in &mappings {
        mapping_by_chapter.insert(chapter_key(mapping.chapter_no), mapping);
        if let Some(volume_no) = mapping.volume_no {
            mapping_by_volume.entry(volume_no).or_default().push(mapping);
        }
    }
    for chapters in mapping_by_volume.values_mut() {
        chapters.sort_by(|a, b| {
            a.chapter_no
                .partial_cmp(&b.chapter_no)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }

    let max_mapped_volume = mapping_by_volume.keys().next_back().copied();
    // P08-2 / META-12：详情/书库/index 共用同一口径：在线卷元数据、章节映射、本地卷
    // 三者的最大卷号，不再各算各的（local volume 也不能被忽略）。
    let total_volumes = work_total_volumes(conn, work_id)?;

    let mut assigned: BTreeMap<i64, Vec<WorkPage>> = BTreeMap::new();
    let mut unassigned: Vec<WorkPage> = Vec::new();
    for mut page in pages {
        page.chapter_no = page
            .chapter_no
            .or_else(|| crate::volume_map::detect_chapter_number(&page.file_name));
        page.chapter_title = page
            .chapter_title
            .clone()
            .or_else(|| crate::volume_map::detect_chapter_title(&page.file_name));

        let volume_no = match page.chapter_no {
            Some(chapter_no) => {
                if let Some(mapping) = mapping_by_chapter.get(&chapter_key(chapter_no)) {
                    mapping.volume_no.unwrap_or_else(|| {
                        next_unassigned_volume(max_mapped_volume, total_volumes)
                    })
                } else {
                    // 映射里没有这一话（缺号或比映射更新）：**优先保留资产自己的卷号**，
                    // 不要落 0 —— 落 0 会让页从 volumes/page_index 消失、界面不可达（META-04）。
                    // 资产本身没有卷号时才排到下一个工具卷/未归卷桶。
                    if page.current_volume_no > 0 {
                        page.current_volume_no
                    } else {
                        next_unassigned_volume(max_mapped_volume, total_volumes)
                    }
                }
            }
            None => page.current_volume_no,
        };

        if volume_no > 0 {
            assigned.entry(volume_no).or_default().push(page);
        } else {
            unassigned.push(page);
        }
    }

    let mut volume_pages = BTreeMap::new();
    let mut volumes = Vec::new();
    for (volume_no, pages) in assigned {
        let pages = dedupe_volume_pages(pages);
        let mut chapter_map: BTreeMap<String, PlannedChapter> = BTreeMap::new();
        if let Some(expected) = mapping_by_volume.get(&volume_no) {
            for mapping in expected {
                let key = chapter_key(mapping.chapter_no);
                let cover_path = chapter_cover_for(
                    volume_no,
                    mapping.chapter_no,
                    &covers_by_volume,
                    &covers_by_chapter,
                );
                chapter_map.insert(
                    key,
                    PlannedChapter {
                        chapter_no: mapping.chapter_no,
                        title: mapping.title.clone(),
                        present: false,
                        page_count: 0,
                        cover_path,
                    },
                );
            }
        }
        for page in &pages {
            if let Some(chapter_no) = page.chapter_no {
                let key = chapter_key(chapter_no);
                let cover_path = chapter_cover_for(
                    volume_no,
                    chapter_no,
                    &covers_by_volume,
                    &covers_by_chapter,
                );
                let entry = chapter_map.entry(key).or_insert(PlannedChapter {
                    chapter_no,
                    title: page.chapter_title.clone(),
                    present: false,
                    page_count: 0,
                    cover_path: cover_path.clone(),
                });
                entry.present = true;
                entry.page_count += 1;
                if entry.title.is_none() {
                    entry.title = page.chapter_title.clone();
                }
                if entry.cover_path.is_none() {
                    entry.cover_path = cover_path;
                }
            }
        }
        // P08-2 / META-12：整卷资产（页无 chapter_no）覆盖本卷时，映射里的预期话
        // 应视为已具备本地内容，不能显示成「已导入 0 话」。
        let expected_here = mapping_by_volume
            .get(&volume_no)
            .map(Vec::len)
            .unwrap_or(0);
        if expected_here > 0
            && !pages.is_empty()
            && pages.iter().all(|page| page.chapter_no.is_none())
        {
            let per_chapter = ((pages.len() + expected_here - 1) / expected_here).max(1);
            for chapter in chapter_map.values_mut() {
                chapter.present = true;
                chapter.page_count = per_chapter;
            }
        }
        let mut chapters: Vec<PlannedChapter> = chapter_map.into_values().collect();
        // chapter_key 是 "1.000" 这种字符串，BTreeMap 会按字典序排出
        // 1、10、11、2……，这里按话号数字重新排序。
        chapters.sort_by(|a, b| {
            a.chapter_no
                .partial_cmp(&b.chapter_no)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let volume_cover_path = chapters.iter().find_map(|chapter| chapter.cover_path.clone());
        let present_chapter_count = chapters.iter().filter(|chapter| chapter.present).count();
        let expected_chapter_count = mapping_by_volume
            .get(&volume_no)
            .map(Vec::len)
            .unwrap_or(0);
        let has_local_chapters = chapters.iter().any(|chapter| chapter.present);
        let completeness = if expected_chapter_count > 0 && has_local_chapters {
            if present_chapter_count >= expected_chapter_count {
                "complete"
            } else {
                "partial"
            }
        } else if expected_chapter_count > 0 && !has_local_chapters {
            // 没有话号标记的单行本：页数达到一本正常单行本规模就按完整算。
            if pages.len() >= 150 {
                "complete"
            } else {
                "partial"
            }
        } else if pages.len() >= 150 {
            "complete"
        } else if has_local_chapters {
            "partial"
        } else {
            "unknown"
        };
        let (title, cover_url) = metadata.get(&volume_no).cloned().unwrap_or((None, None));
        volumes.push(PlannedVolume {
            volume_no,
            title,
            cover_url,
            cover_path: volume_cover_path,
            completeness: completeness.to_string(),
            page_count: pages.len(),
            present_chapter_count,
            expected_chapter_count,
            chapters,
        });
        volume_pages.insert(volume_no, pages);
    }

    let mut unassigned_chapters: BTreeMap<String, PlannedChapter> = BTreeMap::new();
    for page in &unassigned {
        if let Some(chapter_no) = page.chapter_no {
            let key = chapter_key(chapter_no);
            let entry = unassigned_chapters
                .entry(key.clone())
                .or_insert(PlannedChapter {
                    chapter_no,
                    title: page.chapter_title.clone(),
                    present: true,
                    page_count: 0,
                    cover_path: covers_by_chapter.get(&key).cloned(),
                });
            entry.page_count += 1;
            if entry.title.is_none() {
                entry.title = page.chapter_title.clone();
            }
        }
    }

    // 在线有、本地没有的卷也放进计划，详情页可以直接显示“缺失”。
    if let Some(total) = total_volumes {
        for volume_no in 1..=total {
            if volume_pages.contains_key(&volume_no) {
                continue;
            }
            let expected = mapping_by_volume
                .get(&volume_no)
                .cloned()
                .unwrap_or_default();
            let chapters: Vec<PlannedChapter> = expected
                .iter()
                .map(|mapping| PlannedChapter {
                    chapter_no: mapping.chapter_no,
                    title: mapping.title.clone(),
                    present: false,
                    page_count: 0,
                    cover_path: chapter_cover_for(
                        volume_no,
                        mapping.chapter_no,
                        &covers_by_volume,
                        &covers_by_chapter,
                    ),
                })
                .collect();
            let (title, cover_url) = metadata.get(&volume_no).cloned().unwrap_or((None, None));
            volumes.push(PlannedVolume {
                volume_no,
                title,
                cover_url,
                cover_path: chapters.iter().find_map(|chapter| chapter.cover_path.clone()),
                completeness: "missing".to_string(),
                page_count: 0,
                present_chapter_count: 0,
                expected_chapter_count: chapters.len(),
                chapters,
            });
        }
    }
    volumes.sort_by_key(|volume| volume.volume_no);

    let complete_volume_count = volumes
        .iter()
        .filter(|volume| volume.completeness == "complete")
        .count();
    let present_volume_count = volumes
        .iter()
        .filter(|volume| volume.completeness != "missing")
        .count();
    let plan = WorkVolumePlan {
        work_id,
        total_volumes,
        complete_volume_count,
        present_volume_count,
        volumes,
        unassigned_chapters: unassigned_chapters.into_values().collect(),
    };
    Ok(InternalVolumePlan {
        plan,
        volume_pages,
    })
}

pub fn plan_work_volumes(conn: &Connection, work_id: i64) -> Result<WorkVolumePlan> {
    Ok(plan_work_volumes_internal(conn, work_id)?.plan)
}

/// 作品预期总卷数：在线 volume_metadata / chapter_map / 本地 volumes 的最大卷号。
pub fn work_total_volumes(conn: &Connection, work_id: i64) -> Result<Option<i64>> {
    let total: Option<i64> = conn.query_row(
        "SELECT MAX(v) FROM (
             SELECT MAX(volume_no) AS v FROM volume_metadata WHERE work_id = ?1
             UNION ALL
             SELECT MAX(volume_no) AS v FROM volume_chapter_map WHERE work_id = ?1
             UNION ALL
             SELECT MAX(volume_no) AS v FROM volumes WHERE work_id = ?1 AND deleted_at IS NULL
         ) WHERE v > 0",
        params![work_id],
        |row| row.get(0),
    )?;
    Ok(total)
}

/// 本作品当前活跃的章节资产话号（去重）。用于判断远端卷话映射是否与本地话号重叠。
pub fn active_chapter_numbers(conn: &Connection, work_id: i64) -> Result<Vec<f64>> {
    let mut statement = conn.prepare(
        "SELECT DISTINCT chapter_no FROM assets
         WHERE work_id = ?1
           AND deleted_at IS NULL
           AND status != 'superseded'
           AND chapter_no IS NOT NULL
         ORDER BY chapter_no",
    )?;
    let rows = statement.query_map(params![work_id], |row| row.get::<_, f64>(0))?;
    Ok(rows.filter_map(Result::ok).collect())
}

pub fn apply_work_volumes(conn: &Connection, work_id: i64) -> Result<WorkVolumePlan> {
    let internal = plan_work_volumes_internal(conn, work_id)?;
    let mut plan = internal.plan.clone();
    let mut volume_pages = internal.volume_pages.clone();

    // 卷号以**资产表**为准（资产是导入时从文件名认出来的第一手信息）。
    //
    // 为什么需要这一步：排卷读的 page_index 其实是从"上一版卷表"派生的，
    // 等于自己在抄自己 —— 一旦卷号漂了（实测「A Wolf Warning 第3卷」被排成卷 1），
    // 资产表还写着 3，阅读器按 (work_id, volume_no) 查就永远找不到，
    // 报"没有找到本地可读资产"。
    // 单一资产的作品：只有一个卷、一个资产，直接把卷号对齐到资产。
    let single_asset_volume: Option<i64> = {
        let mut statement = conn.prepare(
            "SELECT volume_no FROM assets
             WHERE work_id = ?1 AND deleted_at IS NULL AND status != 'superseded'
               AND asset_path IS NOT NULL AND asset_path != ''",
        )?;
        let rows = statement.query_map(params![work_id], |row| row.get::<_, i64>(0))?;
        let numbers: Vec<i64> = rows.filter_map(Result::ok).filter(|value| *value > 0).collect();
        if numbers.len() == 1 {
            Some(numbers[0])
        } else {
            None
        }
    };
    if let (Some(asset_volume_no), 1) = (single_asset_volume, plan.volumes.len()) {
        let planned = plan.volumes[0].volume_no;
        if planned != asset_volume_no {
            eprintln!(
                "wenman: 作品 {work_id} 卷号以资产为准：{planned} → {asset_volume_no}"
            );
            plan.volumes[0].volume_no = asset_volume_no;
            if let Some(pages) = volume_pages.remove(&planned) {
                volume_pages.insert(asset_volume_no, pages);
            }
        }
    }
    let now = now_ms();
    let transaction = conn.unchecked_transaction()?;
    transaction.execute(
        "DELETE FROM page_index
         WHERE volume_id IN (SELECT id FROM volumes WHERE work_id = ?1)",
        params![work_id],
    )?;
    transaction.execute("DELETE FROM volumes WHERE work_id = ?1", params![work_id])?;

    for volume in &plan.volumes {
        if volume.completeness == "missing" {
            continue;
        }
        transaction.execute(
            "INSERT INTO volumes(
                 work_id, volume_no, title, page_count, completeness,
                 chapter_count, expected_chapter_count, created_at, updated_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
            params![
                work_id,
                volume.volume_no,
                volume.title,
                volume.page_count as i64,
                volume.completeness,
                volume.present_chapter_count as i64,
                volume.expected_chapter_count as i64,
                now
            ],
        )?;
        let volume_id = transaction.last_insert_rowid();
        let pages = volume_pages
            .get(&volume.volume_no)
            .cloned()
            .unwrap_or_default();
        for (index, page) in pages.iter().enumerate() {
            transaction.execute(
            "INSERT INTO page_index(
                     volume_id, page_no, file_name, data_offset, compressed_size,
                     uncompressed_size, compression_method, crc32, chapter_no, chapter_title,
                     asset_id
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    volume_id,
                    (index + 1) as i64,
                    page.file_name,
                    page.data_offset,
                    page.compressed_size,
                    page.uncompressed_size,
                    page.compression_method,
                    page.crc32,
                    page.chapter_no,
                    page.chapter_title,
                    page.asset_id,
                ],
            )?;
        }
    }

    // META-01 / MREAD-02：`assets.volume_no` 是卷归属的权威存储。
    // 映射重排后必须把章节资产的卷号同步到 plan 的卷，否则 get_unit_asset、
    // 同步索引的 chapters/卷区间/封面键都会与 volumes 表错位。
    transaction.execute(
        "UPDATE assets
         SET volume_no = COALESCE(
                 (
                     SELECT v.volume_no
                     FROM page_index p
                     JOIN volumes v ON v.id = p.volume_id
                     WHERE v.work_id = ?1
                       AND p.asset_id = assets.id
                     ORDER BY v.volume_no
                     LIMIT 1
                 ),
                 (
                     SELECT v.volume_no
                     FROM page_index p
                     JOIN volumes v ON v.id = p.volume_id
                     WHERE v.work_id = ?1
                       AND assets.chapter_no IS NOT NULL
                       AND p.chapter_no IS NOT NULL
                       AND ABS(p.chapter_no - assets.chapter_no) < 0.0005
                     ORDER BY v.volume_no
                     LIMIT 1
                 )
             ),
             updated_at = ?2
         WHERE work_id = ?1
           AND deleted_at IS NULL
           AND status != 'superseded'
           AND chapter_no IS NOT NULL
           AND EXISTS (
                 SELECT 1
                 FROM page_index p
                 JOIN volumes v ON v.id = p.volume_id
                 WHERE v.work_id = ?1
                   AND (
                         p.asset_id = assets.id
                         OR (
                             assets.chapter_no IS NOT NULL
                             AND p.chapter_no IS NOT NULL
                             AND ABS(p.chapter_no - assets.chapter_no) < 0.0005
                         )
                   )
             )",
        params![work_id, now],
    )?;

    transaction.commit()?;
    Ok(plan)
}

pub fn upsert_volume_chapter_map(
    conn: &Connection,
    work_id: i64,
    mappings: &[crate::volume_map::ChapterMapping],
) -> Result<usize> {
    let now = now_ms();
    let transaction = conn.unchecked_transaction()?;
    transaction.execute(
        "DELETE FROM volume_chapter_map WHERE work_id = ?1",
        params![work_id],
    )?;
    let mut count = 0usize;
    for mapping in mappings {
        transaction.execute(
            "INSERT INTO volume_chapter_map(
                 work_id, volume_no, chapter_no, title, provider, provider_id, fetched_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                work_id,
                mapping.volume_no.unwrap_or(0),
                mapping.chapter_no,
                mapping.title,
                mapping.provider,
                mapping.provider_id,
                now
            ],
        )?;
        count += 1;
    }
    transaction.commit()?;
    Ok(count)
}

pub fn load_volume_chapter_map(
    conn: &Connection,
    work_id: i64,
) -> Result<Vec<crate::volume_map::ChapterMapping>> {
    let mut statement = conn.prepare(
        "SELECT volume_no, chapter_no, title, provider, provider_id
         FROM volume_chapter_map
         WHERE work_id = ?1
         ORDER BY chapter_no",
    )?;
    let rows = statement.query_map(params![work_id], |row| {
        let volume_no: i64 = row.get(0)?;
        Ok(crate::volume_map::ChapterMapping {
            volume_no: if volume_no == 0 { None } else { Some(volume_no) },
            chapter_no: row.get(1)?,
            title: row.get(2)?,
            provider: row.get(3)?,
            provider_id: row.get(4)?,
        })
    })?;
    let mut mappings = Vec::new();
    for row in rows {
        mappings.push(row?);
    }
    Ok(mappings)
}

pub fn set_work_mangadex_id(
    conn: &Connection,
    work_id: i64,
    mangadex_id: Option<&str>,
) -> Result<()> {
    conn.execute(
        "UPDATE works
         SET mangadex_id = ?2,
             chapter_mapping_updated_at = ?3,
             updated_at = ?3
         WHERE id = ?1",
        params![work_id, mangadex_id, now_ms()],
    )?;
    Ok(())
}

pub fn get_work_mangadex_id(conn: &Connection, work_id: i64) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT mangadex_id FROM works WHERE id = ?1",
            params![work_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}

pub fn get_work_metadata_json(conn: &Connection, work_id: i64) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT metadata_json FROM works WHERE id = ?1",
            params![work_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}

pub fn get_volume_metadata_count(conn: &Connection, work_id: i64) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM volume_metadata WHERE work_id = ?1",
        params![work_id],
        |row| row.get(0),
    )?)
}

pub fn get_metadata_cache(
    conn: &Connection,
    query: &str,
    provider: &str,
) -> Result<Option<(String, i64)>> {
    Ok(conn
        .query_row(
            "SELECT response_json, fetched_at
             FROM metadata_cache
             WHERE query = ?1 AND provider = ?2",
            params![query, provider],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

pub fn put_metadata_cache(
    conn: &Connection,
    query: &str,
    provider: &str,
    response_json: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO metadata_cache(query, provider, response_json, fetched_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(query, provider) DO UPDATE SET
             response_json = excluded.response_json,
             fetched_at = excluded.fetched_at",
        params![query, provider, response_json, now_ms()],
    )?;
    Ok(())
}

/// EhTagTranslation 标签中文映射，缓存 30 天。
pub fn cached_tag_translations(
    conn: &Connection,
    query: &crate::metadata::MetadataQuery,
) -> BTreeMap<String, String> {
    let cache_key = "tag_translations:ehtag:v1";
    if let Ok(Some((json, fetched_at))) = get_metadata_cache(conn, cache_key, "wenman") {
        if now_ms() - fetched_at < 30 * 24 * 60 * 60 * 1000 {
            if let Ok(translations) = serde_json::from_str(&json) {
                return translations;
            }
        }
    }

    match crate::tag_translation::fetch_ehtag_translations(query) {
        Ok(translations) => {
            if let Ok(json) = serde_json::to_string(&translations) {
                let _ = put_metadata_cache(conn, cache_key, "wenman", &json);
            }
            translations
        }
        Err(error) => {
            eprintln!("wenman: EhTagTranslation 获取失败：{error:#}");
            BTreeMap::new()
        }
    }
}

/// 带持久缓存的元数据查询：同一标题 7 天内只走一次网络。
/// 空结果只缓存 30 分钟，避免某个源临时故障导致长期误判为“没有条目”。
pub fn cached_lookup(
    conn: &Connection,
    query: &crate::metadata::MetadataQuery,
) -> Vec<crate::metadata::MetadataCandidate> {
    // key 里带打分配置版本：缓存把候选连分数一起存 7 天、命中路径直接反序列化
    // 返回**不重算分**，所以改了 metadata.rs 的打分规则后旧缓存会继续生效（真实坑）。
    // 改打分规则时同步改 metadata::MATCH_SCORING_VERSION，旧缓存自然失效。
    let cache_key = format!(
        "lookup:{}:{}:{}:adult={}:nsfw={}",
        crate::metadata::MATCH_SCORING_VERSION,
        query.category,
        crate::metadata::normalize_title(&query.title),
        query.enable_adult_stores,
        query.nsfw_hint
    );
    // force = 跳过缓存强制重查。失败的结果也会进缓存，遇到"某个渠道被拦了"
    // 的情况必须能强制刷新，否则会拿着残缺结果用满 7 天。
    if !query.force {
    if let Ok(Some((json, fetched_at))) = get_metadata_cache(conn, &cache_key, "wenman") {
        let age = now_ms() - fetched_at;
        let empty = serde_json::from_str::<Vec<crate::metadata::MetadataCandidate>>(&json)
            .map(|candidates| candidates.is_empty())
            .unwrap_or(true);
        let ttl = if empty {
            30 * 60 * 1000
        } else {
            7 * 24 * 60 * 60 * 1000
        };
        if age < ttl {
            if let Ok(candidates) = serde_json::from_str(&json) {
                return candidates;
            }
        }
    }
    }

    let mut candidates = crate::metadata::lookup(query);
    let translations = cached_tag_translations(conn, query);
    if !translations.is_empty() {
        for candidate in &mut candidates {
            candidate.genres = crate::tag_translation::translate_tags(
                &candidate.genres,
                &translations,
            );
        }
    }
    if let Ok(json) = serde_json::to_string(&candidates) {
        let _ = put_metadata_cache(conn, &cache_key, "wenman", &json);
    }
    candidates
}

pub fn get_work_basic(
    conn: &Connection,
    work_id: i64,
) -> Result<Option<(String, String, Option<String>)>> {
    Ok(conn
        .query_row(
            "SELECT title, work_type, author FROM works WHERE id = ?1 AND deleted_at IS NULL",
            params![work_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?)
}

/* ===========================================================================
   「音乐文件夹」—— 用户选定的本地目录（第 2 步：本地库）

   模型照 Poweramp 的设置页（`_apk/本地库-溯源（Poweramp 怎么管本地音乐）.md`）：
   用户选目录、每条带"启用"勾选、只扫启用中的目录；
   「重新扫描」增量扫，「完整重扫」才清空记录 —— 普通操作**不丢已移除存储上的曲目信息**。
   =========================================================================== */

/// 清掉「本地文件不见了、云端也没有」的曲目 —— **直接删记录**。
///
/// 用户的要求（原话）：「同步时发现文件不见了，即本地和云端都没有，
/// 就直接删除这首歌，不显示就完了」。
///
/// ## 两条安全边界（别删掉了不该删的）
///
/// * **只处理 `local_path` 非空的记录**：手机端的曲目是索引同步来的，
///   同步载荷里不带 `local_path`（见 `SyncAudioTrack`）→ 手机上一条都不会被删。
/// * **已上传的永远保留**：`remote_message_id` 非空就跳过 —— 本地文件搬走了，
///   云端还能听。这与 Poweramp 的"保留已移除存储上的曲目信息"并不冲突：
///   那条说的是**还有数据源**的曲目。
///
/// 顺带把因此变空的专辑删掉（`audio_works` 下一首都不剩），
/// 否则手机上会出现一张点进去空空的专辑。
///
/// 返回 `(删掉的曲目数, 删掉的专辑数)`。
pub fn purge_unavailable_audio(conn: &Connection) -> Result<(usize, usize)> {
    purge_unavailable_audio_skipping(conn, &[])
}

/// AUDIO-03：带“本轮不可达根”保护的清理。
///
/// 外置盘拔掉 / 网络盘未挂载 / 目录被暂时改名时，文件“不在”并不等于被删：
///   * `protected_roots` 下行一律跳过（调用方扫描时明确知道的不可达根）；
///   * 即使没传根，文件父目录本身不存在也视为根暂不可达，保留记录；
/// 只有“父目录可访问、文件确实不存在、且未上传”的曲目才会被清掉。
pub fn purge_unavailable_audio_skipping(
    conn: &Connection,
    protected_roots: &[String],
) -> Result<(usize, usize)> {
    let protected: Vec<std::path::PathBuf> = protected_roots
        .iter()
        .map(|root| root.trim())
        .filter(|root| !root.is_empty())
        .map(std::path::PathBuf::from)
        .collect();
    // ① 先挑候选：有 local_path、没上传
    let mut stmt = conn
        .prepare(
            "SELECT id, audio_work_id, local_path FROM audio_assets
             WHERE deleted_at IS NULL
               AND remote_message_id IS NULL
               AND local_path IS NOT NULL
               AND TRIM(local_path) != ''",
        )
        .map_err(|error| anyhow::anyhow!(error))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|error| anyhow::anyhow!(error))?;

    let mut doomed: Vec<(i64, i64)> = Vec::new();
    let mut works: std::collections::HashSet<i64> = std::collections::HashSet::new();
    for row in rows {
        let (id, work_id, path) = row.map_err(|error| anyhow::anyhow!(error))?;
        let path_obj = std::path::Path::new(&path);
        if protected.iter().any(|root| path_obj.starts_with(root)) {
            continue;
        }
        let Some(parent) = path_obj.parent() else {
            continue;
        };
        // 父目录都不可访问 = 根暂不可达（拔盘/未挂载/目录改名），不是“文件被删”。
        if !parent.is_dir() {
            continue;
        }
        // 文件真的不在 → 删
        if !path_obj.is_file() {
            doomed.push((id, work_id));
            works.insert(work_id);
        }
    }
    if doomed.is_empty() {
        return Ok((0, 0));
    }

    // ② 删曲目（硬删：用户要的是"不显示"）
    let mut deleted_tracks = 0usize;
    for (id, _) in &doomed {
        deleted_tracks += conn
            .execute("DELETE FROM audio_assets WHERE id = ?1", rusqlite::params![id])
            .map_err(|error| anyhow::anyhow!(error))?;
    }

    // ③ 顺手把变空的专辑删掉
    let mut deleted_albums = 0usize;
    for work_id in &works {
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM audio_assets WHERE audio_work_id = ?1 AND deleted_at IS NULL",
                rusqlite::params![work_id],
                |row| row.get(0),
            )
            .map_err(|error| anyhow::anyhow!(error))?;
        if left == 0 {
            deleted_albums += conn
                .execute("DELETE FROM audio_works WHERE id = ?1", rusqlite::params![work_id])
                .map_err(|error| anyhow::anyhow!(error))?;
        }
    }

    Ok((deleted_tracks, deleted_albums))
}

/// 一个被选中的音乐文件夹。
///
/// ## `selected_paths`：这一行**勾选了哪几个子目录**（目录树功能，迁移 v17）
///
/// 原版 Poweramp 在「文件夹选择」弹窗里勾的是一批**文件夹**（反汇编里那个 `TreeSet`，字段 `I`），
/// 保存时才应用。我们的树是一层一层懒加载出来的，用户可以在任意层级勾 —— 所以这里存的是
/// **相对路径的数组**（JSON 字符串，如 `["Rock","Rock/80s"]`）：
///
/// * 路径口径 = **根目录的 documentId / 磁盘路径里"根之后"的那一段**，用 `/` 分隔
///   （`primary:Music` 那一行里勾了 `Rock` → `"Rock"`，勾了再里面一层 → `"Rock/80s"`；
///   普通路径 `/sdcard/Music` 同理 → `"Rock"`）。前端树上的节点就是拿这个当 key 的
///   （见 `AudioLocalFolders.tsx`），`SafFolder.listChildren` 回的 `relPath` 也是它。
/// * **空数组 = 没勾任何子目录 = 扫整个根**（这是我们的约定：与"整棵都要"等价）。
/// * 落库的仍然是**每块存储一个根**（`path` 那一列，UNIQUE）—— 这条约束没动，
///   只是根下面多了一份"只扫这几棵子树"的选择。理由见交接文档第 4 轮「勾选怎么落库」。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct ScanFolder {
    pub id: i64,
    pub path: String,
    pub enabled: bool,
    pub added_at: i64,
    pub last_scan_at: Option<i64>,
    pub last_scan_found: Option<i64>,
    /// 勾选中的子目录相对路径（见上）。`[]` = 整个根都扫。
    pub selected_paths: Vec<String>,
}

fn migrate_v16(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS audio_scan_folders (
            id              INTEGER PRIMARY KEY AUTOINCREMENT,
            path            TEXT NOT NULL UNIQUE,
            enabled         INTEGER NOT NULL DEFAULT 1,
            added_at        INTEGER NOT NULL,
            last_scan_at    INTEGER,
            last_scan_found INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_audio_scan_folders_enabled
            ON audio_scan_folders(enabled);",
    )
    .map_err(|error| anyhow::anyhow!(error))?;
    Ok(())
}

/// v17：目录树 —— `audio_scan_folders` 加一列 `selected_paths`（勾中的子目录集合，JSON 数组）。
///
/// 规矩（见 `SCHEMA_VERSION` 的注释）：**已跑过的迁移不能改，只能加新的**。
/// v16 已经建好表，这里只补列；老库升级时默认 `'[]'`（= 整棵都扫，行为与 v16 完全一致）。
fn migrate_v17(conn: &Connection) -> Result<()> {
    // ⚠️ 只在列不存在时才 ALTER：全新建库时 v16 建表、v17 补列是**同一次** open_db 里连着跑的；
    //    如果将来有人把列写进 v16 的 CREATE TABLE，这里的 ALTER 就会 duplicate column（v12 那次事故）。
    if column_exists(conn, "audio_scan_folders", "selected_paths")? {
        return Ok(());
    }
    conn.execute_batch(
        "ALTER TABLE audio_scan_folders ADD COLUMN selected_paths TEXT NOT NULL DEFAULT '[]';",
    )
    .map_err(|error| anyhow::anyhow!(error))?;
    Ok(())
}

/// v18：**列表排序键** —— 照 Poweramp 的做法，把排序键在「导入时算好、存成一列」，
/// 列表查询只做 `ORDER BY 那一列`，界面不再自己排。
///
/// 动因：用户报「每次导入新歌都要重新全部计算位置、后扫进来的歌跑到末尾」。
/// 我们原来是**前端 JS 排**（`AudioAllSongs.tsx` 的 `compareByTitle`），
/// 只在拿到数据那一刻排一次，所以新歌只能等下一次整表重排才归位。
///
/// 包里的依据（详见 `E:\file\PowerAMP\_apk\列表排序-解包.md`）：
/// * `Lׅ/JX;.O:(I)Ljava/lang/String;` @ `0x427d04` —— 排序方式 → ORDER BY 子句；
/// * `Lׅ/ub;.<init>` @ `0x5efb76` —— 扫描建实体时剥掉开头英文冠词再写进 `*_sort` 列；
/// * 建了 `(artist_sort COLLATE NOCASE)` 这类索引，`ORDER BY` 走索引、不重排全表。
///
/// 这一列只加在 `audio_assets` 上（「所有歌曲」列表是它）：
/// 取值 = `audio_sort::sort_key_title(title, file_name)`，**幂等**：
/// 只补 `sort_key = ''` 的行，老库升上来补一次就再也不动。
fn migrate_v18(conn: &Connection) -> Result<()> {
    // ⚠️ 同样的坑（见 v17 的注释）：列已存在就别再 ALTER。
    if !column_exists(conn, "audio_assets", "sort_key")? {
        conn.execute_batch(
            "ALTER TABLE audio_assets ADD COLUMN sort_key TEXT NOT NULL DEFAULT '';",
        )
        .map_err(|error| anyhow::anyhow!(error))?;
    }
    // 索引带上 `file_name` 兜底：键相同的两条（同名曲目）顺序才是稳定的。
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_audio_assets_sort
             ON audio_assets(sort_key, file_name);",
    )
    .map_err(|error| anyhow::anyhow!(error))?;
    Ok(())
}

/// 把**还没算过**排序键的行补上（幂等）。
///
/// * 老库从 v17 升上来时 `sort_key` 全是 `''` → 这里补一次；
/// * 之后每次 `open_db` 都会跑，但 `WHERE sort_key = ''` 通常一行都不命中，代价是一次索引扫描；
/// * 新建/更新曲目走 `upsert_audio_asset`，那里直接写对，所以不依赖这个补数。
///
/// 返回补了多少行（给测试与日志用）。
pub fn backfill_audio_sort_keys(conn: &Connection) -> Result<usize> {
    let mut stmt = conn.prepare(
        "SELECT id, title, file_name FROM audio_assets
         WHERE sort_key IS NULL OR sort_key = ''",
    )?;
    let rows: Vec<(i64, Option<String>, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    if rows.is_empty() {
        return Ok(0);
    }
    let tx = conn.unchecked_transaction()?;
    for (id, title, file_name) in &rows {
        // `IFNULL(title, file_name)` 的口径与列表 SQL 一致：标题缺了就按文件名排。
        let key = crate::audio_sort::sort_key_title(title.as_deref(), file_name);
        tx.execute(
            "UPDATE audio_assets SET sort_key = ?2 WHERE id = ?1",
            params![id, key],
        )?;
    }
    tx.commit()?;
    Ok(rows.len())
}

/// 单条曲目的排序键重算（标题被改过时用）。
pub fn refresh_audio_sort_key(conn: &Connection, audio_asset_id: i64) -> Result<()> {
    let row: Option<(Option<String>, String)> = conn
        .query_row(
            "SELECT title, file_name FROM audio_assets WHERE id = ?1",
            params![audio_asset_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((title, file_name)) = row else {
        return Ok(());
    };
    let key = crate::audio_sort::sort_key_title(title.as_deref(), &file_name);
    conn.execute(
        "UPDATE audio_assets SET sort_key = ?2 WHERE id = ?1",
        params![audio_asset_id, key],
    )?;
    Ok(())
}

/// `selected_paths` 那一列的文本（JSON 数组）→ `Vec<String>`。
///
/// ⚠️ **解析不出来就当空表**（= 整棵都扫）：宁可多扫几个目录，也不能因为一列坏数据
/// 让整个「音乐文件夹」功能报错。
fn selected_paths_from_text(text: Option<String>) -> Vec<String> {
    let Some(raw) = text else { return Vec::new() };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "[]" {
        return Vec::new();
    }
    match serde_json::from_str::<Vec<String>>(trimmed) {
        Ok(list) => list,
        Err(error) => {
            // wenman-core 没有 log 依赖（和本文件其它地方一致，走 stderr）
            eprintln!(
                "wenman: audio_scan_folders.selected_paths 不是合法 JSON 数组（{error}）：{trimmed}"
            );
            Vec::new()
        }
    }
}

/// `Vec<String>` → 写库用的 JSON 文本。
fn selected_paths_to_text(paths: &[String]) -> String {
    serde_json::to_string(paths).unwrap_or_else(|_| "[]".to_string())
}

fn scan_folder_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ScanFolder> {
    Ok(ScanFolder {
        id: row.get(0)?,
        path: row.get(1)?,
        enabled: row.get::<_, i64>(2)? != 0,
        added_at: row.get(3)?,
        last_scan_at: row.get(4)?,
        last_scan_found: row.get(5)?,
        selected_paths: selected_paths_from_text(row.get(6)?),
    })
}

/// 所有查询 `audio_scan_folders` 的地方都走这一句（列顺序必须和 `scan_folder_from_row` 对上）
const SCAN_FOLDER_COLUMNS: &str =
    "id, path, enabled, added_at, last_scan_at, last_scan_found, selected_paths";

/// 列出所有选中的音乐文件夹（按加入时间）。
pub fn list_scan_folders(conn: &Connection) -> Result<Vec<ScanFolder>> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {SCAN_FOLDER_COLUMNS} FROM audio_scan_folders ORDER BY added_at, id"
        ))
        .map_err(|error| anyhow::anyhow!(error))?;
    let rows = stmt
        .query_map([], |row| scan_folder_from_row(row))
        .map_err(|error| anyhow::anyhow!(error))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|error| anyhow::anyhow!(error))?);
    }
    Ok(out)
}

fn scan_folder_by_path(conn: &Connection, path: &str) -> Result<ScanFolder> {
    conn.query_row(
        &format!("SELECT {SCAN_FOLDER_COLUMNS} FROM audio_scan_folders WHERE path = ?1"),
        rusqlite::params![path],
        |row| scan_folder_from_row(row),
    )
    .map_err(|error| anyhow::anyhow!(error))
}

/// 加入一个文件夹（已存在则原样返回，并顺手把它启用）。
pub fn add_scan_folder(conn: &Connection, path: &str, now: i64) -> Result<ScanFolder> {
    conn.execute(
        "INSERT INTO audio_scan_folders(path, enabled, added_at) VALUES (?1, 1, ?2)
         ON CONFLICT(path) DO UPDATE SET enabled = 1",
        rusqlite::params![path, now],
    )
    .map_err(|error| anyhow::anyhow!(error))?;
    scan_folder_by_path(conn, path)
}

/// 移除一个文件夹。**不删曲目** —— 与 Poweramp 一致（只有「完整重扫」才清记录）。
pub fn remove_scan_folder(conn: &Connection, id: i64) -> Result<()> {
    conn.execute("DELETE FROM audio_scan_folders WHERE id = ?1", rusqlite::params![id])
        .map_err(|error| anyhow::anyhow!(error))?;
    Ok(())
}

/// 勾选 / 取消勾选。
pub fn set_scan_folder_enabled(conn: &Connection, id: i64, enabled: bool) -> Result<()> {
    conn.execute(
        "UPDATE audio_scan_folders SET enabled = ?2 WHERE id = ?1",
        rusqlite::params![id, if enabled { 1 } else { 0 }],
    )
    .map_err(|error| anyhow::anyhow!(error))?;
    Ok(())
}

/// 写下这一行**勾选了哪几个子目录**（目录树；`[]` = 整个根都扫）。
///
/// 存进去的是**归一化之后**的表（去重 + 去掉被更短路径覆盖的项 + 排序）：
/// 勾 `Rock` 和 `Rock/80s` 两个等于只勾 `Rock`（一个是另一个的祖先，扫它俩是同一件事），
/// 归一化在写库时就做掉，重扫时少一层"要再想一遍"的分支。
pub fn set_scan_folder_selected(conn: &Connection, id: i64, paths: &[String]) -> Result<()> {
    let normalized = normalize_selected_paths(paths);
    conn.execute(
        "UPDATE audio_scan_folders SET selected_paths = ?2 WHERE id = ?1",
        rusqlite::params![id, selected_paths_to_text(&normalized)],
    )
    .map_err(|error| anyhow::anyhow!(error))?;
    Ok(())
}

/// 勾选集合的**归一化**：去重 → 去掉被别的项覆盖的（祖先）→ 按字典序排序。
///
/// 例：`["b/c", "b", "a", "b", "a/d"]` → `["a", "b"]`。
/// 这一步是"勾 = 扫它和它下面全部"这条语义的直接结果，同时也是给 `SafFolder` 的
/// `filterText` 做准备（那边只认"最顶层的那几个"）。
pub fn normalize_selected_paths(paths: &[String]) -> Vec<String> {
    let mut cleaned: Vec<String> = Vec::new();
    for raw in paths {
        let path = raw.trim().trim_matches('/').trim();
        if path.is_empty() {
            continue;
        }
        if !cleaned.iter().any(|existing| existing == path) {
            cleaned.push(path.to_string());
        }
    }
    // 去掉"被别的项覆盖"的：`a` 在，`a/d` 就是多余的
    let mut out: Vec<String> = Vec::new();
    for candidate in &cleaned {
        let covered = cleaned.iter().any(|other| {
            other != candidate
                && (candidate.len() > other.len())
                && candidate.starts_with(other.as_str())
                && candidate[other.len()..].starts_with('/')
        });
        if !covered {
            out.push(candidate.clone());
        }
    }
    out.sort();
    out.dedup();
    out
}

/// 记一次扫描结果（UI 上显示"N 首 · 几时扫过"）。
pub fn mark_scan_folder_scanned(conn: &Connection, id: i64, now: i64, found: i64) -> Result<()> {
    conn.execute(
        "UPDATE audio_scan_folders SET last_scan_at = ?2, last_scan_found = ?3 WHERE id = ?1",
        rusqlite::params![id, now, found],
    )
    .map_err(|error| anyhow::anyhow!(error))?;
    Ok(())
}

/// 清空整张表（「完整重扫」的前半段）。
pub fn clear_scan_folders(conn: &Connection) -> Result<()> {
    conn.execute_batch("DELETE FROM audio_scan_folders;")
        .map_err(|error| anyhow::anyhow!(error))?;
    Ok(())
}


#[cfg(test)]
mod tests {
    // ─────────────────────────────────────────────────────────────
    // 话封面回落（2026-10-28）
    //
    // 用户报："为什么我选择了海贼王之后，章节封面全变成一样的了，
    //          我觉的找不到就默认是第一页当封面，别全一样的"
    //
    // 现场：`chapter_covers` 被清空（回滚元数据时连带删掉的），
    // 而 `assets.cover_path` 里 80 条各不相同 —— 但只要前者为空，
    // 整部作品的每一话就都回落到作品封面，界面上一模一样。
    // ─────────────────────────────────────────────────────────────

    /// 建一个只含话封面的最小库。`chapter_covers_rows` 传 `false` 就不写那张表。
    fn cover_fixture(with_chapter_covers: bool, with_asset_covers: bool) -> (Connection, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "wenman-covers-{}-{}-{}",
            std::process::id(),
            now_ms(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let conn = open_db(&dir.join("wenman.db")).expect("打开库");

        let now = now_ms();
        conn.execute(
            "INSERT INTO works (id, title, work_type, status, created_at, updated_at)
             VALUES (9001, '测试作品', 'manga', 'active', ?1, ?1)",
            params![now],
        )
        .expect("插入作品");

        // 两话，封面文件路径不同（用不存在的路径即可，这个函数只做映射不做 IO）
        for (chapter_no, key) in [(1.0f64, "1.000"), (2.0f64, "2.000")] {
            let path = format!("/covers/9001/chapter-{key}.jpg");
            if with_asset_covers {
                conn.execute(
                    "INSERT INTO assets (work_id, unit_type, unit_key, volume_no, chapter_no,
                                         asset_path, page_count, status, cover_path,
                                         created_at, updated_at)
                     VALUES (9001, 'chapter', ?1, 1, ?2, ?5, 10, 'local', ?3, ?4, ?4)",
                    params![format!("chapter-{key}"), chapter_no, path, now, path],
                )
                .expect("插入资产");
            }
            if with_chapter_covers {
                conn.execute(
                    "INSERT INTO chapter_covers (work_id, volume_no, chapter_key, chapter_no,
                                                 cover_path, source, updated_at)
                     VALUES (9001, 1, ?1, ?2, ?3, 'first_page', ?4)",
                    params![key, chapter_no, format!("/covers/9001/from-table-{key}.jpg"), now],
                )
                .expect("插入话封面");
            }
        }
        (conn, dir)
    }

    /// **本次修的核心**：`chapter_covers` 为空时，必须回落到 `assets.cover_path`。
    #[test]
    fn chapter_covers_fall_back_to_asset_page_one() {
        let (conn, _dir) = cover_fixture(false, true);
        let (by_volume, by_chapter) = load_chapter_cover_maps(&conn, 9001).expect("读封面");

        let first = chapter_cover_for(1, 1.0, &by_volume, &by_chapter);
        let second = chapter_cover_for(1, 2.0, &by_volume, &by_chapter);

        assert_eq!(
            first.as_deref(),
            Some("/covers/9001/chapter-1.000.jpg"),
            "没有 chapter_covers 时要回落用资产首图"
        );
        assert_eq!(second.as_deref(), Some("/covers/9001/chapter-2.000.jpg"));
        assert_ne!(first, second, "两话必须拿到**不同**的图（否则界面又是一模一样）");
    }

    /// `chapter_covers` 有记录时，它优先（可能被替换成了更好的封面）。
    #[test]
    fn chapter_covers_win_over_asset_fallback() {
        let (conn, _dir) = cover_fixture(true, true);
        let (by_volume, by_chapter) = load_chapter_cover_maps(&conn, 9001).expect("读封面");

        assert_eq!(
            chapter_cover_for(1, 1.0, &by_volume, &by_chapter).as_deref(),
            Some("/covers/9001/from-table-1.000.jpg"),
            "chapter_covers 有记录时不该被资产首图覆盖"
        );
    }

    /// 两处都没有 → `None`（前端才走作品封面兜底）。
    #[test]
    fn chapter_cover_is_none_when_nothing_available() {
        let (conn, _dir) = cover_fixture(false, false);
        let (by_volume, by_chapter) = load_chapter_cover_maps(&conn, 9001).expect("读封面");
        assert_eq!(chapter_cover_for(1, 1.0, &by_volume, &by_chapter), None);
    }

    use super::*;
    use serde_json::json;

    /// ⭐ 让 `cmd_selftest` 真的被执行。
    ///
    /// **在此之前的很长时间里，这个函数没有任何调用者**（全仓库 grep 只有定义
    /// 本身），也就是说它里面的全部迁移测试 —— v1→v7 不丢数据、v10→v11 不丢数据、
    /// 备份/恢复一致 —— **一次都没有跑过**。而交接文档把"含迁移不丢数据测试"
    /// 当成 v11 已完成的证据。这类"看着有测试、其实从不执行"的假绿灯，
    /// 比没有测试更危险：它让人放心地不去看。
    ///
    /// 迁移跑在**每一个用户的历史库**上，所以它必须真的有测试。
    #[test]
    fn migration_suite_runs() {
        cmd_selftest().expect("迁移自检必须通过（见 cmd_selftest 里的详细断言）");
    }

    /// ⭐ **索引同步不许抹掉本地路径**（真机事故的回归测试）。
    ///
    /// 现场：手机上 `/sdcard/Music/我的音乐` 81 个文件、App 私有镜像 81 个 **全都在**，
    /// 但库里 234 条曲目里**只有 27 条带 `local_path`**，另外 207 条是空串 ——
    /// 也就是"本地明明有歌，点开却说要联网 / 提示本机没有文件"。
    ///
    /// 根因就在 `upsert_audio_asset` 的 upsert：其它列是 `Option`、"没有"用 NULL 表示，
    /// 所以 `COALESCE(excluded.X, 原值)` 够用；而 `local_path` 是 `String`、
    /// "没有"用的是**空串**，`COALESCE` 拦不住空串。
    /// 偏偏 `apply_synced_audio` 传进来的就是空串（它只关心 remote 定位）——
    /// 于是**每同步一次索引就把本地路径抹一次**（前端每次加载书架都会调它）。
    ///
    /// 这条测试守住两条语义：
    ///   1. **空串不覆盖**（已有路径必须留着）；
    ///   2. **非空照常覆盖**（重扫 / 换目录时要能更新）—— 别为了修 1 把 2 也堵死。
    #[test]
    fn audio_upsert_keeps_local_path_against_blank_writes() {
        let dir = std::env::temp_dir().join(format!("wenman-localpath-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let conn = open_db(&dir.join("wenman.db")).expect("打开库");

        let work = insert_audio_work(&conn, AUDIO_KIND_MUSIC, "本地优先", Some("歌手A"))
            .expect("建专辑");

        let write = |local_path: &str| {
            upsert_audio_asset(
                &conn, work, AUDIO_UNIT_TRACK, "01 - 歌一.flac", local_path,
                12_345, None, Some(320.5), Some(44_100), Some(16), Some(2),
                Some(900), Some("歌手A"), Some("歌一"), Some(1), Some(1),
            )
            .expect("写曲目")
        };
        let read = || -> String {
            conn.query_row(
                "SELECT local_path FROM audio_assets WHERE audio_work_id = ?1 AND file_name = ?2",
                params![work, "01 - 歌一.flac"],
                |row| row.get(0),
            )
            .expect("读 local_path")
        };

        // ① 先写一个真实路径
        write("/x/a.mp3");
        assert_eq!(read(), "/x/a.mp3");

        // ② 再用**空串**写一遍（就是索引同步那条路干的事）→ 路径必须还在
        write("");
        assert_eq!(
            read(),
            "/x/a.mp3",
            "空串 local_path 把已有路径抹掉了 —— 这正是真机事故的根因"
        );

        // ③ 非空路径仍然要能覆盖（重扫 / 换目录）
        write("/y/b.mp3");
        assert_eq!(read(), "/y/b.mp3", "非空路径应该照常覆盖");

        // ④ 空白字符也算"没有"（TRIM 之后为空就不该覆盖）
        write("   ");
        assert_eq!(read(), "/y/b.mp3", "只有空白的路径同样不该覆盖");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ⭐ **同一首歌不能因为"叫法不同"变成两行**（跨设备重复行的回归测试）。
    ///
    /// 现场：手机把本地歌传上云端（写回 `remote_message_id`），桌面再把它扫进库并发布索引；
    /// 手机同步索引时，这一条在**本地已经有了**（就是它自己那行），
    /// 但索引里的叫法是 `jok - 定制 R 冷艳师姐`（上传时用的裸标题），
    /// 本地那行是 `冷艳师姐.mp3` —— `(work, file_name)` **对不上** →
    /// 于是又插了一行：「所有歌曲」凭空多出 63 行，同一首歌出现两次。
    ///
    /// 修法：`apply_synced_audio` **先按 `(remote_channel_id, remote_message_id)` 认一遍**
    /// （那是跨设备唯一且稳定的身份），命中就**只补缺的字段**，
    /// `work_id` / `file_name` / `local_path` 一律不动。
    #[test]
    fn synced_audio_updates_row_matched_by_remote_instead_of_inserting_a_second_one() {
        let dir = std::env::temp_dir().join(format!("wenman-syncremote-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let conn = open_db(&dir.join("wenman.db")).expect("打开库");
        let channel = -1_004_409_347_842i64;
        let message = 60i64;

        // ① 本地扫描：一首有本地文件的歌（专辑 = 本地兜底目录名）
        let local_work =
            insert_audio_work(&conn, AUDIO_KIND_MUSIC, "我的音乐", Some("未知艺术家"))
                .expect("建本地专辑");
        let local_path = "/data/user/0/com.wenman.app/files/saf-audio/13f7ce25/我的音乐/冷艳师姐.mp3";
        let asset = upsert_audio_asset(
            &conn,
            local_work,
            AUDIO_UNIT_TRACK,
            "冷艳师姐.mp3",
            local_path,
            41_688_814,
            None,
            None, // 本地扫的时候没读时长（就按"缺"处理，正好验补字段）
            Some(44_100),
            Some(16),
            Some(2),
            None,
            Some("jok/TG@Jingluoasmr"),
            Some("定制 R 冷艳师姐"),
            None,
            None,
        )
        .expect("写本地曲目");
        // 上传成功 → 写回云端定位（这一步是手机上传那条路干的）
        set_audio_asset_remote(&conn, asset, channel, message).expect("写回云端定位");

        let before: i64 = conn
            .query_row("SELECT COUNT(*) FROM audio_assets", [], |row| row.get(0))
            .unwrap();

        // ② 同步索引灌进来：**同一个云端定位**，但文件名/专辑都不一样
        let album = SyncedAudioAlbum {
            content_kind: AUDIO_KIND_MUSIC.to_string(),
            title: "手机上传".to_string(),
            album_artist: None,
            tracks: vec![SyncedAudioTrack {
                file_name: "jok - 定制 R 冷艳师姐".to_string(), // 上传时的显示名（裸标题）
                title: Some("定制 R 冷艳师姐".to_string()),
                artist: Some("jok/TG@Jingluoasmr".to_string()),
                duration_secs: Some(300.5),
                sample_rate: Some(44_100),
                bit_depth: Some(16),
                channels: Some(2),
                bitrate_kbps: Some(320),
                file_size: 41_688_814,
                remote_channel_id: Some(channel),
                remote_message_id: Some(message),
                ..Default::default()
            }],
            ..Default::default()
        };
        apply_synced_audio(&conn, std::slice::from_ref(&album)).expect("应用索引");

        // ③ 断言
        let after: i64 = conn
            .query_row("SELECT COUNT(*) FROM audio_assets", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            after, before,
            "同步同一个云端定位**不该新建第二行**（重复行就是这么来的）"
        );

        let (work_id, file_name, kept_path, duration): (i64, String, String, Option<f64>) = conn
            .query_row(
                "SELECT audio_work_id, file_name, local_path, duration_secs
                 FROM audio_assets WHERE id = ?1",
                params![asset],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("读回那一行");
        assert_eq!(kept_path, local_path, "本地路径必须原样保留");
        assert_eq!(file_name, "冷艳师姐.mp3", "文件名不能被索引里的叫法改掉");
        assert_eq!(
            work_id, local_work,
            "不能被拽进「手机上传」专辑 —— 本地扫描那条要留在它自己的专辑里"
        );
        assert_eq!(duration, Some(300.5), "缺的字段要补上（时长本地没读到）");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn synced_audio_prefers_stable_uid_when_remote_message_changes() {
        let dir = std::env::temp_dir().join(format!("wenman-syncuid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let conn = open_db(&dir.join("wenman.db")).expect("打开库");
        let work = insert_audio_work(&conn, AUDIO_KIND_MUSIC, "旧专辑", Some("歌手")).expect("建专辑");
        let asset = upsert_audio_asset(
            &conn,
            work,
            AUDIO_UNIT_TRACK,
            "本地文件.mp3",
            "/tmp/本地文件.mp3",
            100,
            Some("hash-old"),
            None,
            Some(44_100),
            Some(16),
            Some(2),
            None,
            Some("歌手"),
            Some("旧标题"),
            None,
            None,
        )
        .expect("写本地曲目");
        set_audio_asset_uid(&conn, asset, "stable-uid").expect("设置 uid");
        set_audio_asset_remote(&conn, asset, -100, 10).expect("旧 remote");

        let make_album = |message: i64, title: &str, song_key: &str| SyncedAudioAlbum {
            content_kind: AUDIO_KIND_MUSIC.to_string(),
            title: "索引专辑".to_string(),
            album_artist: None,
            tracks: vec![SyncedAudioTrack {
                uid: Some("stable-uid".to_string()),
                song_key: Some(song_key.to_string()),
                source_preferred: true,
                file_name: "索引名.mp3".to_string(),
                title: Some(title.to_string()),
                artist: Some("歌手".to_string()),
                file_size: 100,
                remote_channel_id: Some(-100),
                remote_message_id: Some(message),
                ..Default::default()
            }],
            ..Default::default()
        };

        let (inserted, updated) =
            apply_synced_audio(&conn, &[make_album(10, "第一次同步", "song|artist")])
                .expect("第一次索引");
        assert_eq!((inserted, updated), (0, 1));
        let (inserted, updated) =
            apply_synced_audio(&conn, &[make_album(20, "替换后歌曲", "song|artist")])
                .expect("替换后的索引");
        assert_eq!((inserted, updated), (0, 1), "uid 命中时 remote 变化不能建新行");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM audio_assets", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
        let (row_id, uid, remote, title, local_path, song_key, preferred): (
            i64,
            String,
            Option<i64>,
            Option<String>,
            String,
            Option<String>,
            i64,
        ) = conn
            .query_row(
                "SELECT id, uid, remote_message_id, title, local_path, song_key, source_preferred
                 FROM audio_assets WHERE id = ?1",
                params![asset],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .expect("读回");
        assert_eq!(row_id, asset);
        assert_eq!(uid, "stable-uid");
        assert_eq!(remote, Some(20));
        assert_eq!(title.as_deref(), Some("替换后歌曲"));
        assert_eq!(local_path, "/tmp/本地文件.mp3");
        assert_eq!(song_key.as_deref(), Some("song|artist"));
        assert_eq!(preferred, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    ///
    /// 上一条测的是 `upsert_audio_asset` 本身；这条走的是真正把它调起来的那个函数 ——
    /// 索引同步灌进来的曲目**不带本地路径**（传空串），所以它最容易把本地路径抹掉。
    #[test]
    fn apply_synced_audio_does_not_blank_existing_local_path() {
        let dir = std::env::temp_dir().join(format!("wenman-syncedlocal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let conn = open_db(&dir.join("wenman.db")).expect("打开库");

        // 本地扫描：专辑 + 一首带真实路径的歌
        let work = insert_audio_work(&conn, AUDIO_KIND_MUSIC, "The Moment", Some("孙燕姿"))
            .expect("建专辑");
        upsert_audio_asset(
            &conn, work, AUDIO_UNIT_TRACK, "08. 孙燕姿 - 天黑黑.flac",
            "/data/user/0/com.wenman.app/files/saf-audio/13f7ce25/我的音乐/08. 孙燕姿 - 天黑黑.flac",
            24_832_062, None, Some(237.35), Some(44_100), Some(16), Some(2),
            Some(836), Some("孙燕姿"), Some("天黑黑"), None, Some(8),
        )
        .expect("写本地曲目");

        // 索引同步：同一张专辑、同一个文件名，但**没有本地路径**，只有云端定位
        let album = SyncedAudioAlbum {
            content_kind: AUDIO_KIND_MUSIC.to_string(),
            title: "The Moment".to_string(),
            album_artist: Some("孙燕姿".to_string()),
            tracks: vec![SyncedAudioTrack {
                file_name: "08. 孙燕姿 - 天黑黑.flac".to_string(),
                title: Some("天黑黑".to_string()),
                artist: Some("孙燕姿".to_string()),
                duration_secs: Some(237.35),
                sample_rate: Some(44_100),
                bit_depth: Some(16),
                channels: Some(2),
                bitrate_kbps: Some(836),
                file_size: 24_832_062,
                remote_channel_id: Some(-1_004_409_347_842),
                remote_message_id: Some(6),
                ..Default::default()
            }],
            ..Default::default()
        };
        apply_synced_audio(&conn, std::slice::from_ref(&album)).expect("应用索引");

        let (local_path, remote): (String, Option<i64>) = conn
            .query_row(
                "SELECT local_path, remote_message_id FROM audio_assets
                 WHERE audio_work_id = ?1 AND file_name = ?2",
                params![work, "08. 孙燕姿 - 天黑黑.flac"],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("读回曲目");

        assert_eq!(
            local_path,
            "/data/user/0/com.wenman.app/files/saf-audio/13f7ce25/我的音乐/08. 孙燕姿 - 天黑黑.flac",
            "同步索引把本地路径抹掉了 —— 用户会看到「本地有歌却说要联网」"
        );
        assert_eq!(remote, Some(6), "索引里的云端定位也应该落到这一行上");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ⭐ v18：列表排序键 —— 写入时就对、老库幂等回填、查询按它排序。
    ///
    /// 这条测试对应三个必须成立的事实（用户报的就是第三条的缺失）：
    /// 1. **新导入**的曲目一进库 `sort_key` 就是对的（不用等谁再算一遍）；
    /// 2. **旧数据**（`sort_key = ''`）补一次就够，再补不会重复劳动（幂等）；
    /// 3. 列表查询 `ORDER BY sort_key, file_name` 给出的顺序与包里的 dump 一致 ——
    ///    数字 < 拉丁 < 汉字，汉字内部拼音序（含声调）。
    #[test]
    fn audio_sort_key_is_written_on_import_and_backfilled_idempotently() {
        let dir = std::env::temp_dir().join(format!("wenman-sortkey-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let conn = open_db(&dir.join("wenman.db")).expect("打开库");

        // 真机 dump 的「所有歌曲」标题顺序（拉丁段 + 中文段），外加一个数字开头
        let titles: Vec<&str> = vec![
            "12 Songs",
            "All 2 U",
            "Believer",
            "fc14",
            "Last Stop",
            "New Boy",
            "爱",
            "白月光与朱砂痣",
            "百花香",
            "超能力",
            "臣妾告退",
            "大鱼",
            "光年之外",
        ];

        let work = insert_audio_work(&conn, "music", "排序测试", Some("测试")).expect("建专辑");
        for (i, t) in titles.iter().enumerate() {
            upsert_audio_asset(
                &conn,
                work,
                "track",
                &format!("{t}.mp3"),
                &format!("/tmp/{t}.mp3"),
                1,
                None,
                Some(1.0),
                Some(44100),
                Some(16),
                Some(2),
                Some(320),
                None,
                Some(t),
                Some(1),
                Some(i as i64 + 1),
            )
            .expect("写曲目");
        }

        // ① 写入时就有键
        let blank: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM audio_assets WHERE sort_key = ''",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(blank, 0, "导入时就应该把 sort_key 写好");

        // ② 查询顺序（**这就是界面拿到的顺序**，界面不再自己排）
        let mut stmt = conn
            .prepare("SELECT IFNULL(title, file_name) FROM audio_assets ORDER BY sort_key, file_name")
            .unwrap();
        let got: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        drop(stmt);
        assert_eq!(got, titles, "ORDER BY sort_key 的顺序必须与包里的 dump 一致");

        // ③ 幂等回填：把键抹掉当成老库，补回来，再补一次 = 0 行
        conn.execute("UPDATE audio_assets SET sort_key = ''", []).unwrap();
        assert_eq!(backfill_audio_sort_keys(&conn).unwrap(), titles.len());
        assert_eq!(
            backfill_audio_sort_keys(&conn).unwrap(),
            0,
            "第二次回填必须是 0（幂等，不许重复劳动）"
        );

        // ④ 标题被改过 → 单条重算
        conn.execute(
            "UPDATE audio_assets SET title = 'zzz' WHERE file_name = '爱.mp3'",
            [],
        )
        .unwrap();
        refresh_audio_sort_key(&conn, 7).unwrap();
        let key: String = conn
            .query_row("SELECT sort_key FROM audio_assets WHERE id = 7", [], |r| r.get(0))
            .unwrap();
        assert_eq!(key, "1zzz", "改标题后键要跟着变");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ⭐⭐ 全新建库时，v1..v13 **一次跑完**不能出错。
    ///
    /// 这条是本项目最该有的迁移测试，而它**此前不存在** —— 之前的迁移测试
    /// 全都是"造一个旧版本的库，再升一级"，从来没有覆盖"全新安装"这条路。
    /// 而真实用户第一次装 App 走的就是这条路。
    ///
    /// 「本地文件不见了、云端也没有」→ 直接删记录；已上传的 / 手机同步来的**不能**被误删。
    #[test]
    fn purge_only_removes_tracks_with_no_source() {
        let dir = std::env::temp_dir().join(format!("wenman-purge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let db = dir.join("wenman.db");
        let conn = open_db(&db).expect("打开库");

        // 造一张专辑 + 三条曲目：① 文件在、② 文件没了、③ 文件没了但已上传
        let keep_file = dir.join("keep.flac");
        std::fs::write(&keep_file, b"x").expect("写占位文件");
        conn.execute(
            "INSERT INTO audio_works(id, content_kind, title, created_at, updated_at)
             VALUES (1, 'music', '专辑', 0, 0)",
            [],
        )
        .expect("插专辑");
        // ⚠️ `local_path` 是 NOT NULL：手机同步来的记录写的是**空串**（store.rs 里那句"传空串"）
        let insert = |id: i64, name: &str, path: &str, remote: Option<i64>| {
            conn.execute(
                "INSERT INTO audio_assets(id, audio_work_id, unit_type, file_name, local_path,
                                          remote_message_id, file_size, duration_secs,
                                          created_at, updated_at)
                 VALUES (?1, 1, 'track', ?2, ?3, ?4, 1, 1, 0, 0)",
                rusqlite::params![id, name, path, remote],
            )
            .expect("插曲目");
        };
        insert(1, "在的.flac", &keep_file.to_string_lossy(), None);
        // “已删除”用**存在但为空**的真实目录表达：父目录可访问、文件确实不在。
        // 父目录本身不存在属于“根暂不可达”，AUDIO-03 不允许清（见下一条测试）。
        let gone_dir = dir.join("gone");
        std::fs::create_dir_all(&gone_dir).expect("建已删目录");
        let gone_path = gone_dir.join("deleted.flac");
        insert(2, "没了的.flac", &gone_path.to_string_lossy(), None);
        insert(3, "没文件但已上传.flac", &gone_path.to_string_lossy(), Some(42));
        // ④ 手机风格的记录：local_path 是**空串**、也没上传 —— **不能**删（它只是没有本地文件）
        insert(4, "手机同步来的.flac", "", None);

        let (tracks, albums) = purge_unavailable_audio(&conn).expect("清理");
        assert_eq!(tracks, 1, "只该删掉「文件没了且没上传」那一条");
        assert_eq!(albums, 0, "专辑还有三条，不该被删");

        let names: Vec<String> = conn
            .prepare("SELECT file_name FROM audio_assets ORDER BY id")
            .expect("准备")
            .query_map([], |row| row.get(0))
            .expect("查")
            .filter_map(Result::ok)
            .collect();
        assert_eq!(
            names,
            vec!["在的.flac", "没文件但已上传.flac", "手机同步来的.flac"]
        );

        // 再把"在的"那条的文件删掉 → 这次清完专辑也空了 → 专辑一起删
        std::fs::remove_file(&keep_file).expect("删文件");
        conn.execute("DELETE FROM audio_assets WHERE id = 3", []).expect("删已上传那条");
        conn.execute("DELETE FROM audio_assets WHERE id = 4", []).expect("删手机那条");
        let (tracks2, albums2) = purge_unavailable_audio(&conn).expect("清理");
        assert_eq!((tracks2, albums2), (1, 1), "最后一条被清掉后，空专辑也要删");
    }

    /// AUDIO-03：目录临时不可用（外置盘拔掉/目录移走）时不能硬删曲目；
    /// 恢复后记录仍在，仍可继续播放/上传。
    #[test]
    fn purge_skips_tracks_under_temporarily_unavailable_root() {
        let dir = std::env::temp_dir().join(format!(
            "wenman-purge-unavailable-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let music = dir.join("music");
        std::fs::create_dir_all(&music).expect("建音乐目录");
        let song = music.join("a.flac");
        std::fs::write(&song, b"x").expect("写曲目");
        let db = dir.join("wenman.db");
        let conn = open_db(&db).expect("打开库");
        conn.execute(
            "INSERT INTO audio_works(id, content_kind, title, created_at, updated_at)
             VALUES (1, 'music', '专辑', 0, 0)",
            [],
        )
        .expect("插专辑");
        conn.execute(
            "INSERT INTO audio_assets(id, audio_work_id, unit_type, file_name, local_path,
                                      remote_message_id, file_size, duration_secs,
                                      created_at, updated_at)
             VALUES (1, 1, 'track', 'a.flac', ?1, NULL, 1, 1, 0, 0)",
            [song.to_string_lossy().to_string()],
        )
        .expect("插曲目");

        // 模拟外置盘拔掉：整个根目录暂时消失。
        let offline = dir.join("music-offline");
        std::fs::rename(&music, &offline).expect("移走目录");
        let protected = vec![music.to_string_lossy().to_string()];
        let (tracks, albums) =
            purge_unavailable_audio_skipping(&conn, &protected).expect("清理");
        assert_eq!((tracks, albums), (0, 0), "不可达根下不得硬删未上传曲目");
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM audio_assets", [], |row| row.get(0))
            .unwrap();
        assert_eq!(left, 1, "曲目行必须保留");
        // 即使不显式传 protected roots，父目录不存在也要按“根不可达”跳过。
        let (tracks_no_hint, _) =
            purge_unavailable_audio_skipping(&conn, &[]).expect("无提示清理");
        assert_eq!(tracks_no_hint, 0, "父目录缺失同样不得删");

        // 根恢复：记录仍可继续使用，且不会再被误清。
        std::fs::rename(&offline, &music).expect("恢复目录");
        assert!(song.is_file());
        let (tracks_after, _) =
            purge_unavailable_audio_skipping(&conn, &[]).expect("恢复后清理");
        assert_eq!(tracks_after, 0, "文件已恢复，不得清理");
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM audio_assets WHERE id = 1 AND deleted_at IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(left, 1, "恢复后可播/可上传的记录仍在");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 「音乐文件夹」表的 CRUD + 那次扫描统计（守住 v16 迁移）。
    ///
    /// 造的是一个**只有目录结构**的临时库：这里测的是"选中/启用/统计"这套记账，
    /// 真正的音频解析在 `audio::scan_dir` 那边（那部分有自己的测试）。
    #[test]
    fn scan_folders_crud_and_stats() {
        let dir = std::env::temp_dir().join(format!("wenman-scanfolders-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let db = dir.join("wenman.db");
        let conn = open_db(&db).expect("打开库");

        // 空表
        assert!(list_scan_folders(&conn).expect("列目录").is_empty());

        // 加两个：第二个重复加要幂等（ON CONFLICT 只把 enabled 置 1）
        let a = add_scan_folder(&conn, "/music/album", 100).expect("加目录");
        let b = add_scan_folder(&conn, "/music/live", 200).expect("加目录");
        assert!(a.enabled && b.enabled);
        assert_eq!(list_scan_folders(&conn).expect("列目录").len(), 2);

        set_scan_folder_enabled(&conn, b.id, false).expect("停用");
        let after = list_scan_folders(&conn).expect("列目录");
        assert!(!after.iter().find(|f| f.id == b.id).expect("找得到").enabled);
        // 重复添加同一个路径：仍然只有两行，而且被重新启用
        let again = add_scan_folder(&conn, "/music/live", 300).expect("重复添加");
        assert_eq!(again.id, b.id);
        assert!(again.enabled);
        assert_eq!(list_scan_folders(&conn).expect("列目录").len(), 2);

        // 记一次扫描统计
        mark_scan_folder_scanned(&conn, a.id, 400, 128).expect("记统计");
        let a2 = list_scan_folders(&conn)
            .expect("列目录")
            .into_iter()
            .find(|f| f.id == a.id)
            .expect("找得到");
        assert_eq!(a2.last_scan_at, Some(400));
        assert_eq!(a2.last_scan_found, Some(128));

        // 移除：**不删曲目**（这里只断言表本身的行为），另一个还在
        remove_scan_folder(&conn, b.id).expect("移除");
        assert_eq!(list_scan_folders(&conn).expect("列目录").len(), 1);
        clear_scan_folders(&conn).expect("清空");
        assert!(list_scan_folders(&conn).expect("列目录").is_empty());
    }

    /// v17：勾选的子目录集合（目录树）—— 归一化、落库、读回。
    ///
    /// 语义（和 `local_folders.rs` 的 `SelectedSubfolders` 一致）：
    /// **`[]` = 整个根都扫**；有值 = 只扫那几棵子树，且"勾了祖先就别提子孙"。
    #[test]
    fn scan_folder_selected_paths_roundtrip() {
        let dir = std::env::temp_dir().join(format!("wenman-scanselected-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let db = dir.join("wenman.db");
        let conn = open_db(&db).expect("打开库");

        let folder = add_scan_folder(&conn, "/sdcard/Music", 100).expect("加目录");
        // 默认：没勾任何子目录 = 整个根都扫
        assert!(folder.selected_paths.is_empty(), "默认必须是空集合（= 扫整个根）");

        // 归一化：去重、去首尾斜杠、丢掉被祖先覆盖的项、排序
        assert_eq!(
            normalize_selected_paths(&[
                "b/c".to_string(),
                "b".to_string(),
                "/a/".to_string(),
                "b".to_string(),
                "a/d".to_string(),
                "  ".to_string(),
            ]),
            vec!["a".to_string(), "b".to_string()],
        );

        set_scan_folder_selected(&conn, folder.id, &["Rock".to_string(), "Rock/80s".to_string()])
            .expect("写勾选");
        let back = list_scan_folders(&conn)
            .expect("列目录")
            .into_iter()
            .find(|item| item.id == folder.id)
            .expect("找得到");
        // 勾了 Rock 又勾 Rock/80s → 库里只留 Rock（扫 Rock 就包含了 80s）
        assert_eq!(back.selected_paths, vec!["Rock".to_string()]);

        // 清空 = 回到"扫整个根"
        set_scan_folder_selected(&conn, folder.id, &[]).expect("清空勾选");
        let cleared = list_scan_folders(&conn).expect("列目录");
        assert!(cleared[0].selected_paths.is_empty());

        // 坏数据（不是 JSON 数组）不能让整张表读不出来：当空集合处理
        conn.execute(
            "UPDATE audio_scan_folders SET selected_paths = '{坏' WHERE id = ?1",
            rusqlite::params![folder.id],
        )
        .expect("写坏数据");
        let broken = list_scan_folders(&conn).expect("坏数据也要能读");
        assert!(broken[0].selected_paths.is_empty(), "坏的 selected_paths 退化成空集合");
    }

    /// 真事故：`migrate_v12` 的 `CREATE TABLE audio_assets` 里带了 `title` 列，
    /// 函数末尾又补了一句 `ALTER TABLE audio_assets ADD COLUMN title`。
    /// 旧库升级时那句 ALTER 被 v13 的守卫挡掉、看起来没事；
    /// 但全新建库时两者在同一次 `open_db` 里先后执行，直接
    /// `duplicate column name: title` —— 桌面端一启动就报这个错、界面全废。
    #[test]
    fn migrate_v12_does_not_duplicate_title_column() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("v12-title.db");
        let conn = open_db(&db).expect("全新库迁移不能再因 audio_assets.title 重复列失败");
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM audio_assets", [], |row| row.get(0))
            .expect("audio_assets 表应存在");
        assert_eq!(rows, 0);
    }

    /// 真实事故（2026-10-14）：重试用尽的元数据任务被"补课"逻辑无限重排 → 永久空转。
    ///
    /// 现象：日志每 20~35 秒刷一行「已为 N 本缺元数据的作品排队（后台自动检索）」，
    /// 每轮还真的去打十几个元数据源 —— 界面看起来就是"一直在检索、停不下来"。
    ///
    /// 成因是两个各自"正确"的行为凑在一起：
    /// - `enqueue_job` 拒绝复活 `retry_count >= max_retry` 的任务（这是对的，放弃就是放弃）；
    /// - `works_without_online_metadata` 只看 `metadata_source IS NULL`，
    ///   于是每轮都把同一批已放弃的作品再交上去 → `enqueue_job` 再拒 → 下一轮又是它。
    ///
    /// 修复点：`works_without_online_metadata` 必须把"已放弃"的作品排除掉。
    #[test]
    fn exhausted_enrich_works_are_not_requeued_forever() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("jobs.db");
        let conn = open_db(&db).unwrap();

        let work = get_or_create_work(&conn, "manga", "某部没人认识的漫画").unwrap();
        // 前置条件：它确实"缺在线元数据"
        assert!(
            works_without_online_metadata(&conn, 50)
                .unwrap()
                .contains(&work),
            "缺元数据的作品一开始应该被补课逻辑看到"
        );

        // 排一次队，然后把重试用满（模拟连续失败 5 次后放弃）
        assert!(enqueue_job(&conn, "enrich", &work.to_string(), "{}").unwrap());
        conn.execute(
            "UPDATE jobs SET status='failed', retry_count=max_retry
             WHERE job_type='enrich' AND entity_id=?1",
            params![work.to_string()],
        )
        .unwrap();

        // 放弃之后不该再被交出来 —— 否则就是那个无限空转
        let pending = works_without_online_metadata(&conn, 50).unwrap();
        assert!(
            !pending.contains(&work),
            "重试用尽的 enrich 任务不该被无限重排，实际仍返回 {pending:?}"
        );

        // 而 enqueue_job 本来就会拒绝复活它（这条是既有行为，一并钉住）
        assert!(
            !enqueue_job(&conn, "enrich", &work.to_string(), "{}").unwrap(),
            "已耗尽重试的任务不该被 enqueue_job 复活"
        );
    }

    /// 真实事故（2026-10-14，同一处空转的第二半）：
    /// `enqueue_job` 对 `done` 的任务**报"新增了"**，导致调度器每轮都以为自己排了队、每轮打日志。
    ///
    /// 成因：旧 SQL 的 `WHERE status != 'pending' AND retry < max_retry` 对 `done` 行成立，
    /// 于是 `CASE WHEN status='done' THEN status ELSE 'pending'` 把 status 原样写回 `done`，
    /// 但 payload_json / updated_at 变了 → SQLite 报 changed=1。
    /// 调用方（`scheduler_tick`）据此累加计数并 `eprintln!`，日志被
    /// 「已为 N 本缺元数据的作品排队（后台自动检索）」刷屏，看起来像停不下来的检索。
    #[test]
    fn enqueue_job_only_reports_real_transitions() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("enqueue.db");
        let conn = open_db(&db).unwrap();

        // 1) 第一次入队：库里没有 → 真新增
        assert!(
            enqueue_job(&conn, "enrich", "777", "{}").unwrap(),
            "首次入队应该算新增"
        );

        // 2) 已经在 pending：不该再算新增（原来也算不对，但不是本事故的成因）
        assert!(
            !enqueue_job(&conn, "enrich", "777", "{}").unwrap(),
            "已在队列里的任务不该重复计数"
        );

        // 3) 跑完之后标成 done：**这才是刷屏的元凶**，必须报 false
        conn.execute(
            "UPDATE jobs SET status='done', retry_count=0 WHERE job_type='enrich' AND entity_id='777'",
            [],
        )
        .unwrap();
        assert!(
            !enqueue_job(&conn, "enrich", "777", "{}").unwrap(),
            "done 的任务不该被当成新增 —— 否则调度器每轮都误报一次"
        );
        // 而且它必须仍然是 done（不能被顺手翻回 pending）
        let status: String = conn
            .query_row(
                "SELECT status FROM jobs WHERE job_type='enrich' AND entity_id='777'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "done", "done 状态不该被 enqueue_job 改写");

        // 4) failed 但还有额度：应该翻成 pending 并算新增
        conn.execute(
            "UPDATE jobs SET status='failed', retry_count=1, max_retry=5
             WHERE job_type='enrich' AND entity_id='777'",
            [],
        )
        .unwrap();
        assert!(
            enqueue_job(&conn, "enrich", "777", "{}").unwrap(),
            "还有重试额度的 failed 任务应该被重新排队"
        );
        let status: String = conn
            .query_row(
                "SELECT status FROM jobs WHERE job_type='enrich' AND entity_id='777'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "pending");
    }

    fn fresh_database_migrates_all_the_way_without_error() {        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("fresh.db");
        assert!(!db.exists(), "前置条件：库还不存在");

        let conn = open_db(&db).expect("全新建库必须一次成功（v1..最新版一次跑完）");
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);

        // 音频两张表必须在，且 title 恰好一列（不是两列、不是缺失）
        assert!(table_exists(&conn, "audio_works").unwrap());
        assert!(table_exists(&conn, "audio_assets").unwrap());
        let cols: Vec<String> = conn
            .prepare("PRAGMA table_info(audio_assets)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        let title_count = cols.iter().filter(|name| name.as_str() == "title").count();
        assert_eq!(title_count, 1, "title 列必须恰好一列，实际列：{cols:?}");

        // 全新建库之后，音频写入路径必须立刻可用（这是 v13 想保证的事）
        let work = insert_audio_work(&conn, AUDIO_KIND_MUSIC, "新库专辑", Some("某人")).unwrap();
        let asset = upsert_audio_asset(
            &conn, work, AUDIO_UNIT_TRACK, "a.flac", "C:/a.flac", 1, None, None, None,
            None, None, None, None, Some("曲名"), None, None,
        )
        .expect("全新建库后应该能直接写曲目");
        let title: Option<String> = conn
            .query_row(
                "SELECT title FROM audio_assets WHERE id = ?1",
                params![asset],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(title.as_deref(), Some("曲名"));

        // 关掉再开一次：重复打开不该重跑迁移、也不该报错
        drop(conn);
        let again = open_db(&db).expect("重复打开必须没问题");
        assert_eq!(user_version(&again).unwrap(), SCHEMA_VERSION);
    }

    /// 改名：只改显示名，并按"按类存"记一条 manual 的当前值；空名字要拒绝。
    #[test]
    fn rename_work_updates_title_and_records_manual_option() {
        let temp = tempfile::tempdir().unwrap();
        let conn = open_db(&temp.path().join("t.db")).unwrap();
        let work = get_or_create_work(&conn, "manga", "很长的名字").unwrap();

        rename_work(&conn, work, "短名字").unwrap();
        let (title, _, _) = get_work_basic(&conn, work).unwrap().unwrap();
        assert_eq!(title, "短名字");

        // 空白会被压成单个空格；两侧空白去掉
        rename_work(&conn, work, "  两个   空格  ").unwrap();
        let (title, _, _) = get_work_basic(&conn, work).unwrap().unwrap();
        assert_eq!(title, "两个 空格");

        // 空名字拒绝，且不影响已有值
        assert!(rename_work(&conn, work, "   ").is_err());
        let (title, _, _) = get_work_basic(&conn, work).unwrap().unwrap();
        assert_eq!(title, "两个 空格");

        // 手改过的名字进了候选表，且是当前值（来源标成 manual，将来能区分人和检索结果）
        let options = list_metadata_options(&conn, work, "title").unwrap();
        let manual = options.iter().find(|option| option.value == "两个 空格").unwrap();
        assert_eq!(manual.source, "manual");
        assert!(manual.is_current);
        // 原名还在候选里，只是不再是当前值（想换回去随时能换）
        assert!(options.iter().any(|option| option.value == "很长的名字"));
        assert_eq!(options.iter().filter(|option| option.is_current).count(), 1);
    }

    /// 「按类存」的元数据候选：同值去重、来源不被空值冲掉、当前标记只有一条。
    ///
    /// 这三条都是界面行为的地基：去重错了列表会一排重复图；来源被冲掉
    /// 列表标签会从"ehentai · ehgt.org"退化成"在线 · ehgt.org"；
    /// 当前标记不唯一就出现两个对号。
    #[test]
    fn metadata_options_dedupe_and_current() {
        let temp = tempfile::tempdir().unwrap();
        let conn = open_db(&temp.path().join("t.db")).unwrap();

        upsert_metadata_option(&conn, 7, "author", "押見修造", "bangumi", 0.92, None, None, None)
            .unwrap();
        upsert_metadata_option(&conn, 7, "author", "押見修造", "mangadex", 0.88, None, None, None)
            .unwrap();
        let authors = list_metadata_options(&conn, 7, "author").unwrap();
        assert_eq!(authors.len(), 1, "同一个值不该存成两行");
        assert_eq!(authors[0].source, "bangumi", "分数高的来源要保住");

        upsert_metadata_option(
            &conn, 7, "cover", "https://x/1.jpg", "ehentai", 0.9, None, None, None,
        )
        .unwrap();
        // 空来源 + 更高分 + 落地信息：来源保留，hash/本地路径/message_id 补齐
        upsert_metadata_option(
            &conn,
            7,
            "cover",
            "https://x/1.jpg",
            "",
            1.0,
            Some("abc"),
            Some("C:/cover.jpg"),
            Some(12),
        )
        .unwrap();
        let covers = list_metadata_options(&conn, 7, "cover").unwrap();
        assert_eq!(covers[0].source, "ehentai", "空来源不许冲掉已有来源");
        assert_eq!(covers[0].hash.as_deref(), Some("abc"));
        assert_eq!(covers[0].local_path.as_deref(), Some("C:/cover.jpg"));
        assert_eq!(covers[0].message_id, Some(12));

        upsert_metadata_option(
            &conn, 7, "cover", "https://x/2.jpg", "nhentai", 0.7, None, None, None,
        )
        .unwrap();
        set_current_metadata_option(&conn, 7, "cover", "https://x/2.jpg").unwrap();
        assert_eq!(list_metadata_options(&conn, 7, "cover").unwrap()[0].value, "https://x/2.jpg");
        set_current_metadata_option(&conn, 7, "cover", "https://x/1.jpg").unwrap();
        let covers = list_metadata_options(&conn, 7, "cover").unwrap();
        assert_eq!(covers.iter().filter(|option| option.is_current).count(), 1);
        assert_eq!(covers[0].value, "https://x/1.jpg", "当前选中的排最前");
        assert_eq!(
            metadata_option_counts(&conn, 7).unwrap(),
            vec![("cover".to_string(), 2), ("author".to_string(), 1)],
            "每类字段各有多少候选"
        );
    }

    #[test]
    fn candidate_metadata_merge_preserves_local_fields() {
        let mut existing = json!({
            "provider": "local",
            "title": "本地标题",
            "author": "本地作者",
            "publisher": "本地出版社",
            "genres": ["R18", "中文"],
            "nsfw": true,
            "description": "本地简介"
        });
        let candidate = json!({
            "provider": "bangumi",
            "provider_id": "123",
            "title": "在线标题",
            "author": null,
            "publisher": null,
            "genres": ["漫画", "R18"],
            "nsfw": false,
            "description": null,
            "score": 0.95
        });

        merge_candidate_metadata(&mut existing, &candidate);

        assert_eq!(existing["provider"], "bangumi");
        assert_eq!(existing["title"], "在线标题");
        assert_eq!(existing["author"], "本地作者");
        assert_eq!(existing["publisher"], "本地出版社");
        assert_eq!(existing["description"], "本地简介");
        assert_eq!(existing["nsfw"], true);
        assert_eq!(existing["score"], 0.95);
        let genres: Vec<&str> = existing["genres"]
            .as_array()
            .expect("genres should stay an array")
            .iter()
            .map(|value| value.as_str().unwrap_or_default())
            .collect();
        assert_eq!(genres, vec!["R18", "中文", "漫画"]);
    }

    /// 写库时的题材清洗（问题 1 的最后一道闸）。
    ///
    /// 规则本身在 `metadata::tags`，这里钉的是"**这条路必须走清洗**"：
    /// 候选可能是从 7 天 TTL 的缓存里读出来的旧数据，新管线又完全不经过
    /// `cached_lookup` —— 没有这道闸，垃圾照样能落进 `metadata_json.genres`。
    #[test]
    fn apply_metadata_cleans_genres_before_writing() {
        let temp = tempfile::tempdir().unwrap();
        let conn = open_db(&temp.path().join("t.db")).unwrap();
        let work = get_or_create_work(&conn, "manga", "人形之国").unwrap();

        let mut candidate = crate::metadata::MetadataCandidate::new(
            "bangumi",
            "182183".to_string(),
            "人形之国".to_string(),
        );
        candidate.author = Some("弐瓶勉".to_string());
        candidate.year = Some(2017);
        candidate.publisher = Some("講談社".to_string());
        // 真实污染样本（work 218 的一部分）
        candidate.genres = [
            "弐瓶勉", "贰瓶勉", "2017", "讲谈社", "講談社", "连载中", "已完结", "連載中",
            "圣水:)", "22", "日本", "SF", "科幻", "废土", "战斗",
        ]
        .iter()
        .map(|value| value.to_string())
        .collect();

        apply_metadata(&conn, work, &candidate).unwrap();

        let genres = stored_genres(&conn, work);
        for junk in [
            "弐瓶勉", "贰瓶勉", "2017", "讲谈社", "講談社", "连载中", "已完结", "連載中",
            "22", "日本", "SF",
        ] {
            assert!(
                !genres.iter().any(|value| value == junk),
                "`{junk}` 不许落库，实际：{genres:?}"
            );
        }
        for keep in ["科幻", "废土", "战斗"] {
            assert!(genres.iter().any(|value| value == keep), "{keep} 必须留下");
        }
    }

    /// 「同一个人的名字占了 author / artist 两格」时，只留 author，
    /// 而且**必须显式把库里那条 artist 清掉** ——
    /// 合并规则是"非空才覆盖"，候选的 artist 为空并不等于库里的旧值会消失。
    ///
    /// 数据来自 work 218：库里 author=`弐瓶勉`、artist=`Nihei Tsutomu`（同一个人）。
    #[test]
    fn apply_metadata_clears_artist_when_it_is_the_author() {
        let temp = tempfile::tempdir().unwrap();
        let conn = open_db(&temp.path().join("t.db")).unwrap();
        let work = get_or_create_work(&conn, "manga", "人形之国").unwrap();

        // 第一次：mangadex 的 credit 里 author / artist 同名（自编自画）。
        let mut mangadex = crate::metadata::MetadataCandidate::new(
            "mangadex",
            "abc".to_string(),
            "APOSIMZ".to_string(),
        );
        mangadex.author = Some("Nihei Tsutomu".to_string());
        mangadex.artist = Some("Nihei Tsutomu".to_string());
        apply_metadata(&conn, work, &mangadex).unwrap();
        assert!(
            stored_string(&conn, work, "artist").is_none(),
            "自己写两次同一个名字也算同一个人，artist 要留空"
        );

        // 造出"库里已经躺着一条 artist"的现场（等价于改动之前写坏的数据）。
        let mut legacy = json!({});
        if let Some(text) = get_work_metadata_json(&conn, work).unwrap() {
            legacy = serde_json::from_str(&text).unwrap_or_else(|_| json!({}));
        }
        legacy["artist"] = json!("Nihei Tsutomu");
        conn.execute(
            "UPDATE works SET metadata_json = ?2 WHERE id = ?1",
            params![work, legacy.to_string()],
        )
        .unwrap();
        assert_eq!(
            stored_string(&conn, work, "artist").as_deref(),
            Some("Nihei Tsutomu")
        );

        // bangumi 的详情：作者 `弐瓶勉`，artist 为空、但已判为同一个人。
        let mut bangumi = crate::metadata::MetadataCandidate::new(
            "bangumi",
            "182183".to_string(),
            "人形之国".to_string(),
        );
        bangumi.author = Some("弐瓶勉".to_string());
        bangumi.artist_duplicates_author = true;
        apply_metadata(&conn, work, &bangumi).unwrap();

        assert_eq!(
            stored_string(&conn, work, "author").as_deref(),
            Some("弐瓶勉")
        );
        assert_eq!(
            stored_string(&conn, work, "artist"),
            None,
            "被判为同一个人的 artist 必须从库里清掉（宁可留空，也不要错）"
        );
    }

    /// 已有污染**自愈**：库里那一格已经被灌满垃圾时，下一次补全会把它洗干净。
    ///
    /// 为什么必须单独钉这条：`apply_metadata` 对 genres 是**取并集** ——
    /// 只洗候选那一段的话，库里的旧垃圾永远留着（实测 work 218 的 30 个值
    /// 就是这么活下来的，重跑补全也洗不掉）。
    #[test]
    fn apply_metadata_repairs_an_already_polluted_genres_field() {
        let temp = tempfile::tempdir().unwrap();
        let conn = open_db(&temp.path().join("t.db")).unwrap();
        let work = get_or_create_work(&conn, "manga", "人形之国").unwrap();

        // 造出改动之前的现场：metadata_json 里躺着洗都没洗过的 30 个值。
        let polluted = json!({
            "genres": [
                "弐瓶勉", "漫画", "科幻", "废土", "2017", "讲谈社", "战斗", "SF", "講談社",
                "连载中", "已完结", "圣水:)", "漫画系列", "一般向漫画", "連載中", "日本漫画",
                "複数巻", "末世", "希德尼亚的骑士", "日本", "短篇", "系列", "22", "贰瓶勉",
                "美少女", "热血", "冒险", "腰斩", "少年シリウス", "賽博朋克"
            ]
        });
        conn.execute(
            "UPDATE works SET metadata_json = ?2 WHERE id = ?1",
            params![work, polluted.to_string()],
        )
        .unwrap();

        // 下一次补全（bangumi 详情）
        let mut candidate = crate::metadata::MetadataCandidate::new(
            "bangumi",
            "182183".to_string(),
            "人形之国".to_string(),
        );
        candidate.author = Some("弐瓶勉".to_string());
        candidate.year = Some(2017);
        candidate.publisher = Some("講談社".to_string());
        apply_metadata(&conn, work, &candidate).unwrap();

        let genres = stored_genres(&conn, work);
        for junk in [
            "弐瓶勉", "贰瓶勉", "2017", "讲谈社", "講談社", "连载中", "已完结", "連載中",
            "希德尼亚的骑士", "圣水:)", "22", "日本", "SF",
        ] {
            assert!(
                !genres.iter().any(|value| value == junk),
                "`{junk}` 是旧垃圾，补全时要顺手洗掉，实际：{genres:?}"
            );
        }
        for keep in ["科幻", "废土", "賽博朋克", "战斗"] {
            assert!(genres.iter().any(|value| value == keep), "{keep} 必须留下");
        }
    }

    /// 反向约束：原作与作画是两个人时，artist 原样保留（不许顺手清）。
    #[test]
    fn apply_metadata_keeps_distinct_artist() {
        let temp = tempfile::tempdir().unwrap();
        let conn = open_db(&temp.path().join("t.db")).unwrap();
        let work = get_or_create_work(&conn, "manga", "作品").unwrap();

        let mut candidate =
            crate::metadata::MetadataCandidate::new("bangumi", "1".to_string(), "作品".to_string());
        candidate.author = Some("原作太郎".to_string());
        candidate.artist = Some("作画花子".to_string());
        apply_metadata(&conn, work, &candidate).unwrap();

        assert_eq!(
            stored_string(&conn, work, "artist").as_deref(),
            Some("作画花子")
        );
    }

    /// 读作品元数据里某个字符串字段（顺手把 null / 空串都当成"没有"）。
    fn stored_string(conn: &Connection, work_id: i64, field: &str) -> Option<String> {
        let text = get_work_metadata_json(conn, work_id).unwrap()?;
        let value: Value = serde_json::from_str(&text).ok()?;
        value
            .get(field)
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|text| !text.trim().is_empty())
    }

    /// 读作品元数据里的 genres（数组）。
    fn stored_genres(conn: &Connection, work_id: i64) -> Vec<String> {
        let Some(text) = get_work_metadata_json(conn, work_id).unwrap() else {
            return Vec::new();
        };
        serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|value| {
                value.get("genres").and_then(Value::as_array).map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
            })
            .unwrap_or_default()
    }

    #[test]
    fn filename_titles_are_detected() {
        assert!(title_looks_like_filename(
            "R18-nhentai-617865 - [Kyockcho] Kaede to Suzu ｜楓與鈴 (全)"
        ));
        assert!(title_looks_like_filename(
            "[Kyockcho] Kaede to Suzu ｜楓與鈴 (全) [Chinese] [Decensored] [Digital]"
        ));
        assert!(title_looks_like_filename("some_work_name"));
        assert!(!title_looks_like_filename("楓與鈴(全)"));
        assert!(!title_looks_like_filename("女友的真實樣貌"));
        assert!(!title_looks_like_filename("【我推的孩子】"));
    }
    // ─────────────────────────────────────────────────────────────
    // 网络失败延迟重试（2026-10-28）
    //
    // 用户原话：
    // > 我觉的得加上，如果因为梯子没开导致的问题，在接通梯子后要自动重试然后完善工作
    //
    // 下面三条守住这个行为。它们解决的是同一类事故：**用户关着梯子，
    // 把任务"重试用尽"变成永久放弃**。
    // ─────────────────────────────────────────────────────────────

    /// 建一个带 jobs 表的临时库，插一条任务。返回 `(连接, 临时目录)` ——
    /// 目录必须一起返回，否则目录被 drop 后库文件会被删掉。
    fn job_fixture(
        entity_id: &str,
        status: &str,
        error: Option<&str>,
        retry_count: i64,
    ) -> (Connection, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "wenman-deferjob-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let conn = open_db(&dir.join("wenman.db")).expect("打开库");
        conn.execute(
            "INSERT INTO jobs (job_type, entity_id, status, retry_count, max_retry,
                               error, created_at, updated_at)
             VALUES ('enrich', ?1, ?2, ?3, 5, ?4, ?5, ?5)",
            params![entity_id, status, retry_count, error, now_ms()],
        )
        .expect("插入任务");
        (conn, dir)
    }

    /// 往同一个库里再插一条 enrich 任务（`job_fixture` 每次会新建库）。
    fn job_fixture_extra(conn: &Connection, entity_id: &str, error: Option<&str>, retry_count: i64) {
        conn.execute(
            "INSERT INTO jobs (job_type, entity_id, status, retry_count, max_retry,
                               error, created_at, updated_at)
             VALUES ('enrich', ?1, 'failed', ?2, 5, ?3, ?4, ?4)",
            params![entity_id, retry_count, error, now_ms()],
        )
        .expect("插入任务");
    }

    /// `defer_job` 必须：回到 `pending`、**不涨** `retry_count`、设置 `next_run_at`。
    ///
    /// 为什么连刷 10 次：模拟"梯子关着，每轮调度都失败一次"。
    /// 改之前每轮 `retry_count += 1`，第 5 轮就永久放弃了。
    #[test]
    fn defer_job_keeps_retry_budget_and_reschedules() {
        let (conn, _dir) = job_fixture("42", "pending", None, 0);
        for _ in 0..10 {
            defer_job(&conn, "enrich", "42", "连接超时", 60_000).expect("defer");
        }
        let (status, retry_count, next_run_at, error): (String, i64, Option<i64>, Option<String>) =
            conn.query_row(
                "SELECT status, retry_count, next_run_at, error FROM jobs WHERE entity_id = '42'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("读回任务");

        assert_eq!(status, "pending", "网络失败必须回到 pending，不能判 failed");
        assert_eq!(
            retry_count, 0,
            "网络失败不许消耗重试预算（改了这里就退回到关一晚上梯子=永久放弃）"
        );
        assert!(next_run_at.is_some(), "要设置下次可跑时间，避免每 20 秒猛怼");
        assert!(
            error.expect("错误原因要留着").contains("超时"),
            "错误原因要保留，否则排查时看不出当时是网络问题"
        );
    }

    /// `next_job` 必须尊重 `next_run_at`；到期后立刻可跑。
    #[test]
    fn next_job_skips_jobs_scheduled_in_the_future() {
        let (conn, _dir) = job_fixture("42", "pending", None, 0);
        defer_job(&conn, "enrich", "42", "连接超时", 60_000).expect("defer");

        assert!(
            next_job(&conn, "enrich").expect("查任务").is_none(),
            "刚 defer 的任务不该立刻被选中"
        );

        // 把时间拨回过去，等价于"网络恢复了"
        conn.execute(
            "UPDATE jobs SET next_run_at = ?1 WHERE entity_id = '42'",
            params![now_ms() - 1_000],
        )
        .expect("拨时间");

        let picked = next_job(&conn, "enrich").expect("查任务");
        assert!(picked.is_some(), "到期后必须能重新被选中");
    }

    /// `revive_deferred_jobs` 只救"网络问题"那种失败，**不碰**真正的永久失败。
    ///
    /// 边界很重要：如果宽松到把"没找到匹配元数据"也复活，就会变成每轮都去查
    /// 一遍永远查不到的作品，白耗网络。
    #[test]
    fn revive_deferred_jobs_only_rescues_network_failures() {
        let (conn, _dir) = job_fixture("1", "failed", Some("连接超时（10 秒）"), 5);
        job_fixture_extra(&conn, "2", Some("所有检索源都没有匹配到这本作品"), 5);

        let revived = revive_deferred_jobs(&conn, "enrich", &["超时", "连接"]).expect("复活");
        assert_eq!(revived, 1, "只该救回 1 条（网络那条）");

        let status_of = |entity: &str| -> String {
            conn.query_row(
                "SELECT status FROM jobs WHERE entity_id = ?1",
                params![entity],
                |row| row.get(0),
            )
            .expect("读状态")
        };
        let retry_of = |entity: &str| -> i64 {
            conn.query_row(
                "SELECT retry_count FROM jobs WHERE entity_id = ?1",
                params![entity],
                |row| row.get(0),
            )
            .expect("读重试次数")
        };

        assert_eq!(status_of("1"), "pending", "网络失败那条要回到 pending");
        assert_eq!(retry_of("1"), 0, "重试预算要清零");
        assert_eq!(status_of("2"), "failed", "「没找到匹配」是永久失败，不该复活");
    }

}

// ─────────────────────────────────────────────────────────────────────────
// v19：视频（作品 / 分片 / 播放进度）
//
// 设计要点（和之前定的方案一致）：
//   * 一个视频 = 一个逻辑文件；**按字节**切成若干片，每片是频道里的一条消息；
//   * `video_parts.byte_start/byte_len` 记录这片在原文件里的区间，播放时按 offset
//     查表就能把「虚拟文件的第 N 个字节」映射回 `(message_id, 片内偏移)`；
//   * 不切容器、不转码 —— 所以 ≤1.9GB 的视频就是一片（part_no=0, byte_start=0）。
// ─────────────────────────────────────────────────────────────────────────

fn migrate_v19(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS video_items (
            id                INTEGER PRIMARY KEY AUTOINCREMENT,
            title             TEXT NOT NULL,
            intro             TEXT,
            cover_path        TEXT,
            duration_ms       INTEGER NOT NULL DEFAULT 0,
            width             INTEGER,
            height            INTEGER,
            codec             TEXT,
            size_bytes        INTEGER NOT NULL DEFAULT 0,
            source_path       TEXT,
            remote_channel_id INTEGER,
            status            TEXT NOT NULL DEFAULT 'local',
            created_at        INTEGER NOT NULL,
            updated_at        INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS video_parts (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            video_id    INTEGER NOT NULL REFERENCES video_items(id) ON DELETE CASCADE,
            part_no     INTEGER NOT NULL,
            channel_id  INTEGER NOT NULL,
            message_id  INTEGER NOT NULL,
            byte_start  INTEGER NOT NULL,
            byte_len    INTEGER NOT NULL,
            created_at  INTEGER NOT NULL,
            UNIQUE(video_id, part_no)
        );

        CREATE TABLE IF NOT EXISTS video_progress (
            video_id    INTEGER PRIMARY KEY REFERENCES video_items(id) ON DELETE CASCADE,
            position_ms INTEGER NOT NULL DEFAULT 0,
            updated_at  INTEGER NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_video_parts_video ON video_parts(video_id, part_no);
        ",
    )?;
    Ok(())
}

/// 一部视频（`video_items` 的一行，只带列表/详情需要的字段）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoItemRow {
    pub id: i64,
    pub title: String,
    pub intro: Option<String>,
    pub cover_path: Option<String>,
    pub duration_ms: i64,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub codec: Option<String>,
    pub size_bytes: i64,
    pub source_path: Option<String>,
    pub remote_channel_id: Option<i64>,
    pub status: String,
    pub created_at: i64,
    /// 已看进度（毫秒），来自 `video_progress`；0 表示没看过。
    pub position_ms: i64,
    /// 全设备累计观看数（来自「文漫·视频信息」频道）。
    pub views_total: i64,
    /// 硬规则：置顶（本机）。置顶的永远排在最前。
    pub pinned: bool,
    /// 硬规则：隐藏（本机）。隐藏的不进海报墙，但数据还在。
    pub hidden: bool,
    /// 最近一次播放时间（毫秒时间戳，0 = 没看过）。排序引擎的 F1。
    pub last_played_at: i64,
    /// 跨设备稳定身份（`doc#<doc_id>` 的数字形式；本地上传草稿为空）。
    /// v5.2 起排序打散/最终 tie-break 用它，保证 iOS/安卓结果一致。
    pub doc_id: Option<i64>,
    /// 共享视频封面消息号（有无封面是排序 F7 的跨设备一致依据）。
    pub cover_msg: Option<i64>,
}

/// 一片视频（一条 Telegram 消息 + 它在原文件里的字节区间）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoPartRow {
    pub part_no: i64,
    pub copy_no: i64,
    pub channel_id: i64,
    pub message_id: i32,
    pub byte_start: i64,
    pub byte_len: i64,
}

/// 随便挑一个足够大的分片（用于测速探测）。
pub fn sample_video_part(conn: &Connection) -> Result<Option<VideoPartRow>> {
    let mut statement = conn.prepare(
        "SELECT p.part_no, COALESCE(p.channel_id, 0), p.message_id, p.byte_start, p.byte_len
           FROM sync_video_part p
          WHERE p.byte_len > 2097152
          ORDER BY p.byte_len DESC LIMIT 1",
    )?;
    Ok(statement
        .query_row([], |row| {
            let message_id: i64 = row.get(2)?;
            Ok(VideoPartRow {
                part_no: row.get(0)?,
                copy_no: 0,
                channel_id: row.get(1)?,
                message_id: i32::try_from(message_id).unwrap_or(0),
                byte_start: row.get(3)?,
                byte_len: row.get(4)?,
            })
        })
        .optional()?)
}

pub fn insert_video_item(
    conn: &Connection,
    title: &str,
    size_bytes: i64,
    source_path: Option<&str>,
) -> Result<i64> {
    vlocal::insert_draft(conn, title, size_bytes, source_path)
}

pub fn set_video_meta(
    conn: &Connection,
    video_id: i64,
    duration_ms: i64,
    width: Option<i64>,
    height: Option<i64>,
    codec: Option<&str>,
) -> Result<()> {
    vlocal::set_meta(conn, video_id, duration_ms, width, height, codec)
}

pub fn set_video_remote_channel(conn: &Connection, video_id: i64, channel_id: i64) -> Result<()> {
    // v4：频道号跟着分片走（`sync_video_part.channel_id`），这里不再单独存。
    let _ = (conn, video_id, channel_id);
    Ok(())
}

/// 写入某一"份副本"的分片（`copy_no`：0=主，1+=备份）。
pub fn add_video_part_copy(
    conn: &Connection,
    video_id: i64,
    copy_no: i64,
    part_no: i64,
    channel_id: i64,
    message_id: i32,
    byte_start: i64,
    byte_len: i64,
) -> Result<()> {
    vlocal::add_backup_part(
        conn, video_id, copy_no, part_no, channel_id, message_id, byte_start, byte_len,
    )
}

/// 这部视频有几份副本。
pub fn video_copy_count(conn: &Connection, video_id: i64) -> Result<i64> {
    vlocal::copy_count(conn, video_id)
}

/// 某一份副本的坏标记（`state='broken'` 时播放会跳过它）。
pub fn mark_copy_state(
    conn: &Connection,
    video_id: i64,
    copy_no: i64,
    state: &str,
    error: Option<&str>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO video_copy_health (video_id, copy_no, state, last_error, checked_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(video_id, copy_no) DO UPDATE SET
            state = excluded.state,
            last_error = excluded.last_error,
            checked_at = excluded.checked_at",
        params![video_id, copy_no, state, error, now_ms()],
    )?;
    Ok(())
}

/// 哪些副本是坏的（`copy_no` 列表）。
pub fn broken_copies(conn: &Connection, video_id: i64) -> Result<Vec<i64>> {
    let mut statement = conn.prepare(
        "SELECT copy_no FROM video_copy_health WHERE video_id = ?1 AND state = 'broken'",
    )?;
    let mut rows = statement.query([video_id])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(row.get(0)?);
    }
    Ok(out)
}

pub fn add_video_part(
    conn: &Connection,
    video_id: i64,
    part_no: i64,
    channel_id: i64,
    message_id: i32,
    byte_start: i64,
    byte_len: i64,
) -> Result<()> {
    vlocal::add_part(conn, video_id, part_no, channel_id, message_id, byte_start, byte_len)
}

pub fn list_videos(conn: &Connection) -> Result<Vec<VideoItemRow>> {
    vlocal::list(conn)
}

/// 按预设排序（视频墙用）。四个预设与打分规则见 `crate::video_rank`。
pub fn list_videos_sorted(
    conn: &Connection,
    mode: crate::video_rank::SortMode,
) -> Result<Vec<VideoItemRow>> {
    let mut rows = vlocal::list(conn)?;
    crate::video_rank::sort_videos(&mut rows, mode);
    Ok(rows)
}

/// 置顶 / 隐藏（本机偏好，不同步）。传 `None` 表示这一项不动。
pub fn set_video_flags(
    conn: &Connection,
    video_ids: &[i64],
    pinned: Option<bool>,
    hidden: Option<bool>,
) -> Result<usize> {
    vlocal::set_flags(conn, video_ids, pinned, hidden)
}

/// 记一次"真的播放了"（`la`）。只在时间戳更大时更新：
/// 别的设备同步过来的旧时间不能把本机的新时间盖回去。
pub fn touch_video_played(conn: &Connection, video_id: i64, at_ms: i64) -> Result<()> {
    vlocal::touch_played(conn, video_id, at_ms)
}

/// 同步包里 `at`（加入时间）落到本机：老设备先入库的时间才是真正的"加入时间"。
/// 只在同步值有效（>0）且更新时改，避免把本机新建的条目改乱。
pub fn set_video_added_at(conn: &Connection, video_id: i64, at_ms: i64) -> Result<()> {
    vlocal::set_added_at(conn, video_id, at_ms)
}

/// 记下"这一行在哪个 gen 的同步包里出现过"（对账的确认水位）。
pub fn set_video_manifest_gen(conn: &Connection, video_id: i64, gen: i64) -> Result<()> {
    // v3 的 manifest 确认水位已退役（vmanifest 不再发布）。保留函数只为调用方兼容。
    let _ = (conn, video_id, gen);
    Ok(())
}

pub fn get_video(conn: &Connection, video_id: i64) -> Result<Option<VideoItemRow>> {
    vlocal::get(conn, video_id)
}

/// 这条频道消息是否还被别的视频记录引用。
///
/// 重复清理时用来判断"消息能不能删"：两条记录指向同一条消息是**同一份数据被登记了两次**，
/// 删消息会把真视频删掉（转存/同步包各建了一条行时就会出现）。
pub fn video_part_shared(conn: &Connection, video_id: i64, message_id: i32) -> Result<bool> {
    vlocal::part_shared(conn, video_id, message_id)
}

pub fn video_parts(conn: &Connection, video_id: i64) -> Result<Vec<VideoPartRow>> {
    let mut parts = vlocal::parts(conn, video_id)?;
    parts.extend(vlocal::backup_parts(conn, video_id)?);
    parts.sort_by_key(|part| (part.copy_no, part.part_no));
    Ok(parts)
}

pub fn set_video_progress(conn: &Connection, video_id: i64, position_ms: i64) -> Result<()> {
    vlocal::set_progress(conn, video_id, position_ms)
}

/// 写续播位置，并**显式指定**它的"写入时间"（A1）。
///
/// 应用远端同步来的位置时必须用这个，而不是 `set_video_progress`：
/// 后者写的是本机 `now()`，等于把一条"很早的进度"标成"刚刚更新"，
/// 之后任何旧包都盖不过它（P0-1 修的是"旧包别盖新本机"，这里修反向的记账）。
/// `updated_at_ms <= 0` 时退回 `now()`。
pub fn set_video_progress_at(
    conn: &Connection,
    video_id: i64,
    position_ms: i64,
    updated_at_ms: i64,
) -> Result<()> {
    vlocal::set_progress_at(conn, video_id, position_ms, updated_at_ms)
}

pub fn video_progress(conn: &Connection, video_id: i64) -> Result<i64> {
    vlocal::progress(conn, video_id)
}

pub fn set_video_cover(conn: &Connection, video_id: i64, cover_path: Option<&str>) -> Result<()> {
    vlocal::set_cover(conn, video_id, cover_path)
}

/// 阶段 14D：记录文件内容的 sha256（跨设备去重的稳定键）。
pub fn set_video_content_sha(conn: &Connection, video_id: i64, sha: &str) -> Result<()> {
    vlocal::set_content_sha(conn, video_id, sha)
}

/// 本机 v3 行的内容 sha（没有 = None）。
pub fn video_content_sha(conn: &Connection, video_id: i64) -> Result<Option<String>> {
    vlocal::content_sha(conn, video_id)
}

/// 按内容 sha 找**能播的**本地视频（跨设备去重用）。
///
/// 只认有分片、未删除的行：一条“建了行但没传完”的记录不能挡住新上传。
pub fn find_video_by_content_sha(conn: &Connection, sha: &str) -> Result<Option<i64>> {
    vlocal::id_by_sha(conn, sha)
}

/// 软删除 v3 行（v4 删除的 7 天撤销窗口内保留分片/封面）。
pub fn soft_delete_video_rows(conn: &Connection, video_id: i64) -> Result<()> {
    vlocal::soft_delete(conn, video_id)
}

/// 撤销软删除：把 status 恢复成 'remote'（有远端频道）或 'local'。
pub fn restore_video_rows(conn: &Connection, video_id: i64) -> Result<bool> {
    vlocal::restore(conn, video_id)
}
// ─────────────────────────────────────────────────────────────────────────
// v20：视频文件夹（自动上传）
// ─────────────────────────────────────────────────────────────────────────

fn migrate_v20(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS video_folders (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            path        TEXT NOT NULL UNIQUE,
            enabled     INTEGER NOT NULL DEFAULT 1,
            created_at  INTEGER NOT NULL
        );
        ",
    )?;
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────
// v21：接收频道（收件箱）与转存队列
// ─────────────────────────────────────────────────────────────────────────

fn migrate_v21(conn: &Connection) -> Result<()> {
    // 来源：folder（文件夹扫描）/ intake（收件箱转发）/ intake_link（链接）
    if !column_exists(conn, "video_items", "origin")? {
        conn.execute_batch("ALTER TABLE video_items ADD COLUMN origin TEXT;")?;
    }
    // Telegram 文件 id：跨频道唯一，用来去重（同一视频被转发两次只入库一次）
    if !column_exists(conn, "video_items", "doc_id")? {
        conn.execute_batch("ALTER TABLE video_items ADD COLUMN doc_id INTEGER;")?;
    }
    if !column_exists(conn, "video_items", "source_url")? {
        conn.execute_batch("ALTER TABLE video_items ADD COLUMN source_url TEXT;")?;
    }
    conn.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_video_items_doc ON video_items(doc_id);

        -- 转存队列：禁止转发的频道只能'下载再上传'，这里记进度和断点
        CREATE TABLE IF NOT EXISTS ingest_jobs (
            id                 INTEGER PRIMARY KEY AUTOINCREMENT,
            source_channel_id  INTEGER NOT NULL,
            source_message_id  INTEGER NOT NULL,
            document_id        INTEGER,
            title              TEXT,
            total_bytes        INTEGER NOT NULL DEFAULT 0,
            downloaded_bytes   INTEGER NOT NULL DEFAULT 0,
            state              TEXT NOT NULL DEFAULT 'pending',
            attempts           INTEGER NOT NULL DEFAULT 0,
            last_error         TEXT,
            video_id           INTEGER,
            created_at         INTEGER NOT NULL,
            updated_at         INTEGER NOT NULL,
            UNIQUE(source_channel_id, source_message_id)
        );
        ",
    )?;
    Ok(())
}

fn migrate_v29(conn: &Connection) -> Result<()> {
    // 同步包"确认水位"：这一行最后一次出现在哪个 gen 的同步包里（0 = 从没被确认过）。
    // 主设备发布的全量快照里没有它、且它以前被确认过 → 说明被删了，对账时清掉。
    if !column_exists(conn, "video_items", "manifest_gen")? {
        conn.execute_batch(
            "ALTER TABLE video_items ADD COLUMN manifest_gen INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    Ok(())
}

/// v30：多设备同步 v4 的本地表（设计文档 §10.1）+ `video_items.sync_key`。
///
/// 这一版**只建表、不接任何读写路径**：所有业务写仍然走 v3，等 P1 影子写入
/// 再接 `sync_op`。所以迁移里不能有"顺手改一行现有数据"的念头 —— 除了
/// `sync_key` 的纯回填（`doc_id` 已经存在，只是把它规范化成稳定键）。
///
/// 幂等是硬要求：模拟 v29 库的测试会把表删掉再重开，真实设备也可能在
/// 迁移中途被杀（`user_version` 没来得及写），下次启动会整段重跑。
/// 因此全部用 `IF NOT EXISTS` / `column_exists`，回填只补 `sync_key IS NULL`。
fn migrate_v33(conn: &Connection) -> Result<()> {
    /*
     * 频道身份：msg_id / 每作者 seq 都只在**单个频道内**有效。换频道（测试
     * 频道重建、以后生产频道重建）时，旧游标会让新频道的前几条段被静默跳过。
     *
     * 这里只建表；真正的"发现频道变了 → 清读状态"在
     * `sync_store::prepare_channel` 里做（它需要 old/new 两个 id 和当前标题）。
     *
     * 幂等：IF NOT EXISTS；重复执行不动已有行。
     */
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS sync_channel (
            partition  TEXT PRIMARY KEY,
            channel_id INTEGER NOT NULL,
            title      TEXT,
            updated_at INTEGER NOT NULL
        );
        "#,
    )?;
    Ok(())
}

/// v37：阶段 14A —— Telegram 凭据内置到 DB。
///
/// 单行表（`id = 1`）：一条设备/账号的 Telegram 配置。要求：
/// - `api_id / api_hash` 必填（写入前在应用层校验）；
/// - `proxy_url` 为空 = 跟随系统代理；
/// - `source` 记录来源（`json-import` / `ui` / `env` / `defaults`），迁移/报告能追溯；
/// - `channel_id / channel_title / upload_delay_ms / daily_limit` 是既有
///   `telegram.json` 字段，一并搬进来，避免"配置搬一半"。
///
/// 为什么不用 `settings` 表：这张表要保证"要么有一整份配置、要么没有"，
/// 单行 + NOT NULL 比 8 个散落的 key 更好校验，也不怕中途写一半。
fn migrate_v37(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS telegram_config (
            id            INTEGER PRIMARY KEY CHECK (id = 1),
            api_id        INTEGER NOT NULL,
            api_hash      TEXT    NOT NULL,
            proxy_url     TEXT,
            phone         TEXT,
            channel_id    INTEGER,
            channel_title TEXT,
            upload_delay_ms INTEGER NOT NULL DEFAULT 15000,
            daily_limit   INTEGER NOT NULL DEFAULT 0,
            source        TEXT    NOT NULL DEFAULT 'ui',
            updated_at    INTEGER NOT NULL DEFAULT 0
        );
        "#,
    )?;
    Ok(())
}

/// v38：阶段 14A-补 —— 代理候选（自动回退）。
///
/// `proxy_fallbacks` 存 JSON 数组（例如 `["http://127.0.0.1:7897","direct"]`）。
/// 主代理仍是 `proxy_url`；连接前按「主 → 备用 1..n → 直连」顺序探测，第一个
/// 能连到 Telegram 的胜出。加列用 `column_exists` 守卫，幂等。
fn migrate_v38(conn: &Connection) -> Result<()> {
    if !column_exists(conn, "telegram_config", "proxy_fallbacks")? {
        conn.execute_batch(
            "ALTER TABLE telegram_config ADD COLUMN proxy_fallbacks TEXT;",
        )?;
    }
    Ok(())
}

fn migrate_v39(conn: &Connection) -> Result<()> {
    /*
     * 阶段 14C：本地写点已经直接更新了 v4 投影，必须留一条 (dev, seq, idx)
     * 标记；频道回放同一条 op 时 `projection::apply` 直接跳过，避免 view+
     * 双计、title/cover/play 重复抢 order。
     *
     * 只加一张表，不动已有投影数据。
     */
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS sync_local_apply (
            dev        TEXT    NOT NULL,
            seq        INTEGER NOT NULL,
            idx        INTEGER NOT NULL,
            key        TEXT    NOT NULL,
            op         TEXT    NOT NULL,
            applied_at INTEGER NOT NULL,
            PRIMARY KEY (dev, seq, idx)
        );
        CREATE INDEX IF NOT EXISTS idx_sync_local_apply_key
            ON sync_local_apply(key);
        "#,
    )?;
    Ok(())
}

/// v40：阶段 14D —— 视频域收口（内容寻址 + alias + undel 7 天 + 清理）。
///
/// 只新增列/表，不改已有数据；所有加列都走 `column_exists`，幂等。
fn migrate_v40(conn: &Connection) -> Result<()> {
    // ① 内容寻址：文件 sha256 是跨设备去重的稳定键。
    if !column_exists(conn, "video_items", "content_sha")? {
        conn.execute_batch("ALTER TABLE video_items ADD COLUMN content_sha TEXT;")?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_video_items_content_sha
             ON video_items(content_sha);",
    )?;

    for (column, definition) in [
        ("sha", "TEXT"),
        ("alias_of", "TEXT"),
        ("deleted_at", "INTEGER NOT NULL DEFAULT 0"),
        ("parts_purged", "INTEGER NOT NULL DEFAULT 0"),
        ("cover_dev", "TEXT"),
    ] {
        if !column_exists(conn, "sync_video", column)? {
            conn.execute_batch(&format!(
                "ALTER TABLE sync_video ADD COLUMN {column} {definition};"
            ))?;
        }
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_sync_video_sha ON sync_video(sha);
         CREATE INDEX IF NOT EXISTS idx_sync_video_alias ON sync_video(alias_of);",
    )?;

    // ② 分片的“上传者设备”：清理时只删本机上传的消息（可证明归属）。
    if !column_exists(conn, "sync_video_part", "dev")? {
        conn.execute_batch("ALTER TABLE sync_video_part ADD COLUMN dev TEXT;")?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_sync_video_part_dev
             ON sync_video_part(dev);",
    )?;

    // ③ alias 账本：重复 key 的合并关系（保留数据，只隐藏重复项）。
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS sync_video_alias (
            alias_key  TEXT PRIMARY KEY,
            master_key TEXT NOT NULL,
            sha        TEXT,
            created_at INTEGER NOT NULL,
            reason     TEXT NOT NULL DEFAULT 'same-content'
        );
        CREATE INDEX IF NOT EXISTS idx_sync_video_alias_master
            ON sync_video_alias(master_key);
        "#,
    )?;

    // ④ 本机协议版本：老库补成当前版本；缺失时门禁按 0（旧设备）保守处理。
    conn.execute(
        "INSERT OR IGNORE INTO settings (key, value, updated_at)
         VALUES ('sync.proto', '4', 0)",
        [],
    )?;
    Ok(())
}

/// v41：阶段 15E —— 本机「源文件缺失」标记。
///
/// 只新增一张**本机**表：v4 主分片消息被删、又没有本地原文件和备份副本时，
/// 播放层把 `BROKEN_NO_SOURCE` 记在这里，书架/播放面板能明确说"源文件缺失"，
/// 而不是每次重试都只得到一条 NO_BACKUP。
///
/// 边界：
/// - 不参与同步（不进 v4 投影、不发 op、不写 Telegram）；
/// - 不删除/不修改任何视频行；删除仍走 `video_delete`（软删除 + 7 天可撤销）；
/// - 重新导入/本地文件回来后由播放层清掉标记。
fn migrate_v41(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS video_source_state (
            video_id  INTEGER PRIMARY KEY,
            code      TEXT NOT NULL,
            detail    TEXT NOT NULL DEFAULT '',
            doc_key   TEXT,
            noted_at  INTEGER NOT NULL
        );
        "#,
    )?;
    Ok(())
}

/// 一条本机视频源状态（15E：`BROKEN_NO_SOURCE`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VideoSourceStateRow {
    pub video_id: i64,
    pub code: String,
    pub detail: String,
    pub doc_key: Option<String>,
    pub noted_at: i64,
}

/// 记/更新一条本机源状态（幂等，只写本机表）。
pub fn set_video_source_state(
    conn: &Connection,
    video_id: i64,
    code: &str,
    detail: &str,
) -> Result<()> {
    vlocal::set_state(conn, video_id, code, detail)
}

/// 读一条本机源状态。
pub fn video_source_state(
    conn: &Connection,
    video_id: i64,
) -> Result<Option<VideoSourceStateRow>> {
    vlocal::state(conn, video_id)
}

/// 清掉一条本机源状态（重新导入/可播后）。
pub fn clear_video_source_state(conn: &Connection, video_id: i64) -> Result<usize> {
    vlocal::clear_state(conn, video_id)
}

/// 列出所有本机源状态（书架角标/诊断用；只读）。
pub fn list_video_source_states(conn: &Connection) -> Result<Vec<VideoSourceStateRow>> {
    vlocal::states(conn)
}

#[cfg(test)]
mod source_state_tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn broke_no_source_marker_round_trips_and_never_touches_video_rows() {
        let dir = tempdir().expect("临时目录");
        let conn = open_db(&dir.path().join("wenman.db")).expect("开库");
        let id = insert_video_item(&conn, "缺源视频", 1234, None).expect("视频");
        set_video_doc_id(&conn, id, 77).expect("doc_id");
        let before: (String, String) = conn
            .query_row(
                "SELECT status, key FROM sync_video_local WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("读行");

        set_video_source_state(&conn, id, "BROKEN_NO_SOURCE", "主分片 msg=335 缺失")
            .expect("记标记");
        let row = video_source_state(&conn, id).expect("读标记").expect("有标记");
        assert_eq!(row.code, "BROKEN_NO_SOURCE");
        assert_eq!(row.doc_key.as_deref(), Some("doc#77"));
        assert!(row.detail.contains("335"));
        assert!(row.noted_at > 0);

        // 幂等：再记一次只是更新，不会插出第二行。
        set_video_source_state(&conn, id, "BROKEN_NO_SOURCE", "再确认").expect("再记");
        assert_eq!(list_video_source_states(&conn).expect("列表").len(), 1);

        // 标记不动视频行（不删、不改状态、不改 key）。
        let after: (String, String) = conn
            .query_row(
                "SELECT status, key FROM sync_video_local WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("读行");
        assert_eq!(before, after, "标记不能改视频行");

        assert_eq!(clear_video_source_state(&conn, id).expect("清标记"), 1);
        assert!(video_source_state(&conn, id).expect("读标记").is_none());
        assert!(list_video_source_states(&conn).expect("列表").is_empty());
    }

    #[test]
    fn local_only_video_gets_a_marker_without_a_doc_key() {
        let dir = tempdir().expect("临时目录");
        let conn = open_db(&dir.path().join("wenman.db")).expect("开库");
        let id = insert_video_item(&conn, "本地-only", 99, None).expect("视频");
        set_video_source_state(&conn, id, "BROKEN_NO_SOURCE", "没有原文件").expect("记标记");
        let row = video_source_state(&conn, id).expect("读标记").expect("有标记");
        assert!(row.doc_key.is_none(), "无 doc_id 时 doc_key 必须是 NULL");
    }

    #[test]
    fn schema_version_is_50_and_the_local_tables_exist() {
        let dir = tempdir().expect("临时目录");
        let conn = open_db(&dir.path().join("wenman.db")).expect("开库");
        assert_eq!(user_version(&conn).expect("版本"), 50);
        assert_eq!(SCHEMA_VERSION, 50);
        for table in [
            "sync_video_local",
            "sync_video_local_state",
            "sync_video_part_backup",
            "sync_v5_video_activity",
            "audio_album_ids",
        ] {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [table],
                    |row| row.get(0),
                )
                .expect("查表");
            assert_eq!(count, 1, "缺表 {table}");
        }
        // v3 归档表还在（只读，不删）
        let legacy: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'video_source_state'",
                [],
                |row| row.get(0),
            )
        .expect("查旧表");
        assert_eq!(legacy, 1);
        // v48：audio_works 有 album_uid 列（v5.1 稳定专辑身份）。
        let album_uid_column: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('audio_works') WHERE name = 'album_uid'",
                [],
                |row| row.get(0),
            )
            .expect("查列");
        assert_eq!(album_uid_column, 1, "v48 要给 audio_works 加 album_uid");
    }

    #[test]
    fn v47_audio_uid_backfill_is_idempotent() {
        let dir = tempdir().expect("临时目录");
        let conn = open_db(&dir.path().join("wenman.db")).expect("开库");
        let work = insert_audio_work(&conn, AUDIO_KIND_MUSIC, "测试专辑", Some("歌手")).expect("建专辑");
        let asset = upsert_audio_asset(
            &conn,
            work,
            AUDIO_UNIT_TRACK,
            "song.flac",
            "",
            100,
            None,
            None,
            None,
            None,
            None,
            None,
            Some("歌手"),
            Some("歌曲"),
            None,
            None,
        )
        .expect("写曲目");
        conn.execute(
            "UPDATE audio_assets SET uid = NULL WHERE id = ?1",
            params![asset],
        )
        .expect("清空 uid");
        migrate_v47(&conn).expect("补 uid");
        let uid: String = conn
            .query_row("SELECT uid FROM audio_assets WHERE id = ?1", params![asset], |row| row.get(0))
            .expect("读 uid");
        assert_eq!(uid.len(), 32, "24 位随机 + 8 位 id");
        migrate_v47(&conn).expect("再次迁移应幂等");
        let uid_again: String = conn
            .query_row("SELECT uid FROM audio_assets WHERE id = ?1", params![asset], |row| row.get(0))
            .expect("读 uid");
        assert_eq!(uid_again, uid);
        let columns: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('audio_assets')
                 WHERE name IN ('uid','song_key','source_preferred','duplicate_of','file_mtime')",
                [],
                |row| row.get(0),
            )
            .expect("查列");
        assert_eq!(columns, 5);
    }

    /// v48：v5.1 音频专辑稳定身份迁移。
    ///
    /// 覆盖：旧 key → 确定性 uid、软删重建/重复活跃拿独立 uid、映射表只插不改、
    /// 迁移后新作品保持 NULL（由桥分配随机 uid）、重复开库幂等、跨设备一致。
    #[test]
    fn v48_audio_album_uid_migration_is_deterministic_and_idempotent() {
        fn read_uid(conn: &Connection, id: i64) -> Option<String> {
            conn.query_row(
                "SELECT album_uid FROM audio_works WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .expect("读 album_uid")
        }

        let dir = tempdir().expect("临时目录");
        let path = dir.path().join("wenman.db");
        let (w_deleted_a, w_active_a, w_active_b, w_dup_a) = {
            let conn = open_db(&path).expect("开库");
            let w_deleted_a =
                insert_audio_work(&conn, AUDIO_KIND_MUSIC, "专辑甲", Some("歌手")).expect("建专辑");
            // 旧 v5 里“删除后重建同名专辑”：先软删再建一张同 key 的活跃作品。
            delete_audio_work(&conn, w_deleted_a).expect("软删");
            let w_active_a =
                insert_audio_work(&conn, AUDIO_KIND_MUSIC, "专辑甲", Some("歌手")).expect("重建");
            let w_active_b =
                insert_audio_work(&conn, AUDIO_KIND_MUSIC, "专辑乙", None).expect("建专辑");
            let w_dup_a =
                insert_audio_work(&conn, AUDIO_KIND_MUSIC, "专辑甲", Some("歌手")).expect("重复活跃");
            // 模拟 v47 旧库：清空 album_uid / 映射表，退回 user_version=47。
            conn.execute("UPDATE audio_works SET album_uid = NULL", [])
                .expect("清 uid");
            conn.execute("DELETE FROM audio_album_ids", [])
                .expect("清映射");
            set_user_version(&conn, 47).expect("退版本");
            (w_deleted_a, w_active_a, w_active_b, w_dup_a)
        };
        let legacy_a = audio_album_legacy_key(AUDIO_KIND_MUSIC, "专辑甲", Some("歌手"));
        let legacy_b = audio_album_legacy_key(AUDIO_KIND_MUSIC, "专辑乙", None);
        let expected_a = audio_album_uid_from_legacy_key(&legacy_a);
        let expected_b = audio_album_uid_from_legacy_key(&legacy_b);
        assert!(
            is_audio_album_uid_key(&format!("album:{expected_a}")),
            "旧 key 的固定 uid 必须是 UUID 形式"
        );
        assert!(!is_audio_album_uid_key(&legacy_a), "旧 key 是 64 位 hash，不带连字符");
        assert_ne!(expected_a, expected_b);
        assert_eq!(
            expected_a, audio_album_uid_from_legacy_key(&legacy_a),
            "确定性派生必须稳定"
        );
        assert_eq!(expected_a.len(), 36);
        assert_eq!(expected_a.as_bytes()[14], b'5', "版本位应为 UUIDv5 风格");
        assert!(matches!(expected_a.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));

        let conn = open_db(&path).expect("重开库跑 v48");
        assert_eq!(user_version(&conn).expect("版本"), SCHEMA_VERSION);
        // 同组里软删的更早存在拿旧 key 的固定 uid；活跃重建/重复活跃拿独立新 uid。
        assert_eq!(
            read_uid(&conn, w_deleted_a).as_deref(),
            Some(expected_a.as_str())
        );
        assert_eq!(
            read_uid(&conn, w_active_b).as_deref(),
            Some(expected_b.as_str())
        );
        let rebuilt = read_uid(&conn, w_active_a).expect("重建专辑有 uid");
        let dup = read_uid(&conn, w_dup_a).expect("重复专辑有 uid");
        assert_ne!(rebuilt, expected_a, "删除后重建不能复用旧 key 的 uid");
        assert_ne!(dup, expected_a);
        assert_ne!(rebuilt, dup);
        assert!(is_audio_album_uid_key(&format!("album:{rebuilt}")));
        // 映射表：旧 key 永远映射到固定 uid，只插不改。
        assert_eq!(
            audio_album_uid_by_legacy_key(&conn, &legacy_a)
                .expect("查映射")
                .as_deref(),
            Some(expected_a.as_str())
        );
        assert_eq!(
            audio_album_uid_by_legacy_key(&conn, &legacy_b)
                .expect("查映射")
                .as_deref(),
            Some(expected_b.as_str())
        );
        assert_eq!(
            audio_album_legacy_key_by_uid(&conn, &expected_a)
                .expect("逆查")
                .as_deref(),
            Some(legacy_a.as_str())
        );
        // ensure 幂等：同一旧 key 永远同一 uid。
        assert_eq!(
            ensure_audio_album_legacy_mapping(&conn, &legacy_a).expect("映射"),
            expected_a
        );
        // record 不覆盖已有映射。
        assert_eq!(
            record_audio_album_legacy_mapping(&conn, &legacy_a, "00000000-0000-4000-8000-000000000000")
                .expect("只插不改"),
            expected_a
        );
        // 随机 uid 是 UUIDv4 且不重复。
        let random_a = new_audio_album_uid(&conn).expect("随机 uid");
        let random_b = new_audio_album_uid(&conn).expect("随机 uid");
        assert!(is_audio_album_uid_key(&format!("album:{random_a}")));
        assert_eq!(random_a.as_bytes()[14], b'4', "随机 uid 应为 UUIDv4");
        assert_ne!(random_a, random_b);
        // 迁移后新建的作品保持 NULL（由 v5.1 音频桥分配随机 uid）。
        let w_new = insert_audio_work(&conn, AUDIO_KIND_MUSIC, "专辑丙", None).expect("新作品");
        assert_eq!(read_uid(&conn, w_new), None);
        drop(conn);

        // 重开库（v48 已跑过）不再改变已分配 uid。
        let conn = open_db(&path).expect("再次开库");
        assert_eq!(
            read_uid(&conn, w_deleted_a).as_deref(),
            Some(expected_a.as_str())
        );
        assert_eq!(
            read_uid(&conn, w_active_b).as_deref(),
            Some(expected_b.as_str())
        );
        assert_eq!(read_uid(&conn, w_active_a).as_deref(), Some(rebuilt.as_str()));
        drop(conn);

        // 另一台设备迁移同一旧库：同一旧 key 必须得到同一 uid（跨设备收敛）。
        let other_dir = tempdir().expect("另一台设备");
        let other_path = other_dir.path().join("wenman.db");
        let work = {
            let other = open_db(&other_path).expect("开库");
            let work =
                insert_audio_work(&other, AUDIO_KIND_MUSIC, "专辑甲", Some("歌手")).expect("建专辑");
            other
                .execute("UPDATE audio_works SET album_uid = NULL", [])
                .expect("清 uid");
            other.execute("DELETE FROM audio_album_ids", []).expect("清映射");
            set_user_version(&other, 47).expect("退版本");
            work
        };
        let other = open_db(&other_path).expect("重开");
        assert_eq!(
            read_uid(&other, work).as_deref(),
            Some(expected_a.as_str()),
            "不同设备迁移同一旧 key 必须得到同一 uid"
        );
    }

    /// v46：分片加 `order` + 影子分片清理。
    ///
    /// 真机数据长这样（`V (5)`）：`p0 = msg 1889 @0+101795692`，外加一条
    /// `p1 = msg 1869 @101795692+101795692` —— 起点正好在文件末尾、长度又等于
    /// 整个文件，是「两台设备各转存一次、冲突后被追加」的产物，永远读不到。
    #[test]
    fn migrate_v46_adds_part_order_and_drops_shadow_parts() {
        let dir = tempdir().expect("临时目录");
        let path = dir.path().join("wenman.db");
        {
            let conn = open_db(&path).expect("开库");
            conn.execute(
                "INSERT INTO sync_video_local (key, title, size_bytes) VALUES ('doc#9', '影子片', 1000)",
                [],
            )
            .expect("本机行");
            // 真分片：0..1000
            conn.execute(
                "INSERT INTO sync_video_part
                     (key, part_no, channel_id, message_id, byte_start, byte_len)
                 VALUES ('doc#9', 0, -100, 1889, 0, 1000)",
                [],
            )
            .expect("真分片");
            // 影子分片：1000..2000，起点 = 文件末尾
            conn.execute(
                "INSERT INTO sync_video_part
                     (key, part_no, channel_id, message_id, byte_start, byte_len)
                 VALUES ('doc#9', 1, -100, 1869, 1000, 1000)",
                [],
            )
            .expect("影子分片");
            // 另一部片：多分片且合法（起点在文件内），不能被误删
            conn.execute(
                "INSERT INTO sync_video_local (key, title, size_bytes) VALUES ('doc#10', '正常多分片', 2500)",
                [],
            )
            .expect("本机行 2");
            conn.execute(
                "INSERT INTO sync_video_part
                     (key, part_no, channel_id, message_id, byte_start, byte_len)
                 VALUES ('doc#10', 1, -100, 1901, 2000, 500)",
                [],
            )
            .expect("正常第二片");
            // 退回 v45，让重开库时重跑 v46。
            set_user_version(&conn, 45).expect("退版本");
        }
        let conn = open_db(&path).expect("重开库跑迁移");
        assert_eq!(user_version(&conn).expect("版本"), SCHEMA_VERSION);

        let order_column: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('sync_video_part') WHERE name = 'order'",
                [],
                |row| row.get(0),
            )
            .expect("查列");
        assert_eq!(order_column, 1, "v46 要给 sync_video_part 加 order");

        let shadow: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_part WHERE key = 'doc#9' AND part_no = 1",
                [],
                |row| row.get(0),
            )
            .expect("查影子分片");
        assert_eq!(shadow, 0, "起点在文件末尾的影子分片要删掉");

        let real: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_part WHERE key = 'doc#9' AND part_no = 0",
                [],
                |row| row.get(0),
            )
            .expect("查真分片");
        assert_eq!(real, 1, "真分片不能动");

        let legit_tail: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_video_part WHERE key = 'doc#10' AND part_no = 1",
                [],
                |row| row.get(0),
            )
            .expect("查正常第二片");
        assert_eq!(legit_tail, 1, "起点在文件内的多分片不能被误删");

        // 影子分片不是白扔：形状能对上主分片的，转成 part_no=0 的备份副本。
        let backup: (i64, i64, i64, i64) = conn
            .query_row(
                "SELECT part_no, copy_no, message_id, byte_len
                   FROM sync_video_part_backup WHERE key = 'doc#9'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("影子分片要转成备份副本");
        assert_eq!(
            backup,
            (0, 1, 1869, 1000),
            "转成主分片 part_no=0 的备份，覆盖整个文件"
        );
    }
}

fn migrate_v36(conn: &Connection) -> Result<()> {
    /*
     * Stage 12A：bootstrap / partial cp。
     *
     * - v3 的 `views_total` 不是 v4 op：落到 `views_base`，显示时 base + v4 增量；
     * - v3 的 `position_ms` 不是 per-device op：落到 `play_base_ms`；
     * - `cp_partial/cp_incomplete` 记录最近一次应用 cp 的可信度，状态页/诊断能看到。
     *
     * 全部 column_exists 守卫；不建 checkpoint/root/head 表。
     */
    for column in ["views_base", "play_base_ms"] {
        if !column_exists(conn, "sync_video", column)? {
            conn.execute_batch(&format!(
                "ALTER TABLE sync_video ADD COLUMN {column} INTEGER NOT NULL DEFAULT 0;"
            ))?;
        }
    }
    for column in ["cp_partial", "cp_incomplete"] {
        if !column_exists(conn, "sync_partition_state", column)? {
            conn.execute_batch(&format!(
                "ALTER TABLE sync_partition_state ADD COLUMN {column} INTEGER NOT NULL DEFAULT 0;"
            ))?;
        }
    }
    Ok(())
}

fn migrate_v35(conn: &Connection) -> Result<()> {
    /*
     * Stage 11：P2-B 前置。
     *
     * 1) meta 的 duration/width/height 各自 LWW（单 `meta_order` 会挡住另一个
     *    字段的低 order 更新）；
     * 2) `sync_partition_state.cp_gen`：本地最近一次应用的 checkpoint 代数
     *    （cp 消息号 / basis / state_hash 已在 v30 的 cp_msg/cp_basis/state_hash）。
     *
     * 加列全部走 column_exists，幂等；不建 checkpoint/root/head 表。
     */
    for column in ["duration_order", "width_order", "height_order"] {
        if !column_exists(conn, "sync_video", column)? {
            conn.execute_batch(&format!(
                "ALTER TABLE sync_video ADD COLUMN {column} INTEGER NOT NULL DEFAULT 0;"
            ))?;
        }
    }
    if !column_exists(conn, "sync_partition_state", "cp_gen")? {
        conn.execute_batch(
            "ALTER TABLE sync_partition_state ADD COLUMN cp_gen INTEGER NOT NULL DEFAULT 0;",
        )?;
    }

    // 旧数据回填：v34 只有 meta_order，把已存在的字段 order 继承过来；
    // 只补 0，重复执行不会覆盖后续写入。
    conn.execute_batch(
        r#"
        UPDATE sync_video
           SET duration_order = meta_order
         WHERE duration_ms IS NOT NULL AND duration_order = 0 AND meta_order > 0;
        UPDATE sync_video
           SET width_order = meta_order
         WHERE width IS NOT NULL AND width_order = 0 AND meta_order > 0;
        UPDATE sync_video
           SET height_order = meta_order
         WHERE height IS NOT NULL AND height_order = 0 AND meta_order > 0;
        "#,
    )?;
    Ok(())
}

fn migrate_v34(conn: &Connection) -> Result<()> {
    /*
     * P2-A：视频域的 **base 投影**（只由已应用 op 写）。
     *
     * 与 v3 的 `video_items` / `video_parts` / `video_progress` / `video_views`
     * 物理分开：P2-A 只把 v4 的投影落到这里，不切读、不双写，v3 读写一行不动。
     *
     * 表结构故意只覆盖 v4 已有的 op：title/view+/play/del/undel/add/part/meta/cover。
     * 不建 checkpoint/root/head（P2-B 才做）。
     *
     * `order` 是 SQL 关键字，列名用双引号；查询里同样要引号。
     * 幂等：IF NOT EXISTS。
     */
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS sync_video (
            key          TEXT PRIMARY KEY,
            doc_id       INTEGER,
            title        TEXT,
            title_order  INTEGER NOT NULL DEFAULT 0,
            duration_ms  INTEGER,
            width        INTEGER,
            height       INTEGER,
            cover_msg    INTEGER,
            cover_sha    TEXT,
            state_msg    INTEGER,
            deleted_order INTEGER NOT NULL DEFAULT 0,
            -- del/undel 的寄存器值：1=已删，0=未删（只有更大的 deleted_order 能改）
            deleted      INTEGER NOT NULL DEFAULT 0,
            meta_order   INTEGER NOT NULL DEFAULT 0,
            cover_order  INTEGER NOT NULL DEFAULT 0,
            updated_at   INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_sync_video_doc ON sync_video(doc_id);

        CREATE TABLE IF NOT EXISTS sync_video_part (
            key         TEXT    NOT NULL,
            part_no     INTEGER NOT NULL,
            channel_id  INTEGER,
            message_id  INTEGER NOT NULL,
            byte_start  INTEGER NOT NULL,
            byte_len    INTEGER NOT NULL,
            PRIMARY KEY (key, part_no)
        );

        CREATE TABLE IF NOT EXISTS sync_video_views (
            key TEXT    NOT NULL,
            dev TEXT    NOT NULL,
            n   INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (key, dev)
        );

        CREATE TABLE IF NOT EXISTS sync_video_play (
            key     TEXT    NOT NULL,
            dev     TEXT    NOT NULL,
            pos_ms  INTEGER NOT NULL,
            "order" INTEGER NOT NULL,
            PRIMARY KEY (key, dev)
        );
        "#,
    )?;
    Ok(())
}

fn migrate_v32(conn: &Connection) -> Result<()> {
    /*
     * F6：每 (partition, dev) 一条 seq 高水位。
     *
     * 为什么不能用 `MAX(seq)+1`：purge 掉已发的 op 之后 MAX 会回落，新 op 就会
     * **重用旧 seq** —— 对端按 seq 判连续性，会把它当成重复段直接丢掉。
     * 高水位只增不减，分配过的号永不重用（允许空洞，不允许撞号）。
     */
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS sync_seq (
            partition TEXT    NOT NULL,
            dev       TEXT    NOT NULL,
            -- 已分配到的最大 seq（第一次分配前 = 库里已有的最大 seq）
            seq_hw    INTEGER NOT NULL,
            PRIMARY KEY (partition, dev)
        );
        "#,
    )?;
    // 老库按现有 op 播种，避免第一次分配从 1 重新开始撞上历史号。
    conn.execute(
        "INSERT OR IGNORE INTO sync_seq (partition, dev, seq_hw)
         SELECT partition, dev, MAX(seq) FROM sync_op GROUP BY partition, dev",
        [],
    )?;
    Ok(())
}

fn migrate_v31(conn: &Connection) -> Result<()> {
    // 已 seal 的段：`segment_id` 指向 draft（= 段内第一条 op 的 seq），
    // `sealed_at` 是 seal 时刻（毫秒，调用方注入，只用于诊断/超时）。
    if !column_exists(conn, "sync_op", "segment_id")? {
        conn.execute_batch("ALTER TABLE sync_op ADD COLUMN segment_id INTEGER;")?;
    }
    if !column_exists(conn, "sync_op", "sealed_at")? {
        conn.execute_batch("ALTER TABLE sync_op ADD COLUMN sealed_at INTEGER;")?;
    }
    conn.execute_batch(
        r#"
        -- 段草稿：seal 之后、发送成功之前的唯一真相。重发读它，不重新编码，
        -- 所以"同一条段重发"的字节一定一致（否则对端会当成两个段）。
        CREATE TABLE IF NOT EXISTS sync_segment_draft (
            partition  TEXT    NOT NULL,
            dev        TEXT    NOT NULL,
            segment_id INTEGER NOT NULL,
            first_seq  INTEGER NOT NULL,
            last_seq   INTEGER NOT NULL,
            count      INTEGER NOT NULL,
            bytes      BLOB    NOT NULL,
            sha        TEXT    NOT NULL,
            created_at INTEGER NOT NULL,
            PRIMARY KEY (partition, dev, segment_id)
        );
        CREATE INDEX IF NOT EXISTS idx_sync_segment_draft_time
            ON sync_segment_draft(partition, dev, segment_id);
        "#,
    )?;
    Ok(())
}

fn migrate_v30(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        -- 1) 待发/已发操作（本地日志；发送成功后保留一段时间用于诊断）
        CREATE TABLE IF NOT EXISTS sync_op (
            partition   TEXT    NOT NULL,
            dev         TEXT    NOT NULL,
            seq         INTEGER NOT NULL,
            idx         INTEGER NOT NULL,
            op          TEXT    NOT NULL,
            entity      TEXT    NOT NULL,
            key         TEXT    NOT NULL,
            field       TEXT,
            value       TEXT    NOT NULL,
            authored_at INTEGER NOT NULL,
            state       TEXT    NOT NULL,
            msg_id      INTEGER,
            created_at  INTEGER NOT NULL,
            PRIMARY KEY (partition, dev, seq, idx)
        );
        CREATE INDEX IF NOT EXISTS idx_sync_op_pending ON sync_op(partition, state, seq);

        -- 2) 已见段（去重/诊断）
        CREATE TABLE IF NOT EXISTS sync_segment (
            partition TEXT    NOT NULL,
            msg_id    INTEGER NOT NULL,
            dev       TEXT    NOT NULL,
            first_seq INTEGER NOT NULL,
            last_seq  INTEGER NOT NULL,
            count     INTEGER NOT NULL,
            sha       TEXT    NOT NULL,
            date      INTEGER NOT NULL,
            applied   INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (partition, msg_id)
        );

        -- 3) 每设备游标（每分区）
        CREATE TABLE IF NOT EXISTS sync_cursor (
            partition  TEXT    NOT NULL,
            dev        TEXT    NOT NULL,
            last_seq   INTEGER NOT NULL DEFAULT 0,
            last_sha   TEXT    NOT NULL DEFAULT '',
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (partition, dev)
        );

        -- 8) 分区级读取状态（频道级水位，解决"安静分区被热闹分区饿死"）
        CREATE TABLE IF NOT EXISTS sync_partition_state (
            partition  TEXT PRIMARY KEY,
            scan_msg    INTEGER NOT NULL DEFAULT 0,
            basis_msg   INTEGER NOT NULL DEFAULT 0,
            head_id     INTEGER,
            head_gen    INTEGER NOT NULL DEFAULT 0,
            head_epoch  INTEGER NOT NULL DEFAULT 0,
            cp_msg      INTEGER NOT NULL DEFAULT 0,
            cp_basis    INTEGER NOT NULL DEFAULT 0,
            state_hash  TEXT,
            updated_at  INTEGER NOT NULL
        );

        -- 9) 缺口（坏段/手删段；未补齐前不得越过）
        CREATE TABLE IF NOT EXISTS sync_hole (
            partition    TEXT    NOT NULL,
            dev          TEXT    NOT NULL,
            expected_seq INTEGER NOT NULL,
            msg_id       INTEGER NOT NULL,
            sha          TEXT    NOT NULL,
            created_at   INTEGER NOT NULL,
            PRIMARY KEY (partition, dev, expected_seq)
        );

        -- 4) head 缓存（每分区一条）
        CREATE TABLE IF NOT EXISTS sync_head (
            partition  TEXT PRIMARY KEY,
            msg_id     INTEGER,
            gen        INTEGER NOT NULL DEFAULT 0,
            cp_msg     INTEGER NOT NULL DEFAULT 0,
            cp_basis   INTEGER NOT NULL DEFAULT 0,
            epoch      INTEGER NOT NULL DEFAULT 0,
            dev        TEXT,
            covers     TEXT,
            state_hash TEXT,
            updated_at INTEGER NOT NULL
        );

        -- 5) 冲突（可选，P4 起用）
        CREATE TABLE IF NOT EXISTS sync_conflict (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            partition    TEXT NOT NULL,
            entity       TEXT NOT NULL,
            key          TEXT NOT NULL,
            field        TEXT NOT NULL,
            local_value  TEXT,
            remote_value TEXT,
            local_order  INTEGER,
            remote_order INTEGER,
            created_at   INTEGER NOT NULL,
            resolved     INTEGER NOT NULL DEFAULT 0
        );

        -- 6) 设备（看板/租约/ack）
        CREATE TABLE IF NOT EXISTS sync_device (
            dev        TEXT PRIMARY KEY,
            name       TEXT,
            cls        TEXT,
            basis      TEXT,
            lease      TEXT,
            proto      INTEGER NOT NULL DEFAULT 0,
            last_seen  INTEGER,
            retired    INTEGER NOT NULL DEFAULT 0
        );

        -- 7) 异常（重复段内容不一致/校验失败/缺口次数）
        CREATE TABLE IF NOT EXISTS sync_anomaly (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            partition  TEXT,
            kind       TEXT,
            detail     TEXT,
            created_at INTEGER NOT NULL
        );
        "#,
    )?;

    // `sync_key`：视频的稳定身份（`doc#<document_id>`），跨设备/重装后不变。
    // 没有 `doc_id` 的本地行保持 NULL（不同步），部分唯一索引也正是为它们留口子。
    if !column_exists(conn, "video_items", "sync_key")? {
        conn.execute_batch("ALTER TABLE video_items ADD COLUMN sync_key TEXT;")?;
    }
    // 回填只碰 "有 doc_id 且还没键" 的行：重复执行不会覆盖后续业务写入的键。
    //
    // ⚠️ B1：真实老库可能有两行同一个 `doc_id`（历史上重复导入/同步包补建留下的），
    // 直接整列回填会让下面那条**部分唯一索引**建不起来 → 迁移失败、整个库打不开。
    // 规则：同一个 doc_id 只给 `MAX(id)`（最新那行）写键，其余保持 NULL（按 local_only 处理）。
    // 这样迁移永远能过；重复行本身留给后续 dedupe，不在迁移里删数据。
    conn.execute(
        "UPDATE video_items
            SET sync_key = 'doc#' || doc_id
          WHERE doc_id IS NOT NULL
            AND sync_key IS NULL
            AND id IN (
                SELECT MAX(id) FROM video_items
                 WHERE doc_id IS NOT NULL
                 GROUP BY doc_id
            )",
        [],
    )?;
    // 必须**在回填之后**建：先建的话，老库里所有 sync_key 都是 NULL，索引没有意义；
    // 而部分索引（WHERE sync_key IS NOT NULL）让"不同步的本地行"可以有多条 NULL。
    conn.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_video_items_sync_key
             ON video_items(sync_key) WHERE sync_key IS NOT NULL;",
    )?;
    Ok(())
}

fn migrate_v28(conn: &Connection) -> Result<()> {
    // 视频墙排序用（v28）：
    //   * `last_played_at` —— 本机最近一次播放时间（`la`），同步包按 max 合并；
    //   * `pinned` / `hidden` —— 硬规则的置顶/隐藏，**只在本机生效**
    //     （`pinned`/`hidden` 属于个人使用习惯，不同步，免得两台设备互相打架）。
    if !column_exists(conn, "video_items", "last_played_at")? {
        conn.execute_batch(
            "ALTER TABLE video_items ADD COLUMN last_played_at INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    if !column_exists(conn, "video_items", "pinned")? {
        conn.execute_batch(
            "ALTER TABLE video_items ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    if !column_exists(conn, "video_items", "hidden")? {
        conn.execute_batch(
            "ALTER TABLE video_items ADD COLUMN hidden INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    Ok(())
}

fn migrate_v27(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS upload_tasks (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL DEFAULT 'video',
            mode TEXT NOT NULL DEFAULT 'new',          -- new / repair
            source_path TEXT NOT NULL,
            title TEXT NOT NULL DEFAULT '',
            size_bytes INTEGER NOT NULL DEFAULT 0,
            state TEXT NOT NULL DEFAULT 'queued',      -- queued / running / done / failed / canceled
            progress_bytes INTEGER NOT NULL DEFAULT 0,
            speed_bps INTEGER NOT NULL DEFAULT 0,
            attempts INTEGER NOT NULL DEFAULT 0,
            error TEXT,
            video_id INTEGER,
            created_at INTEGER NOT NULL DEFAULT 0,
            updated_at INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS upload_tasks_state ON upload_tasks(state, id);
        CREATE UNIQUE INDEX IF NOT EXISTS upload_tasks_source ON upload_tasks(source_path, mode);",
    )?;
    Ok(())
}

fn migrate_v26(conn: &Connection) -> Result<()> {
    // SQLite 的 ADD COLUMN 不支持 IF NOT EXISTS，按列是否存在判断一次。
    let has_column = |name: &str| -> bool {
        conn.prepare("PRAGMA table_info(video_items)")
            .and_then(|mut stmt| {
                let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
                Ok(rows.flatten().any(|column| column == name))
            })
            .unwrap_or(false)
    };
    if !has_column("views_local") {
        conn.execute_batch("ALTER TABLE video_items ADD COLUMN views_local INTEGER NOT NULL DEFAULT 0;")?;
    }
    if !has_column("views_total") {
        conn.execute_batch("ALTER TABLE video_items ADD COLUMN views_total INTEGER NOT NULL DEFAULT 0;")?;
    }
    if !has_column("state_message_id") {
        conn.execute_batch("ALTER TABLE video_items ADD COLUMN state_message_id INTEGER;")?;
    }
    if !has_column("cover_message_id") {
        conn.execute_batch("ALTER TABLE video_items ADD COLUMN cover_message_id INTEGER;")?;
    }
    Ok(())
}

fn migrate_v25(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS intake_failures (
            id                INTEGER PRIMARY KEY AUTOINCREMENT,
            source_message_id INTEGER NOT NULL,
            source_text       TEXT,
            reason            TEXT NOT NULL,
            created_at        INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_intake_failures_time
            ON intake_failures(created_at DESC);
        ",
    )?;
    Ok(())
}

fn migrate_v24(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS telegram_peers (
            id          INTEGER PRIMARY KEY,
            access_hash INTEGER NOT NULL,
            title       TEXT,
            updated_at  INTEGER NOT NULL
        );
        ",
    )?;
    Ok(())
}

fn migrate_v23(conn: &Connection) -> Result<()> {
    // 多副本：唯一键从 (video_id, part_no) 改成 (video_id, copy_no, part_no)。
    // SQLite 改不了唯一约束，只能重建表；老数据默认 copy_no = 0（主副本）。
    if !column_exists(conn, "video_parts", "copy_no")? {
        conn.execute_batch(
            "
            BEGIN;
            CREATE TABLE video_parts_v23 (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                video_id    INTEGER NOT NULL REFERENCES video_items(id) ON DELETE CASCADE,
                part_no     INTEGER NOT NULL,
                copy_no     INTEGER NOT NULL DEFAULT 0,
                channel_id  INTEGER NOT NULL,
                message_id  INTEGER NOT NULL,
                byte_start  INTEGER NOT NULL,
                byte_len    INTEGER NOT NULL,
                created_at  INTEGER NOT NULL,
                UNIQUE(video_id, copy_no, part_no)
            );
            INSERT INTO video_parts_v23
                (id, video_id, part_no, copy_no, channel_id, message_id, byte_start, byte_len, created_at)
                SELECT id, video_id, part_no, 0, channel_id, message_id, byte_start, byte_len, created_at
                  FROM video_parts;
            DROP TABLE video_parts;
            ALTER TABLE video_parts_v23 RENAME TO video_parts;
            CREATE INDEX IF NOT EXISTS idx_video_parts_video ON video_parts(video_id, part_no);
            COMMIT;
            ",
        )?;
    }
    conn.execute_batch(
        "
        -- 每份副本的健康状态：ok / broken（读取失败/被下架）
        CREATE TABLE IF NOT EXISTS video_copy_health (
            video_id   INTEGER NOT NULL,
            copy_no    INTEGER NOT NULL,
            state      TEXT NOT NULL DEFAULT 'ok',
            last_error TEXT,
            checked_at INTEGER,
            PRIMARY KEY (video_id, copy_no)
        );
        ",
    )?;
    Ok(())
}

fn migrate_v22(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        -- 用户删掉过的来源路径：文件夹扫描看到它就跳过（否则删了又会被传回来）
        CREATE TABLE IF NOT EXISTS video_tombstones (
            source_path TEXT PRIMARY KEY,
            deleted_at  INTEGER NOT NULL
        );
        ",
    )?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoFolderRow {
    pub id: i64,
    pub path: String,
    pub enabled: bool,
    pub created_at: i64,
}

pub fn list_video_folders(conn: &Connection) -> Result<Vec<VideoFolderRow>> {
    let mut statement = conn.prepare(
        "SELECT id, path, enabled, created_at FROM video_folders ORDER BY id ASC",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(VideoFolderRow {
            id: row.get(0)?,
            path: row.get(1)?,
            enabled: row.get::<_, i64>(2)? != 0,
            created_at: row.get(3)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn add_video_folder(conn: &Connection, path: &str) -> Result<i64> {
    conn.execute(
        "INSERT INTO video_folders (path, enabled, created_at) VALUES (?1, 1, ?2)
         ON CONFLICT(path) DO UPDATE SET enabled = 1",
        params![path, now_ms()],
    )?;
    let id: i64 = conn.query_row(
        "SELECT id FROM video_folders WHERE path = ?1",
        [path],
        |row| row.get(0),
    )?;
    Ok(id)
}

pub fn remove_video_folder(conn: &Connection, id: i64) -> Result<()> {
    conn.execute("DELETE FROM video_folders WHERE id = ?1", [id])?;
    Ok(())
}

pub fn set_video_folder_enabled(conn: &Connection, id: i64, enabled: bool) -> Result<()> {
    conn.execute(
        "UPDATE video_folders SET enabled = ?2 WHERE id = ?1",
        params![id, if enabled { 1i64 } else { 0i64 }],
    )?;
    Ok(())
}

/// 这个本地路径是不是已经传过（按上传时记下的 `source_path` 判断）。
/// 所有已登记视频的来源（本地路径或 SAF URI）—— 扫描前一次载入，做去重集合。
pub fn video_source_paths(conn: &Connection) -> Result<Vec<String>> {
    vlocal::source_paths(conn)
}

pub fn video_by_source_path(conn: &Connection, source_path: &str) -> Result<Option<i64>> {
    vlocal::id_by_source_path(conn, source_path)
}

/// 删一部视频的所有本地记录（分片 / 进度 / 条目）。频道的消息由调用方先删掉。
pub fn delete_video_rows(conn: &Connection, video_id: i64) -> Result<()> {
    vlocal::hard_delete(conn, video_id)
}


/// 收件箱进来的、还没有时长/标题的记录（下一轮扫描时补齐）。
pub fn list_intake_rows_missing_meta(
    conn: &Connection,
    limit: usize,
) -> Result<Vec<(i64, String, i64, i32, bool)>> {
    vlocal::list_intake_missing_meta(conn, limit)
}

/// 改视频标题（收件箱补齐「视频 N」这种占位标题）。
pub fn set_video_title(conn: &Connection, video_id: i64, title: &str) -> Result<()> {
    vlocal::set_title(conn, video_id, title)
}

/// 只在标题真的不同时才写（同步时避免每次扫描都把 `updated_at` 顶起来）。
/// 返回 `true` 表示确实改了。
pub fn set_video_title_if_changed(conn: &Connection, video_id: i64, title: &str) -> Result<bool> {
    vlocal::set_title_if_changed(conn, video_id, title)
}

/// 按分片的消息号找视频（频道扫描补 doc_id 用）。
pub fn find_video_by_part_message(conn: &Connection, message_id: i32) -> Result<Option<i64>> {
    vlocal::id_by_part_message(conn, message_id)
}

/// 给已存在的视频补上文件 id（老库没有这一列，扫一次频道就补齐）。
/// 读一部视频的 Telegram 文件 id（还没绑定时返回 None）。
pub fn video_doc_id(conn: &Connection, video_id: i64) -> Result<Option<i64>> {
    Ok(vlocal::key_of(conn, video_id)?.and_then(|key| vlocal::doc_i64(&key)))
}

pub fn set_video_doc_id(conn: &Connection, video_id: i64, doc_id: i64) -> Result<()> {
    vlocal::bind_doc_key(conn, video_id, doc_id)
}

/// 按 Telegram 文件 id 找视频（去重用）。
pub fn find_video_by_doc_id(conn: &Connection, doc_id: i64) -> Result<Option<i64>> {
    vlocal::id_of_key(conn, &format!("doc#{doc_id}"))
}

/// 按来源标记找视频（转存用 `tgdoc:<源文档 id>` 记住"这个源文件已经转过了"）。
///
/// 为什么不能只靠 `doc_id`：转存是**下载再上传**，新消息的文档 id 和源文件不同；
/// 如果把 `doc_id` 写成源文件的，跨设备同步键就会和频道里的 caption/媒体对不上。
pub fn find_video_by_source_url(conn: &Connection, source_url: &str) -> Result<Option<i64>> {
    vlocal::id_by_source_url(conn, source_url)
}

/// 补一条视频的来源与文件 id（收件箱入库用）。
pub fn set_video_origin(
    conn: &Connection,
    video_id: i64,
    origin: &str,
    doc_id: Option<i64>,
    source_url: Option<&str>,
) -> Result<()> {
    vlocal::set_origin(conn, video_id, origin, doc_id, source_url)
}

/// 转存任务（一条 = 一个"下载再上传"的工作项）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngestJobRow {
    pub id: i64,
    pub source_channel_id: i64,
    pub source_message_id: i32,
    pub document_id: Option<i64>,
    pub title: Option<String>,
    pub total_bytes: i64,
    pub downloaded_bytes: i64,
    pub state: String,
    pub attempts: i64,
    pub last_error: Option<String>,
    pub video_id: Option<i64>,
}

/// 入队（同一 (频道, 消息) 只保留一条）。
pub fn enqueue_ingest_job(
    conn: &Connection,
    source_channel_id: i64,
    source_message_id: i32,
    document_id: Option<i64>,
    title: Option<&str>,
    total_bytes: i64,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO ingest_jobs
            (source_channel_id, source_message_id, document_id, title, total_bytes,
             state, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?6)
         ON CONFLICT(source_channel_id, source_message_id) DO UPDATE SET
            updated_at = excluded.updated_at,
            -- 之前失败过的任务：用户重新转发同一条消息时应该重试，而不是永远躺着
            state = CASE WHEN ingest_jobs.state = 'failed' THEN 'pending' ELSE ingest_jobs.state END,
            last_error = CASE WHEN ingest_jobs.state = 'failed' THEN NULL ELSE ingest_jobs.last_error END",
        params![source_channel_id, source_message_id, document_id, title, total_bytes, now_ms()],
    )?;
    let id: i64 = conn.query_row(
        "SELECT id FROM ingest_jobs WHERE source_channel_id = ?1 AND source_message_id = ?2",
        params![source_channel_id, source_message_id],
        |row| row.get(0),
    )?;
    Ok(id)
}

pub fn list_ingest_jobs(conn: &Connection, limit: usize) -> Result<Vec<IngestJobRow>> {
    let mut statement = conn.prepare(
        "SELECT id, source_channel_id, source_message_id, document_id, title, total_bytes,
                downloaded_bytes, state, attempts, last_error, video_id
           FROM ingest_jobs
          WHERE state IN ('pending', 'downloading', 'uploading')
          ORDER BY id ASC LIMIT ?1",
    )?;
    let mut rows = statement.query([limit as i64])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(IngestJobRow {
            id: row.get(0)?,
            source_channel_id: row.get(1)?,
            source_message_id: row.get(2)?,
            document_id: row.get(3)?,
            title: row.get(4)?,
            total_bytes: row.get(5)?,
            downloaded_bytes: row.get(6)?,
            state: row.get(7)?,
            attempts: row.get(8)?,
            last_error: row.get(9)?,
            video_id: row.get(10)?,
        });
    }
    Ok(out)
}

pub fn update_ingest_job(
    conn: &Connection,
    job_id: i64,
    state: Option<&str>,
    downloaded_bytes: Option<i64>,
    error: Option<&str>,
    video_id: Option<i64>,
) -> Result<()> {
    conn.execute(
        "UPDATE ingest_jobs SET
            state = COALESCE(?2, state),
            downloaded_bytes = COALESCE(?3, downloaded_bytes),
            last_error = COALESCE(?4, last_error),
            video_id = COALESCE(?5, video_id),
            attempts = CASE WHEN ?2 = 'failed' THEN attempts + 1 ELSE attempts END,
            updated_at = ?6
          WHERE id = ?1",
        params![job_id, state, downloaded_bytes, error, video_id, now_ms()],
    )?;
    Ok(())
}

/// 转存页用：最近的任务（含封面路径，界面直接展示）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngestJobView {
    pub id: i64,
    pub title: String,
    pub total_bytes: i64,
    pub downloaded_bytes: i64,
    pub state: String,
    pub last_error: Option<String>,
    pub updated_at: i64,
    pub video_id: Option<i64>,
    pub cover_path: Option<String>,
    pub duration_ms: i64,
}

pub fn ingest_jobs_for_ui(conn: &Connection, limit: usize) -> Result<Vec<IngestJobView>> {
    let mut statement = conn.prepare(
        "SELECT j.id, COALESCE(j.title, ''), j.total_bytes, j.downloaded_bytes, j.state,
                j.last_error, j.updated_at, j.video_id, l.cover_path, COALESCE(l.duration_ms, 0)
           FROM ingest_jobs j
           LEFT JOIN sync_video_local l ON l.id = j.video_id
          ORDER BY j.id DESC LIMIT ?1",
    )?;
    let mut rows = statement.query([limit as i64])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(IngestJobView {
            id: row.get(0)?,
            title: row.get(1)?,
            total_bytes: row.get(2)?,
            downloaded_bytes: row.get(3)?,
            state: row.get(4)?,
            last_error: row.get(5)?,
            updated_at: row.get(6)?,
            video_id: row.get(7)?,
            cover_path: row.get(8)?,
            duration_ms: row.get(9)?,
        });
    }
    Ok(out)
}

pub fn ingest_job_counts(conn: &Connection) -> Result<(i64, i64, i64)> {
    let row = conn.query_row(
        "SELECT
            COALESCE(SUM(CASE WHEN state IN ('pending','downloading','uploading') THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN state = 'done' THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN state = 'failed' THEN 1 ELSE 0 END), 0)
         FROM ingest_jobs",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    Ok(row)
}


/// 把旧视频的观看数 / 播放位置 / 封面 / 时长复制到新视频（重传后保留数据）。
pub fn copy_video_stats(conn: &Connection, from_id: i64, to_id: i64) -> Result<()> {
    vlocal::copy_stats(conn, from_id, to_id)
}

/// 视频的同步 key：优先 doc#，没有 doc id 时退回 video#本地 id。
pub fn video_key(conn: &Connection, video_id: i64) -> Result<Option<String>> {
    Ok(vlocal::key_of(conn, video_id)?.filter(|key| vlocal::is_doc_key(key)))
}



/// 队列各状态的数量（不分页、不截断，界面上的"等待中"要用它）。
pub fn upload_task_counts(conn: &Connection) -> Result<(i64, i64, i64, i64)> {
    let mut queued = 0i64;
    let mut running = 0i64;
    let mut failed = 0i64;
    let mut done = 0i64;
    let mut statement = conn.prepare("SELECT state, COUNT(*) FROM upload_tasks GROUP BY state")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let state: String = row.get(0)?;
        let count: i64 = row.get(1)?;
        match state.as_str() {
            "queued" => queued = count,
            "running" => running = count,
            "failed" => failed = count,
            "done" => done = count,
            _ => {}
        }
    }
    Ok((queued, running, failed, done))
}

/// 当前正在上传的任务（单独展示，不进列表）。
pub fn running_upload_task(conn: &Connection) -> Result<Option<UploadTaskRow>> {
    let mut statement = conn.prepare(
        "SELECT id, kind, mode, source_path, title, size_bytes, state, progress_bytes,
                speed_bps, attempts, error, video_id
           FROM upload_tasks
          WHERE state = 'running'
          ORDER BY id ASC
          LIMIT 1",
    )?;
    let mut rows = statement.query([])?;
    if let Some(row) = rows.next()? {
        Ok(Some(UploadTaskRow {
            id: row.get(0)?,
            kind: row.get(1)?,
            mode: row.get(2)?,
            source_path: row.get(3)?,
            title: row.get(4)?,
            size_bytes: row.get(5)?,
            state: row.get(6)?,
            progress_bytes: row.get(7)?,
            speed_bps: row.get(8)?,
            attempts: row.get(9)?,
            error: row.get(10)?,
            video_id: row.get(11)?,
        }))
    } else {
        Ok(None)
    }
}


/// 网络类失败：不判"失败"，而是放回队列并累计 attempts（界面显示"等待网络，已重试 N 次"）。
pub fn upload_task_requeue(conn: &Connection, id: i64, note: &str) -> Result<()> {
    conn.execute(
        "UPDATE upload_tasks
            SET state = 'queued', error = ?2, attempts = attempts + 1, updated_at = ?3
          WHERE id = ?1 AND state != 'canceled'",
        params![id, note, now_ms()],
    )?;
    Ok(())
}



/// 按 id 取一条上传任务（删除前读来源用）。
pub fn upload_task_by_id(conn: &Connection, id: i64) -> Result<Option<UploadTaskRow>> {
    let mut statement = conn.prepare(
        "SELECT id, kind, mode, source_path, title, size_bytes, state, progress_bytes,
                speed_bps, attempts, error, video_id
           FROM upload_tasks WHERE id = ?1",
    )?;
    let mut rows = statement.query([id])?;
    if let Some(row) = rows.next()? {
        Ok(Some(UploadTaskRow {
            id: row.get(0)?,
            kind: row.get(1)?,
            mode: row.get(2)?,
            source_path: row.get(3)?,
            title: row.get(4)?,
            size_bytes: row.get(5)?,
            state: row.get(6)?,
            progress_bytes: row.get(7)?,
            speed_bps: row.get(8)?,
            attempts: row.get(9)?,
            error: row.get(10)?,
            video_id: row.get(11)?,
        }))
    } else {
        Ok(None)
    }
}

/// 删除上传任务（用户手动删；不碰视频记录）。
pub fn delete_upload_tasks(conn: &Connection, ids: &[i64]) -> Result<usize> {
    let mut removed = 0usize;
    for id in ids {
        removed += conn.execute("DELETE FROM upload_tasks WHERE id = ?1", [id])?;
    }
    Ok(removed)
}


/// 启动时裁剪本地历史数据，避免库越用越大：
/// * 已完成/已取消的上传任务：只留最近 7 天；
/// * 收件箱失败记录：只留最近 500 条；
/// * 删除墓碑（video_tombstones）：只留最近 2000 条（更早的删了也不会再被重新上传）。
pub fn prune_local_history(conn: &Connection) -> Result<()> {
    vlocal::prune(conn)
}


/// 记录"这个 doc# 已经作废"：重传替换后旧消息如果还有残留，扫描时不要再建库。
pub fn mark_doc_tombstone(conn: &Connection, doc_id: i64) -> Result<()> {
    mark_video_tombstone(conn, &format!("doc:{doc_id}"))
}

/// 所有已作废的 doc id。
pub fn doc_tombstones(conn: &Connection) -> Result<Vec<i64>> {
    vlocal::doc_tombstones(conn)
}

/// 找"完全重复"的视频（同标题 + 同大小），返回 (保留的 id, 需要删除的 id 列表)。
pub fn duplicate_video_groups(conn: &Connection) -> Result<Vec<(i64, Vec<i64>)>> {
    vlocal::duplicate_groups(conn)
}

/// 上传任务（新视频入队 / 丢失重传入队）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UploadTaskRow {
    pub id: i64,
    pub kind: String,
    pub mode: String,
    pub source_path: String,
    pub title: String,
    pub size_bytes: i64,
    pub state: String,
    pub progress_bytes: i64,
    pub speed_bps: i64,
    pub attempts: i64,
    pub error: Option<String>,
    pub video_id: Option<i64>,
}

/// 入队（同一个来源 + 模式只留一条；已存在就返回原 id）。
pub fn enqueue_upload_task(
    conn: &Connection,
    kind: &str,
    mode: &str,
    source_path: &str,
    title: &str,
    size_bytes: i64,
    video_id: Option<i64>,
) -> Result<i64> {
    let now = now_ms();
    conn.execute(
        "INSERT INTO upload_tasks (kind, mode, source_path, title, size_bytes, state, video_id, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'queued', ?6, ?7, ?8)
         ON CONFLICT(source_path, mode) DO UPDATE SET
            title = excluded.title,
            size_bytes = excluded.size_bytes,
            video_id = COALESCE(excluded.video_id, upload_tasks.video_id),
            state = CASE WHEN upload_tasks.state = 'done' THEN upload_tasks.state ELSE 'queued' END,
            updated_at = excluded.updated_at",
        params![kind, mode, source_path, title, size_bytes, video_id, now, now],
    )?;
    let id: i64 = conn.query_row(
        "SELECT id FROM upload_tasks WHERE source_path = ?1 AND mode = ?2",
        params![source_path, mode],
        |row| row.get(0),
    )?;
    Ok(id)
}

pub fn next_upload_task(conn: &Connection) -> Result<Option<UploadTaskRow>> {
    let mut statement = conn.prepare(
        "SELECT id, kind, mode, source_path, title, size_bytes, state, progress_bytes,
                speed_bps, attempts, error, video_id
           FROM upload_tasks
          WHERE state = 'queued'
          ORDER BY id ASC
          LIMIT 1",
    )?;
    let mut rows = statement.query([])?;
    if let Some(row) = rows.next()? {
        Ok(Some(UploadTaskRow {
            id: row.get(0)?,
            kind: row.get(1)?,
            mode: row.get(2)?,
            source_path: row.get(3)?,
            title: row.get(4)?,
            size_bytes: row.get(5)?,
            state: row.get(6)?,
            progress_bytes: row.get(7)?,
            speed_bps: row.get(8)?,
            attempts: row.get(9)?,
            error: row.get(10)?,
            video_id: row.get(11)?,
        }))
    } else {
        Ok(None)
    }
}

pub fn upload_task_update(
    conn: &Connection,
    id: i64,
    state: &str,
    progress_bytes: i64,
    speed_bps: i64,
    error: Option<&str>,
) -> Result<()> {
    conn.execute(
        "UPDATE upload_tasks
            SET state = ?2, progress_bytes = ?3, speed_bps = ?4, error = ?5, updated_at = ?6,
                attempts = attempts + CASE WHEN ?2 = 'failed' THEN 1 ELSE 0 END
          WHERE id = ?1 AND state != 'canceled'",
        params![id, state, progress_bytes, speed_bps, error, now_ms()],
    )?;
    Ok(())
}

pub fn upload_task_cancel(conn: &Connection, id: i64) -> Result<()> {
    conn.execute(
        "UPDATE upload_tasks SET state = 'canceled', updated_at = ?2 WHERE id = ?1",
        params![id, now_ms()],
    )?;
    Ok(())
}

pub fn upload_task_retry(conn: &Connection, id: i64) -> Result<()> {
    conn.execute(
        "UPDATE upload_tasks SET state = 'queued', error = NULL, attempts = 0, updated_at = ?2 WHERE id = ?1",
        params![id, now_ms()],
    )?;
    Ok(())
}

pub fn upload_tasks_list(conn: &Connection, limit: i64) -> Result<Vec<UploadTaskRow>> {
    let mut statement = conn.prepare(
        "SELECT id, kind, mode, source_path, title, size_bytes, state, progress_bytes,
                speed_bps, attempts, error, video_id
           FROM upload_tasks
          WHERE state IN ('queued', 'failed')
          ORDER BY CASE state WHEN 'queued' THEN 0 ELSE 1 END, id ASC
          LIMIT ?1",
    )?;
    let mut rows = statement.query([limit])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(UploadTaskRow {
            id: row.get(0)?,
            kind: row.get(1)?,
            mode: row.get(2)?,
            source_path: row.get(3)?,
            title: row.get(4)?,
            size_bytes: row.get(5)?,
            state: row.get(6)?,
            progress_bytes: row.get(7)?,
            speed_bps: row.get(8)?,
            attempts: row.get(9)?,
            error: row.get(10)?,
            video_id: row.get(11)?,
        });
    }
    Ok(out)
}

/// 用新分片替换一个视频的全部分片（重传后原地替换，保留观看数/位置）。
pub fn replace_video_parts(
    conn: &Connection,
    video_id: i64,
    parts: &[(i64, i64, i32, i64, i64)],
) -> Result<()> {
    vlocal::replace_parts(conn, video_id, parts)
}


/// 按 (video_id, part_no) 覆盖写一条分片记录（同步包重建时用，避免重复分片）。
pub fn upsert_video_part(
    conn: &Connection,
    video_id: i64,
    part_no: i64,
    channel_id: i64,
    message_id: i32,
    byte_start: i64,
    byte_len: i64,
) -> Result<()> {
    if let Some(key) = vlocal::key_of(conn, video_id)? {
        conn.execute(
            "DELETE FROM sync_video_part WHERE key = ?1 AND part_no = ?2",
            params![key, part_no],
        )?;
    }
    vlocal::add_part(conn, video_id, part_no, channel_id, message_id, byte_start, byte_len)
}

/// 视频的观看数 / 播放位置 / 共享消息号（跨设备同步用）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VideoSyncRow {
    pub id: i64,
    pub title: String,
    pub doc_id: Option<i64>,
    pub duration_ms: i64,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub views_local: i64,
    pub views_total: i64,
    pub state_message_id: Option<i64>,
    pub cover_message_id: Option<i64>,
    pub position_ms: i64,
    /// 本机续播位置最后一次写入的时间（毫秒，`video_progress.updated_at`）。
    ///
    /// P0-1 需要它：同步包（`vmanifest`）是**快照**，发布之后本机可能又看过一段。
    /// 没有这一列就没法判断"包里的位置是不是比本机更旧"，只能盲写（真机上表现为
    /// 退出播放后位置被旧快照顶回去）。
    pub progress_updated_at: i64,
    pub size_bytes: i64,
    /// 加入时间（同步包 `at`）。
    pub created_at: i64,
    /// 本机最近播放时间（同步包 `la`，跨设备取 max）。
    pub last_played_at: i64,
}

pub fn video_sync_row(conn: &Connection, video_id: i64) -> Result<Option<VideoSyncRow>> {
    vlocal::sync_row(conn, video_id)
}

/// 所有视频的同步状态（扫描/发布用）。
pub fn video_sync_rows(conn: &Connection) -> Result<Vec<VideoSyncRow>> {
    vlocal::sync_rows(conn)
}

pub fn set_video_state_message(conn: &Connection, video_id: i64, message_id: i64) -> Result<()> {
    vlocal::set_sync_message(conn, video_id, "state", message_id)
}

pub fn set_video_cover_message(conn: &Connection, video_id: i64, message_id: i64) -> Result<()> {
    vlocal::set_sync_message(conn, video_id, "cover", message_id)
}

pub fn set_video_views(conn: &Connection, video_id: i64, local: i64, total: i64) -> Result<()> {
    vlocal::set_views(conn, video_id, local, total)
}

pub fn bump_video_views_local(conn: &Connection, video_id: i64) -> Result<i64> {
    vlocal::bump_views(conn, video_id)
}

/// 收件箱失败记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntakeFailureRow {
    pub id: i64,
    pub source_message_id: i64,
    pub source_text: Option<String>,
    pub reason: String,
    pub created_at: i64,
}

/// 记一条收件箱失败（同一条消息重复失败只保留最新一条）。
pub fn record_intake_failure(
    conn: &Connection,
    source_message_id: i64,
    source_text: &str,
    reason: &str,
) -> Result<()> {
    // 只留最近 30 天，免得无限增长
    conn.execute(
        "DELETE FROM intake_failures WHERE created_at < ?1",
        [now_ms() - 30 * 24 * 3600 * 1000],
    )?;
    conn.execute(
        "DELETE FROM intake_failures WHERE source_message_id = ?1",
        [source_message_id],
    )?;
    conn.execute(
        "INSERT INTO intake_failures (source_message_id, source_text, reason, created_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![source_message_id, source_text, reason, now_ms()],
    )?;
    Ok(())
}

/// 最近的收件箱失败。
pub fn recent_intake_failures(conn: &Connection, limit: usize) -> Result<Vec<IntakeFailureRow>> {
    let mut statement = conn.prepare(
        "SELECT id, source_message_id, source_text, reason, created_at
           FROM intake_failures ORDER BY created_at DESC LIMIT ?1",
    )?;
    let mut rows = statement.query([limit as i64])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(IntakeFailureRow {
            id: row.get(0)?,
            source_message_id: row.get(1)?,
            source_text: row.get(2)?,
            reason: row.get(3)?,
            created_at: row.get(4)?,
        });
    }
    Ok(out)
}

/// 记一个外部频道的 access_hash（收件箱链接解析时写入）。
pub fn remember_peer(
    conn: &Connection,
    peer_id: i64,
    access_hash: i64,
    title: Option<&str>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO telegram_peers (id, access_hash, title, updated_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(id) DO UPDATE SET access_hash = excluded.access_hash,
            title = COALESCE(excluded.title, telegram_peers.title),
            updated_at = excluded.updated_at",
        params![peer_id, access_hash, title, now_ms()],
    )?;
    Ok(())
}

/// 按频道 id 查 access_hash（外部频道）。
pub fn lookup_peer_hash(conn: &Connection, peer_id: i64) -> Result<Option<i64>> {
    let hash: Option<i64> = conn
        .query_row(
            "SELECT access_hash FROM telegram_peers WHERE id = ?1",
            [peer_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(hash)
}

/// 记一条删除墓碑（文件夹扫描按 source_path 跳过）。
pub fn mark_video_tombstone(conn: &Connection, source_path: &str) -> Result<()> {
    vlocal::mark_tombstone(conn, source_path)
}

/// 记一条"消息墓碑"：这条频道消息被用户删掉了，频道扫描不要再登记回来。
pub fn mark_message_tombstone(conn: &Connection, channel_id: i64, message_id: i32) -> Result<()> {
    let key = format!("msg:{channel_id}:{message_id}");
    mark_video_tombstone(conn, &key)
}

/// 所有被删掉的消息号（`(channel_id, message_id)`）。
pub fn message_tombstones(conn: &Connection) -> Result<Vec<(i64, i32)>> {
    vlocal::message_tombstones(conn)
}

/// 所有删除墓碑（扫描时并进"已存在的来源"里，一起跳过）。
pub fn video_tombstone_paths(conn: &Connection) -> Result<Vec<String>> {
    vlocal::tombstone_paths(conn)
}

/// 这条视频记录还在不在（频道扫描按 caption 里的 `video#id` 去重用）。
pub fn video_exists(conn: &Connection, video_id: i64) -> Result<bool> {
    vlocal::exists(conn, video_id)
}

#[cfg(test)]
mod p0_tests {
    use super::*;

    /// 新装库（v0）必须一路迁移到最新 schema，且 `video_items` 有跨设备列。
    ///
    /// 这条钉的是 2026-11-03 实测踩到的坑：v26 的版本块被注册在 v29 之后，
    /// 新装库 0→27→28→29 之后 `user_version (29) < 26` 不成立，`migrate_v26` 永不执行，
    /// `video_items` 缺 `views_total` 等列 —— 视频墙 `video_list` 直接报 no such column。
    #[test]
    fn fresh_database_gets_video_sync_columns() {
        let dir = std::env::temp_dir().join(format!(
            "wenman-fresh-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let conn = open_db(&dir.join("wenman.db")).expect("打开新库");

        let mut statement = conn.prepare("PRAGMA table_info(video_items)").expect("读列");
        let columns: Vec<String> = statement
            .query_map([], |row| row.get::<_, String>(1))
            .expect("查询列")
            .flatten()
            .collect();
        for name in ["views_local", "views_total", "state_message_id", "cover_message_id"] {
            assert!(
                columns.iter().any(|column| column == name),
                "新装库缺少 {name} 列（迁移顺序又坏了）"
            );
        }
        assert_eq!(user_version(&conn).expect("读版本"), SCHEMA_VERSION);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P0-13：启动裁剪不能删"有 doc_id、但分片还没回来"的行。
    ///
    /// 这种行是正常中间态（刚拿到 document id、分片还在登记），删掉等于把跨设备
    /// 唯一键丢了：重启后同一部片子会被重新登记成另一条记录，于是包里多一条、
    /// 另一台设备多一份。
    #[test]
    fn prune_local_history_keeps_keyed_rows_without_parts() {
        let dir = std::env::temp_dir().join(format!(
            "wenman-p013-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let conn = open_db(&dir.join("wenman.db")).expect("打开库");

        let keyed = insert_video_item(&conn, "有键无分片", 1234, None).expect("插入带键行");
        set_video_doc_id(&conn, keyed, 4242).expect("写 doc_id");
        let orphan = insert_video_item(&conn, "无键无分片", 0, None).expect("插入空壳行");

        prune_local_history(&conn).expect("裁剪");

        assert!(
            get_video(&conn, keyed).expect("读带键行").is_some(),
            "有 doc_id 的行必须保留（P0-13）"
        );
        assert!(
            get_video(&conn, orphan).expect("读空壳行").is_none(),
            "没有 doc_id 且没有分片的空壳行应该被清掉"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// P1-2 / S3-C1~C4：schema v30 的迁移测试。
///
/// 全部走真实的 `open_db`，而不是手写建表 —— 要钉住的是"注册顺序"和"重复执行"，
/// 手写 schema 恰好绕开了这两处最容易坏的地方。
#[cfg(test)]
mod p1_2_tests {
    use super::*;

    /// §10.1 的 9 张表 + 阶段 9 的 `sync_channel`（顺序按设计文档，测试只关心齐不齐）。
    const SYNC_TABLES: [&str; 10] = [
        "sync_op",
        "sync_segment",
        "sync_cursor",
        "sync_partition_state",
        "sync_hole",
        "sync_head",
        "sync_conflict",
        "sync_device",
        "sync_anomaly",
        "sync_channel",
    ];

    /// 阶段 10（P2-A）的 base 投影表。
    const PROJECTION_TABLES: [&str; 4] = [
        "sync_video",
        "sync_video_part",
        "sync_video_views",
        "sync_video_play",
    ];

    /// 建一个临时目录 + 已迁到当前版本的库。名字里带 `tag`，测试并行时不互相踩。
    fn temp_db(tag: &str) -> (PathBuf, Connection) {
        let dir = std::env::temp_dir().join(format!(
            "wenman-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let conn = open_db(&dir.join("wenman.db")).expect("打开库");
        (dir, conn)
    }

    /// 最新 schema 的验收面：版本号、同步表、投影表、`sync_key` 列、部分唯一索引。
    fn assert_v30_schema(conn: &Connection) {
        // 只钉"库版本 = 编译期 SCHEMA_VERSION"，不写死数字：
        // 以前这里写 37，每加一次迁移就要改 9 处测试，改漏了整组转红却没信息量。
        assert_eq!(SCHEMA_VERSION, user_version(conn).expect("读 user_version"), "这组测试钉的是最新 schema");
        for table in SYNC_TABLES.iter().chain(PROJECTION_TABLES.iter()) {
            assert!(
                table_exists(conn, table).expect("查 sqlite_master"),
                "缺少 {table} 表"
            );
        }
        for column in ["duration_order", "width_order", "height_order"] {
            assert!(
                column_exists(conn, "sync_video", column).expect("查投影列"),
                "缺少 sync_video.{column}"
            );
        }
        for column in ["views_base", "play_base_ms"] {
            assert!(
                column_exists(conn, "sync_video", column).expect("查 base 列"),
                "缺少 sync_video.{column}"
            );
        }
        assert!(
            column_exists(conn, "sync_partition_state", "cp_gen").expect("查 cp_gen"),
            "缺少 sync_partition_state.cp_gen"
        );
        for column in ["cp_partial", "cp_incomplete"] {
            assert!(
                column_exists(conn, "sync_partition_state", column).expect("查 cp 标记"),
                "缺少 sync_partition_state.{column}"
            );
        }
        assert!(
            column_exists(conn, "video_items", "sync_key").expect("查列"),
            "缺少 video_items.sync_key"
        );

        // `PRAGMA index_list` 的第 3/5 列分别是 unique / partial 标志。
        let mut statement = conn.prepare("PRAGMA index_list(video_items)").expect("读索引");
        let indexes: Vec<(String, i64, i64)> = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .expect("查询索引")
            .flatten()
            .collect();
        assert!(
            indexes.iter().any(|(name, unique, partial)| {
                name == "idx_video_items_sync_key" && *unique == 1 && *partial == 1
            }),
            "sync_key 必须是部分唯一索引（实际索引：{indexes:?}）"
        );
    }

    /// 空库 v0 → v30：表/列/索引齐全，且唯一索引真的拒绝重复 `sync_key`。
    #[test]
    fn fresh_database_reaches_v30_with_all_sync_tables() {
        let (dir, conn) = temp_db("p12-fresh");
        assert_v30_schema(&conn);

        conn.execute(
            "INSERT INTO video_items (title, doc_id, sync_key, created_at, updated_at)
             VALUES ('视频A', 9001, 'doc#9001', 0, 0)",
            [],
        )
        .expect("插入第一行");
        let duplicate = conn.execute(
            "INSERT INTO video_items (title, doc_id, sync_key, created_at, updated_at)
             VALUES ('视频B', 9001, 'doc#9001', 0, 0)",
            [],
        );
        let error = duplicate.expect_err("重复 sync_key 必须被唯一索引拒绝");
        assert!(
            error.to_string().contains("UNIQUE"),
            "期望 UNIQUE 约束错误，实际：{error}"
        );

        // 部分索引的 `WHERE sync_key IS NOT NULL` 必须放过多条本地视频（NULL）。
        for title in ["本地A", "本地B"] {
            conn.execute(
                "INSERT INTO video_items (title, sync_key, created_at, updated_at)
                 VALUES (?1, NULL, 0, 0)",
                params![title],
            )
            .expect("NULL 的 sync_key 不该参与唯一性");
        }

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 模拟 v29 → v30：把 v30 新建的东西全部拆掉再重开，旧视频不能丢、键要回填。
    #[test]
    fn duplicate_doc_ids_do_not_break_v30_backfill() {
        // B1：真实老库里同一个 doc_id 出现两行（重复导入/同步包补建）时，
        // 整列回填会让部分唯一索引建不起来 → 整个库打不开。必须只给 MAX(id) 写键。
        let (dir, conn) = temp_db("p12-dup");
        for (title, size) in [("旧重复行", 100), ("新重复行", 200)] {
            conn.execute(
                "INSERT INTO video_items (title, size_bytes, doc_id, created_at, updated_at)
                 VALUES (?1, ?2, 777, 0, 0)",
                params![title, size],
            )
            .expect("插入归档 v3 行");
        }

        for table in SYNC_TABLES {
            conn.execute(&format!("DROP TABLE IF EXISTS {table}"), [])
                .expect("删 v30 表");
        }
        conn.execute_batch("DROP INDEX IF EXISTS idx_video_items_sync_key;")
            .expect("删 sync_key 索引");
        conn.execute_batch("ALTER TABLE video_items DROP COLUMN sync_key;")
            .expect("SQLite 3.35+ 支持 DROP COLUMN");
        set_user_version(&conn, 29).expect("退回 v29");
        drop(conn);

        let conn = open_db(&dir.join("wenman.db")).expect("同 doc_id 的库必须能迁到 v30");
        assert_v30_schema(&conn);

        let mut statement = conn
            .prepare("SELECT id, sync_key FROM video_items WHERE doc_id = 777 ORDER BY id")
            .expect("查重复行");
        let rows: Vec<(i64, Option<String>)> = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("遍历")
            .flatten()
            .collect();
        assert_eq!(rows.len(), 2, "迁移不能删数据");
        assert_eq!(rows[0].1, None, "旧行保持 NULL（按 local_only 处理）");
        assert_eq!(
            rows[1].1.as_deref(),
            Some("doc#777"),
            "只有 MAX(id) 的行拿到稳定键"
        );

        drop(statement);
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v29_database_upgrades_to_v30_and_backfills_sync_key() {
        let (dir, conn) = temp_db("p12-v29");
        let video_id = {
            conn.execute(
                "INSERT INTO video_items
                    (title, size_bytes, source_path, doc_id, created_at, updated_at)
                 VALUES ('升级前的视频', 4321, 'E:\\media\\old.mp4', 4242, 0, 0)",
                [],
            )
            .expect("插入旧视频");
            conn.last_insert_rowid()
        };
        // 没有 doc_id 的本地行：迁移后 sync_key 必须还是 NULL（不同步）。
        let local_only = {
            conn.execute(
                "INSERT INTO video_items
                    (title, size_bytes, source_path, doc_id, created_at, updated_at)
                 VALUES ('纯本地视频', 1, 'E:\\media\\local.mp4', NULL, 0, 0)",
                [],
            )
            .expect("插入本地视频");
            conn.last_insert_rowid()
        };

        // 拆成 v29 的样子：9 张表、sync_key 列、部分索引都不存在。
        for table in SYNC_TABLES {
            conn.execute(&format!("DROP TABLE IF EXISTS {table}"), [])
                .expect("删 v30 表");
        }
        conn.execute_batch("DROP INDEX IF EXISTS idx_video_items_sync_key;")
            .expect("删 sync_key 索引");
        conn.execute_batch("ALTER TABLE video_items DROP COLUMN sync_key;")
            .expect("SQLite 3.35+ 支持 DROP COLUMN");
        set_user_version(&conn, 29).expect("退回 v29");
        assert_eq!(user_version(&conn).expect("读版本"), 29);
        assert!(!column_exists(&conn, "video_items", "sync_key").expect("查列"));
        drop(conn);

        let conn = open_db(&dir.join("wenman.db")).expect("v29 库重新打开");
        assert_v30_schema(&conn);

        let title: String = conn
            .query_row(
                "SELECT title FROM video_items WHERE id = ?1",
                params![video_id],
                |row| row.get(0),
            )
            .expect("v29 → v30 把旧视频弄丢了");
        assert_eq!(title, "升级前的视频");
        let sync_key: Option<String> = conn
            .query_row(
                "SELECT sync_key FROM video_items WHERE id = ?1",
                params![video_id],
                |row| row.get(0),
            )
            .expect("读 sync_key");
        assert_eq!(
            sync_key.as_deref(),
            Some("doc#4242"),
            "有 doc_id 的行必须回填成 doc#<id>"
        );
        let local_key: Option<String> = conn
            .query_row(
                "SELECT sync_key FROM video_items WHERE id = ?1",
                params![local_only],
                |row| row.get(0),
            )
            .expect("读本地行 sync_key");
        assert_eq!(local_key, None, "没有 doc_id 的行必须保持 NULL（不同步）");

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 模拟 v25 → v30：v27/v28/v29/v30 依次跑，旧行不丢、版本到 30。
    ///
    /// 这里没有真的把 v27 之后的表删掉，只退回版本号 —— 正好验证"重复执行
    /// 不报错"，也就是迁移函数必须幂等的那一半。v26 是无条件块，也顺带覆盖。
    #[test]
    fn v25_database_runs_v26_to_v30_and_keeps_rows() {
        let (dir, conn) = temp_db("p12-v25");
        let video_id = {
            conn.execute(
                "INSERT INTO video_items (title, size_bytes, doc_id, created_at, updated_at)
                 VALUES ('v25 时期的视频', 999, 555, 0, 0)",
                [],
            )
            .expect("插入视频");
            conn.last_insert_rowid()
        };
        set_user_version(&conn, 25).expect("退回 v25");
        drop(conn);

        let conn = open_db(&dir.join("wenman.db")).expect("v25 库重新打开");
        assert_v30_schema(&conn);
        assert_eq!(user_version(&conn).expect("读版本"), SCHEMA_VERSION);
        let title: String = conn
            .query_row(
                "SELECT title FROM video_items WHERE id = ?1",
                params![video_id],
                |row| row.get(0),
            )
            .expect("v25 → v30 把视频弄丢了");
        assert_eq!(title, "v25 时期的视频");
        // v27 的队列表要真的跑到（版本号从 25 起跳，不是 26）。
        assert!(
            table_exists(&conn, "upload_tasks").expect("查表"),
            "v27 的上传队列表不存在，说明 v25 路径没跑"
        );
        // v26 在 open_db 末尾无条件执行，列必须在。
        assert!(
            column_exists(&conn, "video_items", "views_total").expect("查列"),
            "v26 无条件块没有执行"
        );
        // v30 的回填也覆盖了 v25 老行。
        let sync_key: Option<String> = conn
            .query_row(
                "SELECT sync_key FROM video_items WHERE id = ?1",
                params![video_id],
                |row| row.get(0),
            )
            .expect("读 sync_key");
        assert_eq!(sync_key.as_deref(), Some("doc#555"));

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 连续 open 两次：不报错、不重复建表、不动数据。
    #[test]
    fn repeated_open_db_is_idempotent() {
        let (dir, conn) = temp_db("p12-reopen");
        let video_id = insert_video_item(&conn, "重开也不能少", 1, None).expect("插入视频");
        drop(conn);

        for _ in 0..2 {
            let conn = open_db(&dir.join("wenman.db")).expect("重复打开不应报错");
            assert_v30_schema(&conn);
            assert_eq!(
                get_video(&conn, video_id)
                    .expect("读视频")
                    .expect("重复打开把视频弄丢了")
                    .title,
                "重开也不能少"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v35 → v36：加 views_base/play_base_ms/cp_partial/cp_incomplete，数据不丢。
    #[test]
    fn v35_database_upgrades_to_v36_and_keeps_base_data() {
        let (dir, conn) = temp_db("p12-v35");
        conn.execute(
            "INSERT INTO sync_video
                (key, title, updated_at)
             VALUES ('doc#1', '旧视频', 1)",
            [],
        )
        .expect("插入旧投影");
        for column in ["views_base", "play_base_ms"] {
            conn.execute_batch(&format!("ALTER TABLE sync_video DROP COLUMN {column};"))
                .expect("删 base 列");
        }
        for column in ["cp_partial", "cp_incomplete"] {
            conn.execute_batch(&format!(
                "ALTER TABLE sync_partition_state DROP COLUMN {column};"
            ))
            .expect("删 cp 标记");
        }
        set_user_version(&conn, 35).expect("退回 v35");
        drop(conn);

        let conn = open_db(&dir.join("wenman.db")).expect("v35 库重新打开");
        assert_v30_schema(&conn);
        assert_eq!(user_version(&conn).expect("读版本"), SCHEMA_VERSION);
        let (views_base, play_base): (i64, i64) = conn
            .query_row(
                "SELECT views_base, play_base_ms FROM sync_video WHERE key = 'doc#1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("读 base");
        assert_eq!((views_base, play_base), (0, 0), "v35 没有 base，新列默认 0");
        let title: String = conn
            .query_row("SELECT title FROM sync_video WHERE key = 'doc#1'", [], |row| {
                row.get(0)
            })
            .expect("读旧标题");
        assert_eq!(title, "旧视频", "旧投影行不能丢");

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v34 → v35：加 meta 每字段 order / cp_gen，旧 meta_order 回填，数据不丢。
    #[test]
    fn v34_database_upgrades_to_v35_and_backfills_meta_orders() {
        let (dir, conn) = temp_db("p12-v34");
        conn.execute(
            "INSERT INTO sync_video
                (key, duration_ms, width, height, meta_order, updated_at)
             VALUES ('doc#1', 1000, 1920, 1080, 7, 1)",
            [],
        )
        .expect("插入旧投影行");
        // 模拟 v34：没有三列 order / cp_gen。
        for column in ["duration_order", "width_order", "height_order"] {
            conn.execute_batch(&format!("ALTER TABLE sync_video DROP COLUMN {column};"))
                .expect("删 v35 列");
        }
        conn.execute_batch("ALTER TABLE sync_partition_state DROP COLUMN cp_gen;")
            .expect("删 cp_gen");
        set_user_version(&conn, 34).expect("退回 v34");
        drop(conn);

        let conn = open_db(&dir.join("wenman.db")).expect("v34 库重新打开");
        assert_v30_schema(&conn);
        assert_eq!(user_version(&conn).expect("读版本"), SCHEMA_VERSION);
        let (du_order, w_order, h_order): (i64, i64, i64) = conn
            .query_row(
                "SELECT duration_order, width_order, height_order
                   FROM sync_video WHERE key = 'doc#1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("读 order");
        assert_eq!((du_order, w_order, h_order), (7, 7, 7), "旧 meta_order 应回填");
        let (duration, width, height): (i64, i64, i64) = conn
            .query_row(
                "SELECT duration_ms, width, height FROM sync_video WHERE key = 'doc#1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("读 meta");
        assert_eq!((duration, width, height), (1000, 1920, 1080));

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v33 → v34：只加 4 张投影表，旧 sync_channel / sync_op 一行不丢。
    #[test]
    fn v33_database_upgrades_to_v34_and_keeps_existing_sync_rows() {
        let (dir, conn) = temp_db("p12-v33");
        conn.execute(
            "INSERT INTO sync_channel (partition, channel_id, title, updated_at)
             VALUES ('video', -100123, '旧测试频道', 1)",
            [],
        )
        .expect("插入 sync_channel");
        conn.execute(
            "INSERT INTO sync_op
                (partition, dev, seq, idx, op, entity, key, field, value,
                 authored_at, state, msg_id, created_at)
             VALUES ('video', 'devA', 1, 0, 'title', 'video', 'doc#1', 'title',
                     '\"旧标题\"', 1, 'pending', NULL, 1)",
            [],
        )
        .expect("插入旧 op");

        // 模拟 v33 库：拆掉 4 张投影表，版本退回 33。
        for table in PROJECTION_TABLES {
            conn.execute(&format!("DROP TABLE {table}"), [])
                .expect("删 v34 投影表");
        }
        set_user_version(&conn, 33).expect("退回 v33");
        drop(conn);

        let conn = open_db(&dir.join("wenman.db")).expect("v33 库重新打开");
        assert_v30_schema(&conn);
        assert_eq!(user_version(&conn).expect("读版本"), SCHEMA_VERSION);
        for table in PROJECTION_TABLES {
            assert!(
                table_exists(&conn, table).expect("查投影表"),
                "v33 → v34 必须补建 {table}"
            );
        }
        let channel_id: i64 = conn
            .query_row(
                "SELECT channel_id FROM sync_channel WHERE partition = 'video'",
                [],
                |row| row.get(0),
            )
            .expect("读 sync_channel");
        assert_eq!(channel_id, -100123, "v33 的频道身份必须保留");
        let ops: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_op WHERE key = 'doc#1'", [], |row| {
                row.get(0)
            })
            .expect("数 op");
        assert_eq!(ops, 1, "v33 → v34 不许丢 pending op");

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v32 → 最新：加 `sync_channel` 与 v34 投影表；旧 sync_op / sync_segment 一行不丢。
    #[test]
    fn v32_database_upgrades_to_v33_and_keeps_sync_rows() {
        let (dir, conn) = temp_db("p12-v32");
        conn.execute(
            "INSERT INTO sync_op
                (partition, dev, seq, idx, op, entity, key, field, value,
                 authored_at, state, msg_id, created_at)
             VALUES ('video', 'devA', 1, 0, 'title', 'video', 'doc#1', 'title',
                     '\"旧标题\"', 1, 'pending', NULL, 1)",
            [],
        )
        .expect("插入旧 op");
        conn.execute(
            "INSERT INTO sync_segment
                (partition, msg_id, dev, first_seq, last_seq, count, sha, date, applied)
             VALUES ('video', 1, 'devA', 1, 1, 1, 'sha', 1, 1)",
            [],
        )
        .expect("插入旧段");

        // 模拟 v32 库：没有 sync_channel，版本退回 32。
        conn.execute_batch("DROP TABLE sync_channel;")
            .expect("删 v33 新表");
        set_user_version(&conn, 32).expect("退回 v32");
        drop(conn);

        let conn = open_db(&dir.join("wenman.db")).expect("v32 库重新打开");
        assert_v30_schema(&conn);
        assert_eq!(user_version(&conn).expect("读版本"), SCHEMA_VERSION);
        assert!(
            table_exists(&conn, "sync_channel").expect("查表"),
            "v33 必须补建 sync_channel"
        );
        for table in PROJECTION_TABLES {
            assert!(
                table_exists(&conn, table).expect("查投影表"),
                "v34 必须补建 {table}"
            );
        }
        let ops: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_op WHERE key = 'doc#1'", [], |row| {
                row.get(0)
            })
            .expect("数 op");
        assert_eq!(ops, 1, "v32 → 最新不许丢 pending op");
        let segments: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_segment WHERE msg_id = 1", [], |row| {
                row.get(0)
            })
            .expect("数段");
        assert_eq!(segments, 1, "v32 → 最新不许丢已见段");

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 直接重复执行 `migrate_v30`：建表/索引走 IF NOT EXISTS，回填不覆盖已有键。
    #[test]
    fn migrate_v30_is_idempotent_and_keeps_existing_keys() {
        let (dir, conn) = temp_db("p12-idem");

        // 已经手工写了键的行（模拟业务层写入）：回填不能覆盖。
        let manual = {
            conn.execute(
                "INSERT INTO video_items (title, size_bytes, doc_id, sync_key, created_at, updated_at)
                 VALUES ('手工键', 1, 100, 'manual#keep', 0, 0)",
                [],
            )
            .expect("插入手工键行");
            conn.last_insert_rowid()
        };
        // 还没键的行：重跑回填要补上。
        let backfill = {
            conn.execute(
                "INSERT INTO video_items (title, size_bytes, doc_id, created_at, updated_at)
                 VALUES ('待回填', 1, 8888, 0, 0)",
                [],
            )
            .expect("插入待回填行");
            conn.last_insert_rowid()
        };

        conn.execute(
            "INSERT INTO sync_segment
                (partition, msg_id, dev, first_seq, last_seq, count, sha, date, applied)
             VALUES ('video', 77, 'devA', 1, 3, 3, 'abc', 1, 1)",
            [],
        )
        .expect("插入段");

        migrate_v30(&conn).expect("第二次执行 v30");
        migrate_v30(&conn).expect("第三次执行 v30");

        let manual_key: String = conn
            .query_row(
                "SELECT sync_key FROM video_items WHERE id = ?1",
                params![manual],
                |row| row.get(0),
            )
            .expect("读手工键");
        assert_eq!(manual_key, "manual#keep", "回填不许覆盖已有 sync_key");
        let filled: String = conn
            .query_row(
                "SELECT sync_key FROM video_items WHERE id = ?1",
                params![backfill],
                |row| row.get(0),
            )
            .expect("读回填键");
        assert_eq!(filled, "doc#8888");
        let segments: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_segment WHERE msg_id = 77", [], |row| {
                row.get(0)
            })
            .expect("读段数");
        assert_eq!(segments, 1, "重复迁移不能重复插数据");

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod volume_authority_tests {
    use super::*;
    use tempfile::tempdir;

    fn chapter_asset(
        conn: &Connection,
        work_id: i64,
        volume_no: i64,
        chapter_no: f64,
    ) -> i64 {
        let key = format!("chapter-{chapter_no:.3}");
        let path = format!("/tmp/does-not-exist/{work_id}/{key}.cbz");
        conn.execute(
            "INSERT INTO assets(
                 work_id, unit_type, unit_key, volume_no, chapter_no, chapter_title,
                 asset_path, asset_format, page_count, status, created_at, updated_at
             ) VALUES (?1, 'chapter', ?2, ?3, ?4, ?5, ?6, 'cbz', 1, 'local', 1, 1)",
            params![
                work_id,
                key,
                volume_no,
                chapter_no,
                format!("ch {chapter_no}"),
                path
            ],
        )
        .expect("插入章节资产");
        conn.last_insert_rowid()
    }

    #[test]
    fn apply_work_volumes_syncs_assets_volume_no_and_keeps_missing_chapters_readable() {
        let dir = tempdir().expect("临时目录");
        let conn = open_db(&dir.path().join("wenman.db")).expect("开库");
        let work_id = insert_work(&conn, "manga", "映射权威测试", None).expect("作品");

        // 本地三话都在卷 1；映射把第 1 话排到卷 2、第 3 话排到卷 3，第 2 话缺号。
        let asset1 = chapter_asset(&conn, work_id, 1, 1.0);
        let asset2 = chapter_asset(&conn, work_id, 1, 2.0);
        let asset3 = chapter_asset(&conn, work_id, 1, 3.0);
        conn.execute(
            "INSERT INTO volumes(work_id, volume_no, title, page_count, created_at, updated_at)
             VALUES (?1, 1, '第1卷', 3, 1, 1)",
            params![work_id],
        )
        .expect("初始卷");
        let volume_id = conn.last_insert_rowid();
        for (index, (asset_id, chapter_no)) in
            [(asset1, 1.0), (asset2, 2.0), (asset3, 3.0)].iter().enumerate()
        {
            conn.execute(
                "INSERT INTO page_index(
                     volume_id, asset_id, page_no, file_name, data_offset,
                     compressed_size, uncompressed_size, compression_method, crc32,
                     chapter_no, chapter_title
                 ) VALUES (?1, ?2, ?3, ?4, 0, 0, 0, 0, 0, ?5, ?6)",
                params![
                    volume_id,
                    asset_id,
                    (index + 1) as i64,
                    format!("p{}.png", index + 1),
                    chapter_no,
                    format!("ch {chapter_no}")
                ],
            )
            .expect("初始页索引");
        }
        upsert_volume_chapter_map(
            &conn,
            work_id,
            &[
                crate::volume_map::ChapterMapping {
                    volume_no: Some(2),
                    chapter_no: 1.0,
                    title: None,
                    provider: "test".to_string(),
                    provider_id: None,
                },
                crate::volume_map::ChapterMapping {
                    volume_no: Some(3),
                    chapter_no: 3.0,
                    title: None,
                    provider: "test".to_string(),
                    provider_id: None,
                },
            ],
        )
        .expect("写卷话映射");

        let plan = apply_work_volumes(&conn, work_id).expect("应用卷话映射");
        assert_eq!(
            plan.volumes
                .iter()
                .map(|volume| volume.volume_no)
                .collect::<Vec<_>>(),
            vec![1, 2, 3],
            "缺号的第 2 话应保留在资产卷 1，而不是落未归卷"
        );
        assert!(plan.unassigned_chapters.is_empty());
        assert_eq!(plan.volumes[0].page_count, 1);
        assert_eq!(plan.volumes[1].page_count, 1);
        assert_eq!(plan.volumes[2].page_count, 1);

        // assets.volume_no 跟着 plan 同步：1→2、2→1（缺号保留）、3→3。
        let volume_of = |chapter_no: f64| -> i64 {
            conn.query_row(
                "SELECT volume_no FROM assets
                  WHERE work_id = ?1 AND ABS(chapter_no - ?2) < 0.0005
                    AND deleted_at IS NULL",
                params![work_id, chapter_no],
                |row| row.get(0),
            )
            .expect("读资产卷号")
        };
        assert_eq!(volume_of(1.0), 2);
        assert_eq!(volume_of(2.0), 1);
        assert_eq!(volume_of(3.0), 3);

        let (_, pages) = get_unit_asset(&conn, work_id, 2, Some(1.0))
            .expect("读资产")
            .expect("第 1 话在卷 2 可读");
        assert_eq!(pages, vec!["p1.png".to_string()]);
        // 即使调用方拿的是旧卷号 1，也按话号跨卷回退，不允许报“没有本地可读资产”。
        let (_, fallback_pages) = get_unit_asset(&conn, work_id, 1, Some(2.0))
            .expect("读资产")
            .expect("第 2 话跨卷回退可读");
        assert_eq!(fallback_pages, vec!["p2.png".to_string()]);
        assert_eq!(
            active_chapter_numbers(&conn, work_id).expect("活跃话号"),
            vec![1.0, 2.0, 3.0]
        );
        let null_asset_pages: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM page_index p
                 JOIN volumes v ON v.id = p.volume_id
                 WHERE v.work_id = ?1 AND p.asset_id IS NULL",
                params![work_id],
                |row| row.get(0),
            )
            .expect("数页索引");
        assert_eq!(null_asset_pages, 0, "重建后的 page_index 应保留资产关联");
    }
}

#[cfg(test)]
mod p08_metadata_tests {
    use super::*;

    /// P08-1 / META-05：字段级采纳写权威列（author→works.author，tags→genres）；
    /// reset 同时清空作者/metadata_json。
    #[test]
    fn metadata_field_writes_author_and_genres_authoritatively() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open_db(&dir.path().join("wenman.db")).unwrap();
        let work = insert_work(&conn, "manga", "元数据字段测试", None).unwrap();
        set_work_metadata_field(&conn, work, "author", "作者甲").unwrap();
        let author: Option<String> = conn
            .query_row("SELECT author FROM works WHERE id = ?1", [work], |row| row.get(0))
            .unwrap();
        assert_eq!(author.as_deref(), Some("作者甲"));
        set_work_metadata_field(&conn, work, "tags", "R18、恋爱").unwrap();
        let text: String = conn
            .query_row(
                "SELECT metadata_json FROM works WHERE id = ?1",
                [work],
                |row| row.get(0),
            )
            .unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(value.get("genres").and_then(|v| v.as_array()).is_some());
        assert!(value.get("tags").is_none(), "tags 不能再写死键");
        reset_work_metadata(&conn, work).unwrap();
        let (author, json): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT author, metadata_json FROM works WHERE id = ?1",
                [work],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(author.is_none());
        assert!(json.is_none());
    }
}

#[cfg(test)]
mod p08_volume_transaction_tests {
    use super::*;

    fn volume(no: i64, title: &str) -> crate::metadata::VolumeMetadata {
        crate::metadata::VolumeMetadata {
            volume_no: no,
            title: title.to_string(),
            subtitle: None,
            cover_url: None,
            provider: "bangumi".to_string(),
            provider_id: "1".to_string(),
        }
    }

    /// P08-2 / META-12：卷元数据刷新要替换旧集合（卷数变少/换源不残留），
    /// 总卷数口径同时覆盖在线元数据、映射与本地卷。
    #[test]
    fn volume_metadata_refresh_prunes_stale_and_total_volumes_unifies() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open_db(&dir.path().join("wenman.db")).unwrap();
        let work = insert_work(&conn, "manga", "卷元数据测试", None).unwrap();
        upsert_volume_metadata(&conn, work, &[volume(1, "一卷"), volume(2, "二卷")]).unwrap();
        assert_eq!(get_volume_metadata_count(&conn, work).unwrap(), 2);
        assert_eq!(work_total_volumes(&conn, work).unwrap(), Some(2));
        upsert_volume_metadata(&conn, work, &[volume(1, "一卷")]).unwrap();
        assert_eq!(get_volume_metadata_count(&conn, work).unwrap(), 1);
        assert_eq!(work_total_volumes(&conn, work).unwrap(), Some(1));
        insert_volume(&conn, work, 5, "本地第五卷", 10).unwrap();
        assert_eq!(work_total_volumes(&conn, work).unwrap(), Some(5));
        // 空列表是临时失败/无数据，不清旧数据。
        upsert_volume_metadata(&conn, work, &[]).unwrap();
        assert_eq!(get_volume_metadata_count(&conn, work).unwrap(), 1);
    }

    /// P08-2 / META-16：旧库 jobs 有重复行时，ensure_indexes 先去重再建唯一索引，
    /// 之后 enqueue_job 的 ON CONFLICT 才能正常工作。
    #[test]
    fn jobs_unique_index_recovers_from_legacy_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open_db(&dir.path().join("wenman.db")).unwrap();
        conn.execute("DROP INDEX IF EXISTS idx_jobs_unique", []).unwrap();
        insert_job(&conn, "enrich", "42", &json!({})).unwrap();
        insert_job(&conn, "enrich", "42", &json!({})).unwrap();
        let duplicates: i64 = conn
            .query_row("SELECT COUNT(*) FROM jobs WHERE job_type='enrich'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(duplicates, 2);
        ensure_indexes(&conn).unwrap();
        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM jobs WHERE job_type='enrich'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining, 1, "重复 jobs 行应先去重");
        // 唯一的 pending 行存在时 enqueue 不应该再插一条；唯一索引存在时直接 insert 也必须被拒绝。
        assert!(!enqueue_job(&conn, "enrich", "42", "{}").unwrap());
        assert!(insert_job(&conn, "enrich", "42", &json!({})).is_err());
    }
}

#[cfg(test)]
mod p06_novel_tests {
    use super::*;
    use std::io::Write;

    fn make_gbk_epub(path: &Path) {
        let file = File::create(path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let deflated =
            zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        writer
            .start_file("META-INF/container.xml", deflated)
            .unwrap();
        writer
            .write_all(
                br#"<?xml version="1.0"?>
<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf"/></rootfiles>
</container>"#,
            )
            .unwrap();
        writer.start_file("OEBPS/content.opf", deflated).unwrap();
        writer
            .write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <manifest>
    <item id="c1" href="c1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="c1"/></spine>
</package>"#,
            )
            .unwrap();
        // 故意写 GBK 字节：旧实现 String::from_utf8 会直接报错。
        let xhtml = r#"<?xml version="1.0" encoding="GBK"?>
<html><head><title>页眉书名</title></head>
<body>
  <nav>目录导航文字不应进正文</nav>
  <h1>第一章 起点</h1>
  <p>第一段正文，标记 GBK_MARK。</p>
  <p>第二段正文。</p>
</body></html>"#;
        let (bytes, _, _) = encoding_rs::GBK.encode(xhtml);
        writer.start_file("OEBPS/c1.xhtml", deflated).unwrap();
        writer.write_all(&bytes).unwrap();
        writer.finish().unwrap();
    }

    #[test]
    fn epub_parsing_decodes_gbk_drops_head_nav_and_keeps_paragraph_breaks() {
        let dir = tempfile::tempdir().unwrap();
        let epub = dir.path().join("gbk.epub");
        make_gbk_epub(&epub);
        let chapters = parse_epub_chapters(&epub).expect("GBK EPUB 应能解析");
        assert_eq!(chapters.len(), 1);
        let (title, content) = &chapters[0];
        assert!(title.contains("第一章"), "章名应来自 h1：{title}");
        assert!(content.contains("GBK_MARK"), "GBK 正文应正确解码：{content}");
        assert!(!content.contains("页眉书名"), "head/title 不应进正文：{content}");
        assert!(
            !content.contains("目录导航文字"),
            "nav 目录不应进正文：{content}"
        );
        assert!(
            content.split("\n\n").count() >= 2,
            "两个 <p> 之间应保留空行供阅读器分段：{content:?}"
        );
        assert!(
            !content.lines().any(|line| line.trim() == title.trim()),
            "正文不应重复章节标题行：{content:?}"
        );
    }

    #[test]
    fn txt_parsing_drops_title_line_and_import_records_source() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("wenman.db");
        let txt = dir.path().join("book.txt");
        std::fs::write(
            &txt,
            "第1章 开始\n这是第一章正文，标记 TXT_BODY_1。\n\n第2章 继续\n这是第二章正文，标记 TXT_BODY_2。\n",
        )
        .unwrap();
        let chapters = parse_txt_chapters(&txt).unwrap();
        assert_eq!(chapters.len(), 2);
        assert!(!chapters[0].1.contains("第1章 开始"), "TXT 正文不应带标题行");
        assert!(chapters[0].1.contains("TXT_BODY_1"));
        assert!(!chapters[1].1.contains("第2章 继续"));

        let result = import_txt(&db, "P06 测试小说", &txt).unwrap();
        assert_eq!(result.chapter_count, 2);
        let conn = open_db(&db).unwrap();
        let metadata: String = conn
            .query_row(
                "SELECT metadata_json FROM works WHERE id = ?1",
                params![result.work_id],
                |row| row.get(0),
            )
            .unwrap();
        let value: Value = serde_json::from_str(&metadata).unwrap();
        assert!(value.get("novel_source_path").and_then(Value::as_str).is_some());
        assert!(value.get("novel_source_hash").and_then(Value::as_str).is_some());

        // 书库小说本地可读可搜。
        let chapters = list_novel_chapters(&conn, result.work_id).unwrap();
        assert_eq!(chapters.len(), 2);
        let (title, content) = novel_chapter_content(&conn, result.work_id, 2)
            .unwrap()
            .expect("第 2 章可读");
        assert!(title.contains("第2章"));
        assert!(content.contains("TXT_BODY_2"));
        let hits = search_chapters(&conn, "TXT_BODY_2").unwrap();
        assert!(!hits.is_empty(), "FTS 应命中导入的小说正文");
    }

    #[test]
    fn delete_works_cleans_chapters_and_fts_and_reimport_replaces_in_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("wenman.db");
        let txt = dir.path().join("book.txt");
        std::fs::write(&txt, "第1章 开始\n旧正文 OLD_MARK。\n").unwrap();
        let first = import_txt(&db, "P06 删除测试", &txt).unwrap();
        assert!(!first.replaced);
        std::fs::write(&txt, "第1章 开始\n新正文 NEW_MARK。\n").unwrap();
        let second = import_txt(&db, "P06 删除测试", &txt).unwrap();
        assert!(second.replaced, "同作品重导应替换章节而不是追加");
        let conn = open_db(&db).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chapters WHERE work_id = ?1",
                params![second.work_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "重导后不应累积重复章节");
        assert!(
            search_chapters(&conn, "OLD_MARK").unwrap().is_empty(),
            "旧 FTS 条目应被清理"
        );
        assert!(!search_chapters(&conn, "NEW_MARK").unwrap().is_empty());

        delete_works(&conn, &[second.work_id], "test-device").unwrap();
        let chapters: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chapters WHERE work_id = ?1",
                params![second.work_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(chapters, 0, "删除作品必须清掉 chapters");
        assert!(
            search_chapters(&conn, "NEW_MARK").unwrap().is_empty(),
            "删除作品后 FTS 不应再命中"
        );
        assert!(list_novel_chapters(&conn, second.work_id).unwrap().is_empty());
    }
}
