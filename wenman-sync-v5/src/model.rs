use crate::auth::Auth;
use crate::error::{Result, SyncError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

pub const PROTO: u32 = 5;

pub const TASK_PREFIX: &str = "w5t|";
pub const NOTICE_PREFIX: &str = "w5i|";
pub const MANIFEST_PREFIX: &str = "w5m|";
pub const SNAPSHOT_PREFIX: &str = "w5s|";
pub const DEVICE_PREFIX: &str = "w5d|";
pub const ROOT_INIT_PREFIX: &str = "w5init|";
pub const INBOX_MARKER_PREFIX: &str = "w5inbox|";
pub const ATTESTATION_PREFIX: &str = "w5a|";
pub const POLICY_PREFIX: &str = "w5p|";
pub const RESOURCE_PREFIX: &str = "w5r|";

pub const TASK_STORE_TITLE: &str = "文漫·同步任务";
pub const MANIFEST_TITLE: &str = "文漫·同步总表";
pub const DEVICE_TABLE_TITLE: &str = "文漫·同步设备";
pub const INBOX_TITLE_PREFIX: &str = "文漫·同步·";

pub type ChannelId = String;
pub type MessageId = i64;
pub type DeviceId = String;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub fn inbox_title(device_id: &str) -> String {
    format!("{INBOX_TITLE_PREFIX}{device_id}")
}

pub fn inbox_marker(device_id: &str) -> String {
    format!("{INBOX_MARKER_PREFIX}proto={PROTO}|device={device_id}")
}

/// New task-file captions carry routing metadata after `w5t|`:
/// `w5t|domain=audio|batch=<uuid>`. Old receivers only check the prefix, and
/// new receivers still accept legacy `w5t|` captions.
pub fn task_file_caption(domain: &str, batch_id: &str) -> String {
    format!("{TASK_PREFIX}domain={domain}|batch={batch_id}")
}

pub fn task_file_domain(caption: &str) -> Option<&str> {
    let rest = caption.strip_prefix(TASK_PREFIX)?;
    rest.split('|')
        .find_map(|part| part.strip_prefix("domain="))
        .filter(|domain| !domain.is_empty())
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RootInit {
    pub proto: u32,
    pub device_id: DeviceId,
    pub task_channel: ChannelId,
    pub manifest_channel: ChannelId,
    pub device_channel: ChannelId,
    pub created_ms: i64,
}

impl RootInit {
    pub fn validate(&self) -> Result<()> {
        if self.proto != PROTO {
            return Err(SyncError::protocol(format!(
                "unsupported root init proto {}",
                self.proto
            )));
        }
        if self.task_channel.trim().is_empty()
            || self.manifest_channel.trim().is_empty()
            || self.device_channel.trim().is_empty()
        {
            return Err(SyncError::protocol("root init has an empty channel"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MessageRef {
    pub channel: ChannelId,
    pub message_id: MessageId,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeviceStatus {
    Syncing,
    Active,
    Retired,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct AppliedPosition {
    pub basis_msg_id: MessageId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_rev: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceRecord {
    pub proto: u32,
    pub device_id: DeviceId,
    pub name: String,
    pub platform: String,
    pub inbox_channel: ChannelId,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub applied: BTreeMap<String, AppliedPosition>,
    pub last_seen_ms: i64,
    pub status: DeviceStatus,
    #[serde(default)]
    pub nonce: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<Auth>,
}

impl DeviceRecord {
    pub fn validate(&self) -> Result<()> {
        if self.proto != PROTO {
            return Err(SyncError::protocol(format!(
                "unsupported device record proto {}",
                self.proto
            )));
        }
        if self.device_id.trim().is_empty() {
            return Err(SyncError::protocol("device_id is empty"));
        }
        if self.inbox_channel.trim().is_empty() {
            return Err(SyncError::protocol(format!(
                "device {} has no inbox channel",
                self.device_id
            )));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourceRef {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_no: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_no: Option<u32>,
    pub channel: ChannelId,
    pub message_id: MessageId,
    #[serde(default)]
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct VideoPartLayout {
    pub part_no: u32,
    pub byte_start: u64,
    pub size: u64,
}

/// Validate the video_part subset of a resource list and derive byte offsets.
///
/// The protocol never carries `byte_start` or a trusted total size: both are
/// derived from contiguous `part_no` values and per-part `size` values.
pub fn validate_video_parts(resources: &[ResourceRef]) -> Result<Vec<VideoPartLayout>> {
    let mut parts: Vec<&ResourceRef> = resources
        .iter()
        .filter(|resource| resource.role == "video_part")
        .collect();
    if parts.is_empty() {
        return Err(SyncError::protocol(
            "video task has no video_part resources",
        ));
    }
    parts.sort_by_key(|resource| resource.part_no);
    let mut layout = Vec::with_capacity(parts.len());
    let mut next_start = 0u64;
    for (index, part) in parts.into_iter().enumerate() {
        let expected = index as u32;
        let part_no = part
            .part_no
            .ok_or_else(|| SyncError::protocol("video_part is missing part_no"))?;
        if part_no != expected {
            return Err(SyncError::protocol(format!(
                "video parts are not contiguous: expected part_no {expected}, got {part_no}"
            )));
        }
        if part.channel.trim().is_empty() || part.message_id <= 0 {
            return Err(SyncError::protocol(format!(
                "video part {part_no} has an invalid message address"
            )));
        }
        if part.size == 0 {
            return Err(SyncError::protocol(format!(
                "video part {part_no} has size 0"
            )));
        }
        layout.push(VideoPartLayout {
            part_no,
            byte_start: next_start,
            size: part.size,
        });
        next_start = next_start
            .checked_add(part.size)
            .ok_or_else(|| SyncError::protocol("video part sizes overflow u64"))?;
    }
    Ok(layout)
}

/// Validate optional backup video part sets (`role = video_part_backup`).
///
/// Backups are grouped by `copy_no`; each group is a complete, contiguous part
/// set. Main parts keep `copy_no = None` (or 0) and are validated by
/// `validate_video_parts`.
pub fn validate_video_backup_parts(
    resources: &[ResourceRef],
) -> Result<BTreeMap<u32, Vec<VideoPartLayout>>> {
    let mut groups: BTreeMap<u32, Vec<&ResourceRef>> = BTreeMap::new();
    for resource in resources
        .iter()
        .filter(|resource| resource.role == "video_part_backup")
    {
        let copy_no = resource
            .copy_no
            .filter(|copy_no| *copy_no > 0)
            .ok_or_else(|| SyncError::protocol("video backup part needs copy_no > 0"))?;
        groups.entry(copy_no).or_default().push(resource);
    }
    let mut result = BTreeMap::new();
    for (copy_no, mut parts) in groups {
        parts.sort_by_key(|resource| resource.part_no);
        let mut layout = Vec::with_capacity(parts.len());
        let mut next_start = 0u64;
        for (index, part) in parts.into_iter().enumerate() {
            let expected = index as u32;
            let part_no = part
                .part_no
                .ok_or_else(|| SyncError::protocol("video backup part is missing part_no"))?;
            if part_no != expected {
                return Err(SyncError::protocol(format!(
                    "video backup copy {copy_no} is not contiguous: expected part_no {expected}, got {part_no}"
                )));
            }
            if part.channel.trim().is_empty() || part.message_id <= 0 || part.size == 0 {
                return Err(SyncError::protocol(format!(
                    "video backup copy {copy_no} part {part_no} is invalid"
                )));
            }
            layout.push(VideoPartLayout {
                part_no,
                byte_start: next_start,
                size: part.size,
            });
            next_start = next_start
                .checked_add(part.size)
                .ok_or_else(|| SyncError::protocol("video backup part sizes overflow"))?;
        }
        result.insert(copy_no, layout);
    }
    Ok(result)
}

pub fn video_total_size(resources: &[ResourceRef]) -> Result<u64> {
    Ok(validate_video_parts(resources)?
        .into_iter()
        .map(|part| part.size)
        .sum())
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskOp {
    pub op_id: String,
    pub op: String,
    pub key: String,
    pub base_rev: u64,
    pub rev: u64,
    #[serde(default)]
    pub fields: Value,
    #[serde(default)]
    pub resources: Vec<ResourceRef>,
}

impl TaskOp {
    pub fn validate(&self) -> Result<()> {
        if self.op_id.trim().is_empty() {
            return Err(SyncError::protocol("op_id is empty"));
        }
        if self.op.trim().is_empty() {
            return Err(SyncError::protocol("op is empty"));
        }
        if self.key.trim().is_empty() {
            return Err(SyncError::protocol("task key is empty"));
        }
        if self.base_rev.checked_add(1) != Some(self.rev)
            || self.rev > i64::MAX as u64
        {
            return Err(SyncError::protocol(format!(
                "task {} rev {} does not follow base_rev {}",
                self.op_id, self.rev, self.base_rev
            )));
        }
        if !self.fields.is_object() && !self.fields.is_null() {
            return Err(SyncError::protocol(
                "task fields must be a JSON object or null",
            ));
        }
        for resource in &self.resources {
            if resource.role.trim().is_empty() {
                return Err(SyncError::protocol("resource role is empty"));
            }
            if resource.channel.trim().is_empty() || resource.message_id <= 0 {
                return Err(SyncError::protocol("resource address is invalid"));
            }
            if resource.size == 0 {
                return Err(SyncError::protocol("resource size is 0"));
            }
        }
        if self.resources.iter().any(|r| r.role == "video_part") {
            validate_video_parts(&self.resources)?;
        }
        if self.resources.iter().any(|r| r.role == "video_part_backup") {
            validate_video_backup_parts(&self.resources)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    DeviceOnboarded,
    TaskCreated,
    OutboxSent,
    OutboxFailed,
    TaskApplied,
    TaskFailed,
    ManifestPublished,
    SnapshotImported,
    NoticeCleaned,
    ArchiveCompacted,
    CheckCompleted,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncEvent {
    pub id: i64,
    #[serde(rename = "type")]
    pub kind: EventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<MessageId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub created_ms: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompactionReport {
    pub deleted_messages: usize,
    pub cutoffs: BTreeMap<String, MessageId>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskBatch {
    pub proto: u32,
    pub batch_id: String,
    pub from: DeviceId,
    pub domain: String,
    pub created_ms: i64,
    pub tasks: Vec<TaskOp>,
}

impl TaskBatch {
    pub fn validate(&self) -> Result<()> {
        if self.proto != PROTO {
            return Err(SyncError::protocol(format!(
                "unsupported task batch proto {}",
                self.proto
            )));
        }
        if self.batch_id.trim().is_empty() {
            return Err(SyncError::protocol("batch_id is empty"));
        }
        if self.from.trim().is_empty() {
            return Err(SyncError::protocol("batch from is empty"));
        }
        if self.domain.trim().is_empty() {
            return Err(SyncError::protocol("batch domain is empty"));
        }
        if self.tasks.is_empty() {
            return Err(SyncError::protocol("batch has no tasks"));
        }
        let mut keys = std::collections::BTreeSet::new();
        let mut op_ids = std::collections::BTreeSet::new();
        for task in &self.tasks {
            task.validate()?;
            if !keys.insert(task.key.as_str()) {
                return Err(SyncError::protocol(format!(
                    "batch contains duplicate key {}",
                    task.key
                )));
            }
            if !op_ids.insert(task.op_id.as_str()) {
                return Err(SyncError::protocol(format!(
                    "batch contains duplicate op_id {}",
                    task.op_id
                )));
            }
        }
        Ok(())
    }

    pub fn op_ids(&self) -> Vec<String> {
        self.tasks.iter().map(|task| task.op_id.clone()).collect()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskNotice {
    pub proto: u32,
    #[serde(rename = "type")]
    pub kind: String,
    pub notice_id: String,
    pub batch_id: String,
    pub from: DeviceId,
    pub domain: String,
    pub op_count: usize,
    pub src: MessageRef,
    pub created_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<Auth>,
}

impl TaskNotice {
    pub fn new(batch: &TaskBatch, src: MessageRef, created_ms: i64) -> Self {
        Self {
            proto: PROTO,
            kind: "task_notice".to_string(),
            notice_id: new_id(),
            batch_id: batch.batch_id.clone(),
            from: batch.from.clone(),
            domain: batch.domain.clone(),
            op_count: batch.tasks.len(),
            src,
            created_ms,
            auth: None,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.proto != PROTO {
            return Err(SyncError::protocol(format!(
                "unsupported notice proto {}",
                self.proto
            )));
        }
        if self.kind != "task_notice" {
            return Err(SyncError::protocol("unexpected notice type"));
        }
        if self.batch_id.trim().is_empty() {
            return Err(SyncError::protocol("notice batch_id is empty"));
        }
        if self.from.trim().is_empty() || self.domain.trim().is_empty() {
            return Err(SyncError::protocol("notice from/domain is empty"));
        }
        if self.op_count == 0 {
            return Err(SyncError::protocol("notice op_count is zero"));
        }
        if self.src.channel.trim().is_empty() || self.src.message_id <= 0 {
            return Err(SyncError::protocol("notice src is invalid"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SnapshotRef {
    pub channel: ChannelId,
    pub message_ids: Vec<MessageId>,
    pub sha256: String,
    pub size: u64,
    pub chunks: u32,
    pub compression: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DomainManifest {
    pub schema: u32,
    pub snapshot: SnapshotRef,
    pub basis_msg_id: MessageId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entities: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tombstones: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub proto: u32,
    pub gen: u64,
    pub created_ms: i64,
    pub publisher: DeviceId,
    pub domains: BTreeMap<String, DomainManifest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<Auth>,
}

impl Manifest {
    pub fn validate(&self) -> Result<()> {
        if self.proto != PROTO {
            return Err(SyncError::protocol(format!(
                "unsupported manifest proto {}",
                self.proto
            )));
        }
        if self.publisher.trim().is_empty() {
            return Err(SyncError::protocol("manifest publisher is empty"));
        }
        for (domain, entry) in &self.domains {
            if domain.trim().is_empty() {
                return Err(SyncError::protocol("manifest domain is empty"));
            }
            if entry.snapshot.message_ids.is_empty() {
                return Err(SyncError::protocol(format!(
                    "manifest domain {domain} has no snapshot message"
                )));
            }
            if entry.snapshot.sha256.trim().is_empty() {
                return Err(SyncError::protocol(format!(
                    "manifest domain {domain} has no snapshot hash"
                )));
            }
            if entry.snapshot.chunks == 0
                || entry.snapshot.chunks as usize != entry.snapshot.message_ids.len()
            {
                return Err(SyncError::protocol(format!(
                    "manifest domain {domain} snapshot chunk count mismatch"
                )));
            }
            if entry.snapshot.size == 0 || entry.snapshot.channel.trim().is_empty() {
                return Err(SyncError::protocol(format!(
                    "manifest domain {domain} snapshot address/size is invalid"
                )));
            }
            if !matches!(entry.snapshot.compression.as_str(), "deflate" | "none") {
                return Err(SyncError::protocol(format!(
                    "manifest domain {domain} has unsupported compression {}",
                    entry.snapshot.compression
                )));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SnapshotPayload {
    pub proto: u32,
    pub domain: String,
    pub schema: u32,
    pub state: Value,
    #[serde(default)]
    pub revs: BTreeMap<String, u64>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskDirection {
    Outbound,
    Inbound,
    Maintenance,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    SendBatch,
    ApplyBatch,
    DownloadSnapshot,
    ReplayArchive,
    RefreshManifest,
    PublishSnapshot,
    Repair,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Running,
    Retrying,
    Done,
    Failed,
    Conflict,
    Obsolete,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct TaskProgress {
    pub done: u64,
    pub total: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalTask {
    pub task_id: String,
    pub direction: TaskDirection,
    pub kind: TaskKind,
    pub domain: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src: Option<MessageRef>,
    /// Claimed source device for an inbound task; used to bind TaskNotice
    /// and TaskBatch (older persisted tasks may have None).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(default)]
    pub op_ids: Vec<String>,
    pub summary: String,
    pub status: TaskStatus,
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_retry_at: Option<i64>,
    #[serde(default)]
    pub progress: TaskProgress,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Set by conflict resolution: accept the remote batch even when the
    /// entity revision has moved on. Normal inbound tasks never set this.
    #[serde(default)]
    pub force_apply: bool,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskFilter {
    pub status: Option<TaskStatus>,
    pub direction: Option<TaskDirection>,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskSummary {
    pub pending: u64,
    pub running: u64,
    pub retrying: u64,
    pub done: u64,
    pub failed: u64,
    pub conflict: u64,
    pub obsolete: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutboxEntry {
    pub batch_id: String,
    pub task_id: String,
    pub batch: TaskBatch,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src: Option<MessageRef>,
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_retry_at: Option<i64>,
    pub created_ms: i64,
}

#[derive(Clone, Debug)]
pub struct TaskDraft {
    pub key: String,
    pub op: String,
    pub fields: Value,
    pub resources: Vec<ResourceRef>,
}

#[derive(Clone, Debug)]
pub struct OnboardReport {
    pub device_id: DeviceId,
    pub inbox_channel: ChannelId,
    pub created_roots: bool,
    pub bootstrap_gen: Option<u64>,
    pub status: DeviceStatus,
}

#[derive(Clone, Debug, Default)]
pub struct TickReport {
    pub notices_ingested: usize,
    pub outbox_sent: usize,
    pub tasks_created: usize,
    pub tasks_applied: usize,
    pub notices_cleaned: usize,
}

pub fn encode_prefixed<T: Serialize>(prefix: &str, value: &T) -> Result<String> {
    let json = serde_json::to_string(value)?;
    Ok(format!("{prefix}{json}"))
}

pub fn decode_prefixed<T: serde::de::DeserializeOwned>(
    prefix: &str,
    text: &str,
) -> Result<Option<T>> {
    let Some(rest) = text.strip_prefix(prefix) else {
        return Ok(None);
    };
    Ok(Some(serde_json::from_str(rest)?))
}
