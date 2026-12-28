//! Telegram 登录与频道检查的最小平台无关实现（Phase 0B-2）。
//!
//! 范围刻意限制在：
//! - API ID / Hash + 代理初始化；
//! - 扫码登录、手机号验证码登录、2FA 密码登录；
//! - 读取会话列表（仅标题/ID/用户名，不读消息、不下载媒体）做频道检查；
//! - 检查 `t.me/<username>`、`t.me/c/<id>` 链接与文漫内置频道。
//!
//! 不做同步、不做消息读取、不自动加入频道、不创建频道。API Hash、验证码和 2FA 密码
//! 不写日志、不持久化到本 crate；会话 JSON 由调用方放在 App 沙盒路径内。

use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering},
        Arc, Mutex as StdMutex, OnceLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::Engine as _;
use grammers_client::{
    client::{LoginToken, PasswordToken},
    media::Media,
    message::InputMessage,
    peer::Peer,
    Client, SignInError,
};
use grammers_mtsender::{ConnectionParams, SenderPool, SenderPoolHandle};
use grammers_session::{
    types::{PeerAuth, PeerId, PeerRef},
    Session as _,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::{proxy, session::FileSession};

const NETWORK_TIMEOUT: Duration = Duration::from_secs(45);
const AUTH_TIMEOUT: Duration = Duration::from_secs(35);
const SESSION_FILE: &str = "telegram.session.json";
const APP_STATE_FILE: &str = "app_state.json";
const REMOTE_INDEX_FILE: &str = "remote_library_index.json";
const REMOTE_PAGE_CACHE_DIR: &str = "remote_pages";
const DOWNLOAD_INDEX_FILE: &str = "downloads.json";
const AI_SYNC_MARKER: &str = "WENMAN-AISYNC";
const AI_SYNC_SCAN_LIMIT: usize = 5000;
const VIDEO_REMOTE_SCAN_LIMIT: usize = 5000;

/// 文漫桌面/Android 端已经使用的频道种类。
///
/// 本阶段只检查这些标题在当前账号会话里是否存在，不创建、不写入、不读消息。
const MANAGED_CHANNELS: [(&str, &str); 12] = [
    ("manga", "文漫·漫画"),
    ("novel", "文漫·小说"),
    ("metadata", "文漫·元数据"),
    ("cover", "文漫·封面"),
    ("ai_project", "文漫·AI 创作"),
    ("music", "文漫·音乐"),
    ("podcast", "文漫·播客"),
    ("video", "文漫·视频"),
    ("intake", "文漫·收件箱"),
    ("device", "文漫·设备"),
    ("video_meta", "文漫·视频信息"),
    ("sync", "文漫·同步"),
];

/// 应用重启后仍需保留的本地状态。它只保存频道引用和同步摘要，不保存 API Hash、
/// 验证码或 2FA 密码；Telegram session 由独立的 `telegram.session.json` 负责。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct StoredAppState {
    #[serde(default)]
    schema: u32,
    #[serde(default)]
    owner_user_id: Option<i64>,
    #[serde(default)]
    user_name: Option<String>,
    #[serde(default)]
    user_username: Option<String>,
    #[serde(default)]
    logged_in: bool,
    #[serde(default)]
    channel_mode: Option<String>,
    #[serde(default)]
    channels: Vec<StoredChannel>,
    #[serde(default)]
    sync: Option<StoredSync>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredChannel {
    key: String,
    title: String,
    bare_id: i64,
    access_hash: i64,
    #[serde(default)]
    username: Option<String>,
    link: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct StoredSync {
    found: bool,
    works: usize,
    chapters: usize,
    generated_at: u64,
    fetched_at: u64,
    #[serde(default)]
    metadata_message_id: Option<i32>,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct WorkView {
    work_id: String,
    title: String,
    author: Option<String>,
    work_type: String,
    nsfw: bool,
    chapter_count: i64,
    volume_count: i64,
    chapter_mode: bool,
    cover_message_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
struct WorkChapterView {
    chapter_no: f64,
    title: Option<String>,
    volume_no: Option<i64>,
    channel_id: i64,
    message_id: i32,
    page_count: i64,
    size: u64,
    cover_message_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
struct WorkVolumeView {
    volume_no: i64,
    title: Option<String>,
    channel_id: i64,
    message_id: i32,
    page_count: i64,
    size: u64,
    cover_message_id: Option<i64>,
    cover_url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct WorkDetailView {
    work_id: String,
    title: String,
    author: Option<String>,
    description: Option<String>,
    work_type: String,
    nsfw: bool,
    genres: Vec<String>,
    year: Option<i64>,
    chapter_count: i64,
    volume_count: i64,
    chapter_mode: bool,
    cover_message_id: Option<i64>,
    chapters: Vec<WorkChapterView>,
    volumes: Vec<WorkVolumeView>,
}

#[derive(Debug, Clone, Serialize)]
struct AudioTrackView {
    uid: Option<String>,
    song_key: Option<String>,
    source_preferred: bool,
    format: Option<String>,
    track_id: String,
    file_name: String,
    title: String,
    artist: Option<String>,
    disc_no: Option<i64>,
    track_no: Option<i64>,
    duration_secs: f64,
    remote_channel_id: Option<i64>,
    remote_message_id: Option<i64>,
    file_size: u64,
    bitrate_kbps: Option<i64>,
    sample_rate: Option<i64>,
    bit_depth: Option<i64>,
    channels: Option<i64>,
    track_index: usize,
    album_id: String,
    album_title: String,
    content_kind: String,
    album_artist: Option<String>,
    year: Option<i64>,
    genre: Option<String>,
    ambient_color: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct AudioAlbumSummary {
    album_id: String,
    title: String,
    content_kind: String,
    album_artist: Option<String>,
    year: Option<i64>,
    genre: Option<String>,
    ambient_color: Option<String>,
    cover_thumb: Option<String>,
    track_count: usize,
    total_duration_secs: f64,
}

#[derive(Debug, Clone, Serialize)]
struct AudioAlbumDetail {
    #[serde(flatten)]
    summary: AudioAlbumSummary,
    tracks: Vec<AudioTrackView>,
}

#[derive(Debug, Clone, Deserialize)]
struct SyncPointerMetaLite {
    message_id: i32,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    works: usize,
    #[serde(default)]
    chapters: usize,
    #[serde(default)]
    audio_covers_message_id: Option<i32>,
    #[serde(default)]
    audio_covers_sha256: Option<String>,
    #[serde(default)]
    audio_covers_size: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
struct SyncPointerLite {
    #[serde(default)]
    generated_at: u64,
    metadata: SyncPointerMetaLite,
}

#[derive(Debug, Clone, Serialize)]
struct ChannelView {
    key: String,
    title: String,
    bare_id: i64,
    username: Option<String>,
    link: String,
    found: bool,
}

fn app_state_path(data_dir: &Path) -> PathBuf {
    data_dir.join(APP_STATE_FILE)
}

fn load_app_state(data_dir: &Path) -> StoredAppState {
    std::fs::read(app_state_path(data_dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_app_state(data_dir: &Path, app: &StoredAppState) -> Result<(), String> {
    let path = app_state_path(data_dir);
    let tmp = data_dir.join("app_state.json.tmp");
    let bytes = serde_json::to_vec_pretty(app)
        .map_err(|error| format!("序列化本地应用状态失败：{error}"))?;
    std::fs::write(&tmp, &bytes)
        .map_err(|error| format!("写入本地应用状态临时文件失败：{error}"))?;
    if std::fs::rename(&tmp, &path).is_err() {
        std::fs::copy(&tmp, &path).map_err(|error| format!("保存本地应用状态失败：{error}"))?;
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(())
}

fn channel_view(record: &StoredChannel, found: bool) -> ChannelView {
    ChannelView {
        key: record.key.clone(),
        title: record.title.clone(),
        bare_id: record.bare_id,
        username: record.username.clone(),
        link: record.link.clone(),
        found,
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn mark_logged_out(data_dir: &Path) {
    let mut app = load_app_state(data_dir);
    app.logged_in = false;
    app.user_name = None;
    app.user_username = None;
    app.channel_mode = None;
    app.channels.clear();
    app.sync = None;
    let _ = save_app_state(data_dir, &app);
}

fn stored_peer_ref(record: &StoredChannel) -> Result<PeerRef, String> {
    let id = PeerId::channel(record.bare_id)
        .ok_or_else(|| format!("频道 id 无效：{}", record.bare_id))?;
    Ok(PeerRef {
        id,
        auth: PeerAuth::from_hash(record.access_hash),
    })
}

fn fnv_hash(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[derive(Debug, Clone)]
struct EngineConfig {
    api_id: i32,
    api_hash: String,
    proxy_url: Option<String>,
    data_dir: PathBuf,
}

struct TelegramState {
    config: EngineConfig,
    client: Client,
    session: Arc<FileSession>,
    handle: SenderPoolHandle,
    login_token: StdMutex<Option<LoginToken>>,
    password_token: StdMutex<Option<PasswordToken>>,
    remote_zip_cache: tokio::sync::Mutex<HashMap<String, Arc<RemoteZipCacheEntry>>>,
}

static TELEGRAM_STATE: OnceLock<StdMutex<Option<Arc<TelegramState>>>> = OnceLock::new();
static TELEGRAM_OP_LOCK: StdMutex<()> = StdMutex::new(());
static VIDEO_HTTP_HANDLE: OnceLock<StdMutex<Option<tokio::task::JoinHandle<()>>>> = OnceLock::new();
static VIDEO_HTTP_PREFETCH_HANDLE: OnceLock<StdMutex<Option<tokio::task::JoinHandle<()>>>> =
    OnceLock::new();
static AUDIO_HTTP_HANDLE: OnceLock<StdMutex<Option<tokio::task::JoinHandle<()>>>> = OnceLock::new();
static AUDIO_HTTP_CACHE_KEY: OnceLock<StdMutex<Option<(i64, i32)>>> = OnceLock::new();
static AUDIO_STREAM_GENERATION: AtomicU64 = AtomicU64::new(0);
static VIDEO_HTTP_ACTIVE_STATS: OnceLock<StdMutex<Option<Arc<VideoHttpStats>>>> = OnceLock::new();
static VIDEO_HTTP_NETWORK_BYTES: AtomicU64 = AtomicU64::new(0);
static AUDIO_HTTP_PREFETCH: OnceLock<StdMutex<Vec<AudioPrefetchedStream>>> = OnceLock::new();
/// 前台正在等漫画页的请求数。远端页预取每取完一页就检查它，有人等就收手。
static READING_FOREGROUND: AtomicUsize = AtomicUsize::new(0);

struct AudioPrefetchedStream {
    key: (i64, i32),
    url: String,
    size: u64,
    content_type: String,
    handle: tokio::task::JoinHandle<()>,
}

struct ReadingForegroundGuard;

impl ReadingForegroundGuard {
    fn enter() -> Self {
        READING_FOREGROUND.fetch_add(1, AtomicOrdering::SeqCst);
        Self
    }
}

impl Drop for ReadingForegroundGuard {
    fn drop(&mut self) {
        READING_FOREGROUND.fetch_sub(1, AtomicOrdering::SeqCst);
    }
}

fn state_slot() -> &'static StdMutex<Option<Arc<TelegramState>>> {
    TELEGRAM_STATE.get_or_init(|| StdMutex::new(None))
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("wenman-telegram")
            .enable_all()
            .build()
            .expect("初始化 Telegram runtime 失败")
    })
}

fn lock_ops() -> std::sync::MutexGuard<'static, ()> {
    TELEGRAM_OP_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn take_state() -> Option<Arc<TelegramState>> {
    state_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
}

fn current_state() -> Result<Arc<TelegramState>, String> {
    state_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .ok_or_else(|| "Telegram 尚未配置：请先填写 API ID、API Hash 并点击连接。".to_string())
}

/// v5 同步服务需要与当前登录态复用同一个 grammers Client；会话生命周期
/// 仍由本模块管理，v5 只持有 Client clone。
pub(crate) fn v5_client_and_data_dir() -> Result<(Client, PathBuf), String> {
    let state = current_state()?;
    Ok((state.client.clone(), state.config.data_dir.clone()))
}

#[derive(Debug, Clone, Serialize, Default)]
struct LoginState {
    stage: String,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    qr_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    password_hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_username: Option<String>,
}

impl LoginState {
    fn plain(stage: &str, message: impl Into<String>) -> Self {
        Self {
            stage: stage.to_string(),
            message: message.into(),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct ChannelCheckResult {
    input: String,
    kind: String,
    resolved: bool,
    joined: bool,
    accessible: bool,
    title: Option<String>,
    channel_id: Option<i64>,
    username: Option<String>,
    link: Option<String>,
    message: String,
}

#[derive(Debug, Clone, Serialize)]
struct ManagedChannelStatus {
    key: String,
    title: String,
    found: bool,
    channel_id: Option<i64>,
    username: Option<String>,
    link: Option<String>,
    message: String,
}

#[derive(Debug, Clone, Deserialize)]
struct ConfigureRequest {
    api_id: i32,
    api_hash: String,
    #[serde(default)]
    proxy_url: Option<String>,
    data_dir: String,
}

fn parse_config(request: &Value) -> Result<EngineConfig, String> {
    let parsed: ConfigureRequest = serde_json::from_value(request.clone())
        .map_err(|error| format!("Telegram 配置参数无效：{error}"))?;
    if parsed.api_id <= 0 {
        return Err("API ID 必须是 my.telegram.org 提供的正整数。".to_string());
    }
    let raw_hash = parsed.api_hash.trim();
    if raw_hash.is_empty() {
        return Err("API Hash 不能为空。".to_string());
    }
    let data_dir = parsed.data_dir.trim();
    if data_dir.is_empty() {
        return Err("数据目录不能为空。".to_string());
    }
    let proxy_url = normalize_proxy(parsed.proxy_url.as_deref())?;
    Ok(EngineConfig {
        api_id: parsed.api_id,
        api_hash: raw_hash.to_string(),
        proxy_url,
        data_dir: PathBuf::from(data_dir),
    })
}

fn normalize_proxy(value: Option<&str>) -> Result<Option<String>, String> {
    let value = value.unwrap_or("").trim();
    if value.is_empty() {
        return Ok(None);
    }
    if value.starts_with("https://") {
        return Err("暂不支持 https:// 代理；请使用 http://、socks5:// 或 socks5h://".to_string());
    }
    if value.starts_with("http://") {
        return Ok(Some(value.to_string()));
    }
    if let Some(rest) = value.strip_prefix("socks5://") {
        if rest.trim().is_empty() {
            return Err("代理地址缺少主机和端口。".to_string());
        }
        return Ok(Some(format!("socks5://{rest}")));
    }
    if let Some(rest) = value.strip_prefix("socks5h://") {
        if rest.trim().is_empty() {
            return Err("代理地址缺少主机和端口。".to_string());
        }
        return Ok(Some(format!("socks5://{rest}")));
    }
    if value.contains("://") {
        return Err("不支持的代理协议；请使用 http://、socks5:// 或 socks5h://".to_string());
    }
    if value.contains(':') {
        return Ok(Some(format!("socks5://{value}")));
    }
    Err("代理地址缺少端口。".to_string())
}

fn internal_link(bare_id: i64) -> String {
    format!("https://t.me/c/{bare_id}/1")
}

fn public_link(username: &str) -> String {
    format!("https://t.me/{username}")
}

async fn with_timeout<T, E, F>(label: &str, timeout: Duration, future: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, E>>,
    E: std::fmt::Display,
{
    match tokio::time::timeout(timeout, future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(format!("{label}：{error}")),
        Err(_) => Err(format!(
            "{label}超时（{} 秒），请检查网络或代理设置。",
            timeout.as_secs()
        )),
    }
}

async fn with_net<T, E, F>(label: &str, future: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, E>>,
    E: std::fmt::Display,
{
    with_timeout(label, NETWORK_TIMEOUT, future).await
}

async fn is_authorized(state: &TelegramState) -> Result<bool, String> {
    with_timeout(
        "检查 Telegram 登录状态",
        AUTH_TIMEOUT,
        state.client.is_authorized(),
    )
    .await
}

async fn build_state(config: EngineConfig) -> Result<Arc<TelegramState>, String> {
    std::fs::create_dir_all(&config.data_dir).map_err(|error| {
        format!(
            "创建 Telegram 数据目录失败（{}）：{error}",
            config.data_dir.display()
        )
    })?;

    let effective_proxy = match config.proxy_url.as_deref() {
        Some(proxy_url) if proxy_url.starts_with("http://") => Some(format!(
            "socks5://127.0.0.1:{}",
            proxy::ensure_http_proxy_bridge(proxy_url).await?
        )),
        other => other.map(str::to_string),
    };

    let session_path = config.data_dir.join(SESSION_FILE);
    let session = Arc::new(
        FileSession::open(&session_path)
            .map_err(|error| format!("打开 Telegram session 失败：{error}"))?,
    );
    let mut params = ConnectionParams::default();
    params.device_model = "Wenman iOS".to_string();
    params.system_version = "iOS".to_string();
    params.app_version = env!("CARGO_PKG_VERSION").to_string();
    params.proxy_url = effective_proxy;

    let SenderPool {
        runner,
        handle,
        updates,
    } = SenderPool::with_configuration(Arc::clone(&session), config.api_id, params);
    let pool_handle = handle.thin.clone();
    let client = Client::new(handle);
    tokio::spawn(runner.run());
    tokio::spawn(async move {
        let mut updates = updates;
        while updates.recv().await.is_some() {}
    });

    Ok(Arc::new(TelegramState {
        config,
        client,
        session,
        handle: pool_handle,
        login_token: StdMutex::new(None),
        password_token: StdMutex::new(None),
        remote_zip_cache: tokio::sync::Mutex::new(HashMap::new()),
    }))
}

fn record_signed_in(
    state: &TelegramState,
    user_id: i64,
    user_name: &str,
    user_username: Option<&str>,
) {
    let mut app = load_app_state(&state.config.data_dir);
    if app.owner_user_id != Some(user_id) {
        // 换了账号：旧账号的频道 access_hash 和同步缓存不能复用。
        app.channels.clear();
        app.channel_mode = None;
        app.sync = None;
    }
    app.schema = 1;
    app.owner_user_id = Some(user_id);
    app.user_name = Some(user_name.to_string());
    app.user_username = user_username.map(str::to_string);
    app.logged_in = true;
    let _ = save_app_state(&state.config.data_dir, &app);
}

async fn signed_in_state(
    state: &TelegramState,
    message: impl Into<String>,
) -> Result<LoginState, String> {
    let user = with_net("读取 Telegram 账号信息", state.client.get_me()).await?;
    let id = user.id().bare_id().unwrap_or(0);
    let username = user.username().map(str::to_string);
    let user_name = user.full_name();
    record_signed_in(state, id, &user_name, username.as_deref());
    let mut state_value = LoginState::plain("signed_in", message);
    state_value.user_name = Some(user_name);
    state_value.user_id = Some(id);
    state_value.user_username = username;
    Ok(state_value)
}

fn needs_login_state(message: impl Into<String>) -> LoginState {
    LoginState::plain("needs_login", message)
}

fn password_required_state(message: impl Into<String>, hint: Option<String>) -> LoginState {
    let mut value = LoginState::plain("password_required", message);
    value.password_hint = hint;
    value
}

async fn current_login_state(
    state: &TelegramState,
    message_when_logged_out: impl Into<String>,
) -> Result<LoginState, String> {
    if !is_authorized(state).await? {
        return Ok(needs_login_state(message_when_logged_out));
    }
    signed_in_state(state, "已登录 Telegram。").await
}

fn parse_channel_link(input: &str) -> Result<ParsedChannelLink, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("请输入频道链接或 @username。".to_string());
    }
    if let Some(username) = trimmed.strip_prefix('@') {
        let username = username.trim();
        if username.is_empty() {
            return Err("用户名不能为空。".to_string());
        }
        return Ok(ParsedChannelLink::Username(username.to_string()));
    }

    let mut rest = trimmed;
    if let Some(value) = rest.strip_prefix("https://") {
        rest = value;
    } else if let Some(value) = rest.strip_prefix("http://") {
        rest = value;
    }
    for prefix in ["t.me/", "telegram.me/", "telegram.dog/"] {
        if rest.starts_with(prefix) {
            rest = &rest[prefix.len()..];
            break;
        }
    }
    rest = rest.trim_start_matches('/');

    if let Some(private) = rest.strip_prefix("c/") {
        let bare = private.split(['/', '?', '#']).next().unwrap_or("").trim();
        let bare_id = bare
            .parse::<i64>()
            .map_err(|_| "t.me/c/ 链接缺少有效的频道数字 ID。".to_string())?;
        if bare_id <= 0 {
            return Err("频道数字 ID 无效。".to_string());
        }
        return Ok(ParsedChannelLink::Private { bare_id });
    }
    if rest.starts_with("joinchat/") || rest.starts_with('+') {
        return Ok(ParsedChannelLink::Invite);
    }
    if let Some(preview) = rest.strip_prefix("s/") {
        rest = preview;
    }
    let username = rest.split(['/', '?', '#']).next().unwrap_or("").trim();
    if username.is_empty()
        || !username
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return Err(
            "无法识别的频道链接；支持 t.me/<username>、@username、t.me/c/<id>。".to_string(),
        );
    }
    Ok(ParsedChannelLink::Username(username.to_string()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedChannelLink {
    Username(String),
    Private { bare_id: i64 },
    Invite,
}

fn export_qr_state(
    state: &TelegramState,
) -> impl std::future::Future<Output = Result<LoginState, String>> + '_ {
    async move {
        if is_authorized(state).await? {
            return signed_in_state(state, "当前账号已经登录。").await;
        }
        let outcome = with_net(
            "获取扫码登录 token",
            state
                .client
                .invoke(&grammers_client::tl::functions::auth::ExportLoginToken {
                    api_id: state.config.api_id,
                    api_hash: state.config.api_hash.clone(),
                    except_ids: Vec::new(),
                }),
        )
        .await;

        match outcome {
            Ok(result) => handle_qr_result(state, result).await,
            Err(error) if error.contains("SESSION_PASSWORD_NEEDED") => Ok(password_required_state(
                "该账号开启了二级验证，请填写 2FA 密码完成扫码登录。",
                None,
            )),
            Err(error) => Err(error),
        }
    }
}

async fn handle_qr_result(
    state: &TelegramState,
    result: grammers_client::tl::enums::auth::LoginToken,
) -> Result<LoginState, String> {
    match result {
        grammers_client::tl::enums::auth::LoginToken::Token(token) => qr_state_from_token(&token),
        grammers_client::tl::enums::auth::LoginToken::Success(_) => {
            finish_login(state, "扫码登录成功。").await
        }
        grammers_client::tl::enums::auth::LoginToken::MigrateTo(migrate) => {
            let imported = with_net(
                "导入扫码登录 token",
                state.client.invoke_in_dc(
                    migrate.dc_id,
                    &grammers_client::tl::functions::auth::ImportLoginToken {
                        token: migrate.token,
                    },
                ),
            )
            .await;

            let imported = match imported {
                Ok(imported) => imported,
                Err(error) if error.contains("SESSION_PASSWORD_NEEDED") => {
                    state
                        .session
                        .set_home_dc_id(migrate.dc_id)
                        .await
                        .map_err(|error| format!("保存 Telegram DC 失败：{error}"))?;
                    return Ok(password_required_state(
                        "该账号开启了二级验证，请填写 2FA 密码完成扫码登录。",
                        None,
                    ));
                }
                Err(error) => return Err(error),
            };
            state
                .session
                .set_home_dc_id(migrate.dc_id)
                .await
                .map_err(|error| format!("保存 Telegram DC 失败：{error}"))?;

            match imported {
                grammers_client::tl::enums::auth::LoginToken::Token(token) => {
                    qr_state_from_token(&token)
                }
                grammers_client::tl::enums::auth::LoginToken::Success(_) => {
                    finish_login(state, "扫码登录成功。").await
                }
                grammers_client::tl::enums::auth::LoginToken::MigrateTo(next) => Err(format!(
                    "扫码登录需要再次迁移到 DC {}，请重新开始扫码登录。",
                    next.dc_id
                )),
            }
        }
    }
}

fn qr_state_from_token(
    token: &grammers_client::tl::types::auth::LoginToken,
) -> Result<LoginState, String> {
    let token_url = format!(
        "tg://login?token={}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&token.token)
    );
    let mut value = LoginState::plain("qr", "请用已登录 Telegram 的客户端扫描二维码并确认登录。");
    value.qr_url = Some(token_url);
    value.expires_at = Some(token.expires.max(0) as u64);
    Ok(value)
}

async fn finish_login(state: &TelegramState, message: &str) -> Result<LoginState, String> {
    *state
        .login_token
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    *state
        .password_token
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    signed_in_state(state, message).await
}

fn phone_start(phone: &str) -> Result<LoginState, String> {
    let phone = phone.trim();
    if phone.is_empty() {
        return Err("请输入手机号（包含国家区号，例如 +86138...）。".to_string());
    }
    let state = current_state()?;
    runtime().block_on(async {
        if is_authorized(&state).await? {
            return signed_in_state(&state, "当前账号已经登录。").await;
        }
        let token = with_net(
            "发送 Telegram 登录验证码",
            state
                .client
                .request_login_code(phone, &state.config.api_hash),
        )
        .await?;
        *state
            .login_token
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(token);
        let mut value = LoginState::plain(
            "code_sent",
            "验证码已发送，请查看已登录的 Telegram 客户端或短信。",
        );
        value.password_hint = None;
        Ok(value)
    })
}

fn phone_code(code: &str) -> Result<LoginState, String> {
    let code = code.trim();
    if code.is_empty() {
        return Err("请输入验证码。".to_string());
    }
    let state = current_state()?;
    runtime().block_on(async {
        let token = state
            .login_token
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            .ok_or_else(|| "请先发送验证码。".to_string())?;

        let outcome =
            tokio::time::timeout(NETWORK_TIMEOUT, state.client.sign_in(&token, code)).await;

        match outcome {
            Err(_) => Err("提交 Telegram 登录验证码超时（45 秒），请检查网络或代理。".to_string()),
            Ok(Ok(_user)) => finish_login(&state, "手机号登录成功。").await,
            Ok(Err(SignInError::PasswordRequired(password_token))) => {
                let hint = password_token.hint().map(str::to_string);
                *state
                    .password_token
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(password_token);
                Ok(password_required_state(
                    "该账号开启了二级验证，请填写 2FA 密码。",
                    hint,
                ))
            }
            Ok(Err(SignInError::InvalidCode)) => {
                Err("验证码错误或已过期，请重新发送验证码。".to_string())
            }
            Ok(Err(SignInError::SignUpRequired)) => {
                Err("该手机号还没有 Telegram 账号，请先在官方客户端注册后再登录。".to_string())
            }
            Ok(Err(SignInError::InvalidPassword(_))) => Err("二级验证密码错误。".to_string()),
            Ok(Err(SignInError::Other(error))) => Err(format!("提交 Telegram 登录验证码：{error}")),
        }
    })
}

fn submit_password(password: &str) -> Result<LoginState, String> {
    let password = password.trim();
    if password.is_empty() {
        return Err("请输入二级验证密码。".to_string());
    }
    let state = current_state()?;
    runtime().block_on(async {
        let existing = state
            .password_token
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let token = if let Some(token) = existing {
            token
        } else {
            let info: grammers_client::tl::types::account::Password = with_net(
                "读取二级验证信息",
                state
                    .client
                    .invoke(&grammers_client::tl::functions::account::GetPassword {}),
            )
            .await?
            .into();
            PasswordToken::new(info)
        };

        let outcome = tokio::time::timeout(
            NETWORK_TIMEOUT,
            state.client.check_password(token, password),
        )
        .await;

        match outcome {
            Err(_) => Err("提交二级验证密码超时（45 秒），请检查网络或代理。".to_string()),
            Ok(Ok(_user)) => finish_login(&state, "二级验证通过，登录成功。").await,
            Ok(Err(SignInError::InvalidPassword(password_token))) => {
                let hint = password_token.hint().map(str::to_string);
                *state
                    .password_token
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(password_token);
                Ok(password_required_state(
                    "二级验证密码错误，请重新输入。",
                    hint,
                ))
            }
            Ok(Err(SignInError::PasswordRequired(password_token))) => {
                let hint = password_token.hint().map(str::to_string);
                *state
                    .password_token
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(password_token);
                Ok(password_required_state("该账号需要二级验证密码。", hint))
            }
            Ok(Err(error)) => Err(format!("提交二级验证密码：{error}")),
        }
    })
}

fn logout() -> Result<LoginState, String> {
    crate::sync_v5::reset_engine();
    let state = take_state();
    let Some(state) = state else {
        return Ok(needs_login_state("已注销本地 Telegram 会话。"));
    };
    let data_dir = state.config.data_dir.clone();
    let _ = runtime().block_on(with_timeout(
        "注销 Telegram 会话",
        NETWORK_TIMEOUT,
        state.client.sign_out(),
    ));
    state.handle.quit();
    let path = data_dir.join(SESSION_FILE);
    let _ = std::fs::remove_file(&path);
    drop(state);
    mark_logged_out(&data_dir);
    Ok(needs_login_state("已注销本地 Telegram 会话。"))
}

fn parse_link_result_from_dialog(input: &str, channel: &DialogChannel) -> ChannelCheckResult {
    ChannelCheckResult {
        input: input.to_string(),
        kind: "channel".to_string(),
        resolved: true,
        joined: true,
        accessible: true,
        title: Some(channel.title.clone()),
        channel_id: Some(channel.bare_id),
        username: channel.username.clone(),
        link: Some(channel.link()),
        message: "频道在会话列表中，当前账号可访问。".to_string(),
    }
}

async fn collect_dialog_channels(state: &TelegramState) -> Result<Vec<DialogChannel>, String> {
    let mut map: BTreeMap<i64, DialogChannel> = BTreeMap::new();
    let mut iter = state.client.iter_dialogs();
    let mut guard = 0;
    while guard < 2000 {
        guard += 1;
        match with_net("读取 Telegram 会话列表", iter.next()).await {
            Ok(Some(dialog)) => {
                if let Peer::Channel(channel) = &dialog.peer {
                    if let Some(bare) = channel.id().bare_id() {
                        map.insert(
                            bare,
                            DialogChannel {
                                bare_id: bare,
                                access_hash: dialog.peer_ref().auth.hash(),
                                title: channel.title().to_string(),
                                username: channel.username().map(str::to_string),
                            },
                        );
                    }
                }
            }
            Ok(None) => break,
            Err(error) => return Err(error),
        }
    }

    scan_archived_channels(state, &mut map).await?;
    Ok(map.into_values().collect())
}

async fn scan_archived_channels(
    state: &TelegramState,
    map: &mut BTreeMap<i64, DialogChannel>,
) -> Result<(), String> {
    use grammers_client::tl;

    let mut offset_date = 0i32;
    let mut offset_id = 0i32;
    let mut offset_peer = tl::enums::InputPeer::Empty;
    for page in 0..20 {
        let request = tl::functions::messages::GetDialogs {
            exclude_pinned: false,
            folder_id: Some(1),
            offset_date,
            offset_id,
            offset_peer: offset_peer.clone(),
            limit: 100,
            hash: 0,
        };
        let response = with_net("读取归档 Telegram 会话", state.client.invoke(&request)).await?;
        let (chats, messages, has_more) = match response {
            tl::enums::messages::Dialogs::Dialogs(dialogs) => {
                (dialogs.chats, dialogs.messages, false)
            }
            tl::enums::messages::Dialogs::Slice(dialogs) => (dialogs.chats, dialogs.messages, true),
            tl::enums::messages::Dialogs::NotModified(_) => break,
        };
        let mut channel_hashes: HashMap<i64, i64> = HashMap::new();
        for chat in &chats {
            if let tl::enums::Chat::Channel(channel) = chat {
                if let Some(hash) = channel.access_hash {
                    channel_hashes.insert(channel.id, hash);
                }
                let access_hash = channel.access_hash.unwrap_or(0);
                map.entry(channel.id).or_insert_with(|| DialogChannel {
                    bare_id: channel.id,
                    access_hash,
                    title: channel.title.clone(),
                    username: channel.username.clone(),
                });
            }
        }
        if !has_more {
            break;
        }
        let Some(tl::enums::Message::Message(message)) = messages.last() else {
            break;
        };
        offset_date = message.date;
        offset_id = message.id;
        offset_peer = match &message.peer_id {
            tl::enums::Peer::Channel(peer) => channel_hashes
                .get(&peer.channel_id)
                .map(|hash| {
                    tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
                        channel_id: peer.channel_id,
                        access_hash: *hash,
                    })
                })
                .unwrap_or(tl::enums::InputPeer::Empty),
            _ => tl::enums::InputPeer::Empty,
        };
        if offset_id == 0 || page == 19 {
            break;
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct DialogChannel {
    bare_id: i64,
    access_hash: i64,
    title: String,
    username: Option<String>,
}

impl DialogChannel {
    fn link(&self) -> String {
        self.username
            .as_deref()
            .map(public_link)
            .unwrap_or_else(|| internal_link(self.bare_id))
    }
}

async fn check_channel(link: &str) -> Result<ChannelCheckResult, String> {
    let parsed = match parse_channel_link(link) {
        Ok(parsed) => parsed,
        Err(error) => {
            return Ok(ChannelCheckResult {
                input: link.to_string(),
                kind: "unknown".to_string(),
                resolved: false,
                joined: false,
                accessible: false,
                title: None,
                channel_id: None,
                username: None,
                link: None,
                message: error,
            })
        }
    };
    let state = current_state()?;
    if !is_authorized(&state).await? {
        return Err("Telegram 尚未登录。".to_string());
    }
    let dialogs = collect_dialog_channels(&state).await?;

    match parsed {
        ParsedChannelLink::Private { bare_id } => {
            if let Some(channel) = dialogs.iter().find(|channel| channel.bare_id == bare_id) {
                return Ok(parse_link_result_from_dialog(link, channel));
            }
            Ok(ChannelCheckResult {
                input: link.to_string(),
                kind: "channel".to_string(),
                resolved: false,
                joined: false,
                accessible: false,
                title: None,
                channel_id: Some(bare_id),
                username: None,
                link: None,
                message: "t.me/c 链接不在当前账号的会话列表里（可能未加入或链接有误），无法取得访问凭据。".to_string(),
            })
        }
        ParsedChannelLink::Invite => Ok(ChannelCheckResult {
            input: link.to_string(),
            kind: "invite".to_string(),
            resolved: false,
            joined: false,
            accessible: false,
            title: None,
            channel_id: None,
            username: None,
            link: None,
            message:
                "当前阶段支持 t.me/<username> 和 t.me/c/<id>；邀请链接暂不自动加入，避免误操作。"
                    .to_string(),
        }),
        ParsedChannelLink::Username(username) => {
            let peer = with_net(
                "解析 Telegram 频道用户名",
                state.client.resolve_username(&username),
            )
            .await?;
            let Some(peer) = peer else {
                return Ok(ChannelCheckResult {
                    input: link.to_string(),
                    kind: "channel".to_string(),
                    resolved: false,
                    joined: false,
                    accessible: false,
                    title: None,
                    channel_id: None,
                    username: Some(username),
                    link: None,
                    message: "用户名不存在，或当前账号无法解析。".to_string(),
                });
            };
            let bare_id = peer.id().bare_id();
            let joined = bare_id
                .map(|id| dialogs.iter().any(|channel| channel.bare_id == id))
                .unwrap_or(false);
            let kind = match &peer {
                Peer::Channel(_) => "channel",
                Peer::Group(_) => "group",
                Peer::User(_) => "user",
            };
            let username = peer.username().map(str::to_string);
            let link_value = match &peer {
                Peer::Channel(_) => username
                    .as_deref()
                    .map(public_link)
                    .or_else(|| bare_id.map(internal_link)),
                _ => username.as_deref().map(public_link),
            };
            let title = peer.name().map(str::to_string);
            let accessible = kind == "channel" && joined;
            let message = if kind != "channel" {
                "链接解析到的不是广播频道。".to_string()
            } else if joined {
                "频道在会话列表中，当前账号可访问。".to_string()
            } else {
                "链接可解析，但当前账号不在该频道的会话列表中（未加入，不能用于存储同步）。"
                    .to_string()
            };
            Ok(ChannelCheckResult {
                input: link.to_string(),
                kind: kind.to_string(),
                resolved: true,
                joined,
                accessible,
                title,
                channel_id: bare_id,
                username,
                link: link_value,
                message,
            })
        }
    }
}

fn check_managed_channels_sync() -> Result<Vec<ManagedChannelStatus>, String> {
    let state = current_state()?;
    runtime().block_on(async {
        if !is_authorized(&state).await? {
            return Err("Telegram 尚未登录。".to_string());
        }
        let dialogs = collect_dialog_channels(&state).await?;
        let mut results = Vec::with_capacity(MANAGED_CHANNELS.len());
        for (key, title) in MANAGED_CHANNELS {
            let found = dialogs.iter().find(|channel| channel.title == title);
            results.push(ManagedChannelStatus {
                key: key.to_string(),
                title: title.to_string(),
                found: found.is_some(),
                channel_id: found.map(|channel| channel.bare_id),
                username: found.and_then(|channel| channel.username.clone()),
                link: found.map(DialogChannel::link),
                message: if found.is_some() {
                    "会话列表中找到该频道。".to_string()
                } else {
                    "当前账号的会话列表中未找到该频道（未创建、未加入或不在当前列表）。".to_string()
                },
            });
        }
        Ok(results)
    })
}

fn prepare_channels_sync() -> Result<Value, String> {
    let state = current_state()?;
    runtime().block_on(async {
        if !is_authorized(&state).await? {
            return Err("Telegram 尚未登录。".to_string());
        }
        let user = with_net("读取 Telegram 账号信息", state.client.get_me()).await?;
        let user_id = user.id().bare_id().unwrap_or(0);
        let user_name = user.full_name();
        let user_username = user.username().map(str::to_string);

        let mut app = load_app_state(&state.config.data_dir);
        if app.owner_user_id != Some(user_id) {
            app.channels.clear();
            app.channel_mode = None;
            app.sync = None;
        }
        app.schema = 1;
        app.owner_user_id = Some(user_id);
        app.user_name = Some(user_name);
        app.user_username = user_username;
        app.logged_in = true;

        let connect_mode = !app.channels.is_empty() && app.channel_mode.is_some();
        let mode = if connect_mode { "connect" } else { "search" };
        let mut views: Vec<ChannelView> = Vec::new();
        let mut missing: Vec<String> = Vec::new();

        if connect_mode {
            let mut kept = Vec::new();
            for record in app.channels.clone() {
                let peer_ref = stored_peer_ref(&record)?;
                match with_timeout(
                    "连接 Telegram 频道",
                    AUTH_TIMEOUT,
                    state.client.resolve_peer(peer_ref),
                )
                .await
                {
                    Ok(_) => {
                        views.push(channel_view(&record, true));
                        kept.push(record);
                    }
                    Err(_) => missing.push(record.key.clone()),
                }
            }
            for (key, _) in MANAGED_CHANNELS {
                if !views.iter().any(|view| view.key == key)
                    && !missing.iter().any(|value| value == key)
                {
                    missing.push(key.to_string());
                }
            }
            app.channels = kept;
            app.channel_mode = Some("connect".to_string());
        } else {
            let mut dialogs = collect_dialog_channels(&state).await?;
            let mut records = Vec::new();
            for (key, title) in MANAGED_CHANNELS {
                let found = dialogs
                    .iter()
                    .find(|channel| channel.title == title)
                    .cloned();
                let channel = match found {
                    Some(channel) => Some(channel),
                    None => match create_managed_channel(&state, title).await {
                        Ok(channel) => {
                            dialogs.push(channel.clone());
                            Some(channel)
                        }
                        Err(_) => None,
                    },
                };
                if let Some(channel) = channel {
                    let record = StoredChannel {
                        key: key.to_string(),
                        title: title.to_string(),
                        bare_id: channel.bare_id,
                        access_hash: channel.access_hash,
                        username: channel.username.clone(),
                        link: channel.link(),
                    };
                    views.push(channel_view(&record, true));
                    records.push(record);
                } else {
                    missing.push(key.to_string());
                }
            }
            app.channels = records;
            app.channel_mode = Some("search".to_string());
        }

        save_app_state(&state.config.data_dir, &app)?;
        let success = missing.is_empty();
        Ok(json!({
            "mode": mode,
            "success": success,
            "ready_count": views.len(),
            "total_count": MANAGED_CHANNELS.len(),
            "channels": views,
            "missing": missing,
            "message": if success {
                if mode == "search" { "频道检索完成" } else { "频道连接完成" }
            } else {
                "部分频道不可用"
            }
        }))
    })
}

async fn create_managed_channel(
    state: &TelegramState,
    title: &str,
) -> Result<DialogChannel, String> {
    let request = grammers_client::tl::functions::channels::CreateChannel {
        broadcast: true,
        megagroup: false,
        for_import: false,
        forum: false,
        title: title.to_string(),
        about: format!("Wenman managed channel: {title}"),
        geo_point: None,
        address: None,
        ttl_period: None,
    };
    with_net("创建 Telegram 频道", state.client.invoke(&request)).await?;
    for _ in 0..6 {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let dialogs = collect_dialog_channels(state).await?;
        if let Some(channel) = dialogs.into_iter().find(|channel| channel.title == title) {
            return Ok(channel);
        }
    }
    Err(format!("频道已创建但暂未出现在会话列表：{title}"))
}

fn library_works_sync() -> Result<Value, String> {
    let state = current_state()?;
    let path = state.config.data_dir.join(REMOTE_INDEX_FILE);
    let Ok(bytes) = std::fs::read(&path) else {
        return Ok(json!({
            "found": false,
            "schema": 0,
            "generated_at": 0,
            "works": [],
            "audio_albums": 0,
            "audio_tracks": 0,
        }));
    };
    let root: Value =
        serde_json::from_slice(&bytes).map_err(|error| format!("解析书库索引缓存失败：{error}"))?;
    let work_entries = root
        .get("works")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut works = Vec::with_capacity(work_entries.len());
    for (index, work) in work_entries.iter().enumerate() {
        let work_id = match work.get("work_id") {
            Some(Value::String(value)) => value.clone(),
            Some(Value::Number(value)) => value.to_string(),
            Some(value) => value.to_string(),
            None => (index + 1).to_string(),
        };
        let title = work
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("未命名作品")
            .to_string();
        let author = work
            .get("author")
            .and_then(Value::as_str)
            .map(str::to_string);
        let work_type = work
            .get("work_type")
            .and_then(Value::as_str)
            .unwrap_or("manga")
            .to_string();
        let nsfw = work.get("nsfw").and_then(Value::as_bool).unwrap_or(false);
        let chapter_count = work
            .get("chapter_count")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let volume_count = work
            .get("volume_count")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let chapter_mode = work
            .get("chapter_mode")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let cover_message_id = work
            .get("cover")
            .and_then(|cover| cover.get("message_id"))
            .and_then(Value::as_i64);
        works.push(WorkView {
            work_id,
            title,
            author,
            work_type,
            nsfw,
            chapter_count,
            volume_count,
            chapter_mode,
            cover_message_id,
        });
    }
    let audio = root.get("audio").and_then(Value::as_array);
    let audio_albums = audio.map(|albums| albums.len()).unwrap_or(0);
    let audio_tracks = audio
        .map(|albums| {
            albums
                .iter()
                .map(|album| {
                    album
                        .get("tracks")
                        .and_then(Value::as_array)
                        .map(|tracks| tracks.len())
                        .unwrap_or(0)
                })
                .sum::<usize>()
        })
        .unwrap_or(0);
    Ok(json!({
        "found": true,
        "schema": root.get("schema").and_then(Value::as_u64).unwrap_or(0),
        "generated_at": root.get("generated_at").and_then(Value::as_u64).unwrap_or(0),
        "works": works,
        "audio_albums": audio_albums,
        "audio_tracks": audio_tracks,
    }))
}

fn json_string(value: Option<&Value>, fallback: &str) -> String {
    value
        .and_then(Value::as_str)
        .unwrap_or(fallback)
        .to_string()
}

fn json_i64(value: Option<&Value>, fallback: i64) -> i64 {
    value.and_then(Value::as_i64).unwrap_or(fallback)
}

fn json_u64(value: Option<&Value>, fallback: u64) -> u64 {
    value.and_then(Value::as_u64).unwrap_or(fallback)
}

fn json_i32(value: Option<&Value>, fallback: i32) -> i32 {
    value
        .and_then(Value::as_i64)
        .and_then(|value| i32::try_from(value).ok())
        .unwrap_or(fallback)
}

fn json_f64(value: Option<&Value>, fallback: f64) -> f64 {
    value
        .and_then(Value::as_f64)
        .or_else(|| value.and_then(Value::as_i64).map(|value| value as f64))
        .unwrap_or(fallback)
}

fn json_cover_message_id(value: Option<&Value>) -> Option<i64> {
    value
        .and_then(|cover| cover.get("message_id"))
        .and_then(Value::as_i64)
}

fn index_work_id(work: &Value, index: usize) -> String {
    match work.get("work_id") {
        Some(Value::String(value)) => value.clone(),
        Some(Value::Number(value)) => value.to_string(),
        Some(value) => value.to_string(),
        None => (index + 1).to_string(),
    }
}

fn library_index_path(data_dir: &Path) -> PathBuf {
    data_dir.join(REMOTE_INDEX_FILE)
}

fn read_remote_index(data_dir: &Path) -> Result<Value, String> {
    let bytes = std::fs::read(library_index_path(data_dir))
        .map_err(|_| "书库索引尚未同步。".to_string())?;
    serde_json::from_slice(&bytes).map_err(|error| format!("解析书库索引失败：{error}"))
}

fn audio_album_entries(root: &Value) -> Vec<Value> {
    root.get("audio")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn audio_album_summary(album: &Value, index: usize) -> AudioAlbumSummary {
    let tracks = album
        .get("tracks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total_duration_secs = tracks
        .iter()
        .map(|track| {
            track
                .get("duration_secs")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
        })
        .sum();
    AudioAlbumSummary {
        album_id: format!("album-{index}"),
        title: json_string(album.get("title"), "未命名专辑"),
        content_kind: json_string(album.get("content_kind"), "music"),
        album_artist: album
            .get("album_artist")
            .and_then(Value::as_str)
            .map(str::to_string),
        year: album.get("year").and_then(Value::as_i64),
        genre: album
            .get("genre")
            .and_then(Value::as_str)
            .map(str::to_string),
        ambient_color: album
            .get("ambient_color")
            .and_then(Value::as_str)
            .map(str::to_string),
        cover_thumb: album
            .get("cover_thumb")
            .and_then(Value::as_str)
            .map(str::to_string),
        track_count: tracks.len(),
        total_duration_secs,
    }
}

fn audio_track_view(
    track: &Value,
    album: &Value,
    album_id: &str,
    index: usize,
) -> AudioTrackView {
    let file_name = json_string(track.get("file_name"), "");
    let format = track
        .get("format")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            file_name
                .rsplit_once('.')
                .map(|(_, extension)| extension.trim().to_ascii_lowercase())
                .filter(|extension| !extension.is_empty())
        });
    AudioTrackView {
        uid: track
            .get("uid")
            .and_then(Value::as_str)
            .map(str::to_string),
        song_key: track
            .get("song_key")
            .and_then(Value::as_str)
            .map(str::to_string),
        source_preferred: track
            .get("source_preferred")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        format,
        track_id: format!("{album_id}-track-{index}"),
        file_name,
        title: json_string(track.get("title"), "未命名曲目"),
        artist: track
            .get("artist")
            .and_then(Value::as_str)
            .map(str::to_string),
        disc_no: track.get("disc_no").and_then(Value::as_i64),
        track_no: track.get("track_no").and_then(Value::as_i64),
        duration_secs: track
            .get("duration_secs")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        remote_channel_id: track.get("remote_channel_id").and_then(Value::as_i64),
        remote_message_id: track.get("remote_message_id").and_then(Value::as_i64),
        file_size: json_u64(track.get("file_size"), 0),
        bitrate_kbps: track.get("bitrate_kbps").and_then(Value::as_i64),
        sample_rate: track.get("sample_rate").and_then(Value::as_i64),
        bit_depth: track.get("bit_depth").and_then(Value::as_i64),
        channels: track.get("channels").and_then(Value::as_i64),
        track_index: index,
        album_id: album_id.to_string(),
        album_title: json_string(album.get("title"), "未命名专辑"),
        content_kind: json_string(album.get("content_kind"), "music"),
        album_artist: album
            .get("album_artist")
            .and_then(Value::as_str)
            .map(str::to_string),
        year: album.get("year").and_then(Value::as_i64),
        genre: album
            .get("genre")
            .and_then(Value::as_str)
            .map(str::to_string),
        ambient_color: album
            .get("ambient_color")
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

fn audio_cover_match_key(album: &Value) -> (String, String, String) {
    let content_kind = album
        .get("content_kind")
        .and_then(Value::as_str)
        .unwrap_or("music")
        .to_string();
    let title = album
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let album_artist = album
        .get("album_artist")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    (content_kind, title, album_artist)
}

fn audio_cover_thumbnails(data_dir: &Path) -> HashMap<(String, String, String), String> {
    let mut covers = HashMap::new();
    let Ok(bytes) = std::fs::read(data_dir.join("audio_covers.json")) else {
        return covers;
    };
    let Ok(root) = serde_json::from_slice::<Value>(&bytes) else {
        return covers;
    };
    let Some(albums) = root.get("albums").and_then(Value::as_array) else {
        return covers;
    };
    for album in albums {
        let Some(cover) = album
            .get("cover_thumb")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
        else {
            continue;
        };
        let key = audio_cover_match_key(album);
        covers.entry(key).or_insert_with(|| cover.to_string());
    }
    covers
}

/// 主索引不再携带音频封面；封面单独成包，读取音频库时按专辑信息合并回来。
fn apply_audio_covers(root: &mut Value, data_dir: &Path) {
    let covers = audio_cover_thumbnails(data_dir);
    if covers.is_empty() {
        return;
    }
    let Some(albums) = root.get_mut("audio").and_then(Value::as_array_mut) else {
        return;
    };
    for album in albums {
        let has_cover = album
            .get("cover_thumb")
            .and_then(Value::as_str)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false);
        if has_cover {
            continue;
        }
        let key = audio_cover_match_key(album);
        let Some(cover) = covers.get(&key) else {
            continue;
        };
        if let Some(object) = album.as_object_mut() {
            object.insert("cover_thumb".to_string(), Value::String(cover.clone()));
        }
    }
}

fn library_audio_sync() -> Result<Value, String> {
    let state = current_state()?;
    if !library_index_path(&state.config.data_dir).exists() {
        return Ok(json!({
            "found": false,
            "albums": [],
        }));
    }
    let mut root = read_remote_index(&state.config.data_dir)?;
    apply_audio_covers(&mut root, &state.config.data_dir);
    let albums: Vec<AudioAlbumSummary> = audio_album_entries(&root)
        .iter()
        .enumerate()
        .map(|(index, album)| audio_album_summary(album, index))
        .collect();
    Ok(json!({
        "found": true,
        "albums": albums,
    }))
}

fn library_audio_album_sync(album_id: &str) -> Result<Value, String> {
    let state = current_state()?;
    let mut root = read_remote_index(&state.config.data_dir)?;
    apply_audio_covers(&mut root, &state.config.data_dir);
    let entries = audio_album_entries(&root);
    let Some((index, album)) = entries
        .iter()
        .enumerate()
        .find(|(index, _)| format!("album-{index}") == album_id)
    else {
        return Err(format!("找不到专辑：{album_id}"));
    };
    let summary = audio_album_summary(album, index);
    let tracks = album
        .get("tracks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .enumerate()
        .map(|(track_index, track)| audio_track_view(track, album, album_id, track_index))
        .collect();
    to_value(AudioAlbumDetail { summary, tracks })
}

fn library_audio_tracks_sync() -> Result<Value, String> {
    let state = current_state()?;
    if !library_index_path(&state.config.data_dir).exists() {
        return Ok(json!([]));
    }
    let root = read_remote_index(&state.config.data_dir)?;
    let albums = audio_album_entries(&root);
    let mut tracks = Vec::new();
    for (album_index, album) in albums.iter().enumerate() {
        let album_id = format!("album-{album_index}");
        if let Some(entries) = album.get("tracks").and_then(Value::as_array) {
            for (track_index, track) in entries.iter().enumerate() {
                tracks.push(audio_track_view(track, album, &album_id, track_index));
            }
        }
    }
    to_value(tracks)
}

fn library_audio_lyrics_sync(album_id: &str, track_index: usize) -> Result<Value, String> {
    let state = current_state()?;
    let root = read_remote_index(&state.config.data_dir)?;
    let albums = audio_album_entries(&root);
    let index = album_id
        .strip_prefix("album-")
        .and_then(|value| value.parse::<usize>().ok())
        .ok_or_else(|| format!("专辑编号无效：{album_id}"))?;
    let album = albums
        .get(index)
        .ok_or_else(|| format!("找不到专辑：{album_id}"))?;
    let track = album
        .get("tracks")
        .and_then(Value::as_array)
        .and_then(|tracks| tracks.get(track_index))
        .ok_or_else(|| format!("找不到曲目：{album_id} #{track_index}"))?;
    let lyrics = track
        .get("lyrics")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string);
    Ok(json!({ "lyrics": lyrics }))
}

fn library_work_detail_sync(work_id: &str) -> Result<Value, String> {
    let state = current_state()?;
    let root = read_remote_index(&state.config.data_dir)?;
    let work_entries = root
        .get("works")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let Some((index, work)) = work_entries
        .iter()
        .enumerate()
        .find(|(index, work)| index_work_id(work, *index) == work_id)
    else {
        return Err(format!("找不到作品：{work_id}"));
    };

    let chapters: Vec<WorkChapterView> = work
        .get("chapters")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|chapter| WorkChapterView {
            chapter_no: json_f64(chapter.get("chapter_no"), 0.0),
            title: chapter
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string),
            volume_no: chapter.get("volume_no").and_then(Value::as_i64),
            channel_id: json_i64(chapter.get("channel_id"), 0),
            message_id: json_i32(chapter.get("message_id"), 0),
            page_count: json_i64(chapter.get("page_count"), 0),
            size: json_u64(chapter.get("size"), 0),
            cover_message_id: json_cover_message_id(chapter.get("cover")),
        })
        .collect();
    let volumes: Vec<WorkVolumeView> = work
        .get("volumes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|volume| WorkVolumeView {
            volume_no: json_i64(volume.get("volume_no"), 0),
            title: volume
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string),
            channel_id: json_i64(volume.get("channel_id"), 0),
            message_id: json_i32(volume.get("message_id"), 0),
            page_count: json_i64(volume.get("page_count"), 0),
            size: json_u64(volume.get("size"), 0),
            cover_message_id: json_cover_message_id(volume.get("cover")),
            cover_url: volume
                .get("cover")
                .and_then(|cover| cover.get("url"))
                .and_then(Value::as_str)
                .map(str::to_string),
        })
        .collect();
    let genres = work
        .get("genres")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let (work_index, _) = (index, work);
    let detail = WorkDetailView {
        work_id: index_work_id(work, work_index),
        title: json_string(work.get("title"), "未命名作品"),
        author: work
            .get("author")
            .and_then(Value::as_str)
            .map(str::to_string),
        description: work
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string),
        work_type: json_string(work.get("work_type"), "manga"),
        nsfw: work.get("nsfw").and_then(Value::as_bool).unwrap_or(false),
        genres,
        year: work.get("year").and_then(Value::as_i64),
        chapter_count: json_i64(work.get("chapter_count"), chapters.len() as i64),
        volume_count: json_i64(work.get("volume_count"), volumes.len() as i64),
        chapter_mode: work
            .get("chapter_mode")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        cover_message_id: json_cover_message_id(work.get("cover")),
        chapters,
        volumes,
    };
    to_value(detail)
}

fn cover_fetch_sync(message_id: i64) -> Result<Value, String> {
    let state = current_state()?;
    let data_dir = state.config.data_dir.clone();
    let cover_dir = data_dir.join("remote_covers");
    std::fs::create_dir_all(&cover_dir)
        .map_err(|error| format!("创建封面缓存目录失败：{error}"))?;
    let path = cover_dir.join(format!("{message_id}.jpg"));
    if let Ok(metadata) = std::fs::metadata(&path) {
        if metadata.len() > 0 {
            return Ok(json!({
                "path": path.to_string_lossy(),
                "cached": true,
            }));
        }
    }
    let message_id_i32 =
        i32::try_from(message_id).map_err(|_| "封面消息 ID 超出范围。".to_string())?;
    let app = load_app_state(&data_dir);
    let Some(cover) = app
        .channels
        .iter()
        .find(|channel| channel.key == "cover")
        .cloned()
    else {
        return Err("封面频道尚未初始化。".to_string());
    };
    let peer_ref = stored_peer_ref(&cover)?;
    runtime().block_on(async {
        if !is_authorized(&state).await? {
            return Err("Telegram 尚未登录。".to_string());
        }
        let messages = with_net(
            "读取封面消息",
            state.client.get_messages_by_id(peer_ref, &[message_id_i32]),
        )
        .await?;
        let Some(message) = messages.into_iter().flatten().next() else {
            return Err(format!("找不到封面消息 #{message_id}。"));
        };
        let media = message
            .media()
            .ok_or_else(|| "封面消息没有可下载媒体。".to_string())?;
        let mut download = state.client.iter_download(&media);
        let mut bytes: Vec<u8> = Vec::new();
        loop {
            match with_timeout("下载封面", Duration::from_secs(60), download.next()).await? {
                Some(chunk) => bytes.extend_from_slice(&chunk),
                None => break,
            }
        }
        if bytes.is_empty() {
            return Err("封面为空。".to_string());
        }
        let tmp = cover_dir.join(format!("{message_id}.jpg.tmp"));
        std::fs::write(&tmp, &bytes).map_err(|error| format!("写入封面缓存失败：{error}"))?;
        if std::fs::rename(&tmp, &path).is_err() {
            std::fs::copy(&tmp, &path).map_err(|error| format!("保存封面缓存失败：{error}"))?;
            let _ = std::fs::remove_file(&tmp);
        }
        to_value(json!({
            "path": path.to_string_lossy(),
            "cached": false,
        }))
    })
}

fn video_cover_fetch_sync(message_id: i32) -> Result<Value, String> {
    let state = current_state()?;
    let data_dir = state.config.data_dir.clone();
    let cover_dir = data_dir.join("video_covers");
    std::fs::create_dir_all(&cover_dir)
        .map_err(|error| format!("创建视频封面缓存目录失败：{error}"))?;
    let path = cover_dir.join(format!("{message_id}.jpg"));
    if let Ok(metadata) = std::fs::metadata(&path) {
        if metadata.len() > 0 {
            return Ok(json!({
                "path": path.to_string_lossy(),
                "cached": true,
            }));
        }
    }
    let app = load_app_state(&data_dir);
    let Some(channel) = stored_channel_by_key(&app, "video_meta") else {
        return Err("视频信息频道尚未初始化。".to_string());
    };
    let peer_ref = stored_peer_ref(&channel)?;
    runtime().block_on(async {
        let messages = with_net(
            "读取视频封面",
            state.client.get_messages_by_id(peer_ref, &[message_id]),
        )
        .await?;
        let Some(message) = messages.into_iter().flatten().next() else {
            return Err(format!("找不到视频封面消息 #{message_id}。"));
        };
        let media = message
            .media()
            .ok_or_else(|| "视频封面消息没有可下载媒体。".to_string())?;
        let mut download = state.client.iter_download(&media);
        let mut bytes = Vec::new();
        loop {
            match with_timeout("下载视频封面", Duration::from_secs(60), download.next()).await?
            {
                Some(chunk) => bytes.extend_from_slice(&chunk),
                None => break,
            }
        }
        if bytes.is_empty() {
            return Err("视频封面为空。".to_string());
        }
        let tmp = cover_dir.join(format!("{message_id}.jpg.tmp"));
        std::fs::write(&tmp, &bytes).map_err(|error| format!("写入视频封面缓存失败：{error}"))?;
        if std::fs::rename(&tmp, &path).is_err() {
            std::fs::copy(&tmp, &path).map_err(|error| format!("保存视频封面缓存失败：{error}"))?;
            let _ = std::fs::remove_file(&tmp);
        }
        to_value(json!({
            "path": path.to_string_lossy(),
            "cached": false,
        }))
    })
}

fn valid_video_cover_key(key: &str) -> bool {
    let rest = match key
        .strip_prefix("doc#")
        .or_else(|| key.strip_prefix("video#"))
    {
        Some(rest) => rest,
        None => return false,
    };
    let digits = rest.strip_prefix('-').unwrap_or(rest);
    !digits.is_empty() && digits.chars().all(|ch| ch.is_ascii_digit())
}

/// 上传用户主动选择/自动补出的封面，发送到「文漫·视频信息」频道并替换同 key 旧封面。
fn video_cover_upload_sync(
    key: String,
    image_path: String,
    old_message_id: Option<i32>,
) -> Result<Value, String> {
    let key = key.trim().to_string();
    if !valid_video_cover_key(&key) {
        return Err("视频封面 key 无效。".to_string());
    }
    let source = PathBuf::from(image_path.trim());
    if !source.is_file() {
        return Err("新封面图片不存在。".to_string());
    }
    let bytes = std::fs::read(&source).map_err(|error| format!("读取新封面失败：{error}"))?;
    if bytes.len() < 256 {
        return Err(format!("新封面图片太小（{} 字节）。", bytes.len()));
    }
    let state = current_state()?;
    let data_dir = state.config.data_dir.clone();
    let cover_dir = data_dir.join("video_covers");
    std::fs::create_dir_all(&cover_dir)
        .map_err(|error| format!("创建视频封面缓存目录失败：{error}"))?;
    let caption = format!("vcover|{key}");
    runtime().block_on(async move {
        let app = load_app_state(&data_dir);
        let channel = stored_channel_by_key(&app, "video_meta")
            .ok_or_else(|| "视频信息频道尚未初始化。".to_string())?;
        let peer_ref = stored_peer_ref(&channel)?;

        let uploaded = with_timeout(
            "上传视频封面",
            Duration::from_secs(120),
            state.client.upload_file(&source),
        )
        .await?;
        let message = with_net(
            "发送视频封面",
            state.client.send_message(
                peer_ref.clone(),
                InputMessage::new()
                    .document(uploaded)
                    .text(caption.as_str()),
            ),
        )
        .await?;
        let new_id = message.id();

        let mut stale_ids = Vec::new();
        let had_old_cover = old_message_id.is_some();
        if let Some(old_id) = old_message_id {
            if old_id > 0 && old_id != new_id {
                stale_ids.push(old_id);
            }
        }
        if had_old_cover {
            let mut search = state
                .client
                .search_messages(peer_ref.clone())
                .query(caption.as_str());
            for _ in 0..50 {
                let next = match with_net("查找旧视频封面", search.next()).await {
                    Ok(value) => value,
                    Err(_) => break,
                };
                let Some(old) = next else {
                    break;
                };
                if old.id() < new_id
                    && old.text().trim() == caption
                    && !stale_ids.contains(&old.id())
                {
                    stale_ids.push(old.id());
                }
            }
        }
        for chunk in stale_ids.chunks(100) {
            let _ = with_net(
                "删除旧视频封面",
                state.client.delete_messages(peer_ref.clone(), chunk),
            )
            .await;
        }

        let cache_path = cover_dir.join(format!("{new_id}.jpg"));
        let tmp = cover_dir.join(format!("{new_id}.jpg.tmp"));
        std::fs::write(&tmp, &bytes).map_err(|error| format!("写入视频封面缓存失败：{error}"))?;
        if std::fs::rename(&tmp, &cache_path).is_err() {
            std::fs::copy(&tmp, &cache_path)
                .map_err(|error| format!("保存视频封面缓存失败：{error}"))?;
            let _ = std::fs::remove_file(&tmp);
        }
        Ok(to_value(json!({
            "message_id": new_id,
            "key": key,
            "path": cache_path.to_string_lossy(),
            "old_deleted": stale_ids.len(),
        }))?)
    })
}

fn bare_channel_id_from_marked(channel_id: i64) -> Option<i64> {
    if channel_id > 0 {
        Some(channel_id)
    } else if channel_id < -1_000_000_000_000 {
        Some(-channel_id - 1_000_000_000_000)
    } else {
        None
    }
}

fn stored_channel_for_marked_id(app: &StoredAppState, channel_id: i64) -> Option<StoredChannel> {
    let bare = bare_channel_id_from_marked(channel_id)?;
    app.channels
        .iter()
        .find(|channel| channel.bare_id == bare)
        .cloned()
}

fn stored_channel_by_key(app: &StoredAppState, key: &str) -> Option<StoredChannel> {
    app.channels
        .iter()
        .find(|channel| channel.key == key)
        .cloned()
}

async fn resolve_chapter_media(
    state: &TelegramState,
    channel_id: i64,
    message_id: i32,
) -> Result<Media, String> {
    let app = load_app_state(&state.config.data_dir);
    let channel = stored_channel_for_marked_id(&app, channel_id)
        .ok_or_else(|| format!("找不到章节所属频道：{channel_id}"))?;
    let peer_ref = stored_peer_ref(&channel)?;
    let messages = with_net(
        "读取章节消息",
        state.client.get_messages_by_id(peer_ref, &[message_id]),
    )
    .await?;
    let message = messages
        .into_iter()
        .flatten()
        .next()
        .ok_or_else(|| format!("找不到章节消息：{message_id}"))?;
    message
        .media()
        .ok_or_else(|| "该章节消息没有可下载媒体。".to_string())
}

fn read_le_u16(buf: &[u8], offset: usize) -> Option<u16> {
    let bytes = buf.get(offset..offset + 2)?;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn read_le_u32(buf: &[u8], offset: usize) -> Option<u32> {
    let bytes = buf.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn find_zip_eocd(buf: &[u8]) -> Option<usize> {
    if buf.len() < 22 {
        return None;
    }
    (0..=buf.len() - 22)
        .rev()
        .find(|&index| buf.get(index..index + 4) == Some(&[0x50, 0x4b, 0x05, 0x06]))
}

#[derive(Debug, Clone)]
struct ZipCentralEntry {
    name: String,
    compression: u16,
    compressed_size: u32,
    local_header_offset: u32,
}

#[derive(Clone)]
struct RemoteZipCacheEntry {
    file_name: Option<String>,
    file_size: u64,
    entries: Arc<Vec<ZipCentralEntry>>,
    media: Media,
}

fn parse_zip_central_directory(buf: &[u8], count: u16) -> Result<Vec<ZipCentralEntry>, String> {
    let mut entries = Vec::new();
    let mut cursor = 0usize;
    for _ in 0..count {
        if buf.get(cursor..cursor + 4) != Some(&[0x50, 0x4b, 0x01, 0x02]) {
            return Err(format!("ZIP 中央目录条目签名不对（offset {cursor}）"));
        }
        let compression = read_le_u16(buf, cursor + 10).ok_or("ZIP 中央目录截断")?;
        let compressed_size = read_le_u32(buf, cursor + 20).ok_or("ZIP 中央目录截断")?;
        let name_len = read_le_u16(buf, cursor + 28).ok_or("ZIP 中央目录截断")? as usize;
        let extra_len = read_le_u16(buf, cursor + 30).ok_or("ZIP 中央目录截断")? as usize;
        let comment_len = read_le_u16(buf, cursor + 32).ok_or("ZIP 中央目录截断")? as usize;
        let local_header_offset = read_le_u32(buf, cursor + 42).ok_or("ZIP 中央目录截断")?;
        let name_start = cursor + 46;
        let name_end = name_start + name_len;
        let name = String::from_utf8_lossy(
            buf.get(name_start..name_end)
                .ok_or("ZIP 中央目录文件名截断")?,
        )
        .to_string();
        entries.push(ZipCentralEntry {
            name,
            compression,
            compressed_size,
            local_header_offset,
        });
        cursor = name_end + extra_len + comment_len;
    }
    Ok(entries)
}

fn is_image_entry_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        ".jpg", ".jpeg", ".png", ".webp", ".gif", ".bmp", ".avif", ".tif", ".tiff",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

fn is_avif_brand(brand: &[u8]) -> bool {
    brand == b"avif" || brand == b"avis" || brand == b"heic" || brand == b"heix" || brand == b"mif1"
}

fn image_signature_ok(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xff, 0xd8, 0xff])
        || bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47])
        || bytes.starts_with(b"GIF8")
        || bytes.starts_with(b"BM")
        || (bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP")
        || bytes.starts_with(&[0x49, 0x49, 0x2a, 0x00])
        || bytes.starts_with(&[0x4d, 0x4d, 0x00, 0x2a])
        || (bytes.len() >= 12 && &bytes[4..8] == b"ftyp" && is_avif_brand(&bytes[8..12]))
}

fn natural_cmp(left: &str, right: &str) -> Ordering {
    let left_chars: Vec<char> = left.chars().collect();
    let right_chars: Vec<char> = right.chars().collect();
    let mut i = 0usize;
    let mut j = 0usize;
    while i < left_chars.len() && j < right_chars.len() {
        if left_chars[i].is_ascii_digit() && right_chars[j].is_ascii_digit() {
            let left_start = i;
            while i < left_chars.len() && left_chars[i].is_ascii_digit() {
                i += 1;
            }
            let right_start = j;
            while j < right_chars.len() && right_chars[j].is_ascii_digit() {
                j += 1;
            }
            let left_number: String = left_chars[left_start..i].iter().collect();
            let right_number: String = right_chars[right_start..j].iter().collect();
            let left_trim = left_number.trim_start_matches('0');
            let right_trim = right_number.trim_start_matches('0');
            let order = if left_trim.len() != right_trim.len() {
                left_trim.len().cmp(&right_trim.len())
            } else {
                left_trim.cmp(right_trim)
            };
            if order != Ordering::Equal {
                return order;
            }
        } else {
            let left_char = left_chars[i].to_ascii_lowercase();
            let right_char = right_chars[j].to_ascii_lowercase();
            if left_char != right_char {
                return left_char.cmp(&right_char);
            }
            i += 1;
            j += 1;
        }
    }
    (left_chars.len() - i).cmp(&(right_chars.len() - j))
}

const MIN_RANGE_CHUNK: usize = 4 * 1024;
const MAX_RANGE_CHUNK: usize = 512 * 1024;
const REMOTE_PAGE_CACHE_CAP_BYTES: u64 = 300 * 1024 * 1024;
static PAGE_CACHE_WRITE_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static PAGE_CACHE_WRITE_LOCK: StdMutex<()> = StdMutex::new(());

fn best_aligned_chunk(cursor: u64, need: usize) -> usize {
    let mut best = MIN_RANGE_CHUNK;
    let mut best_score = (usize::MAX, u64::MAX);
    let mut chunk = MIN_RANGE_CHUNK;
    while chunk <= MAX_RANGE_CHUNK {
        let waste = (cursor % chunk as u64) as usize;
        let requests = (waste + need).div_ceil(chunk);
        let score = (requests, waste as u64);
        if score < best_score {
            best_score = score;
            best = chunk;
        }
        chunk *= 2;
    }
    best
}

async fn fetch_media_range(
    state: &TelegramState,
    media: &Media,
    offset: u64,
    len: usize,
) -> Result<Vec<u8>, String> {
    fetch_media_range_with_timeout(state, media, offset, len, Duration::from_secs(30)).await
}

async fn fetch_media_range_with_timeout(
    state: &TelegramState,
    media: &Media,
    offset: u64,
    len: usize,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let file_size = media.size().unwrap_or(0) as u64;
    if offset >= file_size || len == 0 {
        return Ok(Vec::new());
    }
    let len = len.min((file_size - offset) as usize);
    let mut buffer = Vec::with_capacity(len);
    let mut cursor = offset;
    let mut remaining = len;
    while remaining > 0 {
        let chunk = best_aligned_chunk(cursor, remaining).min(MAX_RANGE_CHUNK);
        let start = cursor / chunk as u64 * chunk as u64;
        let skip_chunks = start / chunk as u64;
        if skip_chunks > i32::MAX as u64 {
            return Err("文件太大，超出流式读取范围。".to_string());
        }
        let mut download = state
            .client
            .iter_download(media)
            .chunk_size(chunk as i32)
            .skip_chunks(skip_chunks as i32);
        let part = match with_timeout("下载 Telegram 文件片段", timeout, download.next()).await?
        {
            Some(part) => part,
            None => break,
        };
        let skipped = (cursor - start) as usize;
        if part.len() <= skipped {
            break;
        }
        let take = (part.len() - skipped).min(remaining);
        buffer.extend_from_slice(&part[skipped..skipped + take]);
        cursor += take as u64;
        remaining -= take;
    }
    if buffer.len() < len {
        return Err(format!(
            "Telegram 只返回了 {} 字节，少于请求的 {len} 字节。",
            buffer.len()
        ));
    }
    Ok(buffer)
}

fn media_document_name(media: &Media) -> Option<String> {
    match media {
        Media::Document(document) => document.name().map(str::to_string),
        _ => None,
    }
}

fn is_file_reference_error(error: &str) -> bool {
    error.to_ascii_lowercase().contains("file_reference")
}

async fn get_or_load_remote_zip(
    state: &TelegramState,
    channel_id: i64,
    message_id: i32,
) -> Result<Arc<RemoteZipCacheEntry>, String> {
    let key = format!("{channel_id}:{message_id}");
    if let Some(cached) = state.remote_zip_cache.lock().await.get(&key).cloned() {
        return Ok(cached);
    }
    let media = resolve_chapter_media(state, channel_id, message_id).await?;
    let file_size = media.size().unwrap_or(0) as u64;
    if file_size == 0 {
        return Err("Telegram 没有返回文件大小。".to_string());
    }
    let mut tail_len = (64 * 1024).min(file_size as usize);
    let mut tail = fetch_media_range(state, &media, file_size - tail_len as u64, tail_len).await?;
    if find_zip_eocd(&tail).is_none() && tail_len < file_size as usize {
        tail_len = (512 * 1024).min(file_size as usize);
        tail = fetch_media_range(state, &media, file_size - tail_len as u64, tail_len).await?;
    }
    let tail_offset = file_size - tail_len as u64;
    let eocd = find_zip_eocd(&tail).ok_or("远程文件没有找到 ZIP EOCD；可能不是 ZIP/CBZ。")?;
    let entry_count = read_le_u16(&tail, eocd + 10).ok_or("ZIP EOCD 截断")?;
    let cd_size = read_le_u32(&tail, eocd + 12).ok_or("ZIP EOCD 截断")? as u64;
    let cd_offset = read_le_u32(&tail, eocd + 16).ok_or("ZIP EOCD 截断")? as u64;
    let cd_bytes = if cd_offset >= tail_offset {
        tail.get((cd_offset - tail_offset) as usize..)
            .ok_or("ZIP 中央目录不在尾部缓冲区内。")?
            .to_vec()
    } else {
        fetch_media_range(state, &media, cd_offset, cd_size as usize).await?
    };
    let mut entries = parse_zip_central_directory(&cd_bytes, entry_count)?;
    entries.retain(|entry| is_image_entry_name(&entry.name));
    entries.sort_by(|left, right| natural_cmp(&left.name, &right.name));
    if entries.is_empty() {
        return Err("ZIP 里没有图片页面。".to_string());
    }
    let cached = Arc::new(RemoteZipCacheEntry {
        file_name: media_document_name(&media),
        file_size,
        entries: Arc::new(entries),
        media,
    });
    state
        .remote_zip_cache
        .lock()
        .await
        .insert(key, cached.clone());
    Ok(cached)
}

fn slice_page_after_local_header(buffer: &[u8], expected: usize) -> Option<&[u8]> {
    if buffer.get(0..4) != Some(&[0x50, 0x4b, 0x03, 0x04]) {
        return None;
    }
    let name_len = read_le_u16(buffer, 26)? as usize;
    let extra_len = read_le_u16(buffer, 28)? as usize;
    let data_start = 30usize.checked_add(name_len)?.checked_add(extra_len)?;
    let data_end = data_start.checked_add(expected)?;
    buffer.get(data_start..data_end)
}

fn decode_zip_page_payload(compression: u16, compressed: &[u8]) -> Result<Vec<u8>, String> {
    if compression == 0 {
        return Ok(compressed.to_vec());
    }
    if compression == 8 {
        let mut decoder = flate2::read::DeflateDecoder::new(compressed);
        let mut out = Vec::new();
        decoder
            .read_to_end(&mut out)
            .map_err(|error| format!("远程页面 Deflate 解压失败：{error}"))?;
        return Ok(out);
    }
    Err(format!("远程页面不支持的压缩方式：{compression}"))
}

async fn fetch_page_two_step_remote(
    state: &TelegramState,
    media: &Media,
    entry: &ZipCentralEntry,
) -> Result<Vec<u8>, String> {
    let local_header =
        fetch_media_range(state, media, entry.local_header_offset as u64, 30).await?;
    if local_header.get(0..4) != Some(&[0x50, 0x4b, 0x03, 0x04]) {
        return Err("ZIP 局部头签名不对。".to_string());
    }
    let local_name_len = read_le_u16(&local_header, 26).ok_or("局部头截断")? as u64;
    let local_extra_len = read_le_u16(&local_header, 28).ok_or("局部头截断")? as u64;
    let data_offset = entry.local_header_offset as u64 + 30 + local_name_len + local_extra_len;
    let bytes =
        fetch_media_range(state, media, data_offset, entry.compressed_size as usize).await?;
    if bytes.len() != entry.compressed_size as usize {
        return Err(format!(
            "远程页面字节数不对：拿到 {}，应该是 {}。",
            bytes.len(),
            entry.compressed_size
        ));
    }
    Ok(bytes)
}

async fn fetch_page_by_entry_remote(
    state: &TelegramState,
    media: &Media,
    entry: &ZipCentralEntry,
) -> Result<Vec<u8>, String> {
    const LOCAL_HEAD_ROOM: usize = 4 * 1024;
    let expected = entry.compressed_size as usize;
    let window = fetch_media_range(
        state,
        media,
        entry.local_header_offset as u64,
        LOCAL_HEAD_ROOM + expected,
    )
    .await?;
    let compressed = match slice_page_after_local_header(&window, expected) {
        Some(data) => data.to_vec(),
        None => fetch_page_two_step_remote(state, media, entry).await?,
    };
    let bytes = decode_zip_page_payload(entry.compression, &compressed)?;
    if !image_signature_ok(&bytes) {
        return Err(format!(
            "远程页面不是有效图片（{}，{} 字节）。",
            entry.name,
            bytes.len()
        ));
    }
    Ok(bytes)
}

fn remote_page_cache_path(
    data_dir: &Path,
    channel_id: i64,
    message_id: i32,
    page_index: usize,
) -> PathBuf {
    data_dir
        .join(REMOTE_PAGE_CACHE_DIR)
        .join(channel_id.to_string())
        .join(message_id.to_string())
        .join(format!("page-{page_index}.img"))
}

fn read_cached_remote_page(
    data_dir: &Path,
    channel_id: i64,
    message_id: i32,
    page_index: usize,
) -> Option<Vec<u8>> {
    let path = remote_page_cache_path(data_dir, channel_id, message_id, page_index);
    let bytes = std::fs::read(path).ok()?;
    if bytes.is_empty() || !image_signature_ok(&bytes) {
        return None;
    }
    Some(bytes)
}

fn write_cached_remote_page(
    data_dir: &Path,
    channel_id: i64,
    message_id: i32,
    page_index: usize,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    if bytes.is_empty() {
        return Err("页面为空。".to_string());
    }
    let _write_guard = PAGE_CACHE_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = remote_page_cache_path(data_dir, channel_id, message_id, page_index);
    let parent = path.parent().ok_or("页面缓存目录无效。")?;
    std::fs::create_dir_all(parent).map_err(|error| format!("创建页面缓存目录失败：{error}"))?;
    let temp = path.with_extension("tmp");
    std::fs::write(&temp, bytes).map_err(|error| format!("写入页面缓存失败：{error}"))?;
    if std::fs::rename(&temp, &path).is_err() {
        std::fs::copy(&temp, &path).map_err(|error| format!("保存页面缓存失败：{error}"))?;
        let _ = std::fs::remove_file(&temp);
    }
    let writes = PAGE_CACHE_WRITE_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if REMOTE_PAGE_CACHE_CAP_BYTES > 0 && writes % 16 == 0 {
        if let Err(_) = evict_remote_page_cache(data_dir, REMOTE_PAGE_CACHE_CAP_BYTES) {
            // 缓存清理失败不影响当前页面读取。
        }
    }
    Ok(path)
}

fn collect_cache_files(dir: &Path, files: &mut Vec<(SystemTime, u64, PathBuf)>, total: &mut u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            collect_cache_files(&path, files, total);
        } else if meta.is_file() {
            *total += meta.len();
            files.push((meta.modified().unwrap_or(UNIX_EPOCH), meta.len(), path));
        }
    }
}

fn evict_remote_page_cache(data_dir: &Path, cap_bytes: u64) -> Result<(), String> {
    let root = data_dir.join(REMOTE_PAGE_CACHE_DIR);
    let mut files = Vec::new();
    let mut total = 0u64;
    collect_cache_files(&root, &mut files, &mut total);
    if total <= cap_bytes {
        return Ok(());
    }
    let target = cap_bytes / 5 * 4;
    files.sort_by_key(|(modified, _, _)| *modified);
    for (_, size, path) in files {
        if total <= target {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(size);
        }
    }
    Ok(())
}

fn read_file_range(file: &mut std::fs::File, offset: u64, len: usize) -> Result<Vec<u8>, String> {
    file.seek(SeekFrom::Start(offset))
        .map_err(|error| format!("定位本地章节文件失败：{error}"))?;
    let mut buffer = vec![0u8; len];
    file.read_exact(&mut buffer)
        .map_err(|error| format!("读取本地章节文件失败：{error}"))?;
    Ok(buffer)
}

fn local_zip_entries(path: &Path) -> Result<(u64, Vec<ZipCentralEntry>, Option<String>), String> {
    let mut file =
        std::fs::File::open(path).map_err(|error| format!("打开本地章节文件失败：{error}"))?;
    let file_size = file
        .metadata()
        .map_err(|error| format!("读取本地章节文件信息失败：{error}"))?
        .len();
    let mut tail_len = (64 * 1024).min(file_size as usize);
    let mut tail = read_file_range(&mut file, file_size - tail_len as u64, tail_len)?;
    if find_zip_eocd(&tail).is_none() && tail_len < file_size as usize {
        tail_len = (512 * 1024).min(file_size as usize);
        tail = read_file_range(&mut file, file_size - tail_len as u64, tail_len)?;
    }
    let tail_offset = file_size - tail_len as u64;
    let eocd = find_zip_eocd(&tail).ok_or("本地章节文件不是有效的 ZIP/CBZ。")?;
    let entry_count = read_le_u16(&tail, eocd + 10).ok_or("ZIP EOCD 截断")?;
    let cd_size = read_le_u32(&tail, eocd + 12).ok_or("ZIP EOCD 截断")? as usize;
    let cd_offset = read_le_u32(&tail, eocd + 16).ok_or("ZIP EOCD 截断")? as u64;
    let cd_bytes = if cd_offset >= tail_offset {
        tail.get((cd_offset - tail_offset) as usize..)
            .ok_or("ZIP 中央目录不在尾部缓冲区内。")?
            .to_vec()
    } else {
        read_file_range(&mut file, cd_offset, cd_size)?
    };
    let mut entries = parse_zip_central_directory(&cd_bytes, entry_count)?;
    entries.retain(|entry| is_image_entry_name(&entry.name));
    entries.sort_by(|left, right| natural_cmp(&left.name, &right.name));
    if entries.is_empty() {
        return Err("本地 ZIP 里没有图片页面。".to_string());
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string);
    Ok((file_size, entries, file_name))
}

fn fetch_page_by_entry_local(path: &Path, entry: &ZipCentralEntry) -> Result<Vec<u8>, String> {
    let mut file =
        std::fs::File::open(path).map_err(|error| format!("打开本地章节文件失败：{error}"))?;
    let local_header = read_file_range(&mut file, entry.local_header_offset as u64, 30)?;
    if local_header.get(0..4) != Some(&[0x50, 0x4b, 0x03, 0x04]) {
        return Err("本地 ZIP 局部头签名不对。".to_string());
    }
    let local_name_len = read_le_u16(&local_header, 26).ok_or("局部头截断")? as u64;
    let local_extra_len = read_le_u16(&local_header, 28).ok_or("局部头截断")? as u64;
    let data_offset = entry.local_header_offset as u64 + 30 + local_name_len + local_extra_len;
    let compressed = read_file_range(&mut file, data_offset, entry.compressed_size as usize)?;
    let bytes = decode_zip_page_payload(entry.compression, &compressed)?;
    if !image_signature_ok(&bytes) {
        return Err(format!(
            "本地页面不是有效图片（{}，{} 字节）。",
            entry.name,
            bytes.len()
        ));
    }
    Ok(bytes)
}

async fn fetch_remote_page_by_index(
    state: &TelegramState,
    channel_id: i64,
    message_id: i32,
    page_index: usize,
) -> Result<(Vec<u8>, usize), String> {
    match fetch_remote_page_by_index_once(state, channel_id, message_id, page_index).await {
        Ok(value) => Ok(value),
        Err(error) if is_file_reference_error(&error) => {
            state
                .remote_zip_cache
                .lock()
                .await
                .remove(&format!("{channel_id}:{message_id}"));
            fetch_remote_page_by_index_once(state, channel_id, message_id, page_index).await
        }
        Err(error) => Err(error),
    }
}

async fn fetch_remote_page_by_index_once(
    state: &TelegramState,
    channel_id: i64,
    message_id: i32,
    page_index: usize,
) -> Result<(Vec<u8>, usize), String> {
    let cached = get_or_load_remote_zip(state, channel_id, message_id).await?;
    let entry = cached
        .entries
        .get(page_index)
        .cloned()
        .ok_or_else(|| format!("远程 CBZ 里没有第 {} 页。", page_index + 1))?;
    let bytes = fetch_page_by_entry_remote(state, &cached.media, &entry).await?;
    Ok((bytes, cached.entries.len()))
}

fn reader_unit_info_sync(
    channel_id: i64,
    message_id: i32,
    local_path: Option<&str>,
) -> Result<Value, String> {
    let state = current_state()?;
    if let Some(path) = local_path {
        let local_path = Path::new(path);
        if local_path.exists() {
            let (file_size, entries, file_name) = local_zip_entries(local_path)?;
            let page_names: Vec<String> = entries.iter().map(|entry| entry.name.clone()).collect();
            return Ok(json!({
                "file_name": file_name,
                "file_size": file_size,
                "page_count": page_names.len(),
                "page_names": page_names,
                "source": "local",
            }));
        }
    }
    runtime().block_on(async {
        let cached = get_or_load_remote_zip(&state, channel_id, message_id).await?;
        let page_names: Vec<String> = cached
            .entries
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        Ok(json!({
            "file_name": cached.file_name,
            "file_size": cached.file_size,
            "page_count": page_names.len(),
            "page_names": page_names,
            "source": "remote",
        }))
    })
}

fn reader_page_sync(
    channel_id: i64,
    message_id: i32,
    page_index: usize,
    local_path: Option<&str>,
    foreground: bool,
) -> Result<Value, String> {
    let _foreground_guard = foreground.then(ReadingForegroundGuard::enter);
    let state = current_state()?;
    let data_dir = state.config.data_dir.clone();
    let cache_path = remote_page_cache_path(&data_dir, channel_id, message_id, page_index);
    if let Some(path) = local_path {
        let local_path = Path::new(path);
        if local_path.exists() {
            match local_zip_entries(local_path) {
                Ok((_, entries, _)) => {
                    if let Some(entry) = entries.get(page_index) {
                        if cache_path.exists() {
                            if read_cached_remote_page(
                                &data_dir, channel_id, message_id, page_index,
                            )
                            .is_some()
                            {
                                return Ok(json!({
                                    "path": cache_path.to_string_lossy(),
                                    "cached": true,
                                    "page_count": entries.len(),
                                    "page_index": page_index,
                                    "source": "local",
                                }));
                            }
                        }
                        let bytes = match fetch_page_by_entry_local(local_path, entry) {
                            Ok(bytes) => bytes,
                            Err(_) => {
                                runtime()
                                    .block_on(fetch_remote_page_by_index(
                                        &state, channel_id, message_id, page_index,
                                    ))?
                                    .0
                            }
                        };
                        let page_path = write_cached_remote_page(
                            &data_dir, channel_id, message_id, page_index, &bytes,
                        )?;
                        return Ok(json!({
                            "path": page_path.to_string_lossy(),
                            "cached": false,
                            "page_count": entries.len(),
                            "page_index": page_index,
                            "source": "local",
                        }));
                    }
                }
                Err(_) => {
                    // 离线副本损坏时，回到同一条远程消息流式读取。
                }
            }
        }
    }
    if cache_path.exists() {
        if let Some(_cached) =
            read_cached_remote_page(&data_dir, channel_id, message_id, page_index)
        {
            // 已缓存的页离线时也要能直接读取，不再为了页数重新解析远程目录。
            return Ok(json!({
                "path": cache_path.to_string_lossy(),
                "cached": true,
                "page_count": 0,
                "page_index": page_index,
                "source": "remote",
            }));
        }
    }
    let (bytes, page_count) = runtime().block_on(fetch_remote_page_by_index(
        &state, channel_id, message_id, page_index,
    ))?;
    let page_path =
        write_cached_remote_page(&data_dir, channel_id, message_id, page_index, &bytes)?;
    Ok(json!({
        "path": page_path.to_string_lossy(),
        "cached": false,
        "page_count": page_count,
        "page_index": page_index,
        "source": "remote",
    }))
}

/// 一次预取调用最多取几页；取完前端会再叫一轮，这样中途翻页能马上让路。
const PREFETCH_BATCH: usize = 4;

/// 按页号把接下来要看的几页串行取回并落盘。
///
/// - 已经有合法磁盘缓存的页直接算命中，不重下；
/// - 每取完一页回头看前台有没有人在等（`reader_page` 会登记），有就收手；
/// - 只回这批页里现在确实在磁盘上的页号，前端靠它推进预取窗口。
fn cache_remote_pages_at_sync(request: &Value) -> Result<Value, String> {
    let state = current_state()?;
    let data_dir = state.config.data_dir.clone();
    let channel_id = request
        .get("channel_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| "缺少 channel_id 参数。".to_string())?;
    let message_id = request
        .get("message_id")
        .and_then(Value::as_i64)
        .and_then(|value| i32::try_from(value).ok())
        .ok_or_else(|| "缺少 message_id 参数。".to_string())?;
    let page_indices: Vec<usize> = request
        .get("page_indices")
        .and_then(Value::as_array)
        .ok_or_else(|| "缺少 page_indices 参数。".to_string())?
        .iter()
        .filter_map(Value::as_u64)
        .map(|value| value as usize)
        .take(PREFETCH_BATCH)
        .collect();

    for page_index in &page_indices {
        if READING_FOREGROUND.load(AtomicOrdering::SeqCst) > 0 {
            break;
        }
        if read_cached_remote_page(&data_dir, channel_id, message_id, *page_index).is_some() {
            continue;
        }
        let fetched = runtime().block_on(fetch_remote_page_by_index(
            &state,
            channel_id,
            message_id,
            *page_index,
        ));
        let Ok((bytes, _)) = fetched else {
            break;
        };
        if write_cached_remote_page(&data_dir, channel_id, message_id, *page_index, &bytes).is_err()
        {
            break;
        }
    }

    let cached: Vec<usize> = page_indices
        .iter()
        .copied()
        .filter(|page_index| {
            read_cached_remote_page(&data_dir, channel_id, message_id, *page_index).is_some()
        })
        .collect();
    Ok(json!(cached))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DownloadedUnit {
    id: String,
    work_id: Option<String>,
    work_title: String,
    volume_no: Option<i64>,
    chapter_no: Option<f64>,
    chapter_title: Option<String>,
    file_name: String,
    path: String,
    bytes: u64,
    page_count: Option<i64>,
    downloaded_at: u64,
}

fn downloads_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("downloads")
}

fn downloads_index_path(data_dir: &Path) -> PathBuf {
    downloads_dir(data_dir).join(DOWNLOAD_INDEX_FILE)
}

fn load_downloaded_units(data_dir: &Path) -> Vec<DownloadedUnit> {
    let bytes = match std::fs::read(downloads_index_path(data_dir)) {
        Ok(bytes) => bytes,
        Err(_) => return Vec::new(),
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn save_downloaded_units(data_dir: &Path, units: &[DownloadedUnit]) -> Result<(), String> {
    let dir = downloads_dir(data_dir);
    std::fs::create_dir_all(&dir).map_err(|error| format!("创建下载目录失败：{error}"))?;
    let path = downloads_index_path(data_dir);
    let temp = dir.join("downloads.json.tmp");
    let bytes =
        serde_json::to_vec_pretty(units).map_err(|error| format!("序列化下载索引失败：{error}"))?;
    std::fs::write(&temp, bytes).map_err(|error| format!("写入下载索引失败：{error}"))?;
    if std::fs::rename(&temp, &path).is_err() {
        std::fs::copy(&temp, &path).map_err(|error| format!("保存下载索引失败：{error}"))?;
        let _ = std::fs::remove_file(&temp);
    }
    Ok(())
}

fn reconcile_downloaded_units(data_dir: &Path) -> Vec<DownloadedUnit> {
    let units = load_downloaded_units(data_dir);
    let mut kept = Vec::new();
    let mut changed = false;
    for mut unit in units {
        match std::fs::metadata(&unit.path) {
            Ok(meta) if meta.is_file() && meta.len() > 0 => {
                if unit.bytes != meta.len() {
                    unit.bytes = meta.len();
                    changed = true;
                }
                kept.push(unit);
            }
            _ => {
                changed = true;
            }
        }
    }
    if changed {
        let _ = save_downloaded_units(data_dir, &kept);
    }
    kept
}

fn sanitize_path_component(value: &str) -> String {
    let mut cleaned = String::new();
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ' ') || !ch.is_ascii() {
            cleaned.push(ch);
        } else {
            cleaned.push('_');
        }
    }
    let trimmed = cleaned.trim().trim_matches('.').to_string();
    if trimmed.is_empty() {
        return "untitled".to_string();
    }
    trimmed.chars().take(80).collect()
}

fn reader_download_unit_sync(request: &Value) -> Result<Value, String> {
    let state = current_state()?;
    let data_dir = state.config.data_dir.clone();
    let channel_id = request
        .get("channel_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| "缺少 channel_id 参数。".to_string())?;
    let message_id = json_i32(request.get("message_id"), 0);
    if message_id == 0 {
        return Err("缺少 message_id 参数。".to_string());
    }
    let work_id = request.get("work_id").and_then(|value| match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    });
    let work_title = json_string(request.get("work_title"), "未命名作品");
    let volume_no = request.get("volume_no").and_then(Value::as_i64);
    let chapter_no = request.get("chapter_no").and_then(Value::as_f64);
    let chapter_title = request
        .get("chapter_title")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string);
    let page_count = request.get("page_count").and_then(Value::as_i64);
    let id = format!("{channel_id}:{message_id}");
    let mut units = reconcile_downloaded_units(&data_dir);
    if let Some(existing) = units.iter().find(|unit| unit.id == id) {
        return to_value(existing.clone());
    }
    runtime().block_on(async {
        let media = resolve_chapter_media(&state, channel_id, message_id).await?;
        let dir = downloads_dir(&data_dir).join(sanitize_path_component(&work_title));
        std::fs::create_dir_all(&dir).map_err(|error| format!("创建下载目录失败：{error}"))?;
        let source_name =
            media_document_name(&media).unwrap_or_else(|| format!("chapter-{message_id}.cbz"));
        let file_name = format!("{}-{}", message_id, sanitize_path_component(&source_name));
        let target = dir.join(&file_name);
        let temp = dir.join(format!("{file_name}.part"));
        let mut file = std::fs::File::create(&temp)
            .map_err(|error| format!("创建临时下载文件失败：{error}"))?;
        let mut download = state.client.iter_download(&media);
        let mut bytes = 0u64;
        loop {
            let part = match with_timeout("下载章节文件", Duration::from_secs(120), download.next())
                .await
            {
                Ok(Some(part)) => part,
                Ok(None) => break,
                Err(error) => {
                    let _ = std::fs::remove_file(&temp);
                    return Err(error);
                }
            };
            if let Err(error) = file.write_all(&part) {
                let _ = std::fs::remove_file(&temp);
                return Err(format!("写入下载文件失败：{error}"));
            }
            bytes += part.len() as u64;
        }
        drop(file);
        if bytes == 0 {
            let _ = std::fs::remove_file(&temp);
            return Err("下载到的章节文件为空。".to_string());
        }
        std::fs::rename(&temp, &target).map_err(|error| format!("保存下载文件失败：{error}"))?;
        let unit = DownloadedUnit {
            id: id.clone(),
            work_id,
            work_title,
            volume_no,
            chapter_no,
            chapter_title,
            file_name,
            path: target.to_string_lossy().to_string(),
            bytes,
            page_count,
            downloaded_at: unix_now(),
        };
        units.retain(|entry| entry.id != unit.id);
        units.push(unit.clone());
        save_downloaded_units(&data_dir, &units)?;
        to_value(unit)
    })
}

fn reader_downloaded_units_sync() -> Result<Value, String> {
    let state = current_state()?;
    let units = reconcile_downloaded_units(&state.config.data_dir);
    to_value(units)
}

fn reader_delete_download_sync(id: &str) -> Result<Value, String> {
    let state = current_state()?;
    let data_dir = state.config.data_dir.clone();
    let mut units = reconcile_downloaded_units(&data_dir);
    let Some(target) = units.iter().find(|unit| unit.id == id).cloned() else {
        return Err("这条下载已经不在本地索引里了。".to_string());
    };
    let path = PathBuf::from(&target.path);
    let shared = units
        .iter()
        .any(|unit| unit.id != id && unit.path == target.path);
    let mut freed = 0u64;
    if !shared {
        if let Ok(meta) = std::fs::metadata(&path) {
            freed = meta.len();
        }
        let _ = std::fs::remove_file(&path);
        if let Some(parent) = path.parent() {
            if std::fs::read_dir(parent)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(false)
            {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }
    units.retain(|unit| unit.id != id);
    save_downloaded_units(&data_dir, &units)?;
    Ok(json!({ "freed_bytes": freed }))
}

fn dir_size(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = entry.metadata() {
            if meta.is_dir() {
                total += dir_size(&path);
            } else if meta.is_file() {
                total += meta.len();
            }
        }
    }
    total
}

fn reader_storage_usage_sync() -> Result<Value, String> {
    let state = current_state()?;
    let data_dir = state.config.data_dir.clone();
    let units = reconcile_downloaded_units(&data_dir);
    let downloads_bytes: u64 = units.iter().map(|unit| unit.bytes).sum();
    Ok(json!({
        "downloads": units.len(),
        "downloads_bytes": downloads_bytes,
        "page_cache_bytes": dir_size(&data_dir.join(REMOTE_PAGE_CACHE_DIR)),
        "covers_bytes": dir_size(&data_dir.join("remote_covers")) + dir_size(&data_dir.join("covers")),
    }))
}

/// 漫画页缓存 / 视频分片缓存的持久化预算与过期时间。
/// 这两类缓存不再按启动/切后台清空，只按“超过 max age 或超出容量预算的最旧文件”
/// 做 LRU 淘汰；正在播放的视频分片目录整个跳过。
const REMOTE_PAGE_CACHE_BUDGET_BYTES: u64 = 400 * 1024 * 1024;
const REMOTE_PAGE_CACHE_MAX_AGE_SECS: u64 = 14 * 24 * 60 * 60;
const VIDEO_CHUNK_CACHE_BUDGET_BYTES: u64 = 400 * 1024 * 1024;
const VIDEO_CHUNK_CACHE_MAX_AGE_SECS: u64 = 14 * 24 * 60 * 60;

fn collect_prune_files(dir: &Path, out: &mut Vec<(PathBuf, SystemTime, u64)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            collect_prune_files(&path, out);
        } else if meta.is_file() {
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            out.push((path, modified, meta.len()));
        }
    }
}

fn remove_empty_cache_dirs(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            remove_empty_cache_dirs(&path);
            let empty = std::fs::read_dir(&path)
                .map(|mut items| items.next().is_none())
                .unwrap_or(false);
            if empty {
                let _ = std::fs::remove_dir(&path);
            }
        }
    }
}

/// 持久化 LRU 清理：先删超过 max_age 的文件，再按最旧修改时间删到容量预算内。
/// 返回删除的字节数。
fn prune_cache_directory_lru(dir: &Path, budget_bytes: u64, max_age_secs: u64) -> u64 {
    let mut files: Vec<(PathBuf, SystemTime, u64)> = Vec::new();
    collect_prune_files(dir, &mut files);
    if files.is_empty() {
        return 0;
    }
    let now = SystemTime::now();
    let mut removed = 0u64;
    let mut kept: Vec<(PathBuf, SystemTime, u64)> = Vec::new();
    for (path, modified, size) in files {
        let age = now.duration_since(modified).unwrap_or_default();
        if age.as_secs() > max_age_secs {
            if std::fs::remove_file(&path).is_ok() {
                removed += size;
                continue;
            }
        }
        kept.push((path, modified, size));
    }
    let mut total: u64 = kept.iter().map(|(_, _, size)| *size).sum();
    if total > budget_bytes {
        kept.sort_by(|lhs, rhs| lhs.1.cmp(&rhs.1));
        for (path, _, size) in kept {
            if total <= budget_bytes {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(size);
                removed += size;
            }
        }
    }
    remove_empty_cache_dirs(dir);
    removed
}

/// 内容缓存维护：
/// - 默认 `maintenance`：只按容量/时间淘汰 `remote_pages` 与 `video_chunks`，
///   常用漫画页/视频分片在重启、切后台后继续命中，不再每次冷加载；
/// - `mode: "full"`：整目录清空（保留给显式的手动清理入口）；
/// - 视频正在播放时整个 video_chunks 跳过，避免打断当前播放。
/// 封面、名称索引、已下载的漫画/视频备份都不在这里删除。
fn session_cache_cleanup_sync(request: &Value) -> Result<Value, String> {
    let state = current_state()?;
    let data_dir = state.config.data_dir.clone();
    let full = request
        .get("mode")
        .and_then(Value::as_str)
        .map(|mode| mode == "full")
        .unwrap_or(false);
    let page_dir = data_dir.join(REMOTE_PAGE_CACHE_DIR);
    let video_dir = data_dir.join(VIDEO_HTTP_CHUNK_CACHE_DIR);
    let page_bytes;
    {
        let _guard = PAGE_CACHE_WRITE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        page_bytes = if full {
            let bytes = dir_size(&page_dir);
            let _ = std::fs::remove_dir_all(&page_dir);
            bytes
        } else {
            prune_cache_directory_lru(
                &page_dir,
                REMOTE_PAGE_CACHE_BUDGET_BYTES,
                REMOTE_PAGE_CACHE_MAX_AGE_SECS,
            )
        };
    }
    let video_active = video_http_handle_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .is_some();
    let video_bytes = if video_active {
        0
    } else if full {
        let bytes = dir_size(&video_dir);
        let stray_prefetch = video_http_prefetch_handle_slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = stray_prefetch {
            handle.abort();
        }
        *video_http_active_stats_slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        let _ = std::fs::remove_dir_all(&video_dir);
        bytes
    } else {
        prune_cache_directory_lru(
            &video_dir,
            VIDEO_CHUNK_CACHE_BUDGET_BYTES,
            VIDEO_CHUNK_CACHE_MAX_AGE_SECS,
        )
    };
    Ok(json!({
        "page_cache_bytes_removed": page_bytes,
        "video_cache_bytes_removed": video_bytes,
        "video_cache_skipped": video_active,
        "mode": if full { "full" } else { "maintenance" },
    }))
}

fn startup_sync_sync() -> Result<Value, String> {
    let state = current_state()?;
    runtime().block_on(async {
        if !is_authorized(&state).await? {
            return Err("Telegram 尚未登录。".to_string());
        }
        let app = load_app_state(&state.config.data_dir);
        let Some(metadata) = app
            .channels
            .iter()
            .find(|channel| channel.key == "metadata")
        else {
            let summary = StoredSync {
                found: false,
                fetched_at: unix_now(),
                message: Some("未找到文漫·元数据频道".to_string()),
                ..Default::default()
            };
            return to_value(summary);
        };
        let peer_ref = stored_peer_ref(metadata)?;

        let mut messages = state.client.iter_messages(peer_ref.clone()).limit(500);
        let mut pointer: Option<SyncPointerLite> = None;
        while let Some(message) = with_net("读取同步包", messages.next()).await? {
            let text = message.text().to_string();
            if text.trim_start().starts_with("文漫同步包") {
                if let Some(start) = text.find('{') {
                    if let Ok(parsed) = serde_json::from_str::<SyncPointerLite>(&text[start..]) {
                        pointer = Some(parsed);
                        break;
                    }
                }
            }
        }

        let Some(pointer) = pointer else {
            let summary = StoredSync {
                found: false,
                fetched_at: unix_now(),
                message: Some("尚未发现远端同步包".to_string()),
                ..Default::default()
            };
            return to_value(summary);
        };

        let messages = with_net(
            "读取同步索引",
            state
                .client
                .get_messages_by_id(peer_ref.clone(), &[pointer.metadata.message_id]),
        )
        .await?;
        let Some(message) = messages.into_iter().flatten().next() else {
            return Err("找不到同步索引消息。".to_string());
        };
        let media = message
            .media()
            .ok_or_else(|| "同步索引消息没有可下载媒体。".to_string())?;
        let mut download = state.client.iter_download(&media);
        let mut bytes: Vec<u8> = Vec::new();
        loop {
            match with_timeout("下载书库索引", Duration::from_secs(180), download.next()).await?
            {
                Some(chunk) => bytes.extend_from_slice(&chunk),
                None => break,
            }
        }

        let actual_hash = fnv_hash(&bytes);
        if !pointer.metadata.sha256.is_empty()
            && !actual_hash.eq_ignore_ascii_case(&pointer.metadata.sha256)
        {
            return Err("书库索引校验失败。".to_string());
        }
        serde_json::from_slice::<Value>(&bytes)
            .map_err(|error| format!("解析书库索引失败：{error}"))?;
        let path = state.config.data_dir.join(REMOTE_INDEX_FILE);
        let tmp = state.config.data_dir.join("remote_library_index.json.tmp");
        std::fs::write(&tmp, &bytes).map_err(|error| format!("写入书库索引缓存失败：{error}"))?;
        if std::fs::rename(&tmp, &path).is_err() {
            std::fs::copy(&tmp, &path).map_err(|error| format!("保存书库索引缓存失败：{error}"))?;
            let _ = std::fs::remove_file(&tmp);
        }
        let covers_meta = json!({
            "message_id": pointer.metadata.audio_covers_message_id,
            "sha256": pointer.metadata.audio_covers_sha256,
            "size": pointer.metadata.audio_covers_size,
        });
        let _ = std::fs::write(
            state.config.data_dir.join("audio_covers_meta.json"),
            serde_json::to_vec(&covers_meta).unwrap_or_default(),
        );

        let summary = StoredSync {
            found: true,
            works: pointer.metadata.works,
            chapters: pointer.metadata.chapters,
            generated_at: pointer.generated_at,
            fetched_at: unix_now(),
            metadata_message_id: Some(pointer.metadata.message_id),
            sha256: actual_hash,
            message: Some("书库索引已同步".to_string()),
        };
        let mut updated = load_app_state(&state.config.data_dir);
        updated.sync = Some(summary.clone());
        save_app_state(&state.config.data_dir, &updated)?;
        to_value(summary)
    })
}

#[derive(Debug, Clone, Serialize)]
struct AiSyncItemView {
    message_id: i32,
    kind: String,
    project_id: String,
    chapter_id: Option<String>,
    chapter_no: Option<i64>,
    title: String,
    device: String,
    updated_at: i64,
    hash: String,
    tombstones: Option<String>,
    quote: Option<String>,
    quote_kind: Option<String>,
    tags: Option<String>,
    added_at: Option<i64>,
}

fn ai_sync_item_from_caption(message_id: i32, text: &str) -> Option<AiSyncItemView> {
    let json = text.strip_prefix(AI_SYNC_MARKER)?.trim();
    let value: Value = serde_json::from_str(json).ok()?;
    let string_at = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let kind = string_at("kind");
    if !matches!(
        kind.as_str(),
        "manifest" | "chapter" | "cover" | "favorite" | "projdel"
    ) {
        return None;
    }
    Some(AiSyncItemView {
        message_id,
        kind,
        project_id: string_at("projectId"),
        chapter_id: value
            .get("chapterId")
            .and_then(Value::as_str)
            .map(str::to_string),
        chapter_no: value.get("no").and_then(Value::as_i64),
        title: string_at("title"),
        device: string_at("device"),
        updated_at: value.get("updatedAt").and_then(Value::as_i64).unwrap_or(0),
        hash: string_at("hash"),
        tombstones: value
            .get("tombstones")
            .and_then(Value::as_str)
            .map(str::to_string),
        quote: value
            .get("quote")
            .and_then(Value::as_str)
            .map(str::to_string),
        quote_kind: value
            .get("quoteKind")
            .and_then(Value::as_str)
            .map(str::to_string),
        tags: value
            .get("tags")
            .and_then(Value::as_str)
            .map(str::to_string),
        added_at: value.get("addedAt").and_then(Value::as_i64),
    })
}

fn ai_sync_list_sync() -> Result<Value, String> {
    let state = current_state()?;
    // v5.1：AI 真源已迁到 SQLite（由 v5_tick 的 AI 桥维护）。有 v5 数据时优先
    // 投影成旧 ai_sync 消息形态，Swift 小说页无需重写；没有 v5 数据时回退旧频道只读。
    if crate::sync_v5_ai_compat::has_v5_ai(&state.config.data_dir)? {
        return crate::sync_v5_ai_compat::list(&state.config.data_dir);
    }
    runtime().block_on(async move {
        if !is_authorized(&state).await? {
            return Err("Telegram 尚未登录。".to_string());
        }
        let app = load_app_state(&state.config.data_dir);
        let channel = stored_channel_by_key(&app, "ai_project")
            .ok_or_else(|| "未找到文漫·AI 创作频道，请先初始化频道。".to_string())?;
        let peer_ref = stored_peer_ref(&channel)?;
        let mut messages = state
            .client
            .iter_messages(peer_ref)
            .limit(AI_SYNC_SCAN_LIMIT);
        let mut items = Vec::new();
        loop {
            let next = with_net("读取创作同步消息", messages.next()).await?;
            let Some(message) = next else {
                break;
            };
            if let Some(item) = ai_sync_item_from_caption(message.id(), message.text()) {
                items.push(item);
            }
        }
        Ok(json!(items))
    })
}

fn ai_sync_fetch_sync(message_id: i32) -> Result<Value, String> {
    let state = current_state()?;
    // 合成消息号（负数）由 v5.1 AI SQLite 兼容投影提供；旧频道消息号仍为正数。
    if message_id < 0 {
        let text = crate::sync_v5_ai_compat::fetch(&state.config.data_dir, message_id)?;
        return Ok(json!(text));
    }
    runtime().block_on(async move {
        if !is_authorized(&state).await? {
            return Err("Telegram 尚未登录。".to_string());
        }
        let app = load_app_state(&state.config.data_dir);
        let channel = stored_channel_by_key(&app, "ai_project")
            .ok_or_else(|| "未找到文漫·AI 创作频道，请先初始化频道。".to_string())?;
        let peer_ref = stored_peer_ref(&channel)?;
        let messages = with_net(
            "读取创作同步消息",
            state.client.get_messages_by_id(peer_ref, &[message_id]),
        )
        .await?;
        let Some(message) = messages.into_iter().flatten().next() else {
            return Err(format!("找不到创作同步消息 #{message_id}。"));
        };
        let media = message
            .media()
            .ok_or_else(|| "这条创作同步消息没有可下载的正文。".to_string())?;
        let mut download = state.client.iter_download(&media);
        let mut bytes = Vec::new();
        loop {
            match with_timeout(
                "下载创作同步内容",
                Duration::from_secs(180),
                download.next(),
            )
            .await?
            {
                Some(chunk) => bytes.extend_from_slice(&chunk),
                None => break,
            }
        }
        let text = String::from_utf8(bytes)
            .map_err(|error| format!("创作同步内容不是 UTF-8 文本：{error}"))?;
        Ok(json!(text))
    })
}

#[derive(Debug, Clone)]
struct VideoRemoteCandidate {
    key: String,
    title: String,
    part_no: i64,
    total_parts: i64,
    message_id: i32,
    size: u64,
    duration_secs: Option<f64>,
    width: Option<i32>,
    height: Option<i32>,
}

#[derive(Debug, Clone, Serialize)]
struct VideoRemotePartView {
    part_no: i64,
    message_id: i32,
    size: u64,
}

#[derive(Debug, Clone, Serialize)]
struct VideoRemoteItemView {
    key: String,
    title: String,
    size: u64,
    parts: Vec<VideoRemotePartView>,
    duration_secs: Option<f64>,
    width: Option<i32>,
    height: Option<i32>,
    complete: bool,
    total_parts: i64,
    newest_message_id: i32,
    cover_message_id: Option<i32>,
}

fn video_caption_int_after(caption: &str, marker: &str) -> Option<i64> {
    let (_, rest) = caption.split_once(marker)?;
    let digits: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn video_caption_part_index(caption: &str) -> Option<i64> {
    let (_, rest) = caption.split_once("· part ")?;
    let (index, _) = rest.split_once('/')?;
    index.trim().parse().ok()
}

fn video_caption_part_total(caption: &str) -> Option<i64> {
    let (_, rest) = caption.split_once("· part ")?;
    let (_, tail) = rest.split_once('/')?;
    let digits: String = tail.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn sanitize_video_title(raw: &str) -> String {
    let mut out = String::new();
    let mut last_space = false;
    for ch in raw.chars() {
        let ch = if matches!(ch, '\n' | '\r' | '\t') {
            ' '
        } else {
            ch
        };
        if ch == ' ' {
            if out.is_empty() || last_space {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        out.push(ch);
    }
    out.trim().chars().take(80).collect()
}

fn video_title_from_caption(caption: &str, message_id: i32) -> String {
    let text = caption.trim();
    if text.is_empty() {
        return format!("视频 {message_id}");
    }
    if !text.starts_with("http://") && !text.starts_with("https://") && !text.starts_with("video#")
    {
        let without_prefix = text
            .strip_prefix("文漫视频")
            .map(|rest| rest.trim_start_matches([' ', '·', '-', '|']))
            .unwrap_or(text);
        if let Some((title, _)) = without_prefix.split_once(" · ") {
            let title = title.trim();
            if !title.is_empty() && !title.starts_with("video#") {
                return sanitize_video_title(title);
            }
        }
        let head = without_prefix.split(" · ").next().unwrap_or("").trim();
        if !head.is_empty() && !head.starts_with("video#") {
            return sanitize_video_title(head);
        }
    }
    format!("视频 {message_id}")
}

fn video_remote_candidate(
    message_id: i32,
    caption: &str,
    size: u64,
    duration_secs: Option<f64>,
    resolution: Option<(i32, i32)>,
    document_id: Option<i64>,
) -> VideoRemoteCandidate {
    let doc = video_caption_int_after(caption, "doc#");
    let video = video_caption_int_after(caption, "video#");
    let part_no = video_caption_part_index(caption)
        .map(|index| (index - 1).max(0))
        .unwrap_or(0);
    let has_part_marker = caption.contains("· part ");
    let key = if let Some(doc) = doc {
        format!("doc:{doc}")
    } else if let Some(video) = video {
        format!("video:{video}")
    } else if !has_part_marker {
        if let Some(document_id) = document_id {
            format!("doc:{document_id}")
        } else {
            format!("msg:{message_id}")
        }
    } else {
        format!("msg:{message_id}")
    };
    let total_parts = video_caption_part_total(caption).unwrap_or(0);
    let title = video_title_from_caption(caption, message_id);
    VideoRemoteCandidate {
        key,
        title,
        part_no,
        total_parts,
        message_id,
        size,
        duration_secs,
        width: resolution.map(|value| value.0),
        height: resolution.map(|value| value.1),
    }
}

fn group_video_candidates(candidates: Vec<VideoRemoteCandidate>) -> Vec<VideoRemoteItemView> {
    let mut groups: HashMap<String, Vec<VideoRemoteCandidate>> = HashMap::new();
    for candidate in candidates {
        groups
            .entry(candidate.key.clone())
            .or_default()
            .push(candidate);
    }
    let mut items = Vec::new();
    for (key, candidates) in groups {
        let mut by_part: BTreeMap<i64, VideoRemoteCandidate> = BTreeMap::new();
        for candidate in candidates {
            match by_part.get(&candidate.part_no) {
                Some(existing) if existing.message_id >= candidate.message_id => {}
                _ => {
                    by_part.insert(candidate.part_no, candidate);
                }
            }
        }
        let Some((_, first)) = by_part.iter().next() else {
            continue;
        };
        let total_declared = by_part
            .values()
            .map(|candidate| candidate.total_parts)
            .max()
            .unwrap_or(0);
        let highest_part = by_part.keys().next_back().copied().unwrap_or(0);
        let expected_parts = total_declared.max(highest_part + 1);
        let complete = (0..expected_parts).all(|part| by_part.contains_key(&part));
        let title = by_part
            .get(&0)
            .map(|candidate| candidate.title.clone())
            .filter(|title| !title.trim().is_empty())
            .or_else(|| {
                by_part
                    .values()
                    .map(|candidate| candidate.title.clone())
                    .find(|title| !title.trim().is_empty())
            })
            .unwrap_or_else(|| "视频".to_string());
        let parts = by_part
            .values()
            .map(|candidate| VideoRemotePartView {
                part_no: candidate.part_no,
                message_id: candidate.message_id,
                size: candidate.size,
            })
            .collect::<Vec<_>>();
        let newest_message_id = parts
            .iter()
            .map(|part| part.message_id)
            .max()
            .unwrap_or(first.message_id);
        items.push(VideoRemoteItemView {
            key,
            title,
            size: parts.iter().map(|part| part.size).sum(),
            parts,
            duration_secs: first.duration_secs,
            width: first.width,
            height: first.height,
            complete,
            total_parts: expected_parts,
            newest_message_id,
            cover_message_id: None,
        });
    }
    items.sort_by(|left, right| right.newest_message_id.cmp(&left.newest_message_id));
    items
}

fn video_meta_cover_key(item_key: &str) -> Option<String> {
    if let Some(rest) = item_key.strip_prefix("doc:") {
        Some(format!("doc#{rest}"))
    } else if let Some(rest) = item_key.strip_prefix("video:") {
        Some(format!("video#{rest}"))
    } else {
        None
    }
}

async fn scan_video_cover_messages(
    state: &TelegramState,
    app: &StoredAppState,
) -> HashMap<String, i32> {
    let Some(channel) = stored_channel_by_key(app, "video_meta") else {
        return HashMap::new();
    };
    let Ok(peer_ref) = stored_peer_ref(&channel) else {
        return HashMap::new();
    };
    let mut covers = HashMap::new();
    let mut search = state
        .client
        .search_messages(peer_ref.clone())
        .query("vcover");
    for _ in 0..5000 {
        let next = match with_net("搜索视频封面", search.next()).await {
            Ok(value) => value,
            Err(_) => break,
        };
        let Some(message) = next else {
            break;
        };
        if let Some(key) = message.text().strip_prefix("vcover|") {
            let key = key.trim();
            if !key.is_empty() {
                covers
                    .entry(key.to_string())
                    .and_modify(|existing| {
                        if message.id() > *existing {
                            *existing = message.id();
                        }
                    })
                    .or_insert(message.id());
            }
        }
    }
    if covers.is_empty() {
        let mut messages = state.client.iter_messages(peer_ref).limit(5000);
        loop {
            let next = match with_net("扫描视频封面", messages.next()).await {
                Ok(value) => value,
                Err(_) => break,
            };
            let Some(message) = next else {
                break;
            };
            if let Some(key) = message.text().strip_prefix("vcover|") {
                let key = key.trim();
                if !key.is_empty() {
                    covers
                        .entry(key.to_string())
                        .and_modify(|existing| {
                            if message.id() > *existing {
                                *existing = message.id();
                            }
                        })
                        .or_insert(message.id());
                }
            }
        }
    }
    covers
}

fn video_remote_list_sync() -> Result<Value, String> {
    let state = current_state()?;
    runtime().block_on(async move {
        if !is_authorized(&state).await? {
            return Err("Telegram 尚未登录。".to_string());
        }
        let app = load_app_state(&state.config.data_dir);
        let channel = stored_channel_by_key(&app, "video")
            .ok_or_else(|| "未找到文漫·视频频道，请先初始化频道。".to_string())?;
        let peer_ref = stored_peer_ref(&channel)?;
        let mut messages = state
            .client
            .iter_messages(peer_ref)
            .limit(VIDEO_REMOTE_SCAN_LIMIT);
        let mut candidates = Vec::new();
        loop {
            let next = with_net("扫描视频频道", messages.next()).await?;
            let Some(message) = next else {
                break;
            };
            let Some(media) = message.media() else {
                continue;
            };
            let caption = message.text();
            let (duration_secs, resolution, document_id) = match &media {
                Media::Document(document) => (
                    document.duration(),
                    document.resolution(),
                    Some(document.id()),
                ),
                _ => continue,
            };
            let video_document = match &media {
                Media::Document(document) => {
                    document
                        .mime_type()
                        .map(|mime| mime.starts_with("video/"))
                        .unwrap_or(false)
                        || document
                            .name()
                            .map(|name| {
                                let lower = name.to_ascii_lowercase();
                                [".mp4", ".m4v", ".mov", ".mkv", ".webm", ".avi"]
                                    .iter()
                                    .any(|extension| lower.ends_with(extension))
                            })
                            .unwrap_or(false)
                }
                _ => false,
            };
            if !video_document && !caption.contains("doc#") && !caption.contains("video#") {
                continue;
            }
            if caption.contains("bak#") {
                continue;
            }
            let size = media.size().unwrap_or(0) as u64;
            candidates.push(video_remote_candidate(
                message.id(),
                caption,
                size,
                duration_secs,
                resolution,
                document_id,
            ));
        }
        let mut items = group_video_candidates(candidates);
        let covers = scan_video_cover_messages(&state, &app).await;
        for item in &mut items {
            if let Some(meta_key) = video_meta_cover_key(&item.key) {
                item.cover_message_id = covers.get(&meta_key).copied();
            }
        }
        Ok(json!(items))
    })
}

fn parse_video_message_ids(request: &Value) -> Result<Vec<i32>, String> {
    let values = request
        .get("message_ids")
        .and_then(Value::as_array)
        .ok_or_else(|| "缺少 message_ids 参数。".to_string())?;
    let mut message_ids = Vec::with_capacity(values.len());
    for value in values {
        let id = value
            .as_i64()
            .and_then(|value| i32::try_from(value).ok())
            .ok_or_else(|| "message_ids 包含无效消息号。".to_string())?;
        message_ids.push(id);
    }
    Ok(message_ids)
}

fn parse_video_channel_ids(request: &Value, count: usize) -> Result<Vec<i64>, String> {
    let Some(values) = request.get("channel_ids").and_then(Value::as_array) else {
        return Ok(vec![0; count]);
    };
    if values.len() != count {
        return Err("channel_ids 数量必须与 message_ids 一致。".to_string());
    }
    let mut channel_ids = Vec::with_capacity(count);
    for value in values {
        let id = value
            .as_i64()
            .ok_or_else(|| "channel_ids 包含无效频道号。".to_string())?;
        channel_ids.push(id);
    }
    Ok(channel_ids)
}

/// 视频分片可能来自 video 频道，也可能来自 intake 等其它频道（v5 资源自带 channel）。
/// channel_id 为 0 或缺失时回退旧行为：全部按文漫·视频频道查找。
fn video_peer_ref_for_message(
    app: &StoredAppState,
    channel_id: i64,
) -> Result<PeerRef, String> {
    if channel_id == 0 {
        let channel = stored_channel_by_key(app, "video")
            .ok_or_else(|| "未找到文漫·视频频道，请先初始化频道。".to_string())?;
        return stored_peer_ref(&channel);
    }
    let channel = stored_channel_for_marked_id(app, channel_id)
        .ok_or_else(|| format!("找不到视频分片所属频道：{channel_id}"))?;
    stored_peer_ref(&channel)
}

async fn video_remote_download_inner(
    state: &TelegramState,
    message_ids: Vec<i32>,
    channel_ids: Vec<i64>,
    title: String,
) -> Result<Value, String> {
    if message_ids.is_empty() {
        return Err("缺少视频分片消息号。".to_string());
    }
    if !is_authorized(state).await? {
        return Err("Telegram 尚未登录。".to_string());
    }
    let app = load_app_state(&state.config.data_dir);
    let first_channel_id = channel_ids.first().copied().unwrap_or(0);
    let first_peer_ref = video_peer_ref_for_message(&app, first_channel_id)?;
    let first_messages = with_net(
        "读取视频分片",
        state
            .client
            .get_messages_by_id(first_peer_ref, &[message_ids[0]]),
    )
    .await?;
    let Some(first_message) = first_messages.into_iter().flatten().next() else {
        return Err(format!("找不到视频分片消息 #{}。", message_ids[0]));
    };
    let first_media = first_message
        .media()
        .ok_or_else(|| "视频分片消息没有可下载的媒体。".to_string())?;
    let extension = media_document_name(&first_media)
        .and_then(|name| {
            name.rsplit_once('.').map(|(_, extension)| {
                extension
                    .chars()
                    .filter(|ch| ch.is_ascii_alphanumeric())
                    .collect::<String>()
            })
        })
        .filter(|extension| !extension.is_empty())
        .unwrap_or_else(|| "mp4".to_string());
    let safe_title = sanitize_path_component(title.chars().take(80).collect::<String>().trim());
    let safe_title = if safe_title.trim().is_empty() {
        "video".to_string()
    } else {
        safe_title
    };
    let dir = state.config.data_dir.join("videos");
    std::fs::create_dir_all(&dir).map_err(|error| format!("创建视频缓存目录失败：{error}"))?;
    let file_name = format!(
        "remote-{}-{}-{}.{}",
        message_ids[0],
        message_ids.len(),
        safe_title,
        extension
    );
    let target = dir.join(&file_name);
    if target.is_file() {
        let size = std::fs::metadata(&target)
            .map(|meta| meta.len())
            .unwrap_or(0);
        return Ok(json!({
            "path": target.to_string_lossy(),
            "size": size,
            "cached": true,
        }));
    }
    let temp = dir.join(format!("{file_name}.part"));
    let mut file =
        std::fs::File::create(&temp).map_err(|error| format!("创建视频临时文件失败：{error}"))?;
    let result: Result<u64, String> = async {
        let mut total = 0u64;
        for (index, message_id) in message_ids.iter().enumerate() {
            let channel_id = channel_ids.get(index).copied().unwrap_or(0);
            let peer_ref = video_peer_ref_for_message(&app, channel_id)?;
            let messages = with_net(
                "读取视频分片",
                state
                    .client
                    .get_messages_by_id(peer_ref, &[*message_id]),
            )
            .await?;
            let message = messages
                .into_iter()
                .flatten()
                .next()
                .ok_or_else(|| format!("找不到视频分片消息 #{message_id}。"))?;
            let media = message
                .media()
                .ok_or_else(|| format!("视频分片 #{message_id} 没有可下载的媒体。"))?;
            let mut download = state.client.iter_download(&media);
            loop {
                match with_timeout("下载视频分片", Duration::from_secs(300), download.next())
                    .await?
                {
                    Some(chunk) => {
                        file.write_all(&chunk)
                            .map_err(|error| format!("写入视频文件失败：{error}"))?;
                        total += chunk.len() as u64;
                    }
                    None => break,
                }
            }
        }
        file.flush()
            .map_err(|error| format!("刷新视频文件失败：{error}"))?;
        Ok(total)
    }
    .await;
    drop(file);
    let total = match result {
        Ok(total) => total,
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            return Err(error);
        }
    };
    if target.exists() {
        let _ = std::fs::remove_file(&target);
    }
    if std::fs::rename(&temp, &target).is_err() {
        std::fs::copy(&temp, &target).map_err(|error| {
            let _ = std::fs::remove_file(&temp);
            format!("保存视频文件失败：{error}")
        })?;
        let _ = std::fs::remove_file(&temp);
    }
    Ok(json!({
        "path": target.to_string_lossy(),
        "size": total,
        "cached": false,
    }))
}

fn video_remote_download_sync(request: &Value) -> Result<Value, String> {
    let message_ids = parse_video_message_ids(request)?;
    let channel_ids = parse_video_channel_ids(request, message_ids.len())?;
    let title = request
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("video")
        .to_string();
    let state = current_state()?;
    runtime().block_on(video_remote_download_inner(
        &state,
        message_ids,
        channel_ids,
        title,
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VideoHttpRange {
    Full,
    Partial(u64, u64),
    Unsatisfiable,
}

fn parse_video_http_range(header: Option<&str>, total: u64) -> VideoHttpRange {
    let Some(header) = header else {
        return VideoHttpRange::Full;
    };
    let Some(spec) = header.trim().strip_prefix("bytes=") else {
        return VideoHttpRange::Full;
    };
    let Some(first) = spec.split(',').next() else {
        return VideoHttpRange::Full;
    };
    let Some((start_text, end_text)) = first.trim().split_once('-') else {
        return VideoHttpRange::Full;
    };
    if total == 0 {
        return VideoHttpRange::Unsatisfiable;
    }
    if start_text.is_empty() {
        let Ok(length) = end_text.trim().parse::<u64>() else {
            return VideoHttpRange::Full;
        };
        if length == 0 {
            return VideoHttpRange::Unsatisfiable;
        }
        return VideoHttpRange::Partial(total.saturating_sub(length), total - 1);
    }
    let Ok(start) = start_text.trim().parse::<u64>() else {
        return VideoHttpRange::Full;
    };
    if start >= total {
        return VideoHttpRange::Unsatisfiable;
    }
    let end = if end_text.trim().is_empty() {
        total - 1
    } else {
        match end_text.trim().parse::<u64>() {
            Ok(value) => value.min(total - 1),
            Err(_) => return VideoHttpRange::Full,
        }
    };
    if end < start {
        return VideoHttpRange::Unsatisfiable;
    }
    VideoHttpRange::Partial(start, end)
}

fn video_content_type_for_name(name: Option<&str>) -> String {
    let extension = name
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        _ => "application/octet-stream",
    }
    .to_string()
}

fn video_content_type_for_media(media: &Media) -> String {
    if let Media::Document(document) = media {
        if let Some(mime) = document.mime_type() {
            let mime = mime.trim();
            if mime.to_ascii_lowercase().starts_with("video/") {
                return mime.to_string();
            }
        }
    }
    let named = video_content_type_for_name(media_document_name(media).as_deref());
    if named == "application/octet-stream" {
        "video/mp4".to_string()
    } else {
        named
    }
}

const VIDEO_HTTP_BLOCK_BYTES: u64 = 512 * 1024;
const VIDEO_HTTP_MEMORY_BLOCK_LIMIT: usize = 128;
const VIDEO_HTTP_PREFETCH_TAIL_BYTES: u64 = 16 * 1024 * 1024;
const VIDEO_HTTP_PREFETCH_HEAD_BYTES: u64 = 2 * 1024 * 1024;
const VIDEO_HTTP_CHUNK_CACHE_DIR: &str = "video_chunks";
const VIDEO_HTTP_INITIAL_TIMEOUT_SECS: f64 = 120.0;
const VIDEO_HTTP_MIN_TIMEOUT_SECS: f64 = 45.0;
const VIDEO_HTTP_MAX_TIMEOUT_SECS: f64 = 300.0;

struct VideoHttpPart {
    offset: u64,
    size: u64,
    media: Media,
}

struct VideoHttpBlockCache {
    entries: HashMap<u64, Arc<Vec<u8>>>,
    order: std::collections::VecDeque<u64>,
}

impl VideoHttpBlockCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: std::collections::VecDeque::new(),
        }
    }

    fn get(&mut self, block_index: u64) -> Option<Arc<Vec<u8>>> {
        let block = self.entries.get(&block_index).cloned()?;
        if let Some(position) = self.order.iter().position(|index| *index == block_index) {
            self.order.remove(position);
        }
        self.order.push_back(block_index);
        Some(block)
    }

    fn insert(&mut self, block_index: u64, block: Arc<Vec<u8>>) {
        self.entries.insert(block_index, block);
        if let Some(position) = self.order.iter().position(|index| *index == block_index) {
            self.order.remove(position);
        }
        self.order.push_back(block_index);
        while self.entries.len() > VIDEO_HTTP_MEMORY_BLOCK_LIMIT {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

struct VideoHttpAdaptive {
    ewma_bytes_per_sec: f64,
    timeout_secs: f64,
}

struct VideoHttpStats {
    total_bytes: u64,
    total_blocks: u64,
    cached_blocks: AtomicU64,
    cached_bytes: AtomicU64,
    network_bytes: AtomicU64,
    prefetch_done: AtomicU64,
    prefetch_total: AtomicU64,
    prefetch_failed: AtomicU64,
    adaptive: StdMutex<VideoHttpAdaptive>,
}

impl VideoHttpStats {
    fn new(total_bytes: u64, cached_blocks: u64, cached_bytes: u64) -> Self {
        Self {
            total_bytes,
            total_blocks: total_bytes.div_ceil(VIDEO_HTTP_BLOCK_BYTES),
            cached_blocks: AtomicU64::new(cached_blocks),
            cached_bytes: AtomicU64::new(cached_bytes),
            network_bytes: AtomicU64::new(0),
            prefetch_done: AtomicU64::new(0),
            prefetch_total: AtomicU64::new(0),
            prefetch_failed: AtomicU64::new(0),
            adaptive: StdMutex::new(VideoHttpAdaptive {
                ewma_bytes_per_sec: 0.0,
                timeout_secs: VIDEO_HTTP_INITIAL_TIMEOUT_SECS,
            }),
        }
    }

    fn block_timeout(&self) -> Duration {
        let adaptive = self
            .adaptive
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Duration::from_secs_f64(adaptive.timeout_secs)
    }

    fn record_network_transfer(&self, bytes: usize, elapsed: Duration) {
        if bytes == 0 {
            return;
        }
        let seconds = elapsed.as_secs_f64().max(0.001);
        let bytes_per_second = (bytes as f64 / seconds).clamp(1.0, 1_000_000_000.0);
        let mut adaptive = self
            .adaptive
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if adaptive.ewma_bytes_per_sec > 0.0 {
            adaptive.ewma_bytes_per_sec =
                adaptive.ewma_bytes_per_sec * 0.6 + bytes_per_second * 0.4;
        } else {
            adaptive.ewma_bytes_per_sec = bytes_per_second;
        }
        let expected = VIDEO_HTTP_BLOCK_BYTES as f64 / adaptive.ewma_bytes_per_sec.max(1.0);
        adaptive.timeout_secs =
            (expected * 2.5 + 10.0).clamp(VIDEO_HTTP_MIN_TIMEOUT_SECS, VIDEO_HTTP_MAX_TIMEOUT_SECS);
    }

    fn timeout_ms(&self) -> u64 {
        let adaptive = self
            .adaptive
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (adaptive.timeout_secs * 1000.0).round() as u64
    }

    fn rate_bytes_per_sec(&self) -> u64 {
        let adaptive = self
            .adaptive
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        adaptive.ewma_bytes_per_sec.round() as u64
    }
}

fn video_http_block_len(total: u64, block_index: u64) -> usize {
    let start = block_index.saturating_mul(VIDEO_HTTP_BLOCK_BYTES);
    if start >= total {
        return 0;
    }
    (total - start).min(VIDEO_HTTP_BLOCK_BYTES) as usize
}

fn video_http_cache_key(
    message_ids: &[i32],
    channel_ids: &[i64],
    parts: &[VideoHttpPart],
) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    let mut feed = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= *byte as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
    };
    feed(&(message_ids.len() as u64).to_le_bytes());
    for (index, part) in parts.iter().enumerate() {
        let message_id = message_ids.get(index).copied().unwrap_or(0);
        let channel_id = channel_ids.get(index).copied().unwrap_or(0);
        feed(&message_id.to_le_bytes());
        feed(&channel_id.to_le_bytes());
        feed(&part.offset.to_le_bytes());
        feed(&part.size.to_le_bytes());
        let document_id = match &part.media {
            Media::Document(document) => document.id(),
            _ => 0,
        };
        feed(&document_id.to_le_bytes());
    }
    format!("{hash:016x}")
}

fn count_cached_video_blocks(dir: &Path, total: u64) -> (u64, u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    let total_blocks = total.div_ceil(VIDEO_HTTP_BLOCK_BYTES);
    let mut blocks = 0u64;
    let mut bytes = 0u64;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(index) = name
            .strip_suffix(".bin")
            .and_then(|value| value.parse::<u64>().ok())
        else {
            continue;
        };
        if index >= total_blocks {
            continue;
        }
        let expected = video_http_block_len(total, index);
        if expected == 0 {
            continue;
        }
        if entry
            .metadata()
            .map(|metadata| metadata.is_file() && metadata.len() == expected as u64)
            .unwrap_or(false)
        {
            blocks += 1;
            bytes += expected as u64;
        }
    }
    (blocks, bytes)
}

fn read_cached_video_block(source: &VideoHttpSource, block_index: u64) -> Option<Arc<Vec<u8>>> {
    let expected = video_http_block_len(source.total, block_index);
    if expected == 0 {
        return None;
    }
    let path = source.cache_dir.join(format!("{block_index}.bin"));
    let bytes = std::fs::read(&path).ok()?;
    if bytes.len() != expected {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    Some(Arc::new(bytes))
}

fn write_cached_video_block(source: &VideoHttpSource, block_index: u64, bytes: &[u8]) -> bool {
    if bytes.len() != video_http_block_len(source.total, block_index) {
        return false;
    }
    if std::fs::create_dir_all(&source.cache_dir).is_err() {
        return false;
    }
    let path = source.cache_dir.join(format!("{block_index}.bin"));
    let temp = source.cache_dir.join(format!("{block_index}.tmp"));
    if std::fs::write(&temp, bytes).is_err() {
        let _ = std::fs::remove_file(&temp);
        return false;
    }
    if std::fs::rename(&temp, &path).is_err() {
        let _ = std::fs::remove_file(&path);
        if std::fs::rename(&temp, &path).is_err() {
            let _ = std::fs::remove_file(&temp);
            return false;
        }
    }
    true
}

fn video_http_prefetch_indices(total: u64) -> Vec<u64> {
    if total == 0 {
        return Vec::new();
    }
    let total_blocks = total.div_ceil(VIDEO_HTTP_BLOCK_BYTES);
    let tail_blocks = (VIDEO_HTTP_PREFETCH_TAIL_BYTES / VIDEO_HTTP_BLOCK_BYTES).max(1);
    let head_blocks = (VIDEO_HTTP_PREFETCH_HEAD_BYTES / VIDEO_HTTP_BLOCK_BYTES).max(1);
    let tail_start = total_blocks.saturating_sub(tail_blocks);
    let mut indices = Vec::new();
    for block_index in (tail_start..total_blocks).rev() {
        indices.push(block_index);
    }
    for block_index in 0..head_blocks.min(total_blocks) {
        if !indices.contains(&block_index) {
            indices.push(block_index);
        }
    }
    indices
}

struct VideoHttpSource {
    parts: Vec<VideoHttpPart>,
    total: u64,
    content_type: String,
    blocks: StdMutex<VideoHttpBlockCache>,
    block_fills: tokio::sync::Mutex<HashMap<u64, Arc<tokio::sync::Mutex<()>>>>,
    cache_dir: PathBuf,
    stats: Arc<VideoHttpStats>,
}

fn video_http_handle_slot() -> &'static StdMutex<Option<tokio::task::JoinHandle<()>>> {
    VIDEO_HTTP_HANDLE.get_or_init(|| StdMutex::new(None))
}

fn video_http_prefetch_handle_slot() -> &'static StdMutex<Option<tokio::task::JoinHandle<()>>> {
    VIDEO_HTTP_PREFETCH_HANDLE.get_or_init(|| StdMutex::new(None))
}

fn video_http_active_stats_slot() -> &'static StdMutex<Option<Arc<VideoHttpStats>>> {
    VIDEO_HTTP_ACTIVE_STATS.get_or_init(|| StdMutex::new(None))
}

fn audio_http_handle_slot() -> &'static StdMutex<Option<tokio::task::JoinHandle<()>>> {
    AUDIO_HTTP_HANDLE.get_or_init(|| StdMutex::new(None))
}

fn audio_http_cache_key_slot() -> &'static StdMutex<Option<(i64, i32)>> {
    AUDIO_HTTP_CACHE_KEY.get_or_init(|| StdMutex::new(None))
}

fn audio_http_prefetch_slot() -> &'static StdMutex<Vec<AudioPrefetchedStream>> {
    AUDIO_HTTP_PREFETCH.get_or_init(|| StdMutex::new(Vec::new()))
}

fn stop_audio_prefetch_servers() {
    let entries = std::mem::take(
        &mut *audio_http_prefetch_slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    );
    for entry in entries {
        entry.handle.abort();
    }
}

/// 预取的流在真正切歌时被提升为当前流；其余预取流已经过时，一并回收。
fn take_audio_prefetched_stream(channel_id: i64, message_id: i32) -> Option<AudioPrefetchedStream> {
    let mut guard = audio_http_prefetch_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let index = guard
        .iter()
        .position(|entry| entry.key == (channel_id, message_id))?;
    let entry = guard.remove(index);
    for other in guard.drain(..) {
        other.handle.abort();
    }
    Some(entry)
}

fn stop_audio_http_server() {
    let previous = audio_http_handle_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(handle) = previous {
        handle.abort();
    }
    *audio_http_cache_key_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

fn stop_video_http_server() {
    let previous = video_http_handle_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(handle) = previous {
        handle.abort();
    }
    let prefetch = video_http_prefetch_handle_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(handle) = prefetch {
        handle.abort();
    }
    *video_http_active_stats_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

fn media_mime_type(media: &Media) -> Option<String> {
    if let Media::Document(document) = media {
        return document.mime_type().map(str::to_string);
    }
    None
}

fn audio_content_type_for(media: &Media, file_name: Option<&str>) -> String {
    if let Some(mime) = media_mime_type(media) {
        let mime = mime.trim().to_ascii_lowercase();
        if mime.starts_with("audio/") {
            return mime;
        }
    }
    let name = file_name
        .map(str::to_string)
        .or_else(|| media_document_name(media))
        .unwrap_or_default();
    let extension = name
        .rsplit_once('.')
        .map(|(_, value)| value.trim().to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "aiff" | "aif" => "audio/aiff",
        "ogg" | "opus" => "audio/ogg",
        _ => "audio/mpeg",
    }
    .to_string()
}

fn audio_extension_for_content_type(content_type: &str) -> &'static str {
    let base = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "audio/mpeg" => ".mp3",
        "audio/mp4" => ".m4a",
        "audio/aac" => ".aac",
        "audio/flac" | "audio/x-flac" => ".flac",
        "audio/wav" | "audio/x-wav" => ".wav",
        "audio/aiff" | "audio/x-aiff" => ".aiff",
        "audio/ogg" => ".ogg",
        _ => ".mp3",
    }
}

async fn read_video_http_range(
    state: &Arc<TelegramState>,
    source: &Arc<VideoHttpSource>,
    start: u64,
    len: usize,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let end = start
        .checked_add(len as u64)
        .ok_or_else(|| "视频读取范围溢出。".to_string())?;
    if end > source.total {
        return Err("视频读取范围超出文件。".to_string());
    }
    let mut buffer = Vec::with_capacity(len);
    let mut position = start;
    while position < end {
        let Some(part) = source
            .parts
            .iter()
            .find(|part| position >= part.offset && position < part.offset + part.size)
        else {
            return Err(format!("视频字节位置 {position} 不在任何分片内。"));
        };
        let part_offset = position - part.offset;
        let part_remaining = part.size - part_offset;
        let want = (end - position).min(part_remaining);
        let mut sent = 0u64;
        while sent < want {
            let len = (want - sent).min(1024 * 1024) as usize;
            let bytes = fetch_media_range_with_timeout(
                state.as_ref(),
                &part.media,
                part_offset + sent,
                len,
                timeout,
            )
            .await?;
            if bytes.is_empty() {
                return Err("Telegram 返回了空视频片段。".to_string());
            }
            VIDEO_HTTP_NETWORK_BYTES.fetch_add(bytes.len() as u64, AtomicOrdering::Relaxed);
            source
                .stats
                .network_bytes
                .fetch_add(bytes.len() as u64, AtomicOrdering::Relaxed);
            buffer.extend_from_slice(&bytes);
            sent += bytes.len() as u64;
        }
        position += want;
    }
    if buffer.len() < len {
        return Err(format!(
            "视频读取不完整：请求 {len} 字节，实际 {} 字节。",
            buffer.len()
        ));
    }
    Ok(buffer)
}

async fn load_video_http_block(
    state: &Arc<TelegramState>,
    source: &Arc<VideoHttpSource>,
    block_index: u64,
) -> Result<Arc<Vec<u8>>, String> {
    {
        let mut cache = source
            .blocks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(block) = cache.get(block_index) {
            return Ok(block);
        }
    }
    if let Some(block) = read_cached_video_block(source, block_index) {
        let mut cache = source
            .blocks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.insert(block_index, Arc::clone(&block));
        return Ok(block);
    }
    let fill_lock = {
        let mut fills = source.block_fills.lock().await;
        fills
            .entry(block_index)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    };
    let _fill_guard = fill_lock.lock().await;
    {
        let mut cache = source
            .blocks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(block) = cache.get(block_index) {
            return Ok(block);
        }
    }
    if let Some(block) = read_cached_video_block(source, block_index) {
        let mut cache = source
            .blocks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.insert(block_index, Arc::clone(&block));
        return Ok(block);
    }
    let start = block_index
        .checked_mul(VIDEO_HTTP_BLOCK_BYTES)
        .ok_or_else(|| "视频块偏移溢出。".to_string())?;
    if start >= source.total {
        return Err("视频块超出文件范围。".to_string());
    }
    let len = (source.total - start).min(VIDEO_HTTP_BLOCK_BYTES) as usize;
    let timeout = source.stats.block_timeout();
    let started = Instant::now();
    let bytes = read_video_http_range(state, source, start, len, timeout).await?;
    source
        .stats
        .record_network_transfer(bytes.len(), started.elapsed());
    let block = Arc::new(bytes);
    if write_cached_video_block(source, block_index, &block[..]) {
        source
            .stats
            .cached_blocks
            .fetch_add(1, AtomicOrdering::Relaxed);
        source
            .stats
            .cached_bytes
            .fetch_add(block.len() as u64, AtomicOrdering::Relaxed);
    }
    {
        let mut cache = source
            .blocks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.insert(block_index, Arc::clone(&block));
    }
    Ok(block)
}

async fn prefetch_video_http_blocks(
    state: Arc<TelegramState>,
    source: Arc<VideoHttpSource>,
    indices: Vec<u64>,
) {
    source
        .stats
        .prefetch_total
        .store(indices.len() as u64, AtomicOrdering::Relaxed);
    for block_index in indices {
        match load_video_http_block(&state, &source, block_index).await {
            Ok(_) => {
                source
                    .stats
                    .prefetch_done
                    .fetch_add(1, AtomicOrdering::Relaxed);
            }
            Err(_) => {
                source
                    .stats
                    .prefetch_failed
                    .fetch_add(1, AtomicOrdering::Relaxed);
                break;
            }
        }
    }
}

async fn write_video_http_range(
    stream: &mut tokio::net::TcpStream,
    state: &Arc<TelegramState>,
    source: &Arc<VideoHttpSource>,
    start: u64,
    end: u64,
) -> Result<(), String> {
    let mut position = start;
    while position <= end {
        let block_index = position / VIDEO_HTTP_BLOCK_BYTES;
        let block = load_video_http_block(state, source, block_index).await?;
        if block.is_empty() {
            return Err("视频块为空。".to_string());
        }
        let block_start = block_index
            .checked_mul(VIDEO_HTTP_BLOCK_BYTES)
            .ok_or_else(|| "视频块偏移溢出。".to_string())?;
        let relative_start = (position - block_start) as usize;
        let block_end = block_start + block.len() as u64;
        let stop = end.saturating_add(1).min(block_end);
        if stop <= position {
            return Err("视频块没有向前推进。".to_string());
        }
        let relative_end = (stop - block_start) as usize;
        if relative_end > block.len() || relative_start >= relative_end {
            return Err("视频块切片范围无效。".to_string());
        }
        stream
            .write_all(&block[relative_start..relative_end])
            .await
            .map_err(|error| format!("写入视频响应失败：{error}"))?;
        position = stop;
    }
    Ok(())
}

async fn handle_video_http_connection(
    mut stream: tokio::net::TcpStream,
    state: Arc<TelegramState>,
    source: Arc<VideoHttpSource>,
) {
    let _ = stream.set_nodelay(true);
    let mut buffer = Vec::new();
    let mut temp = [0u8; 4096];
    loop {
        let read = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut temp)).await;
        match read {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
            Ok(Ok(n)) => buffer.extend_from_slice(&temp[..n]),
        }
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        if buffer.len() > 64 * 1024 {
            return;
        }
    }
    let head = String::from_utf8_lossy(&buffer);
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let method = request_line.split_whitespace().next().unwrap_or("");
    if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD") {
        let _ = stream
            .write_all(
                b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
        return;
    }
    let mut range_header: Option<String> = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("range") {
                range_header = Some(value.trim().to_string());
            }
        }
    }
    let range = parse_video_http_range(range_header.as_deref(), source.total);
    let (status, start, end, partial) = match range {
        VideoHttpRange::Full => ("200 OK", 0u64, source.total.saturating_sub(1), false),
        VideoHttpRange::Partial(start, end) => ("206 Partial Content", start, end, true),
        VideoHttpRange::Unsatisfiable => {
            let head = format!(
                "HTTP/1.1 416 Range Not Satisfiable\r\n\
                 Content-Range: bytes */{}\r\n\
                 Content-Length: 0\r\n\
                 Accept-Ranges: bytes\r\n\
                 Connection: close\r\n\r\n",
                source.total
            );
            let _ = stream.write_all(head.as_bytes()).await;
            return;
        }
    };
    let content_length = if source.total == 0 {
        0
    } else {
        end - start + 1
    };
    let mut response = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {}\r\n\
         Content-Length: {content_length}\r\n\
         Accept-Ranges: bytes\r\n\
         Connection: close\r\n",
        source.content_type
    );
    if partial {
        response.push_str(&format!(
            "Content-Range: bytes {start}-{end}/{}\r\n",
            source.total
        ));
    }
    response.push_str("\r\n");
    if stream.write_all(response.as_bytes()).await.is_err() {
        return;
    }
    if method.eq_ignore_ascii_case("HEAD") || content_length == 0 {
        return;
    }
    let _ = write_video_http_range(&mut stream, &state, &source, start, end).await;
}

