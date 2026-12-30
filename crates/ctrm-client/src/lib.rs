//! ctrm-client: Client library for connecting to ctrmd
//!
//! Provides `DaemonConnection` for connecting to a ctrmd instance over Unix socket,
//! TCP, or SSH, and `SessionHandle` for interacting with individual terminal sessions.

mod connection;
mod daemon_events;
mod error;
mod remote_manager;
mod session;
mod socket;

#[cfg(unix)]
pub use connection::SshTunnelHandle;
pub use connection::{
    configure_managed_daemon, CreateSessionOpts, CursorDefaults, DaemonConnection,
    ManagedDaemonConfig,
};
/// SSH session parameters (re-exported proto type) for [`CreateSessionOpts::ssh`].
pub use ctrm_proto::proto::SshParams;
pub use daemon_events::{DaemonEventListener, DaemonEventTarget};
pub use error::{is_data_loss_status, ClientError};
pub use remote_manager::RemoteManager;
pub use session::{run_event_stream_loop, SessionHandle};
pub use socket::{default_socket_path, pid_file_path};
