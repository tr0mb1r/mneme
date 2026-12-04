//! MCP (Model Context Protocol) server implementation.
//!
//! The protocol layer (framing, lifecycle, version negotiation, the
//! Streamable HTTP transport) is rmcp; see [`handler`]. mneme supplies
//! the tools, resources and per-session state ([`server::McpSession`]).

pub mod dispatch;
pub mod handler;
pub mod jsonrpc;
pub mod resources;
pub mod server;
pub mod tools;
pub mod transport;

/// Protocol version mneme's own clients (`mneme client`, `mneme eval`)
/// request, and the one [`server::McpSession::handle_frame`] answers
/// `initialize` with. The server side negotiates through rmcp, which
/// echoes any version it supports (2024-11-05 through 2026-07-28) and
/// otherwise falls back to its newest `initialize`-based version.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// Server identity advertised in the `initialize` response.
pub const SERVER_NAME: &str = "mneme";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
