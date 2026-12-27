//! Feature-gated Telegram transport built on grammers 0.10.
//!
//! Authentication/session creation is deliberately left to the embedding app:
//! construct an authorized `grammers_client::Client` (using the same login/session
//! flow as the main app) and wrap it with `TelegramTransport::new`.
//!
//! The transport caches the dialog/PeerRef mapping in memory. The sync protocol
//! stores only bare channel ids, so a cold process needs one dialog scan; after
//! that all sends/reads/edit/delete use the cached PeerRef instead of hammering
//! `messages.getDialogs` (which quickly triggers FLOOD_WAIT on real accounts).

use crate::error::{Result, SyncError};
use crate::model::{now_ms, task_file_domain, ChannelId, MessageId, TASK_PREFIX};
use crate::transport::{Message, MessageContent, Transport};
use grammers_client::message::InputMessage;
use grammers_client::peer::Peer;
use grammers_client::session::types::PeerRef;
use grammers_client::{tl, Client};
use std::collections::{BTreeMap, HashMap};
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::runtime::Runtime;

#[derive(Default)]
struct TransportCache {
    dialogs_loaded: bool,
    title_ids: HashMap<String, Vec<ChannelId>>,
    peers: HashMap<ChannelId, PeerRef>,
    files: HashMap<(ChannelId, MessageId), Vec<u8>>,
    cache_dir: Option<PathBuf>,
}

struct DialogEntry {
    id: ChannelId,
    title: String,
    peer: PeerRef,
}

pub struct TelegramTransport {
    client: Client,
    runtime: Runtime,
    cache: Arc<Mutex<TransportCache>>,
}

impl TelegramTransport {
    pub fn new(client: Client) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|error| SyncError::Transport(error.to_string()))?;
        Ok(Self {
            client,
            runtime,
            cache: Arc::new(Mutex::new(TransportCache::default())),
        })
    }

    pub fn with_cache_dir(client: Client, cache_dir: PathBuf) -> Result<Self> {
        let transport = Self::new(client)?;
        transport
            .cache
            .lock()
            .expect("telegram transport cache lock")
            .cache_dir = Some(cache_dir);
        Ok(transport)
    }

    fn run<F>(&self, future: F) -> Result<F::Output>
    where
        F: std::future::Future,
    {
        Ok(self.runtime.block_on(future))
    }

    fn remember_dialogs(&self, entries: Vec<DialogEntry>) {
        let mut cache = self.cache.lock().expect("telegram transport cache lock");
        cache.dialogs_loaded = true;
        cache.peers.clear();
        cache.title_ids.clear();
        for entry in entries {
            cache
                .title_ids
                .entry(entry.title)
                .or_default()
                .push(entry.id.clone());
            cache.peers.insert(entry.id, entry.peer);
        }
        for ids in cache.title_ids.values_mut() {
            ids.sort();
            ids.dedup();
        }
    }

    fn refresh_dialogs(&self) -> Result<()> {
        let client = self.client.clone();
        let entries = self.run(async move { scan_dialogs(&client).await })??;
        self.remember_dialogs(entries);
        Ok(())
    }

    fn ensure_dialogs_loaded(&self) -> Result<()> {
        if self
            .cache
            .lock()
            .expect("telegram transport cache lock")
            .dialogs_loaded
        {
            return Ok(());
        }
        self.refresh_dialogs()
    }

    fn find_channel_blocking(&self, title: &str) -> Result<Option<ChannelId>> {
        self.ensure_dialogs_loaded()?;
        let cache = self.cache.lock().expect("telegram transport cache lock");
        Ok(cache
            .title_ids
            .get(title)
            .and_then(|ids| ids.first())
            .cloned())
    }

    fn list_channels_blocking(&self, title: &str) -> Result<Vec<ChannelId>> {
        self.ensure_dialogs_loaded()?;
        let cache = self.cache.lock().expect("telegram transport cache lock");
        Ok(cache.title_ids.get(title).cloned().unwrap_or_default())
    }

    fn forget_channel(&self, channel: &ChannelId) {
        let mut cache = self.cache.lock().expect("telegram transport cache lock");
        cache.peers.remove(channel);
        for ids in cache.title_ids.values_mut() {
            ids.retain(|id| id != channel);
        }
    }

    fn resolve_peer_fast(&self, channel: &ChannelId) -> Result<PeerRef> {
        if let Some(peer) = self
            .cache
            .lock()
            .expect("telegram transport cache lock")
            .peers
            .get(channel)
            .cloned()
        {
            return Ok(peer);
        }
        self.ensure_dialogs_loaded()?;
        if let Some(peer) = self
            .cache
            .lock()
            .expect("telegram transport cache lock")
            .peers
            .get(channel)
            .cloned()
        {
            return Ok(peer);
        }
        // 其他设备可能在本次进程启动后新建了收件箱频道；缓存未命中时
        // 刷新一次 dialogs，避免长期运行的客户端永远看不到新频道。
        self.refresh_dialogs()?;
        self.cache
            .lock()
            .expect("telegram transport cache lock")
            .peers
            .get(channel)
            .cloned()
            .ok_or_else(|| SyncError::NotFound(format!("telegram channel {channel}")))
    }
}

