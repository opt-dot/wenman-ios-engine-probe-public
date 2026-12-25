//! 同步层对外的**全部** IO 边界：传输频道、指针、Blob、时钟、ID、通知。
//!
//! # 为什么端口是同步阻塞签名，而不是 `async` trait
//!
//! 1. SyncBus actor 固定跑在 `std::thread` 上（阶段 3 任务 3 的硬要求）。
//!    actor 内部是「一个线程 + 一个消息循环」，没有协作式执行器：端口阻塞时
//!    本来也没有别的任务可跑，阻塞不会像在 `async` 运行时里那样拖住整个调度器。
//! 2. 同步签名把重试 / 超时 / 背压关在适配器内部，核心状态机只看到
//!    `Result<_, TransportError>`。这样 trait 里不用写 `async fn`，不用
//!    `Pin<Box<dyn Future>>`，更不会踩「`rusqlite::Connection` 跨 `.await`」
//!    的坑（见 `sync/mod.rs` 的铁律：DB 临界区不跨 `await`）。
//! 3. 代价是 actor 线程会被网络 IO 卡住。这是有意取舍：同步是后台低频任务，
//!    一个阻塞 worker 足够；行为可复现、状态机简单，比高吞吐更重要。
//!    真要并发，起多个 actor 各自持有一条频道，而不是把端口改成 `async`。
//! 4. Telegram 适配器照样能实现：在 `send_segment` 等实现内部用
//!    `tokio::runtime::Handle::block_on`（或自带 runtime 的 `block_on`）驱动
//!    grammers 的 future，端口之上仍是阻塞函数；grammers 的 `FLOOD_WAIT`
//!    原样映射成 [`TransportError::FloodWait`]。
//!
//! # 排序契约（重要）
//!
//! [`LogChannel::read_after`] 返回的是「服务端看到的顺序」，**不保证按 `id`
//! 升序**：真实 Telegram 在慢速模式 / 重试下可能乱序投递，Memory 适配器也会
//! 故意用 `reorder` 制造乱序。合并层只认 [`RawMsg::id`]（单调递增，等价于频道
//! 内的消息序），所以调用方拿到一批消息后必须自己按 `id` 排序；需要现成帮助时
//! 用 [`LogChannel::read_after_sorted`]（默认实现已提供）。
//!
//! # 错误与重试契约
//!
//! - [`TransportError::FloodWait`] 是**可重试**的：调用方等待 `seconds` 后再发；
//! - [`TransportError::Network`] 是**可重试**的（网络抖动 / 进程崩溃）；
//! - [`TransportError::NotFound`] 是确定性结果（消息 / 文件不存在），重试无意义；
//! - [`TransportError::Rejected`] 是服务端明确拒绝（权限 / 格式），重试无意义。
//!
//! `delete` 的语义是**幂等**：目标不存在也返回 `Ok(())`，重复执行 / 重试安全。
//!
//! 这些 trait 都要求 `Send + Sync`，因此可以放进 `Arc<dyn LogChannel>` 交给
//! actor 线程持有；trait 本身不出现任何平台类型（tauri / grammers / 平台句柄）。

use std::fmt;

/// 频道内的消息 id。
///
/// 真实 Telegram 用 `i32` 递增消息号，这里统一放宽成 `i64`：Memory 适配器、
/// 未来的本地归档、以及 codec 里的偏移量都不必在边界上反复收窄类型。
pub type MsgId = i64;

/// 从传输层读到的一条原始消息。
///
/// `text` 是消息正文；对 Telegram 来说就是 `message.text()` 解码后的字符串。
/// `date` 是**服务器 / 虚拟时间**（秒），不是本机墙钟：合并、去重、LWW 的
/// 先后关系只能依赖它，不能依赖本机 `SystemTime`（见 `sync/mod.rs` 铁律）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawMsg {
    pub id: MsgId,
    pub text: String,
    pub date: i64,
}

/// Blob 的稳定引用。
///
/// 内容寻址：同一份字节在一个 BlobStore 里应得到同一个 `key`（真实适配器用
/// 加密摘要，Memory 适配器用简单 hash）。`key` 对上层不透明，只用来回读。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobRef {
    pub key: String,
}

