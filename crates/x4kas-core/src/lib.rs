//! Everything below the frontends: node RPC, app state, analytics and config. Shared by
//! the `x4kas` GUI and the `x4kas-cli` binary, and free of GUI and CLI-parsing code.

pub mod alerts;
pub mod analytics;
pub mod app;
pub mod chain_stream;
pub mod config;
pub mod controller;
pub mod emission;
pub mod explorer;
pub mod format;
pub mod index;
pub mod labels;
pub mod log_files;
pub mod logging;
pub mod metrics;
pub mod polling;
pub mod query;
pub mod rpc;
pub mod tx_inspect;
pub mod wallet;
pub mod watch;
