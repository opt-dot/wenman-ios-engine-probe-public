//! 阶段 12B-2A：最小 root/head 指针链（`w4h` / `w4r`）。
//!
//! 设计 §6.4（v4.1 修正）：head / root **全部只追加**，频道里不再有可变指针。
//!
//! ```text
//! w4h|1|video|gen|prev|cp|chunks|cp_gen|cp_basis|cp_sha|state|epoch|dev|covers|updated
//! w4r|1|video|epoch|gen|head_msg|head_gen|updated
//! ```
//!
//! ## 这一轮只做“最小发现链”
//!
//! - 发布顺序：**cp → head → root → pin**。root 永远只指向已经发成功的 head，
//!   所以不存在“root 指向半成品/不存在的 head”；
//! - 发现顺序：`read_pinned`（root）→ head → cp；没有 pin 就扫尾部 200 条找
//!   `w4r`/`w4h`（Memory 之外的真实实现也必须能退化到这条路）；
//! - 读者在应用 cp 前校验 `cp_sha`（payload 的 sha8）、`cp_gen`、`basis`、
//!   `state_hash`；任何一项不符都返回**明确错误**，不静默跳过；
//! - 阶段 13B（P3-A）：head/root 的 `epoch` 来自 [`crate::sync::lease`]；读者用
//!   [`read_root_head_fenced`] 拒绝「epoch 倒退」和「同一 epoch 两个 dev」。
//!   多写者协调的最小协议（租约）在 `lease` 模块，这里只负责把 epoch 写进指针。
//!
//! ## 为什么 head 也走 `send_segment`
//!
//! head/root 是纯文本消息，和段共用同一条 [`LogChannel`]；这样 Telegram 适配器
//! 只需要一个 `send_segment`，不必为指针再加一条发送路径。pin/unpin/read_pinned
//! 用 [`LogChannel`] 的默认方法（Telegram 适配器覆盖）。

use std::collections::BTreeMap;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::sync::checkpoint::{
    apply_checkpoint, checkpoint_chunk_header, decode_checkpoint, payload_sha,
    publish_partial_checkpoint, CheckpointApply, CheckpointError, CheckpointPayload,
    CheckpointPublish,
};
use crate::sync::ports::{LogChannel, MsgId};
use crate::sync::bootstrap::{bootstrap_from_v3, BootstrapStats};
use crate::store;
use crate::sync_store;

/// head 消息前缀。
pub const HEAD_PREFIX: &str = "w4h|";
/// root 消息前缀。
pub const ROOT_PREFIX: &str = "w4r|";
/// 指针格式版本；不认识就报错，不“尽力解析”。
pub const POINTER_VERSION: i64 = 1;
/// 12B-2C：head 发成功、root 没发出去时记在这里，下一次发布先补发这条 root。
pub const PENDING_ROOT_SETTING: &str = "sync.pending_root";

/// 12B-2C：待补发的 root（JSON 存 [`PENDING_ROOT_SETTING`]）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingRoot {
    pub partition: String,
    pub epoch: i64,
    pub gen: i64,
    pub head_msg: MsgId,
    pub head_gen: i64,
    pub updated: i64,
}
/// head 文本上限（设计 §6.1：head ≤1KB）。
pub const MAX_HEAD_CHARS: usize = 1024;
/// root 文本上限。
pub const MAX_ROOT_CHARS: usize = 512;
/// 发现时扫尾多少条（设计 §6.4.3 的兜底）。
pub const DISCOVERY_TAIL: usize = 200;
/// 读 cp 分片时每页多少条。
pub const CP_FETCH_PAGE: usize = 100;
/// 读 cp 分片最多翻几页（防止坏 head 让我们无限扫频道）。
const CP_FETCH_MAX_PAGES: usize = 16;

fn bad(reason: impl Into<String>) -> String {
    format!("指针链错误：{}", reason.into())
}

fn validate_name(field: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(bad(format!("{field} 为空")));
    }
    if value.contains('|') || value.contains('\n') || value.contains('\r') {
        return Err(bad(format!("{field} 不能包含 '|' 或换行：{value:?}")));
    }
    Ok(())
}

fn parse_i64(field: &str, value: &str) -> Result<i64, String> {
    value
        .parse::<i64>()
        .map_err(|_| bad(format!("{field} 不是整数：{value:?}")))
}

fn is_hex16(value: &str) -> bool {
    value.len() == 16 && value.chars().all(|ch| ch.is_ascii_hexdigit())
}

/// `covers` 的文本形式：`dev:seq:sha8,dev:seq:sha8`；空对象用 `-`。
fn encode_covers(covers: &BTreeMap<String, String>) -> Result<String, String> {
    if covers.is_empty() {
        return Ok("-".to_string());
    }
    let mut out = String::new();
    for (dev, value) in covers {
        validate_name("covers.dev", dev)?;
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(dev);
        out.push(':');
        out.push_str(value);
    }
    Ok(out)
}

fn parse_covers(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut covers = BTreeMap::new();
    if text == "-" || text.is_empty() {
        return Ok(covers);
    }
    for entry in text.split(',') {
        let mut parts = entry.splitn(3, ':');
        let dev = parts.next().unwrap_or_default();
        let seq = parts
            .next()
            .ok_or_else(|| bad(format!("covers 项缺 seq：{entry:?}")))?;
        let sha = parts
            .next()
            .ok_or_else(|| bad(format!("covers 项缺 sha：{entry:?}")))?;
        validate_name("covers.dev", dev)?;
        parse_i64("covers.seq", seq)?;
        if !is_hex16(sha) {
            return Err(bad(format!("covers.sha 不是 16 位 hex：{sha:?}")));
        }
        covers.insert(dev.to_string(), format!("{seq}:{sha}"));
    }
    Ok(covers)
}

/// `w4h`：指向某个 checkpoint 的不可变指针。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Head {
    pub partition: String,
    /// head 自身版本；每次换 cp 都 +1（这里等于 `cp_gen`）。
    pub gen: i64,
    /// 同分区上一条 head 的消息号（0 = 第一条），用于链校验/诊断。
    pub prev: i64,
    /// cp 最后一片的消息号。
    pub cp_msg: i64,
    /// cp 分片数（读者据此在同一窗口内收齐分片）。
    pub cp_chunks: i64,
    pub cp_gen: i64,
    /// payload 的 sha8；应用 cp 前先比对。
    pub cp_sha: String,
    /// 快照世界边界（cp 生成时已应用到的最大消息号）。
    pub basis: i64,
    /// 租约纪元；本轮恒为 0（P3 才做 lease）。
    pub epoch: i64,
    pub dev: String,
    /// `dev -> "seq:sha8"`（cp 的 covers）。
    pub covers: BTreeMap<String, String>,
    pub state_hash: String,
    pub updated: i64,
}

