//! Memory 适配器：用内存数据结构实现 [`ports`](super::ports) 的全部端口。
//!
//! 目的不是「能跑」，而是把 Telegram 上偶发、难复现的传输行为变成**确定性**
//! 的测试夹具：同一 `seed` + 同一调用序列，丢包、重复、乱序、`FLOOD_WAIT`
//! 的结果在任意机器、任意次运行都完全一致。
//!
//! 几个关键取舍：
//!
//! - **不读系统时钟**：`RawMsg.date` 由内部虚拟时钟给出
//!   （[`MEMORY_EPOCH_SECS`] + 发送序号）。真实适配器返回 Telegram 的
//!   `message.date`，这里若读 `SystemTime`，测试就无法断言「时间只由调用方
//!   注入」这条铁律。
//! - **只有一个 PRNG（SplitMix64）**：不引入 `rand` 依赖，也避免不同平台的
//!   随机源差异。所有随机决策都从构造时的 `seed` 派生。
//! - **锁中毒可恢复**：测试里一个断言 panic 不应让同一个频道上的其他用例
//!   接连失败；所有 `Mutex` 都用 `into_inner` 恢复（见 [`lock_recover`]）。
//! - 所有适配器都实现 `Send + Sync`，可以直接放进 `Arc<dyn LogChannel>` 交给
//!   SyncBus actor 线程（见 `sync/mod.rs` 的线程模型）。

use std::collections::{BTreeMap, HashMap};
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use super::ports::{
    BlobRef, BlobStore, Clock, IdGen, LogChannel, MsgId, Notifier, PointerIndex, RawMsg,
    TransportError,
};

/// Memory 频道的虚拟时间起点（秒）。
///
/// 取一个固定值而不是 `SystemTime::now()`：所有消息的 `date` 都是
/// `MEMORY_EPOCH_SECS + 发送序号`，测试可以精确断言时间线，也保证跨机器一致。
const MEMORY_EPOCH_SECS: i64 = 1_700_000_000;

/// 频道内第一条消息的 id。
const FIRST_MSG_ID: MsgId = 1;

/// 锁中毒时取回内部值。
///
/// 一个用例 panic 只应让它自己的锁中毒；适配器继续可用，避免测试之间互相污染。
fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// SplitMix64：小而确定的 PRNG。
///
/// 只用于测试注入，不用于任何安全用途；同一 seed 的序列在 32/64 位平台上
/// 完全一致（纯整数运算）。
#[derive(Debug, Clone)]
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// 返回 `[0.0, 1.0)` 的浮点数。
    ///
    /// 取高 53 位（`f64` 的尾数宽度），不会出现 `next_u64 / u64::MAX` 那种
    /// 理论上能取到 `1.0` 的边界问题。
    fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Fisher–Yates 洗牌；调用方保证每次调用顺序一致时结果确定。
    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = (self.next_u64() % (i as u64 + 1)) as usize;
            items.swap(i, j);
        }
    }
}

/// Memory 传输的故障注入配置。
///
/// 默认值全部为 0 / `false`，即行为最朴素的「内存频道」；测试按需打开。
/// 两个 rate 的约定范围是 `0.0..=1.0`，超出范围按「<= 0 视作 0%、>= 1 视作
/// 100%」处理（实现直接与随机数比较，不做额外 clamp，保持可预测）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MemoryConfig {
    /// 随机源种子。**同一 seed + 同一调用序列 = 同一结果**。
    pub seed: u64,
    /// 发送时丢弃的概率：`Ok(id)` 照常返回，但消息不会进入频道（模拟
    /// 「客户端以为发成功、服务端其实没收到」或「消息随后被删」）。
    pub drop_rate: f64,
    /// 发送时复制一份的概率：同一段字节会出现两条 **不同 id** 的消息
    /// （模拟 Telegram 在网络重试下把同一条内容发了两遍）。
    pub duplicate_rate: f64,
    /// `read_after` 是否在「同一批内」按 seed 确定性洗牌。
    ///
    /// 只影响 `read_after`；`read_tail` 始终按 id 升序（尾部语义要求如此）。
    /// 调用方必须按 [`RawMsg::id`] 自己排序，或使用
    /// [`LogChannel::read_after_sorted`]。
    pub reorder: bool,
    /// 每 N 次**发送尝试**返回一次 [`TransportError::FloodWait`]；0 表示关闭。
    ///
    /// 计数包含成功、丢弃和之前的 FLOOD 尝试；被 FLOOD 的这次不分配 id、
    /// 不写消息，但计入下一次的周期。
    pub flood_every: u64,
    /// `FLOOD_WAIT` 的等待秒数（原样放进错误里）。
    pub flood_seconds: u64,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            seed: 0,
            drop_rate: 0.0,
            duplicate_rate: 0.0,
            reorder: false,
            flood_every: 0,
            flood_seconds: 0,
        }
    }
}

