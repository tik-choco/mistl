//! Volatile MCP gateway. The provider transport is deliberately independent
//! of discovery, pairing and the network's secure-channel implementation.

mod client;
mod policy;
mod registry;
mod rpc;
mod schema;
pub(crate) mod secure;
mod server;
pub mod transport;

pub use registry::Gateway;

#[cfg(test)]
pub(crate) use transport::memory::pair as test_provider_pair;

#[cfg(test)]
mod tests;
