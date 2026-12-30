//! ctrm-headless: Headless terminal daemon with gRPC API
//!
//! This crate provides a headless terminal daemon (`ctrmd`) that exposes
//! terminal functionality via gRPC. It supports multiple terminal sessions,
//! Unix sockets, Windows named pipes, and explicit TCP transports.
//!
//! # Features
//!
//! - Multi-session terminal management
//! - gRPC API for session control, input/output, and screen state
//! - Unix socket / Windows named-pipe defaults and explicit TCP transport
//! - Streaming output and event notifications
//!
//! # Usage
//!
//! ```bash
//! # Start with Unix socket (default)
//! ctrmd
//!
//! # Start with TCP
//! ctrmd --tcp --port 50051
//! ```

pub mod bridge;
pub mod cli;
pub mod error;
pub mod relaunch;
pub mod server;
pub mod service;
pub mod session;

// Re-export proto and convert from ctrm-proto for backwards compatibility
pub use ctrm_proto::convert;
pub use ctrm_proto::proto;

pub use error::{HeadlessError, Result};
pub use server::{run_server, ServerConfig};
pub use service::TerminalServiceImpl;
pub use session::{SessionManager, SessionState};
