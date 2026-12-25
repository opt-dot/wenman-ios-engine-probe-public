use crate::error::{Result, SyncError};
use crate::model::*;
use crate::transport::{Message, MessageContent, Transport};
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;

const KEY_DEVICE_ID: &str = "device.id";
const KEY_INBOX_CHANNEL: &str = "channel.inbox";
const KEY_TASK_CHANNEL: &str = "channel.tasks";
const KEY_MANIFEST_CHANNEL: &str = "channel.manifest";
const KEY_DEVICE_CHANNEL: &str = "channel.devices";
const KEY_DEVICE_ROW_MSG: &str = "device.row.message_id";
const KEY_MEDIA_CHANNEL: &str = "channel.media";

const MAX_TASK_ATTEMPTS: u32 = 5;
const MAX_SNAPSHOT_CHUNKS: usize = 8192;
const MAX_SNAPSHOT_COMPRESSED_BYTES: usize = 128 * 1024 * 1024;
const MAX_SNAPSHOT_RAW_BYTES: usize = 256 * 1024 * 1024;
/// Editing the same device-record message too frequently triggers Telegram's
/// edit rate limit (observed FLOOD_WAIT_91 on real devices). Heartbeats and
/// applied-position refreshes can be coalesced; 30s is enough for liveness and
/// keeps us well below the per-channel edit limit.

