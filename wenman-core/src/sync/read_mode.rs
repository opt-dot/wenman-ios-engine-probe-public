//! 阶段 14B：切读开关 + 旧设备门禁 + 永久 freeze。
//!
//! ## 三件事
//!
//! 1. `sync.read`：读路径选择，`v3`（默认）/ `v4`。v4 必须同时满足
//!    freeze=1、无旧设备、已导出 v3 快照、v4 覆盖 v3 已同步视频；
//!    命令层还要求 `confirm=true` 的用户二次确认。
//! 2. `sync.proto`：本机协议版本 = 4。任何一台 `proto < 4` 就是旧设备。
//! 3. 切读准备：`prepare_v4` 本地 bootstrap + 导出 + 永久 freeze；
//!    `apply_read_switch(v4)` 只做最后一步写设置。
//!
//! ## 回滚
//!
//! `sync.read` 可以切回 `v3`（读路径回滚），但 `sync.freeze_v3_system`
//! **永久保持 1**：v3 发布（vmanifest/vstate/vprimary）不再恢复。
//!
//! ## 旧设备门禁的边界
//!
//! 真正的"连接时握手"要等设备看板（P3-B2）：现在能拿到的只有 `sync_device`
//! 表里其它设备上报过的 `proto`。`proto` 缺失/为 0 按旧设备保守处理；
//! v4 模式下 `ensure_write_allowed` 会直接拒绝启动/写，避免旧设备制造
//! 无法合并的 v3 快照。

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::store;
use crate::sync::bootstrap;

/// 读路径设置键。
pub const READ_MODE_SETTING: &str = "sync.read";
/// 本机协议版本设置键。
pub const PROTO_SETTING: &str = "sync.proto";
/// 本机（这个 build）的协议版本。
pub const CURRENT_PROTO: i64 = 4;
/// 能读 v4 的最低设备协议版本。
pub const MIN_READER_PROTO: i64 = 4;
/// 回滚导出是否做过的标记（`sync_export_v3` 成功后写）。
pub const EXPORT_DONE_SETTING: &str = "sync.export_v3.last_at";

/// 读路径。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReadMode {
    V3,
    V4,
}

impl ReadMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::V3 => "v3",
            Self::V4 => "v4",
        }
    }

    /// 只认 `v3` / `v4`（大小写、空白都容忍）；其它值报错，**不猜**。
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "v3" | "3" => Ok(Self::V3),
            "v4" | "4" => Ok(Self::V4),
            other => Err(format!(
                "sync.read 只能是 v3 / v4，收到 {other:?}（不猜，请写清楚）"
            )),
        }
    }
}

impl Default for ReadMode {
    fn default() -> Self {
        Self::V3
    }
}

/// 读设置里的原始值 + 解释后的模式。
///
/// 值坏掉（比如手改成 `both`）时**按 v3 处理并带一句话**，不让 App 打不开；
/// 但 `plan_read_switch` 会把它列成阻塞项，用户改好之前不能切 v4。
pub fn read_mode(conn: &Connection) -> (ReadMode, Option<String>) {
    let raw = store::get_setting(conn, READ_MODE_SETTING)
        .ok()
        .flatten()
        .unwrap_or_default();
    // 没设置过 = "还没选过"，默认 v3，**不算坏值**（不给 warning）
    if raw.trim().is_empty() {
        return (ReadMode::V3, None);
    }
    match ReadMode::parse(&raw) {
        Ok(mode) => (mode, None),
        Err(error) => (
            ReadMode::V3,
            Some(format!("{error}；已按 v3 继续运行")),
        ),
    }
}

/// 本机协议版本（没设置过 = 0，按旧设备保守处理）。
///
/// 新库/老库都由 schema v40 迁移写入 `sync.proto=4`；只有显式删掉这个设置
/// （或旧客户端写坏）才会得到 0。门禁宁可拒绝，也不把“没报过”当新设备。
pub fn self_proto(conn: &Connection) -> i64 {
    store::get_setting(conn, PROTO_SETTING)
        .ok()
        .flatten()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(0)
}

/// 一台设备上报的协议版本。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceProto {
    pub dev: String,
    /// 0 / NULL = 没报过（按旧设备处理）
    pub proto: i64,
    pub last_seen: i64,
}

