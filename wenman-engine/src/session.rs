//! Persistent Telegram session storage（从桌面端 `src-tauri/src/session.rs` 抽出的平台无关版本）。
//!
//! `grammers-session` 自带的 SQLite storage 使用 `libsql`，会与主工程的 bundled SQLite
//! 冲突。这里用一个小 JSON 文件实现 `Session` trait，保存 auth key、home DC 和
//! peer 缓存。该文件属于设备上的敏感数据，必须留在 App 沙盒内，不能提交仓库或写日志。

use std::{
    fmt,
    path::{Path, PathBuf},
    sync::Mutex,
};

use grammers_session::{
    types::{ChannelState, DcOption, PeerId, PeerInfo, UpdateState, UpdatesState},
    BoxFuture, Session, SessionData,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
pub struct FileSessionError(String);

impl FileSessionError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for FileSessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FileSessionError {}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredSession {
    home_dc: i32,
    dc_options: Vec<DcOption>,
    peers: Vec<(PeerId, PeerInfo)>,
    updates_state: UpdatesState,
}

impl Default for StoredSession {
    fn default() -> Self {
        Self::from(SessionData::default())
    }
}

impl From<SessionData> for StoredSession {
    fn from(data: SessionData) -> Self {
        Self {
            home_dc: data.home_dc,
            dc_options: data.dc_options.into_values().collect(),
            peers: Vec::new(),
            updates_state: data.updates_state,
        }
    }
}

pub struct FileSession {
    path: PathBuf,
    state: Mutex<StoredSession>,
}

impl FileSession {
    /// Opens the session at `path`, falling back to a fresh session when the
    /// file does not exist yet.
    ///
    /// 非 JSON 文件被视为旧版 SQLite session：备份为 `<name>.legacy`，不删除旧文件。
    pub fn open(path: impl AsRef<Path>) -> Result<Self, FileSessionError> {
        let path = path.as_ref().to_path_buf();
        let state = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<StoredSession>(&bytes) {
                Ok(state) => state,
                Err(_) => {
                    let legacy = legacy_path(&path);
                    std::fs::rename(&path, &legacy).map_err(|error| {
                        FileSessionError::new(format!(
                            "Telegram session 不是 JSON，且备份旧文件失败：{error}"
                        ))
                    })?;
                    StoredSession::default()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => StoredSession::default(),
            Err(error) => {
                return Err(FileSessionError::new(format!(
                    "读取 Telegram session 失败：{error}"
                )));
            }
        };

        let session = Self {
            path,
            state: Mutex::new(state),
        };
        session.persist()?;
        Ok(session)
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, StoredSession>, FileSessionError> {
        self.state
            .lock()
            .map_err(|_| FileSessionError::new("Telegram session 锁已损坏"))
    }

    fn persist(&self) -> Result<(), FileSessionError> {
        let state = self.lock()?;
        let bytes = serde_json::to_vec_pretty(&*state)
            .map_err(|error| FileSessionError::new(format!("序列化 session 失败：{error}")))?;
        let tmp = tmp_path(&self.path);
        std::fs::write(&tmp, &bytes).map_err(|error| {
            FileSessionError::new(format!("写入 session 临时文件失败：{error}"))
        })?;
        if std::fs::rename(&tmp, &self.path).is_err() {
            // 某些文件系统不允许 rename 覆盖已有文件；退回 copy。
            std::fs::copy(&tmp, &self.path).map_err(|error| {
                FileSessionError::new(format!("保存 Telegram session 失败：{error}"))
            })?;
            let _ = std::fs::remove_file(&tmp);
        }
        Ok(())
    }

    fn mutate<T>(
        &self,
        mutate: impl FnOnce(&mut StoredSession) -> T,
    ) -> Result<T, FileSessionError> {
        let mut state = self.lock()?;
        let value = mutate(&mut state);
        drop(state);
        self.persist()?;
        Ok(value)
    }
}

fn legacy_path(path: &Path) -> PathBuf {
    append_suffix(path, ".legacy")
}

fn tmp_path(path: &Path) -> PathBuf {
    append_suffix(path, ".tmp")
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

impl Session for FileSession {
    type Error = FileSessionError;

    fn home_dc_id(&self) -> Result<i32, Self::Error> {
        Ok(self.lock()?.home_dc)
    }

    fn set_home_dc_id(&self, dc_id: i32) -> BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            self.mutate(|state| state.home_dc = dc_id)?;
            Ok(())
        })
    }

    fn dc_option(&self, dc_id: i32) -> Result<Option<DcOption>, Self::Error> {
        Ok(self
            .lock()?
            .dc_options
            .iter()
            .find(|option| option.id == dc_id)
            .cloned())
    }

    fn set_dc_option(&self, dc_option: &DcOption) -> BoxFuture<'_, Result<(), Self::Error>> {
        let dc_option = dc_option.clone();
        Box::pin(async move {
            self.mutate(|state| {
                if let Some(existing) = state
                    .dc_options
                    .iter_mut()
                    .find(|option| option.id == dc_option.id)
                {
                    *existing = dc_option;
                } else {
                    state.dc_options.push(dc_option);
                }
            })?;
            Ok(())
        })
    }

    fn peer(&self, peer: PeerId) -> BoxFuture<'_, Result<Option<PeerInfo>, Self::Error>> {
        Box::pin(async move {
            let peer = self
                .lock()?
                .peers
                .iter()
                .find(|(id, _)| *id == peer)
                .map(|(_, info)| info.clone());
            Ok(peer)
        })
    }

    fn cache_peer(&self, peer: &PeerInfo) -> BoxFuture<'_, Result<(), Self::Error>> {
        let peer = peer.clone();
        Box::pin(async move {
            let id = peer.id();
            self.mutate(|state| {
                if let Some((_, existing)) = state
                    .peers
                    .iter_mut()
                    .find(|(existing_id, _)| *existing_id == id)
                {
                    existing.extend_info(&peer);
                } else {
                    state.peers.push((id, peer));
                }
            })?;
            Ok(())
        })
    }

    fn updates_state(&self) -> BoxFuture<'_, Result<UpdatesState, Self::Error>> {
        Box::pin(async move { Ok(self.lock()?.updates_state.clone()) })
    }

    fn set_update_state(&self, update: UpdateState) -> BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            self.mutate(|state| match update {
                UpdateState::All(all) => state.updates_state = all,
                UpdateState::Primary { pts, date, seq } => {
                    state.updates_state.pts = pts;
                    state.updates_state.date = date;
                    state.updates_state.seq = seq;
                }
                UpdateState::Secondary { qts } => state.updates_state.qts = qts,
                UpdateState::Channel { id, pts } => {
                    if let Some(channel) = state
                        .updates_state
                        .channels
                        .iter_mut()
                        .find(|channel| channel.id == id)
                    {
                        channel.pts = pts;
                    } else {
                        state.updates_state.channels.push(ChannelState { id, pts });
                    }
                }
            })?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grammers_session::types::PeerAuth;

    fn temp_path(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "wenman-engine-session-{label}-{}-{nanos}.json",
            std::process::id()
        ))
    }

    fn run<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn persists_home_dc_and_dc_options() {
        let path = temp_path("dc");
        {
            let session = FileSession::open(&path).expect("open");
            let mut option = session.dc_option(2).unwrap().expect("known dc 2");
            option.auth_key = Some([7u8; 256]);
            run(async {
                session.set_home_dc_id(2).await.unwrap();
                session.set_dc_option(&option).await.unwrap();
            });
        }
        let session = FileSession::open(&path).expect("reopen");
        assert_eq!(session.home_dc_id().unwrap(), 2);
        assert_eq!(
            session.dc_option(2).unwrap().unwrap().auth_key,
            Some([7u8; 256])
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn persists_peers_and_update_state() {
        let path = temp_path("peers");
        {
            let session = FileSession::open(&path).expect("open");
            run(async {
                session
                    .cache_peer(&PeerInfo::Channel {
                        id: 1234567890,
                        auth: Some(PeerAuth::from_hash(42)),
                        kind: None,
                    })
                    .await
                    .unwrap();
                session
                    .set_update_state(UpdateState::Channel {
                        id: 1234567890,
                        pts: 99,
                    })
                    .await
                    .unwrap();
            });
        }
        let session = FileSession::open(&path).expect("reopen");
        run(async {
            let peer = session
                .peer(PeerId::channel(1234567890).unwrap())
                .await
                .unwrap()
                .expect("cached peer");
            assert_eq!(peer.auth().map(|auth| auth.hash()), Some(42));
            let updates = session.updates_state().await.unwrap();
            assert_eq!(updates.channels[0].pts, 99);
        });
        let _ = std::fs::remove_file(&path);
    }
}
