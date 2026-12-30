//! 真实音频库 <-> v5 audio 域的对账桥（v5.1 / audio schema 2）。
//!
//! v5 engine 的 audio domain 保存跨设备同步状态；本模块负责把它和主线
//! `wenman.db` 的真实 `audio_works` / `audio_assets` 对起来：
//! - 首次运行：把本机真实音频提交为 v5 任务（uid 为稳定键）；
//! - 远端变更：把 engine 里的远端 audio 实体应用到主库；
//! - 主库本地变更：提成 `track.upsert` / `track.delete`；
//! - 每台设备维护一份 last-synced hash，避免本地/远端变化互相覆盖。
//!
//! ## v5.1 稳定专辑身份（audio schema 2）
//!
//! v5 的专辑 key 是内容哈希 `album:<sha256(kind \x1f title \x1f artist)>`：改名/换艺术家
//! 就换 key，删除后重建同名专辑还会撞旧 key 墓碑。v5.1 改为：
//!
//! - `audio_works.album_uid`（store v48 迁移）是专辑稳定身份 UUID；改名/换艺术家只改
//!   work 的字段，uid 不变；
//! - engine 里专辑实体 key = `album:<album_uid>`，fields 带 `album_uid` / `album_key` /
//!   `legacy_key`（旧 `album:<hash>`，仅诊断/迁移）+ 展示字段；
//! - 曲目实体 key 仍是稳定曲目 uid（v5 起未变），fields 改为带 `album_uid` +
//!   `album_key=album:<album_uid>`；**读旧实体时兼容 `album_key=album:<hash>`**（见下）；
//! - `audio_album_ids(legacy_key -> album_uid)` 是旧 key 迁移映射表。旧 key → uid 用确定性
//!   派生（`store::audio_album_uid_from_legacy_key`）：同一旧 key 在任意设备、任意次数都
//!   得到同一个 uid，多台设备各自离线迁移也能收敛到同一新 key；
//! - 删除后重建 / 删除之后才新建的专辑拿随机 UUIDv4（绝不复用旧 uid）：
//!   旧 key 的墓碑永久保留，旧 key 不会被新专辑“复活”；重建是新 uid/新 key。
//!
//! ## 旧 engine 状态（v5 旧 key 实体 / 墓碑）迁移策略
//!
//! 真实旧 engine 库里可能有：旧 key 的专辑实体（`album:<hash>`，无 `album_uid`）、
//! 只带旧 `album_key` 的曲目实体、旧 key 墓碑、以及改名遗留的多个旧 key 实体。
//! 迁移轮按下面规则处理（幂等，可重跑）：
//!
//! 1. **旧 key 实体（专辑）**：映射到确定性 uid 后，
//!    - 主库有该 uid 的活跃作品（含改名后同名旧 key 已不存在的情况：只有主库有该旧 key 的
//!      当前作品才采纳）、或 engine 里有曲目引用该 uid → 采纳为新 key 实体：内容按旧格式
//!      基线做三方合并（本地改了本地赢、远端改了远端赢、两边都改本地赢），写入
//!      `album:<uid>`，同时退役旧 key（提交 `album.delete <旧 key>`）；
//!    - 主库没有对应作品、也没有曲目引用（改名遗留/曲目全隐藏的空作品/别的设备已删）→
//!      **只退役旧 key**，不创建新 key 实体、不动主库、不删活跃作品；
//!    - 主库该 uid 已软删 → 本地删除赢：提交 `album.delete album:<uid>`（+ 退役旧 key），
//!      不采纳远端内容。
//! 2. **旧 key 墓碑**：只表示“这个旧 key 已退役”，**不再作为删除信号**。原因：迁移本身
//!    会给所有旧 key 打墓碑（`album.delete <旧 key>`），如果旧墓碑被当成删除，其它设备
//!    一迁移就会把自己的活跃专辑删光（或并发删除）。真正的 v5.1 删除信号是
//!    `album:<uid>` 墓碑；删除方在迁移轮把本地已软删作品映射到的 uid 补发
//!    `album.delete album:<uid>`（carry-forward），这样旧 v5 的删除也能传播到新 key。
//! 3. **旧曲目实体**（key 仍是 uid，字段带旧 `album_key`）：旧 `album_key` 映射到 uid 后
//!    重写为 v5.1 字段（`album_uid` + 新 `album_key`）；内容变化沿用旧格式基线三方合并；
//!    旧 `album_key` 指向的旧 key 由专辑侧退役。
//! 4. **旧基线**（`sync_v5_audio_bridge` 旧行）：v48 之前写入的基线是旧格式 hash，本桥给
//!    基线表加 `hash_version`：1 = 旧 v5 格式（旧 key/旧字段，含 cover_thumb），
//!    2 = v5.1 首版（album_uid 新 key，fields 仍带 cover_thumb），3 = 当前 v5.1
//!    （封面资源：fields 用 cover_sha256，无 cover_thumb/cover_full）。迁移轮用对应的旧
//!    hash 做三方比较（与旧桥算法逐字节一致，真实旧库基线已逐条核对），迁移成功后基线条目
//!    改为新 key / 新格式；旧 key 基线条目不再保留。
//!
//! ## v5.1 音频封面资源（audio schema 2 补充，2026-12-25）
//!
//! 专辑封面不再放进 fields 的 `cover_thumb`/`cover_full`（base64）：
//! - 专辑 fields 只写 `cover_sha256`（有封面 = 原图 sha256；显式清空 = `null`；旧实体缺该键
//!   时按“封面资源之前的旧格式”迁移）；
//! - 原图字节走 v5.1 媒体资源：`resources` 最多一条 `role:"cover"` 的 `ResourceRef`，
//!   本地通过 `engine.upload_resource("cover", ...)` 上传（引擎按 (role, sha) 去重），
//!   远端通过 `engine.fetch_resource()` 下载并校验 size/sha256/mime；
//! - 本地上传来源优先级：`audio_works.cover_path` 指向的原图文件（优先）→ 旧 `cover_thumb`
//!   解码（**仅用于迁移**）；远端只认资源引用 / 旧实体 `cover_thumb` 迁移，资源缺失或
//!   sha 不一致时**保留旧封面、不删作品、不推进基线**，绝不回退旧 `cover_thumb` 当新来源；
//! - 本地落盘按内容寻址：`audio_covers/sha256/<sha256>.<ext>`（共享一份文件），并把
//!   `audio_works.cover_path` 指向它；`sync_v5_audio_cover_cache` / `_cover_resource` /
//!   `_album_cover` 三张桥接表分别缓存 (路径→内容 hash)、(sha→ResourceRef)、(album_uid→引用)；
//! - `audio_works.cover_thumb` 不再由同步写入；远端新封面/清空时清掉旧 `cover_thumb`，
//!   避免旧 UI 退回旧图。本地已有的旧 `cover_thumb` 仅作为迁移来源保留（UI 迁移见报告）。
//!
//! ## 安全约束（保留 2026-12-25 审计修复）
//!
//! - 主库读取失败（打不开库/表缺失/查询出错/缺 album_uid）→ 跳过本轮，不提交 delete、
//!   不推进基线；不再用“读失败返回空”作为依据；
//! - 本地删专辑（audio_works 软删）→ 提交 track.delete + album.delete(`album:<uid>`)；
//! - engine 的 `album:<uid>` tombstone 是权威删除信号：主库还有该 uid 活跃作品就按远端
//!   删除软删（含曲目）；
//! - 精确重复判重保持收紧：必须文件大小相等且 content_hash 两侧相等（双方都为 None
//!   也算相等），不再因为任一方 hash 为空就判重复；
//! - 基线只在主库落库与 engine 提交都成功后更新；失败保留旧基线；
//! - 远端曲目落在本地已删除的专辑上：不复活该专辑，改为提交 track.delete 墓碑。

use crate::sync_audio_types::SyncAudioTrack;
use base64::Engine as _;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use wenman_core::store;
use wenman_sync_v5::model::{ResourceRef, TaskDraft};
use wenman_sync_v5::{SyncEngine, Transport};

const AUDIO_MAIN_TABLES: [&str; 2] = ["audio_works", "audio_assets"];
/// 封面资源角色（协议 v5.1 固定 `"cover"`）。
const AUDIO_COVER_ROLE: &str = "cover";
/// 内容寻址本地封面目录（相对 app_data）。
const AUDIO_COVER_SHA_DIR: &str = "audio_covers/sha256";
/// 当前基线 hash 格式：3 = 封面资源化后的 v5.1 格式（fields 含 cover_sha256，无 cover_thumb）。
const BASELINE_HASH_VERSION: u8 = 3;

// ============================================================================
// 实体
// ============================================================================

#[derive(Clone, Debug)]
struct TrackEntity {
    /// 曲目稳定 uid（v5 起未变；engine 里 track 实体的 key）。
    key: String,
    /// v5.1 稳定专辑身份。
    album_uid: String,
    /// v5.1 规范字段（`kind/album_uid/album_key/content_kind/album_title/album_artist/track`）。
    fields: Value,
    content_kind: String,
    album_title: String,
    album_artist: Option<String>,
    track: SyncAudioTrack,
}

impl TrackEntity {
    fn album_key(&self) -> String {
        format!("album:{}", self.album_uid)
    }
}

/// 本地封面字节来源：原图文件（cover_path）或旧 cover_thumb 解码（仅迁移）。
#[derive(Clone, Debug)]
enum LocalCoverSource {
    /// `cover_path` 解析后的绝对路径（原图文件）。
    File(String),
    /// 旧 `cover_thumb` / 旧远端 `cover_thumb` 解码得到的字节（迁移；未落盘前留在内存）。
    LegacyBytes(Vec<u8>),
}

/// 本地封面（原图优先；`from_original = false` 表示来自旧 160/480 thumb 的迁移）。
#[derive(Clone, Debug)]
struct LocalCover {
    content_hash: String,
    size: i64,
    mime: String,
    source: LocalCoverSource,
    from_original: bool,
}

impl LocalCover {
    fn is_original(&self) -> bool {
        self.from_original
    }
}

/// engine 专辑实体上的封面来源（v5.1 cover 资源 / 旧 cover_thumb / 显式清空）。
#[derive(Clone, Debug, Default)]
enum EngineCover {
    #[default]
    None,
    /// 显式清空：`fields.cover_sha256 = null`（即使 engine 里还残留旧 resources 也不算有封面）。
    Cleared,
    /// v5.1 cover 资源引用（可能带 `fields.cover_sha256` 期望值）。
    Resource {
        resource: ResourceRef,
        expected_sha256: Option<String>,
    },
    /// 旧线上 `cover_thumb` / `cover_full` data URL（仅迁移兼容读；不当作新来源回退）。
    LegacyDataUrl(String),
    /// `fields.cover_sha256` 非空但没有 ResourceRef：按“封面缺失”处理（不能回退旧 cover_thumb）。
    Declared { sha256: String },
}

/// 远端专辑落库时的封面动作（下载/校验在事务外完成）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum CoverAction {
    /// 保留本地 cover_path/cover_thumb（远端无封面或本地原图优先）。
    #[default]
    KeepLocal,
    /// 远端显式清空（`cover_sha256: null`）：清本地 cover_path + cover_thumb。
    ClearLocal,
    /// 用 `local_cover` 里的字节写入内容寻址本地封面（旧 thumb 迁移/远端旧实体）。
    WriteLocalBytes,
    /// 按 `engine_cover` 的 ResourceRef 下载校验并写本地封面。
    FetchResource,
}

#[derive(Clone, Debug)]
struct AlbumEntity {
    /// `album:<album_uid>`。
    key: String,
    album_uid: String,
    /// 旧 `album:<hash>`，只做诊断/迁移；新专辑为 None。
    legacy_key: Option<String>,
    /// v5.1 规范字段（`kind/album_key/album_uid/legacy_key/.../cover_sha256`）。
    fields: Value,
    content_kind: String,
    title: String,
    album_artist: Option<String>,
    year: Option<i64>,
    genre: Option<String>,
    ambient_color: Option<String>,
    /// engine 专辑实体的 cover 资源列表（`resources` 角色固定 cover；主库实体为空）。
    resources: Vec<ResourceRef>,
    /// 主库实体 / 合并实体：本地封面（原图或旧 thumb 迁移）；engine 实体为 None。
    local_cover: Option<LocalCover>,
    /// engine 实体：线上封面来源。
    engine_cover: EngineCover,
    /// 仅旧线上实体：`cover_thumb`（参与旧 v5 / v5.1 首版 hash 与迁移回退）；新格式为 None。
    legacy_cover_thumb: Option<String>,
    /// 仅旧线上实体：`cover_full`（迁移取字节时优先 cover_thumb；旧 hash 不含它）。
    legacy_cover_full: Option<String>,
    /// 线上是否仍是“封面资源之前”的旧字段格式（缺 `cover_sha256` / 带 cover_thumb|cover_full）。
    pre_cover: bool,
    /// 仅远端更新用：落库时的封面动作。
    cover_action: CoverAction,
}

/// 主库侧音频状态（只含可见曲目与至少有一条可见曲目的活跃专辑）。
#[derive(Default)]
struct AudioState {
    tracks: HashMap<String, TrackEntity>,
    albums: HashMap<String, AlbumEntity>,
}

#[derive(Clone, Debug)]
struct RowStatus {
    deleted_at: Option<i64>,
    duplicate_of: Option<i64>,
}

/// 主库音频读取结果：只有全部查询成功才返回，任一失败都是 Err（本轮跳过）。
struct MainAudio {
    state: AudioState,
    row_status: HashMap<String, RowStatus>,
    /// 所有带 album_uid 的 audio_works 行（含已软删）：uid -> [(work_id, deleted)]
    work_rows: HashMap<String, Vec<(i64, bool)>>,
    /// 由远端同步落地创建的专辑 uid（本机来源标签为 remote）。
    remote_album_uids: HashSet<String>,
    /// 由远端同步落地创建的曲目 uid（本机来源标签为 remote）。
    remote_track_uids: HashSet<String>,
}

/// engine 侧音频状态（已规范化为 v5.1 身份，同时保留旧格式信息用于迁移）。
#[derive(Default)]
struct EngineAudio {
    /// key = 曲目 uid；fields 已规范化为 v5.1。
    tracks: HashMap<String, TrackEntity>,
    /// key = `album:<album_uid>`；fields 已规范化为 v5.1。
    albums: HashMap<String, AlbumEntity>,
    /// 规范化的墓碑 key：曲目 uid + `album:<album_uid>`。
    tombstones: HashSet<String>,
    /// 旧式曲目实体（无 `album_uid`）：迁移以旧格式 hash 比较。
    track_wire_legacy: HashSet<String>,
    /// 需要在线上重写为 v5.1 字段的曲目（旧式，或 `album_key` 不是 `album:<uid>`）。
    track_needs_rewrite: HashSet<String>,
    /// 旧式专辑实体（无 `album_uid`）：`album:<uid>` -> 旧 key。仅当该旧实体被采纳为
    /// 规范化实体时记录。
    album_wire_legacy: BTreeMap<String, String>,
    /// 需要重写为 v5.1 新 key/字段的专辑（旧式，或 engine key/album_key 不是新 key）。
    album_needs_rewrite: BTreeSet<String>,
    /// engine 里仍存在的旧 key 专辑实体（迁移后要退役为墓碑）。
    old_album_entity_keys: BTreeSet<String>,
    /// engine 里的旧 key 专辑墓碑：旧 key -> uid（仅“已退役”标记，不是删除信号）。
    old_album_tombstone_keys: BTreeMap<String, String>,
    /// uid -> 该 uid 名下的旧 key（实体 + 墓碑）。
    old_keys_by_uid: HashMap<String, Vec<String>>,
    /// engine 曲目引用到的 album_uid 集合（决定无本地作品的旧专辑实体是否被采纳）。
    track_album_uids: HashSet<String>,
}

#[derive(Default, Debug, serde::Serialize)]
pub struct AudioBridgeReport {
    pub local_track_upserts: usize,
    pub local_album_upserts: usize,
    pub local_track_deletes: usize,
    pub local_album_deletes: usize,
    pub remote_track_upserts: usize,
    pub remote_album_upserts: usize,
    pub remote_track_deletes: usize,
    pub remote_album_deletes: usize,
    pub conflicts: usize,
    pub baseline_rows: usize,
    pub skipped: bool,
    /// v5.1：本次桥接给新建作品分配的随机 album_uid 数量。
    pub album_uids_assigned: usize,
    /// v5.1：本次从旧式 track 字段迁移为 v5.1 字段的曲目数。
    pub migrated_legacy_tracks: usize,
    /// v5.1：本次从旧 `album:<hash>` 实体迁移为新 key 实体的专辑数。
    pub migrated_legacy_albums: usize,
    /// v5.1：本次退役（提交 `album.delete <旧 key>`）的旧专辑 key 数。
    /// 以 `local_` 开头：`sync_v5::local_bridge_submitted` 统计待提交时会自动计入。
    pub local_legacy_album_key_retires: usize,
    /// v5.1：远端曲目落在本地已删除专辑上、改为提交 track.delete 的数量。
    pub remote_track_skipped_deleted_album: usize,
    /// v5.1 封面：本次真正调用 `upload_resource` 上传的新 cover 资源数（缓存命中不计）。
    pub cover_uploads: usize,
    /// v5.1 封面：本次真正从媒体频道 `fetch_resource` 下载的 cover 资源数（同轮 sha 命中缓存不计）。
    pub cover_downloads: usize,
    /// v5.1 封面：本次远端显式清空并清掉本地封面的专辑数。
    pub cover_cleared: usize,
    /// v5.1 封面：本次从旧 `cover_thumb` 解码迁移成 cover 资源的专辑数。
    pub migrated_legacy_covers: usize,
    /// v5.1 封面：远端资源缺失/错 sha 而保留旧封面、跳过该专辑的次数。
    pub cover_deferred: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn skipped_report(message: String) -> AudioBridgeReport {
    eprintln!("wenman: v5 音频桥跳过本轮：{message}");
    AudioBridgeReport {
        skipped: true,
        error: Some(message),
        ..Default::default()
    }
}

// ============================================================================
// 小工具
// ============================================================================

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    format!("{:x}", hasher.finalize())
}

fn legacy_album_key(content_kind: &str, title: &str, album_artist: Option<&str>) -> String {
    store::audio_album_legacy_key(content_kind, title, album_artist)
}

fn hash_fields(fields: &Value) -> String {
    sha256_hex(
        serde_json::to_string(fields)
            .unwrap_or_default()
            .as_bytes(),
    )
}

fn is_test_key(key: &str) -> bool {
    key.starts_with("v5-test") || key.starts_with("v5all-")
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

// ============================================================================
// 实体构造 / 规范化字段 / hash
// ============================================================================

fn make_track_entity(
    key: &str,
    album_uid: &str,
    content_kind: &str,
    album_title: &str,
    album_artist: Option<&str>,
    track: SyncAudioTrack,
) -> TrackEntity {
    let album_key = format!("album:{album_uid}");
    let fields = json!({
        "kind": "track",
        "album_uid": album_uid,
        "album_key": album_key,
        "content_kind": content_kind,
        "album_title": album_title,
        "album_artist": album_artist,
        "track": track,
    });
    TrackEntity {
        key: key.to_string(),
        album_uid: album_uid.to_string(),
        fields,
        content_kind: content_kind.to_string(),
        album_title: album_title.to_string(),
        album_artist: album_artist.map(str::to_string),
        track,
    }
}

#[allow(clippy::too_many_arguments)]
fn make_album_entity(
    album_uid: &str,
    legacy_key: Option<&str>,
    content_kind: &str,
    title: &str,
    album_artist: Option<&str>,
    year: Option<i64>,
    genre: Option<String>,
    ambient_color: Option<String>,
    cover_sha256: Option<&str>,
) -> AlbumEntity {
    let key = format!("album:{album_uid}");
    let fields = json!({
        "kind": "album",
        "album_key": key,
        "album_uid": album_uid,
        "legacy_key": legacy_key,
        "content_kind": content_kind,
        "title": title,
        "album_artist": album_artist,
        "year": year,
        "genre": genre,
        "ambient_color": ambient_color,
        "cover_sha256": cover_sha256,
    });
    AlbumEntity {
        key,
        album_uid: album_uid.to_string(),
        legacy_key: legacy_key.map(str::to_string),
        fields,
        content_kind: content_kind.to_string(),
        title: title.to_string(),
        album_artist: album_artist.map(str::to_string),
        year,
        genre,
        ambient_color,
        resources: Vec::new(),
        local_cover: None,
        engine_cover: EngineCover::None,
        legacy_cover_thumb: None,
        legacy_cover_full: None,
        pre_cover: false,
        cover_action: CoverAction::KeepLocal,
    }
}

/// 更新专辑 fields 的 `cover_sha256`（`None` 写显式 `null` = 清空封面）。
fn set_album_cover_sha(entity: &mut AlbumEntity, cover_sha256: Option<&str>) {
    if let Some(object) = entity.fields.as_object_mut() {
        object.insert(
            "cover_sha256".to_string(),
            match cover_sha256 {
                Some(value) => Value::String(value.to_string()),
                None => Value::Null,
            },
        );
    }
}

/// v5.1 规范曲目 hash（含 album_uid / 新 album_key）。
fn track_hash(entity: &TrackEntity) -> String {
    hash_fields(&entity.fields)
}

/// v5.1 规范专辑 hash（封面资源化格式：含 album_uid / legacy_key / 新 key / cover_sha256，
/// 不含 cover_thumb/cover_full；resources 的 channel/message_id 不参与，保证多端各自上传
/// 同一内容也能收敛到同一 hash 基线）。
fn album_hash(entity: &AlbumEntity) -> String {
    hash_fields(&entity.fields)
}

/// v5.1 首版（task-8，封面仍为 cover_thumb）专辑 hash：只用于兼容迁移 `hash_version=2`
/// 基线，避免升级后把“仅封面格式变化”误判成两边都改。
fn album_hash_v2(entity: &AlbumEntity) -> String {
    let fields = json!({
        "kind": "album",
        "album_key": entity.key,
        "album_uid": entity.album_uid,
        "legacy_key": entity.legacy_key,
        "content_kind": entity.content_kind,
        "title": entity.title,
        "album_artist": entity.album_artist,
        "year": entity.year,
        "genre": entity.genre,
        "ambient_color": entity.ambient_color,
        "cover_thumb": entity.legacy_cover_thumb,
    });
    hash_fields(&fields)
}

/// 旧 v5 曲目 hash：字段集合与旧桥 `canonical_track_fields` 逐字节一致。
///
/// 旧 `album_key` 只由曲目自己的 `content_kind/album_title/album_artist` 计算
/// （旧桥 `engine_state` 与 `canonical_track_fields` 都是这样重算的）。
fn legacy_track_hash(entity: &TrackEntity) -> String {
    let album_key = legacy_album_key(
        &entity.content_kind,
        &entity.album_title,
        entity.album_artist.as_deref(),
    );
    let fields = json!({
        "kind": "track",
        "album_key": album_key,
        "content_kind": entity.content_kind,
        "album_title": entity.album_title,
        "album_artist": entity.album_artist,
        "track": entity.track,
    });
    hash_fields(&fields)
}

/// 旧 v5 专辑 hash：字段集合与旧桥 `canonical_album_fields` 逐字节一致。
fn legacy_album_hash(entity: &AlbumEntity) -> String {
    let album_key = legacy_album_key(
        &entity.content_kind,
        &entity.title,
        entity.album_artist.as_deref(),
    );
    let fields = json!({
        "kind": "album",
        "album_key": album_key,
        "content_kind": entity.content_kind,
        "title": entity.title,
        "album_artist": entity.album_artist,
        "year": entity.year,
        "genre": entity.genre,
        "ambient_color": entity.ambient_color,
        "cover_thumb": entity.legacy_cover_thumb,
    });
    hash_fields(&fields)
}

/// 首次接入（无基线）曲目合并：engine 的专辑身份/曲目字段优先，本地非空字段补空。
fn merge_initial_track(main: &TrackEntity, engine: &TrackEntity) -> TrackEntity {
    let mut track = engine.track.clone();
    if track.format.is_none() {
        track.format = main.track.format.clone();
    }
    if track.title.is_none() {
        track.title = main.track.title.clone();
    }
    if track.artist.is_none() {
        track.artist = main.track.artist.clone();
    }
    if track.disc_no.is_none() {
        track.disc_no = main.track.disc_no;
    }
    if track.track_no.is_none() {
        track.track_no = main.track.track_no;
    }
    if track.duration_secs.is_none() {
        track.duration_secs = main.track.duration_secs;
    }
    if track.sample_rate.is_none() {
        track.sample_rate = main.track.sample_rate;
    }
    if track.bit_depth.is_none() {
        track.bit_depth = main.track.bit_depth;
    }
    if track.channels.is_none() {
        track.channels = main.track.channels;
    }
    if track.bitrate_kbps.is_none() {
        track.bitrate_kbps = main.track.bitrate_kbps;
    }
    if track.lyrics.as_deref().map(str::trim).unwrap_or("").is_empty() {
        track.lyrics = main.track.lyrics.clone();
    }
    if track
        .content_hash
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .is_empty()
    {
        track.content_hash = main.track.content_hash.clone();
    }
    if track.song_key.as_deref().map(str::trim).unwrap_or("").is_empty() {
        track.song_key = main.track.song_key.clone();
    }
    // 同一个 album_uid 下，track 实体里冗余的专辑展示字段以本地作品为准（本地不是
    // 占位名时）。否则作品被刮削改名后，旧 track 实体永远带着「未知专辑」：两边
    // hash 对不齐 → 无基线 → 每轮都把远端旧 track 写回本地并反复刷新 updated_at，
    // 本地新改的歌词也会被清掉。专辑改名后要让 track 侧发布一次新字段。
    let (content_kind, album_title, album_artist) = if main.album_uid == engine.album_uid {
        let main_title = main.album_title.trim();
        let engine_title = engine.album_title.trim();
        let main_placeholder = main_title.is_empty() || main_title == "未知专辑";
        let engine_placeholder = engine_title.is_empty() || engine_title == "未知专辑";
        if !main_placeholder || engine_placeholder {
            (
                main.content_kind.clone(),
                main.album_title.clone(),
                main.album_artist
                    .clone()
                    .or_else(|| engine.album_artist.clone()),
            )
        } else {
            (
                engine.content_kind.clone(),
                engine.album_title.clone(),
                engine.album_artist.clone(),
            )
        }
    } else {
        (
            engine.content_kind.clone(),
            engine.album_title.clone(),
            engine.album_artist.clone(),
        )
    };
    make_track_entity(
        &engine.key,
        &engine.album_uid,
        &content_kind,
        &album_title,
        album_artist.as_deref(),
        track,
    )
}

/// 首次接入（无基线）专辑元数据合并：engine 的身份/展示字段优先，本地非空字段补空；
/// 封面由调用方按“本地原图优先 / 旧 thumb 仅迁移”的规则再挂上。
fn merge_initial_album_meta(main: &AlbumEntity, engine: &AlbumEntity) -> AlbumEntity {
    make_album_entity(
        &engine.album_uid,
        engine.legacy_key.as_deref().or(main.legacy_key.as_deref()),
        &engine.content_kind,
        &engine.title,
        engine.album_artist.as_deref(),
        engine.year.or(main.year),
        engine.genre.clone().or_else(|| main.genre.clone()),
        engine
            .ambient_color
            .clone()
            .or_else(|| main.ambient_color.clone()),
        None,
    )
}

// ============================================================================
// v5.1 封面资源：本地内容寻址缓存 / 上传 / 下载校验
// ============================================================================

/// 桥接层封面缓存表（纯本机辅助，不参与同步协议）：
/// - `sync_v5_audio_cover_cache`：本地路径 → (size, mtime, sha256)，文件没变就不重读重算；
/// - `sync_v5_audio_cover_resource`：文件内容 sha256 → 已上传的 cover ResourceRef（去重复用）；
/// - `sync_v5_audio_album_cover`：album_uid → 当前 cover ResourceRef（回答“这个专辑用哪个资源”）。
fn ensure_cover_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS sync_v5_audio_cover_cache (
            path TEXT PRIMARY KEY,
            size INTEGER NOT NULL,
            mtime_ns INTEGER NOT NULL,
            content_hash TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS sync_v5_audio_cover_resource (
            content_hash TEXT PRIMARY KEY,
            size INTEGER NOT NULL,
            mime TEXT NOT NULL,
            channel TEXT NOT NULL,
            message_id INTEGER NOT NULL,
            sha256 TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS sync_v5_audio_album_cover (
            album_uid TEXT PRIMARY KEY,
            content_hash TEXT NOT NULL,
            mime TEXT NOT NULL,
            channel TEXT NOT NULL,
            message_id INTEGER NOT NULL,
            size INTEGER NOT NULL,
            sha256 TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );",
    )
    .map_err(|error| format!("创建 v5 音频封面缓存表失败：{error}"))
}

fn cover_mime_for_path(path: &str) -> &'static str {
    let ext = Path::new(path)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("jpg")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => "image/jpeg",
    }
}

fn cover_extension(mime: &str) -> &'static str {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "jpg",
    }
}

fn decode_data_url(data_url: &str) -> Option<(String, Vec<u8>)> {
    let rest = data_url.trim().strip_prefix("data:")?;
    let (meta, body) = rest.split_once(',')?;
    let mime = meta.split(';').next()?.trim().to_string();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(body.trim())
        .ok()?;
    Some((mime, bytes))
}

fn file_mtime_ns(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// `audio_works.cover_path` 约定是相对 app_data 的路径；绝对路径也兼容（测试/旧数据）。
fn resolve_stored_path(app_data: &Path, stored: &str) -> PathBuf {
    let path = Path::new(stored);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        app_data.join(path)
    }
}

fn content_addressed_rel(sha256: &str, mime: &str) -> String {
    format!(
        "{AUDIO_COVER_SHA_DIR}/{sha256}.{}",
        cover_extension(mime)
    )
}

/// 读本地原图文件（`cover_path`）：带 (size, mtime, hash) 缓存，文件没变不重读重算。
/// 只认文件；不再从 `cover_thumb` 生成新的原图文件（旧 thumb 由迁移路径单独处理）。
fn file_local_cover(conn: &Connection, app_data: &Path, stored_path: &str) -> Option<LocalCover> {
    let stored_path = stored_path.trim();
    if stored_path.is_empty() {
        return None;
    }
    let abs = resolve_stored_path(app_data, stored_path);
    let meta = fs::metadata(&abs).ok()?;
    if !meta.is_file() {
        return None;
    }
    let stat_size = meta.len() as i64;
    if stat_size <= 0 {
        return None;
    }
    let mtime_ns = file_mtime_ns(&meta);
    let mime = cover_mime_for_path(stored_path).to_string();
    let cached: Option<(i64, i64, String)> = conn
        .query_row(
            "SELECT size, mtime_ns, content_hash FROM sync_v5_audio_cover_cache WHERE path = ?1",
            params![stored_path],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .ok()
        .flatten();
    if let Some((size, mtime, hash)) = cached {
        if size == stat_size && mtime == mtime_ns && !hash.is_empty() {
            return Some(LocalCover {
                content_hash: hash,
                size,
                mime,
                source: LocalCoverSource::File(abs.to_string_lossy().to_string()),
                from_original: true,
            });
        }
    }
    let bytes = fs::read(&abs).ok()?;
    if bytes.is_empty() {
        return None;
    }
    let hash = sha256_hex(&bytes);
    let _ = conn.execute(
        "INSERT INTO sync_v5_audio_cover_cache(path, size, mtime_ns, content_hash, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(path) DO UPDATE SET
             size = excluded.size, mtime_ns = excluded.mtime_ns,
             content_hash = excluded.content_hash, updated_at = excluded.updated_at",
        params![stored_path, stat_size, mtime_ns, hash, store::now_ms()],
    );
    Some(LocalCover {
        content_hash: hash,
        size: stat_size,
        mime,
        source: LocalCoverSource::File(abs.to_string_lossy().to_string()),
        from_original: true,
    })
}

/// 旧 `cover_thumb`（data URL）解码成迁移用封面字节。**只在没有原图文件时使用**。
fn legacy_thumb_cover(cover_thumb: Option<&str>) -> Option<LocalCover> {
    let data_url = cover_thumb?.trim();
    if !data_url.starts_with("data:") {
        return None;
    }
    let (raw_mime, bytes) = decode_data_url(data_url)?;
    if bytes.is_empty() {
        return None;
    }
    let mime = if raw_mime.starts_with("image/") {
        raw_mime
    } else {
        "image/jpeg".to_string()
    };
    let content_hash = sha256_hex(&bytes);
    Some(LocalCover {
        content_hash,
        size: bytes.len() as i64,
        mime,
        source: LocalCoverSource::LegacyBytes(bytes),
        from_original: false,
    })
}

/// 主库某作品的本地封面：优先 `cover_path` 原图文件；文件缺失/为空时退回旧 `cover_thumb`
/// 解码（仅迁移来源，`from_original=false`）。
fn local_cover_for_work(
    conn: &Connection,
    app_data: &Path,
    cover_path: Option<&str>,
    cover_thumb: Option<&str>,
) -> Option<LocalCover> {
    if let Some(path) = cover_path {
        if let Some(cover) = file_local_cover(conn, app_data, path) {
            return Some(cover);
        }
    }
    legacy_thumb_cover(cover_thumb)
}

fn cover_bytes_for(cover: &LocalCover) -> Result<Vec<u8>, String> {
    let bytes = match &cover.source {
        LocalCoverSource::File(path) => {
            fs::read(path).map_err(|error| format!("读取本地封面失败：{error}"))?
        }
        LocalCoverSource::LegacyBytes(bytes) => bytes.clone(),
    };
    if bytes.is_empty() {
        return Err("本地封面为空".to_string());
    }
    if bytes.len() as i64 != cover.size {
        return Err(format!(
            "本地封面大小已变化（期望 {}，实际 {}）",
            cover.size,
            bytes.len()
        ));
    }
    let sha = sha256_hex(&bytes);
    if sha != cover.content_hash {
        return Err(format!(
            "本地封面内容已变化（期望 {}，实际 {sha}）",
            cover.content_hash
        ));
    }
    Ok(bytes)
}

/// 把原图字节写入内容寻址本地文件 `audio_covers/sha256/<sha>.<ext>`（一份图只存一份）。
/// 返回相对 app_data 的路径（写入 `audio_works.cover_path`）。
fn write_content_addressed_cover(
    conn: &Connection,
    app_data: &Path,
    bytes: &[u8],
    mime: &str,
    content_hash: &str,
) -> Result<String, String> {
    if bytes.is_empty() {
        return Err("封面字节为空".to_string());
    }
    let sha = sha256_hex(bytes);
    if sha != content_hash {
        return Err(format!(
            "封面内容 sha 不一致：期望 {content_hash}，实际 {sha}"
        ));
    }
    let rel = content_addressed_rel(content_hash, mime);
    let abs = resolve_stored_path(app_data, &rel);
    let existing_ok = fs::metadata(&abs)
        .ok()
        .map(|meta| meta.is_file() && meta.len() == bytes.len() as u64)
        .unwrap_or(false);
    if !existing_ok {
        if let Some(parent) = abs.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("创建封面缓存目录失败：{error}"))?;
        }
        let temp = abs.with_file_name(format!(
            ".tmp-{}-{}",
            std::process::id(),
            store::now_ms()
        ));
        fs::write(&temp, bytes).map_err(|error| format!("写入封面临时文件失败：{error}"))?;
        if abs.exists() {
            let _ = fs::remove_file(&abs);
        }
        fs::rename(&temp, &abs).map_err(|error| {
            let _ = fs::remove_file(&temp);
            format!("替换封面缓存文件失败：{error}")
        })?;
    }
    let file_meta =
        fs::metadata(&abs).map_err(|error| format!("读取封面缓存文件信息失败：{error}"))?;
    conn.execute(
        "INSERT INTO sync_v5_audio_cover_cache(path, size, mtime_ns, content_hash, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(path) DO UPDATE SET
             size = excluded.size, mtime_ns = excluded.mtime_ns,
             content_hash = excluded.content_hash, updated_at = excluded.updated_at",
        params![
            rel,
            bytes.len() as i64,
            file_mtime_ns(&file_meta),
            content_hash,
            store::now_ms()
        ],
    )
    .map_err(|error| format!("更新封面缓存失败：{error}"))?;
    Ok(rel)
}