impl Transport for TelegramTransport {
    fn device_record_edit_interval_ms(&self) -> i64 {
        // Telegram rate-limits edits of the same channel message; observed
        // FLOOD_WAIT_91 after many quick device-record writes in live tests.
        30_000
    }

    fn find_channel_by_title(&mut self, title: &str) -> Result<Option<ChannelId>> {
        self.find_channel_blocking(title)
    }

    fn create_channel(&mut self, title: &str, about: &str) -> Result<ChannelId> {
        let client = self.client.clone();
        let title_owned = title.to_string();
        let about_owned = about.to_string();
        self.run(async move {
            let request = tl::functions::channels::CreateChannel {
                broadcast: true,
                megagroup: false,
                for_import: false,
                forum: false,
                title: title_owned,
                about: about_owned,
                geo_point: None,
                address: None,
                ttl_period: None,
            };
            client
                .invoke(&request)
                .await
                .map_err(|error| SyncError::transport(format!("create channel: {error}")))
        })??;
        // A newly created channel may take a moment to appear in dialogs.
        // Refresh the cache after each probe; normal read/write paths never scan
        // dialogs again once the cache is warm.
        for _ in 0..12 {
            std::thread::sleep(Duration::from_secs(1));
            self.refresh_dialogs()?;
            if let Some(channel) = self.find_channel_blocking(title)? {
                return Ok(channel);
            }
        }
        Err(SyncError::transport(format!(
            "channel created but not visible in dialogs: {title}"
        )))
    }

    fn send_text(&mut self, channel: &ChannelId, text: &str) -> Result<MessageId> {
        let client = self.client.clone();
        let peer = self.resolve_peer_fast(channel)?;
        let text = text.to_string();
        self.run(async move {
            let message = client
                .send_message(peer, text)
                .await
                .map_err(|error| SyncError::transport(format!("send message: {error}")))?;
            Ok(message.id() as MessageId)
        })?
    }

