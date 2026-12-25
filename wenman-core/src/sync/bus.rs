//! S4/S5：最小 SyncBus actor（跑在 `std::thread` 上，不是 async task）。
//!
//! 职责只有三件事：
//! 1. **写**：本地 op 追加进 `sync_op`（同一事务/连接，业务侧不直接碰）；
//! 2. **发**：把 pending op 封段（`seal_ops` + codec）→ 发到 `LogChannel` →
//!    成功后 `mark_segment_sent`；失败保留草稿，重试复用同一份字节；
//! 3. **收**：从 `LogChannel` 读段 → 解码 → 校验 → 按作者 seq 检查缺口 →
//!    应用到一个内存投影（S4 只做最小投影，P2 再换成数据库投影）。
//!
//! 阶段 4 的协议加固都在这里（F1~F5、F7）：
//! - F1：`idx` 是**段内位置** 0..n-1（不是数据库里的 idx），apply 用 `(msg_id, idx)` 全序；
//! - F2：`validate_frame` 逐项校验段头/信封，任何不符 → anomaly + hole/停；
//! - F3：坏段/坏 payload **不再 continue 跳过**（能定位就记 hole，不能就停本轮）；
//! - F4：重叠/过期段按游标分类，fork 段只记 anomaly、不应用、不让游标倒退；
//! - F5：编码超长时丢草稿、减半重封；单 op 仍超长才报错；
//! - F7：`apply` 返回 `Result`，未知 op / 坏 JSON / 非法 `view+ n` 都拒绝整段。
//!
//! 并发模型（设计文档 §11.9.3 / P1-10）：
//! - actor 独占一个 `rusqlite::Connection`，跑在**阻塞线程**里；
//! - 命令走 `std::sync::mpsc`，结果走 `std::sync::mpsc::Sender`（oneshot）；
//! - 所有 SQL 都是同步调用，**没有跨 await 的临界区**（这里根本没有 await）；
//! - 不拿 `upload_lock`，不碰 Tauri / grammers。
//!
//! 注意：这只是 **shadow** 骨架。它不写 v3 的 `vmanifest/vstate`，不读 v3 投影。
//! 12B-1 起接 checkpoint（`PublishCheckpoint`/`ApplyCheckpoint`）；12B-2A 起
//! 接最小 root/head（`PublishRootHead`，见 [`crate::sync::root_head`]），仍然
//! 不做 lease/GC/切读。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::sync::checkpoint::{
    self, CheckpointApply, CheckpointError, CheckpointPublish,
};
use crate::sync::codec;
use crate::sync::ports::{Clock, LogChannel, MsgId, Notifier, TransportError};
use crate::sync::projection;
use crate::sync::root_head;
use crate::sync_store;

/// 段当前的前缀（codec 负责完整格式，这里只用来快速判断"是不是我们的段"）。
const SEGMENT_PREFIX: &str = "w4s|";

/// 允许同步的实体（F2：不在白名单里的段整段拒绝，避免把未知类型灌进投影）。
pub const ENTITY_WHITELIST: &[&str] = &["video"];
/// 允许同步的 op（F2/F7 共用）。
///
/// ⚠️ 这个白名单**不是**用来拒绝新 op 的：前向兼容要求"不认识的 op 跳过、别拒整帧"。
/// 它只用来挑出"需要校验值的 op"，新 op 加进来是为了能校验它的值。
pub const OP_WHITELIST: &[&str] = &[
    "title", "view+", "play", "del", "undel", "add", "part", "meta", "cover", "bpart",
];

// ─────────────────────────────────────────────────────────────────────────
// 线上格式：段里的 op 信封
// ─────────────────────────────────────────────────────────────────────────

/// 一条同步操作（段 payload 里就是它的 JSON 数组）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpEnvelope {
    pub dev: String,
    /// 作者设备内单调的序号（等于数据库里的 seq）
    pub seq: i64,
    /// **段内位置** 0..count-1（F1：不是数据库里的 idx；apply 用它做全序）
    pub idx: i64,
    /// `title` / `view+` / `play` / `del` …
    pub op: String,
    pub entity: String,
    pub key: String,
    pub field: Option<String>,
    /// 值（JSON 文本；S4 只用到 title 的字符串 / play 的 i64 / view+ 的正整数）
    pub value: String,
    pub authored_at: i64,
}

// ─────────────────────────────────────────────────────────────────────────
// 最小投影（S4 用；P2 会换成数据库投影 + checkpoint）
// ─────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoEntry {
    /// LWW：`(order, title)`
    pub title: Option<(u64, String)>,
    /// G-counter：每设备一个格子（op 是 `view+`，应用一次 +n）
    pub views: BTreeMap<String, u64>,
    /// v3 导入的观看数基数；显示 = views_base + sum(views)
    #[serde(default)]
    pub views_base: u64,
    /// per-device register：`dev -> (order, position_ms)`
    pub play: BTreeMap<String, (u64, i64)>,
    /// v3 导入的播放位置基数；没有 per-device register 时显示它
    #[serde(default)]
    pub play_base_ms: i64,
    /// tombstone：删除顺序号（remove-wins）
    pub deleted: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoProjection {
    pub entries: BTreeMap<String, VideoEntry>,
}

/// `apply` 的拒绝原因（F7：拒绝整段，而不是跳过这一条）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyError(pub String);

impl std::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ApplyError {}

impl VideoProjection {
    /// 应用一条 op。`order` 是全序键（段 msg_id * 1e6 + 段内 idx），由调用方给。
    ///
    /// F7：未知 op / 未知实体 / 坏 JSON / 非法 `view+` 数量都返回 `Err`；
    /// 调用方应该**整段拒绝**（先校验全部信封，再一次性应用），不能半段生效。
    pub fn apply(&mut self, order: u64, env: &OpEnvelope) -> Result<(), ApplyError> {
        if !ENTITY_WHITELIST.contains(&env.entity.as_str()) {
            return Err(ApplyError(format!("未知实体：{}", env.entity)));
        }
        let entry = self.entries.entry(env.key.clone()).or_default();
        match env.op.as_str() {
            "title" => {
                let value = serde_json::from_str::<String>(&env.value)
                    .map_err(|error| ApplyError(format!("title 值不是字符串：{error}")))?;
                if entry.title.as_ref().map(|(old, _)| order > *old).unwrap_or(true) {
                    entry.title = Some((order, value));
                }
            }
            "view+" => {
                let delta = serde_json::from_str::<i64>(&env.value)
                    .map_err(|error| ApplyError(format!("view+ 值不是整数：{error}")))?;
                // 上限只是防御"坏客户端一次 +10 亿"；正常一次 +1。
                if !(1..=1000).contains(&delta) {
                    return Err(ApplyError(format!("view+ 数量非法：{delta}")));
                }
                *entry.views.entry(env.dev.clone()).or_insert(0) += delta as u64;
            }
            "play" => {
                let position = if let Ok(position) = serde_json::from_str::<i64>(&env.value) {
                    position
                } else {
                    let parsed: serde_json::Value = serde_json::from_str(&env.value)
                        .map_err(|error| ApplyError(format!("play 值不是整数或对象：{error}")))?;
                    parsed
                        .get("pos")
                        .and_then(serde_json::Value::as_i64)
                        .ok_or_else(|| ApplyError("play 对象缺少 pos".to_string()))?
                };
                if position < 0 {
                    return Err(ApplyError(format!("play 位置为负：{position}")));
                }
                let fresh = entry
                    .play
                    .get(&env.dev)
                    .map(|(old, _)| order > *old)
                    .unwrap_or(true);
                if fresh {
                    entry.play.insert(env.dev.clone(), (order, position));
                }
            }
            "del" => {
                if entry.deleted.map(|old| order > old).unwrap_or(true) {
                    entry.deleted = Some(order);
                }
            }
            "undel" => {
                if entry.deleted.map(|old| order > old).unwrap_or(false) {
                    entry.deleted = None;
                }
            }
            // 内存投影只保留 P2-A 之前的四个字段；part/meta/cover/add 是
            // Sqlite 投影的字段，Memory 模式接受但不落值（生产走 Sqlite）。
            // 前向兼容：不认识的 op（比如新版本加的 `bpart`）同样忽略，**不能报错** ——
            // 一报错整段就被判 invalid-frame，游标会永久卡在那条消息之前。
            "add" | "part" | "meta" | "cover" | "bpart" => {}
            _ => {}
        }
        Ok(())
    }

    pub fn view_count(&self, key: &str) -> u64 {
        self.entries
            .get(key)
            .map(|entry| entry.views_base + entry.views.values().sum::<u64>())
            .unwrap_or(0)
    }

    /// 播放位置：优先 per-device register，但 **0 不算有效进度**。
    ///
    /// 为什么不能“有 register 就取”：v3 的 `play_base_ms` 可能是 10:00，而某个
    /// 设备第一次打开视频时写了一条 `play=0`。如果 0 也优先，用户的续播位置会
    /// 被一条“还没开始播”的记录盖回 0（阶段 12A 的已知坑，12B-1 A1）。
    ///
    /// 规则：只在 `pos_ms > 0` 的 register 里取 order 最大者；没有这样的 register
    /// 就回退 `play_base_ms`。完全没有任何进度时返回 `Some(0)`（有 entry 才返回），
    /// 让调用方可以显示 00:00，而不是 `null`。
    pub fn play_position(&self, key: &str) -> Option<i64> {
        let entry = self.entries.get(key)?;
        let best = entry
            .play
            .values()
            .filter(|(_, position)| *position > 0)
            .max_by_key(|(order, _)| *order)
            .map(|(_, position)| *position);
        Some(best.unwrap_or(entry.play_base_ms.max(0)))
    }

    /// 投影哈希：稳定序列化后 FNV-1a 64。
    pub fn state_hash(&self) -> String {
        let json = serde_json::to_string(self).unwrap_or_default();
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in json.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        format!("{hash:016x}")
    }
}

// ─────────────────────────────────────────────────────────────────────────
// 段校验（F2）
// ─────────────────────────────────────────────────────────────────────────

