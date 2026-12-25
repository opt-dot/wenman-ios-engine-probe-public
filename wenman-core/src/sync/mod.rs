//! 多设备同步 v4 的**纯核心层**（S2/S3/S4）。
//!
//! 铁律（与设计文档 §11.9 一致）：
//! - 这里不允许出现 `tauri` / `grammers` / `AppHandle` / 平台生命周期；
//! - 不直接读 `SystemTime`：时间由调用方注入（`Clock` 端口）；
//! - 只在 `bus` 里持有 `rusqlite::Connection`，且 DB 临界区不跨 `await`。
//!
//! 模块：
//! - [`codec`]：段编码（`w4s` 头 + deflate + base64url + sha 前 8 字节）
//! - [`merge`]：合并原语（LWW / G-counter / per-device register / OR-set / tombstone）
//! - [`ports`]：传输与存储端口（LogChannel / PointerIndex / BlobStore / Clock / IdGen / Notifier）
//! - [`memory`]：内存适配器（虚拟频道 + 延迟/丢包/重复/乱序/FLOOD_WAIT 注入）

pub mod bootstrap;
pub mod bus;
pub mod checkpoint;
pub mod codec;
pub mod compare;
/// 阶段 14D：内容寻址 / alias / undel 7 天 / 视频消息清理选择。
pub mod content;
/// 阶段 13B（P3-A）：删除链——远端 `del` 落到本地 v3 行（tombstone remove-wins 的落地）。
pub mod delete_chain;
/// 阶段 14A（17A 归档）：v3 兼容快照的导出/写回。
///
/// v3 读路径已经退役：运行时不调用它；只保留给「把旧 v3 快照写回」的人工回滚工具
/// （`sync_export_v3_apply`）。新代码不要 import。
pub mod archive_v3;
/// 阶段 13B（P3-A）：同步段 / 旧指针 / 已删分片的 GC（janitor，dry_run + confirm）。
pub mod gc;
/// 阶段 13B（P3-A）：单发布者租约（`w4l`）+ epoch fencing。
pub mod lease;
/// 阶段 14C：v4 本地写投影（用户写点在同一事务里立即落到 `sync_video*`）。
pub mod local_write;
pub mod memory;
pub mod merge;
pub mod ports;
pub mod projection;
/// 阶段 14A：`sync.read` 开关框架 + 旧设备 proto 门禁（本轮只检测，不切读）。
pub mod read_mode;
/// 阶段 12B-2C：切读前一次性把 v3 ↔ v4 的差抹平（冻结 v3 系统写之后跑）。
pub mod reconcile;
pub mod root_head;