/// 切读两侧的行数（只读诊断；切读 UI 用它解释"为什么还不能切"）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ReadCounts {
    /// v3 里能播的视频（有分片、未删除）
    pub v3_live: i64,
    /// v3 里有跨设备 key（doc_id > 0）的视频
    pub v3_synced: i64,
    /// v3 里只在本机、没有 doc_id 的视频（v4 读路径会原样保留）
    pub v3_local_only: i64,
    /// v4 投影里能播的视频（未删除、有分片）
    pub v4_live: i64,
    /// v4 有、但本地 v3 没有 anchor 的视频（导出/回滚会补）
    pub v4_unmapped: i64,
    /// v3 有、v4 没有的视频（切读会丢，必须先 bootstrap/导出）
    pub v4_missing: i64,
}

/// 统计切读两侧的覆盖情况。只读，不写库。
///
/// 阶段 17A 之后 v3 读路径退役：`v3_*` 三个字段保留名字只为 UI/协议兼容，
/// 数值改成 v4 本机层的口径（书架 = 有分片的 local 行）。
pub fn counts(conn: &Connection) -> Result<ReadCounts, String> {
    let one = |sql: &str| -> Result<i64, String> {
        conn.query_row(sql, [], |row| row.get(0))
            .map_err(|error| format!("统计切读行数失败：{error}"))
    };
    let live = one(
        "SELECT COUNT(*) FROM sync_video_local l
          LEFT JOIN sync_video s ON s.key = l.key
          WHERE l.status != 'deleted' AND COALESCE(s.deleted, 0) = 0
            AND EXISTS (SELECT 1 FROM sync_video_part p WHERE p.key = l.key)",
    )?;
    let synced = one(
        "SELECT COUNT(*) FROM sync_video_local l
          WHERE l.status != 'deleted' AND l.key LIKE 'doc#%'
            AND EXISTS (SELECT 1 FROM sync_video_part p WHERE p.key = l.key)",
    )?;
    let local_only = one(
        "SELECT COUNT(*) FROM sync_video_local l
          WHERE l.status != 'deleted' AND l.key LIKE 'local#%'
            AND EXISTS (SELECT 1 FROM sync_video_part p WHERE p.key = l.key)",
    )?;
    let unmapped = crate::video_read::live_without_anchor(conn)?;
    Ok(ReadCounts {
        v3_live: live,
        v3_synced: synced,
        v3_local_only: local_only,
        v4_live: live,
        v4_unmapped: unmapped,
        v4_missing: unmapped,
    })
}

/// 其它设备的协议版本（自己不算）。`sync_device` 里没有行 = 还没有设备看板。
pub fn peer_protos(conn: &Connection, self_dev: &str) -> Result<Vec<DeviceProto>, String> {
    let mut statement = conn
        .prepare(
            "SELECT dev, COALESCE(proto, 0), COALESCE(last_seen, 0)
               FROM sync_device
              WHERE dev != ?1 AND COALESCE(retired, 0) = 0
              ORDER BY dev",
        )
        .map_err(|error| format!("读设备协议版本失败：{error}"))?;
    let rows = statement
        .query_map([self_dev], |row| {
            Ok(DeviceProto {
                dev: row.get(0)?,
                proto: row.get(1)?,
                last_seen: row.get(2)?,
            })
        })
        .map_err(|error| format!("读设备协议版本失败：{error}"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|error| format!("读设备协议版本失败：{error}"))?);
    }
    Ok(out)
}

/// 写一台设备的协议版本（本机在发布/同步成功时写自己；测试里可直接写对端）。
pub fn set_device_proto(
    conn: &Connection,
    dev: &str,
    proto: i64,
    now_ms: i64,
) -> Result<(), String> {
    if dev.trim().is_empty() {
        return Err("设备 id 为空：无法记录协议版本".to_string());
    }
    conn.execute(
        "INSERT INTO sync_device (dev, name, cls, basis, lease, proto, last_seen, retired)
         VALUES (?1, NULL, 'desktop', NULL, NULL, ?2, ?3, 0)
         ON CONFLICT(dev) DO UPDATE SET
            proto = CASE
                WHEN excluded.last_seen >= COALESCE(sync_device.last_seen, 0)
                    THEN excluded.proto
                ELSE sync_device.proto
            END,
            last_seen = MAX(COALESCE(sync_device.last_seen, 0), excluded.last_seen)",
        rusqlite::params![dev, proto, now_ms],
    )
    .map_err(|error| format!("写设备协议版本失败：{error}"))?;
    Ok(())
}