/// `w4r`：指向当前 head 的置顶指针。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Root {
    pub partition: String,
    pub epoch: i64,
    pub gen: i64,
    pub head_msg: i64,
    pub head_gen: i64,
    pub updated: i64,
}

impl Head {
    pub fn encode(&self) -> Result<String, String> {
        self.validate()?;
        let covers = encode_covers(&self.covers)?;
        let text = format!(
            "{HEAD_PREFIX}{POINTER_VERSION}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
            self.partition,
            self.gen,
            self.prev,
            self.cp_msg,
            self.cp_chunks,
            self.cp_gen,
            self.cp_sha,
            self.basis,
            self.state_hash,
            self.epoch,
            self.dev,
            covers,
            self.updated
        );
        if text.chars().count() > MAX_HEAD_CHARS {
            return Err(bad(format!(
                "head 超过 {MAX_HEAD_CHARS} 字符（{} 个设备 covers？）",
                self.covers.len()
            )));
        }
        Ok(text)
    }

    fn validate(&self) -> Result<(), String> {
        validate_name("head.partition", &self.partition)?;
        validate_name("head.dev", &self.dev)?;
        if self.gen < 1 {
            return Err(bad(format!("head.gen 非法：{}", self.gen)));
        }
        if self.prev < 0 || self.cp_msg <= 0 || self.cp_chunks < 1 || self.cp_gen < 1 {
            return Err(bad(format!(
                "head 指针字段非法：prev={} cp={} chunks={} cp_gen={}",
                self.prev, self.cp_msg, self.cp_chunks, self.cp_gen
            )));
        }
        if self.basis < 0 {
            return Err(bad(format!("head.basis 为负：{}", self.basis)));
        }
        if self.epoch < 0 {
            return Err(bad(format!("head.epoch 为负：{}", self.epoch)));
        }
        if !is_hex16(&self.cp_sha) {
            return Err(bad(format!("head.cp_sha 不是 16 位 hex：{:?}", self.cp_sha)));
        }
        if !is_hex16(&self.state_hash) {
            return Err(bad(format!(
                "head.state_hash 不是 16 位 hex：{:?}",
                self.state_hash
            )));
        }
        for (dev, value) in &self.covers {
            validate_name("head.covers.dev", dev)?;
            let mut parts = value.splitn(2, ':');
            let seq = parts.next().unwrap_or_default();
            let sha = parts
                .next()
                .ok_or_else(|| bad(format!("head.covers[{dev}] 缺 sha")))?;
            parse_i64("head.covers.seq", seq)?;
            if !is_hex16(sha) {
                return Err(bad(format!("head.covers[{dev}].sha 不是 16 位 hex")));
            }
        }
        Ok(())
    }
}

impl Root {
    pub fn encode(&self) -> Result<String, String> {
        validate_name("root.partition", &self.partition)?;
        if self.gen < 1 {
            return Err(bad(format!("root.gen 非法：{}", self.gen)));
        }
        if self.head_gen < 1 || self.head_msg <= 0 {
            return Err(bad(format!(
                "root 指针字段非法：head={} head_gen={}",
                self.head_msg, self.head_gen
            )));
        }
        if self.epoch < 0 {
            return Err(bad(format!("root.epoch 为负：{}", self.epoch)));
        }
        let text = format!(
            "{ROOT_PREFIX}{POINTER_VERSION}|{}|{}|{}|{}|{}|{}",
            self.partition, self.epoch, self.gen, self.head_msg, self.head_gen, self.updated
        );
        if text.chars().count() > MAX_ROOT_CHARS {
            return Err(bad(format!("root 超过 {MAX_ROOT_CHARS} 字符")));
        }
        Ok(text)
    }
}

/// 解析 `w4h`。前缀不对返回 `Ok(None)`（这可能是别的消息）；`w4h|` 开头但
/// 字段不合法返回 `Err`（**不能静默**当普通消息跳过）。
pub fn parse_head(text: &str) -> Result<Option<Head>, String> {
    if !text.starts_with(HEAD_PREFIX) {
        return Ok(None);
    }
    if text.chars().count() > MAX_HEAD_CHARS {
        return Err(bad(format!("head 超过 {MAX_HEAD_CHARS} 字符")));
    }
    let fields: Vec<&str> = text.split('|').collect();
    // 前缀 + 13 个字段 = 15 段（前缀自己算第 1 段）。
    if fields.len() != 15 {
        return Err(bad(format!("head 字段数不对：{}", fields.len())));
    }
    if fields[0] != "w4h" {
        return Err(bad("head 前缀不是 w4h|"));
    }
    let version = parse_i64("head.version", fields[1])?;
    if version != POINTER_VERSION {
        return Err(bad(format!("不支持的 head 版本：{version}")));
    }
    let head = Head {
        partition: fields[2].to_string(),
        gen: parse_i64("head.gen", fields[3])?,
        prev: parse_i64("head.prev", fields[4])?,
        cp_msg: parse_i64("head.cp", fields[5])?,
        cp_chunks: parse_i64("head.chunks", fields[6])?,
        cp_gen: parse_i64("head.cp_gen", fields[7])?,
        cp_sha: fields[8].to_string(),
        basis: parse_i64("head.basis", fields[9])?,
        state_hash: fields[10].to_string(),
        epoch: parse_i64("head.epoch", fields[11])?,
        dev: fields[12].to_string(),
        covers: parse_covers(fields[13])?,
        updated: parse_i64("head.updated", fields[14])?,
    };
    head.validate()?;
    Ok(Some(head))
}

