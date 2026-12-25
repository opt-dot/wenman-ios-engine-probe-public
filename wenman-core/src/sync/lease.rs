//! 阶段 13B（P3-A）：单发布者租约 + epoch fencing（`w4l`）。
//!
//! ## 为什么要有它
//!
//! 12B 系列的纪律是「只让 A 发布」（`sync.publish_root_head=1`），那是**脚本纪律**，
//! 不是协议保证。P3 允许多设备都能发布之后，两台同时写 cp/head/root 会：
//!
//! 1. 两条 head 抢同一个 `prev`，root 指向其中一条，另一条变孤儿；
//! 2. `gen` 可能相同 → 读者按 `(epoch, gen)` 选，选到的 cp 和 root 可能不是一代；
//! 3. 旧 holder 的 root 覆盖新 holder 的 root（pin 是最后写的赢）。
//!
//! 这里做一个**最小可用**的单写者协议：频道里追加 `w4l` 租约消息，只有当前
//! holder 能发布 cp/head/root；holder 过期后其它设备可以接管，`epoch+1`。
//! head/root 都带 `epoch`，读者看到 epoch 倒退或同一 epoch 两个 dev 就**拒绝**。
//!
//! 不做 Raft、不做多数派、不做持久选主 —— 设计 §6.8 明确「最坏是多做一次
//! checkpoint，不会丢数据」，因为真正防错的是 `epoch` fencing，不是租约本身。
//!
//! ## 格式
//!
//! ```text
//! w4l|1|partition|epoch|dev|expires_at|prev_msg|updated
//! ```
//!
//! - `epoch`：第几代发布者，从 1 开始；每次**接管** +1，续租保持不变；
//! - `expires_at`：unix 毫秒；过了这个点别人可以抢；
//! - `prev_msg`：上一条生效租约的消息号（0 = 第一条），链式诊断用。
//!
//! ## 一条消息为什么够
//!
//! 租约只追加、不 edit（设计 §6.8 说不要每 30~60 秒新增消息；这里的取舍是
//! **每次发布才续租一次**，发布本来就有 25s 节流，实际频率远低于 30 秒/条）。
//! 频道里会留一串 `w4l`，读者只取「(epoch, dev) 最大、同键取消息号最小」的那条。

use std::time::Duration;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::store;
use crate::sync::ports::{LogChannel, MsgId};

/// 租约消息前缀。
pub const LEASE_PREFIX: &str = "w4l|";
/// 租约格式版本；不认识就报错，不「尽力解析」。
pub const LEASE_VERSION: i64 = 1;
/// 扫尾部多少条找租约（真实 Telegram 适配器上限 100，同 `DISCOVERY_TAIL`）。
pub const LEASE_TAIL_SCAN: usize = 200;
/// 租约有效期默认 180 秒（任务书建议 120~300）。
pub const LEASE_TTL_MS_DEFAULT: i64 = 180_000;
/// 发完租约后等多久再复读（设计 §6.8 的「等 2s 复读看板」）。
pub const LEASE_SETTLE_MS_DEFAULT: i64 = 2_000;
/// 本地租约缓存的设置键前缀（`sync.lease.video`）。
pub const LEASE_SETTING_PREFIX: &str = "sync.lease.";

/// 租约消息上限（一条指针消息，不该超过 root 的量级）。
pub const MAX_LEASE_CHARS: usize = 256;

fn bad(reason: impl Into<String>) -> String {
    format!("租约错误：{}", reason.into())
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

/// 一条 `w4l`：谁在第几代、到什么时候为止可以发 cp/head/root。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub partition: String,
    pub epoch: i64,
    pub dev: String,
    /// unix 毫秒；`now < expires_at` 时别人不能抢。
    pub expires_at: i64,
    /// 上一条生效租约的消息号（0 = 第一条）。
    pub prev_msg: MsgId,
    pub updated: i64,
}