/// 旧设备门禁报告（`status` / 命令直接序列化）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtoGate {
    pub self_proto: i64,
    pub current_proto: i64,
    pub min_reader_proto: i64,
    /// 本机自己低于最低版本（缺字段也在这里）。
    pub self_legacy: bool,
    /// 本机门禁一句话（`self_legacy` 时可直接显示）。
    pub self_message: String,
    pub peers: Vec<DeviceProto>,
    /// 有几台**其它**设备低于 `min_reader_proto`（含 proto=0 的"没报过"）
    pub legacy_count: usize,
    /// 保守判定：缺字段/0 一律算旧设备
    pub legacy_devs: Vec<String>,
    pub verdict: String,
    pub message: String,
}

/// 评估旧设备门禁。
///
/// 规则（任务书 C3）：
/// - `proto >= 4` → 正常；
/// - `proto < 4` → 提示"请升级/只读"；
/// - **缺字段（NULL / 0）→ 保守按旧设备处理**，不静默当新设备。
pub fn proto_gate(conn: &Connection, self_dev: &str) -> Result<ProtoGate, String> {
    let self_proto = self_proto(conn);
    let self_legacy = self_proto < MIN_READER_PROTO;
    let self_message = if self_legacy {
        format!(
            "本机协议版本 v{self_proto} 低于 v{MIN_READER_PROTO}（旧设备）：拒绝切读 v4 / 写 v4 op / 启动同步运行时；请升级 App"
        )
    } else {
        format!("本机协议版本 v{self_proto}，可以读写 v4")
    };
    let peers = peer_protos(conn, self_dev)?;
    let mut legacy_devs = Vec::new();
    for peer in &peers {
        if peer.proto < MIN_READER_PROTO {
            legacy_devs.push(peer.dev.clone());
        }
    }
    let legacy_count = legacy_devs.len();
    let (verdict, message) = if self_legacy {
        (
            "legacy-self",
            format!(
                "本机是旧设备（proto={self_proto} < {MIN_READER_PROTO}）：本地写入门会硬拒绝，请升级"
            ),
        )
    } else if legacy_count > 0 {
        (
            "legacy-peers",
            format!(
                "有 {legacy_count} 台设备协议版本低于 v{MIN_READER_PROTO}（{}）：切读后它们只能只读，请先升级",
                legacy_devs.join(" / ")
            ),
        )
    } else {
        (
            "ok",
            format!(
                "协议版本检查通过：本机 v{self_proto}，其它 {} 台设备都不低于 v{MIN_READER_PROTO}",
                peers.len()
            ),
        )
    };
    Ok(ProtoGate {
        self_proto,
        current_proto: CURRENT_PROTO,
        min_reader_proto: MIN_READER_PROTO,
        self_legacy,
        self_message,
        peers,
        legacy_count,
        legacy_devs,
        verdict: verdict.to_string(),
        message,
    })
}

/// v4 模式下的写入门禁：只要还有 `proto<4` 的活跃设备，就拒绝本机继续写。
///
/// 真正的“踢旧设备下线”要等设备看板握手；在那之前，最安全的行为是**停写**：
/// 旧设备读不懂 v4，继续让它写只会制造无法合并的 v3 快照。
pub fn ensure_write_allowed(conn: &Connection, self_dev: &str) -> Result<(), String> {
    // 阶段 14D：本机 proto<4（含缺失）连同步运行时都不允许启动；这是本机
    // 写入门，不依赖对端是否可见（网络层握手/踢下线仍不做）。
    let gate = proto_gate(conn, self_dev)?;
    if gate.self_legacy {
        return Err(format!(
            "同步写入被拒绝：本机 proto={} < {}（旧设备），请先升级 App",
            gate.self_proto, MIN_READER_PROTO
        ));
    }
    if read_mode(conn).0 != ReadMode::V4 {
        return Ok(());
    }
    if gate.legacy_count > 0 {
        return Err(format!(
            "v4 写入被拒绝：还有 {} 台 proto<4 的旧设备（{}）；先升级/下线它们再同步",
            gate.legacy_count,
            gate.legacy_devs.join(" / ")
        ));
    }
    Ok(())
}