/// 解析 `w4r`；语义同 [`parse_head`]。
pub fn parse_root(text: &str) -> Result<Option<Root>, String> {
    if !text.starts_with(ROOT_PREFIX) {
        return Ok(None);
    }
    if text.chars().count() > MAX_ROOT_CHARS {
        return Err(bad(format!("root 超过 {MAX_ROOT_CHARS} 字符")));
    }
    let fields: Vec<&str> = text.split('|').collect();
    if fields.len() != 8 {
        return Err(bad(format!("root 字段数不对：{}", fields.len())));
    }
    let version = parse_i64("root.version", fields[1])?;
    if version != POINTER_VERSION {
        return Err(bad(format!("不支持的 root 版本：{version}")));
    }
    let root = Root {
        partition: fields[2].to_string(),
        epoch: parse_i64("root.epoch", fields[3])?,
        gen: parse_i64("root.gen", fields[4])?,
        head_msg: parse_i64("root.head", fields[5])?,
        head_gen: parse_i64("root.head_gen", fields[6])?,
        updated: parse_i64("root.updated", fields[7])?,
    };
    // 复用 encode 的校验（字段合法性）。
    root.encode()?;
    Ok(Some(root))
}

/// 一次 root/head/cp 发布的完整结果（给命令层/报告用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PointersPublish {
    pub gen: i64,
    pub basis: i64,
    pub partial: bool,
    pub cp_msg: i64,
    pub cp_chunks: i64,
    pub cp_sha: String,
    pub state_hash: String,
    pub head: Head,
    pub head_msg: i64,
    pub root: Root,
    pub root_msg: i64,
    pub prev_head_msg: i64,
    /// 是否真的 pin 上了 root（失败不阻塞，但状态里必须看得见）。
    pub pinned: bool,
    pub pin_error: Option<String>,
    /// 被解除置顶的旧 root（没有就不发 unpin）。
    pub unpinned: Option<i64>,
}

fn covers_json(covers: &BTreeMap<String, String>) -> String {
    let mut object = serde_json::Map::new();
    for (dev, value) in covers {
        let mut parts = value.splitn(2, ':');
        let seq = parts.next().unwrap_or("0");
        let sha = parts.next().unwrap_or("");
        object.insert(
            dev.clone(),
            serde_json::json!({
                "s": seq.parse::<i64>().unwrap_or(0),
                "h": sha,
            }),
        );
    }
    serde_json::Value::Object(object).to_string()
}

/// 12B-2C：补发上一次“head 成功、root 失败”留下的孤儿 root。
///
/// 返回一句人话（写进 `sync.publish.pending_root_result`），没有待补发的就返回 `None`。
/// 补发失败**不阻塞**本次发布：这次照样发新的 head/root，新的 root 会盖过旧的。
pub fn retry_pending_root(
    channel: &dyn LogChannel,
    conn: &Connection,
    partition: &str,
    now: i64,
) -> Option<String> {
    let text = store::get_setting(conn, PENDING_ROOT_SETTING).ok().flatten()?;
    if text.trim().is_empty() {
        return None;
    }
    let pending: PendingRoot = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(error) => {
            let _ = store::set_setting(conn, PENDING_ROOT_SETTING, "");
            return Some(format!("pending_root 解析失败，已清掉：{error}"));
        }
    };
    if pending.partition != partition {
        return Some(format!(
            "pending_root 属于分区 {}，不是 {}，跳过",
            pending.partition, partition
        ));
    }
    let root = Root {
        partition: pending.partition.clone(),
        epoch: pending.epoch,
        gen: pending.gen,
        head_msg: pending.head_msg,
        head_gen: pending.head_gen,
        updated: now,
    };
    let text = match root.encode() {
        Ok(text) => text,
        Err(error) => return Some(format!("pending_root 编码失败：{error}")),
    };
    let note = match channel.send_segment(text.as_bytes()) {
        Ok(id) => {
            let pinned = channel.pin(id).is_ok();
            let _ = store::set_setting(conn, PENDING_ROOT_SETTING, "");
            format!(
                "补发 pending root msg={id}（head={}，pinned={pinned}）",
                pending.head_msg
            )
        }
        Err(error) => format!("补发 pending root 失败（本次发布会盖过它）：{error}"),
    };
    let _ = store::set_setting(conn, "sync.publish.pending_root_result", &note);
    Some(note)
}

