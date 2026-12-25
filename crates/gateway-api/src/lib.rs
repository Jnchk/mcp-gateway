//! Typed client and DTOs for the mcp-gateway management API v1.
//! Contract: `docs/02_management_api.md`.

mod client;

pub use client::{ApiError, Client, EventPoll, EventStream};
pub use gateway_common::{fsutil, paths};
pub use gateway_common::{
    ConfigResponse, Diff, Event, ProbeResponse, ServerState, ServerStatus, State,
    StatusResponse, UpstreamItem, UpstreamListResponse,
};