/// 端口统一错误。
///
/// 核心状态机只根据这个枚举决定「等 / 重试 / 放弃」，不需要知道底层是
/// Telegram、内存还是别的传输。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    /// `FLOOD_WAIT`：服务端要求等待 `seconds` 秒后再来。
    FloodWait { seconds: u64 },
    /// 网络层错误（连接失败、超时、进程崩溃）；可重试。
    Network(String),
    /// 目标不存在（消息被删、Blob key 不存在）；重试无意义。
    NotFound,
    /// 服务端明确拒绝（权限、格式、长度超限）；重试无意义。
    Rejected(String),
}

impl TransportError {
    /// 是否值得等一等再重试。
    ///
    /// 只用于给 actor 的退避策略一个统一口径；`NotFound` / `Rejected`
    /// 重试多少次结果都一样，直接失败更快。
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            TransportError::FloodWait { .. } | TransportError::Network(_)
        )
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // 带上变体名和秒数：日志 / 前端都能直接看出要等多久。
            TransportError::FloodWait { seconds } => {
                write!(f, "FloodWait: retry after {seconds}s")
            }
            TransportError::Network(reason) => write!(f, "Network: {reason}"),
            TransportError::NotFound => f.write_str("NotFound"),
            TransportError::Rejected(reason) => write!(f, "Rejected: {reason}"),
        }
    }
}

impl std::error::Error for TransportError {}

/// 可注入的时钟。
///
/// 同步核心**不读** `SystemTime`：测试要能构造「新时间 / 旧时间」的确定性
/// 用例，生产侧则从同一个 `Clock` 实例取时间，避免多线程各取一次导致同一条
/// op 的 `created_at` 与 `authored_at` 对不上。
pub trait Clock: Send + Sync {
    /// 当前时间（秒）。用于 `RawMsg.date`、业务时间戳等。
    fn now_secs(&self) -> i64;
    /// 当前时间（毫秒）。用于需要更细粒度的重试 / 超时计算。
    fn now_ms(&self) -> i64;
}

/// 单调 id 生成器（设备序号、本地 op id、快照 id 等）。
pub trait IdGen: Send + Sync {
    /// 返回下一个 id；实现必须保证同一实例上严格单调。
    fn next_id(&self) -> u64;
}

/// 向 UI / 日志 / 遥测发通知。
///
/// 核心层只负责产生事件（例如 `sync://progress`），不关心是 Tauri emit 还是
/// 控制台打印；测试用 `RecordingNotifier` 断言事件序列。
pub trait Notifier: Send + Sync {
    fn notify(&self, event: &str, payload: &str);
}

/// 追加写日志频道（Telegram 的一个 chat / topic，或 Memory 的虚拟频道）。
///
/// 语义等价于 Telegram 频道：
/// - `send_segment` 成功返回服务器消息 id；
/// - `read_after` 按「id > after」拉取，最多 `limit` 条；
/// - `read_tail` 拉取最后 `limit` 条；
/// - `delete` 删除指定消息（幂等）。
pub trait LogChannel: Send + Sync {
    /// 追加一段字节。成功返回服务器分配的消息 id。
    ///
    /// 注意：Network 抖动时调用方**不能**假设消息没发出去（可能已送达但响应
    /// 丢失），重发前要用 `read_after` 检查；这正是同步层需要去重的原因。
    fn send_segment(&self, bytes: &[u8]) -> Result<MsgId, TransportError>;

    /// 读取 `id > after` 的消息，最多 `limit` 条。
    ///
    /// 返回顺序由传输层决定，**不保证按 id 升序**；调用方必须自己排序。
    /// 分页时把上一页的**最大 id** 作为下一页的 `after`，这样即使批内乱序也
    /// 不会重复或遗漏。
    fn read_after(&self, after: MsgId, limit: usize) -> Result<Vec<RawMsg>, TransportError>;

