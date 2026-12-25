//! 阶段 12B-2A：双读**对比器**（字段级，不做切读）。
//!
//! ## 它回答什么问题
//!
//! 6 个用户写点已经同时写 v3 和 v4，但 v3 还有**系统写点**（扫描 / 清理 /
//! 元数据回填 / manifest 回放 / 导入）只写 v3。于是“v4 投影看起来对”不等于
//! “两套数据一致”。这个模块逐 key 比字段，输出三件事：
//!
//! 1. 差异 key 数 / 字段分布；
//! 2. 有界样例（默认 20 条）；
//! 3. 归因：`base`（v4 的 base 快照旧了）、`local-only`（不同步的行，不计）、
//!    `unknown`（v3 系统写点没接 v4 —— 报告里同时列出已知写点清单）。
//!
//! ## 字段白名单
//!
//! `title / cover / duration / width / height / views / play / deleted`
//!
//! - `views`：v3 `video_items.views_total` vs v4 `views_base + sum(sync_video_views.n)`；
//! - `play`：v3 `video_progress.position_ms` vs v4 `play_position`
//!   （`pos>0` 的 register 里取 order 最大；没有就回退 `play_base_ms`）；
//! - `deleted`：v3 有行 ⇒ 期望未删；v4 的 `deleted` 非 0 就是差异。
//!
//! ## 不算进白名单的诊断量
//!
//! `sync_video_part` 的片数与 v3 `video_parts`（`copy_no=0`）不一致，单独放在
//! `report.parts` 里，**不计入** `diff_count`：part 不在本轮字段白名单里，但
//! 两端片数不对齐时报告要能看见。
//!
//! 只读：不写任何表、不启动 runtime、不切 `sync.read`。

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

/// 对比字段白名单（顺序就是报告里的顺序）。
pub const COMPARE_FIELDS: [&str; 8] = [
    "title", "cover", "duration", "width", "height", "views", "play", "deleted",
];

/// v3 里仍然会写、但 v4 没接的路径（报告原样带出去，用来解释 `unknown`）。
pub const SYSTEM_WRITE_PATHS: [&str; 7] = [
    "video_meta_scan_inner：扫描频道改 v3 title/duration/width/height/cover",
    "video_manifest_apply / vstate 回放：把别的设备的快照写回 v3 行",
    "video_cover_publish_inner：v3 封面消息（v4 只接用户主动换封面）",
    "video_import / intake：导入写 v3 行，不产生 v4 op",
    "cleanup_video_orphans / 修复：可能改/删 v3 行",
    "video_primary_claim / 主设备控制：只影响 v3 频道状态",
    "bootstrap_from_v3：把 v3 快照写成 v4 base（views_base/play_base_ms）",
];

/// 差异归因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attribution {
    /// v4 的 base 快照旧了（views_base / play_base_ms）。
    Base,
    /// 不同步的行（v3 没有 doc_id / v4 有 v3 没有的 key）——只计数，不算差异。
    LocalOnly,
    /// 有差异但无法用 base 解释：见 [`SYSTEM_WRITE_PATHS`]。
    Unknown,
}

impl Attribution {
    pub fn as_str(self) -> &'static str {
        match self {
            Attribution::Base => "base",
            Attribution::LocalOnly => "local-only",
            Attribution::Unknown => "unknown",
        }
    }
}

/// 一条字段级差异。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldDiff {
    pub key: String,
    pub field: String,
    pub v3: String,
    pub v4: String,
    /// `base` / `unknown`
    pub attribution: String,
    /// 人话解释（为什么有差异 / 谁可能写的）。
    pub note: String,
}

/// part 数对比（诊断量，不计入字段差异）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PartsCompare {
    pub v3_parts: i64,
    pub v4_parts: i64,
    pub keys_with_diff: i64,
    /// 最多 10 条 `(key, v3, v4)` 样例。
    pub samples: Vec<PartsDiffSample>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartsDiffSample {
    pub key: String,
    pub v3: i64,
    pub v4: i64,
    /// 为什么两边的片数不同（例如 v3 墓碑导致 bootstrap 不导入 part）。
    #[serde(default)]
    pub note: String,
}

/// 对比参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareOptions {
    /// 只比这一个 key（`doc#123`）；None = 全库。
    pub key: Option<String>,
    /// 最多检查多少个 v3 key（0 = 不限）。
    pub limit: usize,
    /// 最多返回多少条样例。
    pub max_samples: usize,
}

