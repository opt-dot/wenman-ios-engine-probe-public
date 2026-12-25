//! 阶段 14A：Telegram 凭据的**内置存储**（`telegram_config` 单行表，schema v37）。
//!
//! ## 为什么从 `telegram.json` 搬到 DB
//!
//! 以前 `api_id / api_hash / proxy / phone` 只存在 `%APPDATA%\<id>\telegram.json`
//! 里。一次测试清理把这个文件删掉之后，release 用户（Pixel）的设置页就变成
//! 「尚未配置」，**用户什么都没做** —— 文件是唯一的真相，而文件会被各种
//! 清理/备份/迁移脚本碰到。
//!
//! 现在 DB 是权威源，`telegram.json` 降级成两件事：
//! 1. **首次启动的导入源**（老库升级时自动搬一次，文件备份成 `telegram.json.bak`）；
//! 2. **兼容导出**（显式命令才写，给还没升级的旧版本/脚本用）。
//!
//! ## 为什么是单行表而不是 8 个 settings
//!
//! 配置要保证「要么一整份、要么没有」：单行 + `NOT NULL` 一次事务写入，
//! 不会出现「api_id 搬过来了、api_hash 还在文件里」的半份配置。`CHECK (id = 1)`
//! 让"第二行"在 SQL 层就写不进去。
//!
//! ## 敏感字段
//!
//! `api_hash` 是账号凭据：不写日志、不写报告、不进截图。对外只给
//! [`masked_hash`]（`0123…cdef`），要明文必须走显式的「显示」命令。

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

/// `api_hash` 的占位文案（`telegram.defaults.json` 里常见）。
pub const PLACEHOLDER_HASH: &str = "在这里填入 api_hash";

/// 一行 Telegram 配置（DB 里的权威值）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramConfigRow {
    pub api_id: i32,
    pub api_hash: String,
    pub proxy_url: Option<String>,
    /// 备用代理（主代理探测失败时按顺序试；`direct` 表示回退到系统/手机 VPN）。
    #[serde(default)]
    pub proxy_fallbacks: Vec<String>,
    pub phone: Option<String>,
    pub channel_id: Option<i64>,
    pub channel_title: Option<String>,
    pub upload_delay_ms: i64,
    pub daily_limit: i64,
    /// 来源：`json-import` / `ui` / `env` / `defaults`
    pub source: String,
    pub updated_at: i64,
}

impl TelegramConfigRow {
    /// 校验并夹取到合法范围（写库前的唯一入口）。
    pub fn validated(mut self, now_ms: i64) -> Result<Self, String> {
        if self.api_id <= 0 {
            return Err(format!(
                "api_id 无效（{}）：请填写 my.telegram.org 上申请到的整数 api_id",
                self.api_id
            ));
        }
        self.api_hash = self.api_hash.trim().to_string();
        if self.api_hash.is_empty() {
            return Err("api_hash 为空：这是 Telegram 的账号级凭据，必须填写".to_string());
        }
        if self.api_hash == PLACEHOLDER_HASH {
            return Err("api_hash 还是占位文案：请替换成真实值".to_string());
        }
        self.proxy_url = self
            .proxy_url
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        // 备用代理：去空白、去重、丢掉空串；最多 5 条（够用且不会拖慢探测）
        let mut seen = std::collections::BTreeSet::new();
        let mut fallbacks = Vec::new();
        for entry in std::mem::take(&mut self.proxy_fallbacks) {
            let trimmed = entry.trim().to_string();
            if trimmed.is_empty() || !seen.insert(trimmed.clone()) {
                continue;
            }
            fallbacks.push(trimmed);
            if fallbacks.len() >= 5 {
                break;
            }
        }
        self.proxy_fallbacks = fallbacks;
        self.phone = self
            .phone
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        self.channel_title = self
            .channel_title
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        self.upload_delay_ms = self.upload_delay_ms.clamp(3_000, 600_000);
        self.daily_limit = self.daily_limit.clamp(0, 200);
        if self.source.trim().is_empty() {
            self.source = "ui".to_string();
        }
        self.updated_at = now_ms.max(0);
        Ok(self)
    }

    /// 对外展示用的掩码（永远不含完整 hash）。
    pub fn masked_hash(&self) -> String {
        masked_hash(&self.api_hash)
    }
}