/// 校验段头与信封是否自洽。返回 `Err(原因)` 时调用方必须 anomaly + hole/停。
///
/// 检查项：
/// - `frame.partition` 必须等于本 bus 的分区（调用方也可以先按分区跳过）；
/// - `count == payload.len()`；
/// - 首/尾 envelope 的 seq 等于 `first_seq/last_seq`；
/// - 每条 `dev == frame.dev`、`seq == first_seq + i`、`idx == i`（F1）；
/// - entity/op 在白名单里；
/// - 值能被对应 op 解析（title 字符串 / view+ 1..=1000 / play 非负整数）。
pub fn validate_frame(
    partition: &str,
    frame: &codec::SegmentFrame,
    envelopes: &[OpEnvelope],
) -> Result<(), String> {
    if frame.partition != partition {
        return Err(format!(
            "分区不匹配：段={} 期望={partition}",
            frame.partition
        ));
    }
    if frame.count != envelopes.len() as i64 {
        return Err(format!(
            "count 与 payload 不一致：count={} payload={}",
            frame.count,
            envelopes.len()
        ));
    }
    if envelopes.is_empty() {
        return Err("空段（count=0）不应被应用".to_string());
    }
    if envelopes[0].seq != frame.first_seq {
        return Err(format!(
            "首条 seq 与段头不一致：{} vs {}",
            envelopes[0].seq, frame.first_seq
        ));
    }
    let last = envelopes.last().expect("非空");
    if last.seq != frame.last_seq {
        return Err(format!(
            "末条 seq 与段头不一致：{} vs {}",
            last.seq, frame.last_seq
        ));
    }
    for (position, envelope) in envelopes.iter().enumerate() {
        if envelope.dev != frame.dev {
            return Err(format!(
                "信封 dev 与段头不一致：{} vs {}",
                envelope.dev, frame.dev
            ));
        }
        let expected_seq = frame.first_seq + position as i64;
        if envelope.seq != expected_seq {
            return Err(format!(
                "seq 不连续：第 {position} 条是 {}，应为 {expected_seq}",
                envelope.seq
            ));
        }
        if envelope.idx != position as i64 {
            return Err(format!(
                "idx 必须是段内位置：第 {position} 条是 {}（F1）",
                envelope.idx
            ));
        }
        if !ENTITY_WHITELIST.contains(&envelope.entity.as_str()) {
            return Err(format!("未知实体：{}", envelope.entity));
        }
        // ⚠️ 前向兼容：**不再**因为"不认识的 op"拒整帧。
        // 以前这里 `return Err("未知 op")` —— 后果是：新设备发一种新 op（比如 `bpart`），
        // 老设备就把**整个段**判成 invalid-frame，记一个洞，游标永远停在那条消息之前，
        // 于是那台设备此后什么都同步不到（实测桌面卡在 msg=263 一小时）。
        // 现在：认识的 op 照常校验值，不认识的交给投影层跳过。
        if OP_WHITELIST.contains(&envelope.op.as_str()) {
            // 值的解析放在校验里做一次：坏值必须在"应用任何一条之前"就被拒绝（F7）
            match envelope.op.as_str() {
                "title" => {
                    serde_json::from_str::<String>(&envelope.value)
                        .map_err(|error| format!("title 值不合法：{error}"))?;
                }
                "view+" => {
                    let delta: i64 = serde_json::from_str(&envelope.value)
                        .map_err(|error| format!("view+ 值不合法：{error}"))?;
                    if !(1..=1000).contains(&delta) {
                        return Err(format!("view+ 数量非法：{delta}"));
                    }
                }
                "play" => {
                    if let Ok(position) = serde_json::from_str::<i64>(&envelope.value) {
                        if position < 0 {
                            return Err(format!("play 位置为负：{position}"));
                        }
                    } else {
                        let parsed: serde_json::Value = serde_json::from_str(&envelope.value)
                            .map_err(|error| format!("play 值不合法：{error}"))?;
                        let position = parsed
                            .get("pos")
                            .and_then(serde_json::Value::as_i64)
                            .ok_or_else(|| "play 对象缺少 pos".to_string())?;
                        if position < 0 {
                            return Err(format!("play 位置为负：{position}"));
                        }
                    }
                }
                "del" | "undel" => {}
                "add" | "part" | "meta" | "cover" | "bpart" => {
                    // 这里只保证是合法 JSON/对象；具体字段校验在 projection::apply 里
                    // 做（例如 cover 的 h 长度）。这样"段应用一半失败 → 回滚"可测。
                    let parsed: serde_json::Value = serde_json::from_str(&envelope.value)
                        .map_err(|error| format!("{} 值不合法：{error}", envelope.op))?;
                    if !parsed.is_object() {
                        return Err(format!("{} 值必须是 JSON 对象", envelope.op));
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// 段相对于本机游标的位置（F4）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentDecision {
    /// 正好接上：`first == cursor+1`
    Apply,
    /// 整段都旧了：`last <= cursor`
    SkipStale,
    /// 与已应用区间重叠（fork/重放）：只记 anomaly，不应用、不倒退游标
    SkipFork,
    /// 前面缺号：记 hole 并停
    Gap,
}

/// 用作者游标判断一段该怎么处理。纯函数，便于测试"fork 不会让游标倒退"。
pub fn classify_segment(cursor_last: i64, first_seq: i64, last_seq: i64) -> SegmentDecision {
    if last_seq <= cursor_last {
        SegmentDecision::SkipStale
    } else if first_seq <= cursor_last {
        SegmentDecision::SkipFork
    } else if first_seq == cursor_last + 1 {
        SegmentDecision::Apply
    } else {
        SegmentDecision::Gap
    }
}

// ─────────────────────────────────────────────────────────────────────────
// 对外 API
// ─────────────────────────────────────────────────────────────────────────

/// 投影存放位置。
///
/// - `Memory`：S4 的内存 `VideoProjection`，测试/诊断用；
/// - `Sqlite`：P2-A 的 base 表（`sync_video*`），生产用；apply 与
///   segment/cursor 同事务。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionMode {
    Memory,
    Sqlite,
}

impl Default for ProjectionMode {
    fn default() -> Self {
        Self::Memory
    }
}

#[derive(Debug, Clone)]
pub struct BusConfig {
    pub partition: String,
    pub dev: String,
    /// 一次 flush 最多封多少条 op（段内 op 数）
    pub batch_ops: usize,
    /// 一次 flush 最多发多少段
    pub max_segments: usize,
    /// 投影落内存还是 SQLite（生产走 SQLite；现有 S4 测试保持 Memory）
    pub projection: ProjectionMode,
    /// 阶段 13A：pending op 高水位。`> 0` 时 `enqueue` 到水位就返回
    /// [`BusError::Backpressure`]（`busy:` 前缀），不再往 DB 里堆。
    /// 0 = 不限制（Memory 测试默认）。
    pub pending_high_water: i64,
    /// 阶段 13A：相邻两段发送之间的等待（bus 层自己的节流；真实适配器里
    /// Telegram 写闸门还会再加一道间隔）。0 = 不等待（测试）。
    pub flush_segment_interval: Duration,
    /// 阶段 13A：每读一页段之后等待多久再读下一页（单线程分页，禁止并行拉历史）。
    /// 0 = 不等待（测试）。
    pub read_page_interval: Duration,
    /// 阶段 13B：发布租约的有效期（`w4l.expires_at = now + lease_ttl`）。
    pub lease_ttl: Duration,
    /// 阶段 13B：发完租约后等多久再复读裁决（0 = 立刻复读，Memory 测试用）。
    /// 生产由 `sync_runtime` 设成 2s（设计 §6.8）。
    pub lease_settle: Duration,
}

impl Default for BusConfig {
    fn default() -> Self {
        Self {
            partition: "video".to_string(),
            dev: "dev-a".to_string(),
            batch_ops: 64,
            max_segments: 64,
            projection: ProjectionMode::Memory,
            pending_high_water: 0,
            flush_segment_interval: Duration::ZERO,
            read_page_interval: Duration::ZERO,
            lease_ttl: Duration::from_millis(crate::sync::lease::LEASE_TTL_MS_DEFAULT as u64),
            lease_settle: Duration::ZERO,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SyncReport {
    pub sent_segments: usize,
    pub applied_segments: usize,
    pub skipped_duplicates: usize,
    pub holes: usize,
    pub last_msg: i64,
    /// 本次 flush 成功发出去的段消息号（按发送顺序）。
    ///
    /// 给"发完就要拿到 msg_id"的调用方用：真实频道测试要用它删自己的测试段，
    /// 不再靠 `read_tail` 猜哪一条是自己发的。`sync_all` 永远为空。
    pub sent_msg_ids: Vec<MsgId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BusStatus {
    pub dev: String,
    pub partition: String,
    pub pending_ops: i64,
    pub sent_ops: i64,
    pub draft_segments: i64,
    pub cursor_msg: i64,
    pub projection_hash: String,
    pub last_error: Option<String>,
    /// 最近一次应用的 cp 是否 partial（可能缺未 seed 设备的数据）
    pub cp_partial: bool,
    pub cp_incomplete: bool,
    /// 阶段 13A：pending 高水位（0 = 不限制）。
    pub pending_high_water: i64,
    /// 阶段 13A：当前是否已经到/超过高水位（新的 enqueue 会被拒）。
    pub backpressure: bool,
}

#[derive(Debug)]
pub enum BusError {
    Db(String),
    Encode(codec::CodecError),
    Transport(TransportError),
    /// checkpoint 发布/应用失败（含 NeedsFlush 语义）。
    Checkpoint(CheckpointError),
    /// 阶段 13A：pending 已到高水位，新的 op 被拒绝（明确报 busy，不静默丢）。
    Backpressure { pending: i64, limit: i64 },
    /// 阶段 13B：租约/fencing 拒绝了这次写（被别的发布者持有、epoch 冲突、
    /// 租约消息丢失/坏格式）。**明确报错**，不静默降级。
    Lease(String),
    /// 阶段 13B：GC 失败（计划/参数错误）。
    Gc(String),
    Stopped,
}

impl std::fmt::Display for BusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Db(message) => write!(f, "数据库：{message}"),
            Self::Encode(error) => write!(f, "段编码：{error}"),
            Self::Transport(error) => write!(f, "传输：{error}"),
            Self::Checkpoint(error) => write!(f, "checkpoint：{error}"),
            Self::Backpressure { pending, limit } => write!(
                f,
                "busy: 同步积压 {pending} 条已达高水位 {limit}；暂停新的同步写点，等 flush 清一部分再试"
            ),
            Self::Lease(reason) => write!(f, "租约：{reason}"),
            Self::Gc(reason) => write!(f, "垃圾回收：{reason}"),
            Self::Stopped => write!(f, "SyncBus 已停止"),
        }
    }
}

impl std::error::Error for BusError {}

impl From<TransportError> for BusError {
    fn from(value: TransportError) -> Self {
        Self::Transport(value)
    }
}

impl From<CheckpointError> for BusError {
    fn from(value: CheckpointError) -> Self {
        Self::Checkpoint(value)
    }
}

enum BusCmd {
    Enqueue {
        op: String,
        entity: String,
        key: String,
        field: Option<String>,
        value: String,
        authored_at: i64,
        reply: Sender<Result<(), BusError>>,
    },
    Flush {
        reply: Sender<Result<SyncReport, BusError>>,
    },
    SyncAll {
        reply: Sender<Result<SyncReport, BusError>>,
    },
    Status {
        reply: Sender<Result<BusStatus, BusError>>,
    },
    Snapshot {
        reply: Sender<Result<VideoProjection, BusError>>,
    },
    PublishCheckpoint {
        partial: bool,
        reply: Sender<Result<CheckpointPublish, BusError>>,
    },
    /// 阶段 12B-2A：发布 cp → head → root → pin（全部在 actor 线程上串行）。
    PublishRootHead {
        partial: bool,
        reply: Sender<Result<root_head::PointersPublish, BusError>>,
    },
    ApplyCheckpoint {
        messages: Vec<String>,
        cp_msg_id: i64,
        reply: Sender<Result<CheckpointApply, BusError>>,
    },
    /// VSYNC-03/04：从频道里最新的 root/head/checkpoint 重建本机投影。
    RecoverFromRoot {
        reply: Sender<Result<CheckpointApply, BusError>>,
    },
    /// 阶段 13B：GC（同步段 / 旧指针 / 已删分片）。在 actor 线程上跑，
    /// 用的是同一条连接与同一个频道，不会和 flush/publish 抢库。
    Gc {
        options: crate::sync::gc::GcOptions,
        reply: Sender<Result<crate::sync::gc::GcReport, BusError>>,
    },
    Shutdown,
}

/// 一个设备上的同步 actor。Drop 时自动停线程。
pub struct SyncBus {
    tx: Sender<BusCmd>,
    handle: Option<JoinHandle<()>>,
}

/// 可克隆的 actor 句柄（不拥有线程）。
///
/// 为什么需要：Supervisor 要在自己的线程里定期 `sync_all`，但它拿不到
/// `SyncRuntime`（那东西在全局槽里，而且 stop 要求先 join 线程再 shutdown）。
/// 直接把"给 actor 发命令的 Sender"复制一份出去，Supervisor 就能和命令层
/// 并行地往**同一个** actor 投递请求 —— actor 是单线程消息循环，天然串行，
/// 不会出现两个连接同时写同一个库。
#[derive(Clone)]
pub struct SyncBusHandle {
    tx: Sender<BusCmd>,
}

fn call_actor<T: Send + 'static>(
    tx: &Sender<BusCmd>,
    make: impl FnOnce(Sender<Result<T, BusError>>) -> BusCmd,
) -> Result<T, BusError> {
    let (reply_tx, reply_rx) = mpsc::channel();
    tx.send(make(reply_tx)).map_err(|_| BusError::Stopped)?;
    reply_rx.recv().map_err(|_| BusError::Stopped)?
}

impl SyncBusHandle {
    pub fn flush(&self) -> Result<SyncReport, BusError> {
        call_actor(&self.tx, |reply| BusCmd::Flush { reply })
    }

    pub fn sync_all(&self) -> Result<SyncReport, BusError> {
        call_actor(&self.tx, |reply| BusCmd::SyncAll { reply })
    }

    pub fn status(&self) -> Result<BusStatus, BusError> {
        call_actor(&self.tx, |reply| BusCmd::Status { reply })
    }

    pub fn snapshot(&self) -> Result<VideoProjection, BusError> {
        call_actor(&self.tx, |reply| BusCmd::Snapshot { reply })
    }

    /// 在当前 actor 线程里发布 checkpoint。
    ///
    /// 为什么不直接调 `checkpoint::publish_checkpoint`：发布包含“读快照 → 发多片 →
    /// 写 cp 字段”三步，必须和 `sync_all`/`flush` 排在同一条 actor 线程上。否则
    /// 发布期间另一条连接 apply 了新段，`state_hash` 会和当前投影错位（12B-1 A4）。
    pub fn publish_checkpoint(&self, partial: bool) -> Result<CheckpointPublish, BusError> {
        call_actor(&self.tx, |reply| BusCmd::PublishCheckpoint { partial, reply })
    }

    /// 发布 cp + head + root，并 pin 新 root（12B-2A）。
    ///
    /// 和 [`SyncBusHandle::publish_checkpoint`] 一样必须排队到 actor 线程：head 的
    /// `prev`、root 的 `head_msg` 与 cp 的 `cp_msg` 之间不能插进另一次发布。
    pub fn publish_root_head(
        &self,
        partial: bool,
    ) -> Result<root_head::PointersPublish, BusError> {
        call_actor(&self.tx, |reply| BusCmd::PublishRootHead { partial, reply })
    }

    /// 在当前 actor 线程里应用 checkpoint（解码 + 单事务替换投影）。
    pub fn apply_checkpoint(
        &self,
        messages: Vec<String>,
        cp_msg_id: i64,
    ) -> Result<CheckpointApply, BusError> {
        call_actor(&self.tx, |reply| BusCmd::ApplyCheckpoint {
            messages,
            cp_msg_id,
            reply,
        })
    }

    /// 从频道里最新的 root/head/checkpoint 重建本机投影（需要 pending=0）。
    pub fn recover_from_root(&self) -> Result<CheckpointApply, BusError> {
        call_actor(&self.tx, |reply| BusCmd::RecoverFromRoot { reply })
    }

    /// 阶段 13B：GC（janitor）。在 actor 线程上跑，和 flush/publish 互斥。
    pub fn gc(
        &self,
        options: crate::sync::gc::GcOptions,
    ) -> Result<crate::sync::gc::GcReport, BusError> {
        call_actor(&self.tx, |reply| BusCmd::Gc { options, reply })
    }
}

impl SyncBus {
    /// 建库、打开连接、起线程。连接只属于这条线程（`rusqlite::Connection` 是 `Send` 不是 `Sync`）。
    pub fn spawn(
        db_path: PathBuf,
        config: BusConfig,
        channel: Arc<dyn LogChannel>,
        clock: Arc<dyn Clock>,
        notifier: Arc<dyn Notifier>,
    ) -> Result<Self, BusError> {
        let conn =
            crate::store::open_db(&db_path).map_err(|error| BusError::Db(error.to_string()))?;
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::Builder::new()
            .name(format!("sync-bus-{}", config.dev))
            .spawn(move || actor_loop(actor_state(conn, config, channel, clock, notifier), rx))
            .map_err(|error| BusError::Db(format!("起 actor 线程失败：{error}")))?;
        Ok(Self {
            tx,
            handle: Some(handle),
        })
    }

    fn call<T: Send + 'static>(
        &self,
        make: impl FnOnce(Sender<Result<T, BusError>>) -> BusCmd,
    ) -> Result<T, BusError> {
        call_actor(&self.tx, make)
    }

    /// 复制一份命令句柄（给 Supervisor / 后台线程用；不拥有 actor 线程）。
    pub fn handle(&self) -> SyncBusHandle {
        SyncBusHandle { tx: self.tx.clone() }
    }

    pub fn enqueue(
        &self,
        op: &str,
        entity: &str,
        key: &str,
        field: Option<&str>,
        value: serde_json::Value,
        authored_at: i64,
    ) -> Result<(), BusError> {
        self.call(|reply| BusCmd::Enqueue {
            op: op.to_string(),
            entity: entity.to_string(),
            key: key.to_string(),
            field: field.map(str::to_string),
            value: value.to_string(),
            authored_at,
            reply,
        })
    }

    pub fn flush(&self) -> Result<SyncReport, BusError> {
        self.call(|reply| BusCmd::Flush { reply })
    }

    pub fn sync_all(&self) -> Result<SyncReport, BusError> {
        self.call(|reply| BusCmd::SyncAll { reply })
    }

    pub fn status(&self) -> Result<BusStatus, BusError> {
        self.call(|reply| BusCmd::Status { reply })
    }

    /// 当前投影的只读快照（S4/S5 用来断言"收敛到同一个值"）。
    pub fn snapshot(&self) -> Result<VideoProjection, BusError> {
        self.call(|reply| BusCmd::Snapshot { reply })
    }

    /// 在 actor 线程里发布 checkpoint（与 flush/sync_all 串行）。
    pub fn publish_checkpoint(&self, partial: bool) -> Result<CheckpointPublish, BusError> {
        self.call(|reply| BusCmd::PublishCheckpoint { partial, reply })
    }

    /// 在 actor 线程里发布 cp + head + root + pin（12B-2A）。
    pub fn publish_root_head(
        &self,
        partial: bool,
    ) -> Result<root_head::PointersPublish, BusError> {
        self.call(|reply| BusCmd::PublishRootHead { partial, reply })
    }

    /// 在 actor 线程里应用 checkpoint（与 publish/flush/sync_all 串行）。
    pub fn apply_checkpoint(
        &self,
        messages: Vec<String>,
        cp_msg_id: i64,
    ) -> Result<CheckpointApply, BusError> {
        self.call(|reply| BusCmd::ApplyCheckpoint {
            messages,
            cp_msg_id,
            reply,
        })
    }

    /// 阶段 13B：GC（janitor）。
    pub fn gc(
        &self,
        options: crate::sync::gc::GcOptions,
    ) -> Result<crate::sync::gc::GcReport, BusError> {
        self.call(|reply| BusCmd::Gc { options, reply })
    }

    pub fn shutdown(mut self) {
        let _ = self.tx.send(BusCmd::Shutdown);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SyncBus {
    fn drop(&mut self) {
        let _ = self.tx.send(BusCmd::Shutdown);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────
// actor 内部
// ─────────────────────────────────────────────────────────────────────────

struct ActorState {
    conn: rusqlite::Connection,
    config: BusConfig,
    channel: Arc<dyn LogChannel>,
    clock: Arc<dyn Clock>,
    notifier: Arc<dyn Notifier>,
    projection: VideoProjection,
    last_error: Option<String>,
}

fn actor_state(
    conn: rusqlite::Connection,
    config: BusConfig,
    channel: Arc<dyn LogChannel>,
    clock: Arc<dyn Clock>,
    notifier: Arc<dyn Notifier>,
) -> ActorState {
    ActorState {
        conn,
        config,
        channel,
        clock,
        notifier,
        projection: VideoProjection::default(),
        last_error: None,
    }
}

fn actor_loop(mut state: ActorState, rx: Receiver<BusCmd>) {
    while let Ok(cmd) = rx.recv() {
        match cmd {
            BusCmd::Enqueue {
                op,
                entity,
                key,
                field,
                value,
                authored_at,
                reply,
            } => {
                let result = enqueue_inner(&mut state, op, entity, key, field, value, authored_at);
                let _ = reply.send(result);
            }
            BusCmd::Flush { reply } => {
                let result = flush_inner(&mut state);
                let _ = reply.send(result);
            }
            BusCmd::SyncAll { reply } => {
                let result = sync_inner(&mut state);
                let _ = reply.send(result);
            }
            BusCmd::Status { reply } => {
                let result = status_inner(&state);
                let _ = reply.send(result);
            }
            BusCmd::Snapshot { reply } => {
                let result = match state.config.projection {
                    ProjectionMode::Memory => Ok(state.projection.clone()),
                    ProjectionMode::Sqlite => {
                        projection::load_all(&state.conn).map_err(BusError::Db)
                    }
                };
                let _ = reply.send(result);
            }
            BusCmd::PublishCheckpoint { partial, reply } => {
                let result = publish_checkpoint_inner(&mut state, partial);
                let _ = reply.send(result);
            }
            BusCmd::PublishRootHead { partial, reply } => {
                let result = publish_root_head_inner(&mut state, partial);
                let _ = reply.send(result);
            }
            BusCmd::ApplyCheckpoint {
                messages,
                cp_msg_id,
                reply,
            } => {
                let result = apply_checkpoint_inner(&mut state, messages, cp_msg_id);
                let _ = reply.send(result);
            }
            BusCmd::RecoverFromRoot { reply } => {
                let result = recover_from_root_inner(&mut state);
                let _ = reply.send(result);
            }
            BusCmd::Gc { options, reply } => {
                let result = gc_inner(&mut state, options);
                let _ = reply.send(result);
            }
            BusCmd::Shutdown => break,
        }
    }
}

fn enqueue_inner(
    state: &mut ActorState,
    op: String,
    entity: String,
    key: String,
    field: Option<String>,
    value: String,
    authored_at: i64,
) -> Result<(), BusError> {
    let partition = &state.config.partition;
    let dev = &state.config.dev;
    // 阶段 13A：高水位背压。到水位就**明确拒绝**（busy），不把 71k 写点堆进库。
    if state.config.pending_high_water > 0 {
        let pending: i64 = state
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sync_op
                  WHERE partition = ?1 AND dev = ?2 AND state = 'pending'",
                rusqlite::params![partition, dev],
                |row| row.get(0),
            )
            .map_err(|error| BusError::Db(error.to_string()))?;
        if pending >= state.config.pending_high_water {
            state.last_error = Some(format!(
                "busy: pending={pending} 已达高水位 {}",
                state.config.pending_high_water
            ));
            return Err(BusError::Backpressure {
                pending,
                limit: state.config.pending_high_water,
            });
        }
    }
    let now = state.clock.now_ms();
    let new_op = sync_store::NewOp {
        partition: partition.clone(),
        dev: dev.clone(),
        seq: 0, // append_op_with_new_seq 会分配
        idx: 0,
        op,
        entity,
        key: key.clone(),
        field,
        value,
        authored_at,
        created_at: now,
    };
    let (seq, inserted) = sync_store::append_op_with_new_seq(&state.conn, &new_op)
        .map_err(|error| BusError::Db(error.to_string()))?;
    if !inserted {
        return Err(BusError::Db(format!("op 未写入（seq={seq} 冲突）")));
    }
    state
        .notifier
        .notify("sync-op-enqueued", &format!("\"{key}\""));
    Ok(())
}

fn publish_checkpoint_inner(
    state: &mut ActorState,
    partial: bool,
) -> Result<CheckpointPublish, BusError> {
    if matches!(state.config.projection, ProjectionMode::Memory) {
        return Err(BusError::Db(
            "checkpoint 只支持 Sqlite 投影（Memory 仅用于 S4 收敛测试）".to_string(),
        ));
    }
    let partition = state.config.partition.clone();
    let published = checkpoint::publish_checkpoint_with_flags(
        &*state.channel,
        &state.conn,
        &partition,
        partial,
        false,
    )
    .map_err(|error| BusError::Checkpoint(CheckpointError::Rejected(error)))?;
    state.notifier.notify(
        "sync-checkpoint-published",
        &format!(
            "{{\"gen\":{},\"basis\":{},\"partial\":{},\"chunks\":{}}}",
            published.gen, published.basis, published.partial, published.chunks
        ),
    );
    state.last_error = None;
    Ok(published)
}

fn apply_checkpoint_inner(
    state: &mut ActorState,
    messages: Vec<String>,
    cp_msg_id: i64,
) -> Result<CheckpointApply, BusError> {
    if matches!(state.config.projection, ProjectionMode::Memory) {
        return Err(BusError::Db(
            "checkpoint 只支持 Sqlite 投影（Memory 仅用于 S4 收敛测试）".to_string(),
        ));
    }
    let applied = checkpoint::apply_checkpoint_messages(&state.conn, &messages, cp_msg_id)?;
    state.notifier.notify(
        "sync-checkpoint-applied",
        &format!(
            "{{\"gen\":{},\"basis\":{},\"partial\":{},\"videos\":{}}}",
            applied.gen, applied.basis, applied.partial, applied.videos
        ),
    );
    state.last_error = None;
    Ok(applied)
}

/// VSYNC-03/04/06：从 root/head/checkpoint 重建本机投影。
///
/// 只支持 Sqlite 投影（生产路径）；pending 未发完时拒绝（NeedsFlush），
/// 避免 cp 覆盖掉尚未发出的本地写点。
fn recover_from_root_inner(state: &mut ActorState) -> Result<CheckpointApply, BusError> {
    if !matches!(state.config.projection, ProjectionMode::Sqlite) {
        return Err(BusError::Db(
            "仅 Sqlite 投影支持从 root/checkpoint 恢复".to_string(),
        ));
    }
    let partition = state.config.partition.clone();
    let pending: i64 = state
        .conn
        .query_row(
            "SELECT COUNT(*) FROM sync_op WHERE partition = ?1 AND state = 'pending'",
            rusqlite::params![partition],
            |row| row.get(0),
        )
        .map_err(|error| BusError::Db(error.to_string()))?;
    if pending > 0 {
        return Err(BusError::Checkpoint(
            crate::sync::checkpoint::CheckpointError::NeedsFlush { pending },
        ));
    }
    let bootstrap =
        crate::sync::root_head::bootstrap_from_root(state.channel.as_ref(), &state.conn, &partition)
            .map_err(|error| {
                BusError::Checkpoint(crate::sync::checkpoint::CheckpointError::Rejected(error))
            })?;
    state.last_error = None;
    Ok(bootstrap.applied)
}

fn publish_root_head_inner(
    state: &mut ActorState,
    partial: bool,
) -> Result<root_head::PointersPublish, BusError> {
    if matches!(state.config.projection, ProjectionMode::Memory) {
        return Err(BusError::Db(
            "root/head 只支持 Sqlite 投影（Memory 仅用于 S4 收敛测试）".to_string(),
        ));
    }
    let partition = state.config.partition.clone();
    let dev = state.config.dev.clone();
    let now = state.clock.now_ms();
    // 阶段 13B ①：先拿租约（单发布者 + epoch）。被别的设备持有时**直接拒绝**，
    // 不写 cp/head/root；租约坏格式/丢失也拒绝（不静默）。
    let options = crate::sync::lease::LeaseOptions {
        ttl_ms: state.config.lease_ttl.as_millis().min(i64::MAX as u128) as i64,
        settle_ms: state.config.lease_settle.as_millis().min(i64::MAX as u128) as i64,
    };
    let cached = crate::sync::lease::cached_lease(&state.conn, &partition);
    let lease = crate::sync::lease::acquire(
        &*state.channel,
        &partition,
        &dev,
        now,
        options,
        cached.as_ref().map(|cached| &cached.lease),
    )
    .map_err(BusError::Lease)?;
    if let Err(error) = crate::sync::lease::store_cached_lease(
        &state.conn,
        &partition,
        &lease.lease,
        lease.msg_id,
        now,
    ) {
        state.last_error = Some(error);
    }
    state.notifier.notify(
        "sync-lease-acquired",
        &format!(
            "{{\"epoch\":{},\"dev\":\"{}\",\"msg\":{},\"renewed\":{},\"took_over\":{},\"competitors\":{}}}",
            lease.lease.epoch,
            lease.lease.dev,
            lease.msg_id,
            lease.renewed,
            lease.took_over,
            lease.competitors
        ),
    );

    // 阶段 13B ②：cp → head → root（epoch 来自租约）。
    let published = publish_checkpoint_inner(state, partial)?;
    let result = root_head::publish_root_head(
        &*state.channel,
        &state.conn,
        &partition,
        &dev,
        published,
        now,
        lease.lease.epoch,
    )
    .map_err(|error| BusError::Checkpoint(CheckpointError::Rejected(error)));
    match &result {
        Ok(pointers) => {
            state.last_error = None;
            // 阶段 13B ③：把本机已应用水位记进设备表，GC 用它算 ack_floor。
            let applied = crate::sync::gc::max_applied_segment_msg(&state.conn, &partition);
            let _ = crate::sync::gc::set_device_basis(&state.conn, &dev, &partition, applied, now);
            state.notifier.notify(
                "sync-pointers-published",
                &format!(
                    "{{\"gen\":{},\"cp\":{},\"head\":{},\"root\":{},\"pinned\":{},\"epoch\":{}}}",
                    pointers.gen,
                    pointers.cp_msg,
                    pointers.head_msg,
                    pointers.root_msg,
                    pointers.pinned,
                    pointers.head.epoch
                ),
            );
        }
        Err(error) => {
            state.last_error = Some(error.to_string());
        }
    }
    result
}

fn gc_inner(
    state: &mut ActorState,
    options: crate::sync::gc::GcOptions,
) -> Result<crate::sync::gc::GcReport, BusError> {
    crate::sync::gc::run(&*state.channel, &state.conn, &options).map_err(BusError::Gc)
}

fn encode_ops(ops: &[sync_store::SyncOpRow]) -> Result<(Vec<u8>, String), BusError> {    let envelopes: Vec<OpEnvelope> = ops
        .iter()
        .enumerate()
        // F1：idx 是段内位置，不是数据库里的 idx（数据库里每个 op 的 idx 都是 0）
        .map(|(position, op)| OpEnvelope {
            dev: op.dev.clone(),
            seq: op.seq,
            idx: position as i64,
            op: op.op.clone(),
            entity: op.entity.clone(),
            key: op.key.clone(),
            field: op.field.clone(),
            value: op.value.clone(),
            authored_at: op.authored_at,
        })
        .collect();
    let payload = serde_json::to_vec(&envelopes)
        .map_err(|error| BusError::Db(format!("序列化段失败：{error}")))?;
    let frame = codec::SegmentFrame {
        partition: ops[0].partition.clone(),
        dev: ops[0].dev.clone(),
        first_seq: ops[0].seq,
        last_seq: ops[ops.len() - 1].seq,
        count: ops.len() as i64,
        payload,
    };
    let text = codec::encode_segment(&frame).map_err(BusError::Encode)?;
    let sha = codec::sha8(&frame.payload);
    Ok((text.into_bytes(), sha))
}

/// 用指定上限 seal 一段。编码失败时把错误带出来（并丢掉刚建的空草稿）。
fn seal_with_limit(
    state: &mut ActorState,
    limit: usize,
) -> Result<Option<sync_store::SegmentDraftRow>, BusError> {
    let partition = state.config.partition.clone();
    let dev = state.config.dev.clone();
    let encode_error: std::cell::RefCell<Option<BusError>> = std::cell::RefCell::new(None);
    let sealed = sync_store::seal_ops(
        &state.conn,
        &partition,
        &dev,
        limit,
        state.clock.now_ms(),
        |ops| match encode_ops(ops) {
            Ok(value) => value,
            Err(error) => {
                *encode_error.borrow_mut() = Some(error);
                (Vec::new(), String::new())
            }
        },
    )
    .map_err(|error| BusError::Db(error.to_string()))?;
    if let Some(error) = encode_error.into_inner() {
        if let Some(draft) = &sealed {
            let _ = sync_store::drop_draft(&state.conn, &partition, &dev, draft.segment_id);
        }
        return Err(error);
    }
    Ok(sealed)
}

fn flush_inner(state: &mut ActorState) -> Result<SyncReport, BusError> {
    let partition = state.config.partition.clone();
    let dev = state.config.dev.clone();
    let mut sent = 0usize;
    let mut sent_msg_ids: Vec<MsgId> = Vec::new();

    for _ in 0..state.config.max_segments {
        // 阶段 13A：段与段之间留间隔（真实适配器的写闸门还会再加一道）。
        if sent > 0 && !state.config.flush_segment_interval.is_zero() {
            std::thread::sleep(state.config.flush_segment_interval);
        }
        // F5：段超长 → 丢草稿、把 limit 减半重封；单 op 仍超长才报错。
        let mut limit = state.config.batch_ops.max(1);
        let draft = loop {
            if let Some(draft) = sync_store::pending_draft(&state.conn, &partition, &dev)
                .map_err(|error| BusError::Db(error.to_string()))?
            {
                break draft;
            }
            match seal_with_limit(state, limit) {
                Ok(Some(draft)) => break draft,
                Ok(None) => {
                    return Ok(SyncReport {
                        sent_segments: sent,
                        applied_segments: 0,
                        skipped_duplicates: 0,
                        holes: 0,
                        last_msg: 0,
                        sent_msg_ids,
                    });
                }
                Err(BusError::Encode(codec::CodecError::TooLarge)) => {
                    if limit <= 1 {
                        return Err(BusError::Encode(codec::CodecError::TooLarge));
                    }
                    limit = (limit / 2).max(1);
                    state.last_error = Some(format!(
                        "段超过 {} 字符，降到 {} 条 op 重封",
                        codec::MAX_SEGMENT_CHARS,
                        limit
                    ));
                }
                Err(error) => return Err(error),
            }
        };

        match state.channel.send_segment(&draft.bytes) {
            Ok(msg_id) => {
                sync_store::mark_segment_sent(
                    &state.conn,
                    &partition,
                    &dev,
                    draft.segment_id,
                    msg_id,
                    state.clock.now_ms(),
                )
                .map_err(|error| BusError::Db(error.to_string()))?;
                state.last_error = None;
                sent += 1;
                sent_msg_ids.push(msg_id);
                state.notifier.notify(
                    "sync-segment-sent",
                    &format!("{{\"segment\":{},\"msg\":{}}}", draft.segment_id, msg_id),
                );
            }
            Err(error) => {
                // 保留草稿：下一次 flush 会拿同一份字节重发，不会重新编码
                state.last_error = Some(error.to_string());
                state.notifier.notify(
                    "sync-send-failed",
                    &format!("\"{}\"", error.to_string().replace('"', "'")),
                );
                return Err(BusError::Transport(error));
            }
        }
    }

    Ok(SyncReport {
        sent_segments: sent,
        applied_segments: 0,
        skipped_duplicates: 0,
        holes: 0,
        last_msg: 0,
        sent_msg_ids,
    })
}

fn insert_hole(
    conn: &rusqlite::Connection,
    partition: &str,
    dev: &str,
    expected_seq: i64,
    msg_id: i64,
    sha: &str,
    now_ms: i64,
) -> Result<(), BusError> {
    conn.execute(
        "INSERT OR IGNORE INTO sync_hole
            (partition, dev, expected_seq, msg_id, sha, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![partition, dev, expected_seq, msg_id, sha, now_ms],
    )
    .map_err(|error| BusError::Db(error.to_string()))?;
    Ok(())
}

/// 游标推进后，清掉**已经被补上**的洞。
///
/// `sync_hole` 是诊断记录，不是状态机：段一旦应用成功、游标推进到 `applied_through`，
/// 该设备 `expected_seq <= applied_through` 的那些洞就已经被这次应用覆盖了。
/// 不清的话它会一直躺在表里，让人误以为还有缺口（桌面那条 seq 688 就是这样：
/// 数据早就补上了，洞还挂着）。
fn clear_resolved_holes(
    conn: &rusqlite::Connection,
    partition: &str,
    dev: &str,
    applied_through: i64,
) -> Result<usize, BusError> {
    conn.execute(
        "DELETE FROM sync_hole
          WHERE partition = ?1 AND dev = ?2 AND expected_seq <= ?3",
        rusqlite::params![partition, dev, applied_through],
    )
    .map_err(|error| BusError::Db(error.to_string()))
}

/// 启动时扫一遍：清掉**游标已经越过**的洞。
///
/// 用于存量清理 —— 洞是诊断记录，只要对应设备的游标已经 >= 它的 `expected_seq`，
/// 那个缺口其实早就补上了（或者本来就被别的路径处理了），留着只会误导。
/// 幂等，每轮开头跑一次，开销一条索引删除。
fn sweep_resolved_holes(conn: &rusqlite::Connection) -> Result<usize, BusError> {
    conn.execute(
        "DELETE FROM sync_hole
          WHERE EXISTS (
                SELECT 1 FROM sync_cursor c
                 WHERE c.partition = sync_hole.partition
                   AND c.dev = sync_hole.dev
                   AND c.last_seq >= sync_hole.expected_seq
          )",
        [],
    )
    .map_err(|error| BusError::Db(error.to_string()))
}

fn insert_anomaly(
    conn: &rusqlite::Connection,
    partition: &str,
    kind: &str,
    detail: &str,
    now_ms: i64,
) -> Result<(), BusError> {
    // P01-2 / VSYNC-16：同 kind/detail 60 秒内只留一条，并限制每分区最多 2000 条。
    let recent: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sync_anomaly
              WHERE partition = ?1 AND kind = ?2 AND detail = ?3 AND created_at >= ?4",
            rusqlite::params![partition, kind, detail, now_ms.saturating_sub(60_000)],
            |row| row.get(0),
        )
        .unwrap_or(0);
    if recent > 0 {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO sync_anomaly (partition, kind, detail, created_at) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![partition, kind, detail, now_ms],
    )
    .map_err(|error| BusError::Db(error.to_string()))?;
    let _ = conn.execute(
        "DELETE FROM sync_anomaly
          WHERE partition = ?1
            AND id NOT IN (SELECT id FROM sync_anomaly
                            WHERE partition = ?1 ORDER BY id DESC LIMIT 2000)",
        rusqlite::params![partition],
    );
    Ok(())
}

fn segment_duplicate(
    conn: &rusqlite::Connection,
    partition: &str,
    dev: &str,
    first_seq: i64,
    sha: &str,
) -> Result<bool, BusError> {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sync_segment
              WHERE partition = ?1 AND dev = ?2 AND first_seq = ?3 AND sha = ?4",
            rusqlite::params![partition, dev, first_seq, sha],
            |row| row.get(0),
        )
        .map_err(|error| BusError::Db(error.to_string()))?;
    Ok(count > 0)
}

fn scan_cursor(conn: &rusqlite::Connection, partition: &str) -> Result<i64, BusError> {
    Ok(sync_store::partition_state(conn, partition)
        .map_err(|error| BusError::Db(error.to_string()))?
        .map(|state| state.scan_msg)
        .unwrap_or(0))
}

/// 从坏段的文本里尽量抠出 `(partition, dev, first_seq)`（F3 + F9）。
///
/// **分区必须一起返回**：共享频道里坏段可能来自别的分区（比如 ai），video bus
/// 不能拿 ai 的 dev 在 video 分区插一个永远补不上的洞（F9）。只有
/// `partition == 本 bus 的分区` 才能 `stop_with_hole`。
fn peek_header(text: &str) -> Option<(String, String, i64)> {
    let rest = text.strip_prefix(SEGMENT_PREFIX)?;
    let mut parts = rest.splitn(6, '|');
    let _version = parts.next()?;
    let partition = parts.next()?.to_string();
    if partition.is_empty() {
        return None;
    }
    let dev = parts.next()?.to_string();
    if dev.is_empty() {
        return None;
    }
    let first_seq = parts.next()?.parse::<i64>().ok()?;
    Some((partition, dev, first_seq))
}

/// 停止本轮，并把原因写进 status。返回的 report 里 cursor 停在最后成功应用的位置。
fn stop_with_hole(
    state: &mut ActorState,
    partition: &str,
    dev: &str,
    expected_seq: i64,
    msg_id: i64,
    kind: &str,
    detail: &str,
    applied: usize,
    skipped: usize,
    holes: usize,
    last_msg: i64,
) -> Result<SyncReport, BusError> {
    insert_hole(
        &state.conn,
        partition,
        dev,
        expected_seq,
        msg_id,
        "",
        state.clock.now_ms(),
    )?;
    insert_anomaly(state.conn_ref(), partition, kind, detail, state.clock.now_ms())?;
    state.last_error = Some(format!("{kind}：{detail}（msg={msg_id}）"));
    Ok(SyncReport {
        sent_segments: 0,
        applied_segments: applied,
        skipped_duplicates: skipped,
        holes: holes + 1,
        last_msg,
        sent_msg_ids: Vec::new(),
    })
}

impl ActorState {
    fn conn_ref(&self) -> &rusqlite::Connection {
        &self.conn
    }
}

fn sync_inner(state: &mut ActorState) -> Result<SyncReport, BusError> {
    let partition = state.config.partition.clone();
    let mut applied = 0usize;
    let mut skipped = 0usize;
    // 有洞时直接 `holes + 1` 返回，变量本身不再累加。
    let holes = 0usize;
    // 存量清理：游标已经越过的洞不是缺口，删掉（幂等）。
    let _ = sweep_resolved_holes(&state.conn);
    let mut last_msg = scan_cursor(&state.conn, &partition)?;

    /*
     * 多写者补偿（阶段 14H）。
     *
     * 前向扫描只认 `scan_msg` 之后的消息；但另一个设备可能在我们游标**之前**
     * 补发过段（离线设备回来、手机晚同步、多写者并存）。这些段的消息号比
     * `scan_msg` 小，前向扫描永远看不到，于是那台设备的 `title/meta/view+/play`
     * 就永远进不了本机投影。
     *
     * 做法：扫一次频道尾部，找出「本分区、且该设备的 seq 已经超过本地游标」的段，
     * 把扫描水位回拨到最早那条之前，让下面同一套前向逻辑把它们补上。
     * 已应用过的段仍由 per-dev 游标 + `segment_seen` 去重，不会重复投影。
     */
    match state.channel.read_tail(100) {
        Ok(tail) => {
        let mut rewind_to: Option<i64> = None;
        for message in &tail {
            let Some((segment_partition, dev, first_seq)) = peek_header(&message.text) else {
                continue;
            };
            if segment_partition != partition {
                continue;
            }
            let cursor_last = sync_store::cursor(&state.conn, &partition, &dev)
                .map_err(|error| BusError::Db(error.to_string()))?
                .map(|row| row.last_seq)
                .unwrap_or(0);
            if first_seq > cursor_last {
                rewind_to = Some(match rewind_to {
                    Some(current) => current.min(message.id),
                    None => message.id,
                });
            }
        }
        if let Some(message_id) = rewind_to {
            if message_id <= last_msg {
                if let Some(mut row) = sync_store::partition_state(&state.conn, &partition)
                    .map_err(|error| BusError::Db(error.to_string()))?
                {
                    row.scan_msg = (message_id - 1).max(0);
                    row.updated_at = state.clock.now_ms();
                    sync_store::set_partition_state(&state.conn, &row)
                        .map_err(|error| BusError::Db(error.to_string()))?;
                    last_msg = row.scan_msg;
                    let _ = insert_anomaly(
                        &state.conn,
                        &partition,
                        "tail-rewind",
                        &format!("rewind_to_msg={message_id} new_scan_msg={last_msg}"),
                        state.clock.now_ms(),
                    );
                }
            }
        }
        }
        Err(error) => {
            // P01-2 / VSYNC-15：tail 探测失败不能静默，记录诊断并让下一轮继续前向扫描。
            let _ = insert_anomaly(
                &state.conn,
                &partition,
                "tail-read-failed",
                &error.to_string(),
                state.clock.now_ms(),
            );
        }
    }

    loop {
        let batch = state
            .channel
            .read_after(last_msg, 100)
            .map_err(BusError::Transport)?;
        if batch.is_empty() {
            break;
        }
        let mut messages = batch;
        // 通道允许乱序：按 id 排序后再处理（顺序是"谁先发"的唯一真相）
        messages.sort_by_key(|message| message.id);
        let mut progressed = false;

        for message in messages {
            if message.id <= last_msg {
                continue;
            }
            let text = message.text.as_str();
            if !text.starts_with(SEGMENT_PREFIX) {
                last_msg = message.id;
                progressed = true;
                continue;
            }

            // ① 解码；失败时尽量从段头拿 partition/dev/seq（F3：不许静默 continue）
            let frame = match codec::decode_segment(text) {
                Ok(frame) => frame,
                Err(error) => {
                    let detail = format!("msg={} error={error}", message.id);
                    match peek_header(text) {
                        Some((segment_partition, dev, _first_seq))
                            if segment_partition == partition.as_str() =>
                        {
                            let cursor = sync_store::cursor(&state.conn, &partition, &dev)
                                .map_err(|e| BusError::Db(e.to_string()))?;
                            let expected =
                                cursor.as_ref().map(|row| row.last_seq + 1).unwrap_or(1);
                            return stop_with_hole(
                                state,
                                &partition,
                                &dev,
                                expected,
                                message.id,
                                "bad-segment",
                                &detail,
                                applied,
                                skipped,
                                holes,
                                last_msg,
                            )
                            .map(|_| SyncReport {
                                sent_segments: 0,
                                applied_segments: applied,
                                skipped_duplicates: skipped,
                                holes: holes + 1,
                                last_msg,
                                sent_msg_ids: Vec::new(),
                            });
                        }
                        Some((segment_partition, dev, first_seq)) => {
                            // F9：别的分区的坏段。只在 anomaly 里留痕、按跨分区
                            // 跳过并推进频道读取游标 —— **不能**为本分区的 dev
                            // 记洞，否则 video 分区会被一个 ai 段永久卡住。
                            skipped += 1;
                            insert_anomaly(
                                state.conn_ref(),
                                &partition,
                                "bad-segment-other-partition",
                                &format!(
                                    "msg={} partition={segment_partition} dev={dev} first_seq={first_seq} error={error}",
                                    message.id
                                ),
                                state.clock.now_ms(),
                            )?;
                            last_msg = message.id;
                            progressed = true;
                            continue;
                        }
                        None => {
                            insert_anomaly(
                                state.conn_ref(),
                                &partition,
                                "bad-segment-unlocatable",
                                &detail,
                                state.clock.now_ms(),
                            )?;
                            state.last_error = Some(format!("坏段且无法定位：{detail}"));
                            return Ok(SyncReport {
                                sent_segments: 0,
                                applied_segments: applied,
                                skipped_duplicates: skipped,
                                holes,
                                last_msg,
                                sent_msg_ids: Vec::new(),
                            });
                        }
                    }
                }
            };
            let sha = codec::sha8(&frame.payload);

            // ② 别的分区的段：跳过、不应用（F2），但推进频道读取游标
            if frame.partition != partition {
                skipped += 1;
                last_msg = message.id;
                progressed = true;
                continue;
            }

            // ③ 同一条消息只应用一次
            if sync_store::segment_seen(&state.conn, &partition, message.id)
                .map_err(|error| BusError::Db(error.to_string()))?
            {
                last_msg = message.id;
                progressed = true;
                continue;
            }
            // ④ 同内容重复发送（重试/网络重放）：按 (dev, first_seq, sha) 去重
            if segment_duplicate(&state.conn, &partition, &frame.dev, frame.first_seq, &sha)? {
                skipped += 1;
                insert_anomaly(
                    state.conn_ref(),
                    &partition,
                    "duplicate-send",
                    &format!(
                        "msg={} dev={} first_seq={}",
                        message.id, frame.dev, frame.first_seq
                    ),
                    state.clock.now_ms(),
                )?;
                last_msg = message.id;
                progressed = true;
                continue;
            }

            // ⑤ 按作者游标分类（F4：fork 不应用、不倒退；缺口停）
            let cursor = sync_store::cursor(&state.conn, &partition, &frame.dev)
                .map_err(|error| BusError::Db(error.to_string()))?;
            let mut cursor_last = cursor.as_ref().map(|row| row.last_seq).unwrap_or(0);
            /*
             * 新写者基线（阶段 14H）。
             *
             * 某台设备第一次出现在频道里时，可能从 seq>1 开始（它更早的段从没发过）。
             * 按严格连续校验会判成 hole，整个分区从此不再前进；这里把它接纳为
             * basis：游标设到 first_seq-1，本段正常应用。丢掉的是它更早的增量，
             * 之后的 title/meta/view+/play 继续按 LWW 跟进。
             */
            if cursor.is_none() && frame.first_seq > 1 {
                let basis = sync_store::CursorRow {
                    partition: partition.clone(),
                    dev: frame.dev.clone(),
                    last_seq: frame.first_seq - 1,
                    last_sha: String::new(),
                    updated_at: state.clock.now_ms(),
                };
                // VSYNC-11：新写者从 seq>1 开始会丢早期历史，必须留痕，
                // 不再静默接纳（状态/诊断能看到 new-writer-basis）。
                let _ = insert_anomaly(
                    state.conn_ref(),
                    &partition,
                    "new-writer-basis",
                    &format!(
                        "dev={} 首段从 seq={} 开始，之前历史未入库",
                        frame.dev, frame.first_seq
                    ),
                    state.clock.now_ms(),
                );
                sync_store::set_cursor(&state.conn, &basis)
                    .map_err(|error| BusError::Db(error.to_string()))?;
                cursor_last = basis.last_seq;
                eprintln!(
                    "wenman: [同步] 接纳新写者 dev={} 从 seq={} 开始（此前历史未入库）",
                    frame.dev, frame.first_seq
                );
            }
            match classify_segment(cursor_last, frame.first_seq, frame.last_seq) {
                SegmentDecision::SkipStale => {
                    skipped += 1;
                    last_msg = message.id;
                    progressed = true;
                    continue;
                }
                SegmentDecision::SkipFork => {
                    skipped += 1;
                    insert_anomaly(
                        state.conn_ref(),
                        &partition,
                        "overlap-fork",
                        &format!(
                            "msg={} dev={} range={}..{} cursor={}",
                            message.id, frame.dev, frame.first_seq, frame.last_seq, cursor_last
                        ),
                        state.clock.now_ms(),
                    )?;
                    // 不应用、不推进作者游标；只推进频道读取游标，避免同一段反复触发
                    last_msg = message.id;
                    progressed = true;
                    continue;
                }
                SegmentDecision::Gap => {
                    return stop_with_hole(
                        state,
                        &partition,
                        &frame.dev,
                        cursor_last + 1,
                        message.id,
                        "gap",
                        &format!(
                            "缺口：dev={} 期望 seq {}，收到 {}",
                            frame.dev,
                            cursor_last + 1,
                            frame.first_seq
                        ),
                        applied,
                        skipped,
                        holes,
                        last_msg,
                    );
                }
                SegmentDecision::Apply => {}
            }

            // ⑥ 段头/信封校验（F2/F7）：任何不符 → anomaly + hole + 停
            let envelopes: Vec<OpEnvelope> = match serde_json::from_slice(&frame.payload) {
                Ok(envelopes) => envelopes,
                Err(error) => {
                    let detail = format!("msg={} payload 不是信封数组：{error}", message.id);
                    insert_anomaly(
                        state.conn_ref(),
                        &partition,
                        "bad-payload",
                        &detail,
                        state.clock.now_ms(),
                    )?;
                    return stop_with_hole(
                        state,
                        &partition,
                        &frame.dev,
                        frame.first_seq,
                        message.id,
                        "bad-payload",
                        &detail,
                        applied,
                        skipped,
                        holes,
                        last_msg,
                    );
                }
            };
            if let Err(reason) = validate_frame(&partition, &frame, &envelopes) {
                insert_anomaly(
                    state.conn_ref(),
                    &partition,
                    "invalid-frame",
                    &format!("msg={} {reason}", message.id),
                    state.clock.now_ms(),
                )?;
                return stop_with_hole(
                    state,
                    &partition,
                    &frame.dev,
                    frame.first_seq,
                    message.id,
                    "invalid-frame",
                    &reason,
                    applied,
                    skipped,
                    holes,
                    last_msg,
                );
            }

            // ⑦ 应用整段。Memory 模式在副本上试应用；Sqlite 模式把"逐条 apply
            //    + 段/游标/水位"放进同一个事务，任何一条失败整段回滚。
            let keys: Vec<String> = envelopes.iter().map(|envelope| envelope.key.clone()).collect();
            match state.config.projection {
                ProjectionMode::Memory => {
                    let mut candidate = state.projection.clone();
                    let mut apply_failed = None;
                    for envelope in &envelopes {
                        let order =
                            (message.id as u64).saturating_mul(1_000_000) + envelope.idx as u64;
                        if let Err(error) = candidate.apply(order, envelope) {
                            apply_failed = Some(format!(
                                "msg={} key={} op={} {error}",
                                message.id, envelope.key, envelope.op
                            ));
                            break;
                        }
                    }
                    if let Some(detail) = apply_failed {
                        insert_anomaly(
                            state.conn_ref(),
                            &partition,
                            "apply-rejected",
                            &detail,
                            state.clock.now_ms(),
                        )?;
                        return stop_with_hole(
                            state,
                            &partition,
                            &frame.dev,
                            frame.first_seq,
                            message.id,
                            "apply-rejected",
                            &detail,
                            applied,
                            skipped,
                            holes,
                            last_msg,
                        );
                    }
                    state.projection = candidate;
                }
                ProjectionMode::Sqlite => {
                    let now = state.clock.now_ms();
                    let tx = state
                        .conn
                        .unchecked_transaction()
                        .map_err(|error| BusError::Db(error.to_string()))?;
                    let mut apply_failed = None;
                    // 阶段 13B：del op 落到本地 v3 行。事务提交后才删封面文件。
                    let mut del_applied: Vec<crate::sync::delete_chain::DelApplied> = Vec::new();
                    let mut undel_applied: Vec<crate::sync::delete_chain::UndelApplied> =
                        Vec::new();
                    for envelope in &envelopes {
                        let order =
                            (message.id as u64).saturating_mul(1_000_000) + envelope.idx as u64;
                        // 阶段 14D：本机写点已经在业务事务里落过 v3（例如删除时
                        // 做的是软删除），自己的段回放时不能再用“远端删除链”硬删一次。
                        let already_local = crate::sync::local_write::is_applied(
                            &tx,
                            &envelope.dev,
                            envelope.seq,
                            envelope.idx,
                        )
                        .map_err(BusError::Db)?;
                        if let Err(error) = projection::apply(&tx, order, envelope) {
                            apply_failed = Some(format!(
                                "msg={} key={} op={} {error}",
                                message.id, envelope.key, envelope.op
                            ));
                            break;
                        }
                        if already_local {
                            continue;
                        }
                        if envelope.op == "del" {
                            match crate::sync::delete_chain::apply_del_to_v3(&tx, &envelope.key) {
                                Ok(Some(applied)) => del_applied.push(applied),
                                Ok(None) => {}
                                Err(error) => {
                                    apply_failed = Some(format!(
                                        "msg={} key={} del-v3 {error}",
                                        message.id, envelope.key
                                    ));
                                    break;
                                }
                            }
                        } else if envelope.op == "undel" {
                            match crate::sync::delete_chain::apply_undel_to_v3(&tx, &envelope.key) {
                                Ok(Some(applied)) => undel_applied.push(applied),
                                Ok(None) => {}
                                Err(error) => {
                                    apply_failed = Some(format!(
                                        "msg={} key={} undel-v3 {error}",
                                        message.id, envelope.key
                                    ));
                                    break;
                                }
                            }
                        }
                    }
                    if let Some(detail) = apply_failed {
                        drop(tx);
                        insert_anomaly(
                            state.conn_ref(),
                            &partition,
                            "apply-rejected",
                            &detail,
                            now,
                        )?;
                        return stop_with_hole(
                            state,
                            &partition,
                            &frame.dev,
                            frame.first_seq,
                            message.id,
                            "apply-rejected",
                            &detail,
                            applied,
                            skipped,
                            holes,
                            last_msg,
                        );
                    }

                    let state_hash =
                        projection::state_hash(&tx).map_err(BusError::Db)?;
                    sync_store::upsert_segment(
                        &tx,
                        &sync_store::SegmentRow {
                            partition: partition.clone(),
                            msg_id: message.id,
                            dev: frame.dev.clone(),
                            first_seq: frame.first_seq,
                            last_seq: frame.last_seq,
                            count: frame.count,
                            sha: sha.clone(),
                            date: message.date,
                            applied: 1,
                        },
                    )
                    .map_err(|error| BusError::Db(error.to_string()))?;
                    sync_store::set_cursor(
                        &tx,
                        &sync_store::CursorRow {
                            partition: partition.clone(),
                            dev: frame.dev.clone(),
                            last_seq: frame.last_seq,
                            last_sha: sha.clone(),
                            updated_at: now,
                        },
                    )
                    .map_err(|error| BusError::Db(error.to_string()))?;
                    // 段应用成功 → 该设备这个序号之前的洞都已被覆盖，清掉诊断记录。
                    let _ = clear_resolved_holes(&tx, &partition, &frame.dev, frame.last_seq);
                    let mut partition_state = sync_store::partition_state(&tx, &partition)
                        .map_err(|error| BusError::Db(error.to_string()))?
                        .unwrap_or(sync_store::PartitionStateRow {
                            partition: partition.clone(),
                            scan_msg: 0,
                            basis_msg: 0,
                            head_id: None,
                            head_gen: 0,
                            head_epoch: 0,
                            cp_msg: 0,
                            cp_gen: 0,
                            cp_basis: 0,
                            cp_partial: 0,
                            cp_incomplete: 0,
                            state_hash: None,
                            updated_at: 0,
                        });
                    partition_state.scan_msg = message.id;
                    partition_state.state_hash = Some(state_hash);
                    partition_state.updated_at = now;
                    sync_store::set_partition_state(&tx, &partition_state)
                        .map_err(|error| BusError::Db(error.to_string()))?;
                    tx.commit()
                        .map_err(|error| BusError::Db(error.to_string()))?;
                    // 提交后再删封面文件：事务回滚时不能把文件先删掉。
                    for applied in &del_applied {
                        for path in &applied.cover_paths {
                            let _ = std::fs::remove_file(path);
                        }
                        state.notifier.notify(
                            "sync-v3-deleted",
                            &format!(
                                "{{\"key\":\"{}\",\"video\":{},\"parts\":{},\"aliases\":{}}}",
                                applied.key,
                                applied.video_id,
                                applied.parts,
                                applied.alias_video_ids.len()
                            ),
                        );
                    }
                    for applied in &undel_applied {
                        state.notifier.notify(
                            "sync-v3-undeleted",
                            &format!(
                                "{{\"key\":\"{}\",\"video\":{},\"anchor_created\":{}}}",
                                applied.key,
                                applied.video_id.unwrap_or(0),
                                applied.anchor_created
                            ),
                        );
                    }
                }
            }

            // ⑧ 记账（Memory 模式保留原有分开写；Sqlite 模式已在上面同事务完成）
            if state.config.projection == ProjectionMode::Memory {
                sync_store::upsert_segment(
                    &state.conn,
                    &sync_store::SegmentRow {
                        partition: partition.clone(),
                        msg_id: message.id,
                        dev: frame.dev.clone(),
                        first_seq: frame.first_seq,
                        last_seq: frame.last_seq,
                        count: frame.count,
                        sha: sha.clone(),
                        date: message.date,
                        applied: 1,
                    },
                )
                .map_err(|error| BusError::Db(error.to_string()))?;
                sync_store::set_cursor(
                    &state.conn,
                    &sync_store::CursorRow {
                        partition: partition.clone(),
                        dev: frame.dev.clone(),
                        last_seq: frame.last_seq,
                        last_sha: sha.clone(),
                        updated_at: state.clock.now_ms(),
                    },
                )
                .map_err(|error| BusError::Db(error.to_string()))?;
                // 段应用成功 → 清掉已经被覆盖的洞（诊断记录，留着只会误导）。
                let _ = clear_resolved_holes(&state.conn, &partition, &frame.dev, frame.last_seq);
                let mut partition_state =
                    sync_store::partition_state(&state.conn, &partition)
                        .map_err(|error| BusError::Db(error.to_string()))?
                        .unwrap_or(sync_store::PartitionStateRow {
                            partition: partition.clone(),
                            scan_msg: 0,
                            basis_msg: 0,
                            head_id: None,
                            head_gen: 0,
                            head_epoch: 0,
                            cp_msg: 0,
                            cp_gen: 0,
                            cp_basis: 0,
                            cp_partial: 0,
                            cp_incomplete: 0,
                            state_hash: None,
                            updated_at: 0,
                        });
                partition_state.scan_msg = message.id;
                partition_state.state_hash = Some(state.projection.state_hash());
                partition_state.updated_at = state.clock.now_ms();
                sync_store::set_partition_state(&state.conn, &partition_state)
                    .map_err(|error| BusError::Db(error.to_string()))?;
            }

            applied += 1;
            last_msg = message.id;
            progressed = true;
            state.notifier.notify(
                "sync-segment-applied",
                &format!("{{\"msg\":{},\"dev\":\"{}\"}}", message.id, frame.dev),
            );
            state.notifier.notify(
                "sync-applied",
                &serde_json::json!({
                    "partition": partition.clone(),
                    "keys": keys,
                })
                .to_string(),
            );
        }

        if !progressed {
            break;
        }
        // 阶段 13A：单线程分页 + 页间延迟，禁止并行拉历史。
        if !state.config.read_page_interval.is_zero() {
            std::thread::sleep(state.config.read_page_interval);
        }
    }

    // P01-2 / VSYNC-16：扫描水位即使在“只跳过非段/重复段”时也要落库，避免每轮从头重读；
    // 遇到 hole 的提前 return 路径不会走到这里，水位不会被越过 gap。
    if let Some(mut row) = sync_store::partition_state(&state.conn, &partition)
        .map_err(|error| BusError::Db(error.to_string()))?
    {
        if row.scan_msg != last_msg {
            row.scan_msg = last_msg;
            row.updated_at = state.clock.now_ms();
            sync_store::set_partition_state(&state.conn, &row)
                .map_err(|error| BusError::Db(error.to_string()))?;
        }
    }

    Ok(SyncReport {
        sent_segments: 0,
        applied_segments: applied,
        skipped_duplicates: skipped,
        holes,
        last_msg,
        sent_msg_ids: Vec::new(),
    })
}

fn status_inner(state: &ActorState) -> Result<BusStatus, BusError> {
    let partition = &state.config.partition;
    let dev = &state.config.dev;
    let pending_ops: i64 = state
        .conn
        .query_row(
            "SELECT COUNT(*) FROM sync_op WHERE partition = ?1 AND dev = ?2 AND state = 'pending'",
            rusqlite::params![partition, dev],
            |row| row.get(0),
        )
        .map_err(|error| BusError::Db(error.to_string()))?;
    let sent_ops: i64 = state
        .conn
        .query_row(
            "SELECT COUNT(*) FROM sync_op WHERE partition = ?1 AND dev = ?2 AND state = 'sent'",
            rusqlite::params![partition, dev],
            |row| row.get(0),
        )
        .map_err(|error| BusError::Db(error.to_string()))?;
    let draft_segments: i64 = state
        .conn
        .query_row(
            "SELECT COUNT(*) FROM sync_segment_draft WHERE partition = ?1 AND dev = ?2",
            rusqlite::params![partition, dev],
            |row| row.get(0),
        )
        .map_err(|error| BusError::Db(error.to_string()))?;
    let hash = match state.config.projection {
        ProjectionMode::Memory => state.projection.state_hash(),
        ProjectionMode::Sqlite => {
            projection::state_hash(&state.conn).map_err(BusError::Db)?
        }
    };
    let cp_state = sync_store::partition_state(&state.conn, partition)
        .map_err(|error| BusError::Db(error.to_string()))?;
    let (cp_partial, cp_incomplete) = cp_state
        .map(|row| (row.cp_partial != 0, row.cp_incomplete != 0))
        .unwrap_or((false, false));
    Ok(BusStatus {
        dev: dev.clone(),
        partition: partition.clone(),
        pending_ops,
        sent_ops,
        draft_segments,
        cursor_msg: scan_cursor(&state.conn, partition)?,
        projection_hash: hash,
        last_error: state.last_error.clone(),
        cp_partial,
        cp_incomplete,
        pending_high_water: state.config.pending_high_water,
        backpressure: state.config.pending_high_water > 0
            && pending_ops >= state.config.pending_high_water,
    })
}

// ─────────────────────────────────────────────────────────────────────────
// 纯函数测试（F1/F2/F4/F7）
// ─────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(partition: &str, dev: &str, first: i64, last: i64, count: i64) -> codec::SegmentFrame {
        codec::SegmentFrame {
            partition: partition.to_string(),
            dev: dev.to_string(),
            first_seq: first,
            last_seq: last,
            count,
            payload: Vec::new(),
        }
    }

    fn envelope(dev: &str, seq: i64, idx: i64, op: &str, value: &str) -> OpEnvelope {
        OpEnvelope {
            dev: dev.to_string(),
            seq,
            idx,
            op: op.to_string(),
            entity: "video".to_string(),
            key: "doc#1".to_string(),
            field: Some("title".to_string()),
            value: value.to_string(),
            authored_at: 0,
        }
    }

    #[test]
    fn validate_accepts_well_formed_frame() {
        let segments = vec![envelope("dev-a", 1, 0, "title", "\"a\""), envelope("dev-a", 2, 1, "title", "\"b\"")];
        assert!(validate_frame("video", &frame("video", "dev-a", 1, 2, 2), &segments).is_ok());
    }

    #[test]
    fn validate_rejects_partition_mismatch() {
        let segments = vec![envelope("dev-a", 1, 0, "title", "\"a\"")];
        let error = validate_frame("video", &frame("audio", "dev-a", 1, 1, 1), &segments)
            .expect_err("必须拒绝");
        assert!(error.contains("分区不匹配"));
    }

    #[test]
    fn validate_rejects_count_mismatch() {
        let segments = vec![envelope("dev-a", 1, 0, "title", "\"a\"")];
        let error = validate_frame("video", &frame("video", "dev-a", 1, 1, 2), &segments)
            .expect_err("必须拒绝");
        assert!(error.contains("count"));
    }

    #[test]
    fn validate_rejects_dev_mismatch_and_idx_gaps() {
        let mut segments = vec![envelope("dev-a", 1, 0, "title", "\"a\"")];
        assert!(validate_frame("video", &frame("video", "dev-a", 1, 1, 1), &segments).is_ok());
        segments[0].dev = "dev-b".to_string();
        assert!(validate_frame("video", &frame("video", "dev-a", 1, 1, 1), &segments)
            .expect_err("dev 不符")
            .contains("dev"));

        let mut segments = vec![envelope("dev-a", 1, 0, "title", "\"a\""), envelope("dev-a", 2, 9, "title", "\"b\"")];
        assert!(validate_frame("video", &frame("video", "dev-a", 1, 2, 2), &segments)
            .expect_err("idx 非法")
            .contains("idx"));
    }

    /// 前向兼容：不认识的 op **不能**拒整帧（否则老设备会被新 op 永久卡住）；
    /// 但"认识的 op 带坏值"仍然要拒（F7）。
    #[test]
    fn validate_skips_unknown_ops_but_still_rejects_bad_values() {
        let segments = vec![envelope("dev-a", 1, 0, "hack", "1")];
        assert!(
            validate_frame("video", &frame("video", "dev-a", 1, 1, 1), &segments).is_ok(),
            "未知 op 必须放过，不能把整帧判成 invalid-frame"
        );

        // bpart 是认识的 op，值必须是 JSON 对象
        let segments = vec![envelope("dev-a", 1, 0, "bpart", "not-json")];
        assert!(validate_frame("video", &frame("video", "dev-a", 1, 1, 1), &segments)
            .expect_err("bpart 坏值")
            .contains("bpart"));

        let segments = vec![envelope("dev-a", 1, 0, "view+", "0")];
        assert!(validate_frame("video", &frame("video", "dev-a", 1, 1, 1), &segments)
            .expect_err("view+ 非法")
            .contains("view+"));

        let segments = vec![envelope("dev-a", 1, 0, "title", "not-json")];
        assert!(validate_frame("video", &frame("video", "dev-a", 1, 1, 1), &segments)
            .expect_err("title 坏值")
            .contains("title"));
    }

    #[test]
    fn projection_apply_is_strict() {
        let mut projection = VideoProjection::default();
        let good = envelope("dev-a", 1, 0, "title", "\"x\"");
        assert!(projection.apply(10, &good).is_ok());
        // 前向兼容：不认识的 op 必须**放过**（否则老客户端会被新 op 卡死整段）。
        let unknown = envelope("dev-a", 1, 0, "nope", "1");
        assert!(projection.apply(20, &unknown).is_ok());
        // 但认识的 op 带坏值仍然要拒。
        let bad_view = envelope("dev-a", 1, 0, "view+", "-1");
        assert!(projection.apply(20, &bad_view).is_err());
        let bad_entity = OpEnvelope {
            entity: "novel".to_string(),
            ..good.clone()
        };
        assert!(projection.apply(30, &bad_entity).is_err());
    }

    /// 段应用后，已经被覆盖的洞要清掉（只清这台设备、这个序号之前的）。
    #[test]
    fn resolved_holes_are_cleared_when_a_segment_is_applied() {
        let dir = tempfile::tempdir().expect("临时目录");
        let conn = crate::store::open_db(&dir.path().join("wenman.db")).expect("开库");
        insert_hole(&conn, "video", "dev-a", 5, 100, "", 1).expect("洞1");
        insert_hole(&conn, "video", "dev-a", 9, 101, "", 1).expect("洞2");
        insert_hole(&conn, "video", "dev-b", 5, 102, "", 1).expect("别的设备的洞");

        // 应用到 seq=6：只覆盖 dev-a 的 5 → 清 1 条
        let removed = clear_resolved_holes(&conn, "video", "dev-a", 6).expect("清理");
        assert_eq!(removed, 1);
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_hole", [], |row| row.get(0))
            .expect("计数");
        assert_eq!(left, 2, "dev-a 的 9 与 dev-b 的洞都要留着");

        // 再推进到 9：dev-a 全清，dev-b 不受影响
        clear_resolved_holes(&conn, "video", "dev-a", 9).expect("再清理");
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_hole", [], |row| row.get(0))
            .expect("计数");
        assert_eq!(left, 1, "只剩别的设备的洞");
    }

    /// 存量清扫：游标已经越过的洞要删掉（否则诊断表里永远挂着老缺口）。
    #[test]
    fn sweep_removes_holes_behind_the_cursor() {
        let dir = tempfile::tempdir().expect("临时目录");
        let conn = crate::store::open_db(&dir.path().join("wenman.db")).expect("开库");
        sync_store::set_cursor(
            &conn,
            &sync_store::CursorRow {
                partition: "video".to_string(),
                dev: "dev-a".to_string(),
                last_seq: 688,
                last_sha: String::new(),
                updated_at: 1,
            },
        )
        .expect("写游标");
        insert_hole(&conn, "video", "dev-a", 688, 263, "", 1).expect("已覆盖的洞");
        insert_hole(&conn, "video", "dev-a", 700, 264, "", 1).expect("还没补上的洞");
        insert_hole(&conn, "video", "dev-b", 5, 10, "", 1).expect("别的设备的洞");

        let removed = sweep_resolved_holes(&conn).expect("清扫");
        assert_eq!(removed, 1, "只清游标已经越过的");
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM sync_hole", [], |row| row.get(0))
            .expect("计数");
        assert_eq!(left, 2);
    }

    #[test]
    fn classify_segment_handles_stale_fork_gap() {
        // 正好接上
        assert_eq!(classify_segment(5, 6, 8), SegmentDecision::Apply);
        // 整段过期
        assert_eq!(classify_segment(5, 1, 5), SegmentDecision::SkipStale);
        // fork：curser 在 5，段是 3..7 → 不应用、不倒退
        assert_eq!(classify_segment(5, 3, 7), SegmentDecision::SkipFork);
        // 缺口
        assert_eq!(classify_segment(5, 9, 10), SegmentDecision::Gap);
        // 第一次（游标 0）
        assert_eq!(classify_segment(0, 1, 3), SegmentDecision::Apply);
        assert_eq!(classify_segment(0, 2, 3), SegmentDecision::Gap);
    }

    #[test]
    fn same_key_two_titles_in_one_segment_later_wins() {
        // F1：同段两条 title，order 由段内 idx 决定 → 后一条必须赢
        let mut projection = VideoProjection::default();
        let first = envelope("dev-a", 1, 0, "title", "\"old\"");
        let second = envelope("dev-a", 2, 1, "title", "\"new\"");
        let message_id = 100u64;
        projection
            .apply(message_id * 1_000_000 + first.idx as u64, &first)
            .expect("first");
        projection
            .apply(message_id * 1_000_000 + second.idx as u64, &second)
            .expect("second");
        assert_eq!(
            projection.entries["doc#1"].title.as_ref().map(|(_, v)| v.as_str()),
            Some("new")
        );
    }

    // ── F9：坏段的分区必须参与判断 ────────────────────────────────

    fn temp_db(tag: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join(format!("{tag}.db"));
        // 先把库建出来：bus 自己也会 open_db，这里只是让断言能另开一条连接。
        drop(crate::store::open_db(&path).expect("建库"));
        (dir, path)
    }

    fn spawn_with_channel(db: &std::path::Path, channel: Arc<crate::sync::memory::MemoryChannel>) -> SyncBus {
        crate::sync::bus::SyncBus::spawn(
            db.to_path_buf(),
            BusConfig {
                partition: "video".to_string(),
                dev: "dev-a".to_string(),
                batch_ops: 16,
                max_segments: 16,
                projection: ProjectionMode::Memory,
                ..BusConfig::default()
            },
            channel,
            Arc::new(crate::sync::memory::FixedClock::new(1_700_000_000)),
            Arc::new(crate::sync::memory::RecordingNotifier::new()),
        )
        .expect("起 bus")
    }

    #[test]
    fn peek_header_keeps_the_partition() {
        assert_eq!(
            peek_header("w4s|1|ai|dev-a|7|8|2|deadbeefdeadbeef|AAAA"),
            Some(("ai".to_string(), "dev-a".to_string(), 7))
        );
        assert_eq!(
            peek_header("w4s|1|video|dev-b|1|1|1|deadbeefdeadbeef|AAAA"),
            Some(("video".to_string(), "dev-b".to_string(), 1))
        );
        assert_eq!(peek_header("not-a-segment"), None);
        assert_eq!(peek_header("w4s|1|video"), None);
        assert_eq!(peek_header("w4s|1||dev-a|1"), None, "空分区不算能定位");
    }

    #[test]
    fn bad_segment_from_another_partition_does_not_insert_a_hole() {
        // 共享频道里 ai 分区的坏段：video bus 不许为 dev-a 在 video 分区插洞。
        let (_dir, db) = temp_db("cross-partition");
        let channel = Arc::new(crate::sync::memory::MemoryChannel::new(
            crate::sync::memory::MemoryConfig::default(),
        ));
        let bad = b"w4s|1|ai|dev-a|1|2|2|deadbeefdeadbeef|not-base64!!!";
        let sent = channel.send_segment(bad).expect("塞一条 ai 坏段");
        let bus = spawn_with_channel(&db, channel);
        let report = bus.sync_all().expect("sync");
        assert_eq!(report.holes, 0, "别的分区的坏段不能在本分区记洞");
        assert_eq!(report.skipped_duplicates, 1, "按跨分区跳过");
        assert_eq!(report.last_msg, sent, "要推进频道读取游标，不能反复卡住");

        let conn = crate::store::open_db(&db).expect("复查");
        let holes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_hole WHERE partition = 'video'",
                [],
                |row| row.get(0),
            )
            .expect("数 hole");
        assert_eq!(holes, 0, "video 分区不该出现 hole");
        let anomalies: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_anomaly
                  WHERE partition = 'video' AND kind = 'bad-segment-other-partition'",
                [],
                |row| row.get(0),
            )
            .expect("数 anomaly");
        assert_eq!(anomalies, 1, "只记一条 anomaly");
    }

    #[test]
    fn bad_segment_in_our_partition_still_records_a_hole() {
        // F3 的回归：本分区的坏段仍然要 hole + 停（不能被 F9 的跳过逻辑吞掉）。
        let (_dir, db) = temp_db("own-partition");
        let channel = Arc::new(crate::sync::memory::MemoryChannel::new(
            crate::sync::memory::MemoryConfig::default(),
        ));
        let bad = b"w4s|1|video|dev-a|1|2|2|deadbeefdeadbeef|not-base64!!!";
        channel.send_segment(bad).expect("塞一条 video 坏段");
        let bus = spawn_with_channel(&db, channel);
        let report = bus.sync_all().expect("sync");
        assert_eq!(report.holes, 1, "本分区坏段必须记洞");

        let conn = crate::store::open_db(&db).expect("复查");
        let holes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_hole WHERE partition = 'video' AND dev = 'dev-a'",
                [],
                |row| row.get(0),
            )
            .expect("数 hole");
        assert_eq!(holes, 1);
    }

    // ── 阶段 6：句柄 + sent_msg_ids ────────────────────────────────

    #[test]
    fn handle_drives_the_same_actor_and_stops_with_it() {
        let (_dir, db) = temp_db("handle");
        let channel = Arc::new(crate::sync::memory::MemoryChannel::new(
            crate::sync::memory::MemoryConfig::default(),
        ));
        let bus = spawn_with_channel(&db, channel);
        let handle = bus.handle();

        bus.enqueue(
            "title",
            "video",
            "doc#7",
            Some("title"),
            serde_json::json!("标题"),
            1,
        )
        .expect("enqueue");
        let report = handle.flush().expect("句柄 flush");
        assert_eq!(report.sent_segments, 1);
        assert_eq!(
            report.sent_msg_ids.len(),
            1,
            "flush 必须报告发出去的 msg_id（真实测试据此清理）"
        );
        let status = handle.status().expect("句柄 status");
        assert_eq!(status.sent_ops, 1, "句柄和 bus 看的是同一个 actor");

        bus.shutdown();
        assert!(
            matches!(handle.flush(), Err(BusError::Stopped)),
            "actor 停掉后句柄必须明确报 Stopped"
        );
    }

    #[test]
    fn flush_reports_every_segment_id_in_send_order() {
        // batch_ops = 1 → 两条 op 封成两段，ids 顺序必须与频道里的一致
        let (_dir, db) = temp_db("handle-many");
        let channel = Arc::new(crate::sync::memory::MemoryChannel::new(
            crate::sync::memory::MemoryConfig::default(),
        ));
        let bus = SyncBus::spawn(
            db,
            BusConfig {
                partition: "video".to_string(),
                dev: "dev-a".to_string(),
                batch_ops: 1,
                max_segments: 8,
                projection: ProjectionMode::Memory,
                ..BusConfig::default()
            },
            channel.clone(),
            Arc::new(crate::sync::memory::FixedClock::new(1_700_000_000)),
            Arc::new(crate::sync::memory::RecordingNotifier::new()),
        )
        .expect("起 bus");
        bus.enqueue("title", "video", "doc#7", Some("title"), serde_json::json!("a"), 1)
            .expect("enqueue a");
        bus.enqueue("title", "video", "doc#7", Some("title"), serde_json::json!("b"), 2)
            .expect("enqueue b");
        let report = bus.flush().expect("flush");
        assert_eq!(report.sent_segments, 2);
        let in_channel: Vec<i64> = channel
            .read_after(0, 10)
            .expect("读频道")
            .iter()
            .map(|message| message.id)
            .collect();
        assert_eq!(
            report.sent_msg_ids, in_channel,
            "msg_id 必须与频道里的一致，且按发送顺序"
        );
    }

    // ── 阶段 13A：flush 上限 / 高水位背压 / 单线程分页 ────────────────

    fn spawn_with_config(
        db: &std::path::Path,
        channel: Arc<dyn LogChannel>,
        config: BusConfig,
    ) -> SyncBus {
        SyncBus::spawn(
            db.to_path_buf(),
            config,
            channel,
            Arc::new(crate::sync::memory::FixedClock::new(1_700_000_000)),
            Arc::new(crate::sync::memory::RecordingNotifier::new()),
        )
        .expect("起 bus")
    }

    #[test]
    fn one_flush_never_sends_more_than_max_segments() {
        // 阶段 13A：MAX_SEGMENTS 从 64 降到 8 之后，一次 flush 最多 8 段；
        // 多出来的留在 pending 里，下一次 flush 继续（既不丢也不一次打爆）。
        let (_dir, db) = temp_db("max-segments");
        let channel = Arc::new(crate::sync::memory::MemoryChannel::new(
            crate::sync::memory::MemoryConfig::default(),
        ));
        let bus = spawn_with_config(
            &db,
            channel.clone(),
            BusConfig {
                partition: "video".to_string(),
                dev: "dev-a".to_string(),
                batch_ops: 1,
                max_segments: 3,
                projection: ProjectionMode::Memory,
                ..BusConfig::default()
            },
        );
        for index in 0..5 {
            bus.enqueue(
                "title",
                "video",
                "doc#7",
                Some("title"),
                serde_json::json!(format!("t{index}")),
                index,
            )
            .expect("enqueue");
        }
        let first = bus.flush().expect("flush 1");
        assert_eq!(first.sent_segments, 3, "一次 flush 不超过 max_segments");
        assert_eq!(first.sent_msg_ids.len(), 3);
        assert_eq!(bus.status().expect("status").pending_ops, 2, "剩下的留到下一次");
        let second = bus.flush().expect("flush 2");
        assert_eq!(second.sent_segments, 2);
        assert_eq!(bus.status().expect("status").pending_ops, 0);
    }

    #[test]
    fn enqueue_returns_busy_at_the_pending_high_water() {
        // 阶段 13A：高水位必须**明确拒绝**（busy），不能静默把 71k 写点堆进库。
        let (_dir, db) = temp_db("high-water");
        let channel = Arc::new(crate::sync::memory::MemoryChannel::new(
            crate::sync::memory::MemoryConfig::default(),
        ));
        let bus = spawn_with_config(
            &db,
            channel,
            BusConfig {
                partition: "video".to_string(),
                dev: "dev-a".to_string(),
                batch_ops: 1,
                max_segments: 8,
                projection: ProjectionMode::Memory,
                pending_high_water: 3,
                ..BusConfig::default()
            },
        );
        for index in 0..3 {
            bus.enqueue(
                "title",
                "video",
                "doc#7",
                Some("title"),
                serde_json::json!(format!("t{index}")),
                index,
            )
            .expect("水位内允许");
        }
        let error = bus
            .enqueue("title", "video", "doc#7", Some("title"), serde_json::json!("x"), 9)
            .expect_err("到水位必须拒绝");
        match &error {
            BusError::Backpressure { pending, limit } => {
                assert_eq!((*pending, *limit), (3, 3));
            }
            other => panic!("错误类型不对：{other:?}"),
        }
        assert!(format!("{error}").starts_with("busy:"), "要能直接被前端识别成 busy");
        let status = bus.status().expect("status");
        assert!(status.backpressure, "status 要暴露背压");
        assert_eq!(status.pending_ops, 3, "被拒的 op 不能进库");
        assert_eq!(status.pending_high_water, 3);

        let flushed = bus.flush().expect("清一部分");
        assert_eq!(flushed.sent_segments, 3);
        bus.enqueue("title", "video", "doc#7", Some("title"), serde_json::json!("ok"), 10)
            .expect("水位降下来之后恢复");
    }

    #[test]
    fn flush_waits_between_segments() {
        // 阶段 13A：段与段之间有最小间隔（bus 层节流；真实 Telegram 适配器
        // 里的全局写闸门还会再加一道）。
        let (_dir, db) = temp_db("flush-pacing");
        let channel = Arc::new(crate::sync::memory::MemoryChannel::new(
            crate::sync::memory::MemoryConfig::default(),
        ));
        let bus = spawn_with_config(
            &db,
            channel,
            BusConfig {
                partition: "video".to_string(),
                dev: "dev-a".to_string(),
                batch_ops: 1,
                max_segments: 3,
                projection: ProjectionMode::Memory,
                flush_segment_interval: std::time::Duration::from_millis(40),
                ..BusConfig::default()
            },
        );
        for index in 0..3 {
            bus.enqueue(
                "title",
                "video",
                "doc#7",
                Some("title"),
                serde_json::json!(format!("t{index}")),
                index,
            )
            .expect("enqueue");
        }
        let started = std::time::Instant::now();
        let report = bus.flush().expect("flush");
        let elapsed = started.elapsed();
        assert_eq!(report.sent_segments, 3);
        assert!(
            elapsed >= std::time::Duration::from_millis(70),
            "3 段之间至少等 2×40ms；实际 {elapsed:?}"
        );
    }

    /// 读路径装饰器：统计 `read_after` 的页数 / 最大并发数。
    struct CountingChannel {
        inner: Arc<crate::sync::memory::MemoryChannel>,
        reads: std::sync::atomic::AtomicUsize,
        concurrent: std::sync::atomic::AtomicUsize,
        max_concurrent: std::sync::atomic::AtomicUsize,
    }

    impl CountingChannel {
        fn new(inner: Arc<crate::sync::memory::MemoryChannel>) -> Self {
            Self {
                inner,
                reads: std::sync::atomic::AtomicUsize::new(0),
                concurrent: std::sync::atomic::AtomicUsize::new(0),
                max_concurrent: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl LogChannel for CountingChannel {
        fn send_segment(&self, bytes: &[u8]) -> Result<MsgId, TransportError> {
            self.inner.send_segment(bytes)
        }

        fn read_after(&self, after: MsgId, limit: usize) -> Result<Vec<crate::sync::ports::RawMsg>, TransportError> {
            use std::sync::atomic::Ordering;
            let now = self.concurrent.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_concurrent.fetch_max(now, Ordering::SeqCst);
            self.reads.fetch_add(1, Ordering::SeqCst);
            let result = self.inner.read_after(after, limit);
            self.concurrent.fetch_sub(1, Ordering::SeqCst);
            result
        }

        fn read_tail(&self, limit: usize) -> Result<Vec<crate::sync::ports::RawMsg>, TransportError> {
            self.inner.read_tail(limit)
        }

        fn delete(&self, id: MsgId) -> Result<(), TransportError> {
            self.inner.delete(id)
        }
    }

    #[test]
    fn thousand_message_backlog_is_paged_by_one_thread() {
        // 阶段 13A：1000 条 backlog，单线程分页、页间有延迟；不允许并行拉历史。
        use std::sync::atomic::Ordering;

        let (_dir, producer_db) = temp_db("backlog-producer");
        let channel = Arc::new(crate::sync::memory::MemoryChannel::new(
            crate::sync::memory::MemoryConfig::default(),
        ));
        let producer = spawn_with_config(
            &producer_db,
            {
                let channel: Arc<dyn LogChannel> = channel.clone();
                channel
            },
            BusConfig {
                partition: "video".to_string(),
                dev: "dev-a".to_string(),
                batch_ops: 1,
                max_segments: 1_000,
                projection: ProjectionMode::Memory,
                ..BusConfig::default()
            },
        );
        for index in 0..1_000 {
            producer
                .enqueue(
                    "title",
                    "video",
                    "doc#7",
                    Some("title"),
                    serde_json::json!(format!("t{index}")),
                    index,
                )
                .expect("enqueue");
        }
        let sent = producer.flush().expect("flush 1000");
        assert_eq!(sent.sent_segments, 1_000);

        let counting = Arc::new(CountingChannel::new(Arc::clone(&channel)));
        let (_consumer_dir, consumer_db) = temp_db("backlog-consumer");
        let consumer = spawn_with_config(
            &consumer_db,
            {
                let channel: Arc<dyn LogChannel> = counting.clone();
                channel
            },            BusConfig {
                partition: "video".to_string(),
                dev: "dev-b".to_string(),
                batch_ops: 64,
                max_segments: 8,
                projection: ProjectionMode::Memory,
                read_page_interval: std::time::Duration::from_millis(10),
                ..BusConfig::default()
            },
        );
        let started = std::time::Instant::now();
        let report = consumer.sync_all().expect("sync 1000");
        let elapsed = started.elapsed();
        assert_eq!(report.applied_segments, 1_000);
        assert!(
            counting.reads.load(Ordering::SeqCst) >= 10,
            "1000 条至少要翻 10 页；实际 {}",
            counting.reads.load(Ordering::SeqCst)
        );
        assert_eq!(
            counting.max_concurrent.load(Ordering::SeqCst),
            1,
            "读历史必须单线程（同一时刻只有 1 个 read_after 在飞）"
        );
        assert!(
            elapsed >= std::time::Duration::from_millis(80),
            "页与页之间要有延迟（10 页 → 至少 9×10ms）；实际 {elapsed:?}"
        );
    }
}
