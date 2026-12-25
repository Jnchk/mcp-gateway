//! Shared DTOs and OS helpers used by the gateway, API client, and GUI.

pub mod fsutil;
pub mod paths;
mod types;

pub use types::{
    ConfigResponse, Diff, Event, ProbeResponse, ServerState, ServerStatus, State,
    StatusResponse, UpstreamItem, UpstreamListResponse,
};
