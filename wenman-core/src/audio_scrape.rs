//! 音频元数据刮削（桌面端用；参考 MusicTag 的来源与匹配方式，用 Rust 独立实现）。
//!
//! 当前接 QQ 音乐 / 网易云音乐 / 酷狗音乐：搜索、发行年份、流派、专辑/艺人、封面、歌词。
//! 这里只负责“搜到候选并选出一个匹配”；写数据库、写文件标签由桌面层完成。

use std::path::Path;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::audio_validation::normalize_song_part;

const QQ_SEARCH_URL: &str = "https://u.y.qq.com/cgi-bin/musicu.fcg";
const QQ_LEGACY_SEARCH_URL: &str = "https://c.y.qq.com/soso/fcgi-bin/client_search_cp";
const QQ_LYRIC_URL: &str = "https://c.y.qq.com/lyric/fcgi-bin/fcg_query_lyric_new.fcg";
const QQ_COVER_SIZES: &[u32] = &[1500, 800, 500, 300];
const QQ_REFERER: &str = "https://i.y.qq.com/";
const NETEASE_SEARCH_URL: &str = "https://music.163.com/api/search/get/web";
const NETEASE_ALBUM_URL: &str = "https://music.163.com/api/v1/album";
const NETEASE_LYRIC_URL: &str = "https://music.163.com/api/song/lyric";
const KUGOU_SEARCH_URL: &str = "http://mobilecdn.kugou.com/api/v3/search/song";
const KUGOU_ALBUM_INFO_URL: &str = "http://mobilecdn.kugou.com/api/v3/album/info";
const KUGOU_LYRIC_URL: &str = "https://m3ws.kugou.com/api/v1/krc/get_krc";
const KUGOU_COVER_SIZES: &[u32] = &[1500, 1000, 800, 480, 400, 240];
const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36";
const QQ_CALLBACK: &str = "MusicJsonCallback";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AudioScrapeInput {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub file_name: String,
    #[serde(default)]
    pub duration_secs: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AudioScrapeCandidate {
    pub source: String,
    pub source_id: String,
    pub source_mid: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_mid: Option<String>,
    pub year: Option<u32>,
    pub genre: Option<String>,
    pub track_no: Option<u32>,
    pub disc_no: Option<u32>,
    pub duration_secs: Option<f64>,
    pub cover_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioScrapeMatch {
    pub candidate: AudioScrapeCandidate,
    pub score: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AudioScrapeDetail {
    #[serde(default)]
    pub cover_bytes: Option<Vec<u8>>,
    #[serde(default)]
    pub cover_mime: Option<String>,
    #[serde(default)]
    pub lyrics: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioScrapeResult {
    pub match_: AudioScrapeMatch,
    pub cover_source: Option<AudioScrapeCandidate>,
    pub cover_bytes: Option<Vec<u8>>,
    pub cover_mime: Option<String>,
    pub lyrics: Option<String>,
    #[serde(default)]
    pub search_errors: Vec<String>,
    pub candidates: Vec<AudioScrapeCandidate>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AudioSearchOutcome {
    pub candidates: Vec<AudioScrapeCandidate>,
    pub source_errors: Vec<String>,
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(20))
        .user_agent(USER_AGENT)
        .build()
}

fn wait_for_slot(
    slot: &'static OnceLock<Mutex<Option<Instant>>>,
    gap: Duration,
) {
    let mut guard = match slot.get_or_init(|| Mutex::new(None)).lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(previous) = *guard {
        let next = previous + gap;
        let now = Instant::now();
        if now < next {
            std::thread::sleep(next - now);
        }
    }
    *guard = Some(Instant::now());
}

static QQ_LAST_REQUEST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
static NETEASE_LAST_REQUEST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
static KUGOU_LAST_REQUEST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

fn qq_throttle() {
    wait_for_slot(&QQ_LAST_REQUEST, Duration::from_millis(1000));
}

fn netease_throttle() {
    wait_for_slot(&NETEASE_LAST_REQUEST, Duration::from_millis(250));
}

fn kugou_throttle() {
    wait_for_slot(&KUGOU_LAST_REQUEST, Duration::from_millis(250));
}

fn netease_real_ip() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos ^ COUNTER.fetch_add(1, Ordering::Relaxed).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    format!("112.88.{}.{}", (mixed >> 8) & 0xff, mixed & 0xff)
}

fn read_response(response: ureq::Response) -> Result<String> {
    let mut text = String::new();
    response
        .into_reader()
        .read_to_string(&mut text)
        .context("读取 HTTP 响应失败")?;
    Ok(text)
}

fn clean_text(value: Option<&str>) -> String {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .unwrap_or_default()
}

/// 从文件名提取可用的搜索词。仅用于标签缺失时兜底；
/// 数据库里的 title/artist 一旦存在就优先用数据库值。
fn filename_parts(file_name: &str) -> (String, String) {
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or(file_name)
        .trim();
    // 去掉开头的 "08. " / "01 - " 之类的曲号。
    let stem = stem
        .trim_start_matches(|ch: char| ch.is_ascii_digit())
        .trim_start_matches(['.', ' ', '-', '_', '、'])
        .trim();
    (stem.to_string(), String::new())
}

fn search_title_and_artist(input: &AudioScrapeInput) -> (String, String) {
    let title = clean_text(input.title.as_deref());
    let artist = clean_text(input.artist.as_deref());
    if !title.is_empty() {
        return (title, artist);
    }
    let (file_title, file_artist) = filename_parts(&input.file_name);
    (
        file_title,
        if artist.is_empty() {
            file_artist
        } else {
            artist
        },
    )
}

fn build_query(input: &AudioScrapeInput) -> String {
    let (title, artist) = search_title_and_artist(input);
    let album = clean_text(input.album.as_deref());
    let mut parts = Vec::new();
    if !title.is_empty() {
        parts.push(title);
    }
    if !artist.is_empty() {
        parts.push(artist);
    }
    if !album.is_empty() && album != "未知专辑" {
        parts.push(album);
    }
    parts.join(" ")
}

fn html_unescape(text: &str) -> String {
    // QQ 返回的标题/歌词偶尔带 HTML 实体，只处理常见的几种。
    let mut out = text
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'");
    // 少数情况下是数字实体；不认识的保留原样。
    let mut result = String::with_capacity(out.len());
    let mut rest = out.as_str();
    while let Some(start) = rest.find("&#") {
        result.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find(';') else {
            result.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let entity = &after[..end];
        let parsed = if let Some(hex) = entity.strip_prefix('x').or_else(|| entity.strip_prefix('X')) {
            u32::from_str_radix(hex, 16).ok()
        } else {
            entity.parse::<u32>().ok()
        };
        match parsed.and_then(char::from_u32) {
            Some(ch) => result.push(ch),
            None => {
                result.push_str("&#");
                result.push_str(entity);
                result.push(';');
            }
        }
        rest = &after[end + 1..];
    }
    result.push_str(rest);
    out = result;
    out
}

fn parse_year(value: Option<&str>) -> Option<u32> {
    let text = value?.trim();
    if text.len() < 4 {
        return None;
    }
    let year = text[..4].parse::<u32>().ok()?;
    (1800..=2100).contains(&year).then_some(year)
}

/// QQ 的 genre 字段是数字；按 MusicTag 的已知映射转成可读名称。
fn qq_genre_name(id: i64) -> Option<&'static str> {
    match id {
        1 => Some("Pop"),
        2 => Some("Classical"),
        3 => Some("Jazz"),
        15 => Some("Blues"),
        19 => Some("Country"),
        20 => Some("Dance"),
        21 => Some("Easy Listening"),
        22 => Some("Electronic"),
        23 => Some("Folk"),
        27 => Some("Latin"),
        28 => Some("Metal"),
        31 => Some("New Age"),
        33 => Some("R&B"),
        34 => Some("Rap"),
        36 => Some("Rock"),
        37 => Some("Soundtrack"),
        39 => Some("World Music"),
        50 => Some("Alternative"),
        65 => Some("Religious"),
        _ => None,
    }
}

fn json_str(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(html_unescape)
        .unwrap_or_default()
}

fn parse_qq_candidate(song: &Value) -> Option<AudioScrapeCandidate> {
    let source_id = song
        .get("id")
        .and_then(|value| {
            value
                .as_i64()
                .map(|number| number.to_string())
                .or_else(|| value.as_str().map(str::to_string))
        })
        .unwrap_or_default();
    let mid = json_str(song, "mid");
    if source_id.is_empty() || mid.is_empty() {
        return None;
    }
    let title = {
        let title = json_str(song, "title");
        if title.is_empty() {
            json_str(song, "name")
        } else {
            title
        }
    };
    if title.is_empty() {
        return None;
    }
    let artists = song
        .get("singer")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    item.get("name")
                        .and_then(Value::as_str)
                        .map(html_unescape)
                        .filter(|name| !name.trim().is_empty())
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let artist = artists.join(" / ");
    let album = song.get("album").cloned().unwrap_or(Value::Null);
    let album_name = json_str(&album, "name");
    let album_mid = json_str(&album, "mid");
    let album_mid = (!album_mid.is_empty()).then_some(album_mid);
    let genre = song
        .get("genre")
        .and_then(Value::as_i64)
        .and_then(qq_genre_name)
        .map(str::to_string);
    let track_no = song
        .get("index_album")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .map(|value| value as u32);
    let disc_no = song
        .get("index_cd")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .map(|value| value as u32);
    let cover_url = album_mid
        .as_deref()
        .map(|mid| qq_cover_url(mid, QQ_COVER_SIZES[0]));
    Some(AudioScrapeCandidate {
        source: "qq".to_string(),
        source_id,
        source_mid: mid,
        title,
        artist,
        album: album_name,
        album_mid,
        year: parse_year(song.get("time_public").and_then(Value::as_str)),
        genre,
        track_no,
        disc_no,
        duration_secs: song
            .get("interval")
            .and_then(Value::as_f64)
            .filter(|value| *value > 0.0),
        cover_url,
    })
}

fn qq_cover_url(album_mid: &str, size: u32) -> String {
    format!("https://y.qq.com/music/photo_new/T002R{size}x{size}M000{album_mid}.jpg")
}

fn search_qq_once(agent: &ureq::Agent, query: &str, limit: usize) -> Result<Vec<AudioScrapeCandidate>> {
    let body = serde_json::json!({
        "req_0": {
            "method": "DoSearchForQQMusicDesktop",
            "module": "music.search.SearchCgiService",
            "param": {
                "search_type": 0,
                "query": query,
                "page_num": 1,
                "num_per_page": limit,
            }
        }
    });
    qq_throttle();
    let response = agent
        .post(QQ_SEARCH_URL)
        .set("Content-Type", "application/json")
        .set("Referer", QQ_REFERER)
        .set("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
        .send_string(&body.to_string())
        .context("请求 QQ 音乐搜索失败")?;
    let text = read_response(response)?;
    let root: Value = serde_json::from_str(&text).context("QQ 音乐搜索返回不是 JSON")?;
    let Some(req) = root.get("req_0") else {
        bail!("QQ 音乐搜索响应缺少 req_0");
    };
    if let Some(code) = req.get("code").and_then(Value::as_i64) {
        if code != 0 {
            bail!("QQ 音乐搜索返回错误码 {code}");
        }
    }
    let songs = req
        .pointer("/data/body/song/list")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(songs.iter().filter_map(parse_qq_candidate).collect())
}

/// QQ 的传统搜索接口。新版接口限流（2001）时用这个兜底，字段结构足够写标签。
fn search_qq_legacy_once(
    agent: &ureq::Agent,
    query: &str,
    limit: usize,
) -> Result<Vec<AudioScrapeCandidate>> {
    qq_throttle();
    let response = agent
        .get(QQ_LEGACY_SEARCH_URL)
        .query("w", query)
        .query("p", "1")
        .query("n", &limit.to_string())
        .query("format", "json")
        .query("cr", "1")
        .query("new_json", "1")
        .set("Referer", "https://y.qq.com/")
        .set("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
        .call()
        .context("请求 QQ 音乐备用搜索失败")?;
    let text = read_response(response)?;
    let root: Value = serde_json::from_str(&text).context("QQ 音乐备用搜索返回不是 JSON")?;
    if let Some(code) = root.get("code").and_then(Value::as_i64) {
        if code != 0 {
            bail!("QQ 音乐备用搜索返回错误码 {code}");
        }
    }
    let songs = root
        .pointer("/data/song/list")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(songs.iter().filter_map(parse_qq_candidate).collect())
}

fn search_qq_with_fallback_once(
    agent: &ureq::Agent,
    query: &str,
    limit: usize,
) -> Result<Vec<AudioScrapeCandidate>> {
    match search_qq_once(agent, query, limit) {
        Ok(candidates) if !candidates.is_empty() => Ok(candidates),
        Ok(candidates) => match search_qq_legacy_once(agent, query, limit) {
            Ok(legacy) if !legacy.is_empty() => Ok(legacy),
            Ok(_) => Ok(candidates),
            Err(_) => Ok(candidates),
        },
        Err(primary_error) => match search_qq_legacy_once(agent, query, limit) {
            Ok(legacy) => Ok(legacy),
            Err(legacy_error) => bail!(
                "QQ 音乐搜索失败：{primary_error}；备用搜索也失败：{legacy_error}"
            ),
        },
    }
}

/// 搜索 QQ 音乐。先带专辑搜索（如果有），没有结果再去掉专辑搜一次。
pub fn search_qq(input: &AudioScrapeInput, limit: usize) -> Result<Vec<AudioScrapeCandidate>> {
    let agent = agent();
    let limit = limit.max(1).min(20);
    let query = build_query(input);
    if query.trim().is_empty() {
        bail!("没有可搜索的标题/文件名");
    }
    let mut candidates = search_qq_with_fallback_once(&agent, &query, limit)?;
    if candidates.is_empty() {
        let (title, artist) = search_title_and_artist(input);
        let fallback = format!("{title} {artist}").trim().to_string();
        if !fallback.is_empty() && fallback != query {
            candidates = search_qq_with_fallback_once(&agent, &fallback, limit)?;
        }
    }
    // 同一个 mid 只保留一次。
    let mut seen = std::collections::HashSet::new();
    candidates.retain(|candidate| seen.insert(candidate.source_mid.clone()));
    Ok(candidates)
}

fn json_scalar_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => html_unescape(text.trim()),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

fn json_text(value: &Value, key: &str) -> String {
    json_scalar_string(value.get(key))
}

/// NetEase 的 `publishTime` 是毫秒时间戳；只用它推出四位年份。
fn year_from_unix_ms(ms: i64) -> Option<u32> {
    if ms <= 0 {
        return None;
    }
    let days = ms.div_euclid(86_400_000);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 }.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    (1800..=2100)
        .contains(&year)
        .then_some(year as u32)
}

fn parse_netease_candidate(song: &Value) -> Option<AudioScrapeCandidate> {
    let source_id = json_scalar_string(song.get("id"));
    if source_id.is_empty() {
        return None;
    }
    let title = json_text(song, "name");
    if title.is_empty() {
        return None;
    }
    let artists = song
        .get("artists")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let name = json_text(item, "name");
                    (!name.trim().is_empty()).then_some(name)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let album = song.get("album").cloned().unwrap_or(Value::Null);
    let album_name = json_text(&album, "name");
    let album_mid = json_scalar_string(album.get("id"));
    let album_mid = (!album_mid.is_empty() && album_mid != "0").then_some(album_mid);
    let year = album
        .get("publishTime")
        .and_then(Value::as_i64)
        .and_then(year_from_unix_ms);
    Some(AudioScrapeCandidate {
        source: "netease".to_string(),
        source_id: source_id.clone(),
        source_mid: source_id,
        title,
        artist: artists.join(" / "),
        album: album_name,
        album_mid,
        year,
        genre: None,
        track_no: None,
        disc_no: None,
        duration_secs: song
            .get("duration")
            .and_then(Value::as_f64)
            .map(|millis| millis / 1000.0)
            .filter(|seconds| *seconds > 0.0),
        cover_url: None,
    })
}

fn search_netease_once(
    agent: &ureq::Agent,
    query: &str,
    limit: usize,
) -> Result<Vec<AudioScrapeCandidate>> {
    for attempt in 0..3 {
        netease_throttle();
        let response = agent
            .get(NETEASE_SEARCH_URL)
            .query("s", query)
            .query("type", "1")
            .query("limit", &limit.to_string())
            .query("offset", "0")
            .query("total", "true")
            .set("Referer", "https://music.163.com/")
            .set("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
            .set("X-Real-IP", &netease_real_ip())
            .call()
            .context("请求网易云音乐搜索失败")?;
        let text = read_response(response)?;
        let root: Value = serde_json::from_str(&text).context("网易云音乐搜索返回不是 JSON")?;
        if let Some(code) = root.get("code").and_then(Value::as_i64) {
            if code != 200 {
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(300));
                    continue;
                }
                bail!("网易云音乐搜索返回错误码 {code}");
            }
        }
        // 个别 IP 会被网易云当成境外请求，result 变成加密字符串而不是对象；换 IP 再试。
        if !matches!(root.get("result"), Some(Value::Object(_))) {
            if attempt < 2 {
                std::thread::sleep(Duration::from_millis(300));
                continue;
            }
            bail!("网易云音乐搜索返回了异常结果（已重试 3 次）");
        }
        let songs = root
            .pointer("/result/songs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        return Ok(songs.iter().filter_map(parse_netease_candidate).collect());
    }
    bail!("网易云音乐搜索失败")
}

pub fn search_netease(
    input: &AudioScrapeInput,
    limit: usize,
) -> Result<Vec<AudioScrapeCandidate>> {
    let agent = agent();
    let limit = limit.max(1).min(30);
    let query = build_query(input);
    if query.trim().is_empty() {
        bail!("没有可搜索的标题/文件名");
    }
    let mut candidates = search_netease_once(&agent, &query, limit)?;
    if candidates.is_empty() {
        let (title, artist) = search_title_and_artist(input);
        let fallback = format!("{title} {artist}").trim().to_string();
        if !fallback.is_empty() && fallback != query {
            candidates = search_netease_once(&agent, &fallback, limit)?;
        }
    }
    let mut seen = std::collections::HashSet::new();
    candidates.retain(|candidate| seen.insert(candidate.source_mid.clone()));
    Ok(candidates)
}

fn parse_kugou_candidate(song: &Value) -> Option<AudioScrapeCandidate> {
    let audio_id = json_scalar_string(song.get("audio_id"));
    let hash = json_text(song, "hash");
    if audio_id.is_empty() || hash.is_empty() {
        return None;
    }
    let title = json_text(song, "songname");
    if title.is_empty() {
        return None;
    }
    let album_id = json_scalar_string(song.get("album_id"));
    let album_mid = (!album_id.is_empty() && album_id != "0").then_some(album_id);
    Some(AudioScrapeCandidate {
        source: "kugou".to_string(),
        source_id: audio_id,
        source_mid: hash,
        title,
        artist: json_text(song, "singername"),
        album: json_text(song, "album_name"),
        album_mid,
        year: None,
        genre: None,
        track_no: None,
        disc_no: None,
        duration_secs: song
            .get("duration")
            .and_then(Value::as_f64)
            .filter(|seconds| *seconds > 0.0),
        cover_url: None,
    })
}

fn search_kugou_once(
    agent: &ureq::Agent,
    query: &str,
    limit: usize,
) -> Result<Vec<AudioScrapeCandidate>> {
    kugou_throttle();
    let response = agent
        .get(KUGOU_SEARCH_URL)
        .query("format", "json")
        .query("keyword", query)
        .query("page", "1")
        .query("pagesize", &limit.to_string())
        .query("showtype", "1")
        .set("Referer", "https://www.kugou.com/")
        .set("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
        .call()
        .context("请求酷狗音乐搜索失败")?;
    let text = read_response(response)?;
    let root: Value = serde_json::from_str(&text).context("酷狗音乐搜索返回不是 JSON")?;
    if let Some(status) = root.get("status").and_then(Value::as_i64) {
        if status != 1 {
            bail!("酷狗音乐搜索返回 status={status}");
        }
    }
    let songs = root
        .pointer("/data/info")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(songs.iter().filter_map(parse_kugou_candidate).collect())
}

pub fn search_kugou(
    input: &AudioScrapeInput,
    limit: usize,
) -> Result<Vec<AudioScrapeCandidate>> {
    let agent = agent();
    let limit = limit.max(1).min(20);
    let query = build_query(input);
    if query.trim().is_empty() {
        bail!("没有可搜索的标题/文件名");
    }
    let mut candidates = search_kugou_once(&agent, &query, limit)?;
    if candidates.is_empty() {
        let (title, artist) = search_title_and_artist(input);
        let fallback = format!("{title} {artist}").trim().to_string();
        if !fallback.is_empty() && fallback != query {
            candidates = search_kugou_once(&agent, &fallback, limit)?;
        }
    }
    let mut seen = std::collections::HashSet::new();
    candidates.retain(|candidate| seen.insert(candidate.source_mid.clone()));
    Ok(candidates)
}

/// 多来源搜索：任一来源失败不影响其他来源，错误通过 `source_errors` 返回。
pub fn search_all(input: &AudioScrapeInput, limit: usize) -> AudioSearchOutcome {
    let mut outcome = AudioSearchOutcome::default();
    let sources: [(&str, fn(&AudioScrapeInput, usize) -> Result<Vec<AudioScrapeCandidate>>); 3] = [
        ("QQ", search_qq),
        ("网易云", search_netease),
        ("酷狗", search_kugou),
    ];
    for (name, search) in sources {
        match search(input, limit) {
            Ok(candidates) => outcome.candidates.extend(candidates),
            Err(error) => outcome.source_errors.push(format!("{name}: {error}")),
        }
    }
    outcome
}

fn text_similarity(left: &str, right: &str) -> f64 {
    let left = normalize_song_part(left);
    let right = normalize_song_part(right);
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }
    if left == right {
        return 1.0;
    }
    strsim::normalized_levenshtein(&left, &right)
}

/// 去掉括号里的版本说明。用于判断候选是不是“原版”而不是 Live/Remix。
fn base_title(title: &str) -> String {
    let mut out = String::new();
    let mut depth = 0u32;
    for ch in title.chars() {
        match ch {
            '(' | '（' | '[' | '【' => depth += 1,
            ')' | '）' | ']' | '】' => {
                if depth > 0 {
                    depth -= 1;
                }
            }
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out.trim()
        .trim_end_matches(['-', '–', '—', ' '])
        .trim()
        .to_string()
}

fn bracket_texts(title: &str) -> String {
    let mut out = String::new();
    let mut depth = 0u32;
    for ch in title.chars() {
        match ch {
            '(' | '（' | '[' | '【' => {
                depth += 1;
                if depth == 1 {
                    out.push(' ');
                }
            }
            ')' | '）' | ']' | '】' => depth = depth.saturating_sub(1),
            _ if depth > 0 => out.push(ch),
            _ => {}
        }
    }
    out.to_lowercase()
}

fn is_derivative_title(title: &str) -> bool {
    let brackets = bracket_texts(title);
    let lower = title.to_lowercase();
    let bracket_keywords = [
        "live", "remix", "dj", "edit", "instrumental", "伴奏", "翻唱", "现场", "演唱会",
        "片段", "试听", "demo", "acoustic", "cover", "混音", "纯音乐",
    ];
    let whole_keywords = ["现场", "演唱会", "翻唱", "伴奏", "试听"];
    bracket_keywords.iter().any(|word| brackets.contains(word))
        || whole_keywords.iter().any(|word| lower.contains(word))
}

/// 选择“初始版本”的封面候选：
/// 1. 同一首歌、同一歌手、有封面；
/// 2. 非 Live/Remix/DJ 等衍生版优先；
/// 3. 发行年份最早优先（无年份的排最后）；
/// 4. 同年份再按与当前文件的匹配分排序。
fn candidate_has_cover(candidate: &AudioScrapeCandidate) -> bool {
    matches!(candidate.source.as_str(), "qq" | "netease" | "kugou")
        && candidate
            .album_mid
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
}

fn select_initial_cover_candidates(
    input: &AudioScrapeInput,
    candidates: &[AudioScrapeCandidate],
) -> Vec<AudioScrapeCandidate> {
    let (title, artist) = search_title_and_artist(input);
    let target_base = base_title(&title);
    let artist = artist.trim();
    let mut pool = candidates
        .iter()
        .filter(|candidate| {
            if !candidate_has_cover(candidate) {
                return false;
            }
            if !target_base.trim().is_empty()
                && text_similarity(&target_base, &base_title(&candidate.title)) < 0.8
            {
                return false;
            }
            if !artist.is_empty() && text_similarity(artist, &candidate.artist) < 0.6 {
                return false;
            }
            true
        })
        .cloned()
        .collect::<Vec<_>>();
    if pool.is_empty() {
        return Vec::new();
    }
    let non_derivative = pool
        .iter()
        .filter(|candidate| !is_derivative_title(&candidate.title))
        .cloned()
        .collect::<Vec<_>>();
    if !non_derivative.is_empty() {
        pool = non_derivative;
    }
    let dated = pool
        .iter()
        .filter(|candidate| candidate.year.is_some())
        .cloned()
        .collect::<Vec<_>>();
    if !dated.is_empty() {
        let earliest = dated.iter().filter_map(|candidate| candidate.year).min();
        if let Some(earliest) = earliest {
            pool = dated
                .into_iter()
                .filter(|candidate| candidate.year == Some(earliest))
                .collect();
        }
    }
    pool.sort_by(|left, right| {
        score_candidate(input, right)
            .partial_cmp(&score_candidate(input, left))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    // 只对最早发行版本的前几个来源做画质比较，避免网络请求无限膨胀。
    pool.truncate(6);
    pool
}

fn select_initial_cover_candidate(
    input: &AudioScrapeInput,
    candidates: &[AudioScrapeCandidate],
) -> Option<AudioScrapeCandidate> {
    select_initial_cover_candidates(input, candidates).into_iter().next()
}

fn duration_score(input: Option<f64>, candidate: Option<f64>) -> f64 {
    let (Some(input), Some(candidate)) = (input, candidate) else {
        return 0.0;
    };
    let diff = (input - candidate).abs();
    if diff <= 1.0 {
        15.0
    } else if diff <= 2.0 {
        12.0
    } else if diff <= 4.0 {
        7.0
    } else if diff <= 8.0 {
        2.0
    } else {
        0.0
    }
}

pub fn score_candidate(input: &AudioScrapeInput, candidate: &AudioScrapeCandidate) -> f64 {
    let (input_title, input_artist) = search_title_and_artist(input);
    let input_album = clean_text(input.album.as_deref());
    let title_score = text_similarity(&input_title, &candidate.title) * 60.0;
    let artist_similarity = if input_artist.is_empty() {
        None
    } else {
        Some(text_similarity(&input_artist, &candidate.artist))
    };
    if artist_similarity.is_some_and(|similarity| similarity < 0.2) {
        // 标题/专辑/时长都很像但艺人完全对不上时，多半是翻唱或同名曲；宁可判不匹配也不要错填。
        return 0.0;
    }
    let artist_score = artist_similarity.unwrap_or(0.0) * 25.0;
    let year_bonus = if candidate.year.is_some() { 3.0 } else { 0.0 };
    let genre_bonus = if candidate
        .genre
        .as_deref()
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
    {
        3.0
    } else {
        0.0
    };
    let album_score = if input_album.is_empty() {
        0.0
    } else {
        text_similarity(&input_album, &candidate.album) * 10.0
    };
    title_score
        + artist_score
        + album_score
        + duration_score(input.duration_secs, candidate.duration_secs)
        + year_bonus
        + genre_bonus
}

pub fn rank_candidates(input: &AudioScrapeInput, candidates: &[AudioScrapeCandidate]) -> Vec<AudioScrapeMatch> {
    let mut ranked = candidates
        .iter()
        .cloned()
        .map(|candidate| AudioScrapeMatch {
            score: score_candidate(input, &candidate),
            candidate,
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                candidate_metadata_count(&right.candidate)
                    .cmp(&candidate_metadata_count(&left.candidate))
            })
            .then_with(|| source_priority(&left.candidate).cmp(&source_priority(&right.candidate)))
    });
    ranked
}

fn candidate_metadata_count(candidate: &AudioScrapeCandidate) -> u8 {
    [
        candidate.year.is_some(),
        candidate.genre.is_some(),
        candidate.album_mid.is_some(),
        candidate.duration_secs.is_some(),
    ]
    .into_iter()
    .filter(|present| *present)
    .count() as u8
}

fn source_priority(candidate: &AudioScrapeCandidate) -> u8 {
    match candidate.source.as_str() {
        "qq" => 0,
        "netease" => 1,
        "kugou" => 2,
        _ => 3,
    }
}

/// 取最高分候选。分数过低时不返回，避免给明显错误的歌乱写标签。
pub fn pick_best(input: &AudioScrapeInput, candidates: &[AudioScrapeCandidate]) -> Option<AudioScrapeMatch> {
    let mut matched = rank_candidates(input, candidates)
        .into_iter()
        .next()
        .filter(|matched| matched.score >= 45.0)?;
    merge_missing_metadata(&mut matched.candidate, candidates);
    matched.score = score_candidate(input, &matched.candidate);
    Some(matched)
}

/// 同一张专辑/同一首歌的其他来源补空缺字段（主要是 QQ 有 genre、网易云没有）。
fn merge_missing_metadata(
    target: &mut AudioScrapeCandidate,
    candidates: &[AudioScrapeCandidate],
) {
    let target_base = base_title(&target.title);
    let target_album = clean_text(Some(target.album.as_str()));
    for candidate in candidates {
        if candidate.source == target.source && candidate.source_mid == target.source_mid {
            continue;
        }
        if text_similarity(&target_base, &base_title(&candidate.title)) < 0.8 {
            continue;
        }
        if text_similarity(&target.artist, &candidate.artist) < 0.6 {
            continue;
        }
        let candidate_album = clean_text(Some(candidate.album.as_str()));
        if !target_album.is_empty()
            && !candidate_album.is_empty()
            && text_similarity(&target_album, &candidate_album) < 0.8
        {
            continue;
        }
        if target.year.is_none() {
            target.year = candidate.year;
        }
        if target.genre.is_none() {
            target.genre = candidate.genre.clone();
        }
        if target.track_no.is_none() {
            target.track_no = candidate.track_no;
        }
        if target.disc_no.is_none() {
            target.disc_no = candidate.disc_no;
        }
        if target.year.is_some()
            && target.genre.is_some()
            && target.track_no.is_some()
            && target.disc_no.is_some()
        {
            break;
        }
    }
}

fn decode_lyric_payload(response_body: &str) -> Option<String> {
    let trimmed = response_body.trim();
    let open = trimmed.find('(')?;
    let close = trimmed.rfind(')')?;
    if close <= open {
        return None;
    }
    let json: Value = serde_json::from_str(&trimmed[open + 1..close]).ok()?;
    let encoded = json.get("lyric").and_then(Value::as_str).unwrap_or("").trim();
    if encoded.is_empty() || encoded == "null" {
        return None;
    }
    let text = if encoded.starts_with('[') {
        encoded.to_string()
    } else {
        String::from_utf8(base64::engine::general_purpose::STANDARD.decode(encoded).ok()?).ok()?
    };
    let text = html_unescape(&text);
    if text.trim().is_empty() || is_placeholder_lyric(&text) {
        return None;
    }
    Some(text)
}

fn is_placeholder_lyric(text: &str) -> bool {
    let text = text.trim();
    text.contains("暂时没有歌词")
        || text.contains("未经著作权人许可")
        || text.contains("未经许可")
        || text.contains("不得翻唱或使用")
}

pub fn fetch_qq_lyrics(candidate: &AudioScrapeCandidate) -> Result<Option<String>> {
    if candidate.source != "qq" || candidate.source_mid.trim().is_empty() {
        return Ok(None);
    }
    let agent = agent();
    let response = agent
        .get(QQ_LYRIC_URL)
        .query("songmid", candidate.source_mid.trim())
        .query("g_tk", "5381")
        .query("jsonpCallback", QQ_CALLBACK)
        .query("format", "jsonp")
        .set("Referer", "https://y.qq.com/")
        .set("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
        .call()
        .context("请求 QQ 音乐歌词失败")?;
    let text = read_response(response)?;
    Ok(decode_lyric_payload(&text))
}

fn fetch_image_bytes(
    agent: &ureq::Agent,
    url: &str,
    referer: &str,
) -> Result<Option<(Vec<u8>, String)>> {
    let response = agent
        .get(url)
        .set("Referer", referer)
        .set("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
        .call()
        .context("下载封面失败")?;
    if let Some(length) = response
        .header("Content-Length")
        .and_then(|value| value.parse::<u64>().ok())
    {
        if length > 30 * 1024 * 1024 {
            bail!("封面过大：{length} 字节");
        }
    }
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(30 * 1024 * 1024)
        .read_to_end(&mut bytes)
        .context("读取封面失败")?;
    if bytes.is_empty() || bytes.len() >= 30 * 1024 * 1024 {
        bail!("封面为空或过大");
    }
    let Some(mime) = image_mime(&bytes) else {
        bail!("封面不是可识别的 JPEG/PNG");
    };
    Ok(Some((bytes, mime.to_string())))
}

fn fetch_netease_album_pic(agent: &ureq::Agent, album_id: &str) -> Result<Option<String>> {
    let url = format!("{NETEASE_ALBUM_URL}/{album_id}");
    let response = agent
        .get(&url)
        .set("Referer", "https://music.163.com/")
        .set("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
        .set("X-Real-IP", &netease_real_ip())
        .call()
        .context("请求网易云专辑信息失败")?;
    let text = read_response(response)?;
    let root: Value = serde_json::from_str(&text).context("网易云专辑信息返回不是 JSON")?;
    let pic = root
        .pointer("/album/picUrl")
        .or_else(|| root.get("picUrl"))
        .or_else(|| root.pointer("/songs/0/al/picUrl"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    Ok((!pic.is_empty()).then_some(pic))
}

pub fn fetch_netease_lyrics(candidate: &AudioScrapeCandidate) -> Result<Option<String>> {
    if candidate.source != "netease" || candidate.source_id.trim().is_empty() {
        return Ok(None);
    }
    let agent = agent();
    let response = agent
        .get(NETEASE_LYRIC_URL)
        .query("id", candidate.source_id.trim())
        .query("lv", "1")
        .query("kv", "1")
        .query("tv", "-1")
        .query("os", "pc")
        .set("Referer", "https://music.163.com/")
        .set("X-Real-IP", &netease_real_ip())
        .call()
        .context("请求网易云歌词失败")?;
    let text = read_response(response)?;
    let root: Value = serde_json::from_str(&text).context("网易云歌词返回不是 JSON")?;
    let lyric = root
        .pointer("/lrc/lyric")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if lyric.is_empty() || is_placeholder_lyric(&lyric) {
        return Ok(None);
    }
    Ok(Some(html_unescape(&lyric)))
}

fn fetch_kugou_album_info(agent: &ureq::Agent, album_id: &str) -> Result<Option<Value>> {
    let response = agent
        .get(KUGOU_ALBUM_INFO_URL)
        .query("albumid", album_id)
        .query("format", "json")
        .set("Referer", "https://www.kugou.com/")
        .call()
        .context("请求酷狗专辑信息失败")?;
    let text = read_response(response)?;
    let root: Value = serde_json::from_str(&text).context("酷狗专辑信息返回不是 JSON")?;
    Ok(root.get("data").cloned())
}

fn kugou_album_year(album_info: &Value) -> Option<u32> {
    album_info
        .get("publishtime")
        .and_then(Value::as_str)
        .and_then(|value| parse_year(Some(value)))
}

pub fn fetch_kugou_lyrics(candidate: &AudioScrapeCandidate) -> Result<Option<String>> {
    if candidate.source != "kugou" || candidate.source_mid.trim().is_empty() {
        return Ok(None);
    }
    let title = candidate.title.trim();
    let artist = candidate.artist.trim();
    let keyword = if !title.is_empty() && !artist.is_empty() {
        format!("{title} - {artist}")
    } else if !title.is_empty() {
        title.to_string()
    } else {
        artist.to_string()
    };
    let timelength = candidate
        .duration_secs
        .map(|seconds| (seconds * 1000.0).round() as i64)
        .unwrap_or(0)
        .to_string();
    let agent = agent();
    let response = agent
        .get(KUGOU_LYRIC_URL)
        .query("keyword", &keyword)
        .query("hash", candidate.source_mid.trim())
        .query("timelength", &timelength)
        .set("Referer", "https://www.kugou.com/")
        .set("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
        .call()
        .context("请求酷狗歌词失败")?;
    let text = read_response(response)?;
    let root: Value = serde_json::from_str(&text).context("酷狗歌词返回不是 JSON")?;
    let lyric = root
        .pointer("/data/lrc")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if lyric.is_empty() || is_placeholder_lyric(&lyric) {
        return Ok(None);
    }
    Ok(Some(html_unescape(&lyric)))
}

fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
        Some("image/png")
    } else {
        None
    }
}

pub fn fetch_qq_cover(candidate: &AudioScrapeCandidate) -> Result<Option<(Vec<u8>, String)>> {
    let Some(album_mid) = candidate.album_mid.as_deref().filter(|mid| !mid.trim().is_empty()) else {
        return Ok(None);
    };
    let agent = agent();
    let mut last_error: Option<String> = None;
    for size in QQ_COVER_SIZES {
        let url = qq_cover_url(album_mid, *size);
        let response = match agent
            .get(&url)
            .set("Referer", "https://y.qq.com/")
            .call()
        {
            Ok(response) => response,
            Err(error) => {
                last_error = Some(format!("{size}x{size}: {error}"));
                continue;
            }
        };
        if let Some(length) = response
            .header("Content-Length")
            .and_then(|value| value.parse::<u64>().ok())
        {
            if length > 30 * 1024 * 1024 {
                last_error = Some(format!("{size}x{size}: 封面过大（{length} 字节）"));
                continue;
            }
        }
        let mut bytes = Vec::new();
        if let Err(error) = response
            .into_reader()
            .take(30 * 1024 * 1024)
            .read_to_end(&mut bytes)
        {
            last_error = Some(format!("{size}x{size}: 读取失败：{error}"));
            continue;
        }
        if bytes.is_empty() || bytes.len() >= 30 * 1024 * 1024 {
            last_error = Some(format!("{size}x{size}: 封面为空或过大"));
            continue;
        }
        let Some(mime) = image_mime(&bytes) else {
            last_error = Some(format!("{size}x{size}: 不是可识别的 JPEG/PNG"));
            continue;
        };
        return Ok(Some((bytes, mime.to_string())));
    }
    if let Some(error) = last_error {
        bail!("QQ 音乐封面下载失败：{error}");
    }
    Ok(None)
}

pub fn fetch_netease_cover(candidate: &AudioScrapeCandidate) -> Result<Option<(Vec<u8>, String)>> {
    let Some(album_id) = candidate.album_mid.as_deref().filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    let agent = agent();
    let Some(pic_url) = fetch_netease_album_pic(&agent, album_id.trim())? else {
        return Ok(None);
    };
    let separator = if pic_url.contains('?') { '&' } else { '?' };
    let high = format!("{pic_url}{separator}param=2000y2000");
    let mut last_error = None;
    for url in [high.as_str(), pic_url.as_str()] {
        match fetch_image_bytes(&agent, url, "https://music.163.com/") {
            Ok(Some(image)) => return Ok(Some(image)),
            Ok(None) => {}
            Err(error) => last_error = Some(error.to_string()),
        }
    }
    if let Some(error) = last_error {
        bail!("网易云封面下载失败：{error}");
    }
    Ok(None)
}

pub fn fetch_kugou_cover(candidate: &AudioScrapeCandidate) -> Result<Option<(Vec<u8>, String)>> {
    let Some(album_id) = candidate.album_mid.as_deref().filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    let agent = agent();
    let Some(info) = fetch_kugou_album_info(&agent, album_id.trim())? else {
        return Ok(None);
    };
    let template = info
        .get("imgurl")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if template.is_empty() {
        return Ok(None);
    }
    let urls = if template.contains("{size}") {
        KUGOU_COVER_SIZES
            .iter()
            .map(|size| template.replace("{size}", &size.to_string()))
            .collect::<Vec<_>>()
    } else {
        vec![template]
    };
    let mut last_error = None;
    for url in urls {
        match fetch_image_bytes(&agent, &url, "https://www.kugou.com/") {
            Ok(Some(image)) => return Ok(Some(image)),
            Ok(None) => {}
            Err(error) => last_error = Some(error.to_string()),
        }
    }
    if let Some(error) = last_error {
        bail!("酷狗封面下载失败：{error}");
    }
    Ok(None)
}

pub fn fetch_cover(candidate: &AudioScrapeCandidate) -> Result<Option<(Vec<u8>, String)>> {
    match candidate.source.as_str() {
        "qq" => fetch_qq_cover(candidate),
        "netease" => fetch_netease_cover(candidate),
        "kugou" => fetch_kugou_cover(candidate),
        _ => Ok(None),
    }
}

pub fn fetch_lyrics(candidate: &AudioScrapeCandidate) -> Result<Option<String>> {
    match candidate.source.as_str() {
        "qq" => fetch_qq_lyrics(candidate),
        "netease" => fetch_netease_lyrics(candidate),
        "kugou" => fetch_kugou_lyrics(candidate),
        _ => Ok(None),
    }
}

fn image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]) && bytes.len() >= 24 {
        let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
        let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
        return Some((width, height));
    }
    if !bytes.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut index = 2usize;
    while index + 9 < bytes.len() {
        if bytes[index] != 0xFF {
            index += 1;
            continue;
        }
        let marker = bytes[index + 1];
        index += 2;
        if marker == 0xD8 || marker == 0xD9 {
            continue;
        }
        let length = u16::from_be_bytes([bytes[index], bytes[index + 1]]) as usize;
        if matches!(marker, 0xC0 | 0xC1 | 0xC2) {
            let height = u16::from_be_bytes([bytes[index + 3], bytes[index + 4]]) as u32;
            let width = u16::from_be_bytes([bytes[index + 5], bytes[index + 6]]) as u32;
            return Some((width, height));
        }
        if length < 2 {
            return None;
        }
        index += length;
    }
    None
}

fn consider_cover_candidate(
    candidate: &AudioScrapeCandidate,
    tried: &mut std::collections::HashSet<(String, String)>,
    best: &mut Option<(u64, u64, Vec<u8>, String, AudioScrapeCandidate)>,
    last_error: &mut Option<String>,
) {
    if !tried.insert((candidate.source.clone(), candidate.source_mid.clone())) {
        return;
    }
    match fetch_cover(candidate) {
        Ok(Some((bytes, mime))) => {
            let dimensions = image_dimensions(&bytes).unwrap_or((0, 0));
            let score = (
                dimensions.0 as u64 * dimensions.1 as u64,
                bytes.len() as u64,
            );
            if best
                .as_ref()
                .map(|entry| score > (entry.0, entry.1))
                .unwrap_or(true)
            {
                *best = Some((score.0, score.1, bytes, mime, candidate.clone()));
            }
        }
        Ok(None) => {}
        Err(error) => {
            if last_error.is_none() {
                *last_error = Some(error.to_string());
            }
        }
    }
}

/// 搜一首并取最高分候选；可选下载封面和歌词。
pub fn scrape(
    input: &AudioScrapeInput,
    download_cover: bool,
    download_lyrics: bool,
) -> Result<Option<AudioScrapeResult>> {
    let audio_search = search_all(input, 10);
    let mut search_errors = audio_search.source_errors;
    let mut candidates = audio_search.candidates;
    if candidates.is_empty() {
        if !search_errors.is_empty() {
            bail!("所有来源搜索失败：{}", search_errors.join("；"));
        }
        return Ok(None);
    }
    let Some(mut matched) = pick_best(input, &candidates) else {
        return Ok(None);
    };
    // 酷狗搜索不带发行年份；只有它成为最终候选时再补一次专辑信息，避免每首歌都多打一轮。
    if matched.candidate.source == "kugou" && matched.candidate.year.is_none() {
        if let Some(album_id) = matched
            .candidate
            .album_mid
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            if let Ok(Some(info)) = fetch_kugou_album_info(&agent(), album_id.trim()) {
                if let Some(year) = kugou_album_year(&info) {
                    matched.candidate.year = Some(year);
                    for candidate in candidates.iter_mut() {
                        if candidate.source == matched.candidate.source
                            && candidate.source_mid == matched.candidate.source_mid
                        {
                            candidate.year = Some(year);
                        }
                    }
                }
            }
        }
    }
    let mut cover_bytes = None;
    let mut cover_mime = None;
    let mut cover_source = None;
    if download_cover {
        // 元数据候选按当前文件专辑匹配；封面单独挑“初始版本”：
        // 如果搜索时带了专辑，再按“标题 + 歌手”在所有来源搜一次，找到最早发行的原版。
        let mut cover_candidates = candidates.clone();
        if !clean_text(input.album.as_deref()).is_empty() {
            let mut cover_input = input.clone();
            cover_input.album = None;
            let extra = search_all(&cover_input, 20);
            search_errors.extend(
                extra
                    .source_errors
                    .into_iter()
                    .map(|error| format!("封面搜索 {error}")),
            );
            let mut seen = cover_candidates
                .iter()
                .map(|candidate| (candidate.source.clone(), candidate.source_mid.clone()))
                .collect::<std::collections::HashSet<_>>();
            for candidate in extra.candidates {
                if seen.insert((candidate.source.clone(), candidate.source_mid.clone())) {
                    cover_candidates.push(candidate);
                }
            }
        }
        let mut cover_group = select_initial_cover_candidates(input, &cover_candidates);
        if cover_group.is_empty() {
            cover_group.push(matched.candidate.clone());
        }
        let mut tried = std::collections::HashSet::new();
        let mut best: Option<(u64, u64, Vec<u8>, String, AudioScrapeCandidate)> = None;
        let mut last_error = None;
        for candidate in cover_group.iter() {
            consider_cover_candidate(candidate, &mut tried, &mut best, &mut last_error);
        }
        // 初始版本组都失败/没封面时，至少尝试当前匹配候选。
        consider_cover_candidate(
            &matched.candidate,
            &mut tried,
            &mut best,
            &mut last_error,
        );
        if let Some((_, _, bytes, mime, source)) = best {
            cover_bytes = Some(bytes);
            cover_mime = Some(mime);
            cover_source = Some(source);
        } else if let Some(error) = last_error {
            bail!("封面下载失败：{error}");
        }
    }
    let lyrics = if download_lyrics {
        self::fetch_lyrics(&matched.candidate)?
    } else {
        None
    };
    Ok(Some(AudioScrapeResult {
        match_: matched,
        cover_source,
        cover_bytes,
        cover_mime,
        lyrics,
        search_errors,
        candidates,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(title: &str, artist: &str, album: &str, duration: f64) -> AudioScrapeCandidate {
        AudioScrapeCandidate {
            source: "qq".to_string(),
            source_id: "1".to_string(),
            source_mid: "m".to_string(),
            title: title.to_string(),
            artist: artist.to_string(),
            album: album.to_string(),
            duration_secs: Some(duration),
            ..Default::default()
        }
    }

    #[test]
    fn filename_fallback_splits_artist_and_title() {
        assert_eq!(
            filename_parts("08. 孙燕姿 - 天黑黑.flac"),
            ("孙燕姿 - 天黑黑".to_string(), String::new())
        );
        assert_eq!(
            filename_parts("Martin Garrix-Animals (Original Mix).flac"),
            ("Martin Garrix-Animals (Original Mix)".to_string(), String::new())
        );
        assert_eq!(
            filename_parts("无人制胜进行曲 - 李旭昊.flac"),
            ("无人制胜进行曲 - 李旭昊".to_string(), String::new())
        );
    }

    #[test]
    fn matching_prefers_title_artist_and_duration() {
        let input = AudioScrapeInput {
            title: Some("天黑黑".to_string()),
            artist: Some("孙燕姿".to_string()),
            album: Some("The Moment".to_string()),
            duration_secs: Some(237.3),
            ..Default::default()
        };
        let wrong = candidate("天黑黑 (Live)", "孙燕姿", "START 世界巡回演唱会 CD", 303.0);
        let right = candidate("天黑黑", "孙燕姿", "The Moment", 235.0);
        let ranked = rank_candidates(&input, &[wrong, right]);
        assert_eq!(ranked[0].candidate.album, "The Moment");
        assert!(ranked[0].score >= 45.0);
    }

    #[test]
    fn rejects_unrelated_artist_even_with_matching_title_and_album() {
        let input = AudioScrapeInput {
            title: Some("白鸟过河滩".to_string()),
            artist: Some("虚研社".to_string()),
            album: Some("白鸟过河滩".to_string()),
            duration_secs: Some(216.0),
            ..Default::default()
        };
        let wrong_artist = candidate("白鸟过河滩", "meika明夏", "白鸟过河滩", 216.0);
        assert!(pick_best(&input, &[wrong_artist]).is_none());
    }

    #[test]
    fn picks_best_candidate_then_merges_genre_from_same_album_source() {
        let input = AudioScrapeInput {
            title: Some("天黑黑".to_string()),
            artist: Some("孙燕姿".to_string()),
            album: Some("The Moment".to_string()),
            duration_secs: Some(237.3),
            ..Default::default()
        };
        let mut netease = candidate("天黑黑", "孙燕姿", "The Moment", 236.0);
        netease.source = "netease".to_string();
        netease.source_mid = "netease-1".to_string();
        netease.year = Some(2003);
        let mut qq = candidate("天黑黑", "孙燕姿", "The Moment", 235.0);
        qq.source = "qq".to_string();
        qq.source_mid = "qq-1".to_string();
        qq.year = Some(2003);
        qq.genre = Some("Pop".to_string());
        let best = pick_best(&input, &[netease, qq]).expect("应匹配");
        assert_eq!(best.candidate.source, "netease");
        assert_eq!(best.candidate.genre.as_deref(), Some("Pop"));
    }

    #[test]
    fn lyric_placeholder_is_ignored() {
        assert!(is_placeholder_lyric("未经许可,不得翻唱或使用"));
        assert!(is_placeholder_lyric("[00:00:00]暂时没有歌词，请欣赏"));
        assert!(!is_placeholder_lyric("[00:00.00]天黑黑 - 孙燕姿"));
    }

    #[test]
    fn html_entities_are_decoded() {
        assert_eq!(html_unescape("A &amp; B &#39;x&#x4E2D;"), "A & B 'x中");
    }

    #[test]
    fn initial_cover_prefers_earliest_original_version() {
        let input = AudioScrapeInput {
            title: Some("天黑黑".to_string()),
            artist: Some("孙燕姿".to_string()),
            album: Some("The Moment".to_string()),
            duration_secs: Some(237.3),
            ..Default::default()
        };
        let mut original = candidate("天黑黑", "孙燕姿", "孙燕姿同名专辑", 236.0);
        original.year = Some(2000);
        original.album_mid = Some("original-2000".to_string());
        let mut live = candidate("天黑黑 (Live)", "孙燕姿", "演唱会", 235.0);
        live.year = Some(1999);
        live.album_mid = Some("live-1999".to_string());
        let mut later = candidate("天黑黑", "孙燕姿", "The Moment", 235.0);
        later.year = Some(2003);
        later.album_mid = Some("moment-2003".to_string());
        let mut other_artist = candidate("天黑黑", "其他歌手", "其他专辑", 236.0);
        other_artist.year = Some(1990);
        other_artist.album_mid = Some("other-1990".to_string());
        let selected =
            select_initial_cover_candidate(&input, &[later, live, original, other_artist])
                .expect("应有初始版本封面");
        assert_eq!(selected.album, "孙燕姿同名专辑");
        assert_eq!(selected.year, Some(2000));
        assert_eq!(base_title("天黑黑 (Live)"), "天黑黑");
        assert!(is_derivative_title("天黑黑 (Live)"));
        assert!(!is_derivative_title("天黑黑"));
    }

    #[test]
    #[ignore = "访问 QQ 音乐公网接口；只在联网手工验证时运行"]
    fn network_scrape_qq_known_song() {
        let input = AudioScrapeInput {
            title: Some("天黑黑".to_string()),
            artist: Some("孙燕姿".to_string()),
            album: Some("The Moment".to_string()),
            duration_secs: Some(237.3),
            ..Default::default()
        };
        let result = scrape(&input, true, true).expect("scrape").expect("match");
        assert_eq!(result.match_.candidate.title, "天黑黑");
        assert_eq!(result.match_.candidate.album, "The Moment");
        let cover_source = result.cover_source.expect("应有封面候选");
        assert_eq!(cover_source.year, Some(2000), "封面应取初始版本（2000 年同名专辑）");
        assert!(result.cover_bytes.is_some(), "应下载到封面");
        let lyrics = result.lyrics.unwrap_or_default();
        assert!(lyrics.contains("天黑黑"), "歌词应包含歌名，实际：{lyrics:.80}");
    }

    #[test]
    #[ignore = "真实曲库 100 首多来源搜索测试；WENMAN_BATCH_DB 指向数据库副本"]
    fn batch_real_library_100_sources() {
        use std::collections::HashMap;

        let db_path = std::env::var("WENMAN_BATCH_DB")
            .expect("需要 WENMAN_BATCH_DB 指向一份真实数据库副本");
        let requested = std::env::var("WENMAN_BATCH_COUNT")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(100);
        let out_path = std::env::var("WENMAN_BATCH_OUT").ok();
        let conn = crate::store::open_db(std::path::Path::new(&db_path))
            .expect("打开批量测试数据库副本");
        let mut statement = conn
            .prepare(
                "SELECT a.id, IFNULL(a.title, ''), IFNULL(a.artist, ''),
                        IFNULL(w.title, ''), a.duration_secs, IFNULL(a.file_name, '')
                 FROM audio_assets a
                 JOIN audio_works w ON w.id = a.audio_work_id
                 WHERE a.deleted_at IS NULL AND w.deleted_at IS NULL
                   AND TRIM(IFNULL(a.local_path, '')) <> ''
                   AND TRIM(IFNULL(a.title, '')) <> ''
                 ORDER BY a.id",
            )
            .expect("准备批量查询");
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<f64>>(4)?,
                    row.get::<_, String>(5)?,
                ))
            })
            .expect("执行批量查询")
            .filter_map(Result::ok)
            .collect::<Vec<_>>();
        assert!(!rows.is_empty(), "数据库副本里没有可测试的音频行");
        let total_rows = rows.len();
        let take = requested.min(total_rows).max(1);
        let selected = if take == total_rows {
            rows
        } else {
            (0..take)
                .map(|index| rows[(index * total_rows) / take].clone())
                .collect::<Vec<_>>()
        };

        let mut items = Vec::with_capacity(selected.len());
        let mut winner_counts: HashMap<String, usize> = HashMap::new();
        let mut source_available_counts: HashMap<String, usize> = HashMap::new();
        let mut matched_count = 0usize;
        let mut songs_with_source_errors = 0usize;

        for (index, (asset_id, title, artist, album, duration, file_name)) in
            selected.iter().enumerate()
        {
            let input = AudioScrapeInput {
                title: (!title.trim().is_empty()).then(|| title.clone()),
                artist: (!artist.trim().is_empty()).then(|| artist.clone()),
                album: (!album.trim().is_empty()).then(|| album.clone()),
                file_name: file_name.clone(),
                duration_secs: *duration,
            };
            let outcome = search_all(&input, 10);
            let qq_count = outcome
                .candidates
                .iter()
                .filter(|candidate| candidate.source == "qq")
                .count();
            let netease_count = outcome
                .candidates
                .iter()
                .filter(|candidate| candidate.source == "netease")
                .count();
            let kugou_count = outcome
                .candidates
                .iter()
                .filter(|candidate| candidate.source == "kugou")
                .count();
            if qq_count > 0 {
                *source_available_counts.entry("qq".to_string()).or_default() += 1;
            }
            if netease_count > 0 {
                *source_available_counts.entry("netease".to_string()).or_default() += 1;
            }
            if kugou_count > 0 {
                *source_available_counts.entry("kugou".to_string()).or_default() += 1;
            }
            let best = pick_best(&input, &outcome.candidates);
            let matched = if let Some(matched) = best.as_ref() {
                matched_count += 1;
                *winner_counts
                    .entry(matched.candidate.source.clone())
                    .or_default() += 1;
                Some(serde_json::json!({
                    "source": matched.candidate.source.clone(),
                    "title": matched.candidate.title.clone(),
                    "artist": matched.candidate.artist.clone(),
                    "album": matched.candidate.album.clone(),
                    "year": matched.candidate.year,
                    "genre": matched.candidate.genre.clone(),
                    "score": matched.score,
                }))
            } else {
                None
            };
            if !outcome.source_errors.is_empty() {
                songs_with_source_errors += 1;
            }
            items.push(serde_json::json!({
                "index": index,
                "asset_id": asset_id,
                "input": {
                    "title": input.title,
                    "artist": input.artist,
                    "album": input.album,
                    "duration_secs": input.duration_secs,
                    "file_name": input.file_name,
                },
                "candidate_count": outcome.candidates.len(),
                "source_candidate_counts": {
                    "qq": qq_count,
                    "netease": netease_count,
                    "kugou": kugou_count,
                },
                "matched": matched,
                "source_errors": outcome.source_errors,
            }));
            if (index + 1) % 10 == 0 || index + 1 == take {
                eprintln!(
                    "wenman batch scrape: {}/{} matched={}",
                    index + 1,
                    take,
                    matched_count
                );
            }
        }

        let report = serde_json::json!({
            "db": db_path,
            "available_assets": total_rows,
            "requested": requested,
            "tested": take,
            "matched": matched_count,
            "match_rate": if take == 0 { 0.0 } else { matched_count as f64 / take as f64 },
            "winner_counts": winner_counts,
            "source_available_counts": source_available_counts,
            "songs_with_source_errors": songs_with_source_errors,
            "items": items,
        });
        if let Some(path) = out_path {
            std::fs::write(
                &path,
                serde_json::to_string_pretty(&report).expect("序列化批量报告"),
            )
            .expect("写批量报告");
            eprintln!("wenman batch scrape report: {path}");
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "available_assets": total_rows,
                "requested": requested,
                "tested": take,
                "matched": matched_count,
                "match_rate": if take == 0 { 0.0 } else { matched_count as f64 / take as f64 },
                "winner_counts": report["winner_counts"],
                "source_available_counts": report["source_available_counts"],
                "songs_with_source_errors": songs_with_source_errors,
            }))
            .unwrap_or_default()
        );
        assert_eq!(report["tested"].as_u64(), Some(take as u64));
    }

    #[test]
    fn unix_ms_year_conversion_handles_known_netease_dates() {
        assert_eq!(year_from_unix_ms(960_480_000_000), Some(2000));
        assert_eq!(year_from_unix_ms(1_578_643_200_000), Some(2020));
        assert_eq!(year_from_unix_ms(0), None);
    }

    #[test]
    #[ignore = "访问 QQ/网易云/酷狗公网接口；验证每个来源的封面和歌词"]
    fn network_all_sources_cover_and_lyrics() {
        let input = AudioScrapeInput {
            title: Some("天黑黑".to_string()),
            artist: Some("孙燕姿".to_string()),
            duration_secs: Some(237.3),
            ..Default::default()
        };
        let outcome = search_all(&input, 10);
        assert!(
            outcome.source_errors.is_empty(),
            "搜索出现来源错误：{:?}",
            outcome.source_errors
        );
        for source in ["qq", "netease", "kugou"] {
            let candidates = outcome
                .candidates
                .iter()
                .filter(|candidate| candidate.source == source)
                .collect::<Vec<_>>();
            assert!(!candidates.is_empty(), "{source} 没返回候选");
            let candidate = candidates
                .iter()
                .copied()
                .find(|candidate| !is_derivative_title(&candidate.title))
                .unwrap_or_else(|| candidates[0]);
            let cover = fetch_cover(candidate)
                .unwrap_or_else(|error| panic!("{source} 封面失败：{error}"))
                .unwrap_or_else(|| panic!("{source} 没有封面"));
            let lyrics = fetch_lyrics(candidate)
                .unwrap_or_else(|error| panic!("{source} 歌词失败：{error}"))
                .unwrap_or_default();
            assert!(
                lyrics.contains("天黑黑"),
                "{source} 歌词里没有歌名：{lyrics:.120}"
            );
            eprintln!(
                "{source}: {} - {} / cover {} bytes / lyrics {} chars",
                candidate.artist,
                candidate.title,
                cover.0.len(),
                lyrics.chars().count()
            );
        }
    }
}