async fn start_video_http_server(
    state: Arc<TelegramState>,
    source: Arc<VideoHttpSource>,
) -> Result<(u16, tokio::task::JoinHandle<()>), String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|error| format!("启动本地视频播放服务失败：{error}"))?;
    let port = listener
        .local_addr()
        .map_err(|error| format!("读取本地视频服务端口失败：{error}"))?
        .port();
    let handle = tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let state = Arc::clone(&state);
                    let source = Arc::clone(&source);
                    tokio::spawn(async move {
                        handle_video_http_connection(stream, state, source).await;
                    });
                }
                Err(_) => break,
            }
        }
    });
    Ok((port, handle))
}

async fn video_remote_open_inner(
    state: Arc<TelegramState>,
    message_ids: Vec<i32>,
    channel_ids: Vec<i64>,
) -> Result<Value, String> {
    if message_ids.is_empty() {
        return Err("缺少视频分片消息号。".to_string());
    }
    if !is_authorized(&state).await? {
        return Err("Telegram 尚未登录。".to_string());
    }
    let app = load_app_state(&state.config.data_dir);
    let mut parts = Vec::new();
    let mut total = 0u64;
    let mut content_type = "video/mp4".to_string();
    for (index, message_id) in message_ids.iter().enumerate() {
        let channel_id = channel_ids.get(index).copied().unwrap_or(0);
        let peer_ref = video_peer_ref_for_message(&app, channel_id)?;
        let messages = with_net(
            "读取视频分片",
            state
                .client
                .get_messages_by_id(peer_ref, &[*message_id]),
        )
        .await?;
        let Some(message) = messages.into_iter().flatten().next() else {
            return Err(format!("找不到视频分片消息 #{message_id}。"));
        };
        let media = message
            .media()
            .ok_or_else(|| format!("视频分片 #{message_id} 没有可下载的媒体。"))?;
        let size = media.size().unwrap_or(0) as u64;
        if size == 0 {
            return Err(format!("视频分片 #{message_id} 没有文件大小。"));
        }
        if index == 0 {
            content_type = video_content_type_for_media(&media);
        }
        parts.push(VideoHttpPart {
            offset: total,
            size,
            media,
        });
        total += size;
    }
    let part_count = parts.len();
    let cache_dir = state
        .config
        .data_dir
        .join(VIDEO_HTTP_CHUNK_CACHE_DIR)
        .join(video_http_cache_key(&message_ids, &channel_ids, &parts));
    let _ = std::fs::create_dir_all(&cache_dir);
    let (cached_blocks, cached_bytes) = count_cached_video_blocks(&cache_dir, total);
    let stats = Arc::new(VideoHttpStats::new(total, cached_blocks, cached_bytes));
    let source = Arc::new(VideoHttpSource {
        parts,
        total,
        content_type: content_type.clone(),
        blocks: StdMutex::new(VideoHttpBlockCache::new()),
        block_fills: tokio::sync::Mutex::new(HashMap::new()),
        cache_dir,
        stats: Arc::clone(&stats),
    });
    let (port, handle) = start_video_http_server(Arc::clone(&state), Arc::clone(&source)).await?;
    let previous = video_http_handle_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .replace(handle);
    if let Some(previous) = previous {
        previous.abort();
    }
    *video_http_active_stats_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&stats));
    let previous_prefetch = video_http_prefetch_handle_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(previous) = previous_prefetch {
        previous.abort();
    }
    let prefetch_indices = video_http_prefetch_indices(total);
    stats
        .prefetch_total
        .store(prefetch_indices.len() as u64, AtomicOrdering::Relaxed);
    let prefetch = tokio::spawn(prefetch_video_http_blocks(
        Arc::clone(&state),
        Arc::clone(&source),
        prefetch_indices,
    ));
    *video_http_prefetch_handle_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(prefetch);
    let extension = match content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "video/mp4" => ".mp4",
        "video/quicktime" => ".mov",
        "video/webm" => ".webm",
        "video/x-matroska" => ".mkv",
        "video/x-msvideo" => ".avi",
        _ => "",
    };
    Ok(json!({
        "url": format!("http://127.0.0.1:{port}/v{extension}"),
        "size": total,
        "parts": part_count,
        "content_type": content_type,
    }))
}

