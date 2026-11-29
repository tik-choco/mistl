//! Native implementation of the MCP secure-channel and provider wire v1.

pub(super) mod channel;
pub(super) mod credentials;
mod service;
pub(super) mod wire;
pub(crate) use service::{Service, command, spawn_background};

#[cfg(test)]
mod tests;