/// 旧 `cover_thumb` 迁移：把解码出的字节落内容寻址文件；若该专辑还没有原图路径，
/// 回填 `cover_path`（不覆盖已有原图；不改写 cover_thumb，留给旧 UI 后续迁移）。
fn persist_legacy_cover_file(
    conn: &Connection,
    app_data: &Path,
    album_uid: &str,
    cover: &LocalCover,
) -> Result<(), String> {
    let bytes = cover_bytes_for(cover)?;
    let rel = write_content_addressed_cover(conn, app_data, &bytes, &cover.mime, &cover.content_hash)?;
    if let Some((work_id, false)) = store::audio_work_row_by_album_uid(conn, album_uid)
        .map_err(|error| format!("查音频作品失败：{error}"))?
    {
        let current: Option<String> = conn
            .query_row(
                "SELECT cover_path FROM audio_works WHERE id = ?1",
                params![work_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| format!("读取作品封面路径失败：{error}"))?
            .flatten();
        // 当前 cover_path 为空，或指向的文件已不存在/不可读（例如旧库只有字符串但文件丢了）时，
        // 回填成刚写出的内容寻址文件；已有可用原图文件时不覆盖。
        let current_valid = current
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| resolve_stored_path(app_data, value).is_file())
            .unwrap_or(false);
        if !current_valid {
            conn.execute(
                "UPDATE audio_works SET cover_path = ?2, updated_at = ?3 WHERE id = ?1",
                params![work_id, rel, store::now_ms()],
            )
            .map_err(|error| format!("回填封面路径失败：{error}"))?;
        }
    }
    Ok(())
}

fn validate_cover_resource(resource: &ResourceRef) -> Result<(String, String), String> {
    if resource.role != AUDIO_COVER_ROLE {
        return Err(format!("封面资源 role 非 cover：{}", resource.role));
    }
    if resource.channel.trim().is_empty() {
        return Err("封面资源缺少 channel".to_string());
    }
    if resource.message_id <= 0 {
        return Err(format!("封面资源 message_id 非法：{}", resource.message_id));
    }
    if resource.size == 0 {
        return Err("封面资源 size 为 0".to_string());
    }
    let sha256 = resource
        .sha256
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "封面资源缺少 sha256".to_string())?
        .to_string();
    let mime = resource
        .mime
        .clone()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "image/jpeg".to_string());
    if !mime.to_ascii_lowercase().starts_with("image/") {
        return Err(format!("封面资源 mime 非图片：{mime}"));
    }
    Ok((sha256, mime))
}

/// 按内容 sha 复用已上传的 cover 资源引用（不重读文件、不重传）。
fn cached_cover_resource(conn: &Connection, content_hash: &str) -> Result<Option<ResourceRef>, String> {
    let row: Option<(i64, String, String, i64, String)> = conn
        .query_row(
            "SELECT size, mime, channel, message_id, sha256
             FROM sync_v5_audio_cover_resource WHERE content_hash = ?1",
            params![content_hash],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(|error| format!("读取本地封面资源缓存失败：{error}"))?;
    Ok(match row {
        Some((size, mime, channel, message_id, sha256))
            if size > 0
                && !channel.trim().is_empty()
                && message_id > 0
                && sha256 == content_hash =>
        {
            Some(ResourceRef {
                role: AUDIO_COVER_ROLE.to_string(),
                part_no: None,
                copy_no: None,
                channel,
                message_id,
                size: size as u64,
                sha256: Some(sha256),
                mime: Some(mime),
            })
        }
        _ => None,
    })
}

fn store_cover_resource(
    conn: &Connection,
    content_hash: &str,
    resource: &ResourceRef,
    default_mime: &str,
) -> Result<(), String> {
    let (sha256, _mime) = validate_cover_resource(resource)?;
    let mime = resource
        .mime
        .clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            if default_mime.trim().is_empty() {
                "image/jpeg".to_string()
            } else {
                default_mime.to_string()
            }
        });
    conn.execute(
        "INSERT INTO sync_v5_audio_cover_resource
            (content_hash, size, mime, channel, message_id, sha256, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(content_hash) DO UPDATE SET
             size = excluded.size, mime = excluded.mime, channel = excluded.channel,
             message_id = excluded.message_id, sha256 = excluded.sha256,
             updated_at = excluded.updated_at",
        params![
            content_hash,
            resource.size as i64,
            mime,
            resource.channel.as_str(),
            resource.message_id,
            sha256,
            store::now_ms()
        ],
    )
    .map_err(|error| format!("写入本地封面资源缓存失败：{error}"))?;
    Ok(())
}

fn store_album_cover(
    conn: &Connection,
    album_uid: &str,
    content_hash: &str,
    resource: &ResourceRef,
) -> Result<(), String> {
    let (sha256, mime) = validate_cover_resource(resource)?;
    conn.execute(
        "INSERT INTO sync_v5_audio_album_cover
            (album_uid, content_hash, mime, channel, message_id, size, sha256, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(album_uid) DO UPDATE SET
             content_hash = excluded.content_hash, mime = excluded.mime,
             channel = excluded.channel, message_id = excluded.message_id,
             size = excluded.size, sha256 = excluded.sha256, updated_at = excluded.updated_at",
        params![
            album_uid,
            content_hash,
            mime,
            resource.channel.as_str(),
            resource.message_id,
            resource.size as i64,
            sha256,
            store::now_ms()
        ],
    )
    .map_err(|error| format!("写入专辑封面映射失败：{error}"))?;
    Ok(())
}

fn clear_album_cover(conn: &Connection, album_uid: &str) -> Result<(), String> {
    conn.execute(
        "DELETE FROM sync_v5_audio_album_cover WHERE album_uid = ?1",
        params![album_uid],
    )
    .map_err(|error| format!("清理专辑封面映射失败：{error}"))?;
    Ok(())
}

/// 确保本地封面已上传为 v5.1 cover 资源并写入缓存，返回 `(ResourceRef, 是否新上传)`。
/// 同一内容（sha256）只上传一次；缓存命中时完全不读盘。
fn resolve_local_cover_resource<T: Transport>(
    engine: &mut SyncEngine<T>,
    conn: &Connection,
    album_uid: &str,
    cover: &LocalCover,
) -> Result<(ResourceRef, bool), String> {
    if let Some(resource) = cached_cover_resource(conn, &cover.content_hash)? {
        store_album_cover(conn, album_uid, &cover.content_hash, &resource)?;
        return Ok((resource, false));
    }
    let bytes = cover_bytes_for(cover)?;
    let sha = sha256_hex(&bytes);
    if sha != cover.content_hash {
        return Err(format!(
            "本地封面内容在同步过程中发生变化：期望 {}，实际 {sha}",
            cover.content_hash
        ));
    }
    let mime = if cover.mime.trim().is_empty() {
        "image/jpeg".to_string()
    } else {
        cover.mime.clone()
    };
    let name = format!("cover-{sha}.{}", cover_extension(&mime));
    let resource = engine
        .upload_resource(AUDIO_COVER_ROLE, &name, &mime, bytes)
        .map_err(|error| format!("上传封面资源失败：{error}"))?;
    if resource.sha256.as_deref() != Some(sha.as_str()) {
        return Err(format!(
            "封面资源 hash 不一致：期望 {sha}，实际 {:?}",
            resource.sha256
        ));
    }
    store_cover_resource(conn, &sha, &resource, &mime)?;
    store_album_cover(conn, album_uid, &sha, &resource)?;
    Ok((resource, true))
}

/// 为即将提交的本地专辑 upsert 准备封面：上传/复用 cover 资源，写 fields.cover_sha256 与
/// resources；旧 `cover_thumb` 迁移来源同时落内容寻址文件并回填 cover_path。
/// 返回 `(是否新上传, 是否来自旧 cover_thumb 迁移)`。
fn prepare_local_album_cover<T: Transport>(
    engine: &mut SyncEngine<T>,
    conn: &Connection,
    app_data: &Path,
    entity: &mut AlbumEntity,
) -> Result<(bool, bool), String> {
    let mut uploaded = false;
    let mut migrated = false;
    let mut resource: Option<ResourceRef> = None;
    let mut cover_sha: Option<String> = None;
    if let Some(cover) = entity.local_cover.clone() {
        let (res, did_upload) =
            resolve_local_cover_resource(engine, conn, &entity.album_uid, &cover)?;
        uploaded = did_upload;
        if !cover.is_original() {
            migrated = true;
            persist_legacy_cover_file(conn, app_data, &entity.album_uid, &cover)?;
        }
        cover_sha = Some(cover.content_hash.clone());
        resource = Some(res);
    } else {
        match entity.engine_cover.clone() {
            EngineCover::Resource {
                resource: res,
                expected_sha256,
            } => {
                let (sha, mime) = validate_cover_resource(&res)?;
                if let Some(expected) = expected_sha256
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    if expected != sha {
                        return Err(format!(
                            "专辑 {} 的 cover_sha256 与资源 sha256 不一致",
                            entity.key
                        ));
                    }
                }
                store_cover_resource(conn, &sha, &res, &mime)?;
                store_album_cover(conn, &entity.album_uid, &sha, &res)?;
                cover_sha = Some(sha);
                resource = Some(res);
            }
            EngineCover::LegacyDataUrl(data_url) => {
                let cover = legacy_thumb_cover(Some(&data_url))
                    .ok_or_else(|| "旧 cover_thumb 无法解码".to_string())?;
                let (res, did_upload) =
                    resolve_local_cover_resource(engine, conn, &entity.album_uid, &cover)?;
                uploaded = did_upload;
                migrated = true;
                persist_legacy_cover_file(conn, app_data, &entity.album_uid, &cover)?;
                cover_sha = Some(cover.content_hash.clone());
                resource = Some(res);
            }
            EngineCover::Cleared | EngineCover::None => {
                clear_album_cover(conn, &entity.album_uid)?;
            }
            EngineCover::Declared { sha256 } => {
                return Err(format!(
                    "专辑 {} 声明 cover_sha256={sha256} 但缺少 cover ResourceRef",
                    entity.key
                ));
            }
        }
    }
    set_album_cover_sha(entity, cover_sha.as_deref());
    entity.resources = resource.into_iter().collect();
    Ok((uploaded, migrated))
}

// ============================================================================
// 主库读取
// ============================================================================

fn missing_audio_tables(conn: &Connection) -> Result<Vec<String>, String> {
    let mut missing = Vec::new();
    for table in AUDIO_MAIN_TABLES {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                params![table],
                |row| row.get(0),
            )
            .map_err(|error| format!("检查主库表 {table} 失败：{error}"))?;
        if exists == 0 {
            missing.push(table.to_string());
        }
    }
    Ok(missing)
}

/// 读取主库音频状态（显式 Result）：表缺失、查询出错、缺 album_uid 都返回 Err，
/// 调用方跳过本轮（不删、不推进基线）。
fn read_main_audio(db_path: &Path) -> Result<MainAudio, String> {
    let conn = store::open_db(db_path)
        .map_err(|error| format!("打开主库音频桥接数据库失败：{error}"))?;
    let app_data = db_path.parent().map(Path::to_path_buf).unwrap_or_default();
    read_main_audio_with_conn(&conn, &app_data)
}

fn read_main_audio_with_conn(conn: &Connection, app_data: &Path) -> Result<MainAudio, String> {
    let missing = missing_audio_tables(conn)?;
    if !missing.is_empty() {
        return Err(format!("主库缺少音频表：{}", missing.join("、")));
    }
    // 旧 key 逆查表：album_uid -> legacy_key（实体 fields 的 legacy_key 来源）。
    let mut uid_to_legacy: HashMap<String, String> = HashMap::new();
    {
        let mut statement = conn
            .prepare("SELECT album_uid, legacy_key FROM audio_album_ids")
            .map_err(|error| format!("读取 v5 音频旧 key 映射表失败：{error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| format!("读取 v5 音频旧 key 映射表失败：{error}"))?;
        for row in rows {
            let (uid, legacy) =
                row.map_err(|error| format!("读取 v5 音频旧 key 映射行失败：{error}"))?;
            uid_to_legacy.insert(uid, legacy);
        }
    }

    let mut state = AudioState::default();
    let mut work_rows: HashMap<String, Vec<(i64, bool)>> = HashMap::new();
    let mut album_track_counts: HashMap<String, usize> = HashMap::new();

    {
        let mut statement = conn
            .prepare(
                "SELECT id, content_kind, title, album_artist, year, genre, ambient_color,
                        cover_thumb, deleted_at, album_uid, cover_path
                 FROM audio_works
                 ORDER BY content_kind, IFNULL(album_artist, ''), title, id",
            )
            .map_err(|error| format!("读取主库音频专辑失败：{error}"))?;
        let mut rows = statement
            .query([])
            .map_err(|error| format!("读取主库音频专辑失败：{error}"))?;
        while let Some(row) = rows
            .next()
            .map_err(|error| format!("读取主库音频专辑行失败：{error}"))?
        {
            let id: i64 = row.get(0).map_err(|e| format!("读取音频专辑字段失败：{e}"))?;
            let content_kind: String = row.get(1).map_err(|e| format!("读取音频专辑字段失败：{e}"))?;
            let title: String = row.get(2).map_err(|e| format!("读取音频专辑字段失败：{e}"))?;
            let album_artist: Option<String> = row.get(3).map_err(|e| format!("读取音频专辑字段失败：{e}"))?;
            let year: Option<i64> = row.get(4).map_err(|e| format!("读取音频专辑字段失败：{e}"))?;
            let genre: Option<String> = row.get(5).map_err(|e| format!("读取音频专辑字段失败：{e}"))?;
            let ambient_color: Option<String> = row.get(6).map_err(|e| format!("读取音频专辑字段失败：{e}"))?;
            let cover_thumb: Option<String> = row.get(7).map_err(|e| format!("读取音频专辑字段失败：{e}"))?;
            let deleted_at: Option<i64> = row.get(8).map_err(|e| format!("读取音频专辑字段失败：{e}"))?;
            let album_uid: Option<String> = row.get(9).map_err(|e| format!("读取音频专辑字段失败：{e}"))?;
            let cover_path: Option<String> = row.get(10).map_err(|e| format!("读取音频专辑字段失败：{e}"))?;
            let album_uid = album_uid
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            let deleted = deleted_at.is_some();
            let Some(uid) = album_uid else {
                // 迁移后新建又删除、从未同步过的作品：没有 uid 也没有 engine 状态，忽略。
                if deleted {
                    continue;
                }
                return Err(format!(
                    "音频作品 id={id} 缺少 album_uid（v48 迁移/桥接分配未完成）"
                ));
            };
            work_rows.entry(uid.clone()).or_default().push((id, deleted));
            if deleted {
                continue;
            }
            // 本地封面：优先 cover_path 原图文件；文件缺失/为空时退回旧 cover_thumb 解码（迁移）。
            let local_cover = local_cover_for_work(
                conn,
                app_data,
                cover_path.as_deref(),
                cover_thumb.as_deref(),
            );
            let mut album = make_album_entity(
                &uid,
                uid_to_legacy.get(&uid).map(String::as_str),
                &content_kind,
                &title,
                album_artist.as_deref(),
                year,
                genre,
                ambient_color,
                local_cover.as_ref().map(|cover| cover.content_hash.as_str()),
            );
            album.legacy_cover_thumb = cover_thumb
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            album.local_cover = local_cover;
            album.cover_action = CoverAction::KeepLocal;
            state.albums.insert(album.key.clone(), album);
        }
    }

    {
        let mut statement = conn
            .prepare(
                "SELECT a.audio_work_id, a.uid, a.song_key, a.source_preferred, a.file_name,
                        a.title, a.artist, a.disc_no, a.track_no, a.duration_secs,
                        a.sample_rate, a.bit_depth, a.channels, a.bitrate_kbps, a.file_size,
                        a.remote_channel_id, a.remote_message_id, a.lyrics, a.content_hash,
                        w.content_kind, w.title, w.album_artist, w.album_uid
                 FROM audio_assets a
                 JOIN audio_works w ON w.id = a.audio_work_id
                 WHERE a.deleted_at IS NULL
                   AND (a.duplicate_of IS NULL OR a.duplicate_of = 0)
                   AND w.deleted_at IS NULL
                 ORDER BY a.audio_work_id, IFNULL(a.disc_no, 9999), IFNULL(a.track_no, 9999),
                          a.file_name",
            )
            .map_err(|error| format!("读取主库音频曲目失败：{error}"))?;
        let mut rows = statement
            .query([])
            .map_err(|error| format!("读取主库音频曲目失败：{error}"))?;
        while let Some(row) = rows
            .next()
            .map_err(|error| format!("读取主库音频曲目行失败：{error}"))?
        {
            let uid: Option<String> = row.get(1).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let Some(uid) = uid.as_deref().map(str::trim).filter(|value| !value.is_empty()) else {
                continue;
            };
            let uid = uid.to_string();
            let song_key: Option<String> = row.get(2).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let source_preferred = row
                .get::<_, Option<i64>>(3)
                .map_err(|e| format!("读取音频曲目字段失败：{e}"))?
                .unwrap_or(0)
                != 0;
            let file_name: String = row.get(4).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let title: Option<String> = row.get(5).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let artist: Option<String> = row.get(6).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let disc_no: Option<i64> = row.get(7).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let track_no: Option<i64> = row.get(8).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let duration_secs: Option<f64> = row.get(9).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let sample_rate: Option<i64> = row.get(10).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let bit_depth: Option<i64> = row.get(11).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let channels: Option<i64> = row.get(12).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let bitrate_kbps: Option<i64> = row.get(13).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let file_size: i64 = row.get(14).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let remote_channel_id: Option<i64> = row.get(15).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let remote_message_id: Option<i64> = row.get(16).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let lyrics: Option<String> = row.get(17).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let content_hash: Option<String> = row.get(18).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let content_kind: String = row.get(19).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let album_title: String = row.get(20).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let album_artist: Option<String> = row.get(21).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let work_album_uid: Option<String> = row.get(22).map_err(|e| format!("读取音频曲目字段失败：{e}"))?;
            let work_album_uid = work_album_uid
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            let Some(work_album_uid) = work_album_uid else {
                // 活跃作品在 works 查询里已经校验过必须有 album_uid；这里防御性跳过。
                continue;
            };
            let format = Path::new(&file_name)
                .extension()
                .and_then(|value| value.to_str())
                .map(|value| value.trim().to_ascii_lowercase())
                .filter(|value| !value.is_empty());
            let track = SyncAudioTrack {
                uid: Some(uid.clone()),
                song_key,
                source_preferred,
                format,
                file_name,
                title,
                artist,
                disc_no,
                track_no,
                duration_secs,
                sample_rate,
                bit_depth,
                channels,
                bitrate_kbps,
                file_size,
                remote_channel_id,
                remote_message_id,
                lyrics: lyrics
                    .filter(|value| !value.trim().is_empty())
                    .map(|value| truncate_chars(&value, 16_000)),
                content_hash,
            };
            let entity = make_track_entity(
                &uid,
                &work_album_uid,
                &content_kind,
                &album_title,
                album_artist.as_deref(),
                track,
            );
            *album_track_counts
                .entry(entity.album_key())
                .or_insert(0) += 1;
            state.tracks.insert(uid, entity);
        }
    }
    // 与旧行为一致：只保留至少有一条可见曲目的专辑。
    state
        .albums
        .retain(|key, _| album_track_counts.get(key).copied().unwrap_or(0) > 0);

    let mut row_status = HashMap::new();
    {
        let mut statement = conn
            .prepare("SELECT uid, deleted_at, duplicate_of FROM audio_assets WHERE uid IS NOT NULL")
            .map_err(|error| format!("读取主库音频状态失败：{error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    RowStatus {
                        deleted_at: row.get(1)?,
                        duplicate_of: row.get(2)?,
                    },
                ))
            })
            .map_err(|error| format!("读取主库音频状态失败：{error}"))?;
        for row in rows {
            let (uid, status) = row.map_err(|error| format!("读取主库音频行失败：{error}"))?;
            row_status.insert(uid, status);
        }
    }

    // v49 来源标签：只用于判断“这个实体最初是不是本机创建的”。
    // 远端同步落地的专辑/曲目不能在 engine 缺实体时被本地桥当成本地新建发布。
    let mut remote_album_uids = HashSet::new();
    {
        let mut statement = conn
            .prepare(
                "SELECT album_uid FROM audio_works
                 WHERE deleted_at IS NULL
                   AND sync_origin = 'remote'
                   AND album_uid IS NOT NULL
                   AND TRIM(album_uid) <> ''",
            )
            .map_err(|error| format!("读取音频专辑来源标签失败：{error}"))?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| format!("读取音频专辑来源标签失败：{error}"))?;
        for row in rows {
            remote_album_uids.insert(row.map_err(|error| format!("读取音频专辑来源行失败：{error}"))?);
        }
    }
    let mut remote_track_uids = HashSet::new();
    {
        let mut statement = conn
            .prepare(
                "SELECT uid FROM audio_assets
                 WHERE deleted_at IS NULL
                   AND sync_origin = 'remote'
                   AND uid IS NOT NULL
                   AND TRIM(uid) <> ''",
            )
            .map_err(|error| format!("读取音频曲目来源标签失败：{error}"))?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| format!("读取音频曲目来源标签失败：{error}"))?;
        for row in rows {
            remote_track_uids.insert(row.map_err(|error| format!("读取音频曲目来源行失败：{error}"))?);
        }
    }

    Ok(MainAudio {
        state,
        row_status,
        work_rows,
        remote_album_uids,
        remote_track_uids,
    })
}

// ============================================================================
// engine 状态解析（含旧 key / 旧字段兼容）
// ============================================================================

/// 旧 key → uid 解析器：优先查 `audio_album_ids`，没有就按确定性算法生成并落表。
struct LegacyResolver<'a> {
    conn: &'a Connection,
    cache: HashMap<String, String>,
}

impl<'a> LegacyResolver<'a> {
    fn new(conn: &'a Connection) -> Self {
        Self {
            conn,
            cache: HashMap::new(),
        }
    }

    fn resolve(&mut self, legacy_key: &str) -> Result<String, String> {
        if let Some(uid) = self.cache.get(legacy_key) {
            return Ok(uid.clone());
        }
        let uid = store::ensure_audio_album_legacy_mapping(self.conn, legacy_key)
            .map_err(|error| format!("记录旧专辑 key 映射失败：{error}"))?;
        self.cache.insert(legacy_key.to_string(), uid.clone());
        Ok(uid)
    }
}

/// 解析 engine 导出的 audio 状态为 v5.1 规范实体（同时记录旧 key/旧字段迁移信息）。
///
/// 兼容读取：
/// - 旧曲目实体没有 `album_uid`，只有 `album_key=album:<hash>` 或旧字段 → 旧 key 映射到 uid；
/// - 旧专辑实体没有 `album_uid`，key 是 `album:<hash>` → 映射到 `album:<uid>` 并标记退役；
/// - 旧 key 墓碑只登记为“已退役”，不进入规范墓碑（不是删除信号）；
/// - 新 key 墓碑 `album:<uuid>` 才是权威删除信号。
fn parse_engine_state(conn: &Connection, state: &Value) -> Result<EngineAudio, String> {
    let mut out = EngineAudio::default();
    let mut raw_tombstones: HashSet<String> = HashSet::new();
    if let Some(items) = state.get("tombstones").and_then(Value::as_array) {
        for item in items {
            if let Some(key) = item.get("key").and_then(Value::as_str) {
                if !is_test_key(key) {
                    raw_tombstones.insert(key.to_string());
                }
            }
        }
    }

    let mut resolver = LegacyResolver::new(conn);
    for key in &raw_tombstones {
        if key.starts_with("album:") {
            if store::is_audio_album_uid_key(key) {
                // 新 key 墓碑：权威删除信号。
                out.tombstones.insert(key.clone());
            } else {
                // 旧 key 墓碑：只说明旧 key 已退役；真正删除由删除方补发新 key 墓碑。
                let uid = resolver.resolve(key)?;
                out.old_album_tombstone_keys
                    .insert(key.clone(), uid.clone());
                out.old_keys_by_uid
                    .entry(uid)
                    .or_default()
                    .push(key.clone());
            }
        } else {
            // 曲目 uid 的墓碑 v5/v5.1 同 key，直接沿用。
            out.tombstones.insert(key.clone());
        }
    }

    if let Some(entities) = state.get("entities").and_then(Value::as_array) {
        for entity in entities {
            let Some(key) = entity.get("key").and_then(Value::as_str) else {
                continue;
            };
            if is_test_key(key) || raw_tombstones.contains(key) {
                continue;
            }
            let Some(data) = entity.get("data") else {
                continue;
            };
            if data.get("test").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            match data.get("kind").and_then(Value::as_str) {
                Some("track") => {
                    let Some(track_value) = data.get("track") else {
                        continue;
                    };
                    let Ok(mut track) =
                        serde_json::from_value::<SyncAudioTrack>(track_value.clone())
                    else {
                        continue;
                    };
                    // uid 是曲目稳定键；旧实体里 track.uid 缺失时用 key 补上，保证 hash 稳定。
                    if track.uid.as_deref().map(str::trim).unwrap_or("").is_empty() {
                        track.uid = Some(key.to_string());
                    }
                    let Some(content_kind) =
                        data.get("content_kind").and_then(Value::as_str).map(str::to_string)
                    else {
                        continue;
                    };
                    let Some(album_title) =
                        data.get("album_title").and_then(Value::as_str).map(str::to_string)
                    else {
                        continue;
                    };
                    let album_artist = data
                        .get("album_artist")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let wire_album_uid = data
                        .get("album_uid")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string);
                    let (album_uid, wire_legacy) = match wire_album_uid {
                        Some(uid) => {
                            let canonical = format!("album:{uid}");
                            let legacy = data.get("album_key").and_then(Value::as_str)
                                != Some(canonical.as_str());
                            (uid, legacy)
                        }
                        None => {
                            // 旧曲目：优先用实体自带的旧 album_key；缺了按内容重算旧 key。
                            let legacy_key = data
                                .get("album_key")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|value| value.starts_with("album:"))
                                .map(str::to_string)
                                .unwrap_or_else(|| {
                                    legacy_album_key(
                                        &content_kind,
                                        &album_title,
                                        album_artist.as_deref(),
                                    )
                                });
                            let uid = resolver.resolve(&legacy_key)?;
                            (uid, true)
                        }
                    };
                    let canonical_album_key = format!("album:{album_uid}");
                    let needs_rewrite = wire_legacy
                        || data.get("album_uid").and_then(Value::as_str).map(str::trim)
                            != Some(album_uid.as_str())
                        || data.get("album_key").and_then(Value::as_str)
                            != Some(canonical_album_key.as_str());
                    let entity = make_track_entity(
                        key,
                        &album_uid,
                        &content_kind,
                        &album_title,
                        album_artist.as_deref(),
                        track,
                    );
                    if wire_legacy {
                        out.track_wire_legacy.insert(key.to_string());
                    }
                    if needs_rewrite {
                        out.track_needs_rewrite.insert(key.to_string());
                    }
                    out.track_album_uids.insert(album_uid);
                    out.tracks.insert(key.to_string(), entity);
                }
                Some("album") => {
                    let Some(content_kind) =
                        data.get("content_kind").and_then(Value::as_str).map(str::to_string)
                    else {
                        continue;
                    };
                    let Some(title) =
                        data.get("title").and_then(Value::as_str).map(str::to_string)
                    else {
                        continue;
                    };
                    let album_artist = data
                        .get("album_artist")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let year = data.get("year").and_then(Value::as_i64);
                    let genre = data.get("genre").and_then(Value::as_str).map(str::to_string);
                    let ambient_color = data
                        .get("ambient_color")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let cover_thumb = data
                        .get("cover_thumb")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string);
                    let cover_full = data
                        .get("cover_full")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string);
                    let has_cover_sha_field = data.get("cover_sha256").is_some();
                    let resources: Vec<ResourceRef> = data
                        .get("resources")
                        .cloned()
                        .and_then(|value| serde_json::from_value::<Vec<ResourceRef>>(value).ok())
                        .unwrap_or_default();
                    let cover_resource = resources
                        .iter()
                        .find(|resource| resource.role == AUDIO_COVER_ROLE)
                        .cloned();
                    let wire_album_uid = data
                        .get("album_uid")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string);
                    let old_style = wire_album_uid.is_none();
                    let (album_uid, legacy_key, wire_legacy) = match wire_album_uid {
                        Some(uid) => {
                            let canonical_key = format!("album:{uid}");
                            let wire_legacy = key != canonical_key
                                || data.get("album_key").and_then(Value::as_str)
                                    != Some(canonical_key.as_str());
                            let mut legacy_key = data
                                .get("legacy_key")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|value| !value.is_empty())
                                .map(str::to_string);
                            if let Some(old_key) = &legacy_key {
                                // 远端新实体的 legacy_key 也登记到本地映射表（只插不改），
                                // 让 legacy_key 逆查与旧 key 退役在另一端同样成立。
                                store::record_audio_album_legacy_mapping(
                                    conn, old_key, &uid,
                                )
                                .map_err(|error| format!("记录旧专辑 key 映射失败：{error}"))?;
                            } else if let Ok(Some(old_key)) =
                                store::audio_album_legacy_key_by_uid(conn, &uid)
                            {
                                legacy_key = Some(old_key);
                            }
                            if key != canonical_key {
                                out.old_album_entity_keys.insert(key.to_string());
                                out.old_keys_by_uid
                                    .entry(uid.clone())
                                    .or_default()
                                    .push(key.to_string());
                            }
                            (uid, legacy_key, wire_legacy)
                        }
                        None => {
                            // 旧专辑实体：key 是旧 `album:<hash>`（防御性兜底按内容重算）。
                            let old_key = if key.starts_with("album:") {
                                key.to_string()
                            } else {
                                legacy_album_key(
                                    &content_kind,
                                    &title,
                                    album_artist.as_deref(),
                                )
                            };
                            let uid = resolver.resolve(&old_key)?;
                            out.old_album_entity_keys.insert(old_key.clone());
                            out.old_keys_by_uid
                                .entry(uid.clone())
                                .or_default()
                                .push(old_key.clone());
                            (uid, Some(old_key), true)
                        }
                    };
                    let canonical_key = format!("album:{album_uid}");
                    // 封面来源分类：新格式看 cover_sha256（null=显式清空；非空=资源/缺失）；
                    // 旧格式（缺 cover_sha256 键 / 带 cover_thumb|cover_full）只做迁移兼容读。
                    let pre_cover = !has_cover_sha_field;
                    let (engine_cover, cover_sha_for_fields): (EngineCover, Option<String>) =
                        if pre_cover {
                            if let Some(resource) = cover_resource.clone() {
                                let sha = resource
                                    .sha256
                                    .clone()
                                    .filter(|value| !value.trim().is_empty());
                                (
                                    EngineCover::Resource {
                                        expected_sha256: sha.clone(),
                                        resource,
                                    },
                                    sha,
                                )
                            } else if let Some(data_url) =
                                cover_full.clone().or_else(|| cover_thumb.clone())
                            {
                                let sha = legacy_thumb_cover(Some(&data_url))
                                    .map(|cover| cover.content_hash);
                                (EngineCover::LegacyDataUrl(data_url), sha)
                            } else {
                                (EngineCover::None, None)
                            }
                        } else {
                            match data.get("cover_sha256") {
                                Some(Value::Null) => (EngineCover::Cleared, None),
                                Some(Value::String(text)) => {
                                    let declared = text.trim();
                                    if declared.is_empty() {
                                        (EngineCover::Cleared, None)
                                    } else if let Some(resource) = cover_resource.clone() {
                                        (
                                            EngineCover::Resource {
                                                expected_sha256: Some(declared.to_string()),
                                                resource,
                                            },
                                            Some(declared.to_string()),
                                        )
                                    } else {
                                        (
                                            EngineCover::Declared {
                                                sha256: declared.to_string(),
                                            },
                                            Some(declared.to_string()),
                                        )
                                    }
                                }
                                // 防御：非法类型按缺失封面处理（adapter 会拒绝新任务）。
                                Some(_) => (EngineCover::None, None),
                                None => (EngineCover::None, None),
                            }
                        };
                    let mut album = make_album_entity(
                        &album_uid,
                        legacy_key.as_deref(),
                        &content_kind,
                        &title,
                        album_artist.as_deref(),
                        year,
                        genre,
                        ambient_color,
                        cover_sha_for_fields.as_deref(),
                    );
                    album.resources = resources;
                    album.engine_cover = engine_cover;
                    album.legacy_cover_thumb = cover_thumb;
                    album.legacy_cover_full = cover_full;
                    album.pre_cover = pre_cover;
                    album.cover_action = CoverAction::KeepLocal;
                    let needs_rewrite = old_style
                        || wire_legacy
                        || !has_cover_sha_field
                        || album.legacy_cover_thumb.is_some()
                        || album.legacy_cover_full.is_some();
                    if needs_rewrite {
                        out.album_needs_rewrite.insert(canonical_key.clone());
                    }
                    if old_style {
                        // 旧 key 实体：只有该 uid 还没有新 key 实体时才作为迁移来源。
                        if !out.albums.contains_key(&canonical_key) {
                            out.album_wire_legacy
                                .insert(canonical_key.clone(), key.to_string());
                            out.albums.insert(canonical_key, album);
                        }
                    } else {
                        out.albums.insert(canonical_key, album);
                    }
                }
                _ => {}
            }
        }
    }
    Ok(out)
}

// ============================================================================
// 远端应用
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrackApplyOutcome {
    Applied,
    /// 精确重复：不覆盖当前 uid，由桥提交 track.delete 让各端隐藏旧 uid。
    Duplicate,
    /// 本地已删除该专辑：不复活（不新建/不搬回作品），由桥提交 track.delete 墓碑。
    DeletedAlbum,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AlbumPresence {
    /// 主库有该 uid 的专辑且有可见曲目（正常状态）。
    ActiveWithTracks,
    /// 主库有该 uid 的活跃作品，但当前没有可见曲目（曲目全隐藏/刚建好等）。
    ActiveNoTracks,
    /// 主库有该 uid 的作品行但全部已软删。
    Deleted,
    /// 主库没有这个 uid 的作品行。
    Unknown,
}

fn album_presence(main: &MainAudio, key: &str) -> AlbumPresence {
    if main.state.albums.contains_key(key) {
        return AlbumPresence::ActiveWithTracks;
    }
    let uid = key.strip_prefix("album:").unwrap_or(key);
    match main.work_rows.get(uid) {
        Some(rows) if rows.iter().any(|(_, deleted)| !*deleted) => AlbumPresence::ActiveNoTracks,
        Some(_) => AlbumPresence::Deleted,
        None => AlbumPresence::Unknown,
    }
}

/// 按稳定 `album_uid` 找/建作品；本地该 uid 已软删时返回 `DeletedAlbum`（不复活）。
fn work_for_track(
    conn: &Connection,
    content_kind: &str,
    title: &str,
    album_artist: Option<&str>,
    album_uid: &str,
) -> Result<Result<i64, TrackApplyOutcome>, String> {
    match store::audio_work_row_by_album_uid(conn, album_uid)
        .map_err(|error| format!("按 album_uid 查音频专辑失败：{error}"))?
    {
        Some((id, false)) => Ok(Ok(id)),
        Some((_, true)) => Ok(Err(TrackApplyOutcome::DeletedAlbum)),
        None => {
            let id = store::insert_audio_work_with_album_uid(
                conn,
                content_kind,
                title,
                album_artist,
                album_uid,
            )
            .map_err(|error| format!("创建音频专辑失败：{error}"))?;
            store::set_audio_work_sync_origin(conn, id, store::AUDIO_SYNC_ORIGIN_REMOTE)
                .map_err(|error| format!("标记远端音频专辑来源失败：{error}"))?;
            Ok(Ok(id))
        }
    }
}

fn unit_type_for(content_kind: &str) -> &'static str {
    if content_kind == store::AUDIO_KIND_PODCAST {
        store::AUDIO_UNIT_EPISODE
    } else {
        store::AUDIO_UNIT_TRACK
    }
}