fn video_remote_open_sync(request: &Value) -> Result<Value, String> {
    let message_ids = parse_video_message_ids(request)?;
    let channel_ids = parse_video_channel_ids(request, message_ids.len())?;
    stop_video_http_server();
    let state = current_state()?;
    runtime().block_on(video_remote_open_inner(state, message_ids, channel_ids))
}

fn video_remote_close_sync() -> Result<Value, String> {
    stop_video_http_server();
    Ok(json!({"closed": true}))
}

async fn audio_stream_open_inner(
    state: Arc<TelegramState>,
    channel_id: i64,
    message_id: i32,
    file_name: Option<String>,
    generation: u64,
    prefetch_only: bool,
) -> Result<Value, String> {
    if !prefetch_only && generation > 0 {
        let latest = AUDIO_STREAM_GENERATION.fetch_max(generation, AtomicOrdering::SeqCst);
        if latest > generation {
            return Err("音频请求已被更新的请求取代。".to_string());
        }
    }
    if !is_authorized(&state).await? {
        return Err("Telegram 尚未登录。".to_string());
    }
    if !prefetch_only {
        if let Some(entry) = take_audio_prefetched_stream(channel_id, message_id) {
            let previous = audio_http_handle_slot()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .replace(entry.handle);
            if let Some(previous) = previous {
                previous.abort();
            }
            *audio_http_cache_key_slot()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                Some((channel_id, message_id));
            return Ok(json!({
                "url": entry.url,
                "size": entry.size,
                "content_type": entry.content_type,
                "prefetched": true,
            }));
        }
        // 没命中预取：旧的前后曲预取已经过时，回收掉再按需开当前流。
        stop_audio_prefetch_servers();
    }
    let app = load_app_state(&state.config.data_dir);
    let channel = stored_channel_for_marked_id(&app, channel_id)
        .ok_or_else(|| format!("找不到音频所属频道：{channel_id}"))?;
    let peer_ref = stored_peer_ref(&channel)?;
    let messages = with_net(
        "读取音频消息",
        state
            .client
            .get_messages_by_id(peer_ref, &[message_id]),
    )
    .await?;
    let Some(message) = messages.into_iter().flatten().next() else {
        return Err(format!("找不到音频消息 #{message_id}。"));
    };
    let media = message
        .media()
        .ok_or_else(|| format!("音频消息 #{message_id} 没有可下载媒体。"))?;
    let size = media.size().unwrap_or(0) as u64;
    if size == 0 {
        return Err(format!("音频消息 #{message_id} 没有文件大小。"));
    }
    let content_type = audio_content_type_for(&media, file_name.as_deref());
    if !prefetch_only
        && generation > 0
        && AUDIO_STREAM_GENERATION.load(AtomicOrdering::SeqCst) > generation
    {
        return Err("音频请求已被更新的请求取代。".to_string());
    }
    let parts = vec![VideoHttpPart {
        offset: 0,
        size,
        media,
    }];
    let data_dir = state.config.data_dir.clone();
    let cache_dir = data_dir
        .join("audio_chunks")
        .join(channel_id.to_string())
        .join(message_id.to_string());
    let _ = std::fs::create_dir_all(&cache_dir);
    let (cached_blocks, cached_bytes) = count_cached_video_blocks(&cache_dir, size);
    let stats = Arc::new(VideoHttpStats::new(size, cached_blocks, cached_bytes));
    let source = Arc::new(VideoHttpSource {
        parts,
        total: size,
        content_type: content_type.clone(),
        blocks: StdMutex::new(VideoHttpBlockCache::new()),
        block_fills: tokio::sync::Mutex::new(HashMap::new()),
        cache_dir,
        stats,
    });
    let (port, handle) =
        start_video_http_server(Arc::clone(&state), Arc::clone(&source)).await?;
    let extension = audio_extension_for_content_type(&content_type);
    let url = format!("http://127.0.0.1:{port}/audio{extension}");
    if prefetch_only {
        let mut guard = audio_http_prefetch_slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(index) = guard
            .iter()
            .position(|entry| entry.key == (channel_id, message_id))
        {
            let old = guard.remove(index);
            old.handle.abort();
        }
        guard.push(AudioPrefetchedStream {
            key: (channel_id, message_id),
            url: url.clone(),
            size,
            content_type: content_type.clone(),
            handle,
        });
        while guard.len() > 3 {
            let old = guard.remove(0);
            old.handle.abort();
        }
        return Ok(json!({
            "url": url,
            "size": size,
            "content_type": content_type,
            "prefetched": true,
        }));
    }
    let previous = audio_http_handle_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .replace(handle);
    if let Some(previous) = previous {
        previous.abort();
    }
    *audio_http_cache_key_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((channel_id, message_id));
    Ok(json!({
        "url": url,
        "size": size,
        "content_type": content_type,
    }))
}