#[derive(Debug)]
struct ChannelState {
    messages: BTreeMap<MsgId, RawMsg>,
    next_id: MsgId,
    send_attempts: u64,
    date_offset: i64,
    rng: SplitMix64,
    /// 当前置顶消息 id（12B-2A root 用）。消息被删后 `read_pinned` 返回 None。
    pinned: Option<MsgId>,
}

/// 内存版 [`LogChannel`]：一个追加写日志 + 可删除消息。
///
/// 线程安全（内部 `Arc<Mutex<..>>`），可 `clone` 后共享；同一实例上的发送 /
/// 读取 / 删除是串行的，语义与 Telegram 频道一致。
#[derive(Debug, Clone)]
pub struct MemoryChannel {
    config: MemoryConfig,
    state: Arc<Mutex<ChannelState>>,
}

impl MemoryChannel {
    /// 按配置创建一个空频道。
    pub fn new(config: MemoryConfig) -> Self {
        let state = ChannelState {
            messages: BTreeMap::new(),
            next_id: FIRST_MSG_ID,
            send_attempts: 0,
            date_offset: 0,
            rng: SplitMix64::new(config.seed),
            pinned: None,
        };
        Self {
            config,
            state: Arc::new(Mutex::new(state)),
        }
    }

    /// 当前配置（诊断 / 测试用）。
    pub fn config(&self) -> MemoryConfig {
        self.config
    }
}

impl LogChannel for MemoryChannel {
    /// 发送顺序固定为：FLOOD 检查 → 丢包判定 → 重复判定 → 分配 id / 写消息。
    ///
    /// 为什么丢包也返回 `Ok`：真实世界里客户端看到「发送成功」后消息仍可能
    /// 因为服务端去重、删除、网络半开而永远读不到。契约测试把它固定为
    /// 「发送 Ok，但读不到」，上层必须靠 `read_after` 回读 + id 去重来兜底，
    /// 而不是依赖发送返回值。
    fn send_segment(&self, bytes: &[u8]) -> Result<MsgId, TransportError> {
        let mut state = lock_recover(&self.state);

        state.send_attempts += 1;
        if self.config.flood_every > 0 && state.send_attempts % self.config.flood_every == 0 {
            // FLOOD 不消耗 id / 日期，重试成功后消息看起来和没发生过 FLOOD 一样。
            return Err(TransportError::FloodWait {
                seconds: self.config.flood_seconds,
            });
        }

        // 即使 rate 为 0 也推进 PRNG：这样同一 seed 的后续决策不依赖配置里
        // 是否打开了某个开关，注入序列更容易推理。
        let dropped = state.rng.next_f64() < self.config.drop_rate;
        let duplicated = state.rng.next_f64() < self.config.duplicate_rate;

        let date = MEMORY_EPOCH_SECS + state.date_offset;
        state.date_offset += 1;

        let id = state.next_id;
        state.next_id += 1;

        if !dropped {
            let text = text_of(bytes);
            state.messages.insert(
                id,
                RawMsg {
                    id,
                    text: text.clone(),
                    date,
                },
            );

            if duplicated {
                // 复制品沿用同一 date，模拟「同一条内容被投递两次」；
                // 关键是 id 不同，合并层能识别为两条消息。
                let dup_id = state.next_id;
                state.next_id += 1;
                state.messages.insert(
                    dup_id,
                    RawMsg {
                        id: dup_id,
                        text,
                        date,
                    },
                );
            }
        }

        Ok(id)
    }

    fn read_after(&self, after: MsgId, limit: usize) -> Result<Vec<RawMsg>, TransportError> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let mut state = lock_recover(&self.state);
        let mut batch: Vec<RawMsg> = state
            .messages
            .range((Excluded(after), Unbounded))
            .take(limit)
            .map(|(_, msg)| msg.clone())
            .collect();

        // 注意：乱序发生在截取 limit 之后，所以分页的「无重复无遗漏」不受
        // 影响；受影响的只有同一页内部的顺序，调用方按 id 排序即可。
        if self.config.reorder {
            state.rng.shuffle(&mut batch);
        }