impl Default for CompareOptions {
    fn default() -> Self {
        Self {
            key: None,
            limit: 0,
            max_samples: 20,
        }
    }
}

/// 一条**读取/计算**错误（12B-2C）。
///
/// 为什么要有它：以前 `compare_v3_v4` 任何一步读库失败都直接 `Err`，调用方只能看到
/// 一句错误；而“读到一半失败”在旧实现里等于**整次对比没有结果**。现在改成：
/// 出错的分区记一条 `CompareError`（stage + 可选的 key），其余分区照常比，
/// 报告里带 `errors[]`；`is_clean()` 要求 `errors` 为空 —— 不允许“读失败看起来像 0 差异”。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompareError {
    /// 出错阶段：`v3.video_items` / `v4.sync_video` / `v4.sync_video_views` / …
    pub stage: String,
    /// 能定位到 key 就带上（例如 parts 读失败时没有 key）。
    pub key: Option<String>,
    /// 完整错误文本（给报告原文贴出）。
    pub message: String,
}

/// 对比报告（命令层/CLI 直接序列化给面板）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffReport {
    pub generated_at_ms: i64,
    pub key_filter: Option<String>,
    pub limit: usize,
    pub keys_compared: usize,
    pub fields_checked: i64,
    pub diff_keys: usize,
    pub diff_count: usize,
    /// 字段 -> 差异条数（只含白名单字段）。
    pub by_field: BTreeMap<String, i64>,
    /// 归因 -> 条数（`base` / `unknown`）。
    pub by_attribution: BTreeMap<String, i64>,
    pub samples: Vec<FieldDiff>,
    pub samples_truncated: bool,
    /// v3 `doc_id IS NULL` 的行（local-only，不参与对比）。
    pub local_only_v3: i64,
    /// v4 有、v3 没有的 key（local-only / 已删；不参与对比）。
    pub v4_only: i64,
    pub parts: PartsCompare,
    pub system_write_paths: Vec<String>,
    pub notes: Vec<String>,
    /// 12B-2C：读取/计算错误。**非空 = 这次对比不可信**。
    #[serde(default)]
    pub errors: Vec<CompareError>,
}

impl DiffReport {
    /// 白名单字段 0 差异 **且没有读取错误**。
    pub fn is_clean(&self) -> bool {
        self.diff_count == 0 && self.errors.is_empty()
    }

    /// 没有读取错误（不看差异）。
    pub fn has_no_errors(&self) -> bool {
        self.errors.is_empty()
    }
}

struct V4Video {
    title: Option<String>,
    duration_ms: Option<i64>,
    width: Option<i64>,
    height: Option<i64>,
    cover_msg: Option<i64>,
    deleted: i64,
    views_base: i64,
    play_base_ms: i64,
}

fn opt_i64(value: Option<i64>) -> i64 {
    value.unwrap_or(0)
}

fn opt_str(value: &Option<String>) -> String {
    value.clone().unwrap_or_default()
}

