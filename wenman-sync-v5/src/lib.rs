pub mod auth;
pub mod domains;
pub mod engine;
pub mod error;
pub mod model;
pub mod transport;

#[cfg(feature = "telegram")]
pub mod telegram_transport;

#[cfg(feature = "telegram")]
pub use telegram_transport::TelegramTransport;

pub use domains::{
    register_default_domains, AiDomainAdapter, AudioDomainAdapter, LibraryDomainAdapter,
    VideoActivityDomainAdapter, VideoDomainAdapter, VideoProgressDomainAdapter,
    VIDEO_ACTIVITY_DOMAIN, VIDEO_ACTIVITY_SCHEMA_VERSION, VIDEO_PROGRESS_DOMAIN,
    VIDEO_PROGRESS_SCHEMA_VERSION,
};
pub use engine::{DomainAdapter, SyncEngine};
pub use error::{Result, SyncError};
pub use model::{OnboardReport, TickReport};
pub use transport::{MemoryTransport, Message, MessageContent, Transport};