/// v4 本地写点（add/part/title/cover/view+/play/del）的前置：本机 proto>=4。
///
/// 与 [`ensure_write_allowed`] 的区别：这里不看对端，也不看 `sync.read` ——
/// 只要这个写点要更新 v4 投影，本机就必须是 v4 客户端。
pub fn ensure_v4_writer_allowed(conn: &Connection) -> Result<(), String> {
    let proto = self_proto(conn);
    if proto < MIN_READER_PROTO {
        return Err(format!(
            "拒绝写 v4：本机 proto={proto} < {MIN_READER_PROTO}（旧设备），请先升级 App；本机仍可只读"
        ));
    }
    Ok(())
}

/// 切读计划：目标、阻塞项、是否允许执行。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadSwitchPlan {
    pub current: String,
    pub target: String,
    /// 每条都是人话；空 = 没有阻塞
    pub blockers: Vec<String>,
    /// 能否真正执行（所有前置都满足；命令层还要用户二次确认）
    pub executable: bool,
    /// 兼容 14A 字段：阶段闸门已拆除，恒为 false
    pub stage_gate: bool,
    /// 已满足的前置条件（报告里贴）
    pub satisfied: Vec<String>,
    pub proto: ProtoGate,
    /// v3/v4 两侧行数（解释数据覆盖）
    pub counts: ReadCounts,
}

/// 13A/13B 的 `freeze_v3_system` 设置键（与 `sync_shadow.rs` 同一个字符串）。
///
/// core 不认识 tauri 的 `sync_shadow` 模块，所以这里复制常量名并**在测试里**
/// 断言两边一致（`sync_shadow` 那边有一条单测会 pin 住这个字符串）。
pub const FREEZE_V3_SYSTEM_SETTING: &str = "sync.freeze_v3_system";

/// v3 系统写点是否已冻结。
pub fn freeze_enabled(conn: &Connection) -> bool {
    store::get_setting(conn, FREEZE_V3_SYSTEM_SETTING)
        .ok()
        .flatten()
        .map(|value| value.trim() == "1")
        .unwrap_or(false)
}

/// 最近一次成功的 `sync_export_v3` 时刻（0 = 没做过）。
pub fn last_export_at(conn: &Connection) -> i64 {
    store::get_setting(conn, EXPORT_DONE_SETTING)
        .ok()
        .flatten()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .unwrap_or(0)
}

/// 生成切读计划（**只读**，不写任何东西）。
pub fn plan_read_switch(
    conn: &Connection,
    self_dev: &str,
    target: ReadMode,
) -> Result<ReadSwitchPlan, String> {
    let (current, warning) = read_mode(conn);
    let proto = proto_gate(conn, self_dev)?;
    let counts = counts(conn)?;
    let mut blockers = Vec::new();
    let mut satisfied = Vec::new();

    if let Some(warning) = warning {
        blockers.push(format!("sync.read 的值不合法：{warning}"));
    }
    if target == ReadMode::V4 {
        // ⓪ 本机协议版本：旧设备/缺字段一律拒绝切读（14D 硬门禁）
        if proto.self_legacy {
            blockers.push(proto.self_message.clone());
        } else {
            satisfied.push(format!("本机协议版本 v{}（>=4）", proto.self_proto));
        }
        // ① v3 系统写已冻结（沿用 15E 的标记；本轮之后不再解冻）
        if freeze_enabled(conn) {
            satisfied.push("v3 系统写已冻结（sync.freeze_v3_system=1）".to_string());
        } else {
            blockers.push(
                "sync.freeze_v3_system=0：v3 写点必须先冻结（本轮由 schema v43 迁移置位）"
                    .to_string(),
            );
        }
        // ② 旧设备门禁（v4 协议 < 4 的设备不参与同步）
        if proto.legacy_count == 0 {
            satisfied.push("没有 proto<4 的旧设备".to_string());
        } else {
            blockers.push(format!(
                "还有 {} 台旧设备（{}）：升级后再切",
                proto.legacy_count,
                proto.legacy_devs.join(" / ")
            ));
        }
        // ③ v4 原生就绪：每条 live 都有本机行（v43 迁移保证）
        if counts.v4_missing > 0 {
            blockers.push(format!(
                "v4 live 里有 {} 条没有本机锚点：先跑 v43 迁移（sync_video_local）",
                counts.v4_missing
            ));
        } else {
            satisfied.push(format!(
                "v4 原生覆盖（v4 live={} / 本机行={} / 无锚点=0）",
                counts.v4_live, counts.v3_live
            ));
        }
        if counts.v4_live == 0 && counts.v3_synced > 0 {
            blockers.push("v4 投影是空的：先导入/迁移再切".to_string());
        }
    }

    let executable = blockers.is_empty();
    Ok(ReadSwitchPlan {
        current: current.as_str().to_string(),
        target: target.as_str().to_string(),
        blockers,
        executable,
        stage_gate: false,
        satisfied,
        proto,
        counts,
    })
}