fn audio_stream_open_sync(request: &Value) -> Result<Value, String> {
    let channel_id = request
        .get("channel_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| "缺少 channel_id 参数。".to_string())?;
    let message_id = request
        .get("message_id")
        .and_then(Value::as_i64)
        .and_then(|value| i32::try_from(value).ok())
        .ok_or_else(|| "缺少 message_id 参数。".to_string())?;
    let file_name = request
        .get("file_name")
        .and_then(Value::as_str)
        .map(str::to_string);
    let generation = request
        .get("generation")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let state = current_state()?;
    runtime().block_on(audio_stream_open_inner(
        state,
        channel_id,
        message_id,
        file_name,
        generation,
        false,
    ))
}

fn audio_stream_prefetch_sync(request: &Value) -> Result<Value, String> {
    let channel_id = request
        .get("channel_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| "缺少 channel_id 参数。".to_string())?;
    let message_id = request
        .get("message_id")
        .and_then(Value::as_i64)
        .and_then(|value| i32::try_from(value).ok())
        .ok_or_else(|| "缺少 message_id 参数。".to_string())?;
    let file_name = request
        .get("file_name")
        .and_then(Value::as_str)
        .map(str::to_string);
    let state = current_state()?;
    runtime().block_on(audio_stream_open_inner(
        state,
        channel_id,
        message_id,
        file_name,
        0,
        true,
    ))
}

fn audio_stream_close_sync() -> Result<Value, String> {
    stop_audio_http_server();
    stop_audio_prefetch_servers();
    Ok(json!({"closed": true}))
}

async fn audio_download_track_inner(
    state: Arc<TelegramState>,
    channel_id: i64,
    message_id: i32,
    file_name: Option<String>,
    destination: Option<String>,
) -> Result<Value, String> {
    if !is_authorized(&state).await? {
        return Err("Telegram 尚未登录。".to_string());
    }
    let app = load_app_state(&state.config.data_dir);
    let channel = stored_channel_for_marked_id(&app, channel_id)
        .ok_or_else(|| format!("找不到音频所属频道：{channel_id}"))?;
    let peer_ref = stored_peer_ref(&channel)?;
    let messages = with_net(
        "读取音频消息",
        state
            .client
            .get_messages_by_id(peer_ref, &[message_id]),
    )
    .await?;
    let Some(message) = messages.into_iter().flatten().next() else {
        return Err(format!("找不到音频消息 #{message_id}。"));
    };
    let media = message
        .media()
        .ok_or_else(|| format!("音频消息 #{message_id} 没有可下载媒体。"))?;
    let content_type = audio_content_type_for(&media, file_name.as_deref());
    let extension = audio_extension_for_content_type(&content_type);
    let data_dir = state.config.data_dir.clone();
    let target = destination
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            data_dir
                .join("audio_downloads")
                .join(channel_id.to_string())
                .join(format!("{message_id}{extension}"))
        });
    if let Ok(meta) = std::fs::metadata(&target) {
        if meta.is_file() && meta.len() > 0 {
            return Ok(json!({
                "path": target.to_string_lossy(),
                "size": meta.len(),
                "content_type": content_type,
                "cached": true,
            }));
        }
    }
    let parent = target
        .parent()
        .ok_or_else(|| "音频下载目标目录无效。".to_string())?;
    std::fs::create_dir_all(parent).map_err(|error| format!("创建音频下载目录失败：{error}"))?;
    let temp = target.with_file_name(format!(
        "{}.part",
        target
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("audio")
    ));
    let mut file = std::fs::File::create(&temp)
        .map_err(|error| format!("创建音频临时文件失败：{error}"))?;
    let mut download = state.client.iter_download(&media);
    let mut bytes = 0u64;
    loop {
        let part = match with_timeout("下载音频", Duration::from_secs(300), download.next()).await
        {
            Ok(Some(part)) => part,
            Ok(None) => break,
            Err(error) => {
                let _ = std::fs::remove_file(&temp);
                return Err(error);
            }
        };
        if let Err(error) = file.write_all(&part) {
            let _ = std::fs::remove_file(&temp);
            return Err(format!("写入音频文件失败：{error}"));
        }
        bytes += part.len() as u64;
    }
    drop(file);
    if bytes == 0 {
        let _ = std::fs::remove_file(&temp);
        return Err("下载到的音频文件为空。".to_string());
    }
    if std::fs::rename(&temp, &target).is_err() {
        std::fs::copy(&temp, &target).map_err(|error| format!("保存音频文件失败：{error}"))?;
        let _ = std::fs::remove_file(&temp);
    }
    Ok(json!({
        "path": target.to_string_lossy(),
        "size": bytes,
        "content_type": content_type,
        "cached": false,
    }))
}