        Ok(batch)
    }

    fn read_tail(&self, limit: usize) -> Result<Vec<RawMsg>, TransportError> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let state = lock_recover(&self.state);
        let mut tail: Vec<RawMsg> = state
            .messages
            .iter()
            .rev()
            .take(limit)
            .map(|(_, msg)| msg.clone())
            .collect();
        tail.reverse(); // rev() 是「新 → 旧」，对外恢复成 id 升序。
        Ok(tail)
    }

    /// 幂等删除：模拟 `deleteMessages` 对已删除 id 不报错的行为。
    fn delete(&self, id: MsgId) -> Result<(), TransportError> {
        let mut state = lock_recover(&self.state);
        state.messages.remove(&id);
        // 删掉的正好是 pinned：Telegram 会自动解除置顶，这里保持一致。
        if state.pinned == Some(id) {
            state.pinned = None;
        }
        Ok(())
    }

    /// 置顶（12B-2A root）。语义同 Telegram `updatePinnedMessage`。
    fn pin(&self, id: MsgId) -> Result<(), TransportError> {
        let mut state = lock_recover(&self.state);
        if !state.messages.contains_key(&id) {
            return Err(TransportError::NotFound);
        }
        state.pinned = Some(id);
        Ok(())
    }

    /// 取消置顶；目标不是当前 pinned 时是 no-op（幂等）。
    fn unpin(&self, id: MsgId) -> Result<(), TransportError> {
        let mut state = lock_recover(&self.state);
        if state.pinned == Some(id) {
            state.pinned = None;
        }
        Ok(())
    }

    fn read_pinned(&self) -> Result<Option<RawMsg>, TransportError> {
        let state = lock_recover(&self.state);
        Ok(state
            .pinned
            .and_then(|id| state.messages.get(&id).cloned()))
    }
}

#[derive(Debug)]
struct PointerState {
    /// root 与 pinned 是同一条消息：`publish_root` 用覆盖写实现「编辑」。
    pinned: Option<RawMsg>,
    heads: Vec<RawMsg>,
    next_id: MsgId,
    date_offset: i64,
}

impl PointerState {
    fn next_date(&mut self) -> i64 {
        let date = MEMORY_EPOCH_SECS + self.date_offset;
        self.date_offset += 1;
        date
    }
}

/// 内存版 [`PointerIndex`]。
///
/// - `publish_head` 追加新消息（head 日志只需要保留最后一条，但这里留全量
///   方便诊断）；
/// - `publish_root` **覆盖**同一条 root 消息（id 不变），它同时就是 pinned；
/// - `read_root` / `read_pinned` 返回最近一次覆盖后的内容。
#[derive(Debug, Clone)]
pub struct MemoryPointerIndex {
    state: Arc<Mutex<PointerState>>,
}

impl MemoryPointerIndex {
    pub fn new() -> Self {
        let state = PointerState {
            pinned: None,
            heads: Vec::new(),
            next_id: FIRST_MSG_ID,
            date_offset: 0,
        };
        Self {
            state: Arc::new(Mutex::new(state)),
        }
    }

    /// 已发布 head 的消息 id（按发布顺序；诊断 / 测试用）。
    pub fn head_ids(&self) -> Vec<MsgId> {
        lock_recover(&self.state)
            .heads
            .iter()
            .map(|msg| msg.id)
            .collect()
    }
}

impl Default for MemoryPointerIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl PointerIndex for MemoryPointerIndex {
    fn read_root(&self) -> Result<Option<RawMsg>, TransportError> {
        Ok(lock_recover(&self.state).pinned.clone())
    }

    fn publish_head(&self, bytes: &[u8]) -> Result<MsgId, TransportError> {
        let mut state = lock_recover(&self.state);
        let id = state.next_id;
        state.next_id += 1;
        let date = state.next_date();
        state.heads.push(RawMsg {
            id,
            text: text_of(bytes),
            date,
        });
        Ok(id)
    }

    fn publish_root(&self, bytes: &[u8]) -> Result<MsgId, TransportError> {
        let mut state = lock_recover(&self.state);
        let date = state.next_date();

        if let Some(msg) = state.pinned.as_mut() {
            // 覆盖写：id 不变，只有内容和日期更新，等价 Telegram 的 editMessage。
            msg.text = text_of(bytes);
            msg.date = date;
            return Ok(msg.id);
        }

        let id = state.next_id;
        state.next_id += 1;
        state.pinned = Some(RawMsg {
            id,
            text: text_of(bytes),
            date,
        });
        Ok(id)
    }

    fn read_pinned(&self) -> Result<Option<RawMsg>, TransportError> {
        // Memory 里 root == pinned；真实适配器也应保证 root 始终是 pinned 那条。
        self.read_root()
    }
}

/// 内存版 [`BlobStore`]：内容寻址。
///
/// key 用 FNV-1a 64（快、无依赖），只适合测试 / 本地样本；真实适配器应换成
/// 加密摘要（sha256 等），避免碰撞和可预测性。相同字节得到相同 key，因此
/// 重复上传天然去重。
#[derive(Debug, Clone, Default)]
pub struct MemoryBlobStore {
    blobs: Arc<Mutex<HashMap<String, Vec<u8>>>>,
}