impl Lease {
    pub fn encode(&self) -> Result<String, String> {
        self.validate()?;
        let text = format!(
            "{LEASE_PREFIX}{LEASE_VERSION}|{}|{}|{}|{}|{}|{}",
            self.partition,
            self.epoch,
            self.dev,
            self.expires_at,
            self.prev_msg,
            self.updated
        );
        if text.chars().count() > MAX_LEASE_CHARS {
            return Err(bad(format!(
                "租约超过 {MAX_LEASE_CHARS} 字符（{} 个字符）",
                text.chars().count()
            )));
        }
        Ok(text)
    }

    fn validate(&self) -> Result<(), String> {
        validate_name("lease.partition", &self.partition)?;
        validate_name("lease.dev", &self.dev)?;
        if self.epoch < 1 {
            return Err(bad(format!("lease.epoch 非法：{}（从 1 开始）", self.epoch)));
        }
        if self.expires_at <= 0 {
            return Err(bad(format!("lease.expires_at 非法：{}", self.expires_at)));
        }
        if self.prev_msg < 0 {
            return Err(bad(format!("lease.prev_msg 为负：{}", self.prev_msg)));
        }
        Ok(())
    }

    /// 是否已经过期（`now_ms >= expires_at` 即视为可被接管）。
    pub fn is_expired(&self, now_ms: i64) -> bool {
        now_ms >= self.expires_at
    }

    pub fn remaining_ms(&self, now_ms: i64) -> i64 {
        (self.expires_at - now_ms).max(0)
    }
}

/// 解析 `w4l`。前缀不对返回 `Ok(None)`；`w4l|` 开头但字段不合法返回 `Err`
/// （**不能静默**当普通消息跳过）。
pub fn parse_lease(text: &str) -> Result<Option<Lease>, String> {
    if !text.starts_with(LEASE_PREFIX) {
        return Ok(None);
    }
    if text.chars().count() > MAX_LEASE_CHARS {
        return Err(bad(format!("租约超过 {MAX_LEASE_CHARS} 字符")));
    }
    let fields: Vec<&str> = text.split('|').collect();
    // 前缀 + 7 个字段 = 8 段（前缀自己算第 1 段）。
    if fields.len() != 8 {
        return Err(bad(format!(
            "租约字段数不对：{}（期望 8）",
            fields.len()
        )));
    }
    if fields[0] != "w4l" {
        return Err(bad("租约前缀不是 w4l|"));
    }
    let version = parse_i64("lease.version", fields[1])?;
    if version != LEASE_VERSION {
        return Err(bad(format!("不支持的租约版本：{version}")));
    }
    let lease = Lease {
        partition: fields[2].to_string(),
        epoch: parse_i64("lease.epoch", fields[3])?,
        dev: fields[4].to_string(),
        expires_at: parse_i64("lease.expires_at", fields[5])?,
        prev_msg: parse_i64("lease.prev_msg", fields[6])?,
        updated: parse_i64("lease.updated", fields[7])?,
    };
    lease.validate()?;
    Ok(Some(lease))
}

/// 租约的裁决键：(epoch, dev) 最大者胜；同键取**消息号最小**（先到者胜）。
///
/// 为什么同键取小：同一设备重发一条同 epoch 的租约（续租失败后重试）时，
/// 保留最早那条作为「它什么时候开始持有」的证据，`prev_msg` 链不会自指。
pub fn lease_beats(candidate: &Lease, candidate_msg: MsgId, current: &Lease, current_msg: MsgId) -> bool {
    if candidate.epoch != current.epoch {
        return candidate.epoch > current.epoch;
    }
    if candidate.dev != current.dev {
        return candidate.dev > current.dev;
    }
    candidate_msg < current_msg
}

/// 频道的可写操作参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseOptions {
    /// 租约有效期（毫秒）。
    pub ttl_ms: i64,
    /// 发完租约后等多久再复读（0 = 立刻复读，Memory 测试用）。
    pub settle_ms: i64,
}

