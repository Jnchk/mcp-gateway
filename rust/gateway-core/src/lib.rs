//! Core library for the Rust mcp-gateway implementation.
//!
//! Contains config parsing/validation, the upstream registry, MCP tool
//! handling, gateway-local upload staging, and the management plane described
//! in `docs/02_management_api.md`. The `mcp-gateway` binary exposes it over
//! stdio and Streamable HTTP.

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