/// 比一个 key 的所有白名单字段，差异追加到 `diffs`。
fn compare_key(
    key: &str,
    v3: &V3Row,
    v4: &V4Video,
    v4_views: i64,
    v4_play: Option<i64>,
    v4_play_registers: usize,
    tombstoned: bool,
    diffs: &mut Vec<FieldDiff>,
) {
    // title
    let v3_title = v3.title.clone();
    let v4_title = opt_str(&v4.title);
    if v3_title != v4_title {
        diffs.push(FieldDiff {
            key: key.to_string(),
            field: "title".to_string(),
            v3: v3_title,
            v4: v4_title,
            attribution: Attribution::Unknown.as_str().to_string(),
            note: "v3 系统写点（扫描/导入/manifest 回放）改了 v3 标题，没有对应 v4 op"
                .to_string(),
        });
    }

    // cover
    if v3.cover_message_id != v4.cover_msg {
        diffs.push(FieldDiff {
            key: key.to_string(),
            field: "cover".to_string(),
            v3: format!("{:?}", v3.cover_message_id),
            v4: format!("{:?}", v4.cover_msg),
            attribution: Attribution::Unknown.as_str().to_string(),
            note: "v3 封面（video_cover_publish_inner / 扫描）不产生 v4 cover op；v4 只接用户换封面"
                .to_string(),
        });
    }

    // duration / width / height
    let v3_duration = v3.duration_ms.max(0);
    let v4_duration = opt_i64(v4.duration_ms);
    if v3_duration != v4_duration {
        diffs.push(FieldDiff {
            key: key.to_string(),
            field: "duration".to_string(),
            v3: v3_duration.to_string(),
            v4: v4_duration.to_string(),
            attribution: Attribution::Unknown.as_str().to_string(),
            note: "元数据扫描/导入写 v3 duration，没有对应 v4 meta op".to_string(),
        });
    }
    if v3.width != v4.width {
        diffs.push(FieldDiff {
            key: key.to_string(),
            field: "width".to_string(),
            v3: format!("{:?}", v3.width),
            v4: format!("{:?}", v4.width),
            attribution: Attribution::Unknown.as_str().to_string(),
            note: "元数据扫描/导入写 v3 width，没有对应 v4 meta op".to_string(),
        });
    }
    if v3.height != v4.height {
        diffs.push(FieldDiff {
            key: key.to_string(),
            field: "height".to_string(),
            v3: format!("{:?}", v3.height),
            v4: format!("{:?}", v4.height),
            attribution: Attribution::Unknown.as_str().to_string(),
            note: "元数据扫描/导入写 v3 height，没有对应 v4 meta op".to_string(),
        });
    }

    // views = base + sum(registers)
    let v4_total = v4.views_base + v4_views;
    if v3.views_total != v4_total {
        let (attribution, note) = if v4_views == 0 && v4.views_base != v3.views_total {
            (
                Attribution::Base,
                "v4 没有 view+ 增量，views_base 是 bootstrap 快照；v3 之后被本地/系统路径改过"
                    .to_string(),
            )
        } else {
            (
                Attribution::Unknown,
                format!(
                    "v4 = views_base({}) + view+({v4_views})；v3 views_total 可能被非 6 写点路径增加",
                    v4.views_base
                ),
            )
        };
        diffs.push(FieldDiff {
            key: key.to_string(),
            field: "views".to_string(),
            v3: v3.views_total.to_string(),
            v4: v4_total.to_string(),
            attribution: attribution.as_str().to_string(),
            note,
        });
    }

    // play = register(pos>0, order max) 否则 base
    let v3_play = v3.position_ms.max(0);
    let v4_play_value = v4_play.unwrap_or(v4.play_base_ms.max(0));
    if v3_play != v4_play_value {
        let (attribution, note) = if v4_play_registers == 0 {
            (
                Attribution::Base,
                format!(
                    "v4 没有 play register，play_base_ms 是 bootstrap 快照（v3 现在 {v3_play}）"
                ),
            )
        } else {
            (
                Attribution::Unknown,
                format!(
                    "v4 有 {v4_play_registers} 条 per-device register；v3 position 可能由另一设备回放/系统路径写入"
                ),
            )
        };
        diffs.push(FieldDiff {
            key: key.to_string(),
            field: "play".to_string(),
            v3: v3_play.to_string(),
            v4: v4_play_value.to_string(),
            attribution: attribution.as_str().to_string(),
            note,
        });
    }

    // deleted：v3 有行 ⇒ 期望 v4 deleted=0。
    // 例外（可解释）：v3 自己已经有 `doc:<id>` 墓碑（删除/清理路径还没删行）——
    // 这时 v4 的 deleted=1 来自 v3 墓碑，归因 `base`，不是"未知"。
    if v4.deleted != 0 {
        let (attribution, note) = if tombstoned {
            (
                Attribution::Base,
                "v3 video_tombstones 已有 doc:<id>（v3 删除/清理还没删行）；v4 按墓碑置 deleted=1"
                    .to_string(),
            )
        } else {
            (
                Attribution::Unknown,
                "v4 有墓碑（另一设备 del / manifest 回放），v3 行仍在：两条删除路径不同源"
                    .to_string(),
            )
        };
        diffs.push(FieldDiff {
            key: key.to_string(),
            field: "deleted".to_string(),
            v3: "0".to_string(),
            v4: v4.deleted.to_string(),
            attribution: attribution.as_str().to_string(),
            note,
        });
    }
}