    fn send_file(
        &mut self,
        channel: &ChannelId,
        name: &str,
        caption: &str,
        data: Vec<u8>,
    ) -> Result<MessageId> {
        let client = self.client.clone();
        let peer = self.resolve_peer_fast(channel)?;
        let name = name.to_string();
        let caption = caption.to_string();
        self.run(async move {
            let safe_name: String = name
                .chars()
                .map(|ch| {
                    if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
                        ch
                    } else {
                        '_'
                    }
                })
                .collect();
            // Android 上 `std::env::temp_dir()` 默认指向不可写的临时目录
            // （`/tmp`），大任务批次走 send_file 时会直接
            // `io error: Permission denied (os error 13)`，让 outbox 卡死。
            // 直接用内存 Cursor 上传，不再落临时文件。
            let size = data.len();
            let mut cursor = Cursor::new(data);
            let uploaded = client
                .upload_stream(&mut cursor, size, safe_name)
                .await
                .map_err(|error| SyncError::transport(format!("upload stream: {error}")))?;
            let message = client
                .send_message(peer, InputMessage::new().document(uploaded).text(caption))
                .await
                .map_err(|error| SyncError::transport(format!("send file: {error}")))?;
            Ok(message.id() as MessageId)
        })?
    }

    fn edit_text(&mut self, channel: &ChannelId, message_id: MessageId, text: &str) -> Result<()> {
        let client = self.client.clone();
        let peer = self.resolve_peer_fast(channel)?;
        let telegram_id = telegram_message_id(message_id)?;
        let text = text.to_string();
        self.run(async move {
            client
                .edit_message(peer, telegram_id, text)
                .await
                .map_err(|error| SyncError::transport(format!("edit message: {error}")))
        })?
    }

    fn delete_message(&mut self, channel: &ChannelId, message_id: MessageId) -> Result<()> {
        let client = self.client.clone();
        let peer = self.resolve_peer_fast(channel)?;
        let telegram_id = telegram_message_id(message_id)?;
        self.run(async move {
            client
                .delete_messages(peer, &[telegram_id])
                .await
                .map_err(|error| SyncError::transport(format!("delete message: {error}")))?;
            Ok(())
        })?
    }

    fn get_message(&self, channel: &ChannelId, message_id: MessageId) -> Result<Option<Message>> {
        let client = self.client.clone();
        let peer = self.resolve_peer_fast(channel)?;
        let channel = channel.clone();
        let cache = Arc::clone(&self.cache);
        let telegram_id = telegram_message_id(message_id)?;
        self.run(async move {
            let mut messages = client
                .get_messages_by_id(peer, &[telegram_id])
                .await
                .map_err(|error| SyncError::transport(format!("get message: {error}")))?;
            let Some(Some(message)) = messages.pop() else {
                return Ok(None);
            };
            Ok(Some(
                convert_message(&client, message, true, channel, Some(cache)).await?,
            ))
        })?
    }

    fn get_messages(
        &self,
        channel: &ChannelId,
        after: Option<MessageId>,
        limit: usize,
    ) -> Result<Vec<Message>> {
        let client = self.client.clone();
        let peer = self.resolve_peer_fast(channel)?;
        let channel = channel.clone();
        let cache = Arc::clone(&self.cache);
        self.run(collect_channel_messages(
            client,
            peer,
            channel,
            cache,
            after,
            limit,
            None,
            true,
        ))?
    }

    fn get_messages_for_domains(
        &self,
        channel: &ChannelId,
        after: Option<MessageId>,
        limit: usize,
        domain_cursors: &BTreeMap<String, MessageId>,
    ) -> Result<Vec<Message>> {
        let client = self.client.clone();
        let peer = self.resolve_peer_fast(channel)?;
        let channel = channel.clone();
        let cache = Arc::clone(&self.cache);
        let cursors = domain_cursors.clone();
        self.run(collect_channel_messages(
            client,
            peer,
            channel,
            cache,
            after,
            limit,
            Some(cursors),
            true,
        ))?
    }

    fn get_messages_meta(
        &self,
        channel: &ChannelId,
        after: Option<MessageId>,
        limit: usize,
    ) -> Result<Vec<Message>> {
        let client = self.client.clone();
        let peer = self.resolve_peer_fast(channel)?;
        let channel = channel.clone();
        let cache = Arc::clone(&self.cache);
        self.run(collect_channel_messages(
            client,
            peer,
            channel,
            cache,
            after,
            limit,
            None,
            false,
        ))?
    }

    fn get_channel_about(&self, channel: &ChannelId) -> Result<Option<String>> {
        let client = self.client.clone();
        let peer = self.resolve_peer_fast(channel)?;
        self.run(async move {
            let response = client
                .invoke(&tl::functions::channels::GetFullChannel {
                    channel: peer.into(),
                })
                .await
                .map_err(|error| SyncError::transport(format!("get full channel: {error}")))?;
            let tl::enums::messages::ChatFull::Full(full) = response;
            Ok(Some(full.full_chat.about()))
        })?
    }

    fn list_channels_by_title(&self, title: &str) -> Result<Vec<ChannelId>> {
        self.list_channels_blocking(title)
    }

    fn delete_channel(&mut self, channel: &ChannelId) -> Result<()> {
        let client = self.client.clone();
        let peer = self.resolve_peer_fast(channel)?;
        let result = self.run(async move {
            client
                .invoke(&tl::functions::channels::DeleteChannel {
                    channel: peer.into(),
                })
                .await
                .map_err(|error| SyncError::transport(format!("delete channel: {error}")))?;
            Ok(())
        })?;
        self.forget_channel(channel);
        result
    }
}

async fn scan_dialogs(client: &Client) -> Result<Vec<DialogEntry>> {
    let mut dialogs = client.iter_dialogs();
    let mut entries = Vec::new();
    while let Some(dialog) = dialogs
        .next()
        .await
        .map_err(|error| SyncError::transport(format!("read dialogs: {error}")))?
    {
        if !matches!(dialog.peer(), Peer::Channel(_)) {
            continue;
        }
        let Some(name) = dialog.peer().name() else {
            continue;
        };
        let Some(id) = dialog.peer_id().bare_id() else {
            continue;
        };
        entries.push(DialogEntry {
            id: id.to_string(),
            title: name.to_string(),
            peer: dialog.peer_ref(),
        });
    }
    Ok(entries)
}