/// 发布 head + root，并把新 root pin 上；旧 root 解 pin（失败不阻塞）。
///
/// 前置条件：`cp` 已经成功发到频道（`publish_checkpoint*` 的返回值）。
///
/// 顺序（任何一步失败都**不会**留下 root → 不存在的 head）：
/// 1. `sync_head.prev` = 上一条 head；
/// 2. 发 head；
/// 3. 发 root（指向刚发成功的 head）；
/// 4. pin root；失败只记 `pin_error`；
/// 5. unpin 旧 pinned root；失败忽略；
/// 6. 写本地 `sync_head` 缓存（只用于诊断/加速，读者不依赖它）。
///
/// `epoch` 由调用方（`SyncBus`）在**拿到租约之后**传入：head/root 都带上它，
/// 读者据此做 fencing（见 [`crate::sync::lease::fence_head`]）。
pub fn publish_root_head(
    channel: &dyn LogChannel,
    conn: &Connection,
    partition: &str,
    dev: &str,
    cp: CheckpointPublish,
    now: i64,
    epoch: i64,
) -> Result<PointersPublish, String> {
    validate_name("partition", partition)?;
    validate_name("dev", dev)?;
    if epoch < 0 {
        return Err(bad(format!("epoch 为负：{epoch}")));
    }
    // 12B-2C：先把上一轮没发出去的 root 补上（失败不阻塞本次发布）
    let _ = retry_pending_root(channel, conn, partition, now);
    let cp_msg = *cp
        .msg_ids
        .last()
        .ok_or_else(|| bad("checkpoint 没有分片消息号"))?;
    if cp.chunks == 0 || cp.msg_ids.len() != cp.chunks {
        return Err(bad(format!(
            "checkpoint 分片数不一致：chunks={} ids={}",
            cp.chunks,
            cp.msg_ids.len()
        )));
    }

    let previous = sync_store::head(conn, partition)
        .map_err(|error| format!("读 head 缓存失败：{error}"))?;
    let prev_head_msg = previous
        .as_ref()
        .and_then(|row| row.msg_id)
        .unwrap_or(0);

    let covers: BTreeMap<String, String> = cp
        .covers
        .iter()
        .map(|(dev, cover)| (dev.clone(), format!("{}:{}", cover.s, cover.h)))
        .collect();
    let head = Head {
        partition: partition.to_string(),
        gen: cp.gen,
        prev: prev_head_msg,
        cp_msg,
        cp_chunks: cp.chunks as i64,
        cp_gen: cp.gen,
        cp_sha: cp.sha.clone(),
        basis: cp.basis,
        epoch,
        dev: dev.to_string(),
        covers,
        state_hash: cp.state_hash.clone(),
        updated: now,
    };
    let head_text = head.encode()?;

    // 旧 root 在发新 root 之前读：失败/不支持都不影响发布。
    let old_pinned = channel.read_pinned().ok().flatten();
    let head_msg = channel
        .send_segment(head_text.as_bytes())
        .map_err(|error| format!("发送 head 失败：{error}"))?;

    let root = Root {
        partition: partition.to_string(),
        epoch,
        gen: cp.gen,
        head_msg,
        head_gen: head.gen,
        updated: now,
    };
    let root_text = root.encode()?;
    /*
     * 12B-2C：root 发送失败要**当场重试**，不能直接把孤儿 head 丢给下一轮。
     *
     * `send_segment` 走的是同一条 MTProto 连接，FLOOD_WAIT / 网络抖动后重试一次
     * 往往就过了。三次都失败才记 `sync.pending_root`，下一次发布会**先补发**这条
     * root（见 `retry_pending_root`），保证 head 链上不留没有 root 的孤儿。
     */
    let mut root_attempts = Vec::new();
    let mut root_msg = None;
    for (attempt, delay_ms) in [(0u32, 0u64), (1, 600), (2, 1_800)] {
        if delay_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }
        match channel.send_segment(root_text.as_bytes()) {
            Ok(id) => {
                root_msg = Some(id);
                if attempt > 0 {
                    root_attempts.push(format!("第 {} 次重试成功", attempt));
                }
                break;
            }
            Err(error) => root_attempts.push(format!("第 {} 次：{error}", attempt + 1)),
        }
    }
    let root_msg = match root_msg {
        Some(id) => id,
        None => {
            // head 已经发出去，但没有任何 root 指向它。读者按 (epoch,gen) 仍能
            // 在尾部发现这条 head，所以链没坏；下次发布会先补发这条 root。
            let pending = PendingRoot {
                partition: partition.to_string(),
                epoch,
                gen: cp.gen,
                head_msg,
                head_gen: head.gen,
                updated: now,
            };
            let _ = store::set_setting(
                conn,
                PENDING_ROOT_SETTING,
                &serde_json::to_string(&pending).unwrap_or_default(),
            );
            return Err(format!(
                "发送 root 失败（head 已发 msg={head_msg}，已记 pending_root，下次发布先补发）：{}",
                root_attempts.join("；")
            ));
        }
    };
    if !root_attempts.is_empty() {
        let _ = store::set_setting(
            conn,
            "sync.publish.last_root_retry",
            &root_attempts.join("；"),
        );
    }
    // 这一代 root 已经发出去：清掉可能残留的 pending_root（属于更早的 head）
    let _ = store::set_setting(conn, PENDING_ROOT_SETTING, "");

    let (pinned, pin_error) = match channel.pin(root_msg) {
        Ok(()) => (true, None),
        Err(error) => (false, Some(error.to_string())),
    };

    let mut unpinned = None;
    if let Some(old) = old_pinned {
        if old.id != root_msg {
            // 旧 root 解 pin 失败不阻塞：新 root 已经在最上面。
            let _ = channel.unpin(old.id);
            unpinned = Some(old.id);
        }
    }

    let row = sync_store::HeadRow {
        partition: partition.to_string(),
        msg_id: Some(head_msg),
        gen: head.gen,
        cp_msg,
        cp_basis: cp.basis,
        epoch,
        dev: Some(dev.to_string()),
        covers: Some(covers_json(&head.covers)),
        state_hash: Some(cp.state_hash.clone()),
        updated_at: now,
    };
    sync_store::set_head(conn, &row).map_err(|error| format!("写 head 缓存失败：{error}"))?;

    Ok(PointersPublish {
        gen: cp.gen,
        basis: cp.basis,
        partial: cp.partial,
        cp_msg,
        cp_chunks: cp.chunks as i64,
        cp_sha: cp.sha,
        state_hash: cp.state_hash,
        head,
        head_msg,
        root,
        root_msg,
        prev_head_msg,
        pinned,
        pin_error,
        unpinned,
    })
}

/// 从频道发现的一条指针链。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovery {
    /// 来自 pin 或尾部的 root（可能没有）。
    pub root: Option<Root>,
    pub root_msg: Option<MsgId>,
    pub head: Head,
    pub head_msg: MsgId,
    /// root 指向的 head 不是选中的 head（root 落后于尾部更新的 head）。
    pub root_stale: bool,
    /// 选中的 head 是否由 root 指向（false = 靠尾部扫描找到的）。
    pub head_from_root: bool,
    /// 所有候选 head `(msg_id, epoch, gen)`，按选择键排序（诊断用）。
    pub candidates: Vec<(MsgId, i64, i64)>,
    pub cp: CheckpointPayload,
    /// cp 最后一片的消息号（和 head.cp_msg 一致）。
    pub cp_msg: MsgId,
    pub cp_chunks: usize,
}

fn pick_head_key(candidate: &(MsgId, i64, i64)) -> (i64, i64, std::cmp::Reverse<MsgId>) {
    // 统一选择键：(epoch, gen) 最大；同键取消息 id 最小。
    (candidate.1, candidate.2, std::cmp::Reverse(candidate.0))
}

fn read_one(channel: &dyn LogChannel, id: MsgId) -> Result<String, String> {
    let batch = channel
        .read_after(id.saturating_sub(1), 1)
        .map_err(|error| format!("读取消息 {id} 失败：{error}"))?;
    match batch.into_iter().find(|message| message.id == id) {
        Some(message) => Ok(message.text),
        None => Err(bad(format!("消息 {id} 不存在（可能被手动删除）"))),
    }
}