fn audio_download_track_sync(request: &Value) -> Result<Value, String> {
    let channel_id = request
        .get("channel_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| "缺少 channel_id 参数。".to_string())?;
    let message_id = request
        .get("message_id")
        .and_then(Value::as_i64)
        .and_then(|value| i32::try_from(value).ok())
        .ok_or_else(|| "缺少 message_id 参数。".to_string())?;
    let file_name = request
        .get("file_name")
        .and_then(Value::as_str)
        .map(str::to_string);
    let destination = request
        .get("destination")
        .and_then(Value::as_str)
        .map(str::to_string);
    let state = current_state()?;
    runtime().block_on(audio_download_track_inner(
        state,
        channel_id,
        message_id,
        file_name,
        destination,
    ))
}

fn audio_cache_clear_sync() -> Result<Value, String> {
    let state = current_state()?;
    let chunk_root = state.config.data_dir.join("audio_chunks");
    let active = *audio_http_cache_key_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let prefetched_keys: Vec<(i64, i32)> = audio_http_prefetch_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .map(|entry| entry.key)
        .collect();
    let mut freed_bytes = 0u64;
    let mut kept_current = false;
    if let Ok(channels) = std::fs::read_dir(&chunk_root) {
        for channel_entry in channels.flatten() {
            let channel_path = channel_entry.path();
            if !channel_path.is_dir() {
                if let Ok(meta) = channel_entry.metadata() {
                    freed_bytes += meta.len();
                }
                let _ = std::fs::remove_file(&channel_path);
                continue;
            }
            let channel_id = channel_entry
                .file_name()
                .to_string_lossy()
                .parse::<i64>()
                .ok();
            if let Ok(messages) = std::fs::read_dir(&channel_path) {
                for message_entry in messages.flatten() {
                    let message_path = message_entry.path();
                    if !message_path.is_dir() {
                        if let Ok(meta) = message_entry.metadata() {
                            freed_bytes += meta.len();
                        }
                        let _ = std::fs::remove_file(&message_path);
                        continue;
                    }
                    let message_id = message_entry
                        .file_name()
                        .to_string_lossy()
                        .parse::<i32>()
                        .ok();
                    if let (Some(channel_id), Some(message_id)) = (channel_id, message_id) {
                        if active == Some((channel_id, message_id))
                            || prefetched_keys.contains(&(channel_id, message_id))
                        {
                            if active == Some((channel_id, message_id)) {
                                kept_current = true;
                            }
                            continue;
                        }
                    }
                    freed_bytes += dir_size(&message_path);
                    let _ = std::fs::remove_dir_all(&message_path);
                }
            }
            if std::fs::read_dir(&channel_path)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(false)
            {
                let _ = std::fs::remove_dir(&channel_path);
            }
        }
    }
    Ok(json!({
        "freed_bytes": freed_bytes,
        "kept_current": kept_current,
    }))
}

fn audio_covers_fetch_sync() -> Result<Value, String> {
    let state = current_state()?;
    let data_dir = state.config.data_dir.clone();
    let meta_bytes = match std::fs::read(data_dir.join("audio_covers_meta.json")) {
        Ok(bytes) => bytes,
        Err(_) => {
            return Ok(json!({
                "applied": false,
                "already": false,
                "reason": "no_meta",
            }))
        }
    };
    let meta: Value = serde_json::from_slice(&meta_bytes)
        .map_err(|error| format!("解析音频封面索引失败：{error}"))?;
    let Some(message_id) = meta
        .get("message_id")
        .and_then(Value::as_i64)
        .and_then(|value| i32::try_from(value).ok())
    else {
        return Ok(json!({
            "applied": false,
            "already": false,
            "reason": "no_covers",
        }));
    };
    let expected_sha = meta
        .get("sha256")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let cover_path = data_dir.join("audio_covers.json");
    let applied_path = data_dir.join("audio_covers_applied.txt");
    let applied_sha = std::fs::read_to_string(&applied_path).unwrap_or_default();
    if !expected_sha.is_empty()
        && applied_sha.eq_ignore_ascii_case(&expected_sha)
        && cover_path.exists()
    {
        return Ok(json!({
            "applied": false,
            "already": true,
            "reason": "up_to_date",
        }));
    }
    let app = load_app_state(&data_dir);
    let channel = stored_channel_by_key(&app, "metadata")
        .ok_or_else(|| "未找到文漫·元数据频道。".to_string())?;
    let peer_ref = stored_peer_ref(&channel)?;
    runtime().block_on(async {
        if !is_authorized(&state).await? {
            return Err("Telegram 尚未登录。".to_string());
        }
        let messages = with_net(
            "读取音频封面包",
            state.client.get_messages_by_id(peer_ref, &[message_id]),
        )
        .await?;
        let Some(message) = messages.into_iter().flatten().next() else {
            return Err(format!("找不到音频封面包消息 #{message_id}。"));
        };
        let media = message
            .media()
            .ok_or_else(|| "音频封面包消息没有可下载媒体。".to_string())?;
        let mut download = state.client.iter_download(&media);
        let mut bytes: Vec<u8> = Vec::new();
        loop {
            match with_timeout(
                "下载音频封面包",
                Duration::from_secs(120),
                download.next(),
            )
            .await?
            {
                Some(chunk) => bytes.extend_from_slice(&chunk),
                None => break,
            }
        }
        let actual_sha = fnv_hash(&bytes);
        if !expected_sha.is_empty() && !actual_sha.eq_ignore_ascii_case(&expected_sha) {
            return Err("音频封面包校验失败，稍后重试。".to_string());
        }
        let parsed: Value = serde_json::from_slice(&bytes)
            .map_err(|error| format!("解析音频封面包失败：{error}"))?;
        let album_count = parsed
            .get("albums")
            .and_then(Value::as_array)
            .map(|albums| albums.len())
            .unwrap_or(0);
        if album_count == 0 {
            let _ = std::fs::write(&applied_path, &actual_sha);
            return Ok(json!({
                "applied": false,
                "already": false,
                "albums": 0,
            }));
        }
        let tmp = data_dir.join("audio_covers.json.tmp");
        std::fs::write(&tmp, &bytes)
            .map_err(|error| format!("写入音频封面缓存失败：{error}"))?;
        if std::fs::rename(&tmp, &cover_path).is_err() {
            std::fs::copy(&tmp, &cover_path)
                .map_err(|error| format!("保存音频封面缓存失败：{error}"))?;
            let _ = std::fs::remove_file(&tmp);
        }
        std::fs::write(&applied_path, &actual_sha)
            .map_err(|error| format!("保存音频封面状态失败：{error}"))?;
        Ok(json!({
            "applied": true,
            "already": false,
            "albums": album_count,
        }))
    })
}

fn to_value<T: Serialize>(value: T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|error| format!("序列化结果失败：{error}"))
}