impl Default for LeaseOptions {
    fn default() -> Self {
        Self {
            ttl_ms: LEASE_TTL_MS_DEFAULT,
            settle_ms: LEASE_SETTLE_MS_DEFAULT,
        }
    }
}

impl LeaseOptions {
    /// 测试用：不在两次发送之间 sleep（靠显式 settle 的用例自己设）。
    pub fn for_tests() -> Self {
        Self {
            ttl_ms: LEASE_TTL_MS_DEFAULT,
            settle_ms: 0,
        }
    }

    fn ttl(&self) -> i64 {
        self.ttl_ms.clamp(1_000, 3_600_000)
    }

    fn settle(&self) -> Duration {
        Duration::from_millis(self.settle_ms.clamp(0, 60_000) as u64)
    }
}

/// 一次「确保自己可以发布」的结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseView {
    pub lease: Lease,
    pub msg_id: MsgId,
    /// 自己是 holder 且未过期 → 续租（epoch 不变）。
    pub renewed: bool,
    /// 前任过期/不存在 → 接管（epoch = 前任 + 1）。
    pub took_over: bool,
    /// 前任的 epoch / dev（没有前任时 epoch=0、dev=None）。
    pub previous_epoch: i64,
    pub previous_dev: Option<String>,
    /// 复读时看到的同 epoch 竞争者个数（应当 ≤0；>0 说明 settle 窗口不够）。
    pub competitors: usize,
}

/// 读频道尾部所有租约（按消息号升序）。坏消息返回 `Err`，不静默。
pub fn read_leases(
    channel: &dyn LogChannel,
    partition: &str,
) -> Result<Vec<(Lease, MsgId)>, String> {
    let tail = channel
        .read_tail(LEASE_TAIL_SCAN)
        .map_err(|error| format!("读取租约失败：{error}"))?;
    let mut out: Vec<(Lease, MsgId)> = Vec::new();
    for message in tail {
        if !message.text.starts_with(LEASE_PREFIX) {
            continue;
        }
        let lease = parse_lease(&message.text)?.ok_or_else(|| {
            bad(format!("消息 {} 以 w4l| 开头但解析不出租约", message.id))
        })?;
        if lease.partition != partition {
            continue;
        }
        out.push((lease, message.id));
    }
    Ok(out)
}

/// 当前生效的租约（`(epoch, dev)` 最大、同键消息号最小）。
pub fn read_lease(
    channel: &dyn LogChannel,
    partition: &str,
) -> Result<Option<(Lease, MsgId)>, String> {
    let leases = read_leases(channel, partition)?;
    let mut best: Option<(Lease, MsgId)> = None;
    for (lease, msg_id) in leases {
        let replace = match &best {
            None => true,
            Some((current, current_msg)) => lease_beats(&lease, msg_id, current, *current_msg),
        };
        if replace {
            best = Some((lease, msg_id));
        }
    }
    Ok(best)
}

/// 接管时用的 epoch：现有最大 epoch + 1（没有租约 = 1）。
pub fn next_epoch(current: Option<&Lease>) -> i64 {
    current.map(|lease| lease.epoch + 1).unwrap_or(1)
}

/// 本地缓存的租约（`sync.lease.<partition>` 的 JSON）。
///
/// 为什么缓存：`status` 要能显示 epoch/holder/剩余时间，但不能每次 status 都
/// 打一次频道（控制面会被网络拖住）。缓存只作**诊断**，判断能不能发布仍然以
/// 频道里的租约为准。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedLease {
    pub lease: Lease,
    pub msg_id: MsgId,
    pub cached_at: i64,
}

pub fn lease_setting_key(partition: &str) -> String {
    format!("{LEASE_SETTING_PREFIX}{partition}")
}

pub fn cached_lease(conn: &Connection, partition: &str) -> Option<CachedLease> {
    let text = store::get_setting(conn, &lease_setting_key(partition))
        .ok()
        .flatten()?;
    if text.trim().is_empty() {
        return None;
    }
    serde_json::from_str(&text).ok()
}

