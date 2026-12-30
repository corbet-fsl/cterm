//! Seamless upgrade system for ctrm
//!
//! Since terminal sessions live in the ctrmd daemon, upgrading ctrm
//! is simple: save UI layout state to a temp file, spawn the new binary,
//! and exit. The new process reads the state, connects to ctrmd, and
//! reconstructs windows with the same tabs and session mappings.
//!
//! The updater module handles checking for updates, downloading, and
//! verifying new binaries from Forgejo releases.

mod protocol;
mod state;
mod updater;

pub use protocol::{execute_upgrade, receive_upgrade, UpgradeError};
pub use state::{
    PaneLaunchContext, PaneUpgradeState, PortForwardLaunchState, SshLaunchState, TabUpgradeState,
    UpgradeState, WindowUpgradeState,
};
pub use updater::{
    is_package_managed, is_package_managed_path, self_update_enabled, UpdateError, UpdateInfo,
    Updater, CTRM_FORGE_HOST, CTRM_GITHUB_REPOSITORY, CTRM_REPOSITORY,
};