/// `0123456789abcdef0123456789abcdef` → `0123…cdef`；太短就整段打星。
pub fn masked_hash(hash: &str) -> String {
    let hash = hash.trim();
    let chars: Vec<char> = hash.chars().collect();
    if chars.len() < 12 {
        return "********".to_string();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

/// 读唯一一行；没有就返回 `Ok(None)`（= 未配置）。
pub fn load(conn: &Connection) -> Result<Option<TelegramConfigRow>, String> {
    conn.query_row(
        "SELECT api_id, api_hash, proxy_url, phone, channel_id, channel_title,
                upload_delay_ms, daily_limit, source, updated_at, proxy_fallbacks
           FROM telegram_config WHERE id = 1",
        [],
        |row| {
            let fallbacks: Option<String> = row.get(10)?;
            Ok(TelegramConfigRow {
                api_id: row.get::<_, i64>(0)? as i32,
                api_hash: row.get(1)?,
                proxy_url: row.get(2)?,
                proxy_fallbacks: fallbacks
                    .as_deref()
                    .and_then(|text| serde_json::from_str::<Vec<String>>(text).ok())
                    .unwrap_or_default(),
                phone: row.get(3)?,
                channel_id: row.get(4)?,
                channel_title: row.get(5)?,
                upload_delay_ms: row.get(6)?,
                daily_limit: row.get(7)?,
                source: row.get(8)?,
                updated_at: row.get(9)?,
            })
        },
    )
    .optional()
    .map_err(|error| format!("读 telegram_config 失败：{error}"))
}

/// 写入/覆盖唯一一行。校验失败**不会**动旧行（调用方先校验再落库）。
pub fn save(conn: &Connection, row: TelegramConfigRow) -> Result<TelegramConfigRow, String> {
    let row = row.validated(now_ms())?;
    let fallbacks = serde_json::to_string(&row.proxy_fallbacks)
        .map_err(|error| format!("序列化备用代理失败：{error}"))?;
    conn.execute(
        "INSERT INTO telegram_config
            (id, api_id, api_hash, proxy_url, phone, channel_id, channel_title,
             upload_delay_ms, daily_limit, source, updated_at, proxy_fallbacks)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(id) DO UPDATE SET
             api_id = excluded.api_id,
             api_hash = excluded.api_hash,
             proxy_url = excluded.proxy_url,
             phone = excluded.phone,
             channel_id = excluded.channel_id,
             channel_title = excluded.channel_title,
             upload_delay_ms = excluded.upload_delay_ms,
             daily_limit = excluded.daily_limit,
             source = excluded.source,
             updated_at = excluded.updated_at,
             proxy_fallbacks = excluded.proxy_fallbacks",
        rusqlite::params![
            row.api_id,
            row.api_hash,
            row.proxy_url,
            row.phone,
            row.channel_id,
            row.channel_title,
            row.upload_delay_ms,
            row.daily_limit,
            row.source,
            row.updated_at,
            fallbacks,
        ],
    )
    .map_err(|error| format!("写 telegram_config 失败：{error}"))?;
    Ok(row)
}

/// 清掉配置（用户显式「清除配置」，二次确认之后才允许调）。
pub fn clear(conn: &Connection) -> Result<bool, String> {
    let rows = conn
        .execute("DELETE FROM telegram_config WHERE id = 1", [])
        .map_err(|error| format!("删 telegram_config 失败：{error}"))?;
    Ok(rows > 0)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::open_db;

    fn db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().expect("临时目录");
        let conn = open_db(&dir.path().join("wenman.db")).expect("开库");
        (dir, conn)
    }

    fn row() -> TelegramConfigRow {
        TelegramConfigRow {
            api_id: 12345678,
            api_hash: "0123456789abcdef0123456789abcdef".to_string(),
            proxy_url: Some("http://127.0.0.1:7897".to_string()),
            proxy_fallbacks: vec!["direct".to_string()],
            phone: Some("+8613800000000".to_string()),
            channel_id: None,
            channel_title: None,
            upload_delay_ms: 15_000,
            daily_limit: 0,
            source: "ui".to_string(),
            updated_at: 0,
        }
    }

    #[test]
    fn fallbacks_round_trip_and_are_cleaned() {
        let (_dir, conn) = db();
        let saved = save(&conn, row()).expect("保存");
        assert_eq!(saved.proxy_fallbacks, vec!["direct".to_string()]);
        let loaded = load(&conn).expect("读").expect("有行");
        assert_eq!(loaded.proxy_fallbacks, vec!["direct".to_string()]);

        let mut messy = row();
        messy.proxy_fallbacks = vec![
            " http://127.0.0.1:7897 ".to_string(),
            "".to_string(),
            "http://127.0.0.1:7897".to_string(),
            "direct".to_string(),
        ];
        let saved = save(&conn, messy).expect("保存脏数据");
        assert_eq!(
            saved.proxy_fallbacks,
            vec!["http://127.0.0.1:7897".to_string(), "direct".to_string()],
            "去空白 + 去重 + 丢空串"
        );
    }

    #[test]
    fn saves_then_loads_the_single_row() {
        let (_dir, conn) = db();
        assert!(load(&conn).expect("空表").is_none());
        let saved = save(&conn, row()).expect("保存");
        assert!(saved.updated_at > 0);
        let loaded = load(&conn).expect("读").expect("有行");
        assert_eq!(loaded.api_id, 12345678);
        assert_eq!(loaded.api_hash, row().api_hash);
        assert_eq!(loaded.proxy_url.as_deref(), Some("http://127.0.0.1:7897"));
        assert_eq!(loaded.source, "ui");
    }

    #[test]
    fn save_is_an_upsert_not_a_second_row() {
        let (_dir, conn) = db();
        save(&conn, row()).expect("第一次");
        let mut second = row();
        second.api_id = 999;
        second.proxy_url = None;
        save(&conn, second).expect("第二次");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM telegram_config", [], |row| row.get(0))
            .expect("数行");
        assert_eq!(count, 1, "单行表：覆盖而不是新增");
        let loaded = load(&conn).expect("读").expect("有行");
        assert_eq!(loaded.api_id, 999);
        assert_eq!(loaded.proxy_url, None);
    }

    #[test]
    fn invalid_rows_do_not_touch_the_existing_config() {
        let (_dir, conn) = db();
        save(&conn, row()).expect("先存一份好的");
        for mut bad in [row(), row(), row()] {
            bad.api_hash = "   ".to_string();
            assert!(save(&conn, bad).is_err(), "空 hash 必须拒绝");
        }
        let mut placeholder = row();
        placeholder.api_hash = PLACEHOLDER_HASH.to_string();
        assert!(save(&conn, placeholder).is_err(), "占位文案必须拒绝");
        let mut zero = row();
        zero.api_id = 0;
        assert!(save(&conn, zero).is_err(), "api_id=0 必须拒绝");
        let loaded = load(&conn).expect("读").expect("旧配置还在");
        assert_eq!(loaded.api_id, 12345678, "坏配置不能覆盖旧 DB");
    }

    #[test]
    fn clear_removes_the_row() {
        let (_dir, conn) = db();
        save(&conn, row()).expect("保存");
        assert!(clear(&conn).expect("清除"));
        assert!(load(&conn).expect("读").is_none());
        assert!(!clear(&conn).expect("再清一次"), "重复清空返回 false");
    }

    #[test]
    fn masked_hash_never_leaks_the_middle() {
        let masked = masked_hash("0123456789abcdef0123456789abcdef");
        assert_eq!(masked, "0123…cdef");
        assert!(!masked.contains("4b0656daff8e"));
        assert_eq!(masked_hash("short"), "********");
        assert_eq!(masked_hash(""), "********");
        assert_eq!(masked_hash("123456789012"), "1234…9012");
    }

    #[test]
    fn schema_is_current_and_the_table_exists() {
        let (_dir, conn) = db();
        let version: i32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("版本");
        assert_eq!(version, crate::store::SCHEMA_VERSION);
        assert!(
            version >= 37,
            "telegram_config 是 v37 引入的，当前 {version}"
        );
        let name: String = conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE type='table' AND name='telegram_config'",
                [],
                |row| row.get(0),
            )
            .expect("表存在");
        assert_eq!(name, "telegram_config");
        // v38 的代理候选列必须在
        let columns: Vec<String> = conn
            .prepare("PRAGMA table_info(telegram_config)")
            .expect("列信息")
            .query_map([], |row| row.get::<_, String>(1))
            .expect("列信息")
            .filter_map(Result::ok)
            .collect();
        for column in ["api_id", "api_hash", "proxy_url", "proxy_fallbacks", "phone"] {
            assert!(columns.contains(&column.to_string()), "缺列 {column}");
        }
    }
}