pub trait DomainAdapter: Send {
    fn domain(&self) -> &'static str;
    fn schema_version(&self) -> u32 {
        1
    }
    fn ensure_schema(&self, conn: &Connection) -> Result<()>;
    fn validate(&self, task: &TaskOp) -> Result<()>;
    fn apply(&self, tx: &Transaction<'_>, task: &TaskOp) -> Result<()>;
    fn export(&self, conn: &Connection) -> Result<serde_json::Value>;
    fn import(&self, tx: &Transaction<'_>, state: &serde_json::Value) -> Result<()>;
}

pub struct SyncEngine<T: Transport> {
    transport: T,
    conn: Connection,
    name: String,
    platform: String,
    nonce: String,
    snapshot_chunk_bytes: usize,
    last_device_record_sync_ms: i64,
    event_callback: Option<Arc<dyn Fn(&SyncEvent) + Send + Sync>>,
    domains: BTreeMap<String, Box<dyn DomainAdapter>>,
    auth_key: Option<crate::auth::DeviceKey>,
    attestations: BTreeMap<MessageId, crate::auth::TaskAttestation>,
}

#[derive(Default)]
struct PolicyState {
    policy: Option<crate::auth::RootPolicy>,
    admin_key: Option<String>,
    approvals: BTreeMap<String, crate::auth::DeviceApproval>,
    revoked: BTreeMap<String, crate::auth::DeviceRevoke>,
}

impl<T: Transport> SyncEngine<T> {
    pub fn new(
        transport: T,
        conn: Connection,
        name: impl Into<String>,
        platform: impl Into<String>,
    ) -> Result<Self> {
        init_schema(&conn)?;
        Ok(Self {
            transport,
            conn,
            name: name.into(),
            platform: platform.into(),
            nonce: new_id(),
            snapshot_chunk_bytes: 64 * 1024,
            last_device_record_sync_ms: 0,
            event_callback: None,
            domains: BTreeMap::new(),
            auth_key: None,
            attestations: BTreeMap::new(),
        })
    }

    /// Enable v5.1 signing for this engine. Without a key the engine remains
    /// in legacy v5 mode (all new auth fields stay absent).
    pub fn set_auth_key(&mut self, key: crate::auth::DeviceKey) {
        self.auth_key = Some(key);
    }

    pub fn auth_public_key(&self) -> Option<String> {
        self.auth_key.as_ref().map(|key| key.public_key_b64())
    }

    pub fn set_snapshot_chunk_size(&mut self, bytes: usize) {
        self.snapshot_chunk_bytes = bytes.max(1);
    }

    pub fn set_event_callback(&mut self, callback: Option<Arc<dyn Fn(&SyncEvent) + Send + Sync>>) {
        self.event_callback = callback;
    }

    pub fn events_since(&self, after_id: i64, limit: usize) -> Result<Vec<SyncEvent>> {
        load_events(&self.conn, after_id, limit)
    }

    pub fn conflict_tasks(&self) -> Result<Vec<LocalTask>> {
        self.tasks_list(TaskFilter {
            status: Some(TaskStatus::Conflict),
            ..Default::default()
        })
    }

    fn emit_event(
        &self,
        kind: EventKind,
        domain: Option<&str>,
        task_id: Option<&str>,
        batch_id: Option<&str>,
        message_id: Option<MessageId>,
        detail: Option<String>,
        now_ms: i64,
    ) -> Result<SyncEvent> {
        let kind_text = serde_json::to_value(kind)?
            .as_str()
            .unwrap_or("unknown")
            .to_string();
        self.conn.execute(
            "INSERT INTO events
             (kind, domain, task_id, batch_id, message_id, detail, created_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![kind_text, domain, task_id, batch_id, message_id, detail, now_ms],
        )?;
        let event = SyncEvent {
            id: self.conn.last_insert_rowid(),
            kind,
            domain: domain.map(str::to_string),
            task_id: task_id.map(str::to_string),
            batch_id: batch_id.map(str::to_string),
            message_id,
            detail,
            created_ms: now_ms,
        };
        if let Some(callback) = &self.event_callback {
            callback(&event);
        }
        Ok(event)
    }

    pub fn open(
        transport: T,
        path: impl AsRef<Path>,
        name: impl Into<String>,
        platform: impl Into<String>,
    ) -> Result<Self> {
        let conn = Connection::open(path)?;
        Self::new(transport, conn, name, platform)
    }

    pub fn open_in_memory(
        transport: T,
        name: impl Into<String>,
        platform: impl Into<String>,
    ) -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::new(transport, conn, name, platform)
    }

    pub fn register_domain(&mut self, adapter: Box<dyn DomainAdapter>) -> Result<()> {
        adapter.ensure_schema(&self.conn)?;
        let domain = adapter.domain().to_string();
        self.domains.insert(domain, adapter);
        Ok(())
    }

    pub fn domains(&self) -> Vec<String> {
        self.domains.keys().cloned().collect()
    }

    /// 本机 capabilities：已注册域名 +（配置了签名密钥时）`"v5.1"`。
    ///
    /// 与 `build_device_record` / `refresh_own_device_record` 使用同一份结果，
    /// 保证 DeviceRecord 声明与本地 gating 判断一致（协议 2.4）。
    fn own_capabilities(&self) -> Vec<String> {
        let mut capabilities: Vec<String> = self.domains.keys().cloned().collect();
        if self.auth_key.is_some()
            && !capabilities
                .iter()
                .any(|cap| cap == crate::domains::V51_CAPABILITY)
        {
            capabilities.push(crate::domains::V51_CAPABILITY.to_string());
        }
        capabilities
    }

    /// 当前**已启用**的注册域集合。
    ///
    /// - 非 gated 域（video/library/audio/ai）始终启用；
    /// - gated 域（v5.1 `video_progress`）只有在已发布过（manifest 已含它，
    ///   由 `domain.<domain>.published` 设置记住）或 RootPolicy 显式启用且
    ///   全部非 Retired 设备都具备 v5.1 能力时才启用。
    ///
    /// 未启用的 gated 域：不进 manifest、不参与 reconcile/ingest 游标、不接收
    /// 任务，避免旧 v5 设备遇到未知域；也避免它的 cursor=0 拖累 reconcile 的
    /// `min_cursor` 导致每轮全量重扫任务频道。
    fn enabled_domains(&self) -> Result<BTreeSet<String>> {
        let mut enabled: BTreeSet<String> = BTreeSet::new();
        let mut pending: Vec<String> = Vec::new();
        for domain in self.domains.keys() {
            if !crate::domains::domain_is_v51_gated(domain) {
                enabled.insert(domain.clone());
                continue;
            }
            let published = get_setting(&self.conn, &gated_domain_published_key(domain))?
                .map(|value| value == "1")
                .unwrap_or(false);
            if published {
                enabled.insert(domain.clone());
            } else {
                pending.push(domain.clone());
            }
        }
        if pending.is_empty() {
            return Ok(enabled);
        }
        let policy_state = self.policy_state()?;
        let Some(policy) = policy_state.policy.as_ref() else {
            // 没有 RootPolicy → gated 域不可能已启用（也不会已在 manifest）。
            return Ok(enabled);
        };
        let records: Vec<DeviceRecord> = self
            .device_records()?
            .into_iter()
            .map(|(record, _)| record)
            .collect();
        let own = self.own_capabilities();
        for domain in pending {
            if crate::domains::domain_publishable(&domain, Some(policy), &records, &own, false) {
                enabled.insert(domain);
            }
        }
        Ok(enabled)
    }

    /// 给缺失 cursor 的**已启用**域补基线（不会来回触发 bootstrap）：
    /// - 非 gated 域：从 0 开始回放任务（与旧行为一致）；
    /// - 首次启用的 gated 域：取其他已启用域 cursor 的最小值做基线。这样
    ///   `reconcile` 的 `min_cursor` 不倒退（不从头重扫），又不会跳过启用后新
    ///   产生的任务（任务号只会追加在现有消息之后）。
    fn initialize_domain_cursors(&mut self, enabled: &BTreeSet<String>) -> Result<()> {
        for domain in self.domains.keys() {
            if crate::domains::domain_is_v51_gated(domain) {
                continue;
            }
            if get_cursor(&self.conn, domain)?.is_none() {
                set_cursor(&self.conn, domain, 0)?;
            }
        }
        for domain in self.domains.keys() {
            if !crate::domains::domain_is_v51_gated(domain) || !enabled.contains(domain) {
                continue;
            }
            if get_cursor(&self.conn, domain)?.is_some() {
                continue;
            }
            let baseline = self
                .domains
                .keys()
                .filter(|other| *other != domain && enabled.contains(*other))
                .filter_map(|other| get_cursor(&self.conn, other).ok().flatten())
                .min()
                .unwrap_or(0);
            set_cursor(&self.conn, domain, baseline)?;
        }
        Ok(())
    }

    /// 某域当前是否已启用（桥接层用于决定能否提交/应用该域任务）。
    ///
    /// 未注册 → false；非 gated 域注册即启用；gated 域需已发布过或门控打开。
    pub fn domain_enabled(&self, domain: &str) -> Result<bool> {
        if !self.domains.contains_key(domain) {
            return Ok(false);
        }
        if !crate::domains::domain_is_v51_gated(domain) {
            return Ok(true);
        }
        Ok(self.enabled_domains()?.contains(domain))
    }

    pub fn device_id(&self) -> Result<DeviceId> {
        if let Some(id) = get_setting(&self.conn, KEY_DEVICE_ID)? {
            return Ok(id);
        }
        let id = new_id();
        set_setting(&self.conn, KEY_DEVICE_ID, &id)?;
        Ok(id)
    }

    pub fn task_store_channel(&self) -> Result<ChannelId> {
        get_setting(&self.conn, KEY_TASK_CHANNEL)?
            .ok_or_else(|| SyncError::invalid_state("task store channel is not initialized"))
    }

    pub fn manifest_channel(&self) -> Result<ChannelId> {
        get_setting(&self.conn, KEY_MANIFEST_CHANNEL)?
            .ok_or_else(|| SyncError::invalid_state("manifest channel is not initialized"))
    }

    pub fn device_table_channel(&self) -> Result<ChannelId> {
        get_setting(&self.conn, KEY_DEVICE_CHANNEL)?
            .ok_or_else(|| SyncError::invalid_state("device table channel is not initialized"))
    }

    pub fn inbox_channel(&self) -> Result<ChannelId> {
        get_setting(&self.conn, KEY_INBOX_CHANNEL)?
            .ok_or_else(|| SyncError::invalid_state("inbox channel is not initialized"))
    }

    pub fn export_domain_state(&self, domain: &str) -> Result<serde_json::Value> {
        let adapter = self
            .domains
            .get(domain)
            .ok_or_else(|| SyncError::NotFound(format!("domain adapter {domain}")))?;
        adapter.export(&self.conn)
    }

    pub fn device_records(&self) -> Result<Vec<(DeviceRecord, MessageId)>> {
        let Some(device_channel) = get_setting(&self.conn, KEY_DEVICE_CHANNEL)? else {
            return Ok(Vec::new());
        };
        parse_device_records(&self.transport, &device_channel)
    }

    /// 诊断用：统计所有 v5 频道里实际存在的消息前缀与文件消息数量。
    /// 不下载快照正文，只读 caption；用于真机核对 w5t/w5m/w5s/w5i/w5d/w5init 是否都实际发出。
    pub fn audit_channels(&self) -> Result<serde_json::Value> {
        fn classify(text: &str) -> &'static str {
            if text.starts_with(TASK_PREFIX) {
                "w5t|"
            } else if text.starts_with(NOTICE_PREFIX) {
                "w5i|"
            } else if text.starts_with(MANIFEST_PREFIX) {
                "w5m|"
            } else if text.starts_with(SNAPSHOT_PREFIX) {
                "w5s|"
            } else if text.starts_with(DEVICE_PREFIX) {
                "w5d|"
            } else if text.starts_with(ROOT_INIT_PREFIX) {
                "w5init|"
            } else {
                "other"
            }
        }

        let channels = [
            ("task_store", KEY_TASK_CHANNEL),
            ("manifest", KEY_MANIFEST_CHANNEL),
            ("devices", KEY_DEVICE_CHANNEL),
            ("inbox", KEY_INBOX_CHANNEL),
        ];
        let mut audit = serde_json::Map::new();
        for (name, key) in channels {
            let Some(channel) = get_setting(&self.conn, key)? else {
                audit.insert(name.to_string(), serde_json::json!(null));
                continue;
            };
            let messages = self.transport.get_messages(&channel, None, 0)?;
            let mut prefixes: BTreeMap<String, usize> = BTreeMap::new();
            let mut files = 0usize;
            let mut texts = 0usize;
            for message in &messages {
                let caption = message.content.caption().unwrap_or("");
                *prefixes.entry(classify(caption).to_string()).or_insert(0) += 1;
                match &message.content {
                    MessageContent::Text(_) => texts += 1,
                    MessageContent::File { .. } => files += 1,
                }
            }
            audit.insert(
                name.to_string(),
                serde_json::json!({
                    "channel": channel,
                    "messages": messages.len(),
                    "texts": texts,
                    "files": files,
                    "prefixes": prefixes,
                }),
            );
        }
        let inbox_about = match get_setting(&self.conn, KEY_INBOX_CHANNEL)? {
            Some(channel) => self.transport.get_channel_about(&channel)?,
            None => None,
        };
        audit.insert(
            "inbox_about".to_string(),
            serde_json::json!(inbox_about),
        );
        Ok(serde_json::Value::Object(audit))
    }

    /// 诊断用：下载最新 manifest 中某域的完整快照，校验分片、大小、sha256 并解压。
    pub fn verify_snapshot(&self, domain: &str) -> Result<serde_json::Value> {
        let (manifest, manifest_message_id) = self
            .latest_manifest()?
            .ok_or_else(|| SyncError::NotFound("latest manifest".to_string()))?;
        let entry = manifest
            .domains
            .get(domain)
            .ok_or_else(|| SyncError::NotFound(format!("manifest domain {domain}")))?;
        let snapshot = &entry.snapshot;
        let mut compressed = Vec::new();
        for message_id in &snapshot.message_ids {
            let message = self
                .transport
                .get_message(&snapshot.channel, *message_id)?
                .ok_or_else(|| {
                    SyncError::NotFound(format!(
                        "snapshot {domain} chunk message {message_id}"
                    ))
                })?;
            let data = message.content.file_data().ok_or_else(|| {
                SyncError::protocol(format!(
                    "snapshot {domain} chunk {message_id} is not a file message"
                ))
            })?;
            compressed.extend_from_slice(data);
        }
        let size_ok = compressed.len() as u64 == snapshot.size;
        let sha256 = sha256_hex(&compressed);
        let sha256_ok = sha256 == snapshot.sha256;
        if !size_ok || !sha256_ok {
            return Err(SyncError::protocol(format!(
                "snapshot {domain} verification failed: size={} expected={} sha_ok={sha256_ok}",
                compressed.len(),
                snapshot.size
            )));
        }
        let raw = deflate_decompress(&compressed)?;
        let payload: SnapshotPayload = serde_json::from_slice(&raw)?;
        if payload.domain != domain {
            return Err(SyncError::protocol(format!(
                "snapshot domain mismatch: {} != {domain}",
                payload.domain
            )));
        }
        let entities = payload
            .state
            .get("entities")
            .and_then(serde_json::Value::as_array)
            .map(|items| items.len())
            .unwrap_or(0);
        let tombstones = payload
            .state
            .get("tombstones")
            .and_then(serde_json::Value::as_array)
            .map(|items| items.len())
            .unwrap_or(0);
        Ok(serde_json::json!({
            "domain": domain,
            "manifest_gen": manifest.gen,
            "manifest_message_id": manifest_message_id,
            "chunks": snapshot.chunks,
            "message_ids": snapshot.message_ids.len(),
            "size": snapshot.size,
            "sha256": snapshot.sha256,
            "entities": entities,
            "tombstones": tombstones,
            "revs": payload.revs.len(),
        }))
    }

    /// 诊断/真机验证用：从最新 manifest 重新下载所有 snapshot 并导入当前引擎。
    /// 正常启动路径只在 cursor 缺失时触发；这里强制走一遍多分片下载/校验/导入链路。
    pub fn rebootstrap_from_latest_manifest(&mut self, now_ms: i64) -> Result<serde_json::Value> {
        let (manifest, manifest_message_id) = self
            .latest_manifest()?
            .ok_or_else(|| SyncError::NotFound("latest manifest".to_string()))?;
        if load_outbox(&self.conn)?
            .iter()
            .any(|entry| entry.status != "sent")
        {
            return Err(SyncError::invalid_state(
                "unsent outbox exists; retry or cancel outbound tasks before rebootstrap",
            ));
        }
        self.bootstrap_from_manifest(&manifest, now_ms, false, true)?;
        Ok(serde_json::json!({
            "manifest_gen": manifest.gen,
            "manifest_message_id": manifest_message_id,
            "domains": manifest.domains.keys().cloned().collect::<Vec<_>>(),
        }))
    }

    pub fn onboard(&mut self, now_ms: i64) -> Result<OnboardReport> {
        let device_id = self.device_id()?;
        let (task_channel, manifest_channel, device_channel, created_roots) =
            self.ensure_roots()?;
        let inbox_channel = self.ensure_inbox(&device_id)?;

        let mut bootstrap_gen = None;
        let latest = self.latest_manifest()?;
        if let Some((manifest, _manifest_msg)) = &latest {
            // manifest 已包含 gated 域（例如别的 v5.1 设备已发布过）：记住已发布，
            // 后续即使设备表暂时读不到也保持该域启用（manifest 不能静默丢域）。
            for domain in manifest.domains.keys() {
                if crate::domains::domain_is_v51_gated(domain) {
                    set_setting(&self.conn, &gated_domain_published_key(domain), "1")?;
                }
            }
        }
        let enabled = self.enabled_domains()?;
        if let Some((manifest, _manifest_msg)) = latest {
            let missing: Vec<String> = self
                .domains
                .keys()
                .filter(|domain| get_cursor(&self.conn, domain).ok().flatten().is_none())
                // 未启用的 gated 域（例如尚未发布的 video_progress）不触发 bootstrap，
                // 也不设 cursor，避免 cursor=0 拖累 reconcile 的 min_cursor。
                .filter(|domain| {
                    !crate::domains::domain_is_v51_gated(domain) || enabled.contains(*domain)
                })
                .cloned()
                .collect();
            if !missing.is_empty() {
                self.bootstrap_from_manifest(&manifest, now_ms, true, false)?;
                // Manifest 没覆盖的已启用域补基线 cursor，而不是让 onboard 每次都因
                // 缺 cursor 重新触发 bootstrap。
                self.initialize_domain_cursors(&enabled)?;
                bootstrap_gen = Some(manifest.gen);
            }
        } else {
            let manifest = self.publish_manifest(now_ms)?;
            bootstrap_gen = Some(manifest.gen);
        }
        self.initialize_domain_cursors(&enabled)?;

        self.catch_up(now_ms)?;
        self.cleanup_inbox_notices()?;

        let active_record = self.build_device_record(DeviceStatus::Active, now_ms)?;
        self.upsert_own_device_record(&active_record)?;
        let _ = self.emit_event(
            EventKind::DeviceOnboarded,
            None,
            None,
            None,
            None,
            Some(format!(
                "created_roots={created_roots} bootstrap_gen={bootstrap_gen:?}"
            )),
            now_ms,
        );

        let _ = (task_channel, manifest_channel, device_channel);
        Ok(OnboardReport {
            device_id,
            inbox_channel,
            created_roots,
            bootstrap_gen,
            status: DeviceStatus::Active,
        })
    }

    pub fn tick(&mut self, now_ms: i64) -> Result<TickReport> {
        let enabled = self.enabled_domains()?;
        let notices_ingested = self.ingest_inbox_with_enabled(now_ms, &enabled)?;
        let outbox_sent = self.process_outbox(now_ms)?;
        let (tasks_created, tasks_applied) = self.catch_up_with_enabled(now_ms, &enabled)?;
        let notices_cleaned = self.cleanup_inbox_notices()?;
        self.refresh_own_device_record(now_ms)?;
        Ok(TickReport {
            notices_ingested,
            outbox_sent,
            tasks_created,
            tasks_applied,
            notices_cleaned,
        })
    }

    pub fn submit_local_change(
        &mut self,
        domain: &str,
        drafts: Vec<TaskDraft>,
    ) -> Result<LocalTask> {
        let now = now_ms();
        if drafts.is_empty() {
            return Err(SyncError::protocol("local change has no tasks"));
        }
        let mut keys = BTreeSet::new();
        for draft in &drafts {
            if draft.key.trim().is_empty() {
                return Err(SyncError::protocol("local task key is empty"));
            }
            if !keys.insert(draft.key.clone()) {
                return Err(SyncError::protocol(format!(
                    "local change has duplicate key {}",
                    draft.key
                )));
            }
        }

        let device_id = self.device_id()?;
        let task_channel = self.task_store_channel()?;
        let batch_id = new_id();
        let task_id = new_id();
        let adapter = self
            .domains
            .get(domain)
            .ok_or_else(|| SyncError::NotFound(format!("domain adapter {domain}")))?;

        let tx = self.conn.transaction()?;
        let mut ops = Vec::with_capacity(drafts.len());
        for draft in drafts {
            let base_rev = get_entity_rev(&tx, domain, &draft.key)?;
            let rev = base_rev
                .checked_add(1)
                .ok_or_else(|| SyncError::protocol("entity revision overflow"))?;
            let op = TaskOp {
                op_id: new_id(),
                op: draft.op,
                key: draft.key,
                base_rev,
                rev,
                fields: draft.fields,
                resources: draft.resources,
            };
            op.validate()?;
            adapter.validate(&op)?;
            adapter.apply(&tx, &op)?;
            set_entity_rev(&tx, domain, &op.key, rev)?;
            insert_applied(&tx, &op.op_id, &batch_id, domain, now)?;
            ops.push(op);
        }

        let batch = TaskBatch {
            proto: PROTO,
            batch_id: batch_id.clone(),
            from: device_id.clone(),
            domain: domain.to_string(),
            created_ms: now,
            tasks: ops,
        };
        batch.validate()?;

        let op_ids = batch.op_ids();
        let mut summary = format!("{} · {} 项本地变更", domain, batch.tasks.len());
        if batch.tasks.len() == 1 {
            let task = &batch.tasks[0];
            summary = format!("{domain} · {} {key}", task.op, key = task.key);
        }
        let local_task = LocalTask {
            task_id: task_id.clone(),
            direction: TaskDirection::Outbound,
            kind: TaskKind::SendBatch,
            domain: domain.to_string(),
            batch_id: Some(batch_id.clone()),
            src: None,
            origin: Some(device_id.clone()),
            op_ids,
            summary,
            status: TaskStatus::Pending,
            attempts: 0,
            next_retry_at: None,
            progress: TaskProgress {
                done: 0,
                total: batch.tasks.len() as u64,
            },
            error_code: None,
            error_message: None,
            force_apply: false,
            created_ms: now,
            updated_ms: now,
        };
        save_task(&tx, &local_task)?;
        let entry = OutboxEntry {
            batch_id: batch_id.clone(),
            task_id,
            batch,
            status: "pending".to_string(),
            src: None,
            attempts: 0,
            next_retry_at: None,
            created_ms: now,
        };
        save_outbox(&tx, &entry)?;
        tx.commit()?;
        let _ = self.emit_event(
            EventKind::TaskCreated,
            Some(domain),
            Some(&local_task.task_id),
            local_task.batch_id.as_deref(),
            None,
            Some(local_task.summary.clone()),
            now,
        );
        let _ = task_channel;
        Ok(local_task)
    }

    pub fn process_outbox(&mut self, now_ms: i64) -> Result<usize> {
        let entries = load_outbox(&self.conn)?;
        let mut sent_count = 0usize;
        for mut entry in entries {
            if entry.status == "sent" {
                continue;
            }
            if entry.status == "failed" {
                // Dead-letter: keep blocking later entries until the user
                // explicitly retries or cancels it.
                break;
            }
            if entry.next_retry_at.map(|at| at > now_ms).unwrap_or(false) {
                // Preserve enqueue order: a retrying older batch must not let a
                // newer batch for the same or another key overtake it.
                break;
            }

            if entry.src.is_none() {
                let existing_msg = if entry.attempts > 0 {
                    self.find_batch_message(&entry.batch.batch_id)?
                } else {
                    // 新批次还没有发送过；每次本地写入都全库扫描会下载
                    // 海量历史任务文件，得不偿失。崩溃恢复的极端窗口接受
                    // 重复批次，由接收端 applied/op_id 幂等兜底。
                    None
                };
                if let Some(existing_msg) = existing_msg {
                    entry.src = Some(MessageRef {
                        channel: self.task_store_channel()?,
                        message_id: existing_msg,
                    });
                    save_outbox(&self.conn, &entry)?;
                } else {
                    match self.send_task_batch(&entry.batch) {
                        Ok(message_id) => {
                            entry.src = Some(MessageRef {
                                channel: self.task_store_channel()?,
                                message_id,
                            });
                            save_outbox(&self.conn, &entry)?;
                        }
                        Err(error) => {
                            entry.attempts += 1;
                            let retriable = error.is_retriable();
                            let dead = !retriable || entry.attempts >= MAX_TASK_ATTEMPTS;
                            entry.status = if dead { "failed" } else { "pending" }.to_string();
                            entry.next_retry_at = if dead {
                                None
                            } else {
                                Some(
                                    now_ms
                                        + flood_wait_ms(&error)
                                            .unwrap_or_else(|| retry_delay(entry.attempts)),
                                )
                            };
                            save_outbox(&self.conn, &entry)?;
                            let detail = error.to_string();
                            self.mark_task_failure(&entry.task_id, error, now_ms, true)?;
                            let _ = self.emit_event(
                                EventKind::OutboxFailed,
                                Some(&entry.batch.domain),
                                Some(&entry.task_id),
                                Some(&entry.batch.batch_id),
                                entry.src.as_ref().map(|src| src.message_id),
                                Some(detail),
                                now_ms,
                            );
                            break;
                        }
                    }
                }
            }

            if let Some(task) = load_task(&self.conn, &entry.task_id)? {
                let mut running = task.clone();
                running.status = TaskStatus::Running;
                running.attempts = entry.attempts;
                running.src = entry.src.clone();
                running.updated_ms = now_ms;
                save_task(&self.conn, &running)?;
            }

            let mut notification_error: Option<SyncError> = None;
            let targets = self.active_targets(&entry.batch.domain)?;
            for target in targets {
                if target.inbox_channel.trim().is_empty() {
                    notification_error = Some(SyncError::invalid_state(format!(
                        "device {} has empty inbox channel",
                        target.device_id
                    )));
                    break;
                }
                let src = entry.src.clone().expect("outbox source set above");
                let mut notice = TaskNotice::new(&entry.batch, src, now_ms);
                if let Some(key) = &self.auth_key {
                    let value = key.sign_value(
                        "task_notice",
                        &serde_json::to_value(&notice)?,
                    )?;
                    notice = serde_json::from_value(value)?;
                }
                let text = encode_prefixed(NOTICE_PREFIX, &notice)?;
                if let Err(error) = self.transport.send_text(&target.inbox_channel, &text) {
                    notification_error = Some(error);
                    break;
                }
            }

            if let Some(error) = notification_error {
                entry.attempts += 1;
                let retriable = error.is_retriable();
                let dead = !retriable || entry.attempts >= MAX_TASK_ATTEMPTS;
                entry.status = if dead { "failed" } else { "pending" }.to_string();
                entry.next_retry_at = if dead {
                    None
                } else {
                    Some(
                        now_ms
                            + flood_wait_ms(&error)
                                .unwrap_or_else(|| retry_delay(entry.attempts)),
                    )
                };
                save_outbox(&self.conn, &entry)?;
                let detail = error.to_string();
                self.mark_task_failure(&entry.task_id, error, now_ms, true)?;
                let _ = self.emit_event(
                    EventKind::OutboxFailed,
                    Some(&entry.batch.domain),
                    Some(&entry.task_id),
                    Some(&entry.batch.batch_id),
                    entry.src.as_ref().map(|src| src.message_id),
                    Some(detail),
                    now_ms,
                );
                break;
            }

            entry.status = "sent".to_string();
            entry.next_retry_at = None;
            save_outbox(&self.conn, &entry)?;

            if let Some(task) = load_task(&self.conn, &entry.task_id)? {
                let mut done = task;
                done.status = TaskStatus::Done;
                done.attempts = entry.attempts;
                done.src = entry.src.clone();
                done.progress.done = done.progress.total;
                done.error_code = None;
                done.error_message = None;
                done.next_retry_at = None;
                done.updated_ms = now_ms;
                save_task(&self.conn, &done)?;
            }
            let _ = self.emit_event(
                EventKind::OutboxSent,
                Some(&entry.batch.domain),
                Some(&entry.task_id),
                Some(&entry.batch.batch_id),
                entry.src.as_ref().map(|src| src.message_id),
                None,
                now_ms,
            );
            sent_count += 1;
        }
        Ok(sent_count)
    }

    pub fn ingest_inbox(&mut self, now_ms: i64) -> Result<usize> {
        let enabled = self.enabled_domains()?;
        self.ingest_inbox_with_enabled(now_ms, &enabled)
    }

    fn ingest_inbox_with_enabled(
        &mut self,
        now_ms: i64,
        enabled: &BTreeSet<String>,
    ) -> Result<usize> {
        let Some(inbox_channel) = get_setting(&self.conn, KEY_INBOX_CHANNEL)? else {
            return Ok(0);
        };
        let Some(task_channel) = get_setting(&self.conn, KEY_TASK_CHANNEL)? else {
            return Ok(0);
        };
        let policy = self.policy_state()?;
        let require_notice_auth = policy.admin_key.is_some()
            && policy
                .policy
                .as_ref()
                .map(|policy| policy.required_minor >= 1)
                .unwrap_or(false);
        let messages = self
            .transport
            .get_messages_meta(&inbox_channel, None, 0)?;
        let mut created = 0usize;

        let mut tasks = load_tasks(&self.conn)?;
        let mut task_by_batch: HashMap<String, TaskStatus> = tasks
            .iter()
            .filter(|task| task.kind == TaskKind::ApplyBatch)
            .filter_map(|task| task.batch_id.clone().map(|id| (id, task.status)))
            .collect();

        for message in messages {
            let Some(text) = message.content.text() else {
                continue;
            };
            let Some(notice) = parse_prefixed::<TaskNotice>(NOTICE_PREFIX, text) else {
                continue;
            };
            if notice.validate().is_err() {
                continue;
            }
            if notice.auth.is_none() && require_notice_auth {
                let _ = self.transport.delete_message(&inbox_channel, message.id);
                continue;
            }
            if notice.auth.is_some() {
                let value = match serde_json::to_value(&notice) {
                    Ok(value) => value,
                    Err(_) => continue,
                };
                if crate::auth::verify_object("task_notice", &value).is_err() {
                    let _ = self.transport.delete_message(&inbox_channel, message.id);
                    continue;
                }
            }
            if policy.admin_key.is_some() {
                if let Some(auth) = &notice.auth {
                    let trusted = self
                        .device_records()?
                        .into_iter()
                        .find(|(record, _)| record.device_id == notice.from)
                        .map(|(record, _)| {
                            record.auth.as_ref().map(|item| item.key.as_str())
                                == Some(auth.key.as_str())
                                && SyncEngine::<T>::device_trusted(&policy, &record)
                        })
                        .unwrap_or(false);
                    if !trusted {
                        let _ = self.transport.delete_message(&inbox_channel, message.id);
                        continue;
                    }
                }
            }
            if notice.src.channel != task_channel
                || !enabled.contains(&notice.domain)
            {
                let _ = self.transport.delete_message(&inbox_channel, message.id);
                continue;
            }
            if let Some((stored_channel, stored_message_id)) =
                notice_location(&self.conn, &notice.batch_id)?
            {
                if stored_channel == inbox_channel && stored_message_id == message.id {
                    // The original notice is still pending its task; do not delete it yet.
                    continue;
                }
                // A retry/duplicate notice for an already-recorded batch is redundant.
                let _ = self.transport.delete_message(&inbox_channel, message.id);
                continue;
            }
            if let Some(status) = task_by_batch.get(&notice.batch_id).copied() {
                if matches!(status, TaskStatus::Done | TaskStatus::Obsolete) {
                    let _ = self.transport.delete_message(&inbox_channel, message.id);
                } else {
                    // The task already exists (for example from archive
                    // reconciliation). Keep this notice mapped so it is
                    // cleaned after that task completes.
                    insert_notice(
                        &self.conn,
                        &notice.batch_id,
                        &notice.notice_id,
                        &inbox_channel,
                        message.id,
                        now_ms,
                    )?;
                }
                continue;
            }

            let task_id = new_id();
            let task = LocalTask {
                task_id,
                direction: TaskDirection::Inbound,
                kind: TaskKind::ApplyBatch,
                domain: notice.domain.clone(),
                batch_id: Some(notice.batch_id.clone()),
                src: Some(notice.src.clone()),
                origin: Some(notice.from.clone()),
                op_ids: Vec::new(),
                summary: format!("{} · {} 项同步任务", notice.domain, notice.op_count),
                status: TaskStatus::Pending,
                attempts: 0,
                next_retry_at: None,
                progress: TaskProgress {
                    done: 0,
                    total: notice.op_count as u64,
                },
                error_code: None,
                error_message: None,
                force_apply: false,
                created_ms: now_ms,
                updated_ms: now_ms,
            };
            let tx = self.conn.transaction()?;
            save_task(&tx, &task)?;
            insert_notice(
                &tx,
                &notice.batch_id,
                &notice.notice_id,
                &inbox_channel,
                message.id,
                now_ms,
            )?;
            tx.commit()?;
            task_by_batch.insert(notice.batch_id, TaskStatus::Pending);
            tasks.push(task);
            created += 1;
        }
        Ok(created)
    }

    pub fn reconcile(&mut self, now_ms: i64) -> Result<usize> {
        let enabled = self.enabled_domains()?;
        self.reconcile_with_enabled(now_ms, &enabled)
    }

    fn reconcile_with_enabled(
        &mut self,
        now_ms: i64,
        enabled: &BTreeSet<String>,
    ) -> Result<usize> {
        let Some(task_channel) = get_setting(&self.conn, KEY_TASK_CHANNEL)? else {
            return Ok(0);
        };
        // 只给已启用域维护 cursor：未启用的 gated 域（例如未发布的 video_progress）
        // 不进入 domain_cursors，避免它的 0 游标把 min_cursor 拉到 0、每轮全量重扫；
        // 首次启用的 gated 域在这里补基线（其他已启用域 cursor 的最小值）。
        self.initialize_domain_cursors(enabled)?;
        let domain_cursors: BTreeMap<String, MessageId> = self
            .domains
            .keys()
            .filter(|domain| enabled.contains(*domain))
            .map(|domain| {
                Ok((
                    domain.clone(),
                    get_cursor(&self.conn, domain)?.unwrap_or(0),
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let min_cursor = domain_cursors.values().copied().min().unwrap_or(0);
        let (batches, attestations) = read_task_channel(
            &self.transport,
            &task_channel,
            Some(min_cursor),
            Some(&domain_cursors),
        )?;
        self.attestations = attestations;
        let tasks = load_tasks(&self.conn)?;
        let mut seen: HashSet<String> = tasks
            .iter()
            .filter(|task| task.kind == TaskKind::ApplyBatch)
            .filter_map(|task| task.batch_id.clone())
            .collect();
        let mut blocked_domains: HashSet<String> = HashSet::new();
        let mut created = 0usize;

        for (message_id, batch) in batches {
            if !enabled.contains(&batch.domain) {
                continue;
            }
            if blocked_domains.contains(&batch.domain) {
                continue;
            }
            let cursor = get_cursor(&self.conn, &batch.domain)?.unwrap_or(0);
            if message_id <= cursor {
                continue;
            }
            if all_ops_applied(&self.conn, &batch)? {
                set_cursor(&self.conn, &batch.domain, message_id)?;
                continue;
            }
            if seen.contains(&batch.batch_id) {
                blocked_domains.insert(batch.domain.clone());
                continue;
            }
            let task = LocalTask {
                task_id: new_id(),
                direction: TaskDirection::Inbound,
                kind: TaskKind::ApplyBatch,
                domain: batch.domain.clone(),
                batch_id: Some(batch.batch_id.clone()),
                src: Some(MessageRef {
                    channel: task_channel.clone(),
                    message_id,
                }),
                origin: Some(batch.from.clone()),
                op_ids: batch.op_ids(),
                summary: format!("{} · {} 项同步任务", batch.domain, batch.tasks.len()),
                status: TaskStatus::Pending,
                attempts: 0,
                next_retry_at: None,
                progress: TaskProgress {
                    done: 0,
                    total: batch.tasks.len() as u64,
                },
                error_code: None,
                error_message: None,
                force_apply: false,
                created_ms: now_ms,
                updated_ms: now_ms,
            };
            save_task(&self.conn, &task)?;
            seen.insert(batch.batch_id);
            blocked_domains.insert(batch.domain);
            created += 1;
        }
        Ok(created)
    }

    pub fn process_tasks(&mut self, now_ms: i64) -> Result<usize> {
        let policy = self.policy_state()?;
        let require_attestation = policy.admin_key.is_some()
            && policy
                .policy
                .as_ref()
                .map(|policy| policy.required_minor >= 1)
                .unwrap_or(false);
        let all_tasks = load_tasks(&self.conn)?;
        // A Failed/Conflict inbound task is an unfinished prefix for its domain.
        // Keep blocking until the user explicitly retries (which may set
        // force_apply) or another resolution API handles it.
        let mut failed_domains: HashSet<String> = all_tasks
            .iter()
            .filter(|task| {
                task.kind == TaskKind::ApplyBatch
                    && task.direction == TaskDirection::Inbound
                    && matches!(task.status, TaskStatus::Failed | TaskStatus::Conflict)
            })
            .map(|task| task.domain.clone())
            .collect();
        let mut tasks = all_tasks;
        tasks.retain(|task| {
            task.kind == TaskKind::ApplyBatch
                && task.direction == TaskDirection::Inbound
                && matches!(
                    task.status,
                    TaskStatus::Pending | TaskStatus::Retrying | TaskStatus::Running
                )
        });
        tasks.sort_by_key(|task| {
            (
                task.src.as_ref().map(|src| src.message_id).unwrap_or(0),
                task.created_ms,
            )
        });

        let mut applied = 0usize;

        for mut task in tasks {
            if failed_domains.contains(&task.domain) {
                continue;
            }
            if task.status == TaskStatus::Retrying
                && task.next_retry_at.map(|at| at > now_ms).unwrap_or(false)
            {
                // A retrying prefix blocks later batches of the same domain;
                // otherwise the later batch could push the cursor past it.
                failed_domains.insert(task.domain.clone());
                continue;
            }
            let Some(src) = task.src.clone() else {
                let error = SyncError::protocol("inbound task has no src");
                let detail = error.to_string();
                self.mark_task_failure(&task.task_id, error, now_ms, false)?;
                let _ = self.emit_event(
                    EventKind::TaskFailed,
                    Some(&task.domain),
                    Some(&task.task_id),
                    task.batch_id.as_deref(),
                    None,
                    Some(detail),
                    now_ms,
                );
                failed_domains.insert(task.domain.clone());
                continue;
            };
            if let Some(task_channel) = get_setting(&self.conn, KEY_TASK_CHANNEL)? {
                if src.channel != task_channel {
                    let error = SyncError::protocol(format!(
                        "task source channel {} is not the task store {}",
                        src.channel, task_channel
                    ));
                    let detail = error.to_string();
                    self.mark_task_failure(&task.task_id, error, now_ms, false)?;
                    let _ = self.emit_event(
                        EventKind::TaskFailed,
                        Some(&task.domain),
                        Some(&task.task_id),
                        task.batch_id.as_deref(),
                        Some(src.message_id),
                        Some(detail),
                        now_ms,
                    );
                    failed_domains.insert(task.domain.clone());
                    continue;
                }
            }
            if require_attestation && !self.attestations.contains_key(&src.message_id) {
                let error = SyncError::protocol(format!(
                    "task batch {} has no v5.1 attestation",
                    src.message_id
                ));
                let detail = error.to_string();
                self.mark_task_failure(&task.task_id, error, now_ms, false)?;
                let _ = self.emit_event(
                    EventKind::TaskFailed,
                    Some(&task.domain),
                    Some(&task.task_id),
                    task.batch_id.as_deref(),
                    Some(src.message_id),
                    Some(detail),
                    now_ms,
                );
                failed_domains.insert(task.domain.clone());
                continue;
            }
            let (batch, raw_hash) = match self.read_batch(&src) {
                Ok(batch) => batch,
                Err(error) => {
                    let detail = error.to_string();
                    self.mark_task_failure(&task.task_id, error, now_ms, false)?;
                    let _ = self.emit_event(
                        EventKind::TaskFailed,
                        Some(&task.domain),
                        Some(&task.task_id),
                        task.batch_id.as_deref(),
                        Some(src.message_id),
                        Some(detail),
                        now_ms,
                    );
                    failed_domains.insert(task.domain.clone());
                    continue;
                }
            };
            let batch_validation = batch.validate().and_then(|_| {
                if batch.domain != task.domain {
                    Err(SyncError::protocol(format!(
                        "task domain {} does not match batch domain {}",
                        task.domain, batch.domain
                    )))
                } else if task.batch_id.as_deref() != Some(batch.batch_id.as_str()) {
                    Err(SyncError::protocol(format!(
                        "task batch_id {:?} does not match batch {}",
                        task.batch_id, batch.batch_id
                    )))
                } else if task.origin.as_deref().is_some_and(|origin| origin != batch.from) {
                    Err(SyncError::protocol(format!(
                        "task origin {:?} does not match batch from {}",
                        task.origin, batch.from
                    )))
                } else if task.progress.total > 0
                    && task.progress.total != batch.tasks.len() as u64
                {
                    Err(SyncError::protocol(format!(
                        "task op_count {} does not match batch task count {}",
                        task.progress.total,
                        batch.tasks.len()
                    )))
                } else {
                    Ok(())
                }
            });
            if let Err(error) = batch_validation {
                let detail = error.to_string();
                self.mark_task_failure(&task.task_id, error, now_ms, false)?;
                let _ = self.emit_event(
                    EventKind::TaskFailed,
                    Some(&task.domain),
                    Some(&task.task_id),
                    task.batch_id.as_deref(),
                    Some(src.message_id),
                    Some(detail),
                    now_ms,
                );
                failed_domains.insert(task.domain.clone());
                continue;
            }
            if let Some(attestation) = self.attestations.get(&src.message_id).cloned() {
                let verification = (|| -> Result<()> {
                    let auth = attestation.verify()?;
                    if attestation.target_channel != src.channel
                        || attestation.target_message_id != src.message_id
                    {
                        return Err(SyncError::protocol(
                            "task attestation target does not match source message",
                        ));
                    }
                    if attestation.target_sha256 != raw_hash {
                        return Err(SyncError::protocol(
                            "task attestation target sha256 mismatch",
                        ));
                    }
                    if attestation.batch_id != batch.batch_id
                        || attestation.from != batch.from
                        || attestation.domain != batch.domain
                        || attestation.op_count != batch.tasks.len()
                    {
                        return Err(SyncError::protocol(
                            "task attestation metadata does not match batch",
                        ));
                    }
                    let record = self
                        .device_records()?
                        .into_iter()
                        .find(|(record, _)| record.device_id == batch.from)
                        .map(|(record, _)| record);
                    let Some(record) = record else {
                        return Err(SyncError::protocol(format!(
                            "task sender {} has no device record",
                            batch.from
                        )));
                    };
                    let Some(record_auth) = record.auth.as_ref() else {
                        return Err(SyncError::protocol(format!(
                            "task sender {} is not v5.1 signed",
                            batch.from
                        )));
                    };
                    if record_auth.key != auth.key {
                        return Err(SyncError::protocol(
                            "task attestation key does not match sender device record",
                        ));
                    }
                    if policy.admin_key.is_some() && !SyncEngine::<T>::device_trusted(&policy, &record)
                    {
                        return Err(SyncError::protocol(format!(
                            "task sender {} is not a trusted v5.1 device",
                            batch.from
                        )));
                    }
                    Ok(())
                })();
                if let Err(error) = verification {
                    let detail = error.to_string();
                    self.mark_task_failure(&task.task_id, error, now_ms, false)?;
                    let _ = self.emit_event(
                        EventKind::TaskFailed,
                        Some(&task.domain),
                        Some(&task.task_id),
                        task.batch_id.as_deref(),
                        Some(src.message_id),
                        Some(detail),
                        now_ms,
                    );
                    failed_domains.insert(task.domain.clone());
                    continue;
                }
            }

            let cursor = get_cursor(&self.conn, &batch.domain)?.unwrap_or(0);
            if src.message_id <= cursor {
                if !all_ops_applied(&self.conn, &batch)? {
                    let error = SyncError::Conflict(format!(
                        "{} cursor {} already passed unapplied batch at {}",
                        batch.domain, cursor, src.message_id
                    ));
                    let detail = error.to_string();
                    self.mark_task_failure(&task.task_id, error, now_ms, false)?;
                    let _ = self.emit_event(
                        EventKind::TaskFailed,
                        Some(&task.domain),
                        Some(&task.task_id),
                        task.batch_id.as_deref(),
                        Some(src.message_id),
                        Some(detail),
                        now_ms,
                    );
                    failed_domains.insert(task.domain.clone());
                    continue;
                }
                task.status = TaskStatus::Obsolete;
                task.progress.done = task.progress.total;
                task.updated_ms = now_ms;
                save_task(&self.conn, &task)?;
                applied += 1;
                continue;
            }

            task.status = TaskStatus::Running;
            task.updated_ms = now_ms;
            save_task(&self.conn, &task)?;

            match self.apply_batch_transaction(&task, &batch, now_ms) {
                Ok(()) => {
                    task.status = TaskStatus::Done;
                    task.op_ids = batch.op_ids();
                    task.progress.done = task.progress.total;
                    task.attempts = 0;
                    task.next_retry_at = None;
                    task.error_code = None;
                    task.error_message = None;
                    task.updated_ms = now_ms;
                    save_task(&self.conn, &task)?;
                    let _ = self.emit_event(
                        EventKind::TaskApplied,
                        Some(&task.domain),
                        Some(&task.task_id),
                        task.batch_id.as_deref(),
                        Some(src.message_id),
                        None,
                        now_ms,
                    );
                    applied += 1;
                }
                Err(error) => {
                    let detail = error.to_string();
                    self.mark_task_failure(&task.task_id, error, now_ms, false)?;
                    let _ = self.emit_event(
                        EventKind::TaskFailed,
                        Some(&task.domain),
                        Some(&task.task_id),
                        task.batch_id.as_deref(),
                        Some(src.message_id),
                        Some(detail),
                        now_ms,
                    );
                    failed_domains.insert(task.domain.clone());
                }
            }
        }
        let _ = self.cleanup_inbox_notices()?;
        Ok(applied)
    }

    fn apply_batch_transaction(
        &mut self,
        _task: &LocalTask,
        batch: &TaskBatch,
        now_ms: i64,
    ) -> Result<()> {
        let adapter = self
            .domains
            .get(&batch.domain)
            .ok_or_else(|| SyncError::NotFound(format!("domain adapter {}", batch.domain)))?
            .as_ref();
        let tx = self.conn.transaction()?;
        for op in &batch.tasks {
            if applied_exists(&tx, &op.op_id)? {
                continue;
            }
            let current_rev = get_entity_rev(&tx, &batch.domain, &op.key)?;
            if !_task.force_apply && current_rev != op.base_rev {
                return Err(SyncError::Conflict(format!(
                    "{} {}: base_rev {} does not match local rev {}",
                    batch.domain, op.key, op.base_rev, current_rev
                )));
            }
            adapter.validate(op)?;
            adapter.apply(&tx, op)?;
            let next_rev = if _task.force_apply && current_rev != op.base_rev {
                current_rev
                    .checked_add(1)
                    .ok_or_else(|| SyncError::protocol("entity revision overflow"))?
            } else {
                op.rev
            };
            set_entity_rev(&tx, &batch.domain, &op.key, next_rev)?;
            insert_applied(&tx, &op.op_id, &batch.batch_id, &batch.domain, now_ms)?;
        }
        let current_cursor = get_cursor(&tx, &batch.domain)?.unwrap_or(0);
        let Some(src_msg_id) = task_src_msg_id(_task) else {
            return Err(SyncError::protocol("inbound task has no src message id"));
        };
        if src_msg_id > current_cursor {
            set_cursor(&tx, &batch.domain, src_msg_id)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn cleanup_inbox_notices(&mut self) -> Result<usize> {
        let notices = load_notices(&self.conn)?;
        if notices.is_empty() {
            return Ok(0);
        }
        let tasks = load_tasks(&self.conn)?;
        let mut statuses: HashMap<String, TaskStatus> = tasks
            .iter()
            .filter(|task| task.kind == TaskKind::ApplyBatch)
            .filter_map(|task| task.batch_id.clone().map(|id| (id, task.status)))
            .collect();
        let mut cleaned = 0usize;
        for (batch_id, _notice_id, channel, message_id, _received_ms) in notices {
            let Some(status) = statuses.get(&batch_id).copied() else {
                continue;
            };
            if !matches!(status, TaskStatus::Done | TaskStatus::Obsolete) {
                continue;
            }
            if self.transport.delete_message(&channel, message_id).is_ok() {
                delete_notice(&self.conn, &batch_id)?;
                statuses.insert(batch_id, status);
                cleaned += 1;
            }
        }
        Ok(cleaned)
    }

    pub fn publish_manifest(&mut self, now_ms: i64) -> Result<Manifest> {
        let manifest_channel = self.manifest_channel()?;
        let outbox = load_outbox(&self.conn)?;
        if outbox.iter().any(|entry| entry.status != "sent") {
            return Err(SyncError::invalid_state(
                "cannot publish manifest while outbox has unsent entries",
            ));
        }
        // A snapshot must reflect a truly applied state at its basis. Drain any
        // pending inbound work and advance cursors before taking the snapshot.
        self.catch_up(now_ms)?;
        if load_outbox(&self.conn)?
            .iter()
            .any(|entry| entry.status != "sent")
        {
            return Err(SyncError::invalid_state(
                "cannot publish manifest while outbox has unsent/failed entries",
            ));
        }
        if load_tasks(&self.conn)?.iter().any(|task| {
            task.kind == TaskKind::ApplyBatch
                && task.direction == TaskDirection::Inbound
                && matches!(
                    task.status,
                    TaskStatus::Pending
                        | TaskStatus::Running
                        | TaskStatus::Retrying
                        | TaskStatus::Failed
                        | TaskStatus::Conflict
                )
        }) {
            return Err(SyncError::invalid_state(
                "cannot publish manifest while inbound tasks are incomplete/conflicting",
            ));
        }
        for entry in load_outbox(&self.conn)? {
            if entry.status != "sent" {
                continue;
            }
            if let Some(src) = entry.src.as_ref() {
                let cursor = get_cursor(&self.conn, &entry.batch.domain)?.unwrap_or(0);
                if src.message_id > cursor {
                    return Err(SyncError::invalid_state(format!(
                        "domain {} cursor {} is behind sent outbox message {}; reconcile before publishing",
                        entry.batch.domain, cursor, src.message_id
                    )));
                }
            }
        }
        let policy = self.policy_state()?;
        if policy.admin_key.is_some()
            && policy
                .policy
                .as_ref()
                .map(|policy| policy.required_minor >= 1)
                .unwrap_or(false)
            && self.auth_key.is_none()
        {
            return Err(SyncError::invalid_state(
                "root policy requires signed manifests but no signing key is configured",
            ));
        }
        let latest = self.latest_manifest()?;
        if let Some((existing, _)) = &latest {
            if let Some(unknown) = existing
                .domains
                .keys()
                .find(|domain| !self.domains.contains_key(*domain))
            {
                return Err(SyncError::invalid_state(format!(
                    "cannot publish manifest: existing manifest contains unsupported domain {unknown}"
                )));
            }
        }
        // 本次要发布的域：
        // - 已出现在上一份 manifest 的域必须保留（不允许静默丢域）；
        // - gated 域（video_progress）必须过 RootPolicy + 全部非 Retired 设备
        //   v5.1 能力的门控；否则旧 v5 客户端会在 manifest 里遇到未知域；
        // - 其余已注册域照旧发布。
        let existing_domains: BTreeSet<String> = latest
            .as_ref()
            .map(|(manifest, _)| manifest.domains.keys().cloned().collect())
            .unwrap_or_default();
        let policy_ref = policy.policy.as_ref();
        let records: Vec<DeviceRecord> = if policy_ref.is_some()
            && self
                .domains
                .keys()
                .any(|domain| crate::domains::domain_is_v51_gated(domain))
        {
            self.device_records()?
                .into_iter()
                .map(|(record, _)| record)
                .collect()
        } else {
            Vec::new()
        };
        let own_capabilities = self.own_capabilities();
        let mut publishable: BTreeSet<String> = BTreeSet::new();
        for domain in self.domains.keys() {
            let already = existing_domains.contains(domain);
            if crate::domains::domain_publishable(
                domain,
                policy_ref,
                &records,
                &own_capabilities,
                already,
            ) {
                publishable.insert(domain.clone());
            }
        }
        for domain in &publishable {
            if crate::domains::domain_is_v51_gated(domain) {
                // 先落“已发布”标记，再发 manifest：之后即使设备表暂时读不到，
                // 该域也保持启用且不会被后续 manifest 丢掉。
                set_setting(&self.conn, &gated_domain_published_key(domain), "1")?;
            }
        }
        let latest_gen = latest.map(|(manifest, _)| manifest.gen).unwrap_or(0);
        let gen = latest_gen + 1;
        let publisher = self.device_id()?;

        struct Prepared {
            domain: String,
            schema: u32,
            compressed: Vec<u8>,
            sha256: String,
            basis_msg_id: MessageId,
        }
        let mut prepared = Vec::new();
        {
            for (domain, adapter) in &self.domains {
                if !publishable.contains(domain) {
                    continue;
                }
                let state = adapter.export(&self.conn)?;
                let revs = load_domain_revs(&self.conn, domain)?;
                let payload = SnapshotPayload {
                    proto: PROTO,
                    domain: domain.clone(),
                    schema: adapter.schema_version(),
                    state,
                    revs,
                };
                let raw = serde_json::to_vec(&payload)?;
                let compressed = deflate_compress(&raw)?;
                let sha256 = sha256_hex(&compressed);
                let basis_msg_id = get_cursor(&self.conn, domain)?.unwrap_or(0);
                prepared.push(Prepared {
                    domain: domain.clone(),
                    schema: adapter.schema_version(),
                    compressed,
                    sha256,
                    basis_msg_id,
                });
            }
        }

        let chunk_size = self.snapshot_chunk_bytes.max(1);
        let mut domains = BTreeMap::new();
        for item in prepared {
            let name = format!("snapshot-{}-{gen}.json.deflate", item.domain);
            let mut message_ids = Vec::new();
            let total_chunks = item.compressed.chunks(chunk_size).count();
            for (index, chunk) in item.compressed.chunks(chunk_size).enumerate() {
                let caption = format!("{SNAPSHOT_PREFIX}chunk={}/{}", index + 1, total_chunks);
                let message_id =
                    self.transport
                        .send_file(&manifest_channel, &name, &caption, chunk.to_vec())?;
                message_ids.push(message_id);
            }
            let chunks = message_ids.len() as u32;
            domains.insert(
                item.domain,
                DomainManifest {
                    schema: item.schema,
                    snapshot: SnapshotRef {
                        channel: manifest_channel.clone(),
                        message_ids,
                        sha256: item.sha256,
                        size: item.compressed.len() as u64,
                        chunks,
                        compression: "deflate".to_string(),
                    },
                    basis_msg_id: item.basis_msg_id,
                    entities: None,
                    tombstones: None,
                },
            );
        }

        let mut manifest = Manifest {
            proto: PROTO,
            gen,
            created_ms: now_ms,
            publisher,
            domains,
            auth: None,
        };
        manifest.validate()?;
        if let Some(key) = &self.auth_key {
            let signed = key.sign_value(
                "manifest",
                &serde_json::to_value(&manifest)?,
            )?;
            manifest = serde_json::from_value(signed)?;
        }
        let text = encode_prefixed(MANIFEST_PREFIX, &manifest)?;
        let manifest_message_id = self.transport.send_text(&manifest_channel, &text)?;

        for domain in &publishable {
            if get_cursor(&self.conn, domain)?.is_some() {
                continue;
            }
            // 非 gated 域从 0 开始回放；首次发布的 gated 域用其他已发布域 cursor
            // 的最小值做基线（避免 0 游标拖累 reconcile 的 min_cursor）。
            let baseline = if crate::domains::domain_is_v51_gated(domain) {
                publishable
                    .iter()
                    .filter(|other| *other != domain)
                    .filter_map(|other| get_cursor(&self.conn, other).ok().flatten())
                    .min()
                    .unwrap_or(0)
            } else {
                0
            };
            set_cursor(&self.conn, domain, baseline)?;
        }
        let _ = self.emit_event(
            EventKind::ManifestPublished,
            None,
            None,
            None,
            Some(manifest_message_id),
            Some(format!("gen={gen}")),
            now_ms,
        );
        Ok(manifest)
    }

    pub fn latest_manifest(&self) -> Result<Option<(Manifest, MessageId)>> {
        let Some(manifest_channel) = get_setting(&self.conn, KEY_MANIFEST_CHANNEL)? else {
            return Ok(None);
        };
        let messages = self
            .transport
            .get_messages_meta(&manifest_channel, None, 0)?;
        let policy = self.policy_state()?;
        let require_auth = policy.admin_key.is_some()
            && policy
                .policy
                .as_ref()
                .map(|policy| policy.required_minor >= 1)
                .unwrap_or(false);
        let mut best: Option<(Manifest, MessageId)> = None;
        for message in messages {
            let Some(text) = message.content.text() else {
                continue;
            };
            let Some(manifest) = parse_prefixed::<Manifest>(MANIFEST_PREFIX, text) else {
                continue;
            };
            if manifest.validate().is_err() {
                continue;
            }
            if manifest.auth.is_none() && require_auth {
                continue;
            }
            if manifest.auth.is_some() {
                let value = match serde_json::to_value(&manifest) {
                    Ok(value) => value,
                    Err(_) => continue,
                };
                if crate::auth::verify_object("manifest", &value).is_err() {
                    continue;
                }
            }
            if policy.admin_key.is_some() {
                let Some(auth) = manifest.auth.as_ref() else {
                    continue;
                };
                let trusted = self
                    .device_records()?
                    .into_iter()
                    .find(|(record, _)| record.device_id == manifest.publisher)
                    .map(|(record, _)| {
                        record.auth.as_ref().map(|item| item.key.as_str()) == Some(auth.key.as_str())
                            && SyncEngine::<T>::device_trusted(&policy, &record)
                    })
                    .unwrap_or(false);
                if !trusted {
                    continue;
                }
            }
            let replace = match &best {
                Some((current, current_msg)) => {
                    (manifest.gen, message.id) > (current.gen, *current_msg)
                }
                None => true,
            };
            if replace {
                best = Some((manifest, message.id));
            }
        }
        Ok(best)
    }

    pub fn tasks_list(&self, filter: TaskFilter) -> Result<Vec<LocalTask>> {
        let mut tasks = load_tasks(&self.conn)?;
        tasks.retain(|task| {
            filter
                .status
                .map(|status| task.status == status)
                .unwrap_or(true)
                && filter
                    .direction
                    .map(|direction| task.direction == direction)
                    .unwrap_or(true)
        });
        tasks.sort_by_key(|task| std::cmp::Reverse(task.updated_ms));
        if let Some(limit) = filter.limit {
            tasks.truncate(limit);
        }
        Ok(tasks)
    }

    pub fn tasks_summary(&self) -> Result<TaskSummary> {
        let mut summary = TaskSummary::default();
        for task in load_tasks(&self.conn)? {
            match task.status {
                TaskStatus::Pending => summary.pending += 1,
                TaskStatus::Running => summary.running += 1,
                TaskStatus::Retrying => summary.retrying += 1,
                TaskStatus::Done => summary.done += 1,
                TaskStatus::Failed => summary.failed += 1,
                TaskStatus::Conflict => summary.conflict += 1,
                TaskStatus::Obsolete => summary.obsolete += 1,
            }
        }
        Ok(summary)
    }

    pub fn retry_task(&mut self, task_id: &str) -> Result<LocalTask> {
        let mut task = load_task(&self.conn, task_id)?
            .ok_or_else(|| SyncError::NotFound(format!("local task {task_id}")))?;
        if task.direction == TaskDirection::Outbound {
            if let Some(batch_id) = task.batch_id.as_deref() {
                if let Some(entry) = load_outbox_entry(&self.conn, batch_id)? {
                    if entry.status == "sent" {
                        // An already-sent batch has no sender-side work left;
                        // reviving it to Pending would leave a forever-hung task.
                        task.status = TaskStatus::Done;
                        task.error_code = None;
                        task.error_message = None;
                        task.updated_ms = now_ms();
                        save_task(&self.conn, &task)?;
                        return Ok(task);
                    }
                }
            }
        }
        if task.kind == TaskKind::ApplyBatch
            && task.direction == TaskDirection::Inbound
            && task.status == TaskStatus::Conflict
        {
            // "重试" on a conflict means: accept the remote batch. Keep the
            // normal base_rev path for non-conflict failures.
            task.force_apply = true;
        }
        task.status = TaskStatus::Pending;
        task.attempts = 0;
        task.next_retry_at = None;
        task.error_code = None;
        task.error_message = None;
        task.updated_ms = now_ms();
        save_task(&self.conn, &task)?;
        if let Some(batch_id) = task.batch_id.as_deref() {
            if let Some(mut entry) = load_outbox_entry(&self.conn, batch_id)? {
                if entry.status != "sent" {
                    entry.status = "pending".to_string();
                    entry.attempts = 0;
                    entry.next_retry_at = None;
                    save_outbox(&self.conn, &entry)?;
                }
            }
        }
        Ok(task)
    }

    /// Cancel an unsent outbound batch (dead-letter escape hatch). Remote
    /// inbound tasks can also be skipped explicitly; this advances the domain
    /// cursor past the skipped batch and is only allowed when no earlier
    /// inbound task for that domain is still pending/retrying.
    pub fn cancel_task(&mut self, task_id: &str) -> Result<LocalTask> {
        let mut task = load_task(&self.conn, task_id)?
            .ok_or_else(|| SyncError::NotFound(format!("local task {task_id}")))?;
        if task.direction == TaskDirection::Inbound {
            if task.kind != TaskKind::ApplyBatch {
                return Err(SyncError::invalid_state(
                    "only inbound apply tasks can be cancelled",
                ));
            }
            let Some(src) = task.src.clone() else {
                return Err(SyncError::invalid_state("inbound task has no source"));
            };
            let tasks = load_tasks(&self.conn)?;
            let earlier = tasks.iter().any(|other| {
                other.task_id != task.task_id
                    && other.direction == TaskDirection::Inbound
                    && other.kind == TaskKind::ApplyBatch
                    && other.domain == task.domain
                    && matches!(
                        other.status,
                        TaskStatus::Pending
                            | TaskStatus::Running
                            | TaskStatus::Retrying
                            | TaskStatus::Failed
                            | TaskStatus::Conflict
                    )
                    && other
                        .src
                        .as_ref()
                        .map(|other_src| other_src.message_id < src.message_id)
                        .unwrap_or(false)
            });
            if earlier {
                return Err(SyncError::invalid_state(
                    "an earlier inbound task in this domain is still unfinished",
                ));
            }
            let cursor = get_cursor(&self.conn, &task.domain)?.unwrap_or(0);
            if src.message_id > cursor {
                set_cursor(&self.conn, &task.domain, src.message_id)?;
            }
        } else if task.direction == TaskDirection::Outbound {
            if let Some(batch_id) = task.batch_id.as_deref() {
                if let Some(entry) = load_outbox_entry(&self.conn, batch_id)? {
                    if entry.status == "sent" {
                        return Err(SyncError::invalid_state(
                            "outbound batch has already been sent",
                        ));
                    }
                    self.conn.execute(
                        "DELETE FROM outbox WHERE batch_id = ?1",
                        params![batch_id],
                    )?;
                }
            }
        } else {
            return Err(SyncError::invalid_state(
                "maintenance tasks cannot be cancelled",
            ));
        }
        task.status = TaskStatus::Obsolete;
        task.progress.done = task.progress.total;
        task.error_code = Some("cancelled".to_string());
        task.error_message = Some("cancelled locally".to_string());
        task.next_retry_at = None;
        task.updated_ms = now_ms();
        save_task(&self.conn, &task)?;
        Ok(task)
    }

    pub fn check_now(&mut self, now_ms: i64) -> Result<LocalTask> {
        let task = LocalTask {
            task_id: new_id(),
            direction: TaskDirection::Maintenance,
            kind: TaskKind::Repair,
            domain: "global".to_string(),
            batch_id: None,
            src: None,
            origin: None,
            op_ids: Vec::new(),
            summary: "立即检查并补齐同步".to_string(),
            status: TaskStatus::Running,
            attempts: 0,
            next_retry_at: None,
            progress: TaskProgress::default(),
            error_code: None,
            error_message: None,
            force_apply: false,
            created_ms: now_ms,
            updated_ms: now_ms,
        };
        save_task(&self.conn, &task)?;
        let mut failures: Vec<String> = Vec::new();
        if let Err(error) = self.ingest_inbox(now_ms) {
            failures.push(format!("ingest_inbox: {error}"));
        }
        if let Err(error) = self.process_outbox(now_ms) {
            failures.push(format!("process_outbox: {error}"));
        }
        if let Err(error) = self.catch_up(now_ms) {
            failures.push(format!("catch_up: {error}"));
        }
        if let Err(error) = self.cleanup_inbox_notices() {
            failures.push(format!("cleanup_inbox_notices: {error}"));
        }
        let record_result = self.refresh_own_device_record(now_ms);
        if let Err(error) = &record_result {
            failures.push(format!("refresh_own_device_record: {error}"));
        }
        if !failures.is_empty() {
            let message = failures.join("; ");
            let mut failed = task.clone();
            failed.status = TaskStatus::Failed;
            failed.error_code = Some("check_failed".to_string());
            failed.error_message = Some(message.clone());
            failed.updated_ms = now_ms;
            save_task(&self.conn, &failed)?;
            let _ = self.emit_event(
                EventKind::CheckCompleted,
                None,
                Some(&failed.task_id),
                None,
                None,
                Some(message.clone()),
                now_ms,
            );
            return Err(SyncError::invalid_state(format!(
                "check_now failed: {message}"
            )));
        }
        let mut done = task;
        done.status = TaskStatus::Done;
        done.updated_ms = now_ms;
        save_task(&self.conn, &done)?;
        let _ = self.emit_event(
            EventKind::CheckCompleted,
            None,
            Some(&done.task_id),
            None,
            None,
            Some(done.summary.clone()),
            now_ms,
        );
        Ok(done)
    }

    pub fn compact_archive(&mut self, now_ms: i64) -> Result<CompactionReport> {
        let Some((manifest, _)) = self.latest_manifest()? else {
            return Ok(CompactionReport::default());
        };
        let own_id = self.device_id()?;
        let own_record = self.build_device_record(DeviceStatus::Active, now_ms)?;
        let mut active: BTreeMap<String, DeviceRecord> = self
            .device_records()?
            .into_iter()
            .map(|(record, _)| (record.device_id.clone(), record))
            .filter(|(_, record)| record.status == DeviceStatus::Active)
            .collect();
        active.insert(own_id, own_record);

        let mut cutoffs = BTreeMap::new();
        for (domain, entry) in &manifest.domains {
            if entry.basis_msg_id <= 0 {
                continue;
            }
            let mut cutoff = entry.basis_msg_id;
            let mut every_device_applied = true;
            for record in active.values() {
                if !crate::domains::capabilities_cover_domain(&record.capabilities, domain) {
                    // A device that does not support this domain cannot
                    // consume (and should not block) its task stream.
                    continue;
                }
                match record.applied.get(domain) {
                    Some(position) => cutoff = cutoff.min(position.basis_msg_id),
                    None => {
                        every_device_applied = false;
                        break;
                    }
                }
            }
            if every_device_applied && cutoff > 0 {
                cutoffs.insert(domain.clone(), cutoff);
            }
        }
        if cutoffs.is_empty() {
            return Ok(CompactionReport::default());
        }

        let task_channel = self.task_store_channel()?;
        let messages = self.transport.get_messages(&task_channel, None, 0)?;
        let mut deleted_messages = 0usize;
        let mut deleted_targets: HashSet<MessageId> = HashSet::new();
        for message in messages {
            if let Some(batch) = parse_task_message(&message) {
                let Some(cutoff) = cutoffs.get(&batch.domain) else {
                    continue;
                };
                if message.id <= *cutoff {
                    self.transport.delete_message(&task_channel, message.id)?;
                    deleted_targets.insert(message.id);
                    deleted_messages += 1;
                }
                continue;
            }
            if let Some(text) = message.content.text() {
                if let Some(attestation) =
                    parse_prefixed::<crate::auth::TaskAttestation>(ATTESTATION_PREFIX, text)
                {
                    if deleted_targets.contains(&attestation.target_message_id) {
                        self.transport.delete_message(&task_channel, message.id)?;
                    }
                }
            }
        }
        let _ = self.emit_event(
            EventKind::ArchiveCompacted,
            None,
            None,
            None,
            None,
            Some(format!("deleted_messages={deleted_messages}")),
            now_ms,
        );
        Ok(CompactionReport {
            deleted_messages,
            cutoffs,
        })
    }

    fn ensure_roots(&mut self) -> Result<(ChannelId, ChannelId, ChannelId, bool)> {
        if let (Some(task_channel), Some(manifest_channel), Some(device_channel)) = (
            get_setting(&self.conn, KEY_TASK_CHANNEL)?,
            get_setting(&self.conn, KEY_MANIFEST_CHANNEL)?,
            get_setting(&self.conn, KEY_DEVICE_CHANNEL)?,
        ) {
            if !task_channel.is_empty()
                && !manifest_channel.is_empty()
                && !device_channel.is_empty()
            {
                // 已经选定的根频道是稳定事实，不能因为后来出现一个
                // “更小”的候选频道就在 onboard 时悄悄切根。
                return Ok((task_channel, manifest_channel, device_channel, false));
            }
        }
        if let Some(chosen) = self.find_root_candidates()?.into_iter().next() {
            self.store_root_settings(&chosen)?;
            return Ok((
                chosen.task_channel,
                chosen.manifest_channel,
                chosen.device_channel,
                false,
            ));
        }

        let device_id = self.device_id()?;
        let task_channel = self
            .transport
            .create_channel(TASK_STORE_TITLE, "Wenman v5 sync task store (append-only)")?;
        let manifest_channel = self.transport.create_channel(
            MANIFEST_TITLE,
            "Wenman v5 sync state manifest and snapshots",
        )?;
        let device_channel = self
            .transport
            .create_channel(DEVICE_TABLE_TITLE, "Wenman v5 device registry")?;
        let init = RootInit {
            proto: PROTO,
            device_id,
            task_channel: task_channel.clone(),
            manifest_channel: manifest_channel.clone(),
            device_channel: device_channel.clone(),
            created_ms: now_ms(),
        };
        self.transport
            .send_text(&task_channel, &encode_prefixed(ROOT_INIT_PREFIX, &init)?)?;

        // Two devices may both have seen an empty account and created root
        // sets. Resolve by the deterministic smallest task-store channel id;
        // the loser discards its freshly created channels and adopts the
        // winner.
        if let Some(winner) = self.find_root_candidates()?.into_iter().next() {
            if winner.task_channel != task_channel {
                let _ = self.transport.delete_channel(&manifest_channel);
                let _ = self.transport.delete_channel(&device_channel);
                let _ = self.transport.delete_channel(&task_channel);
                self.store_root_settings(&winner)?;
                return Ok((
                    winner.task_channel,
                    winner.manifest_channel,
                    winner.device_channel,
                    false,
                ));
            }
            self.store_root_settings(&winner)?;
            return Ok((
                winner.task_channel,
                winner.manifest_channel,
                winner.device_channel,
                true,
            ));
        }

        self.store_root_settings(&init)?;
        Ok((task_channel, manifest_channel, device_channel, true))
    }

    fn store_root_settings(&self, init: &RootInit) -> Result<()> {
        set_setting(&self.conn, KEY_TASK_CHANNEL, &init.task_channel)?;
        set_setting(&self.conn, KEY_MANIFEST_CHANNEL, &init.manifest_channel)?;
        set_setting(&self.conn, KEY_DEVICE_CHANNEL, &init.device_channel)?;
        Ok(())
    }

    fn find_root_candidates(&self) -> Result<Vec<RootInit>> {
        let channels = self.transport.list_channels_by_title(TASK_STORE_TITLE)?;
        let mut candidates = Vec::new();
        for channel in channels {
            let messages = self.transport.get_messages_meta(&channel, None, 0)?;
            let marker = messages.iter().rev().find_map(|message| {
                message
                    .content
                    .text()
                    .and_then(|text| parse_prefixed::<RootInit>(ROOT_INIT_PREFIX, text))
            });
            let Some(init) = marker else {
                continue;
            };
            if init.validate().is_err() || init.task_channel != channel {
                continue;
            }
            candidates.push(init);
        }
        candidates.sort_by(|left, right| {
            match (
                left.task_channel.parse::<i64>(),
                right.task_channel.parse::<i64>(),
            ) {
                (Ok(a), Ok(b)) => a
                    .cmp(&b)
                    .then_with(|| left.task_channel.cmp(&right.task_channel)),
                _ => left.task_channel.cmp(&right.task_channel),
            }
        });
        Ok(candidates)
    }

    fn ensure_inbox(&mut self, device_id: &DeviceId) -> Result<ChannelId> {
        let marker = inbox_marker(device_id);
        if let Some(channel) = get_setting(&self.conn, KEY_INBOX_CHANNEL)? {
            if self.transport.get_channel_about(&channel)?.as_deref() == Some(marker.as_str()) {
                return Ok(channel);
            }
        }
        let title = inbox_title(device_id);
        for channel in self.transport.list_channels_by_title(&title)? {
            if self.transport.get_channel_about(&channel)?.as_deref() != Some(marker.as_str()) {
                continue;
            }
            set_setting(&self.conn, KEY_INBOX_CHANNEL, &channel)?;
            return Ok(channel);
        }
        let channel = self.transport.create_channel(&title, &marker)?;
        set_setting(&self.conn, KEY_INBOX_CHANNEL, &channel)?;
        Ok(channel)
    }

    fn build_device_record(&self, status: DeviceStatus, now_ms: i64) -> Result<DeviceRecord> {
        let device_id = self.device_id()?;
        let inbox_channel = get_setting(&self.conn, KEY_INBOX_CHANNEL)?.unwrap_or_default();
        let mut applied = BTreeMap::new();
        for domain in self.domains.keys() {
            applied.insert(
                domain.clone(),
                AppliedPosition {
                    basis_msg_id: get_cursor(&self.conn, domain)?.unwrap_or(0),
                    last_rev: None,
                },
            );
        }
        let mut record = DeviceRecord {
            proto: PROTO,
            device_id,
            name: self.name.clone(),
            platform: self.platform.clone(),
            inbox_channel,
            // v5.1：除域名单外，配置了签名密钥时追加 "v5.1" 能力标识（协议 2.4）。
            capabilities: self.own_capabilities(),
            applied,
            last_seen_ms: now_ms,
            status,
            nonce: self.nonce.clone(),
            auth: None,
        };
        if let Some(key) = &self.auth_key {
            let signed = key.sign_value(
                "device_record",
                &serde_json::to_value(&record)?,
            )?;
            record = serde_json::from_value(signed)?;
        }
        Ok(record)
    }

    fn upsert_own_device_record(&mut self, record: &DeviceRecord) -> Result<MessageId> {
        let channel = self.device_table_channel()?;
        let encoded = encode_prefixed(DEVICE_PREFIX, record)?;
        let stored_row = get_setting(&self.conn, KEY_DEVICE_ROW_MSG)?
            .and_then(|value| value.parse::<MessageId>().ok());

        if let Some(message_id) = stored_row {
            if let Some(message) = self.transport.get_message(&channel, message_id)? {
                if let Some(text) = message.content.text() {
                    if let Some(existing) = parse_prefixed::<DeviceRecord>(DEVICE_PREFIX, text) {
                        if existing.device_id == record.device_id {
                            self.transport.edit_text(&channel, message_id, &encoded)?;
                            self.last_device_record_sync_ms = record.last_seen_ms;
                            return Ok(message_id);
                        }
                    }
                }
            }
        }

        for (existing, message_id) in parse_device_records(&self.transport, &channel)? {
            if existing.device_id == record.device_id {
                self.transport.edit_text(&channel, message_id, &encoded)?;
                set_setting(&self.conn, KEY_DEVICE_ROW_MSG, &message_id.to_string())?;
                self.last_device_record_sync_ms = record.last_seen_ms;
                return Ok(message_id);
            }
        }

        let message_id = self.transport.send_text(&channel, &encoded)?;
        set_setting(&self.conn, KEY_DEVICE_ROW_MSG, &message_id.to_string())?;
        self.last_device_record_sync_ms = record.last_seen_ms;
        Ok(message_id)
    }

    fn refresh_own_device_record(&mut self, now_ms: i64) -> Result<()> {
        let min_interval = self.transport.device_record_edit_interval_ms();
        if min_interval > 0
            && now_ms.saturating_sub(self.last_device_record_sync_ms) < min_interval
        {
            return Ok(());
        }
        let device_id = self.device_id()?;
        let own = parse_device_records(&self.transport, &self.device_table_channel()?)?
            .into_iter()
            .find(|(record, _)| record.device_id == device_id);
        let Some((mut record, _message_id)) = own else {
            return Ok(());
        };
        record.last_seen_ms = now_ms;
        // 升级后的设备在下一次心跳就把新能力（"v5.1" / video_progress）写回设备表，
        // 这样其他设备重新计算 gating 时能看到它已升级。
        record.capabilities = self.own_capabilities();
        record.applied = self
            .domains
            .keys()
            .map(|domain| {
                Ok((
                    domain.clone(),
                    AppliedPosition {
                        basis_msg_id: get_cursor(&self.conn, domain)?.unwrap_or(0),
                        last_rev: None,
                    },
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        if record.status == DeviceStatus::Syncing {
            record.status = DeviceStatus::Active;
        }
        record.auth = None;
        if let Some(key) = &self.auth_key {
            let signed = key.sign_value(
                "device_record",
                &serde_json::to_value(&record)?,
            )?;
            record = serde_json::from_value(signed)?;
        }
        if let Err(error) = self.upsert_own_device_record(&record) {
            if let Some(wait_ms) = flood_wait_ms(&error) {
                // Never let a device-record heartbeat failure abort task
                // processing; retry after Telegram's requested cool-down.
                self.last_device_record_sync_ms = now_ms.saturating_add(wait_ms);
                return Ok(());
            }
            return Err(error);
        }
        Ok(())
    }

    fn policy_state(&self) -> Result<PolicyState> {
        let Some(channel) = get_setting(&self.conn, KEY_DEVICE_CHANNEL)? else {
            return Ok(PolicyState::default());
        };
        let messages = self.transport.get_messages_meta(&channel, None, 0)?;
        let mut state = PolicyState::default();
        let mut pending_approvals = Vec::new();
        let mut pending_revokes = Vec::new();
        for message in messages {
            let Some(text) = message.content.text() else {
                continue;
            };
            let Some(value) = parse_prefixed::<serde_json::Value>(POLICY_PREFIX, text) else {
                continue;
            };
            let Some(kind) = value.get("kind").and_then(serde_json::Value::as_str) else {
                continue;
            };
            match kind {
                "root_policy" => {
                    let Ok(policy) = serde_json::from_value::<crate::auth::RootPolicy>(value)
                    else {
                        continue;
                    };
                    let Ok(auth) = policy.verify() else {
                        continue;
                    };
                    if let Some(existing) = &state.admin_key {
                        if existing != &auth.key {
                            continue;
                        }
                    }
                    state.admin_key = Some(auth.key);
                    state.policy = Some(policy);
                }
                "device_approval" => {
                    if let Ok(approval) =
                        serde_json::from_value::<crate::auth::DeviceApproval>(value)
                    {
                        if approval.verify().is_ok() {
                            pending_approvals.push((message.id, approval));
                        }
                    }
                }
                "device_revoke" => {
                    if let Ok(revoke) =
                        serde_json::from_value::<crate::auth::DeviceRevoke>(value)
                    {
                        if revoke.verify().is_ok() {
                            pending_revokes.push((message.id, revoke));
                        }
                    }
                }
                _ => {}
            }
        }
        let Some(admin) = &state.admin_key else {
            return Ok(state);
        };
        let task_channel = state
            .policy
            .as_ref()
            .map(|policy| policy.task_channel.clone())
            .unwrap_or_default();
        for (_id, approval) in pending_approvals {
            if approval.auth.as_ref().map(|auth| &auth.key) != Some(admin)
                || approval.task_channel != task_channel
            {
                continue;
            }
            state.approvals.insert(approval.device_id.clone(), approval);
        }
        for (_id, revoke) in pending_revokes {
            if revoke.auth.as_ref().map(|auth| &auth.key) != Some(admin)
                || revoke.task_channel != task_channel
            {
                continue;
            }
            state.revoked.insert(revoke.device_id.clone(), revoke);
        }
        Ok(state)
    }

    fn device_trusted(state: &PolicyState, record: &DeviceRecord) -> bool {
        let Some(admin) = &state.admin_key else {
            return true;
        };
        let Some(record_auth) = &record.auth else {
            return false;
        };
        if &record_auth.key == admin {
            return true;
        }
        let Some(approval) = state.approvals.get(&record.device_id) else {
            return false;
        };
        if approval.device_key != record_auth.key || approval.inbox_channel != record.inbox_channel
        {
            return false;
        }
        if let Some(revoke) = state.revoked.get(&record.device_id) {
            if revoke.revoked_ms >= approval.approved_ms {
                return false;
            }
        }
        true
    }

    /// Publish or refresh the root policy. Requires a signing key and, once a
    /// policy exists, that key must be the current admin key.
    pub fn publish_root_policy(
        &mut self,
        media_channel: Option<String>,
        required_minor: u32,
    ) -> Result<crate::auth::RootPolicy> {
        let key = self
            .auth_key
            .clone()
            .ok_or_else(|| SyncError::invalid_state("no signing key for root policy"))?;
        let current = self.policy_state()?;
        if let Some(admin) = &current.admin_key {
            if admin != &key.public_key_b64() {
                return Err(SyncError::conflict(
                    "root policy admin key belongs to another device",
                ));
            }
        }
        let task_channel = self.task_store_channel()?;
        let device_channel = self.device_table_channel()?;
        let schemas = self
            .domains
            .iter()
            .map(|(domain, adapter)| (domain.clone(), adapter.schema_version()))
            .collect();
        let mut policy = crate::auth::RootPolicy {
            proto: PROTO,
            kind: "root_policy".to_string(),
            v: crate::auth::AUTH_VERSION.to_string(),
            task_channel,
            media_channel: media_channel.clone(),
            required_minor,
            schemas,
            created_ms: now_ms(),
            auth: None,
        };
        let signed = key.sign_value("root_policy", &serde_json::to_value(&policy)?)?;
        policy = serde_json::from_value(signed)?;
        if let Some(channel) = media_channel {
            set_setting(&self.conn, KEY_MEDIA_CHANNEL, &channel)?;
        }
        let text = encode_prefixed(POLICY_PREFIX, &policy)?;
        self.transport.send_text(&device_channel, &text)?;
        Ok(policy)
    }

    pub fn approve_device(&mut self, device_id: &str) -> Result<crate::auth::DeviceApproval> {
        let key = self
            .auth_key
            .clone()
            .ok_or_else(|| SyncError::invalid_state("no signing key for approval"))?;
        let policy = self.policy_state()?;
        let Some(admin) = policy.admin_key.as_deref() else {
            return Err(SyncError::invalid_state("root policy does not exist"));
        };
        if admin != key.public_key_b64() {
            return Err(SyncError::conflict("only the root admin can approve devices"));
        }
        let record = self
            .device_records()?
            .into_iter()
            .find(|(record, _)| record.device_id == device_id)
            .map(|(record, _)| record)
            .ok_or_else(|| SyncError::NotFound(format!("device {device_id}")))?;
        let record_auth = record
            .auth
            .as_ref()
            .ok_or_else(|| SyncError::invalid_state("device record is not signed"))?;
        let task_channel = self.task_store_channel()?;
        let mut approval = crate::auth::DeviceApproval {
            proto: PROTO,
            kind: "device_approval".to_string(),
            v: crate::auth::AUTH_VERSION.to_string(),
            task_channel,
            device_id: record.device_id,
            device_key: record_auth.key.clone(),
            inbox_channel: record.inbox_channel,
            approved_ms: now_ms(),
            auth: None,
        };
        let signed = key.sign_value("device_approval", &serde_json::to_value(&approval)?)?;
        approval = serde_json::from_value(signed)?;
        let device_channel = self.device_table_channel()?;
        let text = encode_prefixed(POLICY_PREFIX, &approval)?;
        self.transport.send_text(&device_channel, &text)?;
        Ok(approval)
    }

    pub fn revoke_device(&mut self, device_id: &str) -> Result<crate::auth::DeviceRevoke> {
        let key = self
            .auth_key
            .clone()
            .ok_or_else(|| SyncError::invalid_state("no signing key for revoke"))?;
        let policy = self.policy_state()?;
        let Some(admin) = policy.admin_key.as_deref() else {
            return Err(SyncError::invalid_state("root policy does not exist"));
        };
        if admin != key.public_key_b64() {
            return Err(SyncError::conflict("only the root admin can revoke devices"));
        }
        let task_channel = self.task_store_channel()?;
        let mut revoke = crate::auth::DeviceRevoke {
            proto: PROTO,
            kind: "device_revoke".to_string(),
            v: crate::auth::AUTH_VERSION.to_string(),
            task_channel,
            device_id: device_id.to_string(),
            revoked_ms: now_ms(),
            auth: None,
        };
        let signed = key.sign_value("device_revoke", &serde_json::to_value(&revoke)?)?;
        revoke = serde_json::from_value(signed)?;
        let device_channel = self.device_table_channel()?;
        let text = encode_prefixed(POLICY_PREFIX, &revoke)?;
        self.transport.send_text(&device_channel, &text)?;
        Ok(revoke)
    }

    pub fn media_channel(&self) -> Result<Option<ChannelId>> {
        get_setting(&self.conn, KEY_MEDIA_CHANNEL)
    }

    /// Public diagnostic snapshot for v5.1 auth / root policy / device trust.
    pub fn auth_status(&self) -> Result<serde_json::Value> {
        let state = self.policy_state()?;
        let policy = state.policy.as_ref();
        let media_channel = policy
            .and_then(|policy| policy.media_channel.clone())
            .or(self.media_channel()?);
        let devices: Vec<serde_json::Value> = self
            .device_records()?
            .into_iter()
            .map(|(record, _)| {
                serde_json::json!({
                    "device_id": record.device_id,
                    "signed": record.auth.is_some(),
                    "trusted": Self::device_trusted(&state, &record),
                })
            })
            .collect();
        Ok(serde_json::json!({
            "signing_enabled": self.auth_key.is_some(),
            "public_key": self.auth_key.as_ref().map(|key| key.public_key_b64()),
            "policy": policy,
            "admin_key": state.admin_key,
            "required_minor": policy.map(|policy| policy.required_minor).unwrap_or(0),
            "media_channel": media_channel,
            "schemas": policy.map(|policy| policy.schemas.clone()),
            "approvals": state.approvals.values().collect::<Vec<_>>(),
            "revoked": state.revoked.values().collect::<Vec<_>>(),
            "devices": devices,
        }))
    }

    fn ensure_media_channel(&mut self) -> Result<ChannelId> {
        const MEDIA_TITLE: &str = "文漫·同步资源";
        const MEDIA_MARKER: &str = "w5r|proto=5|v=5.1";
        if let Some(channel) = get_setting(&self.conn, KEY_MEDIA_CHANNEL)? {
            if self
                .transport
                .get_channel_about(&channel)?
                .as_deref()
                == Some(MEDIA_MARKER)
            {
                return Ok(channel);
            }
        }
        for channel in self.transport.list_channels_by_title(MEDIA_TITLE)? {
            if self
                .transport
                .get_channel_about(&channel)?
                .as_deref()
                == Some(MEDIA_MARKER)
            {
                set_setting(&self.conn, KEY_MEDIA_CHANNEL, &channel)?;
                return Ok(channel);
            }
        }
        let channel = self.transport.create_channel(MEDIA_TITLE, MEDIA_MARKER)?;
        set_setting(&self.conn, KEY_MEDIA_CHANNEL, &channel)?;
        Ok(channel)
    }

    /// Store a media resource in the v5.1 resource channel, content-addressed
    /// by `(role, sha256)`. Old v5 clients ignore the `w5r|` caption.
    pub fn upload_resource(
        &mut self,
        role: &str,
        name: &str,
        mime: &str,
        bytes: Vec<u8>,
    ) -> Result<ResourceRef> {
        if role.trim().is_empty() || bytes.is_empty() {
            return Err(SyncError::protocol(
                "resource role/name cannot be empty and resource body cannot be empty",
            ));
        }
        let sha256 = crate::auth::sha256_hex(&bytes);
        let size = bytes.len() as u64;
        let existing: Option<(String, i64, i64, String)> = self
            .conn
            .query_row(
                "SELECT channel, message_id, size, mime FROM resources WHERE role = ?1 AND sha256 = ?2",
                params![role, sha256],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        if let Some((channel, message_id, _stored_size, stored_mime)) = existing {
            return Ok(ResourceRef {
                role: role.to_string(),
                part_no: None,
                copy_no: None,
                channel,
                message_id,
                size,
                sha256: Some(sha256),
                mime: Some(stored_mime),
            });
        }
        let channel = self.ensure_media_channel()?;
        // Cross-device dedupe: another device may already have uploaded the
        // same content-addressed resource. Index captions from the media
        // channel before sending a duplicate file.
        self.index_remote_resources(&channel)?;
        let existing: Option<(String, i64, i64, String)> = self
            .conn
            .query_row(
                "SELECT channel, message_id, size, mime FROM resources WHERE role = ?1 AND sha256 = ?2",
                params![role, sha256],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        if let Some((channel, message_id, _stored_size, stored_mime)) = existing {
            return Ok(ResourceRef {
                role: role.to_string(),
                part_no: None,
                copy_no: None,
                channel,
                message_id,
                size,
                sha256: Some(sha256),
                mime: Some(stored_mime),
            });
        }
        let caption = format!("w5r|role={role}|sha256={sha256}|mime={mime}");
        let message_id =
            self.transport
                .send_file(&channel, name, &caption, bytes)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO resources
             (role, sha256, channel, message_id, size, mime, created_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![role, sha256, channel, message_id, size as i64, mime, now_ms()],
        )?;
        Ok(ResourceRef {
            role: role.to_string(),
            part_no: None,
            copy_no: None,
            channel,
            message_id,
            size,
            sha256: Some(sha256),
            mime: Some(mime.to_string()),
        })
    }

    pub fn fetch_resource(&self, resource: &ResourceRef) -> Result<Vec<u8>> {
        let message = self
            .transport
            .get_message(&resource.channel, resource.message_id)?
            .ok_or_else(|| {
                SyncError::NotFound(format!(
                    "resource message {}/{}",
                    resource.channel, resource.message_id
                ))
            })?;
        let bytes = message
            .content
            .file_data()
            .ok_or_else(|| SyncError::protocol("resource message is not a file"))?
            .to_vec();
        if resource.size > 0 && bytes.len() as u64 != resource.size {
            return Err(SyncError::protocol(format!(
                "resource size mismatch: {} != {}",
                bytes.len(),
                resource.size
            )));
        }
        if let Some(sha256) = resource.sha256.as_deref() {
            if crate::auth::sha256_hex(&bytes) != sha256 {
                return Err(SyncError::protocol("resource sha256 mismatch"));
            }
        }
        Ok(bytes)
    }

    /// Index any existing `w5r|role=...|sha256=...|mime=...` resource
    /// messages from the media channel into the local lookup table. This lets
    /// a device that is migrating old local covers reuse resources another
    /// device already uploaded instead of re-uploading identical bytes.
    fn index_remote_resources(&mut self, channel: &ChannelId) -> Result<()> {
        let messages = self.transport.get_messages_meta(channel, None, 0)?;
        for message in messages {
            let Some(text) = message.content.caption() else {
                continue;
            };
            let Some(rest) = text.strip_prefix(RESOURCE_PREFIX) else {
                continue;
            };
            let mut role: Option<&str> = None;
            let mut sha256: Option<&str> = None;
            let mut mime: Option<&str> = None;
            for part in rest.split('|') {
                if let Some((key, value)) = part.split_once('=') {
                    match key {
                        "role" => role = Some(value),
                        "sha256" => sha256 = Some(value),
                        "mime" => mime = Some(value),
                        _ => {}
                    }
                }
            }
            let (Some(role), Some(sha256)) = (role, sha256) else {
                continue;
            };
            if role.is_empty() || sha256.len() != 64 {
                continue;
            }
            self.conn.execute(
                "INSERT OR IGNORE INTO resources
                 (role, sha256, channel, message_id, size, mime, created_ms)
                 VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)",
                params![
                    role,
                    sha256,
                    channel,
                    message.id,
                    mime.unwrap_or("application/octet-stream"),
                    now_ms()
                ],
            )?;
        }
        Ok(())
    }

    fn active_targets(&self, domain: &str) -> Result<Vec<DeviceRecord>> {
        let own_id = self.device_id()?;
        let policy = self.policy_state()?;
        let mut targets = Vec::new();
        for (record, _) in self.device_records()? {
            if record.status != DeviceStatus::Active
                || record.device_id == own_id
                || record.inbox_channel.trim().is_empty()
            {
                continue;
            }
            if !Self::device_trusted(&policy, &record) {
                continue;
            }
            if !crate::domains::capabilities_cover_domain(&record.capabilities, domain) {
                continue;
            }
            let marker = inbox_marker(&record.device_id);
            let about = self.transport.get_channel_about(&record.inbox_channel)?;
            let Some(about) = about.as_deref() else {
                continue;
            };
            if about != marker {
                continue;
            }
            targets.push(record);
        }
        Ok(targets)
    }

    fn catch_up(&mut self, now_ms: i64) -> Result<(usize, usize)> {
        let enabled = self.enabled_domains()?;
        self.catch_up_with_enabled(now_ms, &enabled)
    }

    fn catch_up_with_enabled(
        &mut self,
        now_ms: i64,
        enabled: &BTreeSet<String>,
    ) -> Result<(usize, usize)> {
        let mut total_created = 0usize;
        let mut total_applied = 0usize;
        for _ in 0..100 {
            let created = self.reconcile_with_enabled(now_ms, enabled)?;
            let applied = self.process_tasks(now_ms)?;
            total_created += created;
            total_applied += applied;
            if created == 0 && applied == 0 {
                break;
            }
        }
        Ok((total_created, total_applied))
    }

    fn send_task_batch(&mut self, batch: &TaskBatch) -> Result<MessageId> {
        let channel = self.task_store_channel()?;
        let json = serde_json::to_string(batch)?;
        let raw_hash = crate::auth::sha256_hex(json.as_bytes());
        let message_id = if json.len() <= 3800 {
            self.transport
                .send_text(&channel, &format!("{TASK_PREFIX}{json}"))
        } else {
            self.transport.send_file(
                &channel,
                &format!("batch-{}.json", batch.batch_id),
                &task_file_caption(&batch.domain, &batch.batch_id),
                json.into_bytes(),
            )
        }?;
        if let Some(key) = self.auth_key.clone() {
            let value = crate::auth::task_attestation_value(
                &channel,
                message_id,
                &raw_hash,
                &batch.batch_id,
                &batch.from,
                &batch.domain,
                batch.tasks.len(),
                now_ms(),
            );
            let signed = key.sign_value("task_attestation", &value)?;
            let text = encode_prefixed(ATTESTATION_PREFIX, &signed)?;
            self.transport.send_text(&channel, &text)?;
        }
        Ok(message_id)
    }

    fn find_batch_message(&self, batch_id: &str) -> Result<Option<MessageId>> {
        let Some(channel) = get_setting(&self.conn, KEY_TASK_CHANNEL)? else {
            return Ok(None);
        };
        let cursors: BTreeMap<String, MessageId> = self
            .domains
            .keys()
            .map(|domain| {
                Ok((
                    domain.clone(),
                    get_cursor(&self.conn, domain)?.unwrap_or(0),
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let batches = read_task_batches(
            &self.transport,
            &channel,
            None,
            Some(&cursors),
        )?;
        Ok(batches
            .into_iter()
            .find(|(_, batch)| batch.batch_id == batch_id)
            .map(|(message_id, _)| message_id))
    }

    fn read_batch(&self, src: &MessageRef) -> Result<(TaskBatch, String)> {
        let message = self
            .transport
            .get_message(&src.channel, src.message_id)?
            .ok_or_else(|| SyncError::NotFound(format!("task batch {}", src.message_id)))?;
        parse_task_message_with_hash(&message)
            .ok_or_else(|| SyncError::protocol("source message is not a task batch"))
    }

    fn bootstrap_from_manifest(
        &mut self,
        manifest: &Manifest,
        now_ms: i64,
        only_missing: bool,
        allow_overwrite: bool,
    ) -> Result<Vec<String>> {
        struct Downloaded {
            domain: String,
            basis_msg_id: MessageId,
            state: serde_json::Value,
            revs: BTreeMap<String, u64>,
        }
        let mut downloaded = Vec::new();
        for (domain, entry) in &manifest.domains {
            if only_missing && get_cursor(&self.conn, domain)?.is_some() {
                continue;
            }
            // 部分域设备可以跳过自己未注册的域；发布 manifest 时另有保护，
            // 不允许它覆盖已有完整 manifest。
            let Some(adapter) = self.domains.get(domain) else {
                continue;
            };
            if !allow_overwrite {
                if domain_has_local_state(&self.conn, domain)? {
                    return Err(SyncError::invalid_state(format!(
                        "domain {domain} has local state but no cursor; refusing automatic bootstrap"
                    )));
                }
                if load_outbox(&self.conn)?.iter().any(|entry| {
                    entry.status != "sent" && entry.batch.domain == *domain
                }) {
                    return Err(SyncError::invalid_state(format!(
                        "domain {domain} has unsent outbox; refusing automatic bootstrap"
                    )));
                }
            }
            if entry.schema != adapter.schema_version() {
                return Err(SyncError::protocol(format!(
                    "snapshot schema {} for {domain} does not match adapter schema {}",
                    entry.schema,
                    adapter.schema_version()
                )));
            }
            if entry.snapshot.chunks as usize != entry.snapshot.message_ids.len() {
                return Err(SyncError::protocol(format!(
                    "snapshot chunk count mismatch for {domain}"
                )));
            }
            if entry.snapshot.chunks as usize > MAX_SNAPSHOT_CHUNKS
                || entry.snapshot.size > MAX_SNAPSHOT_COMPRESSED_BYTES as u64
            {
                return Err(SyncError::protocol(format!(
                    "snapshot limits exceeded for {domain}"
                )));
            }
            let mut compressed = Vec::new();
            for message_id in &entry.snapshot.message_ids {
                let message = self
                    .transport
                    .get_message(&entry.snapshot.channel, *message_id)?
                    .ok_or_else(|| SyncError::NotFound(format!("snapshot message {message_id}")))?;
                let chunk = message
                    .content
                    .file_data()
                    .ok_or_else(|| SyncError::protocol("snapshot message is not a file"))?;
                if compressed
                    .len()
                    .checked_add(chunk.len())
                    .map(|len| len > MAX_SNAPSHOT_COMPRESSED_BYTES)
                    .unwrap_or(true)
                {
                    return Err(SyncError::protocol(format!(
                        "snapshot compressed size limit exceeded for {domain}"
                    )));
                }
                compressed.extend_from_slice(chunk);
            }
            if compressed.len() as u64 != entry.snapshot.size {
                return Err(SyncError::protocol(format!(
                    "snapshot size mismatch for {domain}"
                )));
            }
            if sha256_hex(&compressed) != entry.snapshot.sha256 {
                return Err(SyncError::protocol(format!(
                    "snapshot hash mismatch for {domain}"
                )));
            }
            let raw = match entry.snapshot.compression.as_str() {
                "deflate" => deflate_decompress(&compressed)?,
                "none" => compressed,
                other => {
                    return Err(SyncError::protocol(format!(
                        "unsupported snapshot compression {other}"
                    )))
                }
            };
            let payload: SnapshotPayload = serde_json::from_slice(&raw)?;
            if payload.proto != PROTO
                || payload.domain != *domain
                || payload.schema != adapter.schema_version()
            {
                return Err(SyncError::protocol(format!(
                    "snapshot payload does not match manifest for {domain}"
                )));
            }
            let state = payload.state.as_object().ok_or_else(|| {
                SyncError::protocol(format!("snapshot state for {domain} is not an object"))
            })?;
            let entities = state
                .get("entities")
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| {
                    SyncError::protocol(format!(
                        "snapshot state for {domain} has no entities array"
                    ))
                })?;
            // Older/mock adapters may omit tombstones; missing tombstones means
            // empty, while a missing entities array is still rejected (it would
            // otherwise erase a whole domain).
            let empty_tombstones: Vec<serde_json::Value> = Vec::new();
            let tombstones = state
                .get("tombstones")
                .and_then(serde_json::Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(empty_tombstones.as_slice());
            let mut keys = BTreeSet::new();
            for entity in entities {
                let key = entity
                    .get("key")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        SyncError::protocol(format!("snapshot entity in {domain} has no key"))
                    })?;
                if !keys.insert(key.to_string()) {
                    return Err(SyncError::protocol(format!(
                        "snapshot entity {key} duplicated in {domain}"
                    )));
                }
            }
            for tombstone in tombstones {
                let key = tombstone
                    .get("key")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        SyncError::protocol(format!("snapshot tombstone in {domain} has no key"))
                    })?;
                if !keys.insert(key.to_string()) {
                    return Err(SyncError::protocol(format!(
                        "snapshot key {key} appears in both entities/tombstones for {domain}"
                    )));
                }
            }
            downloaded.push(Downloaded {
                domain: domain.clone(),
                basis_msg_id: entry.basis_msg_id,
                state: payload.state,
                revs: payload.revs,
            });
        }

        let tx = self.conn.transaction()?;
        let mut imported_domains = Vec::new();
        for item in downloaded {
            let adapter = self
                .domains
                .get(&item.domain)
                .ok_or_else(|| SyncError::protocol(format!("missing adapter {}", item.domain)))?;
            adapter.import(&tx, &item.state)?;
            clear_entity_revs(&tx, &item.domain)?;
            tx.execute(
                "DELETE FROM applied WHERE domain = ?1",
                params![item.domain],
            )?;
            for (key, rev) in &item.revs {
                set_entity_rev(&tx, &item.domain, key, *rev)?;
            }
            set_cursor(&tx, &item.domain, item.basis_msg_id)?;
            imported_domains.push(item.domain);
        }
        tx.commit()?;
        for domain in &imported_domains {
            let _ = self.emit_event(
                EventKind::SnapshotImported,
                Some(domain),
                None,
                None,
                None,
                Some(format!("gen={}", manifest.gen)),
                now_ms,
            );
        }
        Ok(imported_domains)
    }

    fn mark_task_failure(
        &mut self,
        task_id: &str,
        error: SyncError,
        now_ms: i64,
        _outbound: bool,
    ) -> Result<()> {
        let Some(mut task) = load_task(&self.conn, task_id)? else {
            return Ok(());
        };
        task.attempts += 1;
        task.updated_ms = now_ms;
        task.error_code = Some(error_kind(&error).to_string());
        task.error_message = Some(error.to_string());
        let status = match &error {
            SyncError::Conflict(_) => TaskStatus::Conflict,
            other if other.is_retriable() => TaskStatus::Retrying,
            _ => TaskStatus::Failed,
        };
        task.status = if status == TaskStatus::Retrying && task.attempts >= MAX_TASK_ATTEMPTS {
            TaskStatus::Failed
        } else {
            status
        };
        if task.status == TaskStatus::Retrying {
            task.next_retry_at = Some(
                now_ms
                    + flood_wait_ms(&error).unwrap_or_else(|| retry_delay(task.attempts)),
            );
        } else {
            task.next_retry_at = None;
        }
        save_task(&self.conn, &task)?;
        Ok(())
    }
}

fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        PRAGMA foreign_keys = ON;
        CREATE TABLE IF NOT EXISTS settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS outbox (
            batch_id TEXT PRIMARY KEY,
            data TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS local_tasks (
            task_id TEXT PRIMARY KEY,
            data TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS applied (
            op_id TEXT PRIMARY KEY,
            batch_id TEXT NOT NULL,
            domain TEXT NOT NULL DEFAULT '',
            applied_ms INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS cursors (
            domain TEXT PRIMARY KEY,
            last_msg_id INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS entity_revs (
            domain TEXT NOT NULL,
            key TEXT NOT NULL,
            rev INTEGER NOT NULL,
            PRIMARY KEY (domain, key)
        );
        CREATE TABLE IF NOT EXISTS inbox_notices (
            batch_id TEXT PRIMARY KEY,
            notice_id TEXT NOT NULL,
            channel TEXT NOT NULL,
            message_id INTEGER NOT NULL,
            received_ms INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL,
            domain TEXT,
            task_id TEXT,
            batch_id TEXT,
            message_id INTEGER,
            detail TEXT,
            created_ms INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS domain_entities (
            domain TEXT NOT NULL,
            key TEXT NOT NULL,
            kind TEXT NOT NULL,
            data TEXT NOT NULL,
            PRIMARY KEY (domain, key)
        );
        CREATE TABLE IF NOT EXISTS domain_tombstones (
            domain TEXT NOT NULL,
            key TEXT NOT NULL,
            kind TEXT NOT NULL,
            PRIMARY KEY (domain, key)
        );
        CREATE TABLE IF NOT EXISTS resources (
            role TEXT NOT NULL,
            sha256 TEXT NOT NULL,
            channel TEXT NOT NULL,
            message_id INTEGER NOT NULL,
            size INTEGER NOT NULL,
            mime TEXT NOT NULL,
            created_ms INTEGER NOT NULL,
            PRIMARY KEY (role, sha256)
        );
        ",
    )?;
    let has_applied_domain = {
        let mut statement = conn.prepare("PRAGMA table_info(applied)")?;
        let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
        let mut found = false;
        for column in columns {
            if column? == "domain" {
                found = true;
                break;
            }
        }
        found
    };
    if !has_applied_domain {
        conn.execute(
            "ALTER TABLE applied ADD COLUMN domain TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    Ok(())
}

fn get_setting(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()?)
}

fn set_setting(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// 记录某个 gated 域已经出现在已发布 manifest 中的设置键。
///
/// 一旦发布过，该域必须继续保留在后续 manifest 中（不能静默丢域），即使设备
/// 能力/策略暂时无法重新计算；`enabled_domains` 用这个设置保持启用。
fn gated_domain_published_key(domain: &str) -> String {
    format!("domain.{domain}.published")
}

fn get_cursor(conn: &Connection, domain: &str) -> Result<Option<MessageId>> {
    Ok(conn
        .query_row(
            "SELECT last_msg_id FROM cursors WHERE domain = ?1",
            params![domain],
            |row| row.get(0),
        )
        .optional()?)
}

fn set_cursor(conn: &Connection, domain: &str, message_id: MessageId) -> Result<()> {
    conn.execute(
        "INSERT INTO cursors (domain, last_msg_id) VALUES (?1, ?2)
         ON CONFLICT(domain) DO UPDATE SET last_msg_id = excluded.last_msg_id",
        params![domain, message_id],
    )?;
    Ok(())
}

fn get_entity_rev(conn: &Connection, domain: &str, key: &str) -> Result<u64> {
    let value: Option<i64> = conn
        .query_row(
            "SELECT rev FROM entity_revs WHERE domain = ?1 AND key = ?2",
            params![domain, key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.unwrap_or(0).max(0) as u64)
}

fn set_entity_rev(conn: &Connection, domain: &str, key: &str, rev: u64) -> Result<()> {
    conn.execute(
        "INSERT INTO entity_revs (domain, key, rev) VALUES (?1, ?2, ?3)
         ON CONFLICT(domain, key) DO UPDATE SET rev = excluded.rev",
        params![domain, key, rev as i64],
    )?;
    Ok(())
}

fn clear_entity_revs(conn: &Connection, domain: &str) -> Result<()> {
    conn.execute("DELETE FROM entity_revs WHERE domain = ?1", params![domain])?;
    Ok(())
}

fn load_domain_revs(conn: &Connection, domain: &str) -> Result<BTreeMap<String, u64>> {
    let mut statement =
        conn.prepare("SELECT key, rev FROM entity_revs WHERE domain = ?1 ORDER BY key")?;
    let rows = statement.query_map(params![domain], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut revs = BTreeMap::new();
    for row in rows {
        let (key, rev) = row?;
        revs.insert(key, rev.max(0) as u64);
    }
    Ok(revs)
}

fn applied_exists(conn: &Connection, op_id: &str) -> Result<bool> {
    let value: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM applied WHERE op_id = ?1",
            params![op_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.is_some())
}

fn insert_applied(
    conn: &Connection,
    op_id: &str,
    batch_id: &str,
    domain: &str,
    now_ms: i64,
) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO applied (op_id, batch_id, domain, applied_ms) VALUES (?1, ?2, ?3, ?4)",
        params![op_id, batch_id, domain, now_ms],
    )?;
    Ok(())
}

fn save_task(conn: &Connection, task: &LocalTask) -> Result<()> {
    let data = serde_json::to_string(task)?;
    conn.execute(
        "INSERT INTO local_tasks (task_id, data) VALUES (?1, ?2)
         ON CONFLICT(task_id) DO UPDATE SET data = excluded.data",
        params![task.task_id, data],
    )?;
    Ok(())
}

fn load_tasks(conn: &Connection) -> Result<Vec<LocalTask>> {
    let mut statement = conn.prepare("SELECT data FROM local_tasks ORDER BY task_id")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut tasks = Vec::new();
    for row in rows {
        let data = row?;
        tasks.push(serde_json::from_str::<LocalTask>(&data)?);
    }
    Ok(tasks)
}

fn load_task(conn: &Connection, task_id: &str) -> Result<Option<LocalTask>> {
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM local_tasks WHERE task_id = ?1",
            params![task_id],
            |row| row.get(0),
        )
        .optional()?;
    match data {
        Some(data) => Ok(Some(serde_json::from_str(&data)?)),
        None => Ok(None),
    }
}

fn save_outbox(conn: &Connection, entry: &OutboxEntry) -> Result<()> {
    let data = serde_json::to_string(entry)?;
    conn.execute(
        "INSERT INTO outbox (batch_id, data) VALUES (?1, ?2)
         ON CONFLICT(batch_id) DO UPDATE SET data = excluded.data",
        params![entry.batch_id, data],
    )?;
    Ok(())
}

fn load_outbox(conn: &Connection) -> Result<Vec<OutboxEntry>> {
    // rowid preserves local enqueue order; batch_id is a random UUID and must
    // not be used for ordering (two local changes to one entity could be
    // sent in the wrong rev order otherwise).
    let mut statement = conn.prepare("SELECT data FROM outbox ORDER BY rowid")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut entries = Vec::new();
    for row in rows {
        let data = row?;
        entries.push(serde_json::from_str::<OutboxEntry>(&data)?);
    }
    Ok(entries)
}

fn load_outbox_entry(conn: &Connection, batch_id: &str) -> Result<Option<OutboxEntry>> {
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM outbox WHERE batch_id = ?1",
            params![batch_id],
            |row| row.get(0),
        )
        .optional()?;
    match data {
        Some(data) => Ok(Some(serde_json::from_str(&data)?)),
        None => Ok(None),
    }
}

fn insert_notice(
    conn: &Connection,
    batch_id: &str,
    notice_id: &str,
    channel: &str,
    message_id: MessageId,
    received_ms: i64,
) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO inbox_notices
         (batch_id, notice_id, channel, message_id, received_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![batch_id, notice_id, channel, message_id, received_ms],
    )?;
    Ok(())
}

fn notice_location(conn: &Connection, batch_id: &str) -> Result<Option<(String, MessageId)>> {
    Ok(conn
        .query_row(
            "SELECT channel, message_id FROM inbox_notices WHERE batch_id = ?1",
            params![batch_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, MessageId>(1)?)),
        )
        .optional()?)
}

fn load_notices(conn: &Connection) -> Result<Vec<(String, String, String, MessageId, i64)>> {
    let mut statement = conn.prepare(
        "SELECT batch_id, notice_id, channel, message_id, received_ms
         FROM inbox_notices ORDER BY batch_id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, MessageId>(3)?,
            row.get::<_, i64>(4)?,
        ))
    })?;
    let mut notices = Vec::new();
    for row in rows {
        notices.push(row?);
    }
    Ok(notices)
}

fn delete_notice(conn: &Connection, batch_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM inbox_notices WHERE batch_id = ?1",
        params![batch_id],
    )?;
    Ok(())
}

fn load_events(conn: &Connection, after_id: i64, limit: usize) -> Result<Vec<SyncEvent>> {
    let limit = if limit == 0 { i64::MAX } else { limit as i64 };
    let mut statement = conn.prepare(
        "SELECT id, kind, domain, task_id, batch_id, message_id, detail, created_ms
         FROM events WHERE id > ?1 ORDER BY id LIMIT ?2",
    )?;
    let rows = statement.query_map(params![after_id, limit], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<MessageId>>(5)?,
            row.get::<_, Option<String>>(6)?,
            row.get::<_, i64>(7)?,
        ))
    })?;
    let mut events = Vec::new();
    for row in rows {
        let (id, kind, domain, task_id, batch_id, message_id, detail, created_ms) = row?;
        let kind = serde_json::from_value::<EventKind>(serde_json::Value::String(kind))?;
        events.push(SyncEvent {
            id,
            kind,
            domain,
            task_id,
            batch_id,
            message_id,
            detail,
            created_ms,
        });
    }
    Ok(events)
}

fn all_ops_applied(conn: &Connection, batch: &TaskBatch) -> Result<bool> {
    for task in &batch.tasks {
        if !applied_exists(conn, &task.op_id)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn domain_has_local_state(conn: &Connection, domain: &str) -> Result<bool> {
    let entities: i64 = conn.query_row(
        "SELECT COUNT(*) FROM domain_entities WHERE domain = ?1",
        params![domain],
        |row| row.get(0),
    )?;
    if entities > 0 {
        return Ok(true);
    }
    let tombstones: i64 = conn.query_row(
        "SELECT COUNT(*) FROM domain_tombstones WHERE domain = ?1",
        params![domain],
        |row| row.get(0),
    )?;
    if tombstones > 0 {
        return Ok(true);
    }
    let revs: i64 = conn.query_row(
        "SELECT COUNT(*) FROM entity_revs WHERE domain = ?1",
        params![domain],
        |row| row.get(0),
    )?;
    Ok(revs > 0)
}

fn task_src_msg_id(task: &LocalTask) -> Option<MessageId> {
    task.src.as_ref().map(|src| src.message_id)
}

fn retry_delay(attempts: u32) -> i64 {
    let exponent = attempts.saturating_sub(1).min(6);
    1_000 * (1i64 << exponent)
}

fn flood_wait_ms(error: &SyncError) -> Option<i64> {
    let text = error.to_string();
    if !text.contains("FLOOD_WAIT") {
        return None;
    }
    let marker = "value: ";
    let seconds = text
        .find(marker)
        .and_then(|index| {
            let rest = &text[index + marker.len()..];
            let digits: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
            digits.parse::<i64>().ok()
        })
        .unwrap_or(60)
        .max(1);
    Some(seconds * 1000)
}

fn error_kind(error: &SyncError) -> &'static str {
    match error {
        SyncError::Protocol(_) => "protocol",
        SyncError::Storage(_) => "storage",
        SyncError::Transport(_) => "transport",
        SyncError::NotFound(_) => "not_found",
        SyncError::Conflict(_) => "conflict",
        SyncError::InvalidState(_) => "invalid_state",
        SyncError::Io(_) => "io",
    }
}

fn parse_prefixed<T: DeserializeOwned>(prefix: &str, text: &str) -> Option<T> {
    text.strip_prefix(prefix)
        .and_then(|rest| serde_json::from_str(rest).ok())
}

fn parse_task_message(message: &Message) -> Option<TaskBatch> {
    parse_task_message_with_hash(message).map(|(batch, _)| batch)
}

fn task_message_body(message: &Message) -> Option<&[u8]> {
    match &message.content {
        MessageContent::Text(text) => text
            .strip_prefix(TASK_PREFIX)
            .map(str::as_bytes),
        MessageContent::File { caption, data, .. } => {
            if caption.starts_with(TASK_PREFIX) {
                Some(data.as_slice())
            } else {
                None
            }
        }
    }
}

fn parse_task_message_with_hash(message: &Message) -> Option<(TaskBatch, String)> {
    let body = task_message_body(message)?;
    let batch = serde_json::from_slice::<TaskBatch>(body).ok()?;
    Some((batch, crate::auth::sha256_hex(body)))
}

fn read_task_batches<T: Transport>(
    transport: &T,
    channel: &ChannelId,
    after: Option<MessageId>,
    domain_cursors: Option<&BTreeMap<String, MessageId>>,
) -> Result<Vec<(MessageId, TaskBatch)>> {
    Ok(read_task_channel(transport, channel, after, domain_cursors)?.0)
}

fn read_task_channel<T: Transport>(
    transport: &T,
    channel: &ChannelId,
    after: Option<MessageId>,
    domain_cursors: Option<&BTreeMap<String, MessageId>>,
) -> Result<(
    Vec<(MessageId, TaskBatch)>,
    BTreeMap<MessageId, crate::auth::TaskAttestation>,
)> {
    let messages = match domain_cursors {
        Some(cursors) => transport.get_messages_for_domains(channel, after, 0, cursors)?,
        None => transport.get_messages(channel, after, 0)?,
    };
    let mut messages = messages;
    messages.sort_by_key(|message| message.id);
    let mut batches = Vec::new();
    let mut attestations = BTreeMap::new();
    for message in messages {
        if let Some(text) = message.content.text() {
            if let Some(attestation) =
                parse_prefixed::<crate::auth::TaskAttestation>(ATTESTATION_PREFIX, text)
            {
                attestations.insert(attestation.target_message_id, attestation);
            }
        }
        if let Some(batch) = parse_task_message(&message) {
            batches.push((message.id, batch));
        }
    }
    batches.sort_by_key(|(message_id, _)| *message_id);
    Ok((batches, attestations))
}

fn parse_device_records<T: Transport>(
    transport: &T,
    channel: &ChannelId,
) -> Result<Vec<(DeviceRecord, MessageId)>> {
    let messages = transport.get_messages_meta(channel, None, 0)?;
    let now = now_ms();
    let mut best: BTreeMap<String, (DeviceRecord, MessageId)> = BTreeMap::new();
    for message in messages {
        let Some(text) = message.content.text() else {
            continue;
        };
        let Some(record) = parse_prefixed::<DeviceRecord>(DEVICE_PREFIX, text) else {
            continue;
        };
        if record.validate().is_err() {
            continue;
        }
        if record.auth.is_some() {
            let value = match serde_json::to_value(&record) {
                Ok(value) => value,
                Err(_) => continue,
            };
            if crate::auth::verify_object("device_record", &value).is_err() {
                continue;
            }
        }
        if record.last_seen_ms > now.saturating_add(5 * 60 * 1000) {
            // 明显的伪造未来心跳不能永久压过真实设备记录。
            continue;
        }
        let replace = match best.get(&record.device_id) {
            Some((existing, existing_msg)) => {
                (record.last_seen_ms, message.id) >= (existing.last_seen_ms, *existing_msg)
            }
            None => true,
        };
        if replace {
            best.insert(record.device_id.clone(), (record, message.id));
        }
    }
    Ok(best.into_values().collect())
}

fn deflate_compress(data: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data)?;
    encoder.finish().map_err(SyncError::from)
}

fn deflate_decompress(data: &[u8]) -> Result<Vec<u8>> {
    let decoder = DeflateDecoder::new(data);
    let mut output = Vec::new();
    let mut limited = decoder.take((MAX_SNAPSHOT_RAW_BYTES as u64) + 1);
    limited.read_to_end(&mut output)?;
    if output.len() > MAX_SNAPSHOT_RAW_BYTES {
        return Err(SyncError::protocol(
            "snapshot decompressed size limit exceeded",
        ));
    }
    Ok(output)
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        output.push_str(&format!("{byte:02x}"));
    }
    output
}
