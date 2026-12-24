//! Core library for the Rust mcp-gateway implementation.
//!
//! Starts with config parsing/validation compatible with the Go gateway and the
//! contract in `docs/02_management_api.md`. Registry, MCP transport and the
//! management plane will land incrementally; `mcp-gateway` is the binary shell.

pub mod config;
pub mod gateway;
pub mod mgmt;
pub mod registry;
pub mod session;
pub mod upload;

pub use config::{Config, ConfigError, Management, Upstream, UploadPolicy};
pub use gateway::Gateway;
pub use mgmt::{AdminError, ConfigManager, ManagerOptions};
pub use registry::{
    DialFuture, Dialer, Registry, RegistryError, RegistryOptions, Session, Snapshot,
    UpstreamState, UpdateDiff,
};
pub use upload::{StagedUpload, Store, UploadError, UploadHttpState, UploadResolver};