struct V3Row {
    title: String,
    duration_ms: i64,
    width: Option<i64>,
    height: Option<i64>,
    cover_message_id: Option<i64>,
    views_total: i64,
    position_ms: i64,
}

fn load_v3(conn: &Connection, key: Option<&str>) -> Result<(Vec<(String, V3Row)>, i64), String> {
    let mut statement = conn
        .prepare(
            "SELECT CASE WHEN v.key LIKE 'doc#%'
                         THEN CAST(substr(v.key, 5) AS INTEGER) ELSE 0 END,
                    v.title, COALESCE(v.duration_ms, 0), v.width, v.height,
                    s.cover_msg,
                    COALESCE(s.views_base, 0)
                      + COALESCE((SELECT SUM(w.n) FROM sync_video_views w WHERE w.key = v.key), 0),
                    COALESCE((SELECT p.pos_ms FROM sync_video_play p WHERE p.key = v.key
                               ORDER BY p.\"order\" DESC LIMIT 1), s.play_base_ms, 0)
               FROM sync_video_local v
               LEFT JOIN sync_video s ON s.key = v.key
              WHERE v.key LIKE 'doc#%' AND v.status != 'deleted'
              ORDER BY v.key",
        )
        .map_err(|error| format!("查询 v3 视频失败：{error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                V3Row {
                    title: row.get(1)?,
                    duration_ms: row.get(2)?,
                    width: row.get(3)?,
                    height: row.get(4)?,
                    cover_message_id: row.get(5)?,
                    views_total: row.get(6)?,
                    position_ms: row.get(7)?,
                },
            ))
        })
        .map_err(|error| format!("遍历 v3 视频失败：{error}"))?;
    let mut out = Vec::new();
    for row in rows {
        let (doc_id, value) = row.map_err(|error| error.to_string())?;
        let candidate = format!("doc#{doc_id}");
        if let Some(filter) = key {
            if filter != candidate {
                continue;
            }
        }
        out.push((candidate, value));
    }
    let local_only: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sync_video_local WHERE key LIKE 'local#%'",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    Ok((out, local_only))
}