fn handle_action(request: &Value) -> Result<Value, String> {
    let action = request
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| "缺少 action 参数。".to_string())?;
    if action.starts_with("v5_") {
        return crate::sync_v5::handle_action(action, request);
    }
    match action {
        "configure" => {
            let config = parse_config(request)?;
            let _guard = lock_ops();
            crate::sync_v5::reset_engine();
            if let Some(old) = take_state() {
                old.handle.quit();
            }
            let state = runtime().block_on(build_state(config))?;
            *state_slot()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&state));
            let login = runtime().block_on(current_login_state(
                &state,
                "Telegram 会话未登录，请选择扫码或手机号登录。",
            ))?;
            to_value(login)
        }
        "restore" => {
            let config = parse_config(request)?;
            let _guard = lock_ops();
            crate::sync_v5::reset_engine();
            if let Some(old) = take_state() {
                old.handle.quit();
            }
            let state = runtime().block_on(build_state(config))?;
            *state_slot()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&state));
            let app = load_app_state(&state.config.data_dir);
            let channels: Vec<ChannelView> = app
                .channels
                .iter()
                .map(|channel| channel_view(channel, true))
                .collect();
            Ok(json!({
                "logged_in_hint": app.logged_in,
                "user_name": app.user_name,
                "user_username": app.user_username,
                "user_id": app.owner_user_id,
                "channel_mode": app.channel_mode,
                "channels": channels,
                "sync": app.sync,
            }))
        }
        "prepare_channels" => {
            let _guard = lock_ops();
            to_value(prepare_channels_sync()?)
        }
        "startup_sync" => {
            let _guard = lock_ops();
            to_value(startup_sync_sync()?)
        }
        "library_works" => {
            let _guard = lock_ops();
            to_value(library_works_sync()?)
        }
        "library_work_detail" => {
            let _guard = lock_ops();
            let work_id = request
                .get("work_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 work_id 参数。".to_string())?;
            to_value(library_work_detail_sync(work_id)?)
        }
        "library_audio" => {
            let _guard = lock_ops();
            to_value(library_audio_sync()?)
        }
        "library_audio_album" => {
            let _guard = lock_ops();
            let album_id = request
                .get("album_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 album_id 参数。".to_string())?;
            to_value(library_audio_album_sync(album_id)?)
        }
        "library_audio_tracks" => {
            let _guard = lock_ops();
            library_audio_tracks_sync()
        }
        "library_audio_lyrics" => {
            let _guard = lock_ops();
            let album_id = request
                .get("album_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 album_id 参数。".to_string())?;
            let track_index = request
                .get("track_index")
                .and_then(Value::as_u64)
                .ok_or_else(|| "缺少 track_index 参数。".to_string())?
                as usize;
            library_audio_lyrics_sync(album_id, track_index)
        }
        "cover_fetch" => {
            let _guard = lock_ops();
            let message_id = request
                .get("message_id")
                .and_then(Value::as_i64)
                .ok_or_else(|| "缺少 message_id 参数。".to_string())?;
            to_value(cover_fetch_sync(message_id)?)
        }
        "reader_unit_info" => {
            let _guard = lock_ops();
            let channel_id = request
                .get("channel_id")
                .and_then(Value::as_i64)
                .ok_or_else(|| "缺少 channel_id 参数。".to_string())?;
            let message_id = request
                .get("message_id")
                .and_then(Value::as_i64)
                .and_then(|value| i32::try_from(value).ok())
                .ok_or_else(|| "缺少 message_id 参数。".to_string())?;
            let path = request.get("path").and_then(Value::as_str);
            to_value(reader_unit_info_sync(channel_id, message_id, path)?)
        }
        "reader_page" => {
            let channel_id = request
                .get("channel_id")
                .and_then(Value::as_i64)
                .ok_or_else(|| "缺少 channel_id 参数。".to_string())?;
            let message_id = request
                .get("message_id")
                .and_then(Value::as_i64)
                .and_then(|value| i32::try_from(value).ok())
                .ok_or_else(|| "缺少 message_id 参数。".to_string())?;
            let page_index = request
                .get("page_index")
                .and_then(Value::as_u64)
                .ok_or_else(|| "缺少 page_index 参数。".to_string())?
                as usize;
            let path = request.get("path").and_then(Value::as_str);
            let foreground = request
                .get("foreground")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            to_value(reader_page_sync(
                channel_id,
                message_id,
                page_index,
                path,
                foreground,
            )?)
        }
        "cache_remote_pages_at" => cache_remote_pages_at_sync(request),
        "reader_download_unit" => {
            let _guard = lock_ops();
            to_value(reader_download_unit_sync(request)?)
        }
        "reader_downloaded_units" => {
            let _guard = lock_ops();
            to_value(reader_downloaded_units_sync()?)
        }
        "reader_delete_download" => {
            let _guard = lock_ops();
            let id = request
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 id 参数。".to_string())?;
            to_value(reader_delete_download_sync(id)?)
        }
        "reader_storage_usage" => {
            let _guard = lock_ops();
            to_value(reader_storage_usage_sync()?)
        }
        "session_cache_cleanup" => to_value(session_cache_cleanup_sync(request)?),
        "ai_sync_list" => {
            let _guard = lock_ops();
            to_value(ai_sync_list_sync()?)
        }
        "ai_sync_fetch" => {
            let _guard = lock_ops();
            let message_id = request
                .get("message_id")
                .and_then(Value::as_i64)
                .and_then(|value| i32::try_from(value).ok())
                .ok_or_else(|| "缺少 message_id 参数。".to_string())?;
            to_value(ai_sync_fetch_sync(message_id)?)
        }
        "video_remote_list" => {
            let _guard = lock_ops();
            to_value(video_remote_list_sync()?)
        }
        "video_cover_fetch" => {
            let message_id = request
                .get("message_id")
                .and_then(Value::as_i64)
                .and_then(|value| i32::try_from(value).ok())
                .ok_or_else(|| "缺少 message_id 参数。".to_string())?;
            to_value(video_cover_fetch_sync(message_id)?)
        }
        "video_cover_upload" => {
            let _guard = lock_ops();
            let key = request
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 key 参数。".to_string())?;
            let image_path = request
                .get("image_path")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 image_path 参数。".to_string())?;
            let old_message_id = request
                .get("old_message_id")
                .and_then(Value::as_i64)
                .and_then(|value| i32::try_from(value).ok());
            to_value(video_cover_upload_sync(
                key.to_string(),
                image_path.to_string(),
                old_message_id,
            )?)
        }
        "video_transfer_stats" => Ok(json!({
            "network_bytes": VIDEO_HTTP_NETWORK_BYTES.load(AtomicOrdering::Relaxed),
        })),
        "video_remote_buffer_stats" => {
            let stats = video_http_active_stats_slot()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            match stats {
                Some(stats) => Ok(json!({
                    "active": true,
                    "total_bytes": stats.total_bytes,
                    "total_blocks": stats.total_blocks,
                    "cached_bytes": stats.cached_bytes.load(AtomicOrdering::Relaxed),
                    "cached_blocks": stats.cached_blocks.load(AtomicOrdering::Relaxed),
                    "network_bytes": stats.network_bytes.load(AtomicOrdering::Relaxed),
                    "prefetch_done": stats.prefetch_done.load(AtomicOrdering::Relaxed),
                    "prefetch_total": stats.prefetch_total.load(AtomicOrdering::Relaxed),
                    "prefetch_failed": stats.prefetch_failed.load(AtomicOrdering::Relaxed),
                    "timeout_ms": stats.timeout_ms(),
                    "rate_bytes_per_sec": stats.rate_bytes_per_sec(),
                })),
                None => Ok(json!({ "active": false })),
            }
        }
        "video_remote_download" => {
            let _guard = lock_ops();
            to_value(video_remote_download_sync(request)?)
        }
        "video_remote_open" => {
            let _guard = lock_ops();
            to_value(video_remote_open_sync(request)?)
        }
        "video_remote_close" => {
            let _guard = lock_ops();
            to_value(video_remote_close_sync()?)
        }
        "audio_stream_open" => audio_stream_open_sync(request),
        "audio_stream_prefetch" => audio_stream_prefetch_sync(request),
        "audio_stream_close" => audio_stream_close_sync(),
        "audio_download_track" => audio_download_track_sync(request),
        "audio_cache_clear" => audio_cache_clear_sync(),
        "audio_covers_fetch" => {
            let _guard = lock_ops();
            audio_covers_fetch_sync()
        }
        "status" => {
            let state = current_state()?;
            let _guard = lock_ops();
            let login = runtime().block_on(current_login_state(
                &state,
                "Telegram 会话未登录，请选择扫码或手机号登录。",
            ))?;
            to_value(login)
        }
        "qr_start" | "qr_poll" => {
            let _guard = lock_ops();
            let state = current_state()?;
            let login = runtime().block_on(export_qr_state(&state))?;
            to_value(login)
        }
        "phone_start" => {
            let phone = request.get("phone").and_then(Value::as_str).unwrap_or("");
            let _guard = lock_ops();
            to_value(phone_start(phone)?)
        }
        "phone_code" => {
            let code = request.get("code").and_then(Value::as_str).unwrap_or("");
            let _guard = lock_ops();
            to_value(phone_code(code)?)
        }
        "password_submit" => {
            let password = request
                .get("password")
                .and_then(Value::as_str)
                .unwrap_or("");
            let _guard = lock_ops();
            to_value(submit_password(password)?)
        }
        "logout" => {
            let _guard = lock_ops();
            to_value(logout()?)
        }
        "channel_check" => {
            let link = request.get("link").and_then(Value::as_str).unwrap_or("");
            let _guard = lock_ops();
            let result = runtime().block_on(check_channel(link))?;
            to_value(result)
        }
        "managed_channels" => {
            let _guard = lock_ops();
            to_value(check_managed_channels_sync()?)
        }
        other => Err(format!("未知 action：{other}")),
    }
}