/// 把远端曲目应用到主库；整条曲目一个事务，冲突/重复时回滚。
fn apply_remote_track(
    conn: &Connection,
    entity: &TrackEntity,
) -> Result<TrackApplyOutcome, String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("开启音频曲目落库事务失败：{error}"))?;
    let outcome = apply_remote_track_inner(&tx, entity)?;
    if matches!(outcome, TrackApplyOutcome::Applied) {
        tx.commit()
            .map_err(|error| format!("提交音频曲目落库事务失败：{error}"))?;
    }
    Ok(outcome)
}

/// 跨专辑精确重复：同 `song_key`、同大小、同非空内容哈希即视为同一首。
/// 不同大小/哈希是正常版本，不在这里拦。
fn find_exact_duplicate_by_song_key(
    conn: &Connection,
    entity_key: &str,
    track: &SyncAudioTrack,
) -> Result<Option<String>, String> {
    let Some(hash) = track
        .content_hash
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    let song_key = track
        .song_key
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            wenman_core::audio_validation::song_key(
                track.title.as_deref(),
                track.artist.as_deref(),
                &track.file_name,
            )
        });
    if song_key.is_empty() {
        return Ok(None);
    }
    let existing: Option<Option<String>> = conn
        .query_row(
            "SELECT uid FROM audio_assets
             WHERE deleted_at IS NULL
               AND (duplicate_of IS NULL OR duplicate_of = 0)
               AND song_key = ?1
               AND file_size = ?2
               AND lower(TRIM(IFNULL(content_hash, ''))) = lower(?3)
               AND IFNULL(uid, '') <> ?4
             ORDER BY id
             LIMIT 1",
            params![song_key, track.file_size, hash, entity_key],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|error| format!("检查跨专辑重复音频失败：{error}"))?;
    Ok(existing.flatten())
}

fn apply_remote_track_inner(
    conn: &Connection,
    entity: &TrackEntity,
) -> Result<TrackApplyOutcome, String> {
    let track = &entity.track;
    let now = store::now_ms();
    let existing_id: Option<i64> = {
        let by_uid = store::audio_asset_id_by_uid(conn, &entity.key)
            .map_err(|error| format!("按 uid 查音频失败：{error}"))?;
        if by_uid.is_some() {
            by_uid
        } else if let (Some(channel), Some(message)) =
            (track.remote_channel_id, track.remote_message_id)
        {
            store::audio_asset_id_by_remote(conn, channel, message)
                .map_err(|error| format!("按远端定位查音频失败：{error}"))?
        } else {
            None
        }
    };

    if let Some(id) = existing_id {
        let (current_work_id, current_file_name): (i64, String) = conn
            .query_row(
                "SELECT audio_work_id, file_name FROM audio_assets WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|error| format!("读取主库音频行失败：{error}"))?;
        let current_album_uid = store::audio_work_album_uid(conn, current_work_id)
            .map_err(|error| format!("读取主库音频专辑 uid 失败：{error}"))?;
        let desired_work_id = if current_album_uid.as_deref() == Some(entity.album_uid.as_str()) {
            current_work_id
        } else {
            match work_for_track(
                conn,
                &entity.content_kind,
                &entity.album_title,
                entity.album_artist.as_deref(),
                &entity.album_uid,
            )? {
                Ok(work_id) => work_id,
                Err(outcome) => return Ok(outcome),
            }
        };
        let mut final_work_id = current_work_id;
        let mut final_file_name = current_file_name.clone();
        if desired_work_id != current_work_id || track.file_name != current_file_name {
            // 曲目换专辑/改文件名：先检查目标 (audio_work_id, file_name) 冲突，
            // 避免 UNIQUE 冲突或覆盖别的曲目。
            let conflict: Option<(i64, String, i64, Option<String>)> = conn
                .query_row(
                    "SELECT id, uid, file_size, content_hash FROM audio_assets
                     WHERE audio_work_id = ?1 AND file_name = ?2 AND id <> ?3
                       AND deleted_at IS NULL",
                    params![desired_work_id, track.file_name, id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                            row.get(2)?,
                            row.get(3)?,
                        ))
                    },
                )
                .optional()
                .map_err(|error| format!("检查音频目标位置冲突失败：{error}"))?;
            match conflict {
                None => {
                    final_work_id = desired_work_id;
                    final_file_name = track.file_name.clone();
                }
                Some((_, other_uid, other_size, other_hash))
                    if other_uid != entity.key
                        && other_size == track.file_size
                        && other_hash == track.content_hash =>
                {
                    return Ok(TrackApplyOutcome::Duplicate);
                }
                Some(_) => {
                    // 目标位置被另一首非重复曲目占用：保留原位置，只更新元数据。
                }
            }
        }
        conn.execute(
            "UPDATE audio_assets SET
                 audio_work_id = ?2,
                 unit_type = ?3,
                 file_name = ?4,
                 title = ?5,
                 artist = ?6,
                 disc_no = ?7,
                 track_no = ?8,
                 duration_secs = ?9,
                 sample_rate = ?10,
                 bit_depth = ?11,
                 channels = ?12,
                 bitrate_kbps = ?13,
                 file_size = ?14,
                 lyrics = ?15,
                 content_hash = ?16,
                 song_key = ?17,
                 source_preferred = ?18,
                 remote_channel_id = ?19,
                 remote_message_id = ?20,
                 status = CASE WHEN ?20 IS NOT NULL THEN 'remote' ELSE status END,
                 uid = ?21,
                 updated_at = ?22
             WHERE id = ?1",
            params![
                id,
                final_work_id,
                unit_type_for(&entity.content_kind),
                final_file_name,
                track.title,
                track.artist,
                track.disc_no,
                track.track_no,
                track.duration_secs,
                track.sample_rate,
                track.bit_depth,
                track.channels,
                track.bitrate_kbps,
                track.file_size,
                track.lyrics,
                track.content_hash,
                track.song_key,
                track.source_preferred as i64,
                track.remote_channel_id,
                track.remote_message_id,
                entity.key,
                now,
            ],
        )
        .map_err(|error| format!("更新主库音频失败：{error}"))?;
        return Ok(TrackApplyOutcome::Applied);
    }

    // 旧逻辑只在同一 work 内按 file_name+size+hash 判重；同一首歌落在不同
    // 「未知专辑」work 时会各建一行（12-30 那 5 条重复就是）。这里跨专辑再查一次，
    // 只认 song_key+size+非空 hash 完全相同的精确重复，正常版本不受影响。
    if let Some(existing_uid) = find_exact_duplicate_by_song_key(conn, &entity.key, track)? {
        eprintln!(
            "wenman: v5 音频桥：曲目 {} 与本地 {} 精确重复（跨专辑），提交删除墓碑",
            entity.key, existing_uid
        );
        return Ok(TrackApplyOutcome::Duplicate);
    }

    let work_id = match work_for_track(
        conn,
        &entity.content_kind,
        &entity.album_title,
        entity.album_artist.as_deref(),
        &entity.album_uid,
    )? {
        Ok(work_id) => work_id,
        Err(outcome) => return Ok(outcome),
    };
    // 旧设备上同一个专辑/文件名可能还带着另一个旧 uid（v47 前的重复作品）。
    // 不能直接覆盖已有行，否则会悄悄换掉用户当前曲目的 uid。判重保持收紧：
    // 必须文件大小相等且 content_hash 两侧相等（双方都为 None 也视为相等）。
    let existing_same_file: Option<(i64, String, i64, Option<String>)> = conn
        .query_row(
            "SELECT id, uid, file_size, content_hash FROM audio_assets
             WHERE audio_work_id = ?1 AND file_name = ?2 AND deleted_at IS NULL",
            params![work_id, track.file_name],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(|error| format!("检查主库重复音频失败：{error}"))?;
    let created_asset = existing_same_file.is_none();
    if let Some((_id, existing_uid, existing_size, existing_hash)) = existing_same_file {
        if existing_uid != entity.key
            && existing_size == track.file_size
            && existing_hash == track.content_hash
        {
            return Ok(TrackApplyOutcome::Duplicate);
        }
    }
    let asset_id = store::upsert_audio_asset(
        conn,
        work_id,
        unit_type_for(&entity.content_kind),
        &track.file_name,
        "",
        track.file_size,
        track.content_hash.as_deref(),
        track.duration_secs,
        track.sample_rate,
        track.bit_depth,
        track.channels,
        track.bitrate_kbps,
        track.artist.as_deref(),
        track.title.as_deref(),
        track.disc_no,
        track.track_no,
    )
    .map_err(|error| format!("插入主库音频失败：{error}"))?;
    if created_asset {
        store::set_audio_asset_sync_origin(conn, asset_id, store::AUDIO_SYNC_ORIGIN_REMOTE)
            .map_err(|error| format!("标记远端音频曲目来源失败：{error}"))?;
    }
    conn.execute(
        "UPDATE audio_assets SET
             uid = ?2,
             song_key = ?3,
             source_preferred = ?4,
             lyrics = ?5,
             remote_channel_id = ?6,
             remote_message_id = ?7,
             status = CASE WHEN ?7 IS NOT NULL THEN 'remote' ELSE status END,
             updated_at = ?8
         WHERE id = ?1",
        params![
            asset_id,
            entity.key,
            track.song_key,
            track.source_preferred as i64,
            track.lyrics,
            track.remote_channel_id,
            track.remote_message_id,
            now,
        ],
    )
    .map_err(|error| format!("补写主库音频字段失败：{error}"))?;
    Ok(TrackApplyOutcome::Applied)
}

/// 从旧线上实体（`cover_full` 优先、其次 `cover_thumb`）解出迁移用封面字节。
fn local_cover_from_engine_legacy(engine: &AlbumEntity) -> Option<LocalCover> {
    let data_url = engine
        .legacy_cover_full
        .as_deref()
        .or(engine.legacy_cover_thumb.as_deref())?;
    legacy_thumb_cover(Some(data_url))
}

/// 用 engine 的元数据（首次接入时用本地非空字段补空）+ 指定封面，构造一个新格式专辑实体。
fn album_metadata_with_cover(
    main_album: Option<&AlbumEntity>,
    engine_album: &AlbumEntity,
    cover: Option<&LocalCover>,
    cover_action: CoverAction,
) -> AlbumEntity {
    let mut entity = match main_album {
        Some(main) => merge_initial_album_meta(main, engine_album),
        None => make_album_entity(
            &engine_album.album_uid,
            engine_album.legacy_key.as_deref(),
            &engine_album.content_kind,
            &engine_album.title,
            engine_album.album_artist.as_deref(),
            engine_album.year,
            engine_album.genre.clone(),
            engine_album.ambient_color.clone(),
            None,
        ),
    };
    if let Some(cover) = cover {
        set_album_cover_sha(&mut entity, Some(&cover.content_hash));
        entity.local_cover = Some(cover.clone());
    }
    entity.pre_cover = false;
    entity.cover_action = cover_action;
    entity
}

/// 远端专辑更新计划：`update` 是落库时要应用的内容；`local_merge` 非空时同一份内容还要
/// 回推给 engine（例如保留本地原图 / 迁移旧 thumb / 合并本地空字段）。
struct RemoteAlbumPlan {
    update: AlbumEntity,
    local_merge: Option<AlbumEntity>,
}

/// 规划远端专辑的封面落库动作（不碰主库；失败表示封面资源缺失/不一致，保留旧封面）。
///
/// `migration = true` 用于迁移轮（旧 v5 基线 / v5.1 首版旧基线 / 旧格式实体）：
/// 本地有**原图**时本地原图优先，避免另一端先迁移出来的 160px 旧 thumb 把原图降级；
/// 新格式基线（`migration = false`）则按 LWW 采用远端新封面，显式清空也会清掉本地封面。
fn plan_remote_album(
    main_album: Option<&AlbumEntity>,
    engine_album: &AlbumEntity,
    migration: bool,
) -> Result<RemoteAlbumPlan, String> {
    let main_cover = main_album.and_then(|album| album.local_cover.clone());
    let prefer_local_cover = migration
        && main_cover.as_ref().map(LocalCover::is_original).unwrap_or(false)
        && !matches!(engine_album.engine_cover, EngineCover::Cleared);
    if prefer_local_cover {
        let cover = main_cover.as_ref().expect("checked");
        let merged = album_metadata_with_cover(
            main_album,
            engine_album,
            Some(cover),
            CoverAction::KeepLocal,
        );
        return Ok(RemoteAlbumPlan {
            update: merged.clone(),
            local_merge: Some(merged),
        });
    }
    match engine_album.engine_cover.clone() {
        EngineCover::Cleared => {
            let mut update = match main_album {
                Some(main) => merge_initial_album_meta(main, engine_album),
                None => album_metadata_with_cover(None, engine_album, None, CoverAction::KeepLocal),
            };
            set_album_cover_sha(&mut update, None);
            update.cover_action = CoverAction::ClearLocal;
            let merged_meta_differs = match main_album {
                Some(_) => album_hash(&update) != album_hash(engine_album),
                None => false,
            };
            let local_merge = if merged_meta_differs {
                let mut merged = update.clone();
                merged.cover_action = CoverAction::KeepLocal;
                Some(merged)
            } else {
                None
            };
            Ok(RemoteAlbumPlan {
                update,
                local_merge,
            })
        }
        EngineCover::None => {
            if let Some(cover) = main_cover.clone() {
                let merged = album_metadata_with_cover(
                    main_album,
                    engine_album,
                    Some(&cover),
                    CoverAction::KeepLocal,
                );
                Ok(RemoteAlbumPlan {
                    update: merged.clone(),
                    local_merge: Some(merged),
                })
            } else {
                let mut update = match main_album {
                    Some(main) => merge_initial_album_meta(main, engine_album),
                    None => {
                        album_metadata_with_cover(None, engine_album, None, CoverAction::KeepLocal)
                    }
                };
                set_album_cover_sha(&mut update, None);
                update.cover_action = CoverAction::KeepLocal;
                let merged_meta_differs = match main_album {
                    Some(_) => album_hash(&update) != album_hash(engine_album),
                    None => false,
                };
                let local_merge = if merged_meta_differs {
                    Some(update.clone())
                } else {
                    None
                };
                Ok(RemoteAlbumPlan {
                    update,
                    local_merge,
                })
            }
        }
        EngineCover::Resource {
            resource,
            expected_sha256,
        } => {
            let (sha, _mime) = validate_cover_resource(&resource)?;
            if let Some(expected) = expected_sha256
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                if expected != sha {
                    return Err(format!(
                        "专辑 {} 的 cover_sha256={expected} 与资源 sha256={sha} 不一致",
                        engine_album.key
                    ));
                }
            }
            // 本地已有同内容封面：不下载、保留本地文件，只更新元数据。
            let same_local = main_cover
                .as_ref()
                .map(|cover| cover.content_hash == sha)
                .unwrap_or(false);
            let mut update = match main_album {
                Some(main) => merge_initial_album_meta(main, engine_album),
                None => album_metadata_with_cover(None, engine_album, None, CoverAction::KeepLocal),
            };
            set_album_cover_sha(&mut update, Some(&sha));
            update.engine_cover = EngineCover::Resource {
                resource,
                expected_sha256: Some(sha.clone()),
            };
            update.cover_action = if same_local {
                CoverAction::KeepLocal
            } else {
                CoverAction::FetchResource
            };
            // 首次接入时合并结果可能补了本地空字段：需要回推给 engine（复用同一资源引用）。
            let merged_meta_differs = match main_album {
                Some(_) => album_hash(&update) != album_hash(engine_album),
                None => false,
            };
            let local_merge = if merged_meta_differs {
                let mut merged = update.clone();
                merged.cover_action = CoverAction::KeepLocal;
                Some(merged)
            } else {
                None
            };
            Ok(RemoteAlbumPlan {
                update,
                local_merge,
            })
        }
        EngineCover::LegacyDataUrl(_) => {
            // 新格式基线下防御性兼容旧 cover_thumb：本地原图/封面优先；迁移轮若本地只是旧
            // thumb 而远端也给了旧 thumb，则采用远端（旧桥语义是 engine 内容优先）。
            let main_is_original = main_cover
                .as_ref()
                .map(LocalCover::is_original)
                .unwrap_or(false);
            if let Some(cover) = main_cover.clone() {
                if !(migration && !main_is_original) {
                    let merged = album_metadata_with_cover(
                        main_album,
                        engine_album,
                        Some(&cover),
                        CoverAction::KeepLocal,
                    );
                    return Ok(RemoteAlbumPlan {
                        update: merged.clone(),
                        local_merge: Some(merged),
                    });
                }
            }
            match local_cover_from_engine_legacy(engine_album) {
                Some(cover) => {
                    let entity = album_metadata_with_cover(
                        main_album,
                        engine_album,
                        Some(&cover),
                        CoverAction::WriteLocalBytes,
                    );
                    Ok(RemoteAlbumPlan {
                        update: entity.clone(),
                        local_merge: Some(entity),
                    })
                }
                None => {
                    // 旧 thumb 损坏：保留本地封面（若有）；都没有就按无封面更新元数据。
                    if let Some(cover) = main_cover.clone() {
                        let merged = album_metadata_with_cover(
                            main_album,
                            engine_album,
                            Some(&cover),
                            CoverAction::KeepLocal,
                        );
                        Ok(RemoteAlbumPlan {
                            update: merged.clone(),
                            local_merge: Some(merged),
                        })
                    } else {
                        let mut update = match main_album {
                            Some(main) => merge_initial_album_meta(main, engine_album),
                            None => album_metadata_with_cover(
                                None,
                                engine_album,
                                None,
                                CoverAction::KeepLocal,
                            ),
                        };
                        set_album_cover_sha(&mut update, None);
                        update.cover_action = CoverAction::KeepLocal;
                        Ok(RemoteAlbumPlan {
                            update,
                            local_merge: None,
                        })
                    }
                }
            }
        }
        EngineCover::Declared { sha256 } => Err(format!(
            "专辑 {} 声明 cover_sha256={sha256} 但缺少 cover ResourceRef",
            engine_album.key
        )),
    }
}

/// 无基线 + 旧封面格式实体（旧 v5 / v5.1 首版）的首次接入合并：
/// 元数据 engine 优先、本地非空字段补空；封面本地原图优先，其次 engine 旧 thumb
/// （迁移成资源），再次本地旧 thumb；都没有则无封面。返回远端更新 + 本地回推。
fn plan_initial_migration_album(main_album: &AlbumEntity, engine_album: &AlbumEntity) -> RemoteAlbumPlan {
    let main_cover = main_album.local_cover.clone();
    let main_is_original = main_cover.as_ref().map(LocalCover::is_original).unwrap_or(false);
    if main_is_original {
        let cover = main_cover.as_ref().expect("checked");
        let merged = album_metadata_with_cover(
            Some(main_album),
            engine_album,
            Some(cover),
            CoverAction::KeepLocal,
        );
        return RemoteAlbumPlan {
            update: merged.clone(),
            local_merge: Some(merged),
        };
    }
    if let Some(cover) = local_cover_from_engine_legacy(engine_album) {
        let merged = album_metadata_with_cover(
            Some(main_album),
            engine_album,
            Some(&cover),
            CoverAction::WriteLocalBytes,
        );
        return RemoteAlbumPlan {
            update: merged.clone(),
            local_merge: Some(merged),
        };
    }
    if let Some(cover) = main_cover {
        let merged = album_metadata_with_cover(
            Some(main_album),
            engine_album,
            Some(&cover),
            CoverAction::KeepLocal,
        );
        return RemoteAlbumPlan {
            update: merged.clone(),
            local_merge: Some(merged),
        };
    }
    let mut merged = album_metadata_with_cover(
        Some(main_album),
        engine_album,
        None,
        CoverAction::KeepLocal,
    );
    set_album_cover_sha(&mut merged, None);
    RemoteAlbumPlan {
        update: merged.clone(),
        local_merge: Some(merged),
    }
}

/// 主库没有该 uid 的旧 key 专辑（远端新专辑/首次接入）：按 engine 内容迁移成新 key 实体。
/// 旧 `cover_thumb` 解码后走 `WriteLocalBytes`（同时回推成新格式 + cover 资源）。
fn plan_adopt_legacy_album(engine_album: &AlbumEntity) -> RemoteAlbumPlan {
    if let Some(cover) = local_cover_from_engine_legacy(engine_album) {
        let entity = album_metadata_with_cover(
            None,
            engine_album,
            Some(&cover),
            CoverAction::WriteLocalBytes,
        );
        return RemoteAlbumPlan {
            update: entity.clone(),
            local_merge: Some(entity),
        };
    }
    if let EngineCover::Resource {
        resource,
        expected_sha256,
    } = engine_album.engine_cover.clone()
    {
        let sha = expected_sha256
            .clone()
            .or_else(|| resource.sha256.clone())
            .filter(|value| !value.trim().is_empty());
        let mut entity = album_metadata_with_cover(None, engine_album, None, CoverAction::KeepLocal);
        set_album_cover_sha(&mut entity, sha.as_deref());
        entity.engine_cover = EngineCover::Resource {
            resource,
            expected_sha256: sha,
        };
        entity.cover_action = CoverAction::FetchResource;
        return RemoteAlbumPlan {
            update: entity.clone(),
            local_merge: Some(entity),
        };
    }
    let mut entity = album_metadata_with_cover(None, engine_album, None, CoverAction::KeepLocal);
    set_album_cover_sha(&mut entity, None);
    RemoteAlbumPlan {
        update: entity.clone(),
        local_merge: Some(entity),
    }
}

/// 远端专辑落库结果。
struct AlbumApplyResult {
    cover_cleared: bool,
    cover_downloaded: bool,
}

enum AlbumApplyOutcome {
    Applied(AlbumApplyResult),
    /// 本地已软删该 uid：不复活（不新建/不更新），交给删除路径。
    SkippedDeleted,
    /// 远端封面资源缺失/校验失败：保留旧封面、旧数据与旧基线，下一轮重试。
    CoverDeferred(String),
}

/// 应用远端专辑：按 `album_uid` 找作品（改名/换艺术家就地更新字段，不新建作品），
/// 找不到就按 uid 建；本地该 uid 已软删时跳过（不复活）。
///
/// 封面：网络下载/校验在事务外；`FetchResource` 校验 size/sha256/mime（单轮按 sha 缓存
/// 已下载字节，多个专辑共享同一封面只下载一次）；失败返回 `CoverDeferred` 保留旧封面。
/// `KeepLocal` 保留旧 cover_path/cover_thumb；`ClearLocal` 清掉两者；`WriteLocalBytes`
/// 把迁移/旧 thumb 字节写入内容寻址文件。`audio_works.cover_thumb` 不再写入新值。
fn apply_remote_album<T: Transport>(
    engine: &mut SyncEngine<T>,
    conn: &Connection,
    app_data: &Path,
    album: &AlbumEntity,
    cover_bytes_cache: &mut HashMap<String, Vec<u8>>,
) -> Result<AlbumApplyOutcome, String> {
    enum PendingCover {
        Keep,
        Clear,
        Write {
            bytes: Vec<u8>,
            mime: String,
            content_hash: String,
            downloaded: bool,
        },
    }
    let pending_cover = match album.cover_action {
        CoverAction::KeepLocal => PendingCover::Keep,
        CoverAction::ClearLocal => PendingCover::Clear,
        CoverAction::WriteLocalBytes => {
            let Some(cover) = album.local_cover.as_ref() else {
                return Ok(AlbumApplyOutcome::CoverDeferred(
                    "缺少待写入的封面字节".to_string(),
                ));
            };
            let bytes = match cover_bytes_for(cover) {
                Ok(bytes) => bytes,
                Err(reason) => {
                    return Ok(AlbumApplyOutcome::CoverDeferred(format!(
                        "封面字节不可用：{reason}"
                    )))
                }
            };
            PendingCover::Write {
                bytes,
                mime: cover.mime.clone(),
                content_hash: cover.content_hash.clone(),
                downloaded: false,
            }
        }
        CoverAction::FetchResource => {
            let EngineCover::Resource {
                resource,
                expected_sha256,
            } = &album.engine_cover
            else {
                return Ok(AlbumApplyOutcome::CoverDeferred(
                    "缺少 cover ResourceRef".to_string(),
                ));
            };
            let (resource_sha, mime) = match validate_cover_resource(resource) {
                Ok(value) => value,
                Err(reason) => {
                    return Ok(AlbumApplyOutcome::CoverDeferred(format!(
                        "封面资源非法：{reason}"
                    )))
                }
            };
            if let Some(expected) = expected_sha256
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                if expected != resource_sha {
                    return Ok(AlbumApplyOutcome::CoverDeferred(format!(
                        "cover_sha256={expected} 与资源 sha256={resource_sha} 不一致"
                    )));
                }
            }
            let cached = cover_bytes_cache.get(&resource_sha).cloned();
            let downloaded = cached.is_none();
            let bytes = match cached {
                Some(bytes) => bytes,
                None => match engine.fetch_resource(resource) {
                    Ok(bytes) => {
                        if bytes.is_empty() {
                            return Ok(AlbumApplyOutcome::CoverDeferred(
                                "封面资源内容为空".to_string(),
                            ));
                        }
                        let actual = sha256_hex(&bytes);
                        if actual != resource_sha {
                            return Ok(AlbumApplyOutcome::CoverDeferred(format!(
                                "封面资源 sha256 不一致：期望 {resource_sha}，实际 {actual}"
                            )));
                        }
                        cover_bytes_cache.insert(resource_sha.clone(), bytes.clone());
                        bytes
                    }
                    Err(error) => {
                        return Ok(AlbumApplyOutcome::CoverDeferred(format!(
                            "下载封面资源失败：{error}"
                        )))
                    }
                },
            };
            PendingCover::Write {
                bytes,
                mime,
                content_hash: resource_sha,
                downloaded,
            }
        }
    };

    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("开启音频专辑落库事务失败：{error}"))?;
    let (work_id, work_created) = match store::audio_work_row_by_album_uid(&tx, &album.album_uid)
        .map_err(|error| format!("按 album_uid 查音频专辑失败：{error}"))?
    {
        Some((id, false)) => (id, false),
        Some((_, true)) => return Ok(AlbumApplyOutcome::SkippedDeleted),
        None => (
            store::insert_audio_work_with_album_uid(
                &tx,
                &album.content_kind,
                &album.title,
                album.album_artist.as_deref(),
                &album.album_uid,
            )
            .map_err(|error| format!("创建音频专辑失败：{error}"))?,
            true,
        ),
    };
    if work_created {
        store::set_audio_work_sync_origin(
            &tx,
            work_id,
            store::AUDIO_SYNC_ORIGIN_REMOTE,
        )
        .map_err(|error| format!("标记远端音频专辑来源失败：{error}"))?;
    }
    let current_cover_path: Option<String> = tx
        .query_row(
            "SELECT cover_path FROM audio_works WHERE id = ?1",
            params![work_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|error| format!("读取作品封面路径失败：{error}"))?
        .flatten();
    let current_cover_thumb: Option<String> = tx
        .query_row(
            "SELECT cover_thumb FROM audio_works WHERE id = ?1",
            params![work_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|error| format!("读取作品封面缩略图失败：{error}"))?
        .flatten();
    let current_cover = local_cover_for_work(
        &tx,
        app_data,
        current_cover_path.as_deref(),
        current_cover_thumb.as_deref(),
    );
    let mut cover_cleared = false;
    let mut cover_downloaded = false;
    let (new_cover_path, new_cover_thumb): (Option<String>, Option<String>) = match pending_cover {
        PendingCover::Keep => {
            // 保留本地封面；若本地此前只是旧 cover_thumb（没有原图文件），顺手落一份
            // 内容寻址文件并回填 cover_path（旧 thumb 留作旧 UI 兼容）。
            if let Some(cover) = current_cover.as_ref() {
                if !cover.is_original() {
                    match cover_bytes_for(cover) {
                        Ok(bytes) => {
                            let rel = write_content_addressed_cover(
                                &tx,
                                app_data,
                                &bytes,
                                &cover.mime,
                                &cover.content_hash,
                            )?;
                            (Some(rel), current_cover_thumb.clone())
                        }
                        Err(_) => (current_cover_path.clone(), current_cover_thumb.clone()),
                    }
                } else {
                    (current_cover_path.clone(), current_cover_thumb.clone())
                }
            } else {
                (current_cover_path.clone(), current_cover_thumb.clone())
            }
        }
        PendingCover::Clear => {
            cover_cleared = true;
            (None, None)
        }
        PendingCover::Write {
            bytes,
            mime,
            content_hash,
            downloaded,
        } => {
            cover_downloaded = downloaded;
            let derived_thumb = || wenman_core::audio::cover_data_url(&bytes, 160);
            let same = current_cover
                .as_ref()
                .map(|cover| cover.content_hash == content_hash)
                .unwrap_or(false);
            // 旧 cover_thumb 只在它与目标封面是同一内容时才保留；否则清掉，避免旧 UI 退回旧图。
            let matching_thumb = if current_cover_thumb
                .as_deref()
                .and_then(|url| legacy_thumb_cover(Some(url)))
                .map(|thumb| thumb.content_hash == content_hash)
                .unwrap_or(false)
            {
                current_cover_thumb.clone()
            } else {
                None
            };
            if same {
                if current_cover
                    .as_ref()
                    .map(LocalCover::is_original)
                    .unwrap_or(false)
                {
                    // 本地已有同内容原图文件：不重写、不降级。
                    (
                        current_cover_path.clone(),
                        matching_thumb.or_else(derived_thumb),
                    )
                } else {
                    // 本地只是同内容的旧 thumb：落一份内容寻址文件并回填 cover_path，
                    // 同时保留旧 cover_thumb 兼容旧 UI（不再写入新值）。
                    let rel = write_content_addressed_cover(
                        &tx,
                        app_data,
                        &bytes,
                        &mime,
                        &content_hash,
                    )?;
                    (Some(rel), matching_thumb.or_else(derived_thumb))
                }
            } else {
                let rel =
                    write_content_addressed_cover(&tx, app_data, &bytes, &mime, &content_hash)?;
                // 换新封面：清掉旧缩略图，避免旧 UI 退回旧图。
                (Some(rel), derived_thumb())
            }
        }
    };
    // 记录/清理 album_uid -> ResourceRef 映射（本地上传路径由 prepare 记录）。
    if album.cover_action == CoverAction::FetchResource {
        if let EngineCover::Resource { resource, .. } = &album.engine_cover {
            let (sha, mime) = validate_cover_resource(resource)
                .map_err(|error| format!("封面资源非法：{error}"))?;
            store_cover_resource(&tx, &sha, resource, &mime)?;
            store_album_cover(&tx, &album.album_uid, &sha, resource)?;
        }
    }
    if cover_cleared
        || (album.cover_action == CoverAction::KeepLocal && current_cover.is_none())
    {
        clear_album_cover(&tx, &album.album_uid)?;
    }
    tx.execute(
        "UPDATE audio_works SET
             title = ?2,
             album_artist = ?3,
             year = ?4,
             genre = ?5,
             ambient_color = ?6,
             cover_path = ?7,
             cover_thumb = ?8,
             updated_at = ?9
         WHERE id = ?1",
        params![
            work_id,
            album.title,
            album.album_artist,
            album.year,
            album.genre,
            album.ambient_color,
            new_cover_path,
            new_cover_thumb,
            store::now_ms(),
        ],
    )
    .map_err(|error| format!("更新音频专辑字段失败：{error}"))?;
    tx.commit()
        .map_err(|error| format!("提交音频专辑落库事务失败：{error}"))?;
    Ok(AlbumApplyOutcome::Applied(AlbumApplyResult {
        cover_cleared,
        cover_downloaded,
    }))
}

/// 应用远端专辑删除（`album:<uid>` tombstone）：软删主库里该 uid 的活跃作品及其曲目。
fn apply_remote_album_delete(
    conn: &Connection,
    main: &MainAudio,
    key: &str,
) -> Result<usize, String> {
    let uid = key.strip_prefix("album:").unwrap_or(key);
    let Some(rows) = main.work_rows.get(uid) else {
        return Ok(0);
    };
    let active: Vec<i64> = rows
        .iter()
        .filter(|(_, deleted)| !*deleted)
        .map(|(id, _)| *id)
        .collect();
    if active.is_empty() {
        return Ok(0);
    }
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("开启音频专辑删除事务失败：{error}"))?;
    for work_id in &active {
        store::delete_audio_work(&tx, *work_id)
            .map_err(|error| format!("应用远端删除音频专辑失败：{error}"))?;
    }
    tx.commit()
        .map_err(|error| format!("提交音频专辑删除事务失败：{error}"))?;
    Ok(active.len())
}

fn delete_remote_track(conn: &Connection, uid: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE audio_assets
         SET deleted_at = COALESCE(deleted_at, ?2), updated_at = ?2
         WHERE uid = ?1",
        params![uid, store::now_ms()],
    )
    .map_err(|error| format!("应用远端删除音频失败：{error}"))?;
    Ok(())
}

// ============================================================================
// TaskDraft
// ============================================================================

fn upsert_track_draft(entity: &TrackEntity) -> TaskDraft {
    TaskDraft {
        key: entity.key.clone(),
        op: "track.upsert".to_string(),
        fields: entity.fields.clone(),
        resources: Vec::new(),
    }
}

fn upsert_album_draft(entity: &AlbumEntity) -> TaskDraft {
    TaskDraft {
        key: entity.key.clone(),
        op: "album.upsert".to_string(),
        fields: entity.fields.clone(),
        resources: entity.resources.clone(),
    }
}

fn delete_track_draft(uid: &str) -> TaskDraft {
    TaskDraft {
        key: uid.to_string(),
        op: "track.delete".to_string(),
        fields: json!({}),
        resources: Vec::new(),
    }
}

fn delete_album_draft(key: &str) -> TaskDraft {
    TaskDraft {
        key: key.to_string(),
        op: "album.delete".to_string(),
        fields: json!({}),
        resources: Vec::new(),
    }
}

// ============================================================================
// 基线（last-synced hash）
// ============================================================================

/// 基线条目。`version`：1 = 旧 v5 规范（旧 key / 旧曲目字段），2 = v5.1 规范。
#[derive(Clone, Debug)]
struct BaseEntry {
    main_hash: String,
    engine_hash: String,
    version: u8,
}

fn ensure_baseline_table(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS sync_v5_audio_bridge (
            entity_key TEXT PRIMARY KEY,
            main_hash TEXT NOT NULL,
            engine_hash TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );",
    )
    .map_err(|error| format!("创建 v5 音频对账表失败：{error}"))?;
    let has_version = {
        let mut statement = conn
            .prepare("PRAGMA table_info(sync_v5_audio_bridge)")
            .map_err(|error| format!("检查 v5 音频对账表结构失败：{error}"))?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|error| format!("检查 v5 音频对账表结构失败：{error}"))?;
        let mut found = false;
        for row in rows {
            if row.map_err(|error| format!("检查 v5 音频对账表结构失败：{error}"))? == "hash_version" {
                found = true;
                break;
            }
        }
        found
    };
    if !has_version {
        // 旧库已有基线行：默认 1（旧 v5 格式 hash）。新写入的行一律是 3（封面资源化格式）。
        match conn.execute_batch(
            "ALTER TABLE sync_v5_audio_bridge
             ADD COLUMN hash_version INTEGER NOT NULL DEFAULT 1;",
        ) {
            Ok(()) => {}
            Err(error) if error.to_string().contains("duplicate column name") => {}
            Err(error) => {
                return Err(format!("给 v5 音频对账表补 hash_version 失败：{error}"));
            }
        }
    }
    Ok(())
}

fn load_baseline(conn: &Connection) -> Result<HashMap<String, BaseEntry>, String> {
    let mut statement = conn
        .prepare("SELECT entity_key, main_hash, engine_hash, hash_version FROM sync_v5_audio_bridge")
        .map_err(|error| format!("读取 v5 音频对账表失败：{error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .map_err(|error| format!("读取 v5 音频对账表失败：{error}"))?;
    let mut out = HashMap::new();
    for row in rows {
        let (key, main_hash, engine_hash, version) =
            row.map_err(|error| format!("读取 v5 音频对账行失败：{error}"))?;
        // 旧版本留下的“各存各的 hash”会把字段差异永久锁住；遇到这种旧基线直接忽略。
        if main_hash == engine_hash {
            out.insert(
                key,
                BaseEntry {
                    main_hash,
                    engine_hash,
                    version: version.clamp(1, 3) as u8,
                },
            );
        }
    }
    Ok(out)
}

fn store_baseline(
    conn: &mut Connection,
    values: &HashMap<String, BaseEntry>,
) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|error| format!("写入 v5 音频对账表失败：{error}"))?;
    tx.execute("DELETE FROM sync_v5_audio_bridge", [])
        .map_err(|error| format!("清理 v5 音频对账表失败：{error}"))?;
    let now = store::now_ms();
    for (key, entry) in values {
        if entry.main_hash != entry.engine_hash {
            continue;
        }
        tx.execute(
            "INSERT INTO sync_v5_audio_bridge(entity_key, main_hash, engine_hash, updated_at, hash_version)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                key,
                entry.main_hash,
                entry.engine_hash,
                now,
                entry.version as i64
            ],
        )
        .map_err(|error| format!("写入 v5 音频对账行失败：{error}"))?;
    }
    tx.commit()
        .map_err(|error| format!("提交 v5 音频对账表失败：{error}"))
}