fn fetch_checkpoint(
    channel: &dyn LogChannel,
    head: &Head,
) -> Result<(Vec<String>, CheckpointPayload), String> {
    let expected = head.cp_chunks as usize;
    if expected == 0 {
        return Err(bad("head.cp_chunks = 0"));
    }
    let start = (head.cp_msg - head.cp_chunks + 1).max(1);
    let mut after = start - 1;
    let mut bodies: BTreeMap<usize, String> = BTreeMap::new();
    for _ in 0..CP_FETCH_MAX_PAGES {
        if bodies.len() == expected || after >= head.cp_msg {
            break;
        }
        let batch = channel
            .read_after(after, CP_FETCH_PAGE)
            .map_err(|error| format!("读取 cp 分片失败：{error}"))?;
        if batch.is_empty() {
            break;
        }
        let mut advanced = false;
        for message in batch {
            if message.id > head.cp_msg {
                break;
            }
            if message.id > after {
                after = message.id;
                advanced = true;
            }
            if let Some((partition, gen, index, total)) =
                checkpoint_chunk_header(&message.text)
            {
                if partition == head.partition
                    && gen == head.cp_gen
                    && total as i64 == head.cp_chunks
                    && (1..=expected).contains(&index)
                {
                    bodies.entry(index).or_insert(message.text);
                }
            }
            if message.id == head.cp_msg {
                break;
            }
        }
        if !advanced {
            break;
        }
    }
    if bodies.len() != expected {
        return Err(bad(format!(
            "cp 分片不全：head 指向 gen={} 的 {} 片（最后一片 msg={}），频道里只找到 {} 片",
            head.cp_gen,
            expected,
            head.cp_msg,
            bodies.len()
        )));
    }
    let messages: Vec<String> = bodies.into_values().collect();
    let payload = decode_checkpoint(&messages).map_err(|error| bad(format!("cp 解码失败：{error}")))?;
    Ok((messages, payload))
}

fn verify_against_head(head: &Head, payload: &CheckpointPayload) -> Result<(), String> {
    if payload.partition != head.partition {
        return Err(bad(format!(
            "cp 分区不匹配：head={} cp={}",
            head.partition, payload.partition
        )));
    }
    if payload.gen != head.cp_gen {
        return Err(bad(format!(
            "cp_gen 不一致：head={} cp={}",
            head.cp_gen, payload.gen
        )));
    }
    if payload.basis != head.basis {
        return Err(bad(format!(
            "cp basis 不一致：head={} cp={}",
            head.basis, payload.basis
        )));
    }
    if payload.state_hash != head.state_hash {
        return Err(bad(format!(
            "cp state_hash 不一致：head={} cp={}",
            head.state_hash, payload.state_hash
        )));
    }
    let sha = payload_sha(payload)?;
    if !sha.eq_ignore_ascii_case(&head.cp_sha) {
        return Err(bad(format!(
            "cp_sha 校验失败：head={} actual={sha}",
            head.cp_sha
        )));
    }
    Ok(())
}

/// 发现 root/head/cp：pin → root → head → cp，全链路校验。
///
/// 不写数据库（命令层/诊断可以随便调用）。root 缺失时退化为尾部扫描；
/// `root` 指向的 head 被删、cp 缺片、sha/state 不符都返回明确错误。
pub fn read_root_head(
    channel: &dyn LogChannel,
    partition: &str,
) -> Result<Discovery, String> {
    validate_name("partition", partition)?;

    // ① root：优先 pin；pin 不是 w4r（用户 pin 了别的消息）就退化为尾部扫描。
    let mut root: Option<Root> = None;
    let mut root_msg: Option<MsgId> = None;
    match channel.read_pinned() {
        Ok(Some(message)) => {
            if message.text.starts_with(ROOT_PREFIX) {
                let parsed = parse_root(&message.text)?;
                root = parsed;
                root_msg = Some(message.id);
            }
        }
        Ok(None) => {}
        Err(_error) => {
            // pin 能力不支持/网络失败：尾部扫描兜底。真正的“链坏”在下面报。
        }
    }

    // ② 尾部：候选 head（以及 root 缺失时的 root）。
    let tail = channel
        .read_tail(DISCOVERY_TAIL)
        .map_err(|error| format!("读取频道尾部失败：{error}"))?;
    if root.is_none() {
        let mut best: Option<(Root, MsgId)> = None;
        for message in &tail {
            if let Some(candidate) = parse_root(&message.text)? {
                if candidate.partition != partition {
                    continue;
                }
                let replace = match &best {
                    None => true,
                    Some((current, current_msg)) => {
                        (candidate.epoch, candidate.gen, std::cmp::Reverse(message.id))
                            > (current.epoch, current.gen, std::cmp::Reverse(*current_msg))
                    }
                };
                if replace {
                    best = Some((candidate, message.id));
                }
            }
        }
        if let Some((candidate, id)) = best {
            root = Some(candidate);
            root_msg = Some(id);
        }
    }

    let mut candidates: Vec<(MsgId, i64, i64)> = Vec::new();
    // 阶段 13B：同一 epoch 出现两个 dev = 两个发布者都写成功了 → 冲突，拒绝。
    let mut devs_by_epoch: BTreeMap<i64, std::collections::BTreeSet<String>> = BTreeMap::new();
    if let Some(root) = &root {
        if root.partition != partition {
            return Err(bad(format!(
                "root 分区不匹配：root={} 期望={partition}",
                root.partition
            )));
        }
        candidates.push((root.head_msg, root.epoch, root.head_gen));
    }
    for message in &tail {
        if let Some(head) = parse_head(&message.text)? {
            if head.partition != partition {
                continue;
            }
            devs_by_epoch
                .entry(head.epoch)
                .or_default()
                .insert(head.dev.clone());
            candidates.push((message.id, head.epoch, head.gen));
        }
    }
    if let Some((epoch, devs)) = devs_by_epoch
        .iter()
        .find(|(_, devs)| devs.len() > 1)
    {
        let devs: Vec<&str> = devs.iter().map(String::as_str).collect();
        return Err(bad(format!(
            "epoch 冲突：epoch={epoch} 同时出现 {} 个发布者（{}）；拒绝应用（租约/fencing 未生效，先查 sync.lease）",
            devs.len(),
            devs.join(" / ")
        )));
    }
    candidates.sort_by_key(pick_head_key);
    candidates.dedup_by_key(|candidate| candidate.0);
    let Some(chosen) = candidates.last().copied() else {
        return Err(bad(format!(
            "找不到分区 {partition} 的 head（频道尾部 {DISCOVERY_TAIL} 条里没有 w4h）"
        )));
    };
    let head_msg = chosen.0;
    let head_from_root = root.as_ref().map(|root| root.head_msg) == Some(head_msg);

    // ③ head 正文。
    let head_text = read_one(channel, head_msg)?;
    let head = parse_head(&head_text)?
        .ok_or_else(|| bad(format!("消息 {head_msg} 不是 w4h")))?;
    if head.partition != partition {
        return Err(bad(format!(
            "head 分区不匹配：head={} 期望={partition}",
            head.partition
        )));
    }

    // ④ cp 分片 + 全链路校验。
    let (messages, payload) = fetch_checkpoint(channel, &head)?;
    verify_against_head(&head, &payload)?;

    let root_stale = root
        .as_ref()
        .map(|root| root.head_msg != head_msg)
        .unwrap_or(false);
    let cp_msg = head.cp_msg;
    let cp_chunks = messages.len();

    Ok(Discovery {
        root,
        root_msg,
        head,
        head_msg,
        root_stale,
        head_from_root,
        candidates,
        cp: payload,
        cp_msg,
        cp_chunks,
    })
}