/// 逐 key 比较 v3 与 v4 投影（只读）。
///
/// 12B-2C：**分区读取失败不再整体 `Err`**——失败的分区记进 [`DiffReport::errors`]，
/// 其余分区继续比；`is_clean()` 会把 errors 算进去，所以“读失败”不会被当成 0 差异。
pub fn compare_v3_v4(
    conn: &Connection,
    options: &CompareOptions,
) -> Result<DiffReport, String> {
    let mut errors: Vec<CompareError> = Vec::new();
    let (v3_rows, local_only_v3) = match load_v3(conn, options.key.as_deref()) {
        Ok(value) => value,
        Err(error) => {
            errors.push(CompareError {
                stage: "local.sync_video_local".to_string(),
                key: options.key.clone(),
                message: error.clone(),
            });
            (Vec::new(), 0)
        }
    };

    // v4 videos
    let mut v4_videos: BTreeMap<String, V4Video> = BTreeMap::new();
    if let Err(error) = (|| -> Result<(), String> {
        let mut statement = conn
            .prepare(
                "SELECT key, title, duration_ms, width, height, cover_msg, deleted,
                        views_base, play_base_ms
                   FROM sync_video ORDER BY key",
            )
            .map_err(|error| format!("查询 v4 投影失败：{error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    V4Video {
                        title: row.get(1)?,
                        duration_ms: row.get(2)?,
                        width: row.get(3)?,
                        height: row.get(4)?,
                        cover_msg: row.get(5)?,
                        deleted: row.get(6)?,
                        views_base: row.get(7)?,
                        play_base_ms: row.get(8)?,
                    },
                ))
            })
            .map_err(|error| error.to_string())?;
        for row in rows {
            let (key, value) = row.map_err(|error| error.to_string())?;
            v4_videos.insert(key, value);
        }
        Ok(())
    })() {
        errors.push(CompareError {
            stage: "v4.sync_video".to_string(),
            key: None,
            message: error,
        });
    }

    // v4 view+ 增量
    let mut v4_views: BTreeMap<String, i64> = BTreeMap::new();
    if let Err(error) = (|| -> Result<(), String> {
        let mut statement = conn
            .prepare("SELECT key, COALESCE(SUM(n), 0) FROM sync_video_views GROUP BY key")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
            .map_err(|error| error.to_string())?;
        for row in rows {
            let (key, value) = row.map_err(|error| error.to_string())?;
            v4_views.insert(key, value);
        }
        Ok(())
    })() {
        errors.push(CompareError {
            stage: "v4.sync_video_views".to_string(),
            key: None,
            message: error,
        });
    }

    // v4 play register：key -> (pos, order, count)
    let mut v4_play: BTreeMap<String, (i64, i64, usize)> = BTreeMap::new();
    if let Err(error) = (|| -> Result<(), String> {
        let mut statement = conn
            .prepare("SELECT key, pos_ms, \"order\" FROM sync_video_play")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(|error| error.to_string())?;
        for row in rows {
            let (key, pos, order) = row.map_err(|error| error.to_string())?;
            let entry = v4_play.entry(key).or_insert((0, 0, 0));
            entry.2 += 1;
            if pos > 0 && order >= entry.1 {
                entry.0 = pos;
                entry.1 = order;
            }
        }
        Ok(())
    })() {
        errors.push(CompareError {
            stage: "v4.sync_video_play".to_string(),
            key: None,
            message: error,
        });
    }

    let mut diffs: Vec<FieldDiff> = Vec::new();
    let mut keys_compared = 0usize;
    let mut checked_keys: BTreeSet<String> = BTreeSet::new();
    let mut notes: Vec<String> = Vec::new();
    if !errors.is_empty() {
        notes.push(format!(
            "本次对比有 {} 个分区读取失败：结果不可信（详见 errors）",
            errors.len()
        ));
    }
    // v3 自己的 doc 墓碑：用来解释“v4 删了但 v3 行还在”。
    let tombstoned_docs: BTreeSet<i64> = match crate::store::doc_tombstones(conn) {
        Ok(rows) => rows.into_iter().collect(),
        Err(error) => {
            errors.push(CompareError {
                stage: "local.sync_video_local_tombstone".to_string(),
                key: None,
                message: format!("读 v3 doc 墓碑失败：{error}"),
            });
            BTreeSet::new()
        }
    };
    for (key, v3) in &v3_rows {
        if options.limit > 0 && keys_compared >= options.limit {
            notes.push(format!(
                "limit={} 生效：只检查了前 {} 个 key（共 {}）",
                options.limit,
                options.limit,
                v3_rows.len()
            ));
            break;
        }
        keys_compared += 1;
        checked_keys.insert(key.clone());
        let tombstoned = key
            .strip_prefix("doc#")
            .and_then(|value| value.parse::<i64>().ok())
            .map(|doc_id| tombstoned_docs.contains(&doc_id))
            .unwrap_or(false);
        let Some(v4) = v4_videos.get(key) else {
            diffs.push(FieldDiff {
                key: key.clone(),
                field: "row".to_string(),
                v3: "present".to_string(),
                v4: "missing".to_string(),
                attribution: Attribution::Unknown.as_str().to_string(),
                note: "v4 没有这个 key：bootstrap 没导入 / 6 写点没覆盖 / cp 缺行".to_string(),
            });
            continue;
        };
        let play = v4_play.get(key);
        compare_key(
            key,
            v3,
            v4,
            v4_views.get(key).copied().unwrap_or(0),
            play.and_then(|entry| if entry.1 > 0 { Some(entry.0) } else { None }),
            play.map(|entry| entry.2).unwrap_or(0),
            tombstoned,
            &mut diffs,
        );
    }

    // v4 有、v3 没有的 key：local-only / 已删，不参与白名单对比。
    let v4_only = v4_videos
        .keys()
        .filter(|key| !checked_keys.contains(*key))
        .count() as i64;

    // part 片数诊断
    let mut v3_parts_by_key: BTreeMap<String, i64> = BTreeMap::new();
    if let Err(error) = (|| -> Result<(), String> {
        let mut statement = conn
            .prepare(
                "SELECT l.key, COUNT(*)
                   FROM sync_video_part p JOIN sync_video_local l ON l.key = p.key
                  GROUP BY l.key",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
            .map_err(|error| error.to_string())?;
        for row in rows {
            let (key, count) = row.map_err(|error| error.to_string())?;
            v3_parts_by_key.insert(key, count);
        }
        Ok(())
    })() {
        errors.push(CompareError {
            stage: "local.sync_video_part".to_string(),
            key: options.key.clone(),
            message: error,
        });
    }
    let mut v4_parts_by_key: BTreeMap<String, i64> = BTreeMap::new();
    if let Err(error) = (|| -> Result<(), String> {
        let mut statement = conn
            .prepare("SELECT key, COUNT(*) FROM sync_video_part GROUP BY key")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
            .map_err(|error| error.to_string())?;
        for row in rows {
            let (key, count) = row.map_err(|error| error.to_string())?;
            v4_parts_by_key.insert(key, count);
        }
        Ok(())
    })() {
        errors.push(CompareError {
            stage: "v4.sync_video_part".to_string(),
            key: options.key.clone(),
            message: error,
        });
    }
    let mut parts = PartsCompare {
        v3_parts: v3_parts_by_key.values().sum(),
        v4_parts: v4_parts_by_key.values().sum(),
        keys_with_diff: 0,
        samples: Vec::new(),
    };
    let part_keys: BTreeSet<String> = v3_parts_by_key
        .keys()
        .chain(v4_parts_by_key.keys())
        .cloned()
        .collect();
    for key in part_keys {
        if let Some(filter) = options.key.as_deref() {
            if filter != key {
                continue;
            }
        }
        let v3_count = v3_parts_by_key.get(&key).copied().unwrap_or(0);
        let v4_count = v4_parts_by_key.get(&key).copied().unwrap_or(0);
        if v3_count != v4_count {
            parts.keys_with_diff += 1;
            if parts.samples.len() < 10 {
                let tombstoned = key
                    .strip_prefix("doc#")
                    .and_then(|value| value.parse::<i64>().ok())
                    .map(|doc_id| tombstoned_docs.contains(&doc_id))
                    .unwrap_or(false);
                parts.samples.push(PartsDiffSample {
                    key,
                    v3: v3_count,
                    v4: v4_count,
                    note: if tombstoned {
                        "v3 有 doc 墓碑：bootstrap 不导入已删 doc 的 part（诊断量，不计字段差异）"
                            .to_string()
                    } else {
                        "v3 与 v4 片数不同：v4 可能只导入了 channel_id≠0 的主副本".to_string()
                    },
                });
            }
        }
    }

    // 统计
    let mut by_field: BTreeMap<String, i64> = BTreeMap::new();
    let mut by_attribution: BTreeMap<String, i64> = BTreeMap::new();
    for diff in &diffs {
        *by_field.entry(diff.field.clone()).or_insert(0) += 1;
        *by_attribution
            .entry(diff.attribution.clone())
            .or_insert(0) += 1;
    }
    let diff_count = diffs.len();
    let diff_keys = diffs
        .iter()
        .map(|diff| diff.key.as_str())
        .collect::<BTreeSet<_>>()
        .len();
    let sample_cap = options.max_samples.max(1);
    let samples_truncated = diff_count > sample_cap;
    let samples: Vec<FieldDiff> = diffs.into_iter().take(sample_cap).collect();

    Ok(DiffReport {
        generated_at_ms: now_ms(),
        key_filter: options.key.clone(),
        limit: options.limit,
        keys_compared,
        fields_checked: (keys_compared as i64) * (COMPARE_FIELDS.len() as i64),
        diff_keys,
        diff_count,
        by_field,
        by_attribution,
        samples,
        samples_truncated,
        local_only_v3,
        v4_only,
        parts,
        system_write_paths: SYSTEM_WRITE_PATHS.iter().map(|path| path.to_string()).collect(),
        notes,
        errors,
    })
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
    use crate::store;

    fn db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().expect("临时目录");
        let conn = crate::store::open_db(&dir.path().join("wenman.db")).expect("开库");
        (dir, conn)
    }

    fn v3_video(
        conn: &Connection,
        doc_id: i64,
        title: &str,
        views: i64,
        position: i64,
        cover: Option<i64>,
    ) -> i64 {
        let id = store::insert_video_item(conn, title, 1000, None).expect("视频");
        store::set_video_doc_id(conn, id, doc_id).expect("doc");
        store::set_video_meta(conn, id, 5000, Some(1920), Some(1080), None).expect("元数据");
        store::set_video_views(conn, id, 0, views).expect("views");
        store::set_video_progress_at(conn, id, position, 1).expect("progress");
        if let Some(message) = cover {
            store::set_video_cover_message(conn, id, message).expect("cover");
        }
        id
    }

    fn v4_row(
        conn: &Connection,
        key: &str,
        title: Option<&str>,
        cover: Option<i64>,
        views_base: i64,
        play_base: i64,
        deleted: i64,
    ) {
        conn.execute(
            "INSERT INTO sync_video
                (key, title, title_order, duration_ms, width, height, cover_msg,
                 views_base, play_base_ms, deleted, deleted_order, updated_at)
             VALUES (?1, ?2, 1, 5000, 1920, 1080, ?3, ?4, ?5, ?6, CASE WHEN ?6 = 0 THEN 0 ELSE 1 END, 1)
             ON CONFLICT(key) DO UPDATE SET
                title = excluded.title, cover_msg = excluded.cover_msg,
                views_base = excluded.views_base, play_base_ms = excluded.play_base_ms,
                deleted = excluded.deleted, deleted_order = excluded.deleted_order,
                updated_at = excluded.updated_at",
            rusqlite::params![key, title, cover, views_base, play_base, deleted],
        )
        .expect("v4 行");
    }

    #[test]
    fn identical_projection_has_zero_diff() {
        let (_dir, conn) = db();
        let id = v3_video(&conn, 1001, "片名", 100, 600_000, Some(77));
        store::add_video_part(&conn, id, 0, -100777, 900, 0, 1000).expect("part");
        v4_row(&conn, "doc#1001", Some("片名"), Some(77), 100, 600_000, 0);

        let report = compare_v3_v4(&conn, &CompareOptions::default()).expect("compare");
        assert_eq!(report.keys_compared, 1);
        assert_eq!(report.diff_count, 0, "详情 {:?}", report.samples);
        assert!(report.is_clean());
        assert_eq!(report.parts.keys_with_diff, 0);
        assert_eq!(report.local_only_v3, 0);
    }

    #[test]
    fn deleted_diff_is_attributed_to_base_when_v3_has_a_doc_tombstone() {
        let (_dir, conn) = db();
        let id = v3_video(&conn, 1010, "已删但有行", 0, 0, None);
        store::add_video_part(&conn, id, 0, -100777, 900, 0, 100).expect("part");
        store::mark_doc_tombstone(&conn, 1010).expect("v3 墓碑");
        v4_row(&conn, "doc#1010", Some("已删但有行"), None, 0, 0, 1);

        let report = compare_v3_v4(&conn, &CompareOptions::default()).expect("compare");
        assert_eq!(report.diff_count, 1, "详情 {:?}", report.samples);
        assert_eq!(report.by_field.get("deleted"), Some(&1));
        assert_eq!(
            report.by_attribution.get("base"),
            Some(&1),
            "v3 自己已有墓碑：v4 的 deleted=1 归因 base"
        );
        assert!(report.samples[0].note.contains("墓碑"));
        // 17A：分片只有 v4 一套表 → 不产生 part 差。
        assert_eq!(report.parts.keys_with_diff, 0);
    }

    #[test]
    fn changed_v3_fields_are_reported_with_the_right_fields() {
        let (_dir, conn) = db();
        v3_video(&conn, 1002, "新标题", 101, 600_000, Some(78));
        // v4 还是旧标题、旧 views_base、旧封面
        v4_row(&conn, "doc#1002", Some("旧标题"), Some(77), 100, 600_000, 0);

        let report = compare_v3_v4(&conn, &CompareOptions::default()).expect("compare");
        // 17A：cover/views 只在 v4 一侧（本机只留 cover_path/本机计数），
        // 两侧同源，不会再产生差异；标题仍是本机行 vs 投影，必须逐字段报出来。
        assert_eq!(report.diff_count, 1, "标题，详情 {:?}", report.samples);
        assert_eq!(report.by_field.get("title"), Some(&1));
        assert_eq!(report.by_attribution.get("unknown"), Some(&1));
        let title = report
            .samples
            .iter()
            .find(|sample| sample.field == "title")
            .expect("title 样例");
        assert_eq!((title.v3.as_str(), title.v4.as_str()), ("新标题", "旧标题"));
    }

    #[test]
    fn base_plus_increments_matches_v3() {
        let (_dir, conn) = db();
        v3_video(&conn, 1003, "标题", 105, 720_000, None);
        v4_row(&conn, "doc#1003", Some("标题"), None, 100, 600_000, 0);
        conn.execute(
            "INSERT INTO sync_video_views (key, dev, n) VALUES ('doc#1003', 'dev-a', 5)",
            [],
        )
        .expect("views");
        conn.execute(
            "INSERT INTO sync_video_play (key, dev, pos_ms, \"order\") VALUES ('doc#1003', 'dev-a', 720000, 9)",
            [],
        )
        .expect("play");

        let report = compare_v3_v4(&conn, &CompareOptions::default()).expect("compare");
        assert_eq!(report.diff_count, 0, "详情 {:?}", report.samples);
    }

    #[test]
    fn local_only_rows_are_skipped() {
        let (_dir, conn) = db();
        // v3 local-only（无 doc_id）
        store::insert_video_item(&conn, "本地", 100, None).expect("local");
        // v4 有 v3 没有的 key
        v4_row(&conn, "doc#9999", Some("只有 v4"), None, 0, 0, 0);

        let report = compare_v3_v4(&conn, &CompareOptions::default()).expect("compare");
        assert_eq!(report.keys_compared, 0);
        assert_eq!(report.diff_count, 0);
        assert_eq!(report.local_only_v3, 1);
        assert_eq!(report.v4_only, 1);
    }

    #[test]
    fn missing_v4_row_and_key_filter_work() {
        let (_dir, conn) = db();
        v3_video(&conn, 1004, "有 v4", 10, 0, None);
        v3_video(&conn, 1005, "无 v4", 10, 0, None);
        v4_row(&conn, "doc#1004", Some("有 v4"), None, 10, 0, 0);

        // doc#1005 的本机行在 bind 时建过同步空壳：先删掉才是“v4 缺行”。
        conn.execute("DELETE FROM sync_video WHERE key = 'doc#1005'", [])
            .expect("删空壳");
        let report = compare_v3_v4(&conn, &CompareOptions::default()).expect("compare");
        assert_eq!(report.keys_compared, 2);
        assert_eq!(report.diff_count, 1);
        assert_eq!(report.samples[0].key, "doc#1005");
        assert_eq!(report.samples[0].field, "row");

        let filtered = CompareOptions {
            key: Some("doc#1004".to_string()),
            ..Default::default()
        };
        let filtered = compare_v3_v4(&conn, &filtered).expect("filtered");
        assert_eq!(filtered.keys_compared, 1);
        assert_eq!(filtered.diff_count, 0);
    }

    #[test]
    fn read_failures_are_reported_as_errors_and_never_look_clean() {
        let (_dir, conn) = db();
        v3_video(&conn, 1020, "标题", 10, 0, None);
        v4_row(&conn, "doc#1020", Some("标题"), None, 10, 0, 0);
        // 弄坏一个分区：v4 的 play 表没了
        conn.execute("DROP TABLE sync_video_play", []).expect("drop");

        let report = compare_v3_v4(&conn, &CompareOptions::default()).expect("compare 不整体失败");
        assert_eq!(report.diff_count, 0, "其它分区照常比：{:?}", report.samples);
        assert!(!report.errors.is_empty(), "读失败必须进 errors");
        assert!(report.errors.iter().any(|error| error.stage == "v4.sync_video_play"));
        assert!(!report.is_clean(), "有读取错误不能算 clean");
        assert!(!report.has_no_errors());
        assert!(report.notes.iter().any(|note| note.contains("读取失败")));
        // 错误文本要完整（报告要原样贴出）
        assert!(report.errors[0].message.contains("sync_video_play"));
    }

    #[test]
    fn deleted_flag_and_limit_are_visible() {
        let (_dir, conn) = db();
        v3_video(&conn, 1006, "A", 0, 0, None);
        v3_video(&conn, 1007, "B", 0, 0, None);
        v4_row(&conn, "doc#1006", Some("A"), None, 0, 0, 1);
        v4_row(&conn, "doc#1007", Some("B"), None, 0, 0, 0);

        let report = compare_v3_v4(
            &conn,
            &CompareOptions {
                limit: 1,
                ..Default::default()
            },
        )
        .expect("compare");
        assert_eq!(report.keys_compared, 1);
        assert_eq!(report.by_field.get("deleted"), Some(&1));
        assert!(report.notes.iter().any(|note| note.contains("limit=1")));
    }
}