/// 供 C ABI/Swift 调用的 JSON 命令入口。
///
/// 请求格式：`{"action":"..."}`；返回 `{"ok":true,"data":...}` 或
/// `{"ok":false,"error":"..."}`。详见 `ios/WenmanApp` 的 Swift 封装。
pub fn invoke(request_json: &str) -> String {
    let result = (|| -> Result<Value, String> {
        let request: Value = serde_json::from_str(request_json)
            .map_err(|error| format!("请求 JSON 无效：{error}"))?;
        handle_action(&request)
    })();

    match result {
        Ok(data) => json!({"ok": true, "data": data}).to_string(),
        Err(error) => json!({"ok": false, "error": error}).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let name_bytes = name.as_bytes();
            let local_offset = out.len() as u32;
            out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            central.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }
        let central_offset = out.len() as u32;
        let central_size = central.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&central_size.to_le_bytes());
        out.extend_from_slice(&central_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn reads_local_cbz_pages_in_natural_order() {
        let jpg = [0xffu8, 0xd8, 0xff, 0xe0, 1, 2, 3];
        let png = [0x89u8, 0x50, 0x4e, 0x47, 1, 2, 3, 4];
        let zip = stored_zip(&[("10.jpg", &jpg), ("2.jpg", &png), ("readme.txt", b"ignore")]);
        let path = std::env::temp_dir().join(format!(
            "wenman-engine-local-cbz-{}.cbz",
            std::process::id()
        ));
        std::fs::write(&path, &zip).unwrap();

        let (size, entries, _file_name) = local_zip_entries(&path).unwrap();
        assert_eq!(size, zip.len() as u64);
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["2.jpg", "10.jpg"]
        );
        assert_eq!(
            fetch_page_by_entry_local(&path, &entries[0]).unwrap(),
            png.to_vec()
        );
        assert_eq!(
            fetch_page_by_entry_local(&path, &entries[1]).unwrap(),
            jpg.to_vec()
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn sorts_zip_pages_naturally() {
        assert_eq!(natural_cmp("page2.jpg", "page10.jpg"), Ordering::Less);
        assert_eq!(natural_cmp("2.jpg", "10.jpg"), Ordering::Less);
        assert_eq!(natural_cmp("a10", "a2"), Ordering::Greater);
    }

    #[test]
    fn decodes_deflate_zip_payloads() {
        use std::io::Write;

        let png = [0x89u8, 0x50, 0x4e, 0x47, 1, 2, 3, 4, 5, 6, 7, 8];
        let mut encoder =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&png).unwrap();
        let compressed = encoder.finish().unwrap();

        assert_eq!(
            decode_zip_page_payload(8, &compressed).unwrap(),
            png.to_vec()
        );
        assert!(decode_zip_page_payload(7, &compressed).is_err());
    }

    #[test]
    fn parses_public_username_links() {
        assert_eq!(
            parse_channel_link("https://t.me/wenman_test/123").unwrap(),
            ParsedChannelLink::Username("wenman_test".to_string())
        );
        assert_eq!(
            parse_channel_link("@wenman_test").unwrap(),
            ParsedChannelLink::Username("wenman_test".to_string())
        );
        assert_eq!(
            parse_channel_link("t.me/s/wenman_test").unwrap(),
            ParsedChannelLink::Username("wenman_test".to_string())
        );
    }

    #[test]
    fn parses_private_links() {
        assert_eq!(
            parse_channel_link("https://t.me/c/123456789/42").unwrap(),
            ParsedChannelLink::Private {
                bare_id: 123_456_789
            }
        );
    }

    #[test]
    fn marks_invite_links() {
        assert_eq!(
            parse_channel_link("https://t.me/joinchat/abc").unwrap(),
            ParsedChannelLink::Invite
        );
        assert_eq!(
            parse_channel_link("https://t.me/+abc").unwrap(),
            ParsedChannelLink::Invite
        );
    }

    #[test]
    fn normalizes_proxy_urls() {
        assert_eq!(normalize_proxy(None).unwrap(), None);
        assert_eq!(
            normalize_proxy(Some("socks5h://127.0.0.1:1080")).unwrap(),
            Some("socks5://127.0.0.1:1080".to_string())
        );
        assert_eq!(
            normalize_proxy(Some("http://127.0.0.1:7890")).unwrap(),
            Some("http://127.0.0.1:7890".to_string())
        );
        assert!(normalize_proxy(Some("https://127.0.0.1:7890")).is_err());
    }

    #[test]
    fn parses_ai_sync_captions() {
        let item = ai_sync_item_from_caption(
            7,
            "WENMAN-AISYNC {\"kind\":\"chapter\",\"projectId\":\"project-1\",\"chapterId\":\"chapter-2\",\"no\":3,\"title\":\"章节\",\"device\":\"phone\",\"updatedAt\":123,\"hash\":\"hash\"}",
        )
        .unwrap();
        assert_eq!(item.message_id, 7);
        assert_eq!(item.kind, "chapter");
        assert_eq!(item.project_id, "project-1");
        assert_eq!(item.chapter_id.as_deref(), Some("chapter-2"));
        assert_eq!(item.chapter_no, Some(3));
        assert_eq!(item.title, "章节");
        assert_eq!(item.device, "phone");
        assert_eq!(item.updated_at, 123);
        assert_eq!(item.hash, "hash");
        assert!(ai_sync_item_from_caption(1, "普通消息").is_none());
        assert!(ai_sync_item_from_caption(1, "WENMAN-AISYNC {\"kind\":\"unknown\"}").is_none());
    }

    #[test]
    fn parses_remote_video_captions() {
        let candidate = video_remote_candidate(
            9,
            "文漫视频 · 测试视频 · doc#42 · part 2/3",
            100,
            Some(5.0),
            Some((1920, 1080)),
            None,
        );
        assert_eq!(candidate.key, "doc:42");
        assert_eq!(candidate.title, "测试视频");
        assert_eq!(candidate.part_no, 1);
        assert_eq!(candidate.total_parts, 3);
        assert_eq!(candidate.message_id, 9);
        assert_eq!(candidate.size, 100);
        assert_eq!(candidate.width, Some(1920));
        assert_eq!(candidate.height, Some(1080));

        let legacy =
            video_remote_candidate(12, "文漫视频 · 旧视频 · video#5", 50, None, None, None);
        assert_eq!(legacy.key, "video:5");
        assert_eq!(legacy.title, "旧视频");
        assert_eq!(legacy.part_no, 0);

        let by_document = video_remote_candidate(
            13,
            "文漫视频 · 只有文档号的旧视频",
            50,
            None,
            None,
            Some(4960862474430581077),
        );
        assert_eq!(by_document.key, "doc:4960862474430581077");

        let grouped_part = video_remote_candidate(
            14,
            "文漫视频 · 没有文档号的分片 · part 1/2",
            50,
            None,
            None,
            Some(4960862474430581077),
        );
        assert_eq!(grouped_part.key, "msg:14");
    }

    #[test]
    fn groups_remote_video_parts_and_detects_gaps() {
        let candidate = |part_no: i64, message_id: i32, title: &str| VideoRemoteCandidate {
            key: "doc:1".to_string(),
            title: title.to_string(),
            part_no,
            total_parts: 2,
            message_id,
            size: 10,
            duration_secs: Some(1.0),
            width: Some(1280),
            height: Some(720),
        };
        let items =
            group_video_candidates(vec![candidate(1, 11, "第二片"), candidate(0, 10, "第一片")]);
        assert_eq!(items.len(), 1);
        assert!(items[0].complete);
        assert_eq!(items[0].title, "第一片");
        assert_eq!(items[0].parts.len(), 2);
        assert_eq!(items[0].parts[0].message_id, 10);
        assert_eq!(items[0].parts[1].message_id, 11);
        assert_eq!(items[0].newest_message_id, 11);

        let incomplete = group_video_candidates(vec![candidate(0, 10, "第一片")]);
        assert_eq!(incomplete.len(), 1);
        assert!(!incomplete[0].complete);
        assert_eq!(incomplete[0].total_parts, 2);
    }

    #[test]
    fn parses_video_http_ranges() {
        assert_eq!(parse_video_http_range(None, 100), VideoHttpRange::Full);
        assert_eq!(
            parse_video_http_range(Some("bytes=0-9"), 100),
            VideoHttpRange::Partial(0, 9)
        );
        assert_eq!(
            parse_video_http_range(Some("bytes=90-"), 100),
            VideoHttpRange::Partial(90, 99)
        );
        assert_eq!(
            parse_video_http_range(Some("bytes=-10"), 100),
            VideoHttpRange::Partial(90, 99)
        );
        assert_eq!(
            parse_video_http_range(Some("bytes=95-200"), 100),
            VideoHttpRange::Partial(95, 99)
        );
        assert_eq!(
            parse_video_http_range(Some("bytes=100-"), 100),
            VideoHttpRange::Unsatisfiable
        );
        assert_eq!(
            parse_video_http_range(Some("bytes=5-1"), 100),
            VideoHttpRange::Unsatisfiable
        );
        assert_eq!(
            parse_video_http_range(Some("bytes=0-"), 0),
            VideoHttpRange::Unsatisfiable
        );
    }

    #[test]
    fn maps_video_content_types() {
        assert_eq!(video_content_type_for_name(Some("clip.mp4")), "video/mp4");
        assert_eq!(
            video_content_type_for_name(Some("clip.MOV")),
            "video/quicktime"
        );
        assert_eq!(video_content_type_for_name(Some("clip.webm")), "video/webm");
        assert_eq!(
            video_content_type_for_name(None),
            "application/octet-stream"
        );
    }

    #[test]
    fn maps_video_item_keys_to_meta_cover_keys() {
        assert_eq!(video_meta_cover_key("doc:42"), Some("doc#42".to_string()));
        assert_eq!(video_meta_cover_key("video:7"), Some("video#7".to_string()));
        assert_eq!(video_meta_cover_key("msg:9"), None);
        assert!(valid_video_cover_key("doc#42"));
        assert!(valid_video_cover_key("video#7"));
        assert!(!valid_video_cover_key("msg:9"));
        assert!(!valid_video_cover_key("doc#"));
    }

    #[test]
    fn prefetches_tail_blocks_before_head_blocks() {
        let total = VIDEO_HTTP_BLOCK_BYTES * 1000;
        let indices = video_http_prefetch_indices(total);
        assert_eq!(indices.len(), 36);
        assert_eq!(indices[0], 999);
        assert_eq!(indices[31], 968);
        assert_eq!(&indices[32..], &[0, 1, 2, 3]);
        assert_eq!(video_http_prefetch_indices(100), vec![0]);
        assert!(video_http_prefetch_indices(0).is_empty());
        assert_eq!(
            video_http_block_len(VIDEO_HTTP_BLOCK_BYTES + 100, 0),
            VIDEO_HTTP_BLOCK_BYTES as usize
        );
        assert_eq!(video_http_block_len(VIDEO_HTTP_BLOCK_BYTES + 100, 1), 100);
        assert_eq!(video_http_block_len(VIDEO_HTTP_BLOCK_BYTES + 100, 2), 0);
    }

    #[test]
    fn adaptive_video_timeout_widens_for_slow_source() {
        let stats = VideoHttpStats::new(VIDEO_HTTP_BLOCK_BYTES * 10, 0, 0);
        assert_eq!(stats.block_timeout(), Duration::from_secs(120));
        stats.record_network_transfer(VIDEO_HTTP_BLOCK_BYTES as usize, Duration::from_secs(100));
        assert!(stats.block_timeout() > Duration::from_secs(120));
        assert!(stats.block_timeout() <= Duration::from_secs(300));
        assert!(stats.rate_bytes_per_sec() > 0);
    }
}