pub fn store_cached_lease(
    conn: &Connection,
    partition: &str,
    lease: &Lease,
    msg_id: MsgId,
    now_ms: i64,
) -> Result<(), String> {
    let cached = CachedLease {
        lease: lease.clone(),
        msg_id,
        cached_at: now_ms,
    };
    let text = serde_json::to_string(&cached).map_err(|error| format!("序列化租约失败：{error}"))?;
    store::set_setting(conn, &lease_setting_key(partition), &text)
        .map_err(|error| format!("写租约缓存失败：{error}"))
}

/// 发布前「确保自己是唯一发布者」。
///
/// 顺序（任务书 §4.2）：
/// 1. 读当前租约（坏格式直接报错，不静默）；
/// 2. 未过期且 dev 不是自己 → **拒绝发布**；
/// 3. 过期或没有 → 抢租，`epoch+1`，发新租约；
/// 4. 发完等 settle 复读，确认自己仍是 `(epoch, dev)` 最大者；
/// 5. 返回 epoch 给 head/root 用。
///
/// `cached` 是本机上一次成功拿到的租约：如果它说「我是 epoch E 的 holder」，
/// 但频道里最高 epoch < E，说明那条租约消息被删了/没写进去 —— 这时**拒绝发布**
/// 并提示重新获取，而不是拿一个没有证据的 epoch 继续写。
pub fn acquire(
    channel: &dyn LogChannel,
    partition: &str,
    dev: &str,
    now_ms: i64,
    options: LeaseOptions,
    cached: Option<&Lease>,
) -> Result<LeaseView, String> {
    validate_name("lease.partition", partition)?;
    validate_name("lease.dev", dev)?;

    let leases = read_leases(channel, partition)?;
    let mut current: Option<(Lease, MsgId)> = None;
    for (lease, msg_id) in &leases {
        let replace = match &current {
            None => true,
            Some((best, best_msg)) => lease_beats(lease, *msg_id, best, *best_msg),
        };
        if replace {
            current = Some((lease.clone(), *msg_id));
        }
    }

    // ① 本地有租约但频道里看不到（更低 epoch）：消息丢失，拒绝。
    // VSYNC-07：租约消息可能滑出尾部窗口。未过期时仍按“丢失”拒绝；
    // 已过期则允许接管，并把 epoch 抬到 cached.epoch + 1（保持单调，不回到 1）。
    if let Some(cached) = cached {
        let visible_epoch = current.as_ref().map(|(lease, _)| lease.epoch).unwrap_or(0);
        if cached.dev == dev && cached.epoch > visible_epoch {
            if !cached.is_expired(now_ms) {
                return Err(bad(format!(
                    "租约消息丢失：本地 epoch={} dev={dev}，频道里最高只有 epoch={visible_epoch}；拒绝发布（先重新获取租约）",
                    cached.epoch
                )));
            }
            current = Some((cached.clone(), 0));
        }
    }

    // ② 决定 epoch / 动作。
    let (epoch, renewed, took_over, previous_epoch, previous_dev) = match &current {
        Some((lease, _)) if lease.dev == dev && !lease.is_expired(now_ms) => {
            (lease.epoch, true, false, lease.epoch, Some(lease.dev.clone()))
        }
        Some((lease, _)) if !lease.is_expired(now_ms) => {
            return Err(bad(format!(
                "租约被其它设备持有：dev={} epoch={} 还剩 {}ms；拒绝发布（同一时刻只允许一个发布者写 cp/head/root）",
                lease.dev,
                lease.epoch,
                lease.remaining_ms(now_ms)
            )));
        }
        Some((lease, _)) => (
            lease.epoch + 1,
            false,
            true,
            lease.epoch,
            Some(lease.dev.clone()),
        ),
        None => (1, false, true, 0, None),
    };

    let previous_msg = current.as_ref().map(|(_, msg_id)| *msg_id).unwrap_or(0);
    let lease = Lease {
        partition: partition.to_string(),
        epoch,
        dev: dev.to_string(),
        expires_at: now_ms + options.ttl(),
        prev_msg: previous_msg,
        updated: now_ms,
    };
    let text = lease.encode()?;
    let msg_id = channel
        .send_segment(text.as_bytes())
        .map_err(|error| format!("发送租约失败：{error}"))?;

    // ③ settle：等竞争者的租约也落到频道里，再复读裁决。
    let settle = options.settle();
    if !settle.is_zero() {
        std::thread::sleep(settle);
    }
    let after = read_leases(channel, partition)?;
    let mut competitors = 0usize;
    for (other, other_msg) in &after {
        if other.epoch == lease.epoch && other.dev != lease.dev {
            competitors += 1;
            if other.dev > lease.dev {
                return Err(bad(format!(
                    "接管失败：epoch={} 已被 dev={}（消息 {}）占用；本机 dev={dev} 让位，本次不发布",
                    other.epoch, other.dev, other_msg
                )));
            }
        }
        if other.epoch > lease.epoch {
            return Err(bad(format!(
                "接管失败：复读时看到更高的 epoch={}（dev={}）；本次不发布",
                other.epoch, other.dev
            )));
        }
    }

    Ok(LeaseView {
        lease,
        msg_id,
        renewed,
        took_over,
        previous_epoch,
        previous_dev,
        competitors,
    })
}

