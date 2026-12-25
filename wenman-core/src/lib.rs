#![allow(dead_code, unused_imports)]

pub mod ai;
pub mod ambient;
pub mod audio;
pub mod audio_scrape;
pub mod audio_validation;
/// 列表排序键（照抄 Poweramp 的「导入时算好键存列 + 查询 `ORDER BY`」模型）。
/// 为什么不能在前端排、键怎么算，见模块头注释与 `_apk/列表排序-解包.md`。
pub mod audio_sort;
pub mod images;
/// 无声调拼音表 —— 由 `tools/gen_pinyin_table.py` 生成，**不要手改**。
pub mod pinyin;
pub mod asset;
/// 阶段 14D：远端封面的内容寻址缓存（sha256 校验 + 按 sha 落盘）。
pub mod cover_cache;
pub mod grouping;
pub mod import;
pub mod manga_change;
pub mod manga_update;
pub mod local_metadata;
pub mod metadata;
pub mod store;
/// 阶段 14A-补：代理候选 + 探测 + 自动回退（电脑代理优先，不可用时回退手机 VPN）。
pub mod proxy_pool;
/// 阶段 14A：Telegram 凭据内置到 DB（`telegram_config` 单行表）。
///
/// 以前凭据只在 `telegram.json`；一次测试清理把文件删掉，release 用户就
/// "尚未配置"。现在 DB 是权威源，文件只做首次导入和显式兼容导出。
pub mod telegram_config;
/// 多设备同步 v4 的**纯核心层**（codec / merge / 端口 / 内存适配器 / SyncBus）。
/// 不允许出现 tauri / grammers / AppHandle；见 `sync/mod.rs` 的铁律。
pub mod sync;
/// 多设备同步 v4 的本地存储层（schema v30 的 `sync_*` 表；只做 CRUD，不接业务）。
pub mod sync_store;
pub mod tag_translation;
/// 视频墙排序引擎（F1~F8 归一化 + 权重 + 置顶/隐藏规则）。
pub mod video_rank;
/// 阶段 14B：视频读路径抽象（v3 / v4 投影；书架、详情、分片、播放位置）。
pub mod video_read;
/// 阶段 17A：视频域 v4 原生本机层（schema v43；锚点/路径/封面/状态/墓碑）。
pub mod video_local;
pub mod volume_map;
pub mod wiki;
pub mod zh;