    /// 读取最后 `limit` 条消息（按 id 升序返回）。
    ///
    /// 用于启动时快速找尾部游标；`reorder` 只影响 `read_after` 的批内顺序，
    /// 尾部读取始终有序，否则「最后 N 条」就没有意义了。
    fn read_tail(&self, limit: usize) -> Result<Vec<RawMsg>, TransportError>;

    /// 删除一条消息；目标不存在也返回 `Ok(())`（幂等）。
    fn delete(&self, id: MsgId) -> Result<(), TransportError>;

    /// [`LogChannel::read_after`] 的排序便利版：拉取后按 `id` 升序。
    ///
    /// 默认实现就够用；适配器若本来就有序可以覆盖以避免一次多余的排序。
    /// 合并层应该优先调用这个，或在 `read_after` 之后自己做同样的排序。
    fn read_after_sorted(&self, after: MsgId, limit: usize) -> Result<Vec<RawMsg>, TransportError> {
        let mut msgs = self.read_after(after, limit)?;
        msgs.sort_unstable_by_key(|msg| msg.id);
        Ok(msgs)
    }

    /// 置顶一条消息（root 指针）。
    ///
    /// **过渡期能力**：设计 §11.9.3 把它归在 `PointerIndex`，P3 做 lease/GC 时
    /// 会拆出去。当前放在 `LogChannel` 上是为了让 `SyncBus` actor 不新增端口
    /// 参数（root/head 的发布要和 cp 发布排在同一条 actor 线程上）。
    ///
    /// 默认实现明确报“不支持”，不假装成功：没有 pin 的传输照样可以用
    /// root/head（读者退化为 tail 扫描），但调用方能从返回值看出没 pin 上。
    fn pin(&self, _id: MsgId) -> Result<(), TransportError> {
        Err(TransportError::Rejected(
            "该传输不支持 pin（root 只能靠 tail 扫描发现）".to_string(),
        ))
    }

    /// 取消置顶。默认 `Ok(())`：旧 root 解 pin 失败不该阻塞新 root。
    fn unpin(&self, _id: MsgId) -> Result<(), TransportError> {
        Ok(())
    }

    /// 读当前置顶消息（root）。没有 pin / 不支持时返回 `Ok(None)`。
    fn read_pinned(&self) -> Result<Option<RawMsg>, TransportError> {
        Ok(None)
    }
}

/// 指针消息（root / head / pinned）的读写。
///
/// 设计对应 Telegram 的「pinned message + 编辑」：root 是一条**固定消息**，
/// 每次发布快照指针时覆盖它的内容（edit），而不是不断追加新消息；否则频道
/// 尾部会被指针消息淹没。`publish_head` 则是普通追加（head 只需要最新一条，
/// 旧的自然过期）。
pub trait PointerIndex: Send + Sync {
    /// 读取 root 消息；频道里还没有 root 时返回 `Ok(None)`。
    fn read_root(&self) -> Result<Option<RawMsg>, TransportError>;

    /// 追加一条 head 指针，返回消息 id。
    fn publish_head(&self, bytes: &[u8]) -> Result<MsgId, TransportError>;

    /// 覆盖写 root 指针，返回 root 的消息 id。
    ///
    /// 实现约定：root 就是被 pin 的那条消息（`read_pinned` 应拿到同一条），
    /// 所以第二次调用是**编辑**同一条消息，id 不变。
    fn publish_root(&self, bytes: &[u8]) -> Result<MsgId, TransportError>;

    /// 读取当前 pinned 的消息；没有 pin 过时返回 `Ok(None)`。
    fn read_pinned(&self) -> Result<Option<RawMsg>, TransportError>;
}

/// 内容寻址的 Blob 存储（大段 JSON / 快照 / 附件）。
///
/// 上传返回稳定引用；同一份字节重复上传应得到同一个 `key`，从而实现天然去重。
pub trait BlobStore: Send + Sync {
    /// 上传字节，返回可回读的引用。
    fn upload(&self, bytes: &[u8]) -> Result<BlobRef, TransportError>;

    /// 按引用下载；`key` 不存在返回 [`TransportError::NotFound`]。
    fn download(&self, blob: &BlobRef) -> Result<Vec<u8>, TransportError>;
}