/// 空库/新设备：root → head → cp，应用后返回；增量由调用方接着 `sync_all`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootBootstrap {
    pub discovery: Discovery,
    pub applied: CheckpointApply,
}

/// 发现 + **epoch fence**（阶段 13B）：拒绝 epoch 倒退和「同一 epoch 两个 dev」。
///
/// `local_epoch` / `local_dev` 来自本地 `sync_head`（本机上一次发布的 epoch）。
/// 本机从没发布过（0 / None）时只做基本校验 —— 新设备第一次 bootstrap 不该被挡。
pub fn read_root_head_fenced(
    channel: &dyn LogChannel,
    partition: &str,
    local_epoch: i64,
    local_dev: Option<&str>,
) -> Result<Discovery, String> {
    let discovery = read_root_head(channel, partition)?;
    crate::sync::lease::fence_head(
        local_epoch,
        local_dev,
        discovery.head.epoch,
        &discovery.head.dev,
    )?;
    Ok(discovery)
}

/// 只靠 root/head/cp 建库（不读 v3、不扫全频道）。
///
/// 应用 cp 后 `scan_msg = cp.basis`，之后的增量由 `SyncBus::sync_all` 从 basis
/// 往后读（不是从 cp 消息号往后，也不是全频道扫描）。
///
/// 阶段 13B：按本地 `sync_head` 做 epoch fence —— 频道里出现更低的 epoch 或同
/// 一 epoch 的另一个发布者时**拒绝 bootstrap**，不静默回退到旧世界。
pub fn bootstrap_from_root(
    channel: &dyn LogChannel,
    conn: &Connection,
    partition: &str,
) -> Result<RootBootstrap, String> {
    let local = sync_store::head(conn, partition).map_err(|error| format!("读本地 head 失败：{error}"))?;
    let local_epoch = local.as_ref().map(|row| row.epoch).unwrap_or(0);
    let local_dev = local.as_ref().and_then(|row| row.dev.clone());
    let discovery =
        read_root_head_fenced(channel, partition, local_epoch, local_dev.as_deref())?;
    let applied = apply_checkpoint(conn, &discovery.cp, discovery.cp_msg).map_err(|error| {
        let reason = match error {
            CheckpointError::NeedsFlush { pending } => format!(
                "还有 {pending} 条未发 op：先 sync_flush 再 bootstrap"
            ),
            CheckpointError::Rejected(reason) => reason,
        };
        format!("应用 root/head/cp 失败：{reason}")
    })?;
    Ok(RootBootstrap {
        discovery,
        applied,
    })
}

/// 诊断用：读本地缓存的 head（`sync_head`），不发网络请求。
pub fn local_head(conn: &Connection, partition: &str) -> Result<Option<sync_store::HeadRow>, String> {
    sync_store::head(conn, partition).map_err(|error| error.to_string())
}

/// 诊断用：把一份 payload 的 sha 取出来（与 head.cp_sha 对齐）。
pub fn checkpoint_payload_sha(payload: &CheckpointPayload) -> Result<String, String> {
    payload_sha(payload)
}

/// 首版发布会话：v3 base → partial cp → head → root。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootstrapV3Pointers {
    pub stats: BootstrapStats,
    pub pointers: PointersPublish,
}