/// 写 `sync.read`。
///
/// - `v4`：所有前置检查必须通过（freeze / 无旧设备 / 已导出 / v4 覆盖）；
/// - `v3`：回滚读路径永远允许；**freeze 不回退**，v3 发布仍然停着。
///
/// 用户二次确认在命令层（`sync_set_read(confirm=true)`），这里只做硬条件。
pub fn apply_read_switch(
    conn: &Connection,
    self_dev: &str,
    target: ReadMode,
) -> Result<ReadSwitchPlan, String> {
    let plan = plan_read_switch(conn, self_dev, target)?;
    if target == ReadMode::V4 && !plan.executable {
        return Err(format!(
            "不切读：还有 {} 项前置没满足\n阻塞项：{}",
            plan.blockers.len(),
            plan.blockers.join("；")
        ));
    }
    store::set_setting(conn, READ_MODE_SETTING, target.as_str())
        .map_err(|error| format!("写 sync.read 失败：{error}"))?;
    Ok(plan)
}

/// “准备 v4”的结果（本地 bootstrap + 导出 + freeze，不切读）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareV4Report {
    pub freeze_v3_system: bool,
    pub exported: bool,
    pub export_path: String,
    pub export_bytes: usize,
    pub export_sha256: Option<String>,
    pub imported: i64,
    pub imported_parts: i64,
    /// 把 v4 快照回写到 v3（清掉 v4 已删除的 stale v3 行、给 v4-only 补 anchor）
    pub reconciled_videos: usize,
    pub reconciled_parts: usize,
    pub reconciled_deleted: usize,
    pub counts_before: ReadCounts,
    pub counts_after: ReadCounts,
    pub message: String,
}

/// 切读前的本地准备（**不联网、不切读**）。
///
/// 17A 之后 v4 是原生读路径，v3 快照导出已经退役（回滚靠 15E APK + v42 快照）。
/// 这里只做三件事：
/// 1. 确认 v4 live 每条都有本机行（v43 迁移保证，缺了拒绝继续）；
/// 2. 幂等跑一次 v4 本地 bootstrap（不写 v3）；
/// 3. 把 `sync.freeze_v3_system` 永久置 1。
pub fn prepare_v4(
    conn: &Connection,
    self_dev: &str,
    partition: &str,
    export_path: &Path,
    now_ms: i64,
) -> Result<PrepareV4Report, String> {
    let before = counts(conn)?;
    if before.v4_missing > 0 {
        return Err(format!(
            "v4 live 有 {} 条没有本机锚点：先跑 v43 迁移（sync_video_local）",
            before.v4_missing
        ));
    }
    let bootstrap = bootstrap::bootstrap_from_v3(conn, partition, self_dev, now_ms)?;
    let after = counts(conn)?;
    if after.v4_live == 0 && after.v3_synced > 0 {
        return Err("准备后 v4 仍是空的：不继续（切过去书架会空）".to_string());
    }
    store::set_setting(conn, FREEZE_V3_SYSTEM_SETTING, "1")
        .map_err(|error| format!("永久冻结 v3 系统写失败：{error}"))?;
    let _ = conn.execute(
        "INSERT INTO sync_events (event_type, entity_id, payload_json, device_id, created_at)
         VALUES ('freeze-v3-system', ?1, ?2, ?3, ?4)",
        rusqlite::params![
            partition,
            serde_json::json!({ "frozen": true, "permanent": true, "reason": "prepare-v4-native" })
                .to_string(),
            self_dev,
            now_ms
        ],
    );
    Ok(PrepareV4Report {
        freeze_v3_system: true,
        exported: false,
        export_path: export_path.display().to_string(),
        export_bytes: 0,
        export_sha256: None,
        imported: bootstrap.imported,
        imported_parts: bootstrap.parts,
        reconciled_videos: 0,
        reconciled_parts: 0,
        reconciled_deleted: 0,
        counts_before: before,
        counts_after: after,
        message: format!(
            "已准备 v4：本机行 {} 条 / 墙 {} 条；v3 快照导出已退役（回滚用 15E APK + v42 快照）；v3 系统写已永久冻结；未切读",
            after.v3_live, after.v4_live
        ),
    })
}