/// 读者侧的 epoch fence：head 的 epoch 不能比本地见过的更小，也不能在同一
/// epoch 换一个 dev（说明两个发布者都写成功了）。
///
/// - `local_epoch == 0`（本机从没发布过）→ 只要求 `head.epoch >= 1` 之外的
///   一切放行（新设备第一次 bootstrap 不该被挡）。
/// - `local_epoch > 0 && local_dev == head.dev` → 同一条链，放行。
/// - `head.epoch < local_epoch` → 倒退，拒绝。
/// - `head.epoch == local_epoch && local_dev != head.dev` → 冲突，拒绝。
pub fn fence_head(
    local_epoch: i64,
    local_dev: Option<&str>,
    head_epoch: i64,
    head_dev: &str,
) -> Result<(), String> {
    if head_epoch < local_epoch {
        return Err(bad(format!(
            "epoch 倒退：本地 epoch={local_epoch}，频道里选中的 head epoch={head_epoch}；拒绝应用（可能有旧发布者还在写）"
        )));
    }
    if local_epoch > 0 && head_epoch == local_epoch {
        if let Some(dev) = local_dev {
            if dev != head_dev {
                return Err(bad(format!(
                    "epoch 冲突：epoch={local_epoch} 同时出现 dev={dev} 与 dev={head_dev} 两个发布者；拒绝应用"
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::memory::{MemoryChannel, MemoryConfig};

    fn channel() -> MemoryChannel {
        MemoryChannel::new(MemoryConfig::default())
    }

    fn options(ttl_ms: i64, settle_ms: i64) -> LeaseOptions {
        LeaseOptions { ttl_ms, settle_ms }
    }

    #[test]
    fn lease_round_trips_and_rejects_bad_text() {
        let lease = Lease {
            partition: "video".to_string(),
            epoch: 7,
            dev: "dev-a".to_string(),
            expires_at: 1_700_000_180_000,
            prev_msg: 42,
            updated: 1_700_000_000_000,
        };
        let text = lease.encode().expect("encode");
        assert!(text.starts_with("w4l|1|video|7|dev-a|"));
        assert_eq!(parse_lease(&text).expect("parse"), Some(lease));

        // 不是租约：Ok(None)，不能报错（频道里还有段/指针/普通消息）
        assert_eq!(parse_lease("w4s|1|video|x").expect("其它前缀"), None);
        assert_eq!(parse_lease("随便一句话").expect("普通消息"), None);

        // w4l| 开头但坏字段：必须报错，不能静默跳过
        for bad_text in [
            "w4l|1|video|0|dev-a|1|0|0",          // epoch 0
            "w4l|1|video|1|dev-a|0|0|0",          // expires_at 0
            "w4l|2|video|1|dev-a|1|0|0",          // 版本不认识
            "w4l|1|video|1|dev-a|1|0",            // 字段少一个
            "w4l|1|vi|deo|1|dev-a|1|0|0",         // 字段多一个
        ] {
            assert!(
                parse_lease(bad_text).is_err(),
                "坏租约必须报错：{bad_text}"
            );
        }
        assert!(parse_lease("w4l|1|video|1|dev|a|1|0|0").is_err(), "dev 里不能有 |");
    }

    #[test]
    fn first_publish_takes_epoch_one_then_renews_without_bumping() {
        let channel = channel();
        let first = acquire(&channel, "video", "dev-a", 1_000, options(180_000, 0), None)
            .expect("第一条租约");
        assert_eq!(first.lease.epoch, 1);
        assert!(first.took_over);
        assert!(!first.renewed);
        assert_eq!(first.previous_epoch, 0);

        // 同一个 holder 未过期：续租，epoch 不变，prev_msg 指向上一条
        let second = acquire(
            &channel,
            "video",
            "dev-a",
            2_000,
            options(180_000, 0),
            Some(&first.lease),
        )
        .expect("续租");
        assert_eq!(second.lease.epoch, 1);
        assert!(second.renewed);
        assert_eq!(second.lease.prev_msg, first.msg_id);
    }

    #[test]
    fn an_unexpired_lease_blocks_other_devices_with_a_clear_error() {
        let channel = channel();
        let held = acquire(&channel, "video", "dev-a", 10_000, options(180_000, 0), None)
            .expect("A 拿租约");
        let error = acquire(&channel, "video", "dev-b", 11_000, options(180_000, 0), None)
            .expect_err("B 必须被拒");
        assert!(error.contains("租约被其它设备持有"), "{error}");
        assert!(error.contains("dev-a"), "{error}");
        assert!(error.contains("epoch=1"), "{error}");
        assert_eq!(
            read_lease(&channel, "video").expect("读").expect("有").0.epoch,
            1,
            "被拒的 B 不能把 epoch 顶上去"
        );
        drop(held);
    }

    #[test]
    fn an_expired_lease_is_taken_over_with_a_higher_epoch() {
        let channel = channel();
        let first = acquire(&channel, "video", "dev-a", 0, options(1_000, 0), None)
            .expect("A 拿走 epoch 1");
        assert_eq!(first.lease.epoch, 1);
        // A 过期（expires_at = 1000），B 在 1001 接管
        let second = acquire(&channel, "video", "dev-b", 1_001, options(1_000, 0), None)
            .expect("B 接管");
        assert_eq!(second.lease.epoch, 2, "接管必须 epoch+1");
        assert!(second.took_over);
        assert_eq!(second.previous_epoch, 1);
        assert_eq!(second.previous_dev.as_deref(), Some("dev-a"));
        // A 回来再想发：已经过期 → 它自己也只能接管，epoch 变 3
        let third = acquire(&channel, "video", "dev-a", 2_100, options(1_000, 0), None)
            .expect("A 再接管");
        assert_eq!(third.lease.epoch, 3);
        assert_eq!(
            read_lease(&channel, "video").expect("读").expect("有").0.dev,
            "dev-a"
        );
    }

    #[test]
    fn a_lost_lease_message_rejects_publishing_instead_of_silently_reusing_epoch() {
        let channel = channel();
        let cached = Lease {
            partition: "video".to_string(),
            epoch: 5,
            dev: "dev-a".to_string(),
            expires_at: 999_999,
            prev_msg: 3,
            updated: 1,
        };
        let error = acquire(
            &channel,
            "video",
            "dev-a",
            10,
            options(180_000, 0),
            Some(&cached),
        )
        .expect_err("租约消息丢了就不能发布");
        assert!(error.contains("租约消息丢失"), "{error}");
    }

    #[test]
    fn an_expired_cached_lease_missing_from_tail_can_be_taken_over_monotonically() {
        let channel = channel();
        let cached = Lease {
            partition: "video".to_string(),
            epoch: 5,
            dev: "dev-a".to_string(),
            expires_at: 5,
            prev_msg: 3,
            updated: 1,
        };
        let view = acquire(
            &channel,
            "video",
            "dev-a",
            10,
            options(180_000, 0),
            Some(&cached),
        )
        .expect("过期后不能再永久拒发");
        assert_eq!(view.lease.epoch, 6, "接管 epoch 必须基于本地缓存单调递增");
        assert!(view.took_over);
        assert_eq!(
            read_lease(&channel, "video").expect("读").expect("有").0.epoch,
            6
        );
    }

    #[test]
    fn a_malformed_lease_message_blocks_publishing() {
        let channel = channel();
        channel
            .send_segment(b"w4l|1|video|zzz|dev-a|1|0|0")
            .expect("发坏租约");
        let error = acquire(&channel, "video", "dev-b", 10, options(180_000, 0), None)
            .expect_err("坏租约必须拒绝发布");
        assert!(error.contains("租约错误"), "{error}");
    }

    #[test]
    fn concurrent_acquires_have_exactly_one_winner_per_round() {
        use std::sync::{Arc, Barrier};
        use std::thread;
        let channel = Arc::new(channel());
        let rounds: usize = 10;
        // 2 方栅栏：两个线程**每轮**先对齐再同时抢租约。主线程不参与 ——
        // 3 方栅栏会死锁（主线程只在第一轮 wait 一次）。
        let barrier = Arc::new(Barrier::new(2));
        let options = options(180_000, 200);

        let mut handles = Vec::new();
        for dev in ["dev-a", "dev-b"] {
            let channel = channel.clone();
            let barrier = barrier.clone();
            handles.push(thread::spawn(move || {
                let mut wins = Vec::new();
                for round in 0..rounds {
                    barrier.wait();
                    let now = 1_000 + round as i64 * 1_000;
                    match acquire(&*channel, "video", dev, now, options, None) {
                        Ok(view) => wins.push(Some(view.lease.epoch)),
                        Err(_) => wins.push(None),
                    }
                }
                wins
            }));
        }
        let a = handles.remove(0).join().expect("A 线程");
        let b = handles.remove(0).join().expect("B 线程");

        for round in 0..rounds {
            let winners = [a[round], b[round]].iter().filter(|win| win.is_some()).count();
            assert_eq!(
                winners, 1,
                "第 {round} 轮必须只有一个成功：A={:?} B={:?}",
                a[round], b[round]
            );
        }
        // epoch 单调不降，且每次成功都推进或续租
        let epochs: Vec<i64> = a.iter().chain(b.iter()).filter_map(|win| *win).collect();
        assert!(!epochs.is_empty());
        for pair in epochs.windows(2) {
            assert!(pair[1] >= pair[0], "epoch 不能倒退：{epochs:?}");
        }
    }

    #[test]
    fn fence_rejects_epoch_regression_and_same_epoch_two_publishers() {
        // 新设备（本地 0）：放行
        assert!(fence_head(0, None, 1, "dev-a").is_ok());
        // 同一条链：放行
        assert!(fence_head(3, Some("dev-a"), 3, "dev-a").is_ok());
        // 更新的一代：放行
        assert!(fence_head(3, Some("dev-a"), 4, "dev-b").is_ok());
        // 倒退：拒绝
        let error = fence_head(4, Some("dev-b"), 3, "dev-a").expect_err("倒退必须拒");
        assert!(error.contains("epoch 倒退"), "{error}");
        // 同一 epoch 两个 dev：拒绝
        let error = fence_head(4, Some("dev-a"), 4, "dev-b").expect_err("冲突必须拒");
        assert!(error.contains("epoch 冲突"), "{error}");
    }
}
