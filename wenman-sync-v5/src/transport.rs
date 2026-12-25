use crate::error::{Result, SyncError};
use crate::model::{now_ms, ChannelId, MessageId};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessageContent {
    Text(String),
    File {
        name: String,
        caption: String,
        data: Vec<u8>,
    },
}

impl MessageContent {
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::File { .. } => None,
        }
    }

    pub fn caption(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::File { caption, .. } => Some(caption),
        }
    }

    pub fn file_data(&self) -> Option<&[u8]> {
        match self {
            Self::File { data, .. } => Some(data),
            Self::Text(_) => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub id: MessageId,
    pub channel: ChannelId,
    pub content: MessageContent,
    pub date_ms: i64,
}

pub trait Transport {
    /// Minimum interval between edits of the device-record message.
    /// Memory transports use 0 (tests run with synthetic time); Telegram
    /// overrides with a safe rate-limit interval.
    fn device_record_edit_interval_ms(&self) -> i64 {
        0
    }
    fn find_channel_by_title(&mut self, title: &str) -> Result<Option<ChannelId>>;
    fn create_channel(&mut self, title: &str, about: &str) -> Result<ChannelId>;
    fn send_text(&mut self, channel: &ChannelId, text: &str) -> Result<MessageId>;
    fn send_file(
        &mut self,
        channel: &ChannelId,
        name: &str,
        caption: &str,
        data: Vec<u8>,
    ) -> Result<MessageId>;
    fn edit_text(&mut self, channel: &ChannelId, message_id: MessageId, text: &str) -> Result<()>;
    fn delete_message(&mut self, channel: &ChannelId, message_id: MessageId) -> Result<()>;
    fn get_message(&self, channel: &ChannelId, message_id: MessageId) -> Result<Option<Message>>;
    fn get_messages(
        &self,
        channel: &ChannelId,
        after: Option<MessageId>,
        limit: usize,
    ) -> Result<Vec<Message>>;
    /// Task-store scans may skip file batches whose domain cursor already
    /// covers the message. Transports without lazy/labelled files fall back
    /// to the normal full scan.
    fn get_messages_for_domains(
        &self,
        channel: &ChannelId,
        after: Option<MessageId>,
        limit: usize,
        _domain_cursors: &BTreeMap<String, MessageId>,
    ) -> Result<Vec<Message>> {
        self.get_messages(channel, after, limit)
    }
    /// Metadata-only listing for channels where file bodies are not needed
    /// (for example root-init discovery in the task channel).
    fn get_messages_meta(
        &self,
        channel: &ChannelId,
        after: Option<MessageId>,
        limit: usize,
    ) -> Result<Vec<Message>> {
        self.get_messages(channel, after, limit)
    }
    fn get_channel_about(&self, channel: &ChannelId) -> Result<Option<String>>;
    fn list_channels_by_title(&self, title: &str) -> Result<Vec<ChannelId>>;
    fn delete_channel(&mut self, channel: &ChannelId) -> Result<()>;
}

#[derive(Debug, Default)]
struct ChannelState {
    title: String,
    about: String,
    next_message_id: MessageId,
    messages: BTreeMap<MessageId, Message>,
}

#[derive(Debug, Default)]
struct Inner {
    channels: BTreeMap<ChannelId, ChannelState>,
    next_channel_id: u64,
    fail_send_text: u32,
    fail_send_file: u32,
    fail_delete: u32,
}

#[derive(Clone, Default)]
pub struct MemoryTransport {
    inner: Arc<Mutex<Inner>>,
}

impl MemoryTransport {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn fail_next_text_sends(&self, count: u32) {
        self.inner
            .lock()
            .expect("memory transport lock")
            .fail_send_text = count;
    }

    pub fn fail_next_file_sends(&self, count: u32) {
        self.inner
            .lock()
            .expect("memory transport lock")
            .fail_send_file = count;
    }

    pub fn fail_next_deletes(&self, count: u32) {
        self.inner
            .lock()
            .expect("memory transport lock")
            .fail_delete = count;
    }

    pub fn channel_message_count(&self, channel: &ChannelId) -> usize {
        self.inner
            .lock()
            .expect("memory transport lock")
            .channels
            .get(channel)
            .map(|state| state.messages.len())
            .unwrap_or(0)
    }

    pub fn channel_titles(&self) -> Vec<String> {
        self.inner
            .lock()
            .expect("memory transport lock")
            .channels
            .values()
            .map(|state| state.title.clone())
            .collect()
    }

    pub fn channel_count(&self) -> usize {
        self.inner
            .lock()
            .expect("memory transport lock")
            .channels
            .len()
    }
}

impl Transport for MemoryTransport {
    fn find_channel_by_title(&mut self, title: &str) -> Result<Option<ChannelId>> {
        let inner = self.inner.lock().expect("memory transport lock");
        Ok(inner
            .channels
            .iter()
            .find(|(_, state)| state.title == title)
            .map(|(id, _)| id.clone()))
    }

    fn create_channel(&mut self, title: &str, about: &str) -> Result<ChannelId> {
        let mut inner = self.inner.lock().expect("memory transport lock");
        inner.next_channel_id += 1;
        let id = format!("ch-{}", inner.next_channel_id);
        inner.channels.insert(
            id.clone(),
            ChannelState {
                title: title.to_string(),
                about: about.to_string(),
                next_message_id: 0,
                messages: BTreeMap::new(),
            },
        );
        Ok(id)
    }

    fn send_text(&mut self, channel: &ChannelId, text: &str) -> Result<MessageId> {
        let mut inner = self.inner.lock().expect("memory transport lock");
        if inner.fail_send_text > 0 {
            inner.fail_send_text -= 1;
            return Err(SyncError::transport("injected send_text failure"));
        }
        let state = inner
            .channels
            .get_mut(channel)
            .ok_or_else(|| SyncError::NotFound(format!("channel {channel}")))?;
        state.next_message_id += 1;
        let id = state.next_message_id;
        state.messages.insert(
            id,
            Message {
                id,
                channel: channel.clone(),
                content: MessageContent::Text(text.to_string()),
                date_ms: now_ms(),
            },
        );
        Ok(id)
    }

    fn send_file(
        &mut self,
        channel: &ChannelId,
        name: &str,
        caption: &str,
        data: Vec<u8>,
    ) -> Result<MessageId> {
        let mut inner = self.inner.lock().expect("memory transport lock");
        if inner.fail_send_file > 0 {
            inner.fail_send_file -= 1;
            return Err(SyncError::transport("injected send_file failure"));
        }
        let state = inner
            .channels
            .get_mut(channel)
            .ok_or_else(|| SyncError::NotFound(format!("channel {channel}")))?;
        state.next_message_id += 1;
        let id = state.next_message_id;
        state.messages.insert(
            id,
            Message {
                id,
                channel: channel.clone(),
                content: MessageContent::File {
                    name: name.to_string(),
                    caption: caption.to_string(),
                    data,
                },
                date_ms: now_ms(),
            },
        );
        Ok(id)
    }

    fn edit_text(&mut self, channel: &ChannelId, message_id: MessageId, text: &str) -> Result<()> {
        let mut inner = self.inner.lock().expect("memory transport lock");
        let state = inner
            .channels
            .get_mut(channel)
            .ok_or_else(|| SyncError::NotFound(format!("channel {channel}")))?;
        let message = state
            .messages
            .get_mut(&message_id)
            .ok_or_else(|| SyncError::NotFound(format!("message {channel}/{message_id}")))?;
        message.content = MessageContent::Text(text.to_string());
        message.date_ms = now_ms();
        Ok(())
    }

    fn delete_message(&mut self, channel: &ChannelId, message_id: MessageId) -> Result<()> {
        let mut inner = self.inner.lock().expect("memory transport lock");
        if inner.fail_delete > 0 {
            inner.fail_delete -= 1;
            return Err(SyncError::transport("injected delete failure"));
        }
        if let Some(state) = inner.channels.get_mut(channel) {
            state.messages.remove(&message_id);
        }
        Ok(())
    }

    fn get_message(&self, channel: &ChannelId, message_id: MessageId) -> Result<Option<Message>> {
        let inner = self.inner.lock().expect("memory transport lock");
        Ok(inner
            .channels
            .get(channel)
            .and_then(|state| state.messages.get(&message_id).cloned()))
    }

    fn get_messages(
        &self,
        channel: &ChannelId,
        after: Option<MessageId>,
        limit: usize,
    ) -> Result<Vec<Message>> {
        let inner = self.inner.lock().expect("memory transport lock");
        let Some(state) = inner.channels.get(channel) else {
            return Ok(Vec::new());
        };
        let take = if limit == 0 { usize::MAX } else { limit };
        Ok(state
            .messages
            .values()
            .filter(|message| after.map(|id| message.id > id).unwrap_or(true))
            .take(take)
            .cloned()
            .collect())
    }

    fn get_channel_about(&self, channel: &ChannelId) -> Result<Option<String>> {
        let inner = self.inner.lock().expect("memory transport lock");
        Ok(inner.channels.get(channel).map(|state| state.about.clone()))
    }

    fn list_channels_by_title(&self, title: &str) -> Result<Vec<ChannelId>> {
        let inner = self.inner.lock().expect("memory transport lock");
        Ok(inner
            .channels
            .iter()
            .filter(|(_, state)| state.title == title)
            .map(|(id, _)| id.clone())
            .collect())
    }

    fn delete_channel(&mut self, channel: &ChannelId) -> Result<()> {
        let mut inner = self.inner.lock().expect("memory transport lock");
        inner.channels.remove(channel);
        Ok(())
    }
}