async fn collect_channel_messages(
    client: Client,
    peer: PeerRef,
    channel: ChannelId,
    cache: Arc<Mutex<TransportCache>>,
    after: Option<MessageId>,
    limit: usize,
    domain_cursors: Option<BTreeMap<String, MessageId>>,
    download_task_files: bool,
) -> Result<Vec<Message>> {
    let mut iter = client.iter_messages(peer);
    if limit > 0 {
        iter = iter.limit(limit);
    }
    let mut messages = Vec::new();
    while let Some(message) = iter
        .next()
        .await
        .map_err(|error| SyncError::transport(format!("read messages: {error}")))?
    {
        let id = message.id() as MessageId;
        if let Some(after) = after {
            if id <= after {
                // iter_messages walks newest -> oldest. Once we reach the
                // cursor, everything newer has already been visited.
                break;
            }
        }
        let caption = message.text().to_string();
        if let (Some(cursors), Some(domain)) =
            (domain_cursors.as_ref(), task_file_domain(&caption))
        {
            // New task files carry routing metadata; skip downloading files
            // for domains whose cursor already covers this message.
            if cursors.get(domain).copied().unwrap_or(0) >= id {
                continue;
            }
        }
        let has_media = message.media().is_some();
        // Snapshot file contents are loaded lazily by get_message during
        // bootstrap; task batches stored as files need their body during
        // reconciliation.
        let download =
            download_task_files && has_media && caption.starts_with(TASK_PREFIX);
        messages.push(
            convert_message(
                &client,
                message,
                download,
                channel.clone(),
                Some(Arc::clone(&cache)),
            )
            .await?,
        );
    }
    messages.sort_by_key(|message| message.id);
    Ok(messages)
}

fn telegram_message_id(message_id: MessageId) -> Result<i32> {
    i32::try_from(message_id)
        .map_err(|_| SyncError::protocol(format!("message id {message_id} exceeds Telegram i32")))
}

async fn convert_message(
    client: &Client,
    message: grammers_client::message::Message,
    download_file: bool,
    channel: ChannelId,
    cache: Option<Arc<Mutex<TransportCache>>>,
) -> Result<Message> {
    let id = message.id() as MessageId;
    let text = message.text().to_string();
    let content = match message.media() {
        Some(media) => {
            let data = if download_file {
                let cached = cache.as_ref().and_then(|cache| {
                    cache
                        .lock()
                        .expect("telegram transport cache lock")
                        .files
                        .get(&(channel.clone(), id))
                        .cloned()
                });
                let disk_path = cache.as_ref().and_then(|cache| {
                    cache
                        .lock()
                        .expect("telegram transport cache lock")
                        .cache_dir
                        .clone()
                        .map(|dir| {
                            dir.join(format!(
                                "{}_{}.bin",
                                channel.replace('-', "m"),
                                id
                            ))
                        })
                });
                if let Some(bytes) = cached {
                    bytes
                } else if let Some(bytes) = disk_path
                    .as_ref()
                    .and_then(|path| std::fs::read(path).ok())
                {
                    if let Some(cache) = &cache {
                        cache
                            .lock()
                            .expect("telegram transport cache lock")
                            .files
                            .insert((channel.clone(), id), bytes.clone());
                    }
                    bytes
                } else {
                    let mut iter = client.iter_download(&media);
                    let mut bytes = Vec::new();
                    while let Some(chunk) = iter
                        .next()
                        .await
                        .map_err(|error| SyncError::transport(format!("download media: {error}")))?
                    {
                        bytes.extend_from_slice(&chunk);
                    }
                    if let Some(cache) = &cache {
                        cache
                            .lock()
                            .expect("telegram transport cache lock")
                            .files
                            .insert((channel.clone(), id), bytes.clone());
                    }
                    if let Some(path) = &disk_path {
                        if let Some(parent) = path.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        let _ = std::fs::write(path, &bytes);
                    }
                    bytes
                }
            } else {
                Vec::new()
            };
            MessageContent::File {
                name: "telegram-file".to_string(),
                caption: text,
                data,
            }
        }
        None => MessageContent::Text(text),
    };
    Ok(Message {
        id,
        channel,
        content,
        date_ms: now_ms(),
    })
}
