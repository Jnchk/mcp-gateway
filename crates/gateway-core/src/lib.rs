//! Core library for the Rust mcp-gateway implementation.
//!
//! Contains config parsing/validation, the upstream registry, MCP tool
//! handling, gateway-local upload staging, and the management plane described
//! in `docs/02_management_api.md`. The `mcp-gateway` binary exposes it over
//! stdio and Streamable HTTP.

use std::sync::Once;

static CRYPTO_PROVIDER: Once = Once::new();

/// Install rustls' ring `CryptoProvider` as the process-wide default once.
/// Required by reqwest's `rustls-no-provider` feature and rmcp's
/// `reqwest-tls-no-provider` transport.
pub fn install_crypto_provider() {
    CRYPTO_PROVIDER.call_once(|| {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

pub mod config;
pub mod gateway;
pub mod mgmt;
pub mod paths {
    //! Re-export of the shared platform path helpers in `gateway-common`.
    pub use gateway_common::paths::*;
}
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
