//! Library support for the BIF task ledger.
//!
//! Dependencies point inward: delivery and infrastructure modules may use the
//! application and domain layers, while [`domain`] remains independent of all
//! other crate modules.

pub mod application;
pub mod benchmark_fixture;
pub mod cli;
mod cli_maintenance;
mod cli_mutation;
mod cli_read;
mod cli_v2_read;
pub mod config;
pub mod domain;
pub mod expose;
pub mod limits;
pub mod mcp;
#[cfg(unix)]
pub mod mirror;
pub mod read_session;
pub mod rpc;
pub mod rpc_mutation;
pub mod rpc_read;
pub mod storage;
mod strict_json;
pub mod v2_response;

#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod test_support;