impl MemoryBlobStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// 已存 Blob 数量（诊断 / 测试用）。
    pub fn len(&self) -> usize {
        lock_recover(&self.blobs).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// FNV-1a 64 位内容哈希。
fn content_key(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xCBF2_9CE4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    format!("{hash:016x}")
}

impl BlobStore for MemoryBlobStore {
    fn upload(&self, bytes: &[u8]) -> Result<BlobRef, TransportError> {
        let key = content_key(bytes);
        lock_recover(&self.blobs)
            .entry(key.clone())
            .or_insert_with(|| bytes.to_vec());
        Ok(BlobRef { key })
    }

    fn download(&self, blob: &BlobRef) -> Result<Vec<u8>, TransportError> {
        lock_recover(&self.blobs)
            .get(&blob.key)
            .cloned()
            .ok_or(TransportError::NotFound)
    }
}

/// 可手动推进的 [`Clock`]。
///
/// 起点用秒传入，内部存毫秒；`advance_*` 返回推进后的毫秒数，方便断言。
#[derive(Debug)]
pub struct FixedClock {
    now_ms: AtomicI64,
}

impl FixedClock {
    pub fn new(base_secs: i64) -> Self {
        Self {
            now_ms: AtomicI64::new(base_secs.saturating_mul(1_000)),
        }
    }

    /// 前进 `delta_ms` 毫秒，返回新的当前毫秒。
    pub fn advance_ms(&self, delta_ms: i64) -> i64 {
        let previous = self.now_ms.fetch_add(delta_ms, Ordering::SeqCst);
        previous + delta_ms
    }

    /// 前进 `delta_secs` 秒，返回新的当前毫秒。
    pub fn advance_secs(&self, delta_secs: i64) -> i64 {
        self.advance_ms(delta_secs.saturating_mul(1_000))
    }
}

impl Default for FixedClock {
    fn default() -> Self {
        Self::new(0)
    }
}

impl Clock for FixedClock {
    fn now_secs(&self) -> i64 {
        // div_euclid 对负时间也向下取整；测试里通常是正数，但语义更稳。
        self.now_ms.load(Ordering::SeqCst).div_euclid(1_000)
    }

    fn now_ms(&self) -> i64 {
        self.now_ms.load(Ordering::SeqCst)
    }
}

/// 自增 [`IdGen`]：第一次返回 `start`，之后每次 +1。
///
/// 用途仅限测试 / 本地样本；溢出会回绕（`u64` 到顶在实际使用中不现实）。
#[derive(Debug)]
pub struct SeqIdGen {
    next: AtomicU64,
}

impl SeqIdGen {
    pub fn new(start: u64) -> Self {
        Self {
            next: AtomicU64::new(start),
        }
    }
}

impl Default for SeqIdGen {
    fn default() -> Self {
        Self::new(1)
    }
}

impl IdGen for SeqIdGen {
    fn next_id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::SeqCst)
    }
}

/// 记录所有通知的 [`Notifier`]，供契约测试断言事件序列。
///
/// `clone` 共享同一份记录（`Arc`），方便在测试里持有副本同时让被测对象持有
/// 另一份。
#[derive(Debug, Clone, Default)]
pub struct RecordingNotifier {
    events: Arc<Mutex<Vec<(String, String)>>>,
}

impl RecordingNotifier {
    pub fn new() -> Self {
        Self::default()
    }

    /// 已记录的事件（`event`, `payload`），按发生顺序。
    pub fn events(&self) -> Vec<(String, String)> {
        lock_recover(&self.events).clone()
    }

    /// 取出并清空全部事件。
    pub fn drain(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *lock_recover(&self.events))
    }

    pub fn len(&self) -> usize {
        lock_recover(&self.events).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 是否出现过某个事件名（忽略 payload）。
    pub fn contains_event(&self, event: &str) -> bool {
        lock_recover(&self.events)
            .iter()
            .any(|(recorded, _)| recorded == event)
    }

    pub fn clear(&self) {
        lock_recover(&self.events).clear();
    }
}

impl Notifier for RecordingNotifier {
    fn notify(&self, event: &str, payload: &str) {
        lock_recover(&self.events).push((event.to_string(), payload.to_string()));
    }
}