/// 读状态（给 `status` 用，不写库）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadModeView {
    pub mode: String,
    pub warning: Option<String>,
    pub switch_enabled: bool,
    pub blockers: Vec<String>,
    pub proto: ProtoGate,
    pub freeze_v3_system: bool,
    pub last_export_at: i64,
    pub counts: ReadCounts,
    pub v4_ready: bool,
}

pub fn view(conn: &Connection, self_dev: &str) -> Result<ReadModeView, String> {
    let (mode, warning) = read_mode(conn);
    let plan = plan_read_switch(conn, self_dev, ReadMode::V4)?;
    Ok(ReadModeView {
        mode: mode.as_str().to_string(),
        warning,
        switch_enabled: plan.executable,
        blockers: plan.blockers,
        proto: plan.proto,
        freeze_v3_system: freeze_enabled(conn),
        last_export_at: last_export_at(conn),
        v4_ready: plan.counts.v4_missing == 0
            && (plan.counts.v4_live > 0 || plan.counts.v3_synced == 0),
        counts: plan.counts,
    })
}

/// 写"导出做过"的标记（`sync_export_v3` 成功后调）。
pub fn mark_export_done(conn: &Connection, now_ms: i64) -> Result<(), String> {
    store::set_setting(conn, EXPORT_DONE_SETTING, &now_ms.to_string())
        .map_err(|error| format!("写导出标记失败：{error}"))
}