/// 新库/迁移：从 v3 导入 base，发布 partial cp，再发 head/root 并 pin。
///
/// 这是 12A 的 `bootstrap_and_publish` + 12B-2A 的指针链；**只读 v3**，
/// 不写 v3 表、不产生 v4 用户 op。
pub fn bootstrap_from_v3_with_pointers(
    channel: &dyn LogChannel,
    conn: &Connection,
    partition: &str,
    dev: &str,
    now: i64,
) -> Result<BootstrapV3Pointers, String> {
    let stats = bootstrap_from_v3(conn, partition, dev, now)?;
    let cp = publish_partial_checkpoint(channel, conn, partition)?;
    // 阶段 13B：bootstrap 发布也要走租约（epoch 从租约来，而不是本地 head）。
    let lease = crate::sync::lease::acquire(
        channel,
        partition,
        dev,
        now,
        crate::sync::lease::LeaseOptions::default(),
        crate::sync::lease::cached_lease(conn, partition)
            .as_ref()
            .map(|cached| &cached.lease),
    )
    .map_err(|error| format!("bootstrap 获取发布租约失败：{error}"))?;
    let _ = crate::sync::lease::store_cached_lease(conn, partition, &lease.lease, lease.msg_id, now);
    let pointers = publish_root_head(channel, conn, partition, dev, cp, now, lease.lease.epoch)?;
    Ok(BootstrapV3Pointers { stats, pointers })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::checkpoint::{
        build_partial_checkpoint, encode_checkpoint, publish_partial_checkpoint,
    };
    use crate::sync::memory::{MemoryChannel, MemoryConfig};
    use crate::sync::projection;
    use crate::sync::ports::LogChannel;
    use crate::sync::bus::OpEnvelope;

    fn db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().expect("临时目录");
        let conn = crate::store::open_db(&dir.path().join("wenman.db")).expect("开库");
        (dir, conn)
    }

    fn seed_title(conn: &Connection, key: &str, title: &str, order: u64) {
        let tx = conn.unchecked_transaction().expect("事务");
        projection::apply(
            &tx,
            order,
            &OpEnvelope {
                dev: "dev-a".to_string(),
                seq: 1,
                idx: 0,
                op: "title".to_string(),
                entity: "video".to_string(),
                key: key.to_string(),
                field: Some("title".to_string()),
                value: serde_json::to_string(title).expect("json"),
                authored_at: 1,
            },
        )
        .expect("apply");
        tx.commit().expect("提交");
    }

    fn publish_full(
        channel: &MemoryChannel,
        conn: &Connection,
        now: i64,
    ) -> PointersPublish {
        let cp = publish_partial_checkpoint(channel, conn, "video").expect("cp");
        publish_root_head(channel, conn, "video", "dev-a", cp, now, 1).expect("head/root")
    }

    #[test]
    fn publish_order_is_cp_then_head_then_root_then_pin() {
        let (_dir, conn) = db();
        seed_title(&conn, "doc#1", "标题", 10);
        let channel = MemoryChannel::new(MemoryConfig::default());
        let published = publish_full(&channel, &conn, 100);

        assert!(published.cp_chunks >= 1, "cp 至少一片");
        assert!(
            published.cp_msg < published.head_msg && published.head_msg < published.root_msg,
            "顺序必须是 cp → head → root"
        );
        assert_eq!(published.head.prev, 0, "第一条 head 的 prev=0");
        assert_eq!(published.root.head_msg, published.head_msg);
        assert_eq!(published.head.cp_msg, published.cp_msg);
        assert_eq!(published.head.cp_sha, published.cp_sha);
        assert_eq!(published.head.state_hash, published.state_hash);
        assert!(published.pinned, "root 必须 pin 上：{:?}", published.pin_error);

        let pinned = channel.read_pinned().expect("读 pin").expect("有 pin");
        assert_eq!(pinned.id, published.root_msg, "pinned 必须是新 root");

        // 第二次发布：head.gen +1、prev 指向旧 head、旧 root 被解 pin
        seed_title(&conn, "doc#1", "标题2", 20);
        let second = publish_full(&channel, &conn, 200);
        assert_eq!(second.head.gen, published.head.gen + 1);
        assert_eq!(second.head.prev, published.head_msg);
        assert_eq!(second.unpinned, Some(published.root_msg));
        assert_eq!(
            channel.read_pinned().expect("读 pin").expect("有 pin").id,
            second.root_msg
        );
    }

    #[test]
    fn root_pointing_to_an_older_head_loses_to_the_newer_head() {
        let (_dir, conn) = db();
        seed_title(&conn, "doc#1", "v1", 10);
        let channel = MemoryChannel::new(MemoryConfig::default());
        let first = publish_full(&channel, &conn, 100);
        seed_title(&conn, "doc#1", "v2", 20);
        let second = publish_full(&channel, &conn, 200);

        // 模拟“root 发失败/落后”：把旧 root 重新 pin 回去（尾部仍有新 head）。
        channel.pin(first.root_msg).expect("pin 旧 root");
        let discovery = read_root_head(&channel, "video").expect("发现");
        assert_eq!(
            discovery.head_msg, second.head_msg,
            "统一选择键必须选 (epoch,gen) 更新的 head"
        );
        assert!(discovery.root_stale, "root 指向旧 head 必须被标出来");
        assert_eq!(discovery.root_msg, Some(first.root_msg));
        assert!(!discovery.head_from_root);
    }

    #[test]
    fn head_pointing_to_a_missing_cp_chunk_is_a_clear_error() {
        let (_dir, conn) = db();
        seed_title(&conn, "doc#1", "标题", 10);
        let channel = MemoryChannel::new(MemoryConfig::default());
        let published = publish_full(&channel, &conn, 100);
        // 删掉最后一片 cp
        channel.delete(published.cp_msg).expect("删 cp");
        let error = read_root_head(&channel, "video").expect_err("坏链必须报错");
        assert!(
            error.contains("cp 分片不全") || error.contains("消息") || error.contains("cp 解码"),
            "错误要能定位：{error}"
        );
    }

    #[test]
    fn head_message_deleted_is_a_clear_error() {
        let (_dir, conn) = db();
        seed_title(&conn, "doc#1", "标题", 10);
        let channel = MemoryChannel::new(MemoryConfig::default());
        let published = publish_full(&channel, &conn, 100);
        channel.delete(published.head_msg).expect("删 head");
        let error = read_root_head(&channel, "video").expect_err("坏链必须报错");
        assert!(
            error.contains("head") || error.contains("不存在"),
            "错误要能定位：{error}"
        );
    }

    #[test]
    fn cp_sha_mismatch_is_rejected_before_apply() {
        let (_dir, conn) = db();
        seed_title(&conn, "doc#1", "标题", 10);
        let channel = MemoryChannel::new(MemoryConfig::default());
        // 只发 cp，不发真 head：手工造一条 cp_sha 错的 head。
        let payload = build_partial_checkpoint(&conn, "video", 1).expect("cp");
        let messages = encode_checkpoint(&payload).expect("encode");
        let mut cp_msg = 0;
        for message in &messages {
            cp_msg = channel.send_segment(message.as_bytes()).expect("发 cp 片");
        }
        let head = Head {
            partition: "video".to_string(),
            gen: 1,
            prev: 0,
            cp_msg,
            cp_chunks: messages.len() as i64,
            cp_gen: 1,
            cp_sha: "0000000000000000".to_string(),
            basis: payload.basis,
            epoch: 0,
            dev: "dev-a".to_string(),
            covers: BTreeMap::new(),
            state_hash: payload.state_hash.clone(),
            updated: 1,
        };
        let head_msg = channel
            .send_segment(head.encode().expect("head").as_bytes())
            .expect("发 head");
        let root = Root {
            partition: "video".to_string(),
            epoch: 0,
            gen: 1,
            head_msg,
            head_gen: 1,
            updated: 1,
        };
        let root_msg = channel
            .send_segment(root.encode().expect("root").as_bytes())
            .expect("发 root");
        channel.pin(root_msg).expect("pin");

        let error = read_root_head(&channel, "video").expect_err("sha 不符必须报错");
        assert!(error.contains("cp_sha"), "错误要能定位：{error}");
    }

    #[test]
    fn discovery_works_without_pin_by_scanning_the_tail() {
        let (_dir, conn) = db();
        seed_title(&conn, "doc#1", "标题", 10);
        let channel = MemoryChannel::new(MemoryConfig::default());
        let published = publish_full(&channel, &conn, 100);
        // pin 被用户换成了别的消息（或 pin 不支持）
        channel.pin(published.cp_msg).expect("pin 别的消息");
        let discovery = read_root_head(&channel, "video").expect("尾部发现");
        assert_eq!(discovery.head_msg, published.head_msg);
        assert_eq!(
            discovery.root_msg,
            Some(published.root_msg),
            "pin 被占时仍要从尾部找到 root"
        );
        assert_eq!(discovery.root.as_ref().map(|root| root.head_msg), Some(published.head_msg));
        assert!(
            discovery.head_from_root,
            "root 是从尾部找到的，但 head 仍由它指向"
        );
    }

    #[test]
    fn new_database_bootstraps_from_root_and_keeps_basis() {
        let (_dir, conn_a) = db();
        seed_title(&conn_a, "doc#1", "标题", 10);
        let channel = MemoryChannel::new(MemoryConfig::default());
        let published = publish_full(&channel, &conn_a, 100);
        let hash_a = projection::state_hash(&conn_a).expect("A hash");

        let (_dir_b, conn_b) = db();
        let bootstrap = bootstrap_from_root(&channel, &conn_b, "video").expect("bootstrap");
        assert_eq!(bootstrap.applied.gen, published.gen);
        assert_eq!(
            projection::state_hash(&conn_b).expect("B hash"),
            hash_a,
            "只靠 root/head/cp 必须得到同一投影"
        );
        let state = crate::sync_store::partition_state(&conn_b, "video")
            .expect("state")
            .expect("有 state");
        assert_eq!(state.scan_msg, published.basis, "增量从 basis 往后读");
        assert_eq!(state.cp_msg, published.cp_msg);
    }

    // ── 12B-2C：root 失败重试 ─────────────────────────────────────────

    /// 只让 `w4r` 发送失败的包装通道（其它全部转发给 MemoryChannel）。
    struct FlakyChannel {
        inner: MemoryChannel,
        fail_root: std::sync::atomic::AtomicBool,
    }

    impl FlakyChannel {
        fn new() -> Self {
            Self {
                inner: MemoryChannel::new(MemoryConfig::default()),
                fail_root: std::sync::atomic::AtomicBool::new(false),
            }
        }
        fn set_fail_root(&self, value: bool) {
            self.fail_root
                .store(value, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl LogChannel for FlakyChannel {
        fn send_segment(
            &self,
            bytes: &[u8],
        ) -> Result<MsgId, crate::sync::ports::TransportError> {
            let text = std::str::from_utf8(bytes).unwrap_or("");
            if text.starts_with(ROOT_PREFIX)
                && self
                    .fail_root
                    .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(crate::sync::ports::TransportError::Rejected(
                    "injected root failure".to_string(),
                ));
            }
            self.inner.send_segment(bytes)
        }
        fn read_after(
            &self,
            after: MsgId,
            limit: usize,
        ) -> Result<Vec<crate::sync::ports::RawMsg>, crate::sync::ports::TransportError> {
            self.inner.read_after(after, limit)
        }
        fn read_tail(
            &self,
            limit: usize,
        ) -> Result<Vec<crate::sync::ports::RawMsg>, crate::sync::ports::TransportError> {
            self.inner.read_tail(limit)
        }
        fn delete(
            &self,
            id: MsgId,
        ) -> Result<(), crate::sync::ports::TransportError> {
            self.inner.delete(id)
        }
        fn pin(&self, id: MsgId) -> Result<(), crate::sync::ports::TransportError> {
            self.inner.pin(id)
        }
        fn unpin(&self, id: MsgId) -> Result<(), crate::sync::ports::TransportError> {
            self.inner.unpin(id)
        }
        fn read_pinned(
            &self,
        ) -> Result<Option<crate::sync::ports::RawMsg>, crate::sync::ports::TransportError> {
            self.inner.read_pinned()
        }
    }

    #[test]
    fn root_failure_is_recorded_and_retried_on_the_next_publish() {
        let (_dir, conn) = db();
        seed_title(&conn, "doc#1", "标题", 10);
        let channel = FlakyChannel::new();
        channel.set_fail_root(true);

        let cp = publish_partial_checkpoint(&channel, &conn, "video").expect("cp");
        let error = publish_root_head(&channel, &conn, "video", "dev-a", cp, 100, 1)
            .expect_err("root 发不出去必须报错");
        assert!(error.contains("pending_root"), "错误要提示可补发：{error}");

        let pending_text = store::get_setting(&conn, PENDING_ROOT_SETTING)
            .expect("读设置")
            .expect("有 pending_root");
        let pending: PendingRoot = serde_json::from_str(&pending_text).expect("pending json");
        assert!(pending.head_msg > 0);

        // 上一次：head 发出去了，但没有 root 指向它（尾部只有 head）
        let tail = channel.read_tail(50).expect("tail");
        assert!(
            tail.iter().any(|message| message.text.starts_with(HEAD_PREFIX)),
            "head 已发"
        );
        assert!(
            !tail.iter().any(|message| message.text.starts_with(ROOT_PREFIX)
                && message.text.split('|').nth(5) == Some(&pending.head_msg.to_string())),
            "上一条 root 没发出去"
        );

        // 恢复后下一次发布：先补发 pending root，再发新 head/root
        channel.set_fail_root(false);
        let cp = publish_partial_checkpoint(&channel, &conn, "video").expect("cp");
        let second = publish_root_head(&channel, &conn, "video", "dev-a", cp, 200, 1)
            .expect("第二次发布");
        let note = store::get_setting(&conn, "sync.publish.pending_root_result")
            .expect("读设置")
            .unwrap_or_default();
        assert!(note.contains("补发 pending root"), "补发结果要落日志：{note}");
        assert!(
            store::get_setting(&conn, PENDING_ROOT_SETTING)
                .expect("读设置")
                .unwrap_or_default()
                .trim()
                .is_empty(),
            "补发成功后 pending_root 必须清空"
        );

        // 尾部现在有指向“孤儿 head”的 root
        let tail = channel.read_tail(80).expect("tail");
        let orphan_root = tail
            .iter()
            .filter(|message| message.text.starts_with(ROOT_PREFIX))
            .find(|message| message.text.split('|').nth(5) == Some(&pending.head_msg.to_string()));
        assert!(orphan_root.is_some(), "孤儿 head 必须有一条补发的 root");
        assert!(second.root_msg > pending.head_msg, "新 root 仍然在更后面");
    }
}