/// 给 v48 之后新建的活跃作品分配稳定 `album_uid`。
///
/// 规则（`pre_existing` = 解析 engine 之前 `audio_album_ids` 里已有的旧 key）：
/// - 旧 key 已有映射（本地已有过该专辑/已删除过该专辑），或 engine 里有该旧 key 的
///   墓碑（旧 v5 已删除）→ 这是“重建/新专辑”，拿随机 UUIDv4，绝不复用旧 uid；
/// - 否则 → 旧 key 的确定性 uid，并写入 `audio_album_ids`：
///   - 首次创建同名专辑的多台设备 / 重装后重新导入 / 旧 engine 里还有该旧 key 活跃实体
///     时都能收敛到同一个 uid；
///   - 删除后再创建时映射已存在，自然走随机分支（新 uid）。
fn assign_album_uids_for_new_works(
    conn: &mut Connection,
    pre_existing_legacy_keys: &HashSet<String>,
    legacy_tombstone_keys: &HashSet<String>,
) -> Result<usize, String> {
    let pending: Vec<(i64, String, String, Option<String>)> = {
        let mut statement = conn
            .prepare(
                "SELECT id, content_kind, title, album_artist FROM audio_works
                 WHERE deleted_at IS NULL AND (album_uid IS NULL OR TRIM(album_uid) = '')
                 ORDER BY id",
            )
            .map_err(|error| format!("读取待分配 album_uid 的音频作品失败：{error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .map_err(|error| format!("读取待分配 album_uid 的音频作品失败：{error}"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|error| format!("读取待分配 album_uid 的音频作品失败：{error}"))?);
        }
        out
    };
    if pending.is_empty() {
        return Ok(0);
    }
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("开启专辑 uid 分配事务失败：{error}"))?;
    let mut assigned = 0usize;
    for (id, content_kind, title, album_artist) in &pending {
        let legacy_key = legacy_album_key(content_kind, title, album_artist.as_deref());
        let rebuilt = pre_existing_legacy_keys.contains(&legacy_key)
            || legacy_tombstone_keys.contains(&legacy_key);
        let uid = if rebuilt {
            store::new_audio_album_uid(&tx)
                .map_err(|error| format!("生成随机专辑 uid 失败：{error}"))?
        } else {
            store::ensure_audio_album_legacy_mapping(&tx, &legacy_key)
                .map_err(|error| format!("生成专辑 uid 映射失败：{error}"))?
        };
        tx.execute(
            "UPDATE audio_works SET album_uid = ?2 WHERE id = ?1",
            params![id, uid],
        )
        .map_err(|error| format!("写入专辑 uid 失败：{error}"))?;
        assigned += 1;
    }
    tx.commit()
        .map_err(|error| format!("提交专辑 uid 分配失败：{error}"))?;
    Ok(assigned)
}

// ============================================================================
// 三方合并判定
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MergeAction {
    /// 两侧内容相同（相对基线都没变，或改成了同一内容）。
    Same,
    /// 仅本地改了：本地赢。
    Local,
    /// 仅远端改了：远端赢。
    Remote,
    /// 两侧都改了且内容不同：本地赢 + 记一次冲突（与旧桥策略一致）。
    ConflictLocal,
}

fn three_way(base_main: &str, base_engine: &str, main_hash: &str, engine_hash: &str) -> MergeAction {
    let main_changed = main_hash != base_main;
    let engine_changed = engine_hash != base_engine;
    match (main_changed, engine_changed) {
        (false, false) => MergeAction::Same,
        (true, false) => MergeAction::Local,
        (false, true) => MergeAction::Remote,
        (true, true) => {
            if main_hash == engine_hash {
                MergeAction::Same
            } else {
                MergeAction::ConflictLocal
            }
        }
    }
}

// ============================================================================
// 基线重建
// ============================================================================

/// 由最终两侧状态生成新基线：
/// - 两侧都存在且 v5.1 hash 相等 → 记新基线（hash_version=3）；
/// - 两侧都存在但 hash 不等（冲突/未收敛）→ 保留旧基线（含旧 key 基线回退）；
/// - 被跳过/失败的 key → 保留旧基线；
/// - 只有一侧还存在（等待下一轮删除/恢复）→ 保留旧基线（仅限非旧 key）；两侧都不存在才清理；
/// - 旧 `album:<hash>` 基线条目不再保留（迁移后只认 `album:<uid>`）。
fn build_next_baseline(
    final_main: &AudioState,
    final_engine: &EngineAudio,
    old: &HashMap<String, BaseEntry>,
    skipped: &HashSet<String>,
    uid_to_legacy: &HashMap<String, String>,
) -> HashMap<String, BaseEntry> {
    let mut out: HashMap<String, BaseEntry> = HashMap::new();
    let legacy_base_for = |key: &str,
                           main_album: Option<&AlbumEntity>,
                           engine_album: Option<&AlbumEntity>|
     -> Option<BaseEntry> {
        if !key.starts_with("album:") {
            return None;
        }
        let uid = key.strip_prefix("album:").unwrap_or(key);
        let mut candidates: Vec<String> = Vec::new();
        if let Some(album) = main_album {
            if let Some(legacy) = &album.legacy_key {
                candidates.push(legacy.clone());
            }
        }
        if let Some(album) = engine_album {
            if let Some(legacy) = &album.legacy_key {
                candidates.push(legacy.clone());
            }
        }
        if let Some(legacy) = uid_to_legacy.get(uid) {
            candidates.push(legacy.clone());
        }
        candidates.into_iter().find_map(|legacy| old.get(&legacy).cloned())
    };

    for (uid, main_track) in &final_main.tracks {
        if is_test_key(uid) || skipped.contains(uid) {
            continue;
        }
        if let Some(engine_track) = final_engine.tracks.get(uid) {
            let main_hash = track_hash(main_track);
            let engine_hash = track_hash(engine_track);
            if main_hash == engine_hash {
                out.insert(
                    uid.clone(),
                    BaseEntry {
                        main_hash,
                        engine_hash,
                        version: BASELINE_HASH_VERSION,
                    },
                );
            } else if let Some(base) = old.get(uid) {
                out.insert(uid.clone(), base.clone());
            }
        }
    }
    for (key, main_album) in &final_main.albums {
        if is_test_key(key) || skipped.contains(key) {
            continue;
        }
        if let Some(engine_album) = final_engine.albums.get(key) {
            let main_hash = album_hash(main_album);
            let engine_hash = album_hash(engine_album);
            if main_hash == engine_hash {
                out.insert(
                    key.clone(),
                    BaseEntry {
                        main_hash,
                        engine_hash,
                        version: BASELINE_HASH_VERSION,
                    },
                );
            } else if let Some(base) = old
                .get(key)
                .cloned()
                .or_else(|| legacy_base_for(key, Some(main_album), Some(engine_album)))
            {
                out.insert(key.clone(), base);
            }
        }
    }
    for key in skipped {
        if out.contains_key(key) {
            continue;
        }
        if let Some(base) = old.get(key) {
            out.insert(key.clone(), base.clone());
        } else if let Some(base) = legacy_base_for(
            key,
            final_main.albums.get(key),
            final_engine.albums.get(key),
        ) {
            out.insert(key.clone(), base);
        }
    }
    for (key, base) in old {
        if out.contains_key(key) {
            continue;
        }
        // 旧 key 基线（album:<hash>）不保留：v5.1 只认 album:<uid>。
        if key.starts_with("album:") && !store::is_audio_album_uid_key(key) {
            continue;
        }
        let in_main = if key.starts_with("album:") {
            final_main.albums.contains_key(key)
        } else {
            final_main.tracks.contains_key(key)
        };
        let in_engine = if key.starts_with("album:") {
            final_engine.albums.contains_key(key)
        } else {
            final_engine.tracks.contains_key(key)
        };
        if in_main != in_engine {
            out.insert(key.clone(), base.clone());
        }
    }
    out
}

// ============================================================================
// 桥接主流程
// ============================================================================