/// 设备表里的 `proto` 汇总（诊断：每台设备报的版本）。
pub fn proto_table(conn: &Connection) -> Result<BTreeMap<String, i64>, String> {
    let mut statement = conn
        .prepare("SELECT dev, COALESCE(proto, 0) FROM sync_device ORDER BY dev")
        .map_err(|error| format!("读设备表失败：{error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(|error| format!("读设备表失败：{error}"))?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (dev, proto) = row.map_err(|error| format!("读设备表失败：{error}"))?;
        out.insert(dev, proto);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::open_db;

    fn db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().expect("临时目录");
        let conn = open_db(&dir.path().join("wenman.db")).expect("开库");
        store::set_setting(&conn, "device.id", "dev-a").expect("设备");
        (dir, conn)
    }

    #[test]
    fn read_mode_defaults_to_v4_and_parses_both_spellings() {
        let (_dir, conn) = db();
        assert_eq!(read_mode(&conn).0, ReadMode::V4, "17A 之后默认 v4（v3 已退役）");
        assert_eq!(ReadMode::parse("V4").expect("大写"), ReadMode::V4);
        assert_eq!(ReadMode::parse(" 3 ").expect("数字"), ReadMode::V3);
        assert!(ReadMode::parse("both").is_err(), "不认识的值要报错，不猜");
        store::set_setting(&conn, READ_MODE_SETTING, "both").expect("写坏值");
        let (mode, warning) = read_mode(&conn);
        assert_eq!(mode, ReadMode::V3, "坏值按 v3 继续跑");
        assert!(warning.is_some(), "坏值要带一句话");
    }

    #[test]
    fn v4_is_blocked_with_every_prerequisite_spelled_out() {
        let (_dir, conn) = db();
        // 新库默认 read=v4 + freeze=1；这里故意把 freeze 撤掉验证阻塞文案仍存在。
        store::set_setting(&conn, FREEZE_V3_SYSTEM_SETTING, "0").expect("撤 freeze");
        let error = apply_read_switch(&conn, "dev-a", ReadMode::V4).expect_err("前置不满足");
        assert!(error.contains("freeze_v3_system"), "要指出 freeze 阻塞：{error}");
        assert!(!error.contains("sync_export_v3"), "v3 快照导出已退役：{error}");
        let loaded = store::get_setting(&conn, READ_MODE_SETTING).expect("读").unwrap_or_default();
        assert_eq!(loaded, "v4", "被拒时保持原值（v43 迁移默认 v4）");
    }

    #[test]
    fn v3_can_be_written_and_is_idempotent() {
        let (_dir, conn) = db();
        let plan = apply_read_switch(&conn, "dev-a", ReadMode::V3).expect("写 v3");
        assert_eq!(plan.target, "v3");
        assert_eq!(
            store::get_setting(&conn, READ_MODE_SETTING).expect("读").as_deref(),
            Some("v3")
        );
        apply_read_switch(&conn, "dev-a", ReadMode::V3).expect("再写一次");
        assert_eq!(read_mode(&conn).0, ReadMode::V3);
    }

    #[test]
    fn legacy_peer_blocks_and_missing_proto_is_conservatively_legacy() {
        let (_dir, conn) = db();
        // 没有其它设备：不算旧设备
        let gate = proto_gate(&conn, "dev-a").expect("门禁");
        assert_eq!(gate.legacy_count, 0);
        assert_eq!(gate.verdict, "ok");
        // 一台 proto=4（新）+ 一台 proto=3（旧）
        set_device_proto(&conn, "dev-b", 4, 1_000).expect("写 b");
        set_device_proto(&conn, "dev-c", 3, 1_000).expect("写 c");
        let gate = proto_gate(&conn, "dev-a").expect("门禁");
        assert_eq!(gate.legacy_count, 1);
        assert_eq!(gate.legacy_devs, vec!["dev-c".to_string()]);
        assert_eq!(gate.verdict, "legacy-peers");
        assert!(gate.message.contains("请先升级"), "{}", gate.message);
        let plan = plan_read_switch(&conn, "dev-a", ReadMode::V4).expect("计划");
        assert!(plan.blockers.iter().any(|line| line.contains("旧设备")));
        // 缺字段 → 默认 0 → 保守按旧设备
        conn.execute(
            "INSERT INTO sync_device (dev, last_seen, retired) VALUES ('dev-d', 1, 0)",
            [],
        )
        .expect("插没报过 proto 的设备");
        let gate = proto_gate(&conn, "dev-a").expect("门禁");
        assert_eq!(gate.legacy_count, 2, "缺字段必须算旧设备");
        assert!(gate.legacy_devs.contains(&"dev-d".to_string()));
    }

    #[test]
    fn plan_is_executable_when_everything_is_ready() {
        let (_dir, conn) = db();
        store::set_setting(&conn, FREEZE_V3_SYSTEM_SETTING, "1").expect("freeze");
        mark_export_done(&conn, 12_345).expect("导出标记");
        let plan = plan_read_switch(&conn, "dev-a", ReadMode::V4).expect("计划");
        assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
        assert!(plan.satisfied.len() >= 3, "{:?}", plan.satisfied);
        assert!(plan.executable);
        assert!(!plan.stage_gate);
        let applied = apply_read_switch(&conn, "dev-a", ReadMode::V4).expect("切 v4");
        assert_eq!(applied.target, "v4");
        assert_eq!(
            store::get_setting(&conn, READ_MODE_SETTING).expect("读").as_deref(),
            Some("v4")
        );
    }

    #[test]
    fn v4_write_gate_rejects_legacy_peers_but_v3_does_not() {
        let (_dir, conn) = db();
        set_device_proto(&conn, "dev-b", 3, 1).expect("旧设备");
        store::set_setting(&conn, READ_MODE_SETTING, "v3").expect("先回 v3 读");
        ensure_write_allowed(&conn, "dev-a").expect("v3 不拦");
        store::set_setting(&conn, READ_MODE_SETTING, "v4").expect("v4");
        let error = ensure_write_allowed(&conn, "dev-a").expect_err("v4 + 旧设备要拒写");
        assert!(error.contains("旧设备"), "{error}");
        set_device_proto(&conn, "dev-b", 4, 2).expect("升级");
        ensure_write_allowed(&conn, "dev-a").expect("升级后可写");
    }

    #[test]
    fn prepare_v4_bootstraps_exports_freezes_and_unlocks_the_switch() {
        let (dir, conn) = db();
        let id = store::insert_video_item(&conn, "本地视频", 1000, None).expect("视频");
        store::set_video_doc_id(&conn, id, 7).expect("doc_id");
        store::set_video_meta(&conn, id, 120000, None, None, None).expect("时长");
        store::add_video_part(&conn, id, 0, -1001, 9001, 0, 1000).expect("分片");
        let export = dir.path().join("export.json");
        let report = prepare_v4(&conn, "dev-a", "video", &export, 42).expect("准备");
        assert!(report.freeze_v3_system);
        assert!(!report.exported, "v3 快照导出已退役");
        assert_eq!(report.counts_after.v4_live, 1);
        assert_eq!(report.counts_after.v4_missing, 0);
        assert!(!export.exists(), "不再写 v3 导出文件");
        assert!(freeze_enabled(&conn));
        let plan = plan_read_switch(&conn, "dev-a", ReadMode::V4).expect("计划");
        assert!(plan.executable, "{:?}", plan.blockers);
        apply_read_switch(&conn, "dev-a", ReadMode::V4).expect("切 v4");
        assert_eq!(read_mode(&conn).0, ReadMode::V4);
    }

    #[test]
    fn freeze_flag_is_read_from_the_same_setting_key_as_sync_shadow() {
        // 这条钉住与 `sync_shadow::FREEZE_V3_SYSTEM_FLAG` 的字符串一致
        assert_eq!(FREEZE_V3_SYSTEM_SETTING, "sync.freeze_v3_system");
        let (_dir, conn) = db();
        // 新库迁移已默认冻结 v3 系统写（P01-2 / VSYNC-22）。
        assert!(freeze_enabled(&conn));
        store::set_setting(&conn, FREEZE_V3_SYSTEM_SETTING, "0").expect("关");
        assert!(!freeze_enabled(&conn));
        store::set_setting(&conn, FREEZE_V3_SYSTEM_SETTING, "1").expect("开");
        assert!(freeze_enabled(&conn));
    }

    #[test]
    fn self_proto_below_four_or_missing_blocks_switch_and_all_writes() {
        let (_dir, conn) = db();
        store::set_setting(&conn, FREEZE_V3_SYSTEM_SETTING, "1").expect("freeze");
        mark_export_done(&conn, 1).expect("导出标记");
        // proto=3：切读计划必须带阻塞项，写入门与 v4 写点都要拒绝。
        store::set_setting(&conn, PROTO_SETTING, "3").expect("旧本机");
        let plan = plan_read_switch(&conn, "dev-a", ReadMode::V4).expect("计划");
        assert!(!plan.executable);
        assert!(plan.proto.self_legacy);
        assert!(
            plan.blockers.iter().any(|line| line.contains("本机")),
            "{:?}",
            plan.blockers
        );
        let error = ensure_write_allowed(&conn, "dev-a").expect_err("旧本机不许启动/写");
        assert!(error.contains("本机"), "{error}");
        let error = ensure_v4_writer_allowed(&conn).expect_err("旧本机不许写 v4");
        assert!(error.contains("proto=3"), "{error}");
        assert!(apply_read_switch(&conn, "dev-a", ReadMode::V4).is_err());
        // proto=4：恢复
        store::set_setting(&conn, PROTO_SETTING, "4").expect("升级");
        ensure_write_allowed(&conn, "dev-a").expect("可写");
        ensure_v4_writer_allowed(&conn).expect("可写 v4");
        // 缺失字段：保守按 0 处理
        conn.execute("DELETE FROM settings WHERE key = ?1", [PROTO_SETTING])
            .expect("删 proto");
        assert_eq!(self_proto(&conn), 0);
        assert!(proto_gate(&conn, "dev-a").expect("门禁").self_legacy);
        assert!(ensure_v4_writer_allowed(&conn).is_err());
    }

    #[test]
    fn view_exposes_mode_blockers_and_proto_table() {
        let (_dir, conn) = db();
        set_device_proto(&conn, "dev-b", 4, 1).expect("写");
        let view = view(&conn, "dev-a").expect("视图");
        assert_eq!(view.mode, "v4");
        assert!(view.switch_enabled, "新库 v4+freeze 自洽，切读视图应可用");
        assert!(view.freeze_v3_system);
        assert_eq!(view.proto.self_proto, 4);
        assert_eq!(proto_table(&conn).expect("表").get("dev-b"), Some(&4));
    }
}