/// 把字节当成消息文本。
///
/// 同步段的载荷是 base64url 文本 / 压缩后的二进制；Telegram 的 `RawMsg.text`
/// 是字符串，所以 Memory 用 UTF-8 lossy 模拟服务端解码。真实适配器对二进制
/// 会走 Blob 或文档附件，而不是这条路径。测试用的都是合法 UTF-8。
fn text_of(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
mod tests {
    //! 契约测试：同一组断言对真实的 Telegram 适配器也应成立。
    //!
    //! 除了「Memory 特有」的注入开关（drop / duplicate / reorder / flood），
    //! 其余断言只依赖端口语义：id 单调、`after` 分页、幂等删除、内容寻址、
    //! 时间由外部注入等。

    use super::*;
    use crate::sync::ports::{
        BlobStore, Clock, IdGen, LogChannel, Notifier, PointerIndex, TransportError,
    };
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::thread;

    fn default_channel() -> MemoryChannel {
        MemoryChannel::new(MemoryConfig::default())
    }

    fn send(channel: &MemoryChannel, text: &str) -> MsgId {
        channel
            .send_segment(text.as_bytes())
            .expect("默认配置下 send 应成功")
    }

    fn ids(msgs: &[RawMsg]) -> Vec<MsgId> {
        msgs.iter().map(|msg| msg.id).collect()
    }

    // 1. 最基本的往返：send 后 read_after 能按 id 升序拿到。
    #[test]
    fn send_then_read_after_returns_messages_in_id_order() {
        let channel = default_channel();
        let first = send(&channel, "alpha");
        let second = send(&channel, "beta");
        let third = send(&channel, "gamma");

        assert_eq!((first, second, third), (1, 2, 3));
        assert_eq!(
            channel.read_after(0, 100).unwrap().len(),
            3,
            "默认配置不应丢包或重复"
        );

        let msgs = channel.read_after_sorted(0, 100).unwrap();
        assert_eq!(ids(&msgs), vec![1, 2, 3]);
        assert_eq!(
            msgs.iter().map(|msg| msg.text.as_str()).collect::<Vec<_>>(),
            vec!["alpha", "beta", "gamma"]
        );
        assert!(msgs.windows(2).all(|pair| pair[0].id < pair[1].id));
    }

    // 2. read_tail 只拿最后 N 条，且按 id 升序（与 reorder 无关）。
    #[test]
    fn read_tail_returns_last_n_in_ascending_order() {
        let channel = default_channel();
        for i in 1..=5 {
            send(&channel, &format!("m{i}"));
        }

        let tail = channel.read_tail(2).unwrap();
        assert_eq!(ids(&tail), vec![4, 5]);
        assert_eq!(
            tail.iter().map(|msg| msg.text.as_str()).collect::<Vec<_>>(),
            vec!["m4", "m5"]
        );

        assert!(channel.read_tail(0).unwrap().is_empty());
        assert_eq!(channel.read_tail(99).unwrap().len(), 5);
    }

    // 3. read_after 的边界：after=0 是全量，after=最大 id 是空。
    #[test]
    fn read_after_bounds_are_exclusive_and_safe() {
        let channel = default_channel();
        send(&channel, "a");
        send(&channel, "b");
        send(&channel, "c");

        assert_eq!(channel.read_after_sorted(0, 100).unwrap().len(), 3);
        assert_eq!(
            channel.read_after_sorted(-1, 100).unwrap().len(),
            3,
            "after 可以是任意 MsgId，负数等价于从头读"
        );
        assert!(channel.read_after_sorted(3, 100).unwrap().is_empty());
        assert!(channel.read_after_sorted(99, 100).unwrap().is_empty());
        assert!(channel.read_after_sorted(0, 0).unwrap().is_empty());
    }

    // 4. delete 后读不到，并且删除本身是幂等的。
    #[test]
    fn delete_hides_message_and_is_idempotent() {
        let channel = default_channel();
        send(&channel, "one");
        send(&channel, "two");
        send(&channel, "three");

        channel.delete(2).unwrap();
        assert_eq!(ids(&channel.read_after_sorted(0, 100).unwrap()), vec![1, 3]);
        assert_eq!(ids(&channel.read_tail(100).unwrap()), vec![1, 3]);

        // 幂等：重复删除 / 删除不存在的 id 都不报错。
        channel.delete(2).unwrap();
        channel.delete(999).unwrap();
        assert_eq!(channel.read_after_sorted(0, 100).unwrap().len(), 2);

        channel.delete(1).unwrap();
        channel.delete(3).unwrap();
        assert!(channel.read_after_sorted(0, 100).unwrap().is_empty());
    }

    // 5. 分页：limit 生效；连续翻页无重复、无遗漏（按 id 排序后拼起来）。
    #[test]
    fn pagination_has_no_duplicates_or_gaps() {
        let channel = default_channel();
        for i in 1..=10 {
            send(&channel, &format!("m{i}"));
        }

        let mut cursor: MsgId = 0;
        let mut collected: Vec<MsgId> = Vec::new();
        loop {
            let page = channel.read_after_sorted(cursor, 3).unwrap();
            if page.is_empty() {
                break;
            }
            assert!(page.len() <= 3, "limit 必须生效");
            assert!(page.windows(2).all(|pair| pair[0].id < pair[1].id));
            cursor = page.last().unwrap().id;
            collected.extend(ids(&page));
        }

        let expected: Vec<MsgId> = (1..=10).collect();
        assert_eq!(collected, expected, "翻页不能重复或遗漏");
        assert_eq!(collected.iter().copied().collect::<HashSet<_>>().len(), 10);
    }

    // 6. drop_rate=1.0：发送返回 Ok，但消息永远读不到（契约固定为「Ok 但不可见」）。
    #[test]
    fn drop_rate_one_returns_ok_but_message_is_invisible() {
        // 为什么不是返回错误：见 send_segment 注释。上层必须回读校验，
        // 不能把 send 的 Ok 当成「服务端已持久化」。
        let channel = MemoryChannel::new(MemoryConfig {
            drop_rate: 1.0,
            ..MemoryConfig::default()
        });

        let first = channel.send_segment(b"lost-1").unwrap();
        let second = channel
            .send_segment(b"lost-2")
            .expect("丢弃不影响下一次发送");
        assert_eq!(second, first + 1, "每次发送仍会占用一个 id");
        assert!(channel.read_after(0, 100).unwrap().is_empty());
        assert!(channel.read_tail(100).unwrap().is_empty());
    }

    // 7. duplicate_rate=1.0：同一段字节出现两条不同 id 的消息。
    #[test]
    fn duplicate_rate_one_creates_two_distinct_ids_with_same_text() {
        let channel = MemoryChannel::new(MemoryConfig {
            duplicate_rate: 1.0,
            ..MemoryConfig::default()
        });

        let id = channel.send_segment(b"same-bytes").unwrap();
        let msgs = channel.read_after_sorted(0, 100).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_ne!(msgs[0].id, msgs[1].id);
        assert_eq!(msgs[0].text, "same-bytes");
        assert_eq!(msgs[1].text, "same-bytes");
        assert_eq!(msgs[0].id, id);
    }

    // 8. flood_every：每 N 次发送返回 FloodWait，错误里带秒数；FLOOD 的发送不落地。
    #[test]
    fn flood_wait_fires_every_n_attempts() {
        let channel = MemoryChannel::new(MemoryConfig {
            flood_every: 1,
            flood_seconds: 42,
            ..MemoryConfig::default()
        });
        let error = channel.send_segment(b"nope").unwrap_err();
        assert_eq!(error, TransportError::FloodWait { seconds: 42 });
        assert!(channel.read_after(0, 100).unwrap().is_empty());

        let channel = MemoryChannel::new(MemoryConfig {
            flood_every: 2,
            flood_seconds: 7,
            ..MemoryConfig::default()
        });
        let first = channel.send_segment(b"first").unwrap();
        assert_eq!(
            channel.send_segment(b"second").unwrap_err(),
            TransportError::FloodWait { seconds: 7 }
        );
        let third = channel.send_segment(b"third").unwrap();
        assert_eq!(third, first + 1, "FLOOD 不消耗 id");
        assert_eq!(
            ids(&channel.read_after_sorted(0, 100).unwrap()),
            vec![first, third]
        );
    }

    // 9. reorder：批内顺序被确定性打乱，但集合不丢；同 seed 同序列结果一致。
    #[test]
    fn reorder_preserves_set_and_is_deterministic() {
        let config = MemoryConfig {
            seed: 0x00C0_FFEE,
            reorder: true,
            ..MemoryConfig::default()
        };

        let channel = MemoryChannel::new(config);
        let sent: Vec<MsgId> = (1..=24).map(|i| send(&channel, &format!("m{i}"))).collect();

        let batch = channel.read_after(0, 100).unwrap();
        let observed = ids(&batch);
        let mut sorted_observed = observed.clone();
        sorted_observed.sort_unstable();

        assert_eq!(sorted_observed, sent, "乱序不能丢消息");
        assert_ne!(
            observed, sorted_observed,
            "reorder=true 时批内顺序应可观察地被打乱"
        );

        // 辅助方法负责排序，合并层可以只依赖它。
        let ordered = channel.read_after_sorted(0, 100).unwrap();
        assert_eq!(ids(&ordered), sent);

        // 同一 seed + 同一调用序列 → 同一乱序结果。
        let replica = MemoryChannel::new(config);
        for i in 1..=24 {
            send(&replica, &format!("m{i}"));
        }
        assert_eq!(ids(&replica.read_after(0, 100).unwrap()), observed);
    }

    // 10. PointerIndex：publish_root 覆盖同一条 pinned 消息，只留最后一次内容。
    #[test]
    fn publish_root_overwrites_single_pinned_message() {
        let index = MemoryPointerIndex::new();
        assert!(index.read_root().unwrap().is_none());
        assert!(index.read_pinned().unwrap().is_none());

        let root_id = index.publish_root(b"root-v1").unwrap();
        let first_root = index.read_root().unwrap().unwrap();
        assert_eq!(first_root.id, root_id);
        assert_eq!(first_root.text, "root-v1");

        let second_root_id = index.publish_root(b"root-v2-with-more-bytes").unwrap();
        assert_eq!(
            second_root_id, root_id,
            "publish_root 必须是覆盖写，id 不变"
        );

        let root = index.read_root().unwrap().unwrap();
        assert_eq!(root.id, root_id);
        assert_eq!(root.text, "root-v2-with-more-bytes");
        assert_eq!(
            index.read_pinned().unwrap().unwrap(),
            root,
            "root 就是 pinned 的那条消息"
        );

        // head 是另一条追加消息，不能影响 root。
        let head_id = index.publish_head(b"head-1").unwrap();
        assert_ne!(head_id, root_id);
        assert_eq!(index.head_ids(), vec![head_id]);
        assert_eq!(
            index.read_root().unwrap().unwrap().text,
            "root-v2-with-more-bytes"
        );
    }

    // 11. BlobStore：round-trip；同内容同 key；不存在的 key → NotFound。
    #[test]
    fn blob_store_roundtrip_and_not_found() {
        let store = MemoryBlobStore::new();
        assert!(store.is_empty());
        assert_eq!(
            store
                .download(&BlobRef {
                    key: "missing".to_string(),
                })
                .unwrap_err(),
            TransportError::NotFound
        );

        let bytes = b"snapshot-payload".to_vec();
        let blob = store.upload(&bytes).unwrap();
        assert_eq!(store.len(), 1);
        assert_eq!(store.download(&blob).unwrap(), bytes);

        // 内容寻址：同字节重复上传不新增条目。
        let same = store.upload(&bytes).unwrap();
        assert_eq!(same, blob);
        assert_eq!(store.len(), 1);

        let other = store.upload(b"another-payload").unwrap();
        assert_ne!(other.key, blob.key);
        assert_eq!(store.download(&other).unwrap(), b"another-payload".to_vec());

        // 空字节也有稳定 key，可正常往返。
        let empty = store.upload(b"").unwrap();
        assert_eq!(store.download(&empty).unwrap(), Vec::<u8>::new());
    }

    // 12. FixedClock 推进后 now_secs / now_ms 生效；SeqIdGen 严格单调。
    #[test]
    fn fixed_clock_advances_and_seq_idgen_is_monotonic() {
        let clock = FixedClock::new(1_000);
        assert_eq!(clock.now_secs(), 1_000);
        assert_eq!(clock.now_ms(), 1_000_000);

        assert_eq!(clock.advance_secs(2), 1_002_000);
        assert_eq!(clock.now_secs(), 1_002);

        assert_eq!(clock.advance_ms(250), 1_002_250);
        assert_eq!(clock.now_ms(), 1_002_250);
        assert_eq!(clock.now_secs(), 1_002);

        assert_eq!(FixedClock::default().now_secs(), 0);

        let generator = SeqIdGen::new(10);
        let a = generator.next_id();
        let b = generator.next_id();
        let c = generator.next_id();
        assert_eq!((a, b, c), (10, 11, 12));
        assert!(a < b && b < c);
        assert_eq!(SeqIdGen::default().next_id(), 1);
    }

    // 13. TransportError 的 Display：FloodWait 必须说清楚要等几秒。
    #[test]
    fn transport_error_display_is_actionable() {
        let flood = TransportError::FloodWait { seconds: 42 };
        assert_eq!(flood.to_string(), "FloodWait: retry after 42s");
        assert!(flood.to_string().contains("42"));
        assert!(flood.is_retryable());

        let network = TransportError::Network("connection reset".to_string());
        assert_eq!(network.to_string(), "Network: connection reset");
        assert!(network.is_retryable());

        assert_eq!(TransportError::NotFound.to_string(), "NotFound");
        assert!(!TransportError::NotFound.is_retryable());

        let rejected = TransportError::Rejected("too long".to_string());
        assert_eq!(rejected.to_string(), "Rejected: too long");
        assert!(!rejected.is_retryable());

        // 能当标准错误用（日志 / anyhow 链路需要）。
        let as_error: &dyn std::error::Error = &flood;
        assert!(as_error.to_string().contains("42"));
    }

    // 14. 3 个线程并发发送 100 条：id 无重复，读回 300 条。
    #[test]
    fn concurrent_sends_have_unique_ids_and_are_all_readable() {
        let channel = Arc::new(default_channel());
        let mut handles = Vec::new();

        for thread_index in 0..3 {
            let channel = Arc::clone(&channel);
            handles.push(thread::spawn(move || {
                for message_index in 0..100 {
                    channel
                        .send_segment(format!("t{thread_index}-{message_index}").as_bytes())
                        .expect("并发 send 应成功");
                }
            }));
        }
        for handle in handles {
            handle.join().expect("发送线程不能 panic");
        }

        let all = channel.read_after_sorted(0, 1_000).unwrap();
        assert_eq!(all.len(), 300);

        let unique_ids: HashSet<MsgId> = all.iter().map(|msg| msg.id).collect();
        assert_eq!(unique_ids.len(), 300, "并发下 id 不能重复");

        let expected: Vec<MsgId> = (1..=300).collect();
        assert_eq!(ids(&all), expected, "默认配置下 id 应从 1 连续递增到 300");

        let unique_texts: HashSet<&str> = all.iter().map(|msg| msg.text.as_str()).collect();
        assert_eq!(unique_texts.len(), 300);
        assert_eq!(channel.read_tail(300).unwrap().len(), 300);
    }

    // 15. RawMsg.date 来自虚拟时钟：每次发送 +1，不读 SystemTime。
    #[test]
    fn virtual_date_increments_per_send() {
        let channel = default_channel();
        send(&channel, "a");
        send(&channel, "b");
        send(&channel, "c");

        let dates: Vec<i64> = channel
            .read_after_sorted(0, 100)
            .unwrap()
            .iter()
            .map(|msg| msg.date)
            .collect();
        assert_eq!(
            dates,
            vec![
                MEMORY_EPOCH_SECS,
                MEMORY_EPOCH_SECS + 1,
                MEMORY_EPOCH_SECS + 2
            ],
            "date 只能由虚拟时钟推进"
        );
    }

    // 16. 同一 seed + 同一调用序列 → 丢包 / 重复结果完全一致。
    #[test]
    fn injection_is_reproducible_with_same_seed() {
        let config = MemoryConfig {
            seed: 0xDEAD_BEEF,
            drop_rate: 0.5,
            duplicate_rate: 0.25,
            ..MemoryConfig::default()
        };
        let first = MemoryChannel::new(config);
        let second = MemoryChannel::new(config);

        for i in 0..100 {
            send(&first, &format!("m{i}"));
            send(&second, &format!("m{i}"));
        }

        let first_read = first.read_after_sorted(0, 1_000).unwrap();
        let second_read = second.read_after_sorted(0, 1_000).unwrap();
        assert_eq!(first_read, second_read, "同 seed 的注入序列必须一致");
        assert!(
            first_read.len() < 200,
            "drop_rate=0.5 应观察到丢包，而不是 200 条全在"
        );
    }

    // 17. RecordingNotifier：按顺序记录、可断言、可清空。
    #[test]
    fn recording_notifier_records_events() {
        let notifier = RecordingNotifier::new();
        assert!(notifier.is_empty());

        notifier.notify("sync://progress", "1/5");
        notifier.notify("sync://done", "ok");

        assert_eq!(notifier.len(), 2);
        assert_eq!(
            notifier.events(),
            vec![
                ("sync://progress".to_string(), "1/5".to_string()),
                ("sync://done".to_string(), "ok".to_string()),
            ]
        );
        assert!(notifier.contains_event("sync://done"));

        // clone 共享同一份记录（actor 与测试各持一份时仍然看得到）。
        let clone = notifier.clone();
        clone.notify("sync://from-clone", "");
        assert_eq!(notifier.len(), 3);

        let drained = notifier.drain();
        assert_eq!(drained.len(), 3);
        assert!(notifier.is_empty());
        notifier.clear();
    }

    // 18. 所有适配器 Send + Sync，且端口 trait 能作为 dyn 对象使用。
    #[test]
    fn memory_adapters_are_send_sync_and_object_safe() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<MemoryChannel>();
        assert_send_sync::<MemoryPointerIndex>();
        assert_send_sync::<MemoryBlobStore>();
        assert_send_sync::<FixedClock>();
        assert_send_sync::<SeqIdGen>();
        assert_send_sync::<RecordingNotifier>();
        assert_send_sync::<MemoryConfig>();
        assert_send_sync::<RawMsg>();
        assert_send_sync::<TransportError>();

        fn use_ports_as_trait_objects(
            _channel: &dyn LogChannel,
            _pointer: &dyn PointerIndex,
            _blobs: &dyn BlobStore,
            _clock: &dyn Clock,
            _ids: &dyn IdGen,
            _notifier: &dyn Notifier,
        ) {
        }

        let channel = default_channel();
        let pointer = MemoryPointerIndex::new();
        let blobs = MemoryBlobStore::new();
        let clock = FixedClock::new(0);
        let ids = SeqIdGen::new(0);
        let notifier = RecordingNotifier::new();
        use_ports_as_trait_objects(&channel, &pointer, &blobs, &clock, &ids, &notifier);
    }
}
