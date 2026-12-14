//! mcp-hub: a localhost MCP proxy. One URL for every agent, fanning out to
//! several upstream MCP servers, with credentials in the OS keyring.

pub mod activity;
pub mod config;
pub mod connect;
pub mod expand;
pub mod http;
pub mod hub;
pub mod import;
pub mod login;
pub mod oauth;
pub mod results;
pub mod search;
pub mod secrets;
pub mod skill;
pub mod stats;
pub mod ui;
pub mod update;
pub mod upstream;

/// Keyring key of the bearer token agents use to reach the hub.
pub const TOKEN_KEY: &str = "hub:inbound-token";