/// 真实音频库与 v5 audio 域对账（v5.1 / audio schema 2）。
///
/// 读主库失败/不完整时返回 `Ok(report)` 且 `skipped=true`：不提交删除、不推进基线。
pub fn bridge_audio<T: Transport>(
    engine: &mut SyncEngine<T>,
    main_db_path: &Path,
) -> Result<AudioBridgeReport, String> {
    let mut conn = match store::open_db(main_db_path) {
        Ok(conn) => conn,
        Err(error) => {
            return Ok(skipped_report(format!(
                "打开主库音频桥接数据库失败：{error}"
            )))
        }
    };
    if let Err(error) = ensure_baseline_table(&conn) {
        return Ok(skipped_report(error));
    }
    if let Err(error) = ensure_cover_schema(&conn) {
        return Ok(skipped_report(error));
    }
    let app_data = main_db_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let baseline = match load_baseline(&conn) {
        Ok(baseline) => baseline,
        Err(error) => return Ok(skipped_report(error)),
    };
    // 解析 engine 之前先记下已登记的旧 key：解析旧 engine 实体/墓碑时会补登记映射，
    // 新作品是否需要随机 uid（重建）必须看“解析之前是否已有映射”。
    let pre_existing_legacy_keys: HashSet<String> = match store::audio_album_legacy_keys(&conn) {
        Ok(keys) => keys.into_iter().collect(),
        Err(error) => return Ok(skipped_report(format!("读取旧专辑 key 映射失败：{error}"))),
    };
    let engine_value = match engine.export_domain_state("audio") {
        Ok(value) => value,
        Err(error) => return Ok(skipped_report(format!("导出 v5 audio 状态失败：{error}"))),
    };
    let engine_audio = match parse_engine_state(&conn, &engine_value) {
        Ok(state) => state,
        Err(error) => return Ok(skipped_report(format!("解析 v5 audio 状态失败：{error}"))),
    };
    let legacy_tombstone_keys: HashSet<String> = engine_audio
        .old_album_tombstone_keys
        .keys()
        .cloned()
        .collect();
    let newly_assigned = match assign_album_uids_for_new_works(
        &mut conn,
        &pre_existing_legacy_keys,
        &legacy_tombstone_keys,
    ) {
        Ok(count) => count,
        Err(error) => {
            return Ok(skipped_report(format!("分配专辑 uid 失败：{error}")));
        }
    };
    let main = match read_main_audio_with_conn(&conn, &app_data) {
        Ok(main) => main,
        Err(error) => {
            return Ok(skipped_report(format!("读取主库音频状态失败：{error}")));
        }
    };
    let mut report = AudioBridgeReport {
        album_uids_assigned: newly_assigned,
        ..Default::default()
    };

    let mut local_track_upserts: Vec<TrackEntity> = Vec::new();
    let mut local_album_upserts: Vec<AlbumEntity> = Vec::new();
    let mut local_track_deletes: Vec<String> = Vec::new();
    let mut local_album_deletes: Vec<String> = Vec::new();
    let mut remote_track_updates: Vec<TrackEntity> = Vec::new();
    let mut remote_track_deletes: Vec<String> = Vec::new();
    let mut remote_album_updates: Vec<AlbumEntity> = Vec::new();
    let mut remote_album_deletes: Vec<String> = Vec::new();
    // 规划阶段就发现“封面资源缺失/不一致”的专辑（uid, 原因）：保留旧封面、跳过本轮。
    let mut remote_album_deferred: Vec<(String, String)> = Vec::new();

    // ── 音频曲目 ───────────────────────────────────────────────
    let track_keys: BTreeSet<String> = main
        .state
        .tracks
        .keys()
        .chain(engine_audio.tracks.keys())
        .chain(baseline.keys().filter(|key| !key.starts_with("album:")))
        .cloned()
        .collect();
    for uid in track_keys {
        if is_test_key(&uid) {
            continue;
        }
        let main_track = main.state.tracks.get(&uid);
        let engine_track = engine_audio.tracks.get(&uid);
        let wire_legacy = engine_audio.track_wire_legacy.contains(&uid);
        let needs_rewrite = engine_audio.track_needs_rewrite.contains(&uid);
        let base = baseline.get(&uid);
        let new_base = base.filter(|entry| entry.version >= 2);
        let old_base = base.filter(|entry| entry.version <= 1);
        if engine_audio.tombstones.contains(&uid) {
            // 曲目墓碑 v5/v5.1 同 key：同一套规则。
            if main_track.is_some() {
                remote_track_deletes.push(uid);
            }
            continue;
        }
        match (main_track, engine_track) {
            (Some(main_t), Some(engine_t)) => {
                let new_main = track_hash(main_t);
                let new_engine = track_hash(engine_t);
                let old_main = legacy_track_hash(main_t);
                let old_engine = legacy_track_hash(engine_t);
                if let Some(base) = new_base {
                    // v5.1 基线：直接按新格式 hash 三方合并。
                    match three_way(&base.main_hash, &base.engine_hash, &new_main, &new_engine) {
                        MergeAction::Same => {
                            if needs_rewrite {
                                local_track_upserts.push(main_t.clone());
                            }
                        }
                        MergeAction::Local => local_track_upserts.push(main_t.clone()),
                        MergeAction::Remote => remote_track_updates.push(engine_t.clone()),
                        MergeAction::ConflictLocal => {
                            report.conflicts += 1;
                            local_track_upserts.push(main_t.clone());
                        }
                    }
                } else if let Some(base) = old_base {
                    // 旧格式基线（迁移轮）：内容变化用旧 hash 判断，产出新格式。
                    match three_way(&base.main_hash, &base.engine_hash, &old_main, &old_engine) {
                        MergeAction::Same => {
                            if needs_rewrite {
                                local_track_upserts.push(main_t.clone());
                            }
                        }
                        MergeAction::Local => local_track_upserts.push(main_t.clone()),
                        MergeAction::Remote => {
                            remote_track_updates.push(engine_t.clone());
                            if needs_rewrite {
                                local_track_upserts.push(engine_t.clone());
                            }
                        }
                        MergeAction::ConflictLocal => {
                            if old_main == old_engine {
                                if needs_rewrite {
                                    local_track_upserts.push(main_t.clone());
                                }
                            } else {
                                report.conflicts += 1;
                                local_track_upserts.push(main_t.clone());
                            }
                        }
                    }
                } else if wire_legacy {
                    // 无基线 + 旧格式实体：先用旧 hash 判断内容是否一致；
                    // 不一致时沿用“engine 优先，本地空字段补空”的首次接入合并。
                    if old_main == old_engine {
                        local_track_upserts.push(main_t.clone());
                    } else {
                        let merged = merge_initial_track(main_t, engine_t);
                        if track_hash(&merged) == new_engine {
                            remote_track_updates.push(engine_t.clone());
                            local_track_upserts.push(engine_t.clone());
                        } else {
                            remote_track_updates.push(merged.clone());
                            local_track_upserts.push(merged);
                        }
                    }
                } else {
                    // 无基线 + 新格式实体：首次接入合并。
                    if new_main != new_engine {
                        let merged = merge_initial_track(main_t, engine_t);
                        if track_hash(&merged) == new_engine {
                            remote_track_updates.push(engine_t.clone());
                        } else {
                            remote_track_updates.push(merged.clone());
                            local_track_upserts.push(merged);
                        }
                    } else if needs_rewrite {
                        local_track_upserts.push(main_t.clone());
                    }
                }
            }
            (Some(main_t), None) => {
                // engine 没有这首：若来源是 remote（由远端任务落地的本地投影），
                // 不把它当成本地新建再发布，等远端来源恢复/重发；只有本机创建
                // 的曲目才在 engine 缺失时由本机重新发布。
                if !main.remote_track_uids.contains(&uid) {
                    local_track_upserts.push(main_t.clone());
                }
            }
            (None, Some(engine_t)) => {
                let status = main.row_status.get(&uid);
                let hidden = status
                    .map(|row| row.deleted_at.is_some() || row.duplicate_of.unwrap_or(0) != 0)
                    .unwrap_or(false);
                if hidden || base.is_some() {
                    // 本地已删除/隐藏，或本地物理清掉：提交删除（旧格式实体一并 tombstone）。
                    local_track_deletes.push(uid);
                } else {
                    // 远端新曲目：应用到主库；旧格式实体同时重写为 v5.1 字段。
                    remote_track_updates.push(engine_t.clone());
                    if needs_rewrite {
                        local_track_upserts.push(engine_t.clone());
                    }
                }
            }
            (None, None) => {}
        }
    }

    let mut skipped_keys: HashSet<String> = HashSet::new();
    let mut first_error: Option<String> = None;

    // ── 先应用远端曲目删除/更新 ────────────────────────────────
    for uid in &remote_track_deletes {
        match delete_remote_track(&conn, uid) {
            Ok(()) => report.remote_track_deletes += 1,
            Err(error) => {
                skipped_keys.insert(uid.clone());
                first_error.get_or_insert(error);
            }
        }
    }
    let mut duplicate_track_deletes: Vec<String> = Vec::new();
    for entity in &remote_track_updates {
        match apply_remote_track(&conn, entity) {
            Ok(TrackApplyOutcome::Applied) => report.remote_track_upserts += 1,
            Ok(TrackApplyOutcome::Duplicate) => {
                // 远端曲目与本机已有曲目是精确重复：提交 track.delete 墓碑，
                // 让各设备把旧 uid 的那一行隐藏，而不是覆盖当前 uid。
                duplicate_track_deletes.push(entity.key.clone());
            }
            Ok(TrackApplyOutcome::DeletedAlbum) => {
                // 远端曲目要落到的专辑在本地已删除：不复活，提交 track.delete 墓碑。
                report.remote_track_skipped_deleted_album += 1;
                duplicate_track_deletes.push(entity.key.clone());
            }
            Err(error) => {
                skipped_keys.insert(entity.key.clone());
                first_error.get_or_insert(error);
            }
        }
    }
    local_track_deletes.extend(duplicate_track_deletes.iter().cloned());
    // 精确重复/已删专辑的曲目不提交 upsert（否则先 tombstone 再 upsert 会撞墓碑）。
    let duplicate_keys: HashSet<String> = duplicate_track_deletes.iter().cloned().collect();
    local_track_upserts.retain(|entity| !duplicate_keys.contains(&entity.key));
    local_track_deletes.retain(|uid| !skipped_keys.contains(uid));
    local_track_upserts.retain(|entity| !skipped_keys.contains(&entity.key));

    // 提交本地曲目删除 / upsert；失败则保留旧基线、下一轮重试。
    if !local_track_deletes.is_empty() {
        let drafts: Vec<TaskDraft> = local_track_deletes
            .iter()
            .map(|uid| delete_track_draft(uid))
            .collect();
        if let Err(error) = engine.submit_local_change("audio", drafts) {
            report.error = Some(format!("提交本地音频删除到 v5 失败：{error}"));
            report.skipped = true;
            eprintln!("wenman: v5 音频桥：{}", report.error.as_deref().unwrap_or(""));
            return Ok(report);
        }
        report.local_track_deletes = local_track_deletes.len();
    }
    if !local_track_upserts.is_empty() {
        report.migrated_legacy_tracks = local_track_upserts
            .iter()
            .filter(|entity| engine_audio.track_wire_legacy.contains(&entity.key))
            .count();
        let drafts: Vec<TaskDraft> = local_track_upserts.iter().map(upsert_track_draft).collect();
        if let Err(error) = engine.submit_local_change("audio", drafts) {
            report.migrated_legacy_tracks = 0;
            report.error = Some(format!("提交本地音频到 v5 失败：{error}"));
            report.skipped = true;
            eprintln!("wenman: v5 音频桥：{}", report.error.as_deref().unwrap_or(""));
            return Ok(report);
        }
        report.local_track_upserts = local_track_upserts.len();
    }

    // ── 曲目落库后再处理专辑 ───────────────────────────────────
    let main_after_tracks = match read_main_audio_with_conn(&conn, &app_data) {
        Ok(main) => main,
        Err(error) => {
            report.error = Some(format!("读取主库音频状态失败：{error}"));
            report.skipped = true;
            return Ok(report);
        }
    };
    let mut album_uids: BTreeSet<String> = BTreeSet::new();
    for key in main_after_tracks.state.albums.keys() {
        if let Some(uid) = key.strip_prefix("album:") {
            album_uids.insert(uid.to_string());
        }
    }
    for uid in main_after_tracks.work_rows.keys() {
        album_uids.insert(uid.clone());
    }
    for key in engine_audio.albums.keys() {
        if let Some(uid) = key.strip_prefix("album:") {
            album_uids.insert(uid.to_string());
        }
    }
    for key in engine_audio.tombstones.iter() {
        if let Some(uid) = key.strip_prefix("album:") {
            album_uids.insert(uid.to_string());
        }
    }
    for uid in engine_audio.old_keys_by_uid.keys() {
        album_uids.insert(uid.clone());
    }
    for key in baseline.keys() {
        if let Some(rest) = key.strip_prefix("album:") {
            if store::is_audio_album_uid_key(key) {
                album_uids.insert(rest.to_string());
            } else {
                // 旧 key 基线：映射回 uid，保证迁移轮能用到旧基线并清理它。
                match store::ensure_audio_album_legacy_mapping(&conn, key) {
                    Ok(uid) => {
                        album_uids.insert(uid);
                    }
                    Err(error) => {
                        report.error = Some(format!("读取旧专辑 key 映射失败：{error}"));
                        report.skipped = true;
                        return Ok(report);
                    }
                }
            }
        }
    }

    let mut pending_retire: Vec<(String, String)> = Vec::new();
    for uid in album_uids {
        let key = format!("album:{uid}");
        if is_test_key(&key) {
            continue;
        }
        let main_album = main_after_tracks.state.albums.get(&key);
        let presence = album_presence(&main_after_tracks, &key);
        let engine_album = engine_audio.albums.get(&key);
        let wire_legacy = engine_audio.album_wire_legacy.contains_key(&key);
        let needs_rewrite = engine_audio.album_needs_rewrite.contains(&key);
        let new_tombstone = engine_audio.tombstones.contains(&key);
        let old_entity_keys: Vec<String> = engine_audio
            .old_keys_by_uid
            .get(&uid)
            .map(|keys| {
                keys.iter()
                    .filter(|old_key| engine_audio.old_album_entity_keys.contains(*old_key))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let old_tombstones: Vec<String> = engine_audio
            .old_keys_by_uid
            .get(&uid)
            .map(|keys| {
                keys.iter()
                    .filter(|old_key| engine_audio.old_album_tombstone_keys.contains_key(*old_key))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        for old_key in &old_entity_keys {
            pending_retire.push((uid.clone(), old_key.clone()));
        }
        let has_old_entity = !old_entity_keys.is_empty();
        let has_old_tombstone = !old_tombstones.is_empty();
        // 基线条目：
        // - new_base：hash_version >= 3（当前封面资源格式，canonical 新 key）；
        // - v2_base：hash_version == 2（v5.1 首版：新 key，但 fields 带 cover_thumb）；
        // - old_base：hash_version == 1（旧 v5 格式；旧 key H 或 canonical key 上的旧行）。
        let new_base = baseline.get(&key).filter(|entry| entry.version >= 3);
        let v2_base = baseline.get(&key).filter(|entry| entry.version == 2);
        let old_base = {
            let mut candidates: Vec<String> = Vec::new();
            if let Some(old_key) = engine_audio.album_wire_legacy.get(&key) {
                candidates.push(old_key.clone());
            }
            if let Some(album) = engine_album {
                if let Some(legacy) = &album.legacy_key {
                    candidates.push(legacy.clone());
                }
            }
            if let Some(album) = main_album {
                if let Some(legacy) = &album.legacy_key {
                    candidates.push(legacy.clone());
                }
            }
            candidates.extend(old_tombstones.iter().cloned());
            candidates.push(key.clone());
            candidates
                .into_iter()
                .find_map(|old_key| baseline.get(&old_key).filter(|entry| entry.version <= 1))
        };

        // ── 新 key 墓碑：权威删除信号 ──
        if new_tombstone {
            if matches!(
                presence,
                AlbumPresence::ActiveWithTracks | AlbumPresence::ActiveNoTracks
            ) {
                remote_album_deletes.push(uid.clone());
            }
            continue;
        }

        // ── 本地已软删：把删除同步出去（迁移轮也把旧 v5 删除补发到新 key） ──
        if matches!(presence, AlbumPresence::Deleted) {
            let known = engine_album.is_some()
                || has_old_entity
                || has_old_tombstone
                || new_base.is_some()
                || old_base.is_some();
            if known {
                local_album_deletes.push(uid.clone());
            }
            continue;
        }

        // ── 活跃作品但当前没有可见曲目：旧 key 实体只退役，不迁移内容、不删主库 ──
        if matches!(presence, AlbumPresence::ActiveNoTracks) {
            continue;
        }

        // ── ActiveWithTracks / Unknown ──
        match (main_album, engine_album) {
            (Some(main_a), Some(engine_a)) => {
                // 封面迁移轮：v5.1 首版 v2 基线 / 旧 v5 基线 / 带旧封面字段的实体 / 无基线旧实体。
                let plan_result: Option<Result<RemoteAlbumPlan, String>> = if let Some(base) = new_base {
                    let main_hash = album_hash(main_a);
                    let engine_hash = album_hash(engine_a);
                    match three_way(&base.main_hash, &base.engine_hash, &main_hash, &engine_hash) {
                        MergeAction::Same => {
                            if needs_rewrite {
                                local_album_upserts.push(main_a.clone());
                            }
                            None
                        }
                        MergeAction::Local => {
                            local_album_upserts.push(main_a.clone());
                            None
                        }
                        MergeAction::ConflictLocal => {
                            if main_hash == engine_hash {
                                if needs_rewrite {
                                    local_album_upserts.push(main_a.clone());
                                }
                            } else {
                                report.conflicts += 1;
                                local_album_upserts.push(main_a.clone());
                            }
                            None
                        }
                        MergeAction::Remote => Some(plan_remote_album(Some(main_a), engine_a, false)),
                    }
                } else if let Some(base) = v2_base {
                    // v5.1 首版基线（fields 仍带 cover_thumb）：内容变化按 v2 hash 判断，
                    // 然后把专辑迁成封面资源格式（本地原图/旧 thumb 优先，不被远端旧 thumb 降级）。
                    let main_hash = album_hash_v2(main_a);
                    let engine_hash = album_hash_v2(engine_a);
                    match three_way(&base.main_hash, &base.engine_hash, &main_hash, &engine_hash) {
                        MergeAction::Same | MergeAction::Local => {
                            local_album_upserts.push(main_a.clone());
                            None
                        }
                        MergeAction::ConflictLocal => {
                            if main_hash == engine_hash {
                                local_album_upserts.push(main_a.clone());
                            } else {
                                report.conflicts += 1;
                                local_album_upserts.push(main_a.clone());
                            }
                            None
                        }
                        MergeAction::Remote => {
                            if main_a.local_cover.is_some() {
                                let merged = album_metadata_with_cover(
                                    Some(main_a),
                                    engine_a,
                                    main_a.local_cover.as_ref(),
                                    CoverAction::KeepLocal,
                                );
                                Some(Ok(RemoteAlbumPlan {
                                    update: merged.clone(),
                                    local_merge: Some(merged),
                                }))
                            } else {
                                Some(plan_remote_album(Some(main_a), engine_a, true))
                            }
                        }
                    }
                } else if let Some(base) = old_base {
                    let main_hash = legacy_album_hash(main_a);
                    let engine_hash = legacy_album_hash(engine_a);
                    match three_way(&base.main_hash, &base.engine_hash, &main_hash, &engine_hash) {
                        MergeAction::Same => {
                            if needs_rewrite || engine_a.pre_cover {
                                local_album_upserts.push(main_a.clone());
                            }
                            None
                        }
                        MergeAction::Local => {
                            local_album_upserts.push(main_a.clone());
                            None
                        }
                        MergeAction::ConflictLocal => {
                            if main_hash == engine_hash {
                                if needs_rewrite || engine_a.pre_cover {
                                    local_album_upserts.push(main_a.clone());
                                }
                            } else {
                                report.conflicts += 1;
                                local_album_upserts.push(main_a.clone());
                            }
                            None
                        }
                        MergeAction::Remote => Some(plan_remote_album(Some(main_a), engine_a, true)),
                    }
                } else if engine_a.pre_cover {
                    // 无基线 + 旧封面格式实体：先比旧格式 hash；相同只迁移格式（本地封面优先），
                    // 不同则首次接入合并（engine 元数据优先 + 本地原图优先 / 旧 thumb 仅迁移）。
                    let (main_hash, engine_hash) = if wire_legacy {
                        (legacy_album_hash(main_a), legacy_album_hash(engine_a))
                    } else {
                        (album_hash_v2(main_a), album_hash_v2(engine_a))
                    };
                    if main_hash == engine_hash {
                        local_album_upserts.push(main_a.clone());
                        None
                    } else {
                        Some(Ok(plan_initial_migration_album(main_a, engine_a)))
                    }
                } else {
                    // 无基线 + 新格式实体：首次接入合并（空封面不覆盖本地；显式清空清本地；
                    // 远端资源优先下载；本地已有同内容则不下载）。
                    let main_hash = album_hash(main_a);
                    let engine_hash = album_hash(engine_a);
                    if main_hash == engine_hash {
                        if needs_rewrite {
                            local_album_upserts.push(main_a.clone());
                        }
                        None
                    } else {
                        Some(plan_remote_album(Some(main_a), engine_a, false))
                    }
                };
                match plan_result {
                    Some(Ok(plan)) => {
                        if let Some(local) = plan.local_merge {
                            if !local_album_upserts.iter().any(|entity| entity.key == local.key) {
                                local_album_upserts.push(local);
                            }
                        }
                        remote_album_updates.push(plan.update);
                    }
                    Some(Err(reason)) => remote_album_deferred.push((uid.clone(), reason)),
                    None => {}
                }
            }
            (Some(main_a), None) => {
                // engine 没有该 uid 的实体（可能只有旧 key 墓碑/旧实体已退役/engine 重置）：
                // 不删主库；本机创建的专辑重新提交本地状态，远端同步落地的
                // 专辑投影则不反向发布（见 v49 sync_origin 标签）。
                if !main_after_tracks.remote_album_uids.contains(&uid) {
                    local_album_upserts.push(main_a.clone());
                }
            }
            (None, Some(engine_a)) => {
                // 主库没有该 uid 的可见作品（Unknown）。
                if (wire_legacy || engine_a.pre_cover)
                    && engine_audio.track_album_uids.contains(&uid)
                {
                    // 旧 key / 旧封面格式专辑：engine 有曲目引用时才采纳；否则只退役旧 key。
                    let plan = plan_adopt_legacy_album(engine_a);
                    if let Some(local) = plan.local_merge {
                        if !local_album_upserts.iter().any(|entity| entity.key == local.key) {
                            local_album_upserts.push(local);
                        }
                    }
                    remote_album_updates.push(plan.update);
                }
                // 新 key 实体 + 主库无作品：等曲目落库后再应用（与旧桥一致）。
            }
            (None, None) => {}
        }
    }

    // 规划阶段就确认封面资源缺失/不一致的专辑：保留旧封面、跳过本轮、不推进基线。
    for (uid, reason) in &remote_album_deferred {
        skipped_keys.insert(format!("album:{uid}"));
        report.cover_deferred += 1;
        first_error.get_or_insert(format!(
            "音频专辑 album:{uid} 封面资源缺失/不一致，保留旧封面：{reason}"
        ));
    }

    // ── 准备本地专辑 upsert 的封面（上传/复用 cover 资源；旧 thumb 迁移落盘）──
    let mut prepared_album_upserts: Vec<AlbumEntity> = Vec::with_capacity(local_album_upserts.len());
    for mut entity in local_album_upserts {
        if skipped_keys.contains(&entity.key) {
            continue;
        }
        match prepare_local_album_cover(engine, &conn, &app_data, &mut entity) {
            Ok((uploaded, migrated)) => {
                if uploaded {
                    report.cover_uploads += 1;
                }
                if migrated {
                    report.migrated_legacy_covers += 1;
                }
                prepared_album_upserts.push(entity);
            }
            Err(reason) => {
                skipped_keys.insert(entity.key.clone());
                report.cover_deferred += 1;
                first_error.get_or_insert(format!(
                    "音频专辑 {} 的封面准备失败，跳过本轮：{reason}",
                    entity.key
                ));
            }
        }
    }
    local_album_upserts = prepared_album_upserts;
    // 回推/迁移实体封面准备失败的：对应远端更新也一起跳过（保留旧封面/旧基线，下一轮重试）。
    remote_album_updates.retain(|entity| !skipped_keys.contains(&entity.key));

    // ── 应用远端专辑更新（封面下载/校验在落库事务外；失败保留旧封面）──
    let mut cover_bytes_cache: HashMap<String, Vec<u8>> = HashMap::new();
    for album in &remote_album_updates {
        match apply_remote_album(engine, &conn, &app_data, album, &mut cover_bytes_cache) {
            Ok(AlbumApplyOutcome::Applied(result)) => {
                report.remote_album_upserts += 1;
                if result.cover_cleared {
                    report.cover_cleared += 1;
                }
                if result.cover_downloaded {
                    report.cover_downloads += 1;
                }
            }
            Ok(AlbumApplyOutcome::SkippedDeleted) => {
                // 本地已删除：不复活，交给下一轮本地删除/墓碑路径。
                skipped_keys.insert(album.key.clone());
            }
            Ok(AlbumApplyOutcome::CoverDeferred(reason)) => {
                skipped_keys.insert(album.key.clone());
                report.cover_deferred += 1;
                first_error.get_or_insert(format!(
                    "音频专辑 {} 封面资源缺失/校验失败，保留旧封面：{reason}",
                    album.key
                ));
            }
            Err(error) => {
                skipped_keys.insert(album.key.clone());
                first_error.get_or_insert(error);
            }
        }
    }
    for key in &remote_album_deletes {
        match apply_remote_album_delete(&conn, &main_after_tracks, key) {
            Ok(deleted) => {
                if deleted > 0 {
                    report.remote_album_deletes += 1;
                }
            }
            Err(error) => {
                skipped_keys.insert(key.clone());
                first_error.get_or_insert(error);
            }
        }
    }
    // 旧 key 退役：失败/跳过（内容没落库成功）的 uid 不退役旧实体，留到下一轮重试；
    // 已经退役的旧 key 不再重复提交。
    let retire_keys: Vec<String> = {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut out = Vec::new();
        for (uid, old_key) in &pending_retire {
            if skipped_keys.contains(&format!("album:{uid}"))
                || skipped_keys.contains(uid)
                || is_test_key(old_key)
            {
                continue;
            }
            if seen.insert(old_key.clone()) {
                out.push(old_key.clone());
            }
        }
        out
    };
    local_album_deletes.retain(|uid| !skipped_keys.contains(&format!("album:{uid}")));
    local_album_upserts.retain(|entity| !skipped_keys.contains(&entity.key));

    let mut album_delete_drafts: Vec<TaskDraft> = local_album_deletes
        .iter()
        .map(|uid| delete_album_draft(&format!("album:{uid}")))
        .collect();
    for old_key in &retire_keys {
        album_delete_drafts.push(delete_album_draft(old_key));
    }
    if !album_delete_drafts.is_empty() {
        if let Err(error) = engine.submit_local_change("audio", album_delete_drafts) {
            report.error = Some(format!("提交本地音频专辑删除到 v5 失败：{error}"));
            report.skipped = true;
            eprintln!("wenman: v5 音频桥：{}", report.error.as_deref().unwrap_or(""));
            return Ok(report);
        }
        report.local_album_deletes = local_album_deletes.len();
        report.local_legacy_album_key_retires = retire_keys.len();
    }
    if !local_album_upserts.is_empty() {
        report.migrated_legacy_albums = local_album_upserts
            .iter()
            .filter(|entity| engine_audio.album_needs_rewrite.contains(&entity.key))
            .count();
        let drafts: Vec<TaskDraft> = local_album_upserts
            .iter()
            .map(upsert_album_draft)
            .collect();
        if let Err(error) = engine.submit_local_change("audio", drafts) {
            report.migrated_legacy_albums = 0;
            report.error = Some(format!("提交本地音频专辑到 v5 失败：{error}"));
            report.skipped = true;
            eprintln!("wenman: v5 音频桥：{}", report.error.as_deref().unwrap_or(""));
            return Ok(report);
        }
        report.local_album_upserts = local_album_upserts.len();
    }

    // ── 用实际两侧状态重建 last-synced 基线（只在落库/提交成功后）────
    let final_main = match read_main_audio_with_conn(&conn, &app_data) {
        Ok(main) => main.state,
        Err(error) => {
            report.error = Some(format!("读取主库音频状态失败：{error}"));
            report.skipped = true;
            return Ok(report);
        }
    };
    let final_engine_value = match engine.export_domain_state("audio") {
        Ok(value) => value,
        Err(error) => {
            report.error = Some(format!("导出 v5 audio 状态失败：{error}"));
            report.skipped = true;
            return Ok(report);
        }
    };
    let final_engine = match parse_engine_state(&conn, &final_engine_value) {
        Ok(state) => state,
        Err(error) => {
            report.error = Some(format!("解析 v5 audio 状态失败：{error}"));
            report.skipped = true;
            return Ok(report);
        }
    };
    let uid_to_legacy = match store::audio_album_uid_to_legacy_map(&conn) {
        Ok(map) => map,
        Err(error) => {
            report.error = Some(format!("读取旧专辑 key 映射失败：{error}"));
            report.skipped = true;
            return Ok(report);
        }
    };
    let new_baseline = build_next_baseline(
        &final_main,
        &final_engine,
        &baseline,
        &skipped_keys,
        &uid_to_legacy,
    );
    if let Err(error) = store_baseline(&mut conn, &new_baseline) {
        report.error = Some(error);
        report.skipped = true;
        return Ok(report);
    }
    report.baseline_rows = new_baseline.len();
    if let Some(error) = first_error {
        report.error = Some(error);
    }
    report.skipped = report.skipped || !skipped_keys.is_empty() || report.error.is_some();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wenman_sync_v5::model::{now_ms, TaskOp};
    use wenman_sync_v5::DomainAdapter;
    use wenman_sync_v5::{AudioDomainAdapter, MemoryTransport, SyncEngine};

    type TestEngine = SyncEngine<MemoryTransport>;

    fn temp_db(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wenman-v5-audio-bridge-{}-{}-{}",
            name,
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("wenman.db")
    }

    fn cleanup_db_pair(dir_a: &Path, dir_b: &Path) {
        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    fn seed_audio(path: &Path) -> i64 {
        let conn = store::open_db(path).unwrap();
        let (work_id, _) = store::get_or_create_audio_work(
            &conn,
            store::AUDIO_KIND_MUSIC,
            "Album A",
            Some("Artist A"),
        )
        .unwrap();
        let asset_id = store::upsert_audio_asset(
            &conn,
            work_id,
            store::AUDIO_UNIT_TRACK,
            "song-one.mp3",
            "/tmp/song-one.mp3",
            1234,
            Some("hash-one"),
            Some(120.0),
            Some(44100),
            Some(16),
            Some(2),
            Some(320),
            Some("Artist A"),
            Some("Song One"),
            None,
            Some(1),
        )
        .unwrap();
        store::set_audio_asset_uid(&conn, asset_id, "uid-one").unwrap();
        store::set_audio_asset_remote(&conn, asset_id, -1001234, 42).unwrap();
        conn.execute(
            "UPDATE audio_assets SET song_key = 'song one|artist a', source_preferred = 1,
                lyrics = 'lyrics one' WHERE id = ?1",
            params![asset_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE audio_works SET year = 2021, genre = 'Pop', ambient_color = '#112233',
                cover_thumb = 'data:image/jpeg;base64,AAAA' WHERE id = ?1",
            params![work_id],
        )
        .unwrap();
        work_id
    }

    fn make_engine(transport: &MemoryTransport, name: &str) -> TestEngine {
        let mut engine = SyncEngine::open_in_memory(transport.clone(), name, "test").unwrap();
        engine.register_domain(Box::new(AudioDomainAdapter)).unwrap();
        engine.onboard(now_ms()).unwrap();
        engine
    }

    fn audio_state(engine: &TestEngine) -> Value {
        engine.export_domain_state("audio").unwrap()
    }

    fn audio_entity(engine: &TestEngine, key: &str) -> Option<Value> {
        let state = audio_state(engine);
        state["entities"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entity| entity["key"].as_str() == Some(key))
            .map(|entity| entity["data"].clone())
    }

    fn album_entity_keys(engine: &TestEngine) -> Vec<String> {
        let state = audio_state(engine);
        state["entities"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entity| entity["data"]["kind"].as_str() == Some("album"))
            .filter_map(|entity| entity["key"].as_str().map(str::to_string))
            .collect()
    }

    fn album_tombstones(engine: &TestEngine) -> Vec<String> {
        let state = audio_state(engine);
        state["tombstones"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["key"].as_str().map(str::to_string))
            .filter(|key| key.starts_with("album:"))
            .collect()
    }

    fn track_tombstones(engine: &TestEngine) -> Vec<String> {
        let state = audio_state(engine);
        state["tombstones"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["key"].as_str().map(str::to_string))
            .filter(|key| !key.starts_with("album:"))
            .collect()
    }

    fn baseline_rows(path: &Path) -> i64 {
        store::open_db(path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM sync_v5_audio_bridge", [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    const LEGACY_COVER_DATA_URL: &str = "data:image/jpeg;base64,AAAA";

    /// 旧 160px `cover_thumb`（`AAAA` base64）解码后的原图字节。
    fn legacy_cover_bytes() -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode("AAAA")
            .unwrap()
    }

    fn cover_resource_rows(path: &Path) -> i64 {
        store::open_db(path)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM sync_v5_audio_cover_resource",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn album_cover_rows(path: &Path) -> i64 {
        store::open_db(path)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM sync_v5_audio_album_cover",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn media_message_count(transport: &MemoryTransport, engine: &TestEngine) -> usize {
        engine
            .media_channel()
            .unwrap()
            .map(|channel| transport.channel_message_count(&channel))
            .unwrap_or(0)
    }

    fn album_cover_resource(engine: &TestEngine, key: &str) -> Option<ResourceRef> {
        let data = audio_entity(engine, key)?;
        let resources: Vec<ResourceRef> =
            serde_json::from_value(data.get("resources")?.clone()).ok()?;
        resources
            .into_iter()
            .find(|resource| resource.role == AUDIO_COVER_ROLE)
    }

    fn cover_path_of(path: &Path, album_uid: &str) -> Option<String> {
        store::open_db(path)
            .unwrap()
            .query_row(
                "SELECT cover_path FROM audio_works WHERE album_uid = ?1",
                params![album_uid],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .unwrap()
            .flatten()
    }

    fn cover_thumb_of(path: &Path, album_uid: &str) -> Option<String> {
        store::open_db(path)
            .unwrap()
            .query_row(
                "SELECT cover_thumb FROM audio_works WHERE album_uid = ?1",
                params![album_uid],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .unwrap()
            .flatten()
    }

    /// 读取 `audio_works.cover_path`（相对 app_data）对应的本地字节。
    fn local_cover_bytes(path: &Path, album_uid: &str) -> Option<Vec<u8>> {
        let rel = cover_path_of(path, album_uid)?;
        let abs = if std::path::Path::new(&rel).is_absolute() {
            std::path::PathBuf::from(&rel)
        } else {
            path.parent().unwrap().join(&rel)
        };
        std::fs::read(abs).ok()
    }

    /// 写一张本地原图（`audio_covers/<work_id>/cover.jpg`）并更新 `cover_path`；返回相对路径。
    fn set_original_cover(path: &Path, title: &str, bytes: &[u8], clear_thumb: bool) -> String {
        let conn = store::open_db(path).unwrap();
        let work_id: i64 = conn
            .query_row(
                "SELECT id FROM audio_works WHERE title = ?1 AND deleted_at IS NULL ORDER BY id LIMIT 1",
                params![title],
                |row| row.get(0),
            )
            .unwrap();
        let rel = format!("audio_covers/{work_id}/cover.jpg");
        let abs = path.parent().unwrap().join(&rel);
        std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
        std::fs::write(&abs, bytes).unwrap();
        if clear_thumb {
            conn.execute(
                "UPDATE audio_works SET cover_path = ?2, cover_thumb = NULL WHERE id = ?1",
                params![work_id, rel],
            )
            .unwrap();
        } else {
            conn.execute(
                "UPDATE audio_works SET cover_path = ?2 WHERE id = ?1",
                params![work_id, rel],
            )
            .unwrap();
        }
        rel
    }

    fn work_uid(path: &Path, title: &str) -> String {
        store::open_db(path)
            .unwrap()
            .query_row(
                "SELECT album_uid FROM audio_works
                 WHERE title = ?1 AND deleted_at IS NULL ORDER BY id LIMIT 1",
                params![title],
                |row| row.get(0),
            )
            .expect("读作品 album_uid")
    }

    /// 活跃作品列表：`(title, album_artist, album_uid)`。
    fn active_works(path: &Path) -> Vec<(String, Option<String>, Option<String>)> {
        let conn = store::open_db(path).unwrap();
        let mut statement = conn
            .prepare(
                "SELECT title, album_artist, album_uid FROM audio_works
                 WHERE deleted_at IS NULL ORDER BY id",
            )
            .unwrap();
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap();
        rows.filter_map(Result::ok).collect()
    }

    /// 往主库加一张“新作品 + 一条曲目”（模拟删除后重建/新导入；album_uid 留空由桥分配）。
    fn add_work_with_track(
        path: &Path,
        title: &str,
        artist: Option<&str>,
        file_name: &str,
        uid: &str,
        file_size: i64,
        content_hash: Option<&str>,
    ) -> i64 {
        let conn = store::open_db(path).unwrap();
        let work_id =
            store::insert_audio_work(&conn, store::AUDIO_KIND_MUSIC, title, artist).unwrap();
        let asset_id = store::upsert_audio_asset(
            &conn,
            work_id,
            store::AUDIO_UNIT_TRACK,
            file_name,
            "",
            file_size,
            content_hash,
            None,
            None,
            None,
            None,
            None,
            artist,
            Some("Song Two"),
            None,
            Some(1),
        )
        .unwrap();
        store::set_audio_asset_uid(&conn, asset_id, uid).unwrap();
        work_id
    }

    // ── 旧 v5 状态构造（迁移测试用）──────────────────────────────

    fn legacy_sync_track(
        uid: &str,
        file_name: &str,
        file_size: i64,
        content_hash: Option<&str>,
    ) -> SyncAudioTrack {
        serde_json::from_value(json!({
            "uid": uid,
            "format": "mp3",
            "file_name": file_name,
            "title": "Song One",
            "artist": "Artist A",
            "track_no": 1,
            "file_size": file_size,
            "content_hash": content_hash,
        }))
        .unwrap()
    }

    /// 旧 v5 曲目实体 fields（字段集合 = 旧桥 `canonical_track_fields`）。
    fn legacy_track_fields(
        content_kind: &str,
        album_title: &str,
        album_artist: Option<&str>,
        track: &SyncAudioTrack,
    ) -> Value {
        let album_key = legacy_album_key(content_kind, album_title, album_artist);
        json!({
            "kind": "track",
            "album_key": album_key,
            "content_kind": content_kind,
            "album_title": album_title,
            "album_artist": album_artist,
            "track": track,
        })
    }

    fn legacy_track_draft(
        uid: &str,
        content_kind: &str,
        album_title: &str,
        album_artist: Option<&str>,
        track: &SyncAudioTrack,
    ) -> TaskDraft {
        TaskDraft {
            key: uid.to_string(),
            op: "track.upsert".to_string(),
            fields: legacy_track_fields(content_kind, album_title, album_artist, track),
            resources: Vec::new(),
        }
    }

    /// 旧 v5 专辑实体 fields（字段集合 = 旧桥 `canonical_album_fields`）。
    #[allow(clippy::too_many_arguments)]
    fn legacy_album_fields(
        content_kind: &str,
        title: &str,
        album_artist: Option<&str>,
        year: Option<i64>,
        genre: Option<&str>,
        ambient_color: Option<&str>,
        cover_thumb: Option<&str>,
    ) -> Value {
        let album_key = legacy_album_key(content_kind, title, album_artist);
        json!({
            "kind": "album",
            "album_key": album_key,
            "content_kind": content_kind,
            "title": title,
            "album_artist": album_artist,
            "year": year,
            "genre": genre,
            "ambient_color": ambient_color,
            "cover_thumb": cover_thumb,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn legacy_album_draft(
        content_kind: &str,
        title: &str,
        album_artist: Option<&str>,
        year: Option<i64>,
        genre: Option<&str>,
        ambient_color: Option<&str>,
        cover_thumb: Option<&str>,
    ) -> TaskDraft {
        TaskDraft {
            key: legacy_album_key(content_kind, title, album_artist),
            op: "album.upsert".to_string(),
            fields: legacy_album_fields(
                content_kind,
                title,
                album_artist,
                year,
                genre,
                ambient_color,
                cover_thumb,
            ),
            resources: Vec::new(),
        }
    }

    /// 旧 v5 主库：作品 Album A / Artist A + 曲目 uid-one（字段与 legacy 实体一一对应）。
    fn seed_legacy_audio(path: &Path) -> i64 {
        let conn = store::open_db(path).unwrap();
        let work_id = store::insert_audio_work(
            &conn,
            store::AUDIO_KIND_MUSIC,
            "Album A",
            Some("Artist A"),
        )
        .unwrap();
        conn.execute(
            "UPDATE audio_works SET year = 2021, genre = 'Pop', ambient_color = '#112233',
                    cover_thumb = 'data:image/jpeg;base64,AAAA' WHERE id = ?1",
            params![work_id],
        )
        .unwrap();
        let asset_id = store::upsert_audio_asset(
            &conn,
            work_id,
            store::AUDIO_UNIT_TRACK,
            "song-one.mp3",
            "/tmp/song-one.mp3",
            1234,
            Some("hash-one"),
            None,
            None,
            None,
            None,
            None,
            Some("Artist A"),
            Some("Song One"),
            None,
            Some(1),
        )
        .unwrap();
        store::set_audio_asset_uid(&conn, asset_id, "uid-one").unwrap();
        work_id
    }

    /// 把刚 seed 的库退回“v47 旧库”状态：清 album_uid / 映射表，user_version=47。
    /// 下一次 `store::open_db`（bridge 内部）会重跑 v48 迁移，等价于真实旧库升级后首次桥接。
    fn reset_to_v47(path: &Path) {
        let conn = store::open_db(path).unwrap();
        conn.execute("UPDATE audio_works SET album_uid = NULL", [])
            .unwrap();
        conn.execute("DELETE FROM audio_album_ids", []).unwrap();
        conn.execute_batch("PRAGMA user_version = 47;").unwrap();
    }

    /// 写入旧格式基线（hash_version=1），模拟旧桥留下的 `sync_v5_audio_bridge`。
    fn seed_legacy_baseline(path: &Path, entries: &[(&str, &str)]) {
        let conn = Connection::open(path).unwrap();
        ensure_baseline_table(&conn).unwrap();
        conn.execute("DELETE FROM sync_v5_audio_bridge", []).unwrap();
        for (key, hash) in entries {
            conn.execute(
                "INSERT INTO sync_v5_audio_bridge(entity_key, main_hash, engine_hash, updated_at, hash_version)
                 VALUES (?1, ?2, ?2, ?3, 1)",
                params![key, hash, now_ms()],
            )
            .unwrap();
        }
    }

    /// 升级前旧状态（A/B 两台设备）：旧 v47 主库 + 旧 engine 实体（旧 key 专辑 + 旧字段曲目）
    /// + 旧格式基线。用于迁移测试。
    struct LegacyPair {
        db_a: std::path::PathBuf,
        db_b: std::path::PathBuf,
        dir_a: std::path::PathBuf,
        dir_b: std::path::PathBuf,
        a: TestEngine,
        b: TestEngine,
        work_a: i64,
        legacy_album_key: String,
        album_uid: String,
    }

    fn setup_legacy_pair(name: &str) -> LegacyPair {
        let db_a = temp_db(&format!("{name}-a"));
        let db_b = temp_db(&format!("{name}-b"));
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        let work_a = seed_legacy_audio(&db_a);
        seed_legacy_audio(&db_b);
        reset_to_v47(&db_a);
        reset_to_v47(&db_b);

        let album_key = legacy_album_key("music", "Album A", Some("Artist A"));
        let track = legacy_sync_track("uid-one", "song-one.mp3", 1234, Some("hash-one"));
        let old_track_hash = hash_fields(&legacy_track_fields(
            "music",
            "Album A",
            Some("Artist A"),
            &track,
        ));
        let old_album_hash = hash_fields(&legacy_album_fields(
            "music",
            "Album A",
            Some("Artist A"),
            Some(2021),
            Some("Pop"),
            Some("#112233"),
            Some("data:image/jpeg;base64,AAAA"),
        ));
        for db in [&db_a, &db_b] {
            seed_legacy_baseline(
                db,
                &[
                    ("uid-one", old_track_hash.as_str()),
                    (album_key.as_str(), old_album_hash.as_str()),
                ],
            );
        }

        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        // 升级前旧 engine 状态：A 提交旧 key 专辑 + 旧字段曲目，同步给 B。
        a.submit_local_change(
            "audio",
            vec![legacy_album_draft(
                "music",
                "Album A",
                Some("Artist A"),
                Some(2021),
                Some("Pop"),
                Some("#112233"),
                Some("data:image/jpeg;base64,AAAA"),
            )],
        )
        .unwrap();
        a.submit_local_change(
            "audio",
            vec![legacy_track_draft(
                "uid-one",
                "music",
                "Album A",
                Some("Artist A"),
                &track,
            )],
        )
        .unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let album_uid = store::audio_album_uid_from_legacy_key(&album_key);
        LegacyPair {
            db_a,
            db_b,
            dir_a,
            dir_b,
            a,
            b,
            work_a,
            legacy_album_key: album_key,
            album_uid,
        }
    }

    // ========================================================================
    // 基础对账 / 读失败 / 删除
    // ========================================================================

    #[test]
    fn real_audio_bridge_round_trips_changes_and_delete() {
        let db_a = temp_db("a");
        let db_b = temp_db("b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_audio(&db_a);
        let _ = store::open_db(&db_b).unwrap();

        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");

        let report_a = bridge_audio(&mut a, &db_a).unwrap();
        assert_eq!(report_a.local_track_upserts, 1);
        assert_eq!(report_a.local_album_upserts, 1);
        assert_eq!(report_a.album_uids_assigned, 1);
        assert_eq!(report_a.migrated_legacy_tracks, 0);
        assert_eq!(report_a.local_legacy_album_key_retires, 0);
        assert!(!report_a.skipped, "err={:?}", report_a.error);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();

        let report_b = bridge_audio(&mut b, &db_b).unwrap();
        assert_eq!(report_b.remote_track_upserts, 1);
        assert_eq!(report_b.remote_album_upserts, 1);
        assert!(!report_b.skipped, "err={:?}", report_b.error);
        // v5.1 封面：A 从旧 cover_thumb 迁移出资源（上传 1 次）；B 下载 1 次并写本地文件。
        assert_eq!(report_a.cover_uploads, 1, "A 应上传 1 个 cover 资源");
        assert_eq!(report_a.migrated_legacy_covers, 1, "A 的旧 cover_thumb 应迁成资源");
        assert_eq!(report_a.cover_downloads, 0);
        assert_eq!(report_b.cover_downloads, 1, "B 应下载 1 个 cover 资源");
        assert_eq!(report_b.cover_uploads, 0);
        assert_eq!(report_b.cover_deferred, 0);
        let row_b: (String, Option<String>, Option<i64>, Option<i64>) = store::open_db(&db_b)
            .unwrap()
            .query_row(
                "SELECT file_name, title, remote_channel_id, remote_message_id
                 FROM audio_assets WHERE uid = 'uid-one' AND deleted_at IS NULL",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(row_b.0, "song-one.mp3");
        assert_eq!(row_b.1.as_deref(), Some("Song One"));
        assert_eq!(row_b.2, Some(-1001234));
        assert_eq!(row_b.3, Some(42));
        let origin_b: (String, String) = store::open_db(&db_b)
            .unwrap()
            .query_row(
                "SELECT w.sync_origin, a.sync_origin
                 FROM audio_works w JOIN audio_assets a ON a.audio_work_id = w.id
                 WHERE a.uid = 'uid-one'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(origin_b, ("remote".to_string(), "remote".to_string()),
            "远端应用落地的专辑与曲目必须标记为 remote，避免回传创建");
        // B 的封面来自资源下载：写内容寻址本地文件 + cover_path，不写 cover_thumb。
        let uid_b0 = work_uid(&db_b, "Album A");
        let cover_path_b = cover_path_of(&db_b, &uid_b0).expect("B 应有 cover_path");
        assert!(
            cover_path_b.starts_with("audio_covers/sha256/"),
            "远端封面应落内容寻址文件：{cover_path_b}"
        );
        assert_eq!(
            local_cover_bytes(&db_b, &uid_b0).unwrap(),
            legacy_cover_bytes()
        );
        assert_eq!(cover_thumb_of(&db_b, &uid_b0), None, "远端封面不再写 cover_thumb");
        // A 的旧 cover_thumb 迁移后：原图字节落内容寻址文件并回填 cover_path（旧 thumb 留作旧 UI 兼容）。
        let uid_a0 = work_uid(&db_a, "Album A");
        let cover_path_a = cover_path_of(&db_a, &uid_a0).expect("A 迁移后应有 cover_path");
        assert!(
            cover_path_a.starts_with("audio_covers/sha256/"),
            "旧 thumb 迁移应落内容寻址文件：{cover_path_a}"
        );
        assert_eq!(
            local_cover_bytes(&db_a, &uid_a0).unwrap(),
            legacy_cover_bytes()
        );
        assert_eq!(cover_resource_rows(&db_a), 1);
        assert_eq!(album_cover_rows(&db_a), 1);
        assert_eq!(media_message_count(&transport, &a), 1, "媒体频道只应有 1 条 cover 资源");

        // v5.1 稳定身份：专辑 key = album:<uid>，fields 带 album_uid/legacy_key；
        // 曲目字段带 album_uid + album_key=album:<uid>；两端 uid 一致。
        let uid = work_uid(&db_a, "Album A");
        assert!(
            store::is_audio_album_uid_key(&format!("album:{uid}")),
            "专辑 key 必须是 album:<uuid>：{uid}"
        );
        assert_eq!(work_uid(&db_b, "Album A"), uid, "远端应用后两端 album_uid 相同");
        let album_key = format!("album:{uid}");
        assert_eq!(
            uid,
            store::audio_album_uid_from_legacy_key(&legacy_album_key(
                "music",
                "Album A",
                Some("Artist A")
            )),
            "首次创建用旧 key 的确定性 uid（便于多端收敛）"
        );
        let album_data = audio_entity(&a, &album_key).expect("engine 里有新 key 专辑实体");
        assert_eq!(album_data["kind"], "album");
        assert_eq!(album_data["album_uid"], uid.as_str());
        assert_eq!(album_data["album_key"], album_key.as_str());
        assert_eq!(
            album_data["legacy_key"],
            legacy_album_key("music", "Album A", Some("Artist A")).as_str()
        );
        let expected_cover_sha = sha256_hex(&legacy_cover_bytes());
        assert_eq!(album_data["cover_sha256"], expected_cover_sha.as_str());
        assert!(
            album_data.get("cover_thumb").is_none(),
            "专辑 fields 不应再带 cover_thumb：{album_data}"
        );
        assert!(album_data.get("cover_full").is_none());
        let cover_res = album_cover_resource(&a, &album_key).expect("专辑实体应带 role=cover 资源");
        assert_eq!(cover_res.role, "cover");
        assert_eq!(cover_res.sha256.as_deref(), Some(expected_cover_sha.as_str()));
        assert_eq!(cover_res.size, legacy_cover_bytes().len() as u64);
        assert!(cover_res.message_id > 0);
        assert!(!cover_res.channel.trim().is_empty());
        let album_b_data = audio_entity(&b, &album_key).expect("B 侧 engine 也有新 key 专辑实体");
        assert_eq!(album_b_data["cover_sha256"], expected_cover_sha.as_str());
        assert!(album_b_data.get("cover_thumb").is_none());
        assert!(album_cover_resource(&b, &album_key).is_some());
        let track_data = audio_entity(&a, "uid-one").expect("engine 里有曲目实体");
        assert_eq!(track_data["album_uid"], uid.as_str());
        assert_eq!(track_data["album_key"], album_key.as_str());
        // 旧 key 从来不是 engine 实体/墓碑（新专辑只使用新 key）。
        let legacy_key = legacy_album_key("music", "Album A", Some("Artist A"));
        assert!(audio_entity(&a, &legacy_key).is_none());
        assert!(!album_tombstones(&a).contains(&legacy_key));
        assert_eq!(album_entity_keys(&a), vec![album_key.clone()]);
        // B 侧也登记了旧 key 映射（远端实体的 legacy_key）。
        let conn_b = store::open_db(&db_b).unwrap();
        assert_eq!(
            store::audio_album_uid_by_legacy_key(&conn_b, &legacy_key)
                .unwrap()
                .as_deref(),
            Some(uid.as_str())
        );
        drop(conn_b);

        // 本地改标题 -> 通过 v5 到另一端。
        store::open_db(&db_a)
            .unwrap()
            .execute(
                "UPDATE audio_assets SET title = 'Song One Updated' WHERE uid = 'uid-one'",
                [],
            )
            .unwrap();
        let report_a = bridge_audio(&mut a, &db_a).unwrap();
        assert_eq!(report_a.local_track_upserts, 1);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let report_b = bridge_audio(&mut b, &db_b).unwrap();
        assert_eq!(report_b.remote_track_upserts, 1);
        let title_b: Option<String> = store::open_db(&db_b)
            .unwrap()
            .query_row(
                "SELECT title FROM audio_assets WHERE uid = 'uid-one'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(title_b.as_deref(), Some("Song One Updated"));

        // B 把曲目标记为精确重复隐藏 -> 本地 delete -> A 端应用删除。
        store::open_db(&db_b)
            .unwrap()
            .execute(
                "UPDATE audio_assets SET duplicate_of = 1 WHERE uid = 'uid-one'",
                [],
            )
            .unwrap();
        let report_b = bridge_audio(&mut b, &db_b).unwrap();
        assert_eq!(report_b.local_track_deletes, 1);
        b.tick(now_ms()).unwrap();
        a.tick(now_ms()).unwrap();
        let report_a = bridge_audio(&mut a, &db_a).unwrap();
        assert_eq!(report_a.remote_track_deletes, 1);
        let deleted_a: Option<i64> = store::open_db(&db_a)
            .unwrap()
            .query_row(
                "SELECT deleted_at FROM audio_assets WHERE uid = 'uid-one'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(deleted_a.is_some());

        cleanup_db_pair(&dir_a, &dir_b);
    }

    #[test]
    fn audio_read_failure_does_not_delete() {
        let db_a = temp_db("read-fail-a");
        let db_b = temp_db("read-fail-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_audio(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        bridge_audio(&mut a, &db_a).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        bridge_audio(&mut b, &db_b).unwrap();
        assert_eq!(baseline_rows(&db_a), 2);

        let before = baseline_rows(&db_a);
        // 表读不出来（旧库缺表/损坏）：不能把“读失败”当成本地全删。
        store::open_db(&db_a)
            .unwrap()
            .execute("ALTER TABLE audio_assets RENAME TO audio_assets_bak", [])
            .unwrap();
        let report = bridge_audio(&mut a, &db_a).unwrap();
        assert!(report.skipped);
        assert!(report.error.is_some());
        assert_eq!(report.local_track_upserts, 0);
        assert_eq!(report.local_album_upserts, 0);
        assert_eq!(report.local_track_deletes, 0);
        assert_eq!(report.local_album_deletes, 0);
        assert_eq!(report.album_uids_assigned, 0);
        // 表被改名后 store::open_db 自身也会失败；用底层连接确认基线没有被清掉/推进。
        let after: i64 = Connection::open(&db_a)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM sync_v5_audio_bridge", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(after, before);
        let state = a.export_domain_state("audio").unwrap();
        assert!(state["tombstones"].as_array().unwrap().is_empty());
        Connection::open(&db_a)
            .unwrap()
            .execute("ALTER TABLE audio_assets_bak RENAME TO audio_assets", [])
            .unwrap();
        // 恢复后桥接继续正常工作。
        let report = bridge_audio(&mut a, &db_a).unwrap();
        assert!(!report.skipped, "err={:?}", report.error);
        assert_eq!(baseline_rows(&db_a), before);

        // 打不开库（路径是目录）同样跳过，不删任何东西。
        let report = bridge_audio(&mut a, &dir_a).unwrap();
        assert!(report.skipped);
        assert_eq!(report.local_track_deletes, 0);
        assert_eq!(report.local_album_deletes, 0);
        assert_eq!(baseline_rows(&db_a), before);

        cleanup_db_pair(&dir_a, &dir_b);
    }

    #[test]
    fn audio_local_album_delete_submits_track_and_album_delete() {
        let db_a = temp_db("album-delete-a");
        let db_b = temp_db("album-delete-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        let work_a = seed_audio(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        bridge_audio(&mut a, &db_a).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        bridge_audio(&mut b, &db_b).unwrap();
        let uid = work_uid(&db_a, "Album A");
        let album_key = format!("album:{uid}");

        // B 本地删除专辑（软删 work + 曲目）。
        let work_b: i64 = store::open_db(&db_b)
            .unwrap()
            .query_row(
                "SELECT id FROM audio_works WHERE title = 'Album A'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        store::delete_audio_work(&store::open_db(&db_b).unwrap(), work_b).unwrap();
        let report_b = bridge_audio(&mut b, &db_b).unwrap();
        assert_eq!(report_b.local_track_deletes, 1);
        assert_eq!(
            report_b.local_album_deletes, 1,
            "本地删专辑必须提交 album.delete"
        );
        assert_eq!(report_b.local_album_upserts, 0);
        assert_eq!(report_b.local_legacy_album_key_retires, 0);
        b.tick(now_ms()).unwrap();
        a.tick(now_ms()).unwrap();
        let report_a = bridge_audio(&mut a, &db_a).unwrap();
        assert_eq!(report_a.remote_track_deletes, 1);
        assert_eq!(
            report_a.remote_album_deletes, 1,
            "engine 新 key album tombstone 必须被应用"
        );
        let conn_a = store::open_db(&db_a).unwrap();
        let (asset_deleted, work_deleted): (Option<i64>, Option<i64>) = conn_a
            .query_row(
                "SELECT (SELECT deleted_at FROM audio_assets WHERE uid = 'uid-one'),
                        (SELECT deleted_at FROM audio_works WHERE id = ?1)",
                params![work_a],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(asset_deleted.is_some());
        assert!(work_deleted.is_some());
        drop(conn_a);
        // 墓碑落在新 key 上：`album:<uid>`；旧 hash key 从未出现/复活。
        let legacy_key = legacy_album_key("music", "Album A", Some("Artist A"));
        assert!(album_tombstones(&b).contains(&album_key));
        assert!(track_tombstones(&b).contains(&"uid-one".to_string()));
        assert!(album_tombstones(&a).contains(&album_key));
        assert!(!album_tombstones(&a).contains(&legacy_key));
        assert!(audio_entity(&a, &legacy_key).is_none());
        // 墓碑已落 engine；A 再对一轮不应再提交任何 upsert/delete 或冲突。
        let report_a = bridge_audio(&mut a, &db_a).unwrap();
        assert_eq!(report_a.local_album_upserts, 0);
        assert_eq!(report_a.local_track_upserts, 0);
        assert_eq!(report_a.local_album_deletes, 0);
        assert_eq!(report_a.conflicts, 0);
        assert_eq!(report_a.baseline_rows, 0);

        cleanup_db_pair(&dir_a, &dir_b);
    }

    #[test]
    fn audio_remote_album_tombstone_on_new_key_is_honored() {
        let db_a = temp_db("tombstone-a");
        let db_b = temp_db("tombstone-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_audio(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        bridge_audio(&mut a, &db_a).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        bridge_audio(&mut b, &db_b).unwrap();
        assert_eq!(baseline_rows(&db_b), 2);
        let uid = work_uid(&db_a, "Album A");
        let album_key = format!("album:{uid}");

        // 只下发新 key 的专辑墓碑（模拟旧端/异常顺序：曲目还没删）。B 必须把专辑当远端删除应用，
        // 而不是提交本地 album.upsert 撞 tombstone 导致整批 conflict。
        a.submit_local_change("audio", vec![delete_album_draft(&album_key)])
            .unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let report_b = bridge_audio(&mut b, &db_b).unwrap();
        assert_eq!(report_b.conflicts, 0);
        assert_eq!(report_b.local_album_upserts, 0, "不能对 tombstone key 提交 upsert");
        assert_eq!(report_b.remote_album_deletes, 1);
        let conn_b = store::open_db(&db_b).unwrap();
        let work_deleted: Option<i64> = conn_b
            .query_row(
                "SELECT deleted_at FROM audio_works WHERE title = 'Album A'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(work_deleted.is_some());
        drop(conn_b);
        // 曲目被级联软删；下一轮 B 把残留的远端曲目实体提交 track.delete 清掉。
        let report_b = bridge_audio(&mut b, &db_b).unwrap();
        assert_eq!(report_b.local_track_deletes, 1);
        assert_eq!(report_b.local_album_deletes, 0);
        assert_eq!(report_b.local_album_upserts, 0);
        assert_eq!(report_b.conflicts, 0);
        b.tick(now_ms()).unwrap();
        a.tick(now_ms()).unwrap();
        let report_a = bridge_audio(&mut a, &db_a).unwrap();
        assert_eq!(report_a.remote_track_deletes, 1);
        // A 之前只在 engine 侧写了 album.delete，主库专辑还在：墓碑优先，A 也按远端删除软删本地。
        assert_eq!(report_a.remote_album_deletes, 1);
        assert_eq!(report_a.local_album_upserts, 0);
        assert_eq!(report_a.local_track_upserts, 0);
        assert_eq!(report_a.conflicts, 0);

        cleanup_db_pair(&dir_a, &dir_b);
    }

    // ========================================================================
    // v5.1 稳定专辑 ID：改名 / 重建 / 不复活
    // ========================================================================

    #[test]
    fn audio_album_rename_keeps_uid_and_key() {
        let db_a = temp_db("rename-a");
        let db_b = temp_db("rename-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        let work_a = seed_audio(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        bridge_audio(&mut a, &db_a).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        bridge_audio(&mut b, &db_b).unwrap();

        let uid = work_uid(&db_a, "Album A");
        let album_key = format!("album:{uid}");
        let old_legacy = legacy_album_key("music", "Album A", Some("Artist A"));

        // 改名 + 换艺术家（外加一个只属于专辑的年份字段）：uid/key 都不变，只更新 fields。
        store::open_db(&db_a)
            .unwrap()
            .execute(
                "UPDATE audio_works SET title = 'Album Renamed', album_artist = 'Artist B', year = 2024
                 WHERE id = ?1",
                params![work_a],
            )
            .unwrap();
        let report_a = bridge_audio(&mut a, &db_a).unwrap();
        assert_eq!(
            report_a.local_track_upserts, 1,
            "曲目的 album_title/album_artist 变了"
        );
        assert_eq!(report_a.local_album_upserts, 1, "同一 key 下更新字段");
        assert_eq!(report_a.local_album_deletes, 0, "改名不能删旧 uid/旧 key");
        assert_eq!(report_a.local_legacy_album_key_retires, 0);
        assert_eq!(report_a.local_track_deletes, 0);
        assert_eq!(report_a.conflicts, 0);
        assert_eq!(report_a.album_uids_assigned, 0);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();

        let report_b = bridge_audio(&mut b, &db_b).unwrap();
        assert!(!report_b.skipped, "err={:?}", report_b.error);
        assert_eq!(report_b.remote_track_upserts, 1);
        assert_eq!(report_b.remote_album_upserts, 1, "专辑字段（title/artist/year）就地更新");
        assert_eq!(report_b.local_album_deletes, 0);
        assert_eq!(report_b.local_track_deletes, 0);
        assert_eq!(report_b.local_album_upserts, 0);
        assert_eq!(report_b.conflicts, 0);
        // B 只有一张作品：改名就地更新，不再“新建作品 + 旧作品留空”。
        let works_b = active_works(&db_b);
        assert_eq!(works_b.len(), 1, "改名必须就地更新，不能新建作品：{works_b:?}");
        assert_eq!(works_b[0].0, "Album Renamed");
        assert_eq!(works_b[0].1.as_deref(), Some("Artist B"));
        assert_eq!(works_b[0].2.as_deref(), Some(uid.as_str()));
        let year_b: Option<i64> = store::open_db(&db_b)
            .unwrap()
            .query_row(
                "SELECT year FROM audio_works WHERE album_uid = ?1",
                params![uid],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(year_b, Some(2024));
        // engine：key 还是同一个；没有新 key、没有墓碑；fields 已更新，legacy_key 仍是原旧 key。
        assert_eq!(album_entity_keys(&a), vec![album_key.clone()]);
        assert_eq!(album_entity_keys(&b), vec![album_key.clone()]);
        assert!(album_tombstones(&a).is_empty());
        assert!(album_tombstones(&b).is_empty());
        let album_data = audio_entity(&b, &album_key).unwrap();
        assert_eq!(album_data["title"], "Album Renamed");
        assert_eq!(album_data["album_artist"], "Artist B");
        assert_eq!(album_data["year"], 2024);
        assert_eq!(album_data["album_uid"], uid.as_str());
        assert_eq!(album_data["legacy_key"], old_legacy.as_str());
        // 旧 hash key 从未出现在 engine（实体/墓碑都没有）——改名不会再产生旧 key 滞留。
        for engine in [&a, &b] {
            assert!(audio_entity(engine, &old_legacy).is_none());
            assert!(!album_tombstones(engine).contains(&old_legacy));
        }
        // 后续稳定：不重复 upsert/delete/冲突。
        let report_a = bridge_audio(&mut a, &db_a).unwrap();
        assert_eq!(report_a.local_track_upserts, 0, "err={:?}", report_a.error);
        assert_eq!(report_a.local_album_upserts, 0);
        assert_eq!(report_a.conflicts, 0);
        assert_eq!(report_a.baseline_rows, 2);
        let report_b = bridge_audio(&mut b, &db_b).unwrap();
        assert_eq!(report_b.remote_track_upserts, 0, "err={:?}", report_b.error);
        assert_eq!(report_b.remote_album_upserts, 0);
        assert_eq!(report_b.conflicts, 0);
        assert_eq!(report_b.baseline_rows, 2);

        cleanup_db_pair(&dir_a, &dir_b);
    }

    #[test]
    fn audio_album_delete_and_recreate_after_migration_gets_new_uid() {
        let db_a = temp_db("recreate-new-a");
        let db_b = temp_db("recreate-new-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        let work_a = seed_audio(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        let report_a = bridge_audio(&mut a, &db_a).unwrap();
        assert_eq!(report_a.album_uids_assigned, 1);
        assert_eq!(report_a.local_legacy_album_key_retires, 0);
        let old_uid = work_uid(&db_a, "Album A");
        assert_eq!(
            old_uid,
            store::audio_album_uid_from_legacy_key(&legacy_album_key(
                "music",
                "Album A",
                Some("Artist A")
            )),
            "首次创建用旧 key 的确定性 uid"
        );
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        bridge_audio(&mut b, &db_b).unwrap();
        let old_key = format!("album:{old_uid}");

        // 删除：A 本地删专辑 → 提交 track.delete + album.delete(album:<uid>)。
        store::delete_audio_work(&store::open_db(&db_a).unwrap(), work_a).unwrap();
        let report_a = bridge_audio(&mut a, &db_a).unwrap();
        assert_eq!(report_a.local_track_deletes, 1);
        assert_eq!(report_a.local_album_deletes, 1);
        assert_eq!(report_a.local_legacy_album_key_retires, 0);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let report_b = bridge_audio(&mut b, &db_b).unwrap();
        assert_eq!(report_b.remote_track_deletes, 1);
        assert_eq!(report_b.remote_album_deletes, 1, "err={:?}", report_b.error);
        assert_eq!(report_b.local_album_upserts, 0);

        // 删除后重建同名专辑：新 uid、新 key；旧 uid 墓碑不复活。
        add_work_with_track(
            &db_a,
            "Album A",
            Some("Artist A"),
            "song-two.mp3",
            "uid-two",
            4321,
            Some("hash-two"),
        );
        let report_a2 = bridge_audio(&mut a, &db_a).unwrap();
        assert!(!report_a2.skipped, "err={:?}", report_a2.error);
        let new_uid = work_uid(&db_a, "Album A");
        assert_ne!(new_uid, old_uid, "删除后重建必须拿新 uid");
        assert!(store::is_audio_album_uid_key(&format!("album:{new_uid}")));
        assert_eq!(report_a2.album_uids_assigned, 1);
        assert_eq!(report_a2.local_track_upserts, 1);
        assert_eq!(report_a2.local_album_upserts, 1);
        assert_eq!(report_a2.local_album_deletes, 0, "重建不能删旧 key/旧 uid");
        assert_eq!(report_a2.local_legacy_album_key_retires, 0);
        assert_eq!(report_a2.conflicts, 0);
        let new_key = format!("album:{new_uid}");
        let tombstones = album_tombstones(&a);
        assert!(tombstones.contains(&old_key), "旧 uid 墓碑永久保留");
        assert!(audio_entity(&a, &old_key).is_none(), "旧 uid 不能复活");
        assert!(audio_entity(&a, &new_key).is_some(), "重建为新 key 实体");
        let album_data = audio_entity(&a, &new_key).unwrap();
        assert_eq!(album_data["album_uid"], new_uid.as_str());
        assert_eq!(album_data["legacy_key"], Value::Null, "重建是新 uid，不再挂旧 key");

        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let report_b2 = bridge_audio(&mut b, &db_b).unwrap();
        assert!(!report_b2.skipped, "err={:?}", report_b2.error);
        assert_eq!(report_b2.remote_track_upserts, 1);
        assert_eq!(report_b2.local_album_deletes, 0);
        assert_eq!(report_b2.conflicts, 0);
        let works_b = active_works(&db_b);
        assert_eq!(works_b.len(), 1, "B 只应有一张活跃重建专辑：{works_b:?}");
        assert_eq!(works_b[0].2.as_deref(), Some(new_uid.as_str()));
        let conn_b = store::open_db(&db_b).unwrap();
        let old_work_deleted: Option<i64> = conn_b
            .query_row(
                "SELECT deleted_at FROM audio_works WHERE album_uid = ?1",
                params![old_uid],
                |row| row.get(0),
            )
            .unwrap();
        assert!(old_work_deleted.is_some(), "B 的旧作品保持已删除");
        drop(conn_b);
        assert!(album_tombstones(&b).contains(&old_key));
        assert!(audio_entity(&b, &old_key).is_none());

        // 后续稳定。
        b.tick(now_ms()).unwrap();
        a.tick(now_ms()).unwrap();
        let report_a3 = bridge_audio(&mut a, &db_a).unwrap();
        assert_eq!(report_a3.local_track_upserts, 0, "err={:?}", report_a3.error);
        assert_eq!(report_a3.local_album_upserts, 0);
        assert_eq!(report_a3.local_album_deletes, 0);
        assert_eq!(report_a3.conflicts, 0);
        let report_b3 = bridge_audio(&mut b, &db_b).unwrap();
        assert_eq!(report_b3.local_track_upserts, 0);
        assert_eq!(report_b3.local_album_upserts, 0);
        assert_eq!(report_b3.remote_track_upserts, 0);
        assert_eq!(report_b3.remote_album_upserts, 0);
        assert_eq!(report_b3.conflicts, 0);

        cleanup_db_pair(&dir_a, &dir_b);
    }

    // ========================================================================
    // 旧 engine 状态迁移
    // ========================================================================

    #[test]
    fn audio_legacy_engine_state_migrates_to_stable_uid_and_retires_old_keys() {
        let mut fx = setup_legacy_pair("legacy-migrate");
        let new_key = format!("album:{}", fx.album_uid);

        // A：旧库（v47）+ 旧 engine 实体 + 旧格式基线 → 迁移。
        let report_a = bridge_audio(&mut fx.a, &fx.db_a).unwrap();
        assert!(!report_a.skipped, "err={:?}", report_a.error);
        assert_eq!(report_a.album_uids_assigned, 0, "v48 已在开库时分配旧 key 的确定性 uid");
        assert_eq!(report_a.migrated_legacy_tracks, 1);
        assert_eq!(report_a.migrated_legacy_albums, 1);
        assert_eq!(report_a.local_track_upserts, 1);
        assert_eq!(report_a.local_album_upserts, 1);
        assert_eq!(report_a.local_legacy_album_key_retires, 1, "旧 key 实体退役");
        assert_eq!(report_a.local_album_deletes, 0);
        assert_eq!(report_a.local_track_deletes, 0);
        assert_eq!(report_a.conflicts, 0);
        assert_eq!(report_a.baseline_rows, 2);
        assert_eq!(report_a.cover_uploads, 1, "旧 cover_thumb 迁移应上传 1 个 cover 资源");
        assert_eq!(report_a.migrated_legacy_covers, 1);
        assert_eq!(report_a.cover_downloads, 0);
        // 本地库：作品 uid = 旧 key 的确定性 uid；映射表登记旧 key。
        assert_eq!(work_uid(&fx.db_a, "Album A"), fx.album_uid);
        let conn_a = store::open_db(&fx.db_a).unwrap();
        assert_eq!(
            store::audio_album_uid_by_legacy_key(&conn_a, &fx.legacy_album_key)
                .unwrap()
                .as_deref(),
            Some(fx.album_uid.as_str())
        );
        drop(conn_a);
        // engine：新 key 实体 + 旧 key 墓碑；曲目字段已是 v5.1。
        assert_eq!(
            album_entity_keys(&fx.a),
            vec![new_key.clone()],
            "旧 key 实体必须被新 key 替换"
        );
        assert_eq!(
            album_tombstones(&fx.a),
            vec![fx.legacy_album_key.clone()],
            "旧 key 退役为墓碑；新 key 不能有墓碑"
        );
        let album_data = audio_entity(&fx.a, &new_key).unwrap();
        assert_eq!(album_data["album_uid"], fx.album_uid.as_str());
        assert_eq!(album_data["legacy_key"], fx.legacy_album_key.as_str());
        assert_eq!(album_data["title"], "Album A");
        let expected_cover_sha = sha256_hex(&legacy_cover_bytes());
        assert_eq!(album_data["cover_sha256"], expected_cover_sha.as_str());
        assert!(
            album_data.get("cover_thumb").is_none(),
            "迁移后专辑 fields 不应再带 cover_thumb：{album_data}"
        );
        assert!(album_data.get("cover_full").is_none());
        let cover_res = album_cover_resource(&fx.a, &new_key).expect("迁移后应有 cover 资源");
        assert_eq!(cover_res.sha256.as_deref(), Some(expected_cover_sha.as_str()));
        assert_eq!(cover_res.size, legacy_cover_bytes().len() as u64);
        // A 本地：旧 cover_thumb 解码后落内容寻址文件 + cover_path；旧 thumb 保留给旧 UI。
        let cover_path_a = cover_path_of(&fx.db_a, &fx.album_uid).expect("A 迁移后应有 cover_path");
        assert!(cover_path_a.starts_with("audio_covers/sha256/"), "{cover_path_a}");
        assert_eq!(local_cover_bytes(&fx.db_a, &fx.album_uid).unwrap(), legacy_cover_bytes());
        assert_eq!(cover_thumb_of(&fx.db_a, &fx.album_uid), Some(LEGACY_COVER_DATA_URL.to_string()));
        let track_data = audio_entity(&fx.a, "uid-one").unwrap();
        assert_eq!(track_data["album_uid"], fx.album_uid.as_str());
        assert_eq!(track_data["album_key"], new_key.as_str());
        assert!(
            audio_entity(&fx.a, &fx.legacy_album_key).is_none(),
            "旧 key 实体必须消失"
        );

        // A 的迁移批次同步到 B，然后 B 迁移（B 旧库 + 旧 engine 状态 + 旧基线）。
        fx.a.tick(now_ms()).unwrap();
        fx.b.tick(now_ms()).unwrap();
        let report_b = bridge_audio(&mut fx.b, &fx.db_b).unwrap();
        assert!(!report_b.skipped, "err={:?}", report_b.error);
        assert_eq!(report_b.conflicts, 0);
        assert_eq!(report_b.local_album_upserts, 0);
        assert_eq!(report_b.local_track_upserts, 0);
        assert_eq!(report_b.local_album_deletes, 0);
        assert_eq!(
            report_b.remote_album_deletes, 0,
            "旧 key 墓碑不是删除信号，不能删活跃专辑"
        );
        assert_eq!(report_b.local_legacy_album_key_retires, 0, "旧 key 已由 A 退役");
        assert_eq!(report_b.migrated_legacy_tracks, 0);
        assert_eq!(report_b.migrated_legacy_albums, 0);
        // B 本地已有同内容旧 thumb（sha 相同）：复用本地封面不下载；落内容寻址文件回填 cover_path。
        assert_eq!(report_b.remote_album_upserts, 1);
        assert_eq!(report_b.cover_downloads, 0, "同 sha 不应重复下载");
        assert_eq!(report_b.cover_uploads, 0);
        assert_eq!(report_b.migrated_legacy_covers, 0);
        assert_eq!(report_b.baseline_rows, 2);
        assert_eq!(work_uid(&fx.db_b, "Album A"), fx.album_uid);
        assert_eq!(album_entity_keys(&fx.b), vec![new_key.clone()]);
        assert!(album_tombstones(&fx.b).contains(&fx.legacy_album_key));
        assert!(!album_tombstones(&fx.b).contains(&new_key));
        let album_b = audio_entity(&fx.b, &new_key).unwrap();
        assert_eq!(album_b["album_uid"], fx.album_uid.as_str());
        assert_eq!(album_b["legacy_key"], fx.legacy_album_key.as_str());
        assert_eq!(album_b["cover_sha256"], expected_cover_sha.as_str());
        assert!(album_b.get("cover_thumb").is_none());
        let cover_path_b = cover_path_of(&fx.db_b, &fx.album_uid).expect("B 应回填 cover_path");
        assert!(cover_path_b.starts_with("audio_covers/sha256/"), "{cover_path_b}");
        assert_eq!(local_cover_bytes(&fx.db_b, &fx.album_uid).unwrap(), legacy_cover_bytes());

        // 两端再对一轮：完全稳定、无残留操作。
        fx.b.tick(now_ms()).unwrap();
        fx.a.tick(now_ms()).unwrap();
        let report_a2 = bridge_audio(&mut fx.a, &fx.db_a).unwrap();
        assert_eq!(report_a2.local_track_upserts, 0, "err={:?}", report_a2.error);
        assert_eq!(report_a2.local_album_upserts, 0);
        assert_eq!(report_a2.local_album_deletes, 0);
        assert_eq!(report_a2.local_legacy_album_key_retires, 0);
        assert_eq!(report_a2.conflicts, 0);
        assert_eq!(report_a2.baseline_rows, 2);
        let report_b2 = bridge_audio(&mut fx.b, &fx.db_b).unwrap();
        assert_eq!(report_b2.local_track_upserts, 0, "err={:?}", report_b2.error);
        assert_eq!(report_b2.local_album_upserts, 0);
        assert_eq!(report_b2.remote_track_upserts, 0);
        assert_eq!(report_b2.remote_album_upserts, 0);
        assert_eq!(report_b2.conflicts, 0);
        assert_eq!(report_b2.baseline_rows, 2);

        cleanup_db_pair(&fx.dir_a, &fx.dir_b);
    }

    #[test]
    fn audio_legacy_track_only_state_migrates_and_remote_creates_work() {
        // 真实旧 engine 的常见形态：只有旧字段曲目（无专辑实体）；另一端是空库。
        let db_a = temp_db("legacy-trackonly-a");
        let db_b = temp_db("legacy-trackonly-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_legacy_audio(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        reset_to_v47(&db_a);
        let legacy_album = legacy_album_key("music", "Album A", Some("Artist A"));
        let track = legacy_sync_track("uid-one", "song-one.mp3", 1234, Some("hash-one"));
        let old_track_hash =
            hash_fields(&legacy_track_fields("music", "Album A", Some("Artist A"), &track));
        seed_legacy_baseline(&db_a, &[("uid-one", old_track_hash.as_str())]);

        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        a.submit_local_change(
            "audio",
            vec![legacy_track_draft(
                "uid-one",
                "music",
                "Album A",
                Some("Artist A"),
                &track,
            )],
        )
        .unwrap();

        let report_a = bridge_audio(&mut a, &db_a).unwrap();
        assert!(!report_a.skipped, "err={:?}", report_a.error);
        assert_eq!(report_a.migrated_legacy_tracks, 1);
        assert_eq!(report_a.local_track_upserts, 1);
        // engine 没有专辑实体：用主库专辑字段新建新 key 实体；旧 key 从来不是实体 → 无需退役。
        assert_eq!(report_a.local_album_upserts, 1);
        assert_eq!(report_a.migrated_legacy_albums, 0);
        assert_eq!(report_a.local_legacy_album_key_retires, 0);
        assert_eq!(report_a.conflicts, 0);
        assert_eq!(report_a.baseline_rows, 2);
        assert_eq!(report_a.cover_uploads, 1, "本地旧 cover_thumb 迁移应上传 1 个资源");
        assert_eq!(report_a.migrated_legacy_covers, 1);
        let uid = store::audio_album_uid_from_legacy_key(&legacy_album);
        let new_key = format!("album:{uid}");
        assert_eq!(work_uid(&db_a, "Album A"), uid);
        assert_eq!(album_entity_keys(&a), vec![new_key.clone()]);
        assert!(album_tombstones(&a).is_empty(), "没有旧 key 实体/墓碑，不应产生旧 key 墓碑");

        // B（空库）同步后由远端曲目创建作品，并应用专辑字段。
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let report_b = bridge_audio(&mut b, &db_b).unwrap();
        assert!(!report_b.skipped, "err={:?}", report_b.error);
        assert_eq!(report_b.remote_track_upserts, 1);
        assert_eq!(report_b.remote_album_upserts, 1);
        assert_eq!(report_b.local_album_deletes, 0);
        assert_eq!(report_b.conflicts, 0);
        assert_eq!(report_b.baseline_rows, 2);
        assert_eq!(report_b.cover_downloads, 1, "B 应下载 1 个 cover 资源");
        assert_eq!(report_b.cover_deferred, 0);
        assert_eq!(work_uid(&db_b, "Album A"), uid);
        let conn_b = store::open_db(&db_b).unwrap();
        let year_b: Option<i64> = conn_b
            .query_row(
                "SELECT year FROM audio_works WHERE album_uid = ?1",
                params![uid],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(year_b, Some(2021));
        drop(conn_b);
        let expected_cover_sha = sha256_hex(&legacy_cover_bytes());
        assert_eq!(
            local_cover_bytes(&db_b, &uid).unwrap(),
            legacy_cover_bytes(),
            "B 应把下载的封面写成本地文件"
        );
        assert_eq!(cover_thumb_of(&db_b, &uid), None, "远端封面不写 cover_thumb");
        let album_b = audio_entity(&b, &new_key).unwrap();
        assert_eq!(album_b["cover_sha256"], expected_cover_sha.as_str());
        assert!(album_b.get("cover_thumb").is_none());
        assert_eq!(album_entity_keys(&b), vec![new_key.clone()]);
        assert!(album_tombstones(&b).is_empty());
        assert!(audio_entity(&b, &legacy_album).is_none());

        // 后续稳定。
        let report_a2 = bridge_audio(&mut a, &db_a).unwrap();
        assert_eq!(report_a2.local_track_upserts, 0, "err={:?}", report_a2.error);
        assert_eq!(report_a2.local_album_upserts, 0);
        assert_eq!(report_a2.conflicts, 0);
        let report_b2 = bridge_audio(&mut b, &db_b).unwrap();
        assert_eq!(report_b2.remote_track_upserts, 0);
        assert_eq!(report_b2.remote_album_upserts, 0);
        assert_eq!(report_b2.conflicts, 0);

        cleanup_db_pair(&dir_a, &dir_b);
    }

    #[test]
    fn audio_legacy_soft_deleted_album_carries_delete_to_new_key() {
        let mut fx = setup_legacy_pair("legacy-delete");
        let new_key = format!("album:{}", fx.album_uid);

        // A 在升级前已本地删除专辑（软删 work + 曲目）；旧 engine 里还是旧 key 实体。
        store::delete_audio_work(&store::open_db(&fx.db_a).unwrap(), fx.work_a).unwrap();
        let report_a = bridge_audio(&mut fx.a, &fx.db_a).unwrap();
        assert!(!report_a.skipped, "err={:?}", report_a.error);
        assert_eq!(report_a.local_track_deletes, 1, "已删专辑的曲目提交 track.delete");
        assert_eq!(
            report_a.local_album_deletes, 1,
            "已删专辑要补发新 key 的 album.delete（旧 v5 删除 carry-forward）"
        );
        assert_eq!(report_a.local_legacy_album_key_retires, 1, "旧 key 实体退役");
        assert_eq!(report_a.migrated_legacy_tracks, 0);
        assert_eq!(report_a.migrated_legacy_albums, 0);
        assert_eq!(report_a.local_track_upserts, 0);
        assert_eq!(report_a.local_album_upserts, 0);
        assert_eq!(report_a.conflicts, 0);
        assert_eq!(report_a.baseline_rows, 0);
        let engine_a_tombstones = album_tombstones(&fx.a);
        assert!(engine_a_tombstones.contains(&fx.legacy_album_key));
        assert!(
            engine_a_tombstones.contains(&new_key),
            "删除必须落到新 key 墓碑：{engine_a_tombstones:?}"
        );
        assert!(audio_entity(&fx.a, &new_key).is_none());
        assert!(track_tombstones(&fx.a).contains(&"uid-one".to_string()));

        // 同步到 B（B 还没迁移）：B 的旧 engine 收到新 key 墓碑 + 旧 key 墓碑。
        fx.a.tick(now_ms()).unwrap();
        fx.b.tick(now_ms()).unwrap();
        let report_b = bridge_audio(&mut fx.b, &fx.db_b).unwrap();
        assert!(!report_b.skipped, "err={:?}", report_b.error);
        assert_eq!(report_b.remote_track_deletes, 1);
        assert_eq!(
            report_b.remote_album_deletes, 1,
            "旧 v5 的删除 carry-forward 到新 key 后必须生效"
        );
        assert_eq!(report_b.local_album_upserts, 0, "已删除专辑不能复活为 upsert");
        assert_eq!(report_b.local_album_deletes, 0);
        assert_eq!(report_b.conflicts, 0);
        let conn_b = store::open_db(&fx.db_b).unwrap();
        let work_b_deleted: Option<i64> = conn_b
            .query_row(
                "SELECT deleted_at FROM audio_works WHERE album_uid = ?1",
                params![fx.album_uid],
                |row| row.get(0),
            )
            .unwrap();
        assert!(work_b_deleted.is_some(), "B 的活跃专辑必须按远端删除软删");
        drop(conn_b);

        // 第二轮：两端稳定、无残留 upsert/delete、基线清空。
        fx.b.tick(now_ms()).unwrap();
        fx.a.tick(now_ms()).unwrap();
        let report_a2 = bridge_audio(&mut fx.a, &fx.db_a).unwrap();
        assert_eq!(report_a2.local_track_upserts, 0, "err={:?}", report_a2.error);
        assert_eq!(report_a2.local_album_upserts, 0);
        assert_eq!(report_a2.local_album_deletes, 0);
        assert_eq!(report_a2.local_legacy_album_key_retires, 0);
        assert_eq!(report_a2.conflicts, 0);
        assert_eq!(report_a2.baseline_rows, 0);
        let report_b2 = bridge_audio(&mut fx.b, &fx.db_b).unwrap();
        assert_eq!(report_b2.local_track_upserts, 0, "err={:?}", report_b2.error);
        assert_eq!(report_b2.local_album_upserts, 0);
        assert_eq!(report_b2.local_album_deletes, 0);
        assert_eq!(report_b2.conflicts, 0);
        assert_eq!(report_b2.baseline_rows, 0);
        // 旧 key 墓碑永久保留，没有旧 key 实体复活。
        for engine in [&fx.a, &fx.b] {
            assert!(album_tombstones(engine).contains(&fx.legacy_album_key));
            assert!(album_tombstones(engine).contains(&new_key));
            assert!(audio_entity(engine, &fx.legacy_album_key).is_none());
            assert!(audio_entity(engine, &new_key).is_none());
        }

        cleanup_db_pair(&fx.dir_a, &fx.dir_b);
    }

    #[test]
    fn audio_legacy_delete_then_recreate_gets_new_uid_without_resurrection() {
        let mut fx = setup_legacy_pair("legacy-recreate");
        let old_uid = fx.album_uid.clone();
        let old_key = format!("album:{old_uid}");

        // 1) A 删除旧专辑并迁移，B 同步后也删除。
        store::delete_audio_work(&store::open_db(&fx.db_a).unwrap(), fx.work_a).unwrap();
        let report_a = bridge_audio(&mut fx.a, &fx.db_a).unwrap();
        assert!(!report_a.skipped, "err={:?}", report_a.error);
        assert_eq!(report_a.local_album_deletes, 1);
        assert_eq!(report_a.local_legacy_album_key_retires, 1);
        fx.a.tick(now_ms()).unwrap();
        fx.b.tick(now_ms()).unwrap();
        let report_b = bridge_audio(&mut fx.b, &fx.db_b).unwrap();
        assert_eq!(report_b.remote_album_deletes, 1, "err={:?}", report_b.error);

        // 2) A 重建同名专辑（新作品 + 新曲目）：必须拿新 uid，不能复用旧 uid/旧 key。
        add_work_with_track(
            &fx.db_a,
            "Album A",
            Some("Artist A"),
            "song-two.mp3",
            "uid-two",
            4321,
            Some("hash-two"),
        );
        let report_a2 = bridge_audio(&mut fx.a, &fx.db_a).unwrap();
        assert!(!report_a2.skipped, "err={:?}", report_a2.error);
        let new_uid = work_uid(&fx.db_a, "Album A");
        assert_ne!(new_uid, old_uid, "删除后重建必须拿新 uid");
        assert!(store::is_audio_album_uid_key(&format!("album:{new_uid}")));
        assert_eq!(report_a2.album_uids_assigned, 1);
        assert_eq!(report_a2.local_track_upserts, 1);
        assert_eq!(report_a2.local_album_upserts, 1);
        assert_eq!(report_a2.local_album_deletes, 0, "重建不能删旧 key/旧 uid");
        assert_eq!(report_a2.local_legacy_album_key_retires, 0, "旧 key 已经退役过");
        assert_eq!(report_a2.conflicts, 0);
        // 旧 key / 旧 uid 都不复活：仍是墓碑，没有实体。
        let tombstones = album_tombstones(&fx.a);
        assert!(tombstones.contains(&fx.legacy_album_key), "旧 key 墓碑永久保留");
        assert!(tombstones.contains(&old_key), "旧 uid 墓碑永久保留");
        assert!(audio_entity(&fx.a, &fx.legacy_album_key).is_none());
        assert!(audio_entity(&fx.a, &old_key).is_none());
        let new_key = format!("album:{new_uid}");
        let album_data = audio_entity(&fx.a, &new_key).expect("新 key 实体");
        assert_eq!(album_data["album_uid"], new_uid.as_str());
        assert_eq!(album_data["legacy_key"], Value::Null, "重建专辑是新 uid，不再挂旧 key");
        assert!(audio_entity(&fx.a, "uid-one").is_none(), "旧曲目仍是墓碑/无实体");

        // 3) 同步到 B：B 新增新专辑，旧 uid 作品保持已删，旧 key 不复活。
        fx.a.tick(now_ms()).unwrap();
        fx.b.tick(now_ms()).unwrap();
        let report_b2 = bridge_audio(&mut fx.b, &fx.db_b).unwrap();
        assert!(!report_b2.skipped, "err={:?}", report_b2.error);
        assert_eq!(report_b2.remote_track_upserts, 1);
        assert_eq!(report_b2.conflicts, 0);
        let works_b = active_works(&fx.db_b);
        assert_eq!(works_b.len(), 1, "B 只应有一张活跃重建专辑：{works_b:?}");
        assert_eq!(works_b[0].2.as_deref(), Some(new_uid.as_str()));
        let conn_b = store::open_db(&fx.db_b).unwrap();
        let old_work_b_deleted: Option<i64> = conn_b
            .query_row(
                "SELECT deleted_at FROM audio_works WHERE album_uid = ?1",
                params![old_uid],
                |row| row.get(0),
            )
            .unwrap();
        assert!(old_work_b_deleted.is_some(), "B 的旧作品保持已删除");
        drop(conn_b);
        assert!(album_tombstones(&fx.b).contains(&old_key));
        assert!(album_tombstones(&fx.b).contains(&fx.legacy_album_key));
        assert!(audio_entity(&fx.b, &new_key).is_some());
        assert!(audio_entity(&fx.b, &old_key).is_none());

        // 4) 后续稳定。
        fx.b.tick(now_ms()).unwrap();
        fx.a.tick(now_ms()).unwrap();
        let report_a3 = bridge_audio(&mut fx.a, &fx.db_a).unwrap();
        assert_eq!(report_a3.local_track_upserts, 0, "err={:?}", report_a3.error);
        assert_eq!(report_a3.local_album_upserts, 0);
        assert_eq!(report_a3.local_album_deletes, 0);
        assert_eq!(report_a3.conflicts, 0);
        let report_b3 = bridge_audio(&mut fx.b, &fx.db_b).unwrap();
        assert_eq!(report_b3.local_track_upserts, 0);
        assert_eq!(report_b3.local_album_upserts, 0);
        assert_eq!(report_b3.remote_track_upserts, 0);
        assert_eq!(report_b3.remote_album_upserts, 0);
        assert_eq!(report_b3.conflicts, 0);

        cleanup_db_pair(&fx.dir_a, &fx.dir_b);
    }

    #[test]
    fn audio_legacy_stale_old_keys_are_retired_without_deleting_active_album() {
        // 旧 v5 改名后的主库：作品已是 Album B / Artist B；旧 engine 里可能残留改名前的旧 key 实体，
        // 以及别的设备旧删除留下的旧 key 墓碑。迁移不能删活跃专辑、不能为遗留旧 key 新建作品。
        let db_a = temp_db("stale-old-key-a");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        {
            let conn = store::open_db(&db_a).unwrap();
            let work =
                store::insert_audio_work(&conn, store::AUDIO_KIND_MUSIC, "Album B", Some("Artist B"))
                    .unwrap();
            conn.execute(
                "UPDATE audio_works SET year = 2022, cover_thumb = 'data:image/jpeg;base64,BBBB'
                 WHERE id = ?1",
                params![work],
            )
            .unwrap();
            let asset = store::upsert_audio_asset(
                &conn,
                work,
                store::AUDIO_UNIT_TRACK,
                "song-one.mp3",
                "",
                1234,
                Some("hash-one"),
                None,
                None,
                None,
                None,
                None,
                Some("Artist B"),
                Some("Song One"),
                None,
                Some(1),
            )
            .unwrap();
            store::set_audio_asset_uid(&conn, asset, "uid-one").unwrap();
        }
        let key_b = legacy_album_key("music", "Album B", Some("Artist B"));
        let key_stale = legacy_album_key("music", "Album A", Some("Artist A"));
        let key_deleted = legacy_album_key("music", "Deleted Old", Some("Artist X"));
        let uid_b = store::audio_album_uid_from_legacy_key(&key_b);
        let new_key = format!("album:{uid_b}");
        let track = legacy_sync_track("uid-one", "song-one.mp3", 1234, Some("hash-one"));
        let old_track_hash =
            hash_fields(&legacy_track_fields("music", "Album B", Some("Artist B"), &track));
        let old_album_b_hash = hash_fields(&legacy_album_fields(
            "music",
            "Album B",
            Some("Artist B"),
            Some(2022),
            None,
            None,
            Some("data:image/jpeg;base64,BBBB"),
        ));
        let old_album_stale_hash = hash_fields(&legacy_album_fields(
            "music",
            "Album A",
            Some("Artist A"),
            None,
            None,
            None,
            None,
        ));
        reset_to_v47(&db_a);
        seed_legacy_baseline(
            &db_a,
            &[
                ("uid-one", old_track_hash.as_str()),
                (key_b.as_str(), old_album_b_hash.as_str()),
                (key_stale.as_str(), old_album_stale_hash.as_str()),
            ],
        );

        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        a.submit_local_change(
            "audio",
            vec![legacy_track_draft(
                "uid-one",
                "music",
                "Album B",
                Some("Artist B"),
                &track,
            )],
        )
        .unwrap();
        a.submit_local_change(
            "audio",
            vec![legacy_album_draft(
                "music",
                "Album B",
                Some("Artist B"),
                Some(2022),
                None,
                None,
                Some("data:image/jpeg;base64,BBBB"),
            )],
        )
        .unwrap();
        a.submit_local_change(
            "audio",
            vec![legacy_album_draft(
                "music",
                "Album A",
                Some("Artist A"),
                None,
                None,
                None,
                None,
            )],
        )
        .unwrap();
        a.submit_local_change(
            "audio",
            vec![legacy_album_draft(
                "music",
                "Deleted Old",
                Some("Artist X"),
                None,
                None,
                None,
                None,
            )],
        )
        .unwrap();
        a.submit_local_change("audio", vec![delete_album_draft(&key_deleted)])
            .unwrap();

        let report = bridge_audio(&mut a, &db_a).unwrap();
        assert!(!report.skipped, "err={:?}", report.error);
        assert_eq!(report.local_track_upserts, 1);
        assert_eq!(report.migrated_legacy_tracks, 1);
        assert_eq!(report.local_album_upserts, 1);
        assert_eq!(report.migrated_legacy_albums, 1);
        assert_eq!(
            report.local_legacy_album_key_retires, 2,
            "旧 key 实体（当前 key B + 改名遗留 key A）都退役；已墓碑的 Deleted Old 不重复提交"
        );
        assert_eq!(report.local_album_deletes, 0, "旧 key 墓碑/遗留实体不能删活跃专辑");
        assert_eq!(report.remote_album_deletes, 0);
        assert_eq!(report.conflicts, 0);
        assert_eq!(report.baseline_rows, 2);
        // 活跃作品还在，uid 是当前旧 key B 的确定性 uid；没有为遗留旧 key 新建作品。
        assert_eq!(work_uid(&db_a, "Album B"), uid_b);
        let works = active_works(&db_a);
        assert_eq!(works.len(), 1, "不能为遗留旧 key 新建作品：{works:?}");
        // engine：只剩当前新 key 实体；旧 key 全部退役为墓碑；新 key 无墓碑。
        assert_eq!(album_entity_keys(&a), vec![new_key.clone()]);
        let tombstones = album_tombstones(&a);
        for old_key in [&key_b, &key_stale, &key_deleted] {
            assert!(
                tombstones.contains(old_key),
                "旧 key {old_key} 应退役为墓碑：{tombstones:?}"
            );
        }
        assert!(!tombstones.contains(&new_key));
        assert!(audio_entity(&a, &key_stale).is_none());
        assert!(audio_entity(&a, &key_deleted).is_none());
        // 第二轮稳定：不重复 upsert/delete/冲突。
        let report2 = bridge_audio(&mut a, &db_a).unwrap();
        assert_eq!(report2.local_track_upserts, 0, "err={:?}", report2.error);
        assert_eq!(report2.local_album_upserts, 0);
        assert_eq!(report2.local_album_deletes, 0);
        assert_eq!(report2.local_legacy_album_key_retires, 0);
        assert_eq!(report2.conflicts, 0);
        assert_eq!(report2.baseline_rows, 2);

        let _ = std::fs::remove_dir_all(&dir_a);
    }

    // ========================================================================
    // 判重 / engine 重置
    // ========================================================================

    fn remote_track_entity(
        album_uid: &str,
        uid: &str,
        file_name: &str,
        file_size: i64,
        content_hash: Option<&str>,
    ) -> TrackEntity {
        let track = legacy_sync_track(uid, file_name, file_size, content_hash);
        make_track_entity(uid, album_uid, "music", "Album A", Some("Artist A"), track)
    }

    #[test]
    fn audio_dedupe_requires_equal_content_hash() {
        let db_a = temp_db("dedupe-a");
        let db_b = temp_db("dedupe-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_audio(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        bridge_audio(&mut a, &db_a).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        bridge_audio(&mut b, &db_b).unwrap();

        let uid = work_uid(&db_b, "Album A");
        let conn_b = store::open_db(&db_b).unwrap();
        // 1) 同专辑、同文件名、同大小，但远端 hash 为空而本地有 hash：判重必须收紧 → 不能判重复。
        let outcome = apply_remote_track(
            &conn_b,
            &remote_track_entity(&uid, "uid-two", "song-one.mp3", 1234, None),
        )
        .unwrap();
        assert_eq!(
            outcome,
            TrackApplyOutcome::Applied,
            "hash 不一致不能判精确重复"
        );
        let uid_b: String = conn_b
            .query_row(
                "SELECT uid FROM audio_assets WHERE file_name = 'song-one.mp3' AND deleted_at IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(uid_b, "uid-two");

        // 2) 同大小且两侧 hash 相等（本地行保留 hash-one）才是精确重复：返回 Duplicate，
        // 不覆盖当前 uid；桥接层据此提交 track.delete 墓碑。
        let outcome = apply_remote_track(
            &conn_b,
            &remote_track_entity(&uid, "uid-three", "song-one.mp3", 1234, Some("hash-one")),
        )
        .unwrap();
        assert_eq!(
            outcome,
            TrackApplyOutcome::Duplicate,
            "精确重复不应覆盖当前 uid"
        );
        let uid_b: String = conn_b
            .query_row(
                "SELECT uid FROM audio_assets WHERE file_name = 'song-one.mp3' AND deleted_at IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(uid_b, "uid-two", "精确重复时保留当前 uid");

        // 3) 大小不同、hash 相同：也不能判重复。
        let outcome = apply_remote_track(
            &conn_b,
            &remote_track_entity(&uid, "uid-four", "song-one.mp3", 9999, Some("hash-one")),
        )
        .unwrap();
        assert_eq!(
            outcome,
            TrackApplyOutcome::Applied,
            "大小不同不能判精确重复"
        );
        let uid_b: String = conn_b
            .query_row(
                "SELECT uid FROM audio_assets WHERE file_name = 'song-one.mp3' AND deleted_at IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(uid_b, "uid-four");
        drop(conn_b);

        cleanup_db_pair(&dir_a, &dir_b);
    }

    #[test]
    fn audio_engine_reset_restores_local_instead_of_deleting() {
        let db_a = temp_db("reset-a");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        seed_audio(&db_a);
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let report = bridge_audio(&mut a, &db_a).unwrap();
        assert_eq!(report.local_track_upserts, 1);
        assert_eq!(report.local_album_upserts, 1);
        assert_eq!(baseline_rows(&db_a), 2);
        let uid = work_uid(&db_a, "Album A");

        // 新 engine（本地 engine 库重置）+ 旧基线：主库仍在，应重新提交而不是删本地。
        let mut fresh = make_engine(&transport, "desktop-reinstalled");
        let report = bridge_audio(&mut fresh, &db_a).unwrap();
        assert_eq!(report.local_track_upserts, 1);
        assert_eq!(report.local_album_upserts, 1);
        assert_eq!(report.local_track_deletes, 0);
        assert_eq!(report.local_album_deletes, 0);
        assert_eq!(report.album_uids_assigned, 0, "已有 uid 不能被重新分配");
        assert_eq!(report.local_legacy_album_key_retires, 0);
        let state = fresh.export_domain_state("audio").unwrap();
        assert!(state["tombstones"].as_array().unwrap().is_empty());
        let album_key = format!("album:{uid}");
        assert_eq!(album_entity_keys(&fresh), vec![album_key]);
        assert_eq!(work_uid(&db_a, "Album A"), uid);

        let _ = std::fs::remove_dir_all(&dir_a);
    }

    #[test]
    fn audio_remote_origin_projection_is_not_republished_when_engine_missing() {
        // 模拟这次事故里安卓主库的状态：曲目/专辑由远端 track 落地创建，
        // 但 engine 还缺专辑实体（例如远端 track 已应用、远端 album 尚未到）。
        // 本地桥不能把它们再当作本机新建发布，否则两端都会产出 base_rev 0 创建。
        let db = temp_db("remote-origin-projection");
        let dir = db.parent().unwrap().to_path_buf();
        let album_uid = "uid-remote-album";
        {
            let conn = store::open_db(&db).unwrap();
            let work_id = store::insert_audio_work_with_album_uid(
                &conn,
                store::AUDIO_KIND_MUSIC,
                "Album A",
                Some("Artist A"),
                album_uid,
            )
            .unwrap();
            let asset_id = store::upsert_audio_asset(
                &conn,
                work_id,
                store::AUDIO_UNIT_TRACK,
                "song-one.mp3",
                "",
                1234,
                Some("hash-one"),
                Some(120.0),
                Some(44100),
                Some(16),
                Some(2),
                Some(320),
                Some("Artist A"),
                Some("Song One"),
                None,
                Some(1),
            )
            .unwrap();
            store::set_audio_asset_uid(&conn, asset_id, "uid-one").unwrap();
            store::set_audio_work_sync_origin(
                &conn,
                work_id,
                store::AUDIO_SYNC_ORIGIN_REMOTE,
            )
            .unwrap();
            store::set_audio_asset_sync_origin(
                &conn,
                asset_id,
                store::AUDIO_SYNC_ORIGIN_REMOTE,
            )
            .unwrap();
        }

        let transport = MemoryTransport::new();
        let mut engine = make_engine(&transport, "phone");
        let report = bridge_audio(&mut engine, &db).unwrap();
        assert!(!report.skipped, "err={:?}", report.error);
        assert_eq!(report.local_track_upserts, 0);
        assert_eq!(report.local_album_upserts, 0);
        assert_eq!(report.local_track_deletes, 0);
        assert_eq!(report.local_album_deletes, 0);
        assert_eq!(report.conflicts, 0);
        assert!(audio_entity(&engine, &format!("album:{album_uid}")).is_none());
        assert!(audio_entity(&engine, "uid-one").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_remote_track_before_album_does_not_republish_album() {
        // 这次事故的干净复现：远端先到 track，接收端桥先跑；album 随后才到。
        // 接收端不得在 track 落地后自行发布专辑创建，否则会与随后到达的 album 撞 base_rev。
        let db_a = temp_db("race-track-first-a");
        let db_b = temp_db("race-track-first-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        let album_uid = "uid-race-album";
        {
            let conn = store::open_db(&db_a).unwrap();
            let work_id = store::insert_audio_work_with_album_uid(
                &conn,
                store::AUDIO_KIND_MUSIC,
                "Album A",
                Some("Artist A"),
                album_uid,
            )
            .unwrap();
            conn.execute(
                "UPDATE audio_works SET year = 2021, ambient_color = '#112233' WHERE id = ?1",
                params![work_id],
            )
            .unwrap();
            let asset_id = store::upsert_audio_asset(
                &conn,
                work_id,
                store::AUDIO_UNIT_TRACK,
                "song-one.mp3",
                "/tmp/song-one.mp3",
                1234,
                Some("hash-one"),
                Some(120.0),
                Some(44100),
                Some(16),
                Some(2),
                Some(320),
                Some("Artist A"),
                Some("Song One"),
                None,
                Some(1),
            )
            .unwrap();
            store::set_audio_asset_uid(&conn, asset_id, "uid-race").unwrap();
            store::set_audio_asset_remote(&conn, asset_id, -1001234, 42).unwrap();
        }
        let _ = store::open_db(&db_b).unwrap();

        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        let main_a = {
            let conn = store::open_db(&db_a).unwrap();
            read_main_audio_with_conn(&conn, &dir_a).unwrap()
        };
        let track = main_a.state.tracks.values().next().unwrap().clone();
        let album = main_a.state.albums.values().next().unwrap().clone();

        // 桌面先只发出 track。
        a.submit_local_change("audio", vec![upsert_track_draft(&track)])
            .unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let report_b_track = bridge_audio(&mut b, &db_b).unwrap();
        assert!(!report_b_track.skipped, "err={:?}", report_b_track.error);
        assert_eq!(report_b_track.remote_track_upserts, 1);
        assert_eq!(report_b_track.local_track_upserts, 0);
        assert_eq!(
            report_b_track.local_album_upserts, 0,
            "track 落地后的专辑投影不能反向发布；等桌面 album 任务"
        );
        assert!(album_entity_keys(&b).is_empty());

        // 桌面随后才发出 album。
        a.submit_local_change("audio", vec![upsert_album_draft(&album)])
            .unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let report_b_album = bridge_audio(&mut b, &db_b).unwrap();
        assert!(!report_b_album.skipped, "err={:?}", report_b_album.error);
        assert_eq!(report_b_album.remote_album_upserts, 1);
        assert_eq!(
            report_b_album.local_album_upserts, 0,
            "远端 album 应直接落主库，不能又被回传"
        );
        assert_eq!(report_b_album.conflicts, 0);

        let conn_b = store::open_db(&db_b).unwrap();
        let row: (String, Option<i64>, Option<String>, String) = conn_b
            .query_row(
                "SELECT title, year, ambient_color, sync_origin
                 FROM audio_works WHERE album_uid = ?1",
                params![album_uid],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(row.0, "Album A");
        assert_eq!(row.1, Some(2021));
        assert_eq!(row.2.as_deref(), Some("#112233"));
        assert_eq!(row.3, "remote", "远端创建的专辑来源标签不能丢");

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    // ========================================================================
    // v5.1 音频封面资源（role=cover + cover_sha256）
    // ========================================================================

    fn sha_dir_file_count(path: &Path) -> usize {
        let dir = path.parent().unwrap().join(AUDIO_COVER_SHA_DIR);
        std::fs::read_dir(dir)
            .map(|entries| entries.filter_map(Result::ok).count())
            .unwrap_or(0)
    }

    #[test]
    fn audio_cover_upload_shared_dedupe_and_change() {
        let db_a = temp_db("cover-share-a");
        let db_b = temp_db("cover-share-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_audio(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        // A：Album A 用本地原图文件（不是旧 160 thumb）。
        let v1_bytes = b"cover-v1-original-bytes".to_vec();
        set_original_cover(&db_a, "Album A", &v1_bytes, true);
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");

        let ra = bridge_audio(&mut a, &db_a).unwrap();
        assert!(!ra.skipped, "err={:?}", ra.error);
        let v1_sha = sha256_hex(&v1_bytes);
        assert_eq!(ra.local_album_upserts, 1);
        assert_eq!(ra.cover_uploads, 1, "首次原图应上传 1 个 cover 资源");
        assert_eq!(ra.migrated_legacy_covers, 0, "有原图文件时不走旧 thumb 迁移");
        assert_eq!(media_message_count(&transport, &a), 1);
        assert_eq!(cover_resource_rows(&db_a), 1);
        assert_eq!(album_cover_rows(&db_a), 1);
        let uid_a = work_uid(&db_a, "Album A");
        let key_a = format!("album:{uid_a}");
        // 原图文件保留原位（不搬到 sha 目录）；fields 不再出现 cover_thumb。
        assert_eq!(
            cover_path_of(&db_a, &uid_a).as_deref(),
            Some("audio_covers/1/cover.jpg")
        );
        assert_eq!(cover_thumb_of(&db_a, &uid_a), None);
        let data_a = audio_entity(&a, &key_a).unwrap();
        assert_eq!(data_a["cover_sha256"], v1_sha.as_str());
        assert!(data_a.get("cover_thumb").is_none());
        assert!(data_a.get("cover_full").is_none());
        let res_a = album_cover_resource(&a, &key_a).expect("应有 cover 资源");
        assert_eq!(res_a.sha256.as_deref(), Some(v1_sha.as_str()));

        // 第二张专辑共享同一份封面字节：按 sha 复用资源，不重传、不重复落盘。
        add_work_with_track(
            &db_a,
            "Album B",
            Some("Artist B"),
            "song-b.mp3",
            "uid-b",
            2222,
            Some("hash-b"),
        );
        set_original_cover(&db_a, "Album B", &v1_bytes, true);
        let ra = bridge_audio(&mut a, &db_a).unwrap();
        assert!(!ra.skipped, "err={:?}", ra.error);
        assert_eq!(ra.local_track_upserts, 1);
        assert_eq!(ra.local_album_upserts, 1);
        assert_eq!(ra.cover_uploads, 0, "同 sha 封面必须复用，不重新上传");
        assert_eq!(media_message_count(&transport, &a), 1, "媒体频道只应有 1 条资源");
        assert_eq!(cover_resource_rows(&db_a), 1);
        assert_eq!(album_cover_rows(&db_a), 2);
        let uid_b = work_uid(&db_a, "Album B");
        let key_b = format!("album:{uid_b}");
        let res_b = album_cover_resource(&a, &key_b).expect("Album B 也应有 cover 资源");
        assert_eq!(res_b.message_id, res_a.message_id, "两专辑共享同一资源引用");

        // B 接收：两条专辑共享同一 sha，只下载一次、只存一份本地文件。
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb = bridge_audio(&mut b, &db_b).unwrap();
        assert!(!rb.skipped, "err={:?}", rb.error);
        assert_eq!(rb.remote_track_upserts, 2);
        assert_eq!(rb.remote_album_upserts, 2);
        assert_eq!(rb.cover_downloads, 1, "同 sha 资源同一轮只下载一次");
        assert_eq!(rb.cover_deferred, 0);
        assert_eq!(media_message_count(&transport, &b), 0, "B 不重复上传");
        let b_uid_a = work_uid(&db_b, "Album A");
        let b_uid_b = work_uid(&db_b, "Album B");
        let path_a = cover_path_of(&db_b, &b_uid_a).expect("Album A 应有 cover_path");
        let path_b = cover_path_of(&db_b, &b_uid_b).expect("Album B 应有 cover_path");
        assert_eq!(path_a, format!("audio_covers/sha256/{v1_sha}.jpg"));
        assert_eq!(path_a, path_b, "同 sha 共享同一份本地文件");
        assert_eq!(local_cover_bytes(&db_b, &b_uid_a).unwrap(), v1_bytes);
        assert_eq!(local_cover_bytes(&db_b, &b_uid_b).unwrap(), v1_bytes);
        assert_eq!(sha_dir_file_count(&db_b), 1, "本地只存一份 sha 文件");
        assert_eq!(cover_thumb_of(&db_b, &b_uid_a), None);
        assert_eq!(cover_thumb_of(&db_b, &b_uid_b), None);
        // B 的 engine 实体：fields 无 cover_thumb，有 cover_sha256 + resources(role=cover)。
        let b_data = audio_entity(&b, &key_a).unwrap();
        assert_eq!(b_data["cover_sha256"], v1_sha.as_str());
        assert!(b_data.get("cover_thumb").is_none());
        assert!(album_cover_resource(&b, &key_a).is_some());
        assert_eq!(baseline_rows(&db_b), 4);

        // 稳定：再对一轮不产生任何 upsert/上传/下载。
        let ra = bridge_audio(&mut a, &db_a).unwrap();
        let rb = bridge_audio(&mut b, &db_b).unwrap();
        assert_eq!((ra.local_album_upserts, ra.cover_uploads), (0, 0), "err={:?}", ra.error);
        assert_eq!((rb.remote_album_upserts, rb.cover_downloads), (0, 0), "err={:?}", rb.error);
        assert_eq!(media_message_count(&transport, &a), 1);

        // 改 Album A 封面：只有新 sha 才上传新资源；旧资源不立即删除；B 拿到新封面。
        let v2_bytes = b"cover-v2-original-bytes-longer".to_vec();
        let v2_sha = sha256_hex(&v2_bytes);
        set_original_cover(&db_a, "Album A", &v2_bytes, true);
        let ra = bridge_audio(&mut a, &db_a).unwrap();
        assert!(!ra.skipped, "err={:?}", ra.error);
        assert_eq!(ra.local_album_upserts, 1);
        assert_eq!(ra.cover_uploads, 1, "新封面内容才上传新资源");
        assert_eq!(media_message_count(&transport, &a), 2, "旧资源不立即删除");
        assert_eq!(cover_resource_rows(&db_a), 2);
        let new_res = album_cover_resource(&a, &key_a).unwrap();
        assert_eq!(new_res.sha256.as_deref(), Some(v2_sha.as_str()));
        assert_ne!(new_res.message_id, res_a.message_id);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb = bridge_audio(&mut b, &db_b).unwrap();
        assert!(!rb.skipped, "err={:?}", rb.error);
        assert_eq!(rb.remote_album_upserts, 1);
        assert_eq!(rb.cover_downloads, 1);
        let path_a2 = cover_path_of(&db_b, &b_uid_a).expect("新封面应有 cover_path");
        assert_eq!(path_a2, format!("audio_covers/sha256/{v2_sha}.jpg"));
        assert_eq!(local_cover_bytes(&db_b, &b_uid_a).unwrap(), v2_bytes);
        assert_eq!(
            local_cover_bytes(&db_b, &b_uid_b).unwrap(),
            v1_bytes,
            "另一张专辑的封面不受影响"
        );
        assert_eq!(cover_path_of(&db_b, &b_uid_b).as_deref(), Some(path_a.as_str()));
        assert_eq!(sha_dir_file_count(&db_b), 2);
        assert_eq!(
            audio_entity(&b, &key_a).unwrap()["cover_sha256"],
            v2_sha.as_str()
        );
        assert_eq!(baseline_rows(&db_b), 4);

        // 改名不改 uid/key、封面引用稳定：不重传、不重下。
        store::open_db(&db_a)
            .unwrap()
            .execute(
                "UPDATE audio_works SET title = 'Album A Renamed', album_artist = 'Artist A2'
                 WHERE album_uid = ?1",
                params![uid_a],
            )
            .unwrap();
        let ra = bridge_audio(&mut a, &db_a).unwrap();
        assert_eq!(ra.local_album_upserts, 1, "err={:?}", ra.error);
        assert_eq!(ra.cover_uploads, 0, "改名不应重传封面");
        assert_eq!(media_message_count(&transport, &a), 2);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb = bridge_audio(&mut b, &db_b).unwrap();
        assert!(!rb.skipped, "err={:?}", rb.error);
        assert_eq!(rb.remote_album_upserts, 1);
        assert_eq!(rb.cover_downloads, 0, "本地已有同 sha 封面，不重下");
        let renamed = audio_entity(&b, &key_a).unwrap();
        assert_eq!(renamed["title"], "Album A Renamed");
        assert_eq!(renamed["album_uid"], uid_a.as_str());
        assert_eq!(renamed["cover_sha256"], v2_sha.as_str());
        assert_eq!(work_uid(&db_b, "Album A Renamed"), uid_a);
        assert_eq!(local_cover_bytes(&db_b, &uid_a).unwrap(), v2_bytes);

        cleanup_db_pair(&dir_a, &dir_b);
    }

    #[test]
    fn audio_cover_clear_clears_local_cover_on_both_sides() {
        let db_a = temp_db("cover-clear-a");
        let db_b = temp_db("cover-clear-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_audio(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let cover_bytes = b"clear-test-cover".to_vec();
        set_original_cover(&db_a, "Album A", &cover_bytes, true);
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        bridge_audio(&mut a, &db_a).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb = bridge_audio(&mut b, &db_b).unwrap();
        assert!(!rb.skipped, "err={:?}", rb.error);
        let uid = work_uid(&db_a, "Album A");
        let key = format!("album:{uid}");
        assert_eq!(local_cover_bytes(&db_b, &uid).unwrap(), cover_bytes);
        assert_eq!(cover_thumb_of(&db_b, &uid), None);
        assert_eq!(baseline_rows(&db_b), 2);

        // A 清空封面：cover_path/cover_thumb 清掉 → fields.cover_sha256 = null、resources 去掉 cover。
        store::open_db(&db_a)
            .unwrap()
            .execute(
                "UPDATE audio_works SET cover_path = NULL, cover_thumb = NULL WHERE album_uid = ?1",
                params![uid],
            )
            .unwrap();
        let ra = bridge_audio(&mut a, &db_a).unwrap();
        assert!(!ra.skipped, "err={:?}", ra.error);
        assert_eq!(ra.local_album_upserts, 1);
        assert_eq!(ra.cover_uploads, 0);
        assert_eq!(album_cover_rows(&db_a), 0, "清空后应清理 album→cover 映射");
        assert_eq!(media_message_count(&transport, &a), 1, "旧封面资源消息不立即删");
        let data_a = audio_entity(&a, &key).unwrap();
        assert!(data_a["cover_sha256"].is_null(), "清空封面必须写显式 null：{data_a}");
        assert!(data_a.get("cover_thumb").is_none());
        let parsed_a = parse_engine_state(&store::open_db(&db_a).unwrap(), &audio_state(&a)).unwrap();
        assert!(matches!(
            parsed_a.albums.get(&key).map(|album| &album.engine_cover),
            Some(EngineCover::Cleared)
        ));

        // B：收到显式清空 → 清本地 cover_path/cover_thumb，不退回旧图。
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb = bridge_audio(&mut b, &db_b).unwrap();
        assert!(!rb.skipped, "err={:?}", rb.error);
        assert_eq!(rb.remote_album_upserts, 1);
        assert_eq!(rb.cover_cleared, 1, "远端显式清空必须清本地封面");
        assert_eq!(rb.local_album_upserts, 0);
        assert_eq!(cover_path_of(&db_b, &uid), None);
        assert_eq!(cover_thumb_of(&db_b, &uid), None);
        assert_eq!(local_cover_bytes(&db_b, &uid), None);
        assert_eq!(album_cover_rows(&db_b), 0);
        assert_eq!(baseline_rows(&db_b), 2, "清空后基线仍应按 cover_sha256=null 收敛");
        // 再对一轮稳定，不会把旧封面复活（旧资源仍在媒体频道/缓存里也不使用）。
        let ra = bridge_audio(&mut a, &db_a).unwrap();
        let rb = bridge_audio(&mut b, &db_b).unwrap();
        assert_eq!((ra.local_album_upserts, ra.cover_uploads), (0, 0), "err={:?}", ra.error);
        assert_eq!(
            (rb.remote_album_upserts, rb.cover_downloads, rb.cover_cleared),
            (0, 0, 0),
            "err={:?}",
            rb.error
        );
        assert_eq!(cover_path_of(&db_b, &uid), None);
        assert_eq!(cover_thumb_of(&db_b, &uid), None);
        // 旧资源消息还在（首版不自动 GC，也不当本地文件删除依据）。
        assert_eq!(media_message_count(&transport, &a), 1);

        cleanup_db_pair(&dir_a, &dir_b);
    }

    #[test]
    fn audio_cover_fetch_failure_keeps_old_cover_and_retries() {
        let db_a = temp_db("cover-fetch-a");
        let db_b = temp_db("cover-fetch-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_audio(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let v1 = b"fetch-cover-v1-bytes".to_vec();
        set_original_cover(&db_a, "Album A", &v1, true);
        let mut transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        bridge_audio(&mut a, &db_a).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb = bridge_audio(&mut b, &db_b).unwrap();
        assert!(!rb.skipped, "err={:?}", rb.error);
        let uid = work_uid(&db_a, "Album A");
        let key = format!("album:{uid}");
        let v1_sha = sha256_hex(&v1);
        let cover_b = cover_path_of(&db_b, &uid).expect("B 初始封面");
        assert_eq!(local_cover_bytes(&db_b, &uid).unwrap(), v1);
        assert_eq!(baseline_rows(&db_b), 2);

        // A 改标题 + 换封面 v2；同步到 B 的 engine 后删掉 v2 资源消息（模拟缺失）。
        let v2 = b"fetch-cover-v2-bytes".to_vec();
        store::open_db(&db_a)
            .unwrap()
            .execute(
                "UPDATE audio_works SET title = 'Album A v2' WHERE album_uid = ?1",
                params![uid],
            )
            .unwrap();
        set_original_cover(&db_a, "Album A v2", &v2, true);
        let ra = bridge_audio(&mut a, &db_a).unwrap();
        assert_eq!(ra.local_album_upserts, 1, "err={:?}", ra.error);
        let v2_res = album_cover_resource(&a, &key).unwrap();
        let v2_sha = sha256_hex(&v2);
        assert_eq!(v2_res.sha256.as_deref(), Some(v2_sha.as_str()));
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        transport
            .delete_message(&v2_res.channel, v2_res.message_id)
            .unwrap();

        // B 下载失败：保留旧封面/旧标题/旧基线，不删作品。
        let rb = bridge_audio(&mut b, &db_b).unwrap();
        assert!(rb.skipped, "封面下载失败应跳过该专辑");
        let error = rb.error.clone().unwrap_or_default();
        assert!(error.contains("封面"), "error={error}");
        assert_eq!(rb.cover_deferred, 1);
        assert_eq!(rb.remote_album_upserts, 0);
        assert_eq!(rb.cover_downloads, 0);
        assert_eq!(rb.local_album_upserts, 0);
        assert_eq!(baseline_rows(&db_b), 2, "下载失败不能推进基线");
        let (title_b, deleted_b): (String, Option<i64>) = store::open_db(&db_b)
            .unwrap()
            .query_row(
                "SELECT title, deleted_at FROM audio_works WHERE album_uid = ?1",
                params![uid],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(title_b, "Album A", "下载失败时整条专辑延后，保留旧标题");
        assert_eq!(deleted_b, None, "不能删作品");
        assert_eq!(cover_path_of(&db_b, &uid).as_deref(), Some(cover_b.as_str()));
        assert_eq!(local_cover_bytes(&db_b, &uid).unwrap(), v1);
        assert_eq!(cover_sha_of_engine_album(&b, &key), Some(v2_sha.clone()));

        // A 再改 v3（新资源可用）：B 下一轮恢复并推进基线。
        let v3 = b"fetch-cover-v3-bytes".to_vec();
        store::open_db(&db_a)
            .unwrap()
            .execute(
                "UPDATE audio_works SET title = 'Album A v3' WHERE album_uid = ?1",
                params![uid],
            )
            .unwrap();
        set_original_cover(&db_a, "Album A v3", &v3, true);
        let ra = bridge_audio(&mut a, &db_a).unwrap();
        assert_eq!(ra.local_album_upserts, 1, "err={:?}", ra.error);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb = bridge_audio(&mut b, &db_b).unwrap();
        assert!(!rb.skipped, "err={:?}", rb.error);
        assert_eq!(rb.remote_album_upserts, 1);
        assert_eq!(rb.cover_downloads, 1);
        let v3_sha = sha256_hex(&v3);
        let title_b: String = store::open_db(&db_b)
            .unwrap()
            .query_row(
                "SELECT title FROM audio_works WHERE album_uid = ?1",
                params![uid],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(title_b, "Album A v3");
        assert_eq!(local_cover_bytes(&db_b, &uid).unwrap(), v3);
        assert_eq!(
            cover_path_of(&db_b, &uid),
            Some(format!("audio_covers/sha256/{v3_sha}.jpg"))
        );
        assert_eq!(baseline_rows(&db_b), 2);
        let rb = bridge_audio(&mut b, &db_b).unwrap();
        assert_eq!((rb.remote_album_upserts, rb.cover_downloads), (0, 0), "err={:?}", rb.error);
        assert_eq!(v1_sha.len(), 64);

        cleanup_db_pair(&dir_a, &dir_b);
    }

    /// 读 engine 专辑实体 fields.cover_sha256（无则 None）。
    fn cover_sha_of_engine_album(engine: &TestEngine, key: &str) -> Option<String> {
        audio_entity(engine, key)?
            .get("cover_sha256")
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    #[test]
    fn audio_cover_wrong_sha_is_deferred_and_keeps_old_cover() {
        let db_a = temp_db("cover-badsha-a");
        let db_b = temp_db("cover-badsha-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_audio(&db_a);
        let _ = store::open_db(&db_b).unwrap();
        let v1 = b"badsha-cover-v1".to_vec();
        set_original_cover(&db_a, "Album A", &v1, true);
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        bridge_audio(&mut a, &db_a).unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb = bridge_audio(&mut b, &db_b).unwrap();
        assert!(!rb.skipped, "err={:?}", rb.error);
        let uid = work_uid(&db_a, "Album A");
        let key = format!("album:{uid}");
        assert_eq!(local_cover_bytes(&db_b, &uid).unwrap(), v1);
        assert_eq!(baseline_rows(&db_b), 2);

        // 构造“声明 sha=sha(Y)，但资源消息里是 X 字节”的坏实体：X/Y 等长 → 过 size 校验、挂 sha 校验。
        let bytes_x = b"cover-x-bytes".to_vec();
        let bytes_y = b"cover-y-bytes".to_vec();
        assert_eq!(bytes_x.len(), bytes_y.len());
        let sha_y = sha256_hex(&bytes_y);
        let res_x = a
            .upload_resource(AUDIO_COVER_ROLE, "cover-x.jpg", "image/jpeg", bytes_x.clone())
            .unwrap();
        let bad_resource = ResourceRef {
            role: AUDIO_COVER_ROLE.to_string(),
            part_no: None,
            copy_no: None,
            channel: res_x.channel.clone(),
            message_id: res_x.message_id,
            size: bytes_y.len() as u64,
            sha256: Some(sha_y.clone()),
            mime: Some("image/jpeg".to_string()),
        };
        let mut bad_fields = audio_entity(&a, &key).unwrap();
        if let Some(object) = bad_fields.as_object_mut() {
            object.remove("resources");
            object.insert("title".to_string(), json!("Album Bad Title"));
            object.insert("cover_sha256".to_string(), json!(sha_y));
        }
        a.submit_local_change(
            "audio",
            vec![TaskDraft {
                key: key.clone(),
                op: "album.upsert".to_string(),
                fields: bad_fields,
                resources: vec![bad_resource],
            }],
        )
        .unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb = bridge_audio(&mut b, &db_b).unwrap();
        assert!(rb.skipped, "错 sha 封面应跳过该专辑");
        let error = rb.error.clone().unwrap_or_default();
        assert!(error.contains("封面"), "error={error}");
        assert_eq!(rb.cover_deferred, 1);
        assert_eq!(rb.remote_album_upserts, 0);
        assert_eq!(rb.cover_downloads, 0);
        assert_eq!(baseline_rows(&db_b), 2, "错 sha 不能推进基线");
        let title_b: String = store::open_db(&db_b)
            .unwrap()
            .query_row(
                "SELECT title FROM audio_works WHERE album_uid = ?1",
                params![uid],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(title_b, "Album A", "错 sha 时保留旧数据，不能应用坏专辑");
        assert_eq!(local_cover_bytes(&db_b, &uid).unwrap(), v1);
        assert_eq!(cover_thumb_of(&db_b, &uid), None);

        // 修复：A 用正确资源重新提交 → B 下一轮正常应用。
        let good_bytes = b"cover-z-bytes".to_vec();
        let good_sha = sha256_hex(&good_bytes);
        let good_res = a
            .upload_resource(AUDIO_COVER_ROLE, "cover-z.jpg", "image/jpeg", good_bytes.clone())
            .unwrap();
        let mut good_fields = audio_entity(&a, &key).unwrap();
        if let Some(object) = good_fields.as_object_mut() {
            object.remove("resources");
            object.insert("title".to_string(), json!("Album A Fixed"));
            object.insert("cover_sha256".to_string(), json!(good_sha));
        }
        a.submit_local_change(
            "audio",
            vec![TaskDraft {
                key: key.clone(),
                op: "album.upsert".to_string(),
                fields: good_fields,
                resources: vec![good_res],
            }],
        )
        .unwrap();
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb = bridge_audio(&mut b, &db_b).unwrap();
        assert!(!rb.skipped, "err={:?}", rb.error);
        assert_eq!(rb.remote_album_upserts, 1);
        assert_eq!(rb.cover_downloads, 1);
        let title_b: String = store::open_db(&db_b)
            .unwrap()
            .query_row(
                "SELECT title FROM audio_works WHERE album_uid = ?1",
                params![uid],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(title_b, "Album A Fixed");
        assert_eq!(local_cover_bytes(&db_b, &uid).unwrap(), good_bytes);
        assert_eq!(baseline_rows(&db_b), 2);
        let rb = bridge_audio(&mut b, &db_b).unwrap();
        assert_eq!((rb.remote_album_upserts, rb.cover_downloads), (0, 0), "err={:?}", rb.error);

        cleanup_db_pair(&dir_a, &dir_b);
    }

    #[test]
    fn audio_cover_legacy_thumb_migration_prefers_original_file() {
        // 旧 engine 实体只有 160px cover_thumb；本地已有原图文件（cover_path）时，
        // 迁移必须上传原图字节，旧 cover_thumb 只作回退，不再进 fields。
        let db_a = temp_db("legacy-cover-orig-a");
        let db_b = temp_db("legacy-cover-orig-b");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let dir_b = db_b.parent().unwrap().to_path_buf();
        seed_legacy_audio(&db_a);
        let original_bytes = b"legacy-original-cover-bytes".to_vec();
        let original_sha = sha256_hex(&original_bytes);
        set_original_cover(&db_a, "Album A", &original_bytes, false);
        let _ = store::open_db(&db_b).unwrap();
        reset_to_v47(&db_a);
        let legacy_album = legacy_album_key("music", "Album A", Some("Artist A"));
        let track = legacy_sync_track("uid-one", "song-one.mp3", 1234, Some("hash-one"));
        let old_track_hash =
            hash_fields(&legacy_track_fields("music", "Album A", Some("Artist A"), &track));
        let old_album_hash = hash_fields(&legacy_album_fields(
            "music",
            "Album A",
            Some("Artist A"),
            Some(2021),
            Some("Pop"),
            Some("#112233"),
            Some(LEGACY_COVER_DATA_URL),
        ));
        seed_legacy_baseline(
            &db_a,
            &[
                ("uid-one", old_track_hash.as_str()),
                (legacy_album.as_str(), old_album_hash.as_str()),
            ],
        );
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");
        a.submit_local_change(
            "audio",
            vec![legacy_album_draft(
                "music",
                "Album A",
                Some("Artist A"),
                Some(2021),
                Some("Pop"),
                Some("#112233"),
                Some(LEGACY_COVER_DATA_URL),
            )],
        )
        .unwrap();
        a.submit_local_change(
            "audio",
            vec![legacy_track_draft(
                "uid-one",
                "music",
                "Album A",
                Some("Artist A"),
                &track,
            )],
        )
        .unwrap();

        let ra = bridge_audio(&mut a, &db_a).unwrap();
        assert!(!ra.skipped, "err={:?}", ra.error);
        assert_eq!(ra.migrated_legacy_albums, 1);
        assert_eq!(ra.local_album_upserts, 1);
        assert_eq!(ra.cover_uploads, 1);
        assert_eq!(ra.migrated_legacy_covers, 0, "有原图文件时不算旧 thumb 迁移");
        let uid = store::audio_album_uid_from_legacy_key(&legacy_album);
        let new_key = format!("album:{uid}");
        let data_a = audio_entity(&a, &new_key).unwrap();
        assert_eq!(data_a["cover_sha256"], original_sha.as_str(), "应上传原图而非 160 thumb");
        assert!(data_a.get("cover_thumb").is_none(), "迁移后 fields 不带 cover_thumb：{data_a}");
        let res = album_cover_resource(&a, &new_key).unwrap();
        assert_eq!(res.sha256.as_deref(), Some(original_sha.as_str()));
        assert_eq!(res.size, original_bytes.len() as u64);
        // 原图文件保持原位，不搬到 sha 目录；旧 cover_thumb 值保留给旧 UI（不再进同步）。
        assert_eq!(
            cover_path_of(&db_a, &uid).as_deref(),
            Some("audio_covers/1/cover.jpg")
        );
        assert_eq!(local_cover_bytes(&db_a, &uid).unwrap(), original_bytes);
        assert_eq!(
            cover_thumb_of(&db_a, &uid),
            Some(LEGACY_COVER_DATA_URL.to_string())
        );

        // B（空库）接收：下载原图字节、写内容寻址文件；cover_sha 是原图 sha 而不是 thumb sha。
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let rb = bridge_audio(&mut b, &db_b).unwrap();
        assert!(!rb.skipped, "err={:?}", rb.error);
        assert_eq!(rb.remote_album_upserts, 1);
        assert_eq!(rb.cover_downloads, 1);
        assert_eq!(local_cover_bytes(&db_b, &uid).unwrap(), original_bytes);
        assert_eq!(
            cover_path_of(&db_b, &uid),
            Some(format!("audio_covers/sha256/{original_sha}.jpg"))
        );
        assert_eq!(cover_thumb_of(&db_b, &uid), None);
        assert_ne!(original_sha, sha256_hex(&legacy_cover_bytes()));
        assert_eq!(baseline_rows(&db_b), 2);
        // 后续稳定。
        let ra = bridge_audio(&mut a, &db_a).unwrap();
        let rb = bridge_audio(&mut b, &db_b).unwrap();
        assert_eq!((ra.local_album_upserts, ra.cover_uploads), (0, 0), "err={:?}", ra.error);
        assert_eq!((rb.remote_album_upserts, rb.cover_downloads), (0, 0), "err={:?}", rb.error);

        cleanup_db_pair(&dir_a, &dir_b);
    }

    #[test]
    fn audio_cover_snapshot_bootstrap_downloads_covers() {
        let db_a = temp_db("cover-snapshot-a");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        let root = temp_db("cover-snapshot-c");
        let dir_c = root.parent().unwrap().to_path_buf();
        let db_c = dir_c.join("wenman.db");
        seed_audio(&db_a);
        let cover_bytes = b"snapshot-cover-original".to_vec();
        let cover_sha = sha256_hex(&cover_bytes);
        set_original_cover(&db_a, "Album A", &cover_bytes, true);
        let _ = store::open_db(&db_c).unwrap();

        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "source");
        a.set_snapshot_chunk_size(32 * 1024);
        let ra = bridge_audio(&mut a, &db_a).unwrap();
        assert!(!ra.skipped, "err={:?}", ra.error);
        assert_eq!(ra.cover_uploads, 1);
        a.tick(now_ms()).unwrap();
        let manifest = a.publish_manifest(now_ms()).unwrap();
        assert_eq!(
            manifest.domains.get("audio").map(|domain| domain.schema),
            Some(2),
            "audio 域 manifest 应为 schema 2"
        );

        let mut c = SyncEngine::open_in_memory(transport, "new-device", "test").unwrap();
        c.register_domain(Box::new(AudioDomainAdapter)).unwrap();
        c.set_snapshot_chunk_size(32 * 1024);
        let onboard = c.onboard(now_ms()).unwrap();
        assert_eq!(onboard.bootstrap_gen, Some(manifest.gen));
        let applied = bridge_audio(&mut c, &db_c).unwrap();
        assert!(!applied.skipped, "err={:?}", applied.error);
        assert_eq!(applied.remote_track_upserts, 1);
        assert_eq!(applied.remote_album_upserts, 1);
        assert_eq!(applied.cover_downloads, 1, "新设备 bootstrap 后按引用下载封面");
        let uid = work_uid(&db_c, "Album A");
        assert_eq!(local_cover_bytes(&db_c, &uid).unwrap(), cover_bytes);
        assert_eq!(
            cover_path_of(&db_c, &uid),
            Some(format!("audio_covers/sha256/{cover_sha}.jpg"))
        );
        assert_eq!(cover_thumb_of(&db_c, &uid), None);
        let data_c = audio_entity(&c, &format!("album:{uid}")).unwrap();
        assert_eq!(data_c["cover_sha256"], cover_sha.as_str());
        assert!(data_c.get("cover_thumb").is_none());
        assert_eq!(baseline_rows(&db_c), 2);
        let again = bridge_audio(&mut c, &db_c).unwrap();
        assert_eq!(
            (again.remote_album_upserts, again.cover_downloads, again.local_album_upserts),
            (0, 0, 0),
            "err={:?}",
            again.error
        );

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_c);
    }

    #[test]
    fn audio_cover_legacy_cover_full_preferred_over_thumb() {
        // 旧实体里同时有 160 `cover_thumb` 与 480 `cover_full`（且本地没有封面）时，
        // 迁移应优先取更大的 `cover_full` 字节上传；旧 hash 仍按旧桥的 cover_thumb 计算。
        let db_a = temp_db("legacy-cover-full-a");
        let dir_a = db_a.parent().unwrap().to_path_buf();
        seed_legacy_audio(&db_a);
        reset_to_v47(&db_a);
        let legacy_album = legacy_album_key("music", "Album A", Some("Artist A"));
        let track = legacy_sync_track("uid-one", "song-one.mp3", 1234, Some("hash-one"));
        let thumb_bytes = b"old-160-thumb-bytes".to_vec();
        let full_bytes = b"old-480-full-cover-bytes-longer".to_vec();
        let thumb_url = format!(
            "data:image/jpeg;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&thumb_bytes)
        );
        let full_url = format!(
            "data:image/jpeg;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&full_bytes)
        );
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        // 旧 key 专辑实体：带 cover_thumb + cover_full；旧字段曲目。
        let mut old_album_fields = legacy_album_fields(
            "music",
            "Album A",
            Some("Artist A"),
            Some(2021),
            Some("Pop"),
            Some("#112233"),
            Some(&thumb_url),
        );
        old_album_fields
            .as_object_mut()
            .unwrap()
            .insert("cover_full".to_string(), json!(full_url));
        a.submit_local_change(
            "audio",
            vec![TaskDraft {
                key: legacy_album.clone(),
                op: "album.upsert".to_string(),
                fields: old_album_fields,
                resources: Vec::new(),
            }],
        )
        .unwrap();
        a.submit_local_change(
            "audio",
            vec![legacy_track_draft(
                "uid-one",
                "music",
                "Album A",
                Some("Artist A"),
                &track,
            )],
        )
        .unwrap();

        let ra = bridge_audio(&mut a, &db_a).unwrap();
        assert!(!ra.skipped, "err={:?}", ra.error);
        assert_eq!(ra.local_track_upserts, 1);
        assert_eq!(ra.migrated_legacy_tracks, 1);
        assert_eq!(ra.remote_track_upserts, 0);
        assert_eq!(ra.local_album_upserts, 1);
        assert_eq!(ra.remote_album_upserts, 1);
        assert_eq!(ra.migrated_legacy_albums, 1);
        assert_eq!(ra.cover_uploads, 1);
        assert_eq!(ra.migrated_legacy_covers, 1);
        assert_eq!(ra.local_legacy_album_key_retires, 1);
        let uid = store::audio_album_uid_from_legacy_key(&legacy_album);
        let new_key = format!("album:{uid}");
        let full_sha = sha256_hex(&full_bytes);
        let data_a = audio_entity(&a, &new_key).unwrap();
        assert_eq!(data_a["cover_sha256"], full_sha.as_str(), "应优先上传 480 cover_full");
        assert!(data_a.get("cover_thumb").is_none());
        assert!(data_a.get("cover_full").is_none());
        let res = album_cover_resource(&a, &new_key).unwrap();
        assert_eq!(res.sha256.as_deref(), Some(full_sha.as_str()));
        assert_eq!(res.size, full_bytes.len() as u64);
        assert_eq!(local_cover_bytes(&db_a, &uid).unwrap(), full_bytes);
        assert_eq!(
            cover_path_of(&db_a, &uid),
            Some(format!("audio_covers/sha256/{full_sha}.jpg"))
        );
        assert_eq!(cover_thumb_of(&db_a, &uid), None, "迁移后不写 cover_thumb");
        assert_eq!(baseline_rows(&db_a), 2);
        // 第二轮稳定。
        let ra2 = bridge_audio(&mut a, &db_a).unwrap();
        assert_eq!(
            (ra2.remote_album_upserts, ra2.cover_uploads, ra2.local_album_upserts),
            (0, 0, 0),
            "err={:?}",
            ra2.error
        );

        let _ = std::fs::remove_dir_all(&dir_a);
    }

    #[test]
    fn audio_domain_adapter_validates_cover_resources() {
        let adapter = AudioDomainAdapter;
        let sha = "a".repeat(64);
        let sha2 = "b".repeat(64);
        let cover_ref = |sha256: &str| ResourceRef {
            role: "cover".to_string(),
            part_no: None,
            copy_no: None,
            channel: "ch-media".to_string(),
            message_id: 7,
            size: 10,
            sha256: Some(sha256.to_string()),
            mime: Some("image/jpeg".to_string()),
        };
        let album_fields = |cover: Value| {
            json!({
                "kind": "album",
                "album_uid": "u-1",
                "album_key": "album:u-1",
                "legacy_key": null,
                "content_kind": "music",
                "title": "T",
                "album_artist": null,
                "year": null,
                "genre": null,
                "ambient_color": null,
                "cover_sha256": cover,
            })
        };
        let track_fields = || {
            json!({
                "kind": "track",
                "album_uid": "u-1",
                "album_key": "album:u-1",
                "content_kind": "music",
                "album_title": "T",
                "album_artist": null,
                "track": { "uid": "t-1", "file_name": "a.mp3", "file_size": 1 },
            })
        };
        let op = |op: &str, key: &str, fields: Value, resources: Vec<ResourceRef>| TaskOp {
            op_id: "op-1".to_string(),
            op: op.to_string(),
            key: key.to_string(),
            base_rev: 0,
            rev: 1,
            fields,
            resources,
        };

        // 合法：有 cover 资源 + cover_sha256 一致。
        assert!(adapter
            .validate(&op(
                "album.upsert",
                "album:u-1",
                album_fields(json!(sha)),
                vec![cover_ref(&sha)]
            ))
            .is_ok());
        // 合法：显式清空 cover_sha256=null 且不带 cover 资源。
        assert!(adapter
            .validate(&op(
                "album.upsert",
                "album:u-1",
                album_fields(Value::Null),
                Vec::new()
            ))
            .is_ok());
        // 合法：旧格式专辑（没有 cover_sha256 键、没有资源）仍可按迁移兼容接受。
        let mut legacy_fields = album_fields(Value::Null);
        legacy_fields.as_object_mut().unwrap().remove("cover_sha256");
        assert!(adapter
            .validate(&op("album.upsert", "album:u-1", legacy_fields, Vec::new()))
            .is_ok());
        // 合法：旧格式曲目 / 新格式曲目（不带资源）。
        assert!(adapter
            .validate(&op("track.upsert", "t-1", track_fields(), Vec::new()))
            .is_ok());

        // 只允许 role=cover。
        let mut wrong_role = cover_ref(&sha);
        wrong_role.role = "video_part".to_string();
        assert!(adapter
            .validate(&op(
                "album.upsert",
                "album:u-1",
                album_fields(json!(sha)),
                vec![wrong_role]
            ))
            .is_err());
        // 最多 1 条资源。
        assert!(adapter
            .validate(&op(
                "album.upsert",
                "album:u-1",
                album_fields(json!(sha)),
                vec![cover_ref(&sha), cover_ref(&sha)]
            ))
            .is_err());
        // channel / message_id / size / sha256 必填。
        let mutations: [fn(&mut ResourceRef); 5] = [
            |r| r.channel = String::new(),
            |r| r.message_id = 0,
            |r| r.size = 0,
            |r| r.sha256 = None,
            |r| r.sha256 = Some("   ".to_string()),
        ];
        for mutate in mutations {
            let mut resource = cover_ref(&sha);
            mutate(&mut resource);
            assert!(
                adapter
                    .validate(&op(
                        "album.upsert",
                        "album:u-1",
                        album_fields(json!(sha)),
                        vec![resource]
                    ))
                    .is_err(),
                "缺少必填字段的 cover 资源必须被拒绝"
            );
        }
        // cover_sha256 与资源 sha 不一致。
        assert!(adapter
            .validate(&op(
                "album.upsert",
                "album:u-1",
                album_fields(json!(sha2)),
                vec![cover_ref(&sha)]
            ))
            .is_err());
        // 没有资源却声明非空 cover_sha256。
        assert!(adapter
            .validate(&op(
                "album.upsert",
                "album:u-1",
                album_fields(json!(sha)),
                Vec::new()
            ))
            .is_err());
        // 有资源但 cover_sha256 为 null / 缺省（清空封面不应带资源）。
        assert!(adapter
            .validate(&op(
                "album.upsert",
                "album:u-1",
                album_fields(Value::Null),
                vec![cover_ref(&sha)]
            ))
            .is_err());
        let mut missing_sha = album_fields(Value::Null);
        missing_sha.as_object_mut().unwrap().remove("cover_sha256");
        assert!(adapter
            .validate(&op(
                "album.upsert",
                "album:u-1",
                missing_sha,
                vec![cover_ref(&sha)]
            ))
            .is_err());
        // 非法类型 cover_sha256。
        assert!(adapter
            .validate(&op(
                "album.upsert",
                "album:u-1",
                album_fields(json!(123)),
                vec![cover_ref(&sha)]
            ))
            .is_err());
        // 曲目实体不携带 cover 资源。
        assert!(adapter
            .validate(&op(
                "track.upsert",
                "t-1",
                track_fields(),
                vec![cover_ref(&sha)]
            ))
            .is_err());
        // 删除不变：album.delete / track.delete 不校验封面资源，空 fields 也接受。
        assert!(adapter
            .validate(&op("album.delete", "album:u-1", json!({}), Vec::new()))
            .is_ok());
        assert!(adapter
            .validate(&op("track.delete", "t-1", json!({}), Vec::new()))
            .is_ok());
        assert!(adapter
            .validate(&op("album.delete", "album:u-1", json!({}), vec![cover_ref(&sha)]))
            .is_ok());
    }

    // ========================================================================
    // 真实副本测试（ignored，需要环境变量指定真实 DB 副本）
    // ========================================================================

    /// 真实主库副本（桌面 + 安卓）双端对账：收敛到同一套 `album:<uid>` / 曲目字段。
    ///
    /// 运行：`WENMAN_AUDIO_BRIDGE_TEST_DESKTOP=...desktop-after-real5.db`
    ///       `WENMAN_AUDIO_BRIDGE_TEST_ANDROID=...android-after-real5.db`
    ///       `cargo test --lib sync_v5_audio::tests::real_library_copies_dry_run -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_library_copies_dry_run() {
        let desktop = std::env::var("WENMAN_AUDIO_BRIDGE_TEST_DESKTOP")
            .expect("WENMAN_AUDIO_BRIDGE_TEST_DESKTOP");
        let android = std::env::var("WENMAN_AUDIO_BRIDGE_TEST_ANDROID")
            .expect("WENMAN_AUDIO_BRIDGE_TEST_ANDROID");
        let root = std::env::temp_dir().join(format!(
            "wenman-v5-audio-copy-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let dir_a = root.join("desktop");
        let dir_b = root.join("android");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let src = format!("{desktop}{suffix}");
            if std::path::Path::new(&src).is_file() {
                std::fs::copy(&src, dir_a.join(format!("wenman.db{suffix}"))).unwrap();
            }
            let src = format!("{android}{suffix}");
            if std::path::Path::new(&src).is_file() {
                std::fs::copy(&src, dir_b.join(format!("wenman.db{suffix}"))).unwrap();
            }
        }
        let db_a = dir_a.join("wenman.db");
        let db_b = dir_b.join("wenman.db");
        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "desktop");
        let mut b = make_engine(&transport, "phone");

        let r1 = bridge_audio(&mut a, &db_a).unwrap();
        eprintln!("r1 desktop seed: {r1:?}");
        assert!(!r1.skipped, "err={:?}", r1.error);
        assert!(r1.cover_uploads > 0, "真实库封面应上传为资源");
        assert!(r1.migrated_legacy_covers > 0, "真实库副本封面应来自旧 cover_thumb 迁移");
        assert!(
            r1.migrated_legacy_covers <= r1.local_album_upserts,
            "迁移封面数不能超过专辑数"
        );
        assert_eq!(r1.cover_deferred, 0);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let r2 = bridge_audio(&mut b, &db_b).unwrap();
        eprintln!("r2 android merge: {r2:?}");
        assert!(!r2.skipped, "err={:?}", r2.error);
        assert_eq!(r2.cover_deferred, 0, "封面资源应可下载/复用");
        b.tick(now_ms()).unwrap();
        a.tick(now_ms()).unwrap();
        let r3 = bridge_audio(&mut a, &db_a).unwrap();
        eprintln!("r3 desktop merge: {r3:?}");
        assert!(!r3.skipped, "err={:?}", r3.error);
        let conn_a = store::open_db(&db_a).unwrap();
        let state_a = a.export_domain_state("audio").unwrap();
        let engine_after_r3 = parse_engine_state(&conn_a, &state_a).unwrap();
        eprintln!(
            "engine A tracks={} albums={} tombstones={}",
            engine_after_r3.tracks.len(),
            engine_after_r3.albums.len(),
            engine_after_r3.tombstones.len()
        );
        assert!(engine_after_r3.old_album_entity_keys.is_empty());
        assert!(engine_after_r3.track_wire_legacy.is_empty());
        drop(conn_a);
        a.tick(now_ms()).unwrap();
        b.tick(now_ms()).unwrap();
        let r4 = bridge_audio(&mut b, &db_b).unwrap();
        eprintln!("r4 android settle: {r4:?}");
        assert!(!r4.skipped, "err={:?}", r4.error);

        let main_a = read_main_audio(&db_a).unwrap().state;
        let main_b = read_main_audio(&db_b).unwrap().state;
        let keys_a: BTreeSet<&String> = main_a.tracks.keys().collect();
        let keys_b: BTreeSet<&String> = main_b.tracks.keys().collect();
        assert_eq!(keys_a, keys_b);
        for (uid, track) in &main_a.tracks {
            let other = main_b.tracks.get(uid).expect("android track missing");
            assert_eq!(
                track_hash(track),
                track_hash(other),
                "track fields differ after bridge: {uid}"
            );
        }
        assert_eq!(main_a.albums.len(), main_b.albums.len());
        let mut covered = 0usize;
        for (key, album) in &main_a.albums {
            assert!(
                store::is_audio_album_uid_key(key),
                "v5.1 专辑 key 必须是 album:<uuid>：{key}"
            );
            let other = main_b.albums.get(key).expect("android album missing");
            assert_eq!(
                album_hash(album),
                album_hash(other),
                "album fields differ after bridge: {key}"
            );
            if let Some(cover) = &album.local_cover {
                covered += 1;
                let rel = cover_path_of(&db_a, &album.album_uid).expect("A 有封面应有 cover_path");
                let bytes = std::fs::read(dir_a.join(&rel)).expect("A 封面文件应存在");
                assert_eq!(sha256_hex(&bytes), cover.content_hash);
                let bytes_b = local_cover_bytes(&db_b, &album.album_uid).expect("B 封面文件应存在");
                assert_eq!(
                    sha256_hex(&bytes_b),
                    cover.content_hash,
                    "两端封面内容应一致：{key}"
                );
            }
        }
        eprintln!("real copies: albums_with_cover={covered}");
        assert!(covered > 0, "真实库应迁移出封面文件");
        for db in [&db_a, &db_b] {
            let conn = store::open_db(db).unwrap();
            let missing: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM audio_works
                     WHERE deleted_at IS NULL AND (album_uid IS NULL OR TRIM(album_uid) = '')",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(missing, 0, "所有活跃作品都必须有 album_uid：{}", db.display());
            let mapped: i64 = conn
                .query_row("SELECT COUNT(*) FROM audio_album_ids", [], |row| row.get(0))
                .unwrap();
            let works: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM audio_works WHERE deleted_at IS NULL",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            eprintln!("{}: active_works={works} legacy_mappings={mapped}", db.display());
            assert!(mapped > 0);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// 真实主库副本快照 bootstrap：新设备从 schema 2 快照恢复到同一套 `album:<uid>`。
    ///
    /// 运行：`WENMAN_AUDIO_BRIDGE_TEST_DESKTOP=...desktop-after-real5.db`
    ///       `cargo test --lib sync_v5_audio::tests::real_library_snapshot_bootstrap -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_library_snapshot_bootstrap() {
        let desktop = std::env::var("WENMAN_AUDIO_BRIDGE_TEST_DESKTOP")
            .expect("WENMAN_AUDIO_BRIDGE_TEST_DESKTOP");
        let root = std::env::temp_dir().join(format!(
            "wenman-v5-audio-snapshot-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let dir_a = root.join("source");
        let dir_c = root.join("new-device");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_c).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let src = format!("{desktop}{suffix}");
            if std::path::Path::new(&src).is_file() {
                std::fs::copy(&src, dir_a.join(format!("wenman.db{suffix}"))).unwrap();
            }
        }
        let db_a = dir_a.join("wenman.db");
        let db_c = dir_c.join("wenman.db");
        let _ = store::open_db(&db_c).unwrap();

        let transport = MemoryTransport::new();
        let mut a = make_engine(&transport, "source");
        a.set_snapshot_chunk_size(32 * 1024);
        let seed = bridge_audio(&mut a, &db_a).unwrap();
        eprintln!("snapshot seed: {seed:?}");
        assert!(!seed.skipped, "err={:?}", seed.error);
        a.tick(now_ms()).unwrap();
        let manifest = a.publish_manifest(now_ms()).unwrap();
        eprintln!(
            "published manifest gen={} audio_chunks={} schema={:?}",
            manifest.gen,
            manifest
                .domains
                .get("audio")
                .map(|domain| domain.snapshot.chunks)
                .unwrap_or(0),
            manifest.domains.get("audio").map(|domain| domain.schema)
        );
        assert_eq!(
            manifest.domains.get("audio").map(|domain| domain.schema),
            Some(2),
            "audio 域 manifest 应为 schema 2"
        );

        let mut c = SyncEngine::open_in_memory(transport, "new-device", "test").unwrap();
        c.register_domain(Box::new(AudioDomainAdapter)).unwrap();
        c.set_snapshot_chunk_size(32 * 1024);
        let onboard = c.onboard(now_ms()).unwrap();
        eprintln!("new device onboard bootstrap_gen={:?}", onboard.bootstrap_gen);
        assert_eq!(onboard.bootstrap_gen, Some(manifest.gen));
        let applied = bridge_audio(&mut c, &db_c).unwrap();
        eprintln!("new device applied real audio: {applied:?}");
        assert!(!applied.skipped, "err={:?}", applied.error);
        assert!(applied.remote_track_upserts > 0);
        assert!(applied.remote_album_upserts > 0);
        assert!(applied.cover_downloads > 0, "新设备应按资源引用下载封面");
        assert_eq!(applied.cover_deferred, 0);

        let main_a = read_main_audio(&db_a).unwrap().state;
        let main_c = read_main_audio(&db_c).unwrap().state;
        assert_eq!(
            main_a.tracks.keys().collect::<BTreeSet<_>>(),
            main_c.tracks.keys().collect::<BTreeSet<_>>()
        );
        assert_eq!(
            main_a.albums.keys().collect::<BTreeSet<_>>(),
            main_c.albums.keys().collect::<BTreeSet<_>>()
        );
        for (uid, track) in &main_a.tracks {
            assert_eq!(
                track_hash(track),
                track_hash(&main_c.tracks.get(uid).unwrap())
            );
        }
        for (key, album) in &main_a.albums {
            assert!(store::is_audio_album_uid_key(key));
            assert_eq!(
                album_hash(album),
                album_hash(&main_c.albums.get(key).unwrap())
            );
        }
        let mut snapshot_covers = 0usize;
        for album in main_c.albums.values() {
            if let Some(cover) = &album.local_cover {
                snapshot_covers += 1;
                let rel = cover_path_of(&db_c, &album.album_uid).expect("C 应有 cover_path");
                let bytes = std::fs::read(dir_c.join(&rel)).expect("C 封面文件应存在");
                assert_eq!(sha256_hex(&bytes), cover.content_hash);
            }
        }
        eprintln!("snapshot covers restored: {snapshot_covers}");
        assert!(snapshot_covers > 0, "快照应恢复出封面文件");
        assert!(
            cover_resource_rows(&db_c) > 0,
            "C 的封面资源缓存应非空"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// 真实旧 engine 库（v5 旧 key 专辑实体 + 旧字段曲目 + 旧 key 墓碑 + 旧格式基线）迁移。
    ///
    /// 运行：`WENMAN_AUDIO_BRIDGE_TEST_ENGINE_DB=...wenman-sync-v5.db`
    ///       `WENMAN_AUDIO_BRIDGE_TEST_MAIN_DB=...wenman.db`
    ///       `cargo test --lib sync_v5_audio::tests::real_engine_legacy_migration -- --ignored --nocapture`
    ///
    /// 校验：旧实体全部迁移为新 key/新字段；旧 key 全部退役为墓碑；第二轮零操作；不误删活跃专辑。
    #[test]
    #[ignore]
    fn real_engine_legacy_migration() {
        let engine_src = std::env::var("WENMAN_AUDIO_BRIDGE_TEST_ENGINE_DB")
            .expect("WENMAN_AUDIO_BRIDGE_TEST_ENGINE_DB");
        let main_src =
            std::env::var("WENMAN_AUDIO_BRIDGE_TEST_MAIN_DB").expect("WENMAN_AUDIO_BRIDGE_TEST_MAIN_DB");
        let root = std::env::temp_dir().join(format!(
            "wenman-v5-audio-engine-migrate-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let dir = root.join("copy");
        std::fs::create_dir_all(&dir).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let src = format!("{engine_src}{suffix}");
            if std::path::Path::new(&src).is_file() {
                std::fs::copy(&src, dir.join(format!("engine.db{suffix}"))).unwrap();
            }
            let src = format!("{main_src}{suffix}");
            if std::path::Path::new(&src).is_file() {
                std::fs::copy(&src, dir.join(format!("wenman.db{suffix}"))).unwrap();
            }
        }
        let engine_path = dir.join("engine.db");
        let main_path = dir.join("wenman.db");

        // 迁移前：统计旧 engine 的旧 key 专辑实体、旧曲目实体，以及被旧曲目引用到的旧专辑。
        let (old_album_keys_before, referenced_album_keys_before, old_track_count): (
            BTreeSet<String>,
            BTreeSet<String>,
            usize,
        ) = {
            let conn = Connection::open(&engine_path).unwrap();
            let mut statement = conn
                .prepare("SELECT key, data FROM domain_entities WHERE domain = 'audio'")
                .unwrap();
            let rows = statement
                .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
                .unwrap();
            let mut album_keys = BTreeSet::new();
            let mut track_album_keys = BTreeSet::new();
            let mut track_count = 0usize;
            for row in rows {
                let (key, data) = row.unwrap();
                let Ok(data) = serde_json::from_str::<Value>(&data) else {
                    continue;
                };
                match data.get("kind").and_then(Value::as_str) {
                    Some("album") => {
                        if !store::is_audio_album_uid_key(&key) {
                            album_keys.insert(key);
                        }
                    }
                    Some("track") => {
                        track_count += 1;
                        if let Some(album_key) = data
                            .get("album_key")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                        {
                            track_album_keys.insert(album_key);
                        }
                    }
                    _ => {}
                }
            }
            let referenced = album_keys
                .iter()
                .filter(|key| track_album_keys.contains(*key))
                .cloned()
                .collect();
            (album_keys, referenced, track_count)
        };
        eprintln!(
            "old engine: legacy album entities={} (referenced by tracks={}) track entities={}",
            old_album_keys_before.len(),
            referenced_album_keys_before.len(),
            old_track_count
        );
        assert!(!old_album_keys_before.is_empty(), "真实旧 engine 应有旧 key 专辑实体");
        assert!(old_track_count > 0, "真实旧 engine 应有旧字段曲目实体");

        let conn = Connection::open(&engine_path).unwrap();
        let mut engine = SyncEngine::new(MemoryTransport::new(), conn, "desktop", "windows").unwrap();
        engine.register_domain(Box::new(AudioDomainAdapter)).unwrap();
        let report = bridge_audio(&mut engine, &main_path).unwrap();
        eprintln!("real legacy engine migration: {report:?}");
        assert!(!report.skipped, "err={:?}", report.error);
        assert_eq!(report.conflicts, 0, "迁移轮不应产生冲突：{report:?}");
        assert_eq!(
            report.local_track_upserts, old_track_count,
            "所有旧字段曲目都应重写为 v5.1 字段"
        );
        assert_eq!(report.migrated_legacy_tracks, old_track_count);
        assert_eq!(
            report.local_album_upserts,
            referenced_album_keys_before.len(),
            "有曲目引用的旧 key 专辑实体迁到新 key"
        );
        assert_eq!(
            report.migrated_legacy_albums,
            referenced_album_keys_before.len()
        );
        assert_eq!(
            report.local_legacy_album_key_retires,
            old_album_keys_before.len(),
            "所有旧 key 实体都退役为墓碑（含没有曲目引用的空作品旧 key：只退役、不建新实体）"
        );
        assert_eq!(report.local_album_deletes, 0, "迁移不能删活跃专辑（软删作品继承）");
        assert_eq!(report.local_track_deletes, 0, "迁移不能删活跃曲目");
        // 真实旧封面只有旧 cover_thumb 字段（副本目录没有 audio_covers 原图文件）：
        // 有封面的专辑应解码上传成 cover 资源，fields 之后不再带 cover_thumb。
        assert!(report.migrated_legacy_covers > 0);
        assert!(report.cover_uploads > 0, "旧 cover_thumb 应迁成 cover 资源");
        assert_eq!(report.cover_downloads, 0);
        assert_eq!(report.cover_deferred, 0);
        // 真实旧库里可能有少量远端字段更新（例如浮点 duration 精度差），迁移轮会先应用；
        // 关键是不能有远端删除、也不能把专辑内容丢掉。
        assert_eq!(report.remote_album_upserts, 0);
        assert_eq!(report.remote_album_deletes, 0);
        assert_eq!(report.remote_track_deletes, 0);
        assert_eq!(
            report.baseline_rows,
            report.local_track_upserts + report.local_album_upserts,
            "基线应覆盖全部新 key 专辑 + 曲目"
        );

        // engine：旧实体全部迁移/退役；新 key 实体齐全；曲目带 album_uid。
        let main_conn = store::open_db(&main_path).unwrap();
        let state = engine.export_domain_state("audio").unwrap();
        let parsed = parse_engine_state(&main_conn, &state).unwrap();
        assert!(
            parsed.old_album_entity_keys.is_empty(),
            "迁移后不应残留旧 key 实体：{:?}",
            parsed.old_album_entity_keys
        );
        assert!(
            parsed.track_wire_legacy.is_empty(),
            "迁移后不应残留旧格式曲目：{:?}",
            parsed.track_wire_legacy
        );
        for key in parsed.albums.keys() {
            assert!(
                store::is_audio_album_uid_key(key),
                "专辑实体 key 必须是 album:<uuid>：{key}"
            );
        }
        // 迁移后的专辑：fields 显式写 cover_sha256、不再有 cover_thumb/cover_full；
        // 有封面 = 带一致 sha 的 role=cover 资源；无封面 = 资源为空。
        let mut albums_with_cover = 0usize;
        for key in parsed.albums.keys() {
            let data = audio_entity(&engine, key).unwrap();
            assert!(
                data.get("cover_thumb").is_none(),
                "迁移后 fields 不应再带 cover_thumb：{data}"
            );
            assert!(data.get("cover_full").is_none());
            assert!(
                data.get("cover_sha256").is_some(),
                "专辑 fields 必须显式写 cover_sha256（无封面为 null）：{data}"
            );
            match data["cover_sha256"].as_str() {
                Some(sha) => {
                    albums_with_cover += 1;
                    let res = album_cover_resource(&engine, key)
                        .unwrap_or_else(|| panic!("cover_sha256={sha} 但缺少 cover 资源：{data}"));
                    assert_eq!(res.sha256.as_deref(), Some(sha));
                    assert!(res.message_id > 0);
                    assert!(res.size > 0);
                }
                None => {
                    assert!(
                        album_cover_resource(&engine, key).is_none(),
                        "cover_sha256=null 时不应带 cover 资源：{data}"
                    );
                }
            }
        }
        eprintln!("migrated albums with cover resources: {albums_with_cover}");
        assert!(albums_with_cover > 0, "真实旧库应迁移出 cover 资源");
        assert_eq!(
            report.migrated_legacy_covers, albums_with_cover,
            "有封面的迁移专辑应全部来自旧 cover_thumb 解码"
        );
        assert!(report.cover_uploads <= albums_with_cover);
        assert_eq!(
            parsed.albums.len(),
            referenced_album_keys_before.len(),
            "只应为有曲目引用的专辑创建新 key 实体（空作品旧 key 只退役）"
        );
        for (uid, track) in &parsed.tracks {
            assert!(!track.album_uid.is_empty(), "曲目 {uid} 缺 album_uid");
            assert_eq!(track.album_key(), format!("album:{}", track.album_uid));
        }
        let tombstones = album_tombstones(&engine);
        for old_key in &old_album_keys_before {
            assert!(
                tombstones.contains(old_key),
                "旧 key 实体 {old_key} 应退役为墓碑"
            );
            assert!(audio_entity(&engine, old_key).is_none());
        }
        // 主库：所有活跃作品都有 uid；旧 key 映射表非空。
        let missing_uid: i64 = main_conn
            .query_row(
                "SELECT COUNT(*) FROM audio_works
                 WHERE deleted_at IS NULL AND (album_uid IS NULL OR TRIM(album_uid) = '')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(missing_uid, 0);
        let mappings: i64 = main_conn
            .query_row("SELECT COUNT(*) FROM audio_album_ids", [], |row| row.get(0))
            .unwrap();
        assert!(mappings > 0, "旧 key 映射表应有记录");
        let cover_mappings: i64 = main_conn
            .query_row(
                "SELECT COUNT(*) FROM sync_v5_audio_album_cover",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            cover_mappings as usize, albums_with_cover,
            "album_uid -> ResourceRef 映射应覆盖所有带封面的专辑"
        );
        drop(main_conn);
        // 主库：迁出封面的专辑应落内容寻址本地文件 + cover_path，且字节 sha 与字段一致。
        let main_state = read_main_audio(&main_path).unwrap().state;
        let mut main_covers = 0usize;
        for album in main_state.albums.values() {
            if let Some(cover) = &album.local_cover {
                main_covers += 1;
                let rel = cover_path_of(&main_path, &album.album_uid)
                    .unwrap_or_else(|| panic!("主库专辑 {} 缺 cover_path", album.key));
                let abs = if std::path::Path::new(&rel).is_absolute() {
                    std::path::PathBuf::from(&rel)
                } else {
                    dir.join(&rel)
                };
                let bytes = std::fs::read(&abs).expect("迁移后的封面文件应存在");
                assert_eq!(sha256_hex(&bytes), cover.content_hash);
                assert!(
                    rel.starts_with(AUDIO_COVER_SHA_DIR),
                    "旧 thumb 迁移应写内容寻址文件：{rel}"
                );
            }
        }
        eprintln!("main works with local cover files: {main_covers}");
        assert!(main_covers > 0, "主库应迁出封面文件");

        // 第二轮：迁移已收敛，不应再有本地/远端 upsert/delete/冲突。
        let second = bridge_audio(&mut engine, &main_path).unwrap();
        eprintln!("real legacy engine second round: {second:?}");
        assert!(!second.skipped, "err={:?}", second.error);
        assert_eq!(second.local_track_upserts, 0, "第二轮不应重复提交曲目");
        assert_eq!(second.local_album_upserts, 0, "第二轮不应重复提交专辑");
        assert_eq!(second.local_album_deletes, 0);
        assert_eq!(second.local_track_deletes, 0);
        assert_eq!(second.local_legacy_album_key_retires, 0);
        assert_eq!(second.remote_track_upserts, 0);
        assert_eq!(second.remote_album_upserts, 0);
        assert_eq!(second.remote_track_deletes, 0);
        assert_eq!(second.remote_album_deletes, 0);
        assert_eq!(second.conflicts, 0);
        assert_eq!(second.cover_uploads, 0, "第二轮不应重复上传封面");
        assert_eq!(second.cover_downloads, 0);
        assert_eq!(second.cover_deferred, 0);
        assert_eq!(second.migrated_legacy_covers, 0);
        assert_eq!(second.baseline_rows, report.baseline_rows);

        let _ = std::fs::remove_dir_all(root);
    }
}
