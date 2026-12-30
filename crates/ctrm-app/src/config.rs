//! Configuration management
//!
//! Handles loading, saving, and managing configuration files.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use ctrm_core::color::{ColorPalette, Rgb};
use ctrm_ui::theme::{CursorTheme, FontConfig, Theme, UiColors};

static CONFIG_DIR_OVERRIDE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Configuration errors
#[derive(Error, Debug)]
pub enum ConfigError {
    #[error("Failed to read config file: {0}")]
    Read(#[from] std::io::Error),

    #[error("Failed to parse config file: {0}")]
    Parse(#[from] toml::de::Error),

    #[error("Failed to serialize config: {0}")]
    Serialize(#[from] toml::ser::Error),

    #[error("Config directory not found")]
    NoConfigDir,
}

/// Main configuration struct
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    /// General settings
    pub general: GeneralConfig,
    /// Appearance settings
    pub appearance: AppearanceConfig,
    /// Tab settings
    pub tabs: TabsConfig,
    /// Kitty OSC 5113 transfer consent overrides (all default to prompting).
    pub transfer: TransferConfig,
    /// Desktop-notification user filtering (defaults to allow-all).
    pub notifications: NotificationConfig,
    /// Shortcut bindings
    pub shortcuts: ShortcutsConfig,
    /// Named remote hosts (for daemon-backed remote sessions)
    #[serde(default)]
    pub remotes: Vec<RemoteConfig>,
    /// Sticky tabs configuration
    pub sticky_tabs: Vec<StickyTabConfig>,
}

/// Per-direction transfer consent mode, stealing Kitty's
/// `clipboard_control` vocabulary shape (`allow`|`ask`|`deny` as bare words).
///
/// `Ask` is the default and the fail-closed value: unknown strings parse to
/// `Ask`, and an unset direction behaves as `Ask`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TransferConsentMode {
    /// Show the native consent dialog (today's behavior).
    #[default]
    Ask,
    /// Skip the dialog when the transfer presents a verified bypass
    /// credential (requires an explicitly set `allow` *and* a configured
    /// `bypass_password`; see the bypass evaluation seam).
    Allow,
    /// Hard-refuse the transfer without prompting.
    Deny,
}

impl<'de> Deserialize<'de> for TransferConsentMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::parse(&raw))
    }
}

impl TransferConsentMode {
    /// Parse one mode word case-insensitively. Anything but `allow`/`deny`
    /// — including `ask`, empty, and invalid values — resolves to `Ask` so a
    /// typo can never silently permit or refuse transfers.
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "allow" => Self::Allow,
            "deny" => Self::Deny,
            _ => Self::Ask,
        }
    }

    /// The canonical config-file spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Allow => "allow",
            Self::Deny => "deny",
        }
    }
}

/// Opt-in Kitty OSC 5113 transfer consent overrides.
///
/// Every field defaults to today's always-prompt behavior: no password is
/// configured and no direction is set, so the bypass evaluation seam keeps
/// resolving to `Prompt`. See `docs/transfer-bypass-policy.md`; flipping any
/// default is a policy decision for Julian, not a config tweak.
///
/// ```toml
/// [transfer]
/// # bypass_password = "s3cret"  # unset by default: password bypass disabled
/// # send = "ask"                # ask (default) | allow | deny
/// # receive = "ask"             # ask (default) | allow | deny
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct TransferConfig {
    /// Shared secret for the Kitty `pw` bypass credential. Unset (or empty)
    /// disables password bypass entirely — the default. Stored in the same
    /// file as the rest of the config; restrict the config directory to the
    /// owner if a password is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bypass_password: Option<String>,
    /// Consent mode for send sessions (the peer writes files here).
    /// `None` (unset) behaves as `ask`; only an explicit `allow` can ever
    /// yield `Allow`, never a defaulted value.
    #[serde(default)]
    pub send: Option<TransferConsentMode>,
    /// Consent mode for receive sessions (the peer reads files from here).
    #[serde(default)]
    pub receive: Option<TransferConsentMode>,
}

impl TransferConfig {
    /// Resolve one direction to its consent mode. Unset means `Ask`.
    pub fn resolve(
        &self,
        direction: crate::kitty_file_transfer::TtyTransferDirection,
    ) -> TransferConsentMode {
        match direction {
            crate::kitty_file_transfer::TtyTransferDirection::Send => self.send,
            crate::kitty_file_transfer::TtyTransferDirection::Receive => self.receive,
        }
        .unwrap_or_default()
    }

    /// Whether this direction was explicitly set to `allow` in the config.
    /// `Allow` is never inferred from defaults: only `Some(Allow)` counts.
    pub fn is_explicit_allow(
        &self,
        direction: crate::kitty_file_transfer::TtyTransferDirection,
    ) -> bool {
        matches!(
            match direction {
                crate::kitty_file_transfer::TtyTransferDirection::Send => self.send,
                crate::kitty_file_transfer::TtyTransferDirection::Receive => self.receive,
            },
            Some(TransferConsentMode::Allow)
        )
    }

    /// The configured bypass password, if one is actually set. An explicitly
    /// empty string counts as unset: like Kitty (`if password else False`),
    /// an empty secret never verifies.
    pub fn effective_password(&self) -> Option<&str> {
        self.bypass_password
            .as_deref()
            .filter(|secret| !secret.is_empty())
    }
}

/// User-configured desktop-notification filtering over the Kitty OSC 99
/// `f=` (application name) and `t=` (notification types) filter identity,
/// plus Kitty-style `filter_notification` deny rules.
///
/// Every list defaults to empty, which allows everything — today's
/// behavior. Otherwise deny wins over allow, and a non-empty allow-list
/// requires a positive match (untagged notifications, e.g. legacy OSC
/// 9/777 with no `f=`/`t=`, never match a deny entry but also never satisfy
/// an allow-list). Matching is exact and case-sensitive after trimming;
/// blank entries are ignored. `filter_rules` holds Kitty-grammar deny rules
/// (`field:regexp` over title/body/app/type with and/or/not/parens/quotes,
/// or `all`); invalid rules are logged and ignored. See
/// `ctrm_core::notifications::NotificationFilter` for the enforced rule.
///
/// ```toml
/// [notifications]
/// # allow_apps = ["myapp"]  # only these f= names deliver when non-empty
/// # deny_apps = ["spammy"]  # these f= names never deliver (wins over allow)
/// # allow_types = ["email"] # a listed t= is required when non-empty
/// # deny_types = ["marketing"]
/// # filter_rules = ["app:spammy or body:\"(?i)promo\""]  # matching rules deny
/// # command_finished = false        # notify when shell commands finish
/// # command_finished_min_secs = 5   # only commands running at least this long
/// # command_finished_only_unfocused = true  # only while the window is hidden
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationConfig {
    /// `f=` names that may deliver when non-empty.
    #[serde(default)]
    pub allow_apps: Vec<String>,
    /// `f=` names that never deliver (wins over `allow_apps`).
    #[serde(default)]
    pub deny_apps: Vec<String>,
    /// `t=` types of which at least one must be present when non-empty.
    #[serde(default)]
    pub allow_types: Vec<String>,
    /// `t=` types that never deliver (wins over `allow_types`).
    #[serde(default)]
    pub deny_types: Vec<String>,
    /// Kitty-grammar deny rules over title/body/app/type (invalid rules are
    /// logged and ignored).
    #[serde(default)]
    pub filter_rules: Vec<String>,
    /// Notify when a shell command finishes (Ghostty notify-on-command-finish
    /// semantics over OSC 133 `C`/`D` markers). Off by default.
    #[serde(default)]
    pub command_finished: bool,
    /// Minimum command runtime in seconds before notifying.
    #[serde(default = "default_command_finished_min_secs")]
    pub command_finished_min_secs: u64,
    /// Only notify while the issuing window is hidden.
    #[serde(default = "default_command_finished_only_unfocused")]
    pub command_finished_only_unfocused: bool,
}

fn default_command_finished_min_secs() -> u64 {
    5
}

fn default_command_finished_only_unfocused() -> bool {
    true
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self {
            allow_apps: Vec::new(),
            deny_apps: Vec::new(),
            allow_types: Vec::new(),
            deny_types: Vec::new(),
            filter_rules: Vec::new(),
            command_finished: false,
            command_finished_min_secs: default_command_finished_min_secs(),
            command_finished_only_unfocused: default_command_finished_only_unfocused(),
        }
    }
}

impl NotificationConfig {
    /// Compile to the shared-model filter (trims entries, drops empties).
    pub fn to_filter(&self) -> ctrm_core::NotificationFilter {
        fn clean(values: &[String]) -> Vec<String> {
            values
                .iter()
                .filter_map(|value| ctrm_core::notifications::normalize_filter_entry(value))
                .collect()
        }
        ctrm_core::NotificationFilter {
            allow_apps: clean(&self.allow_apps),
            deny_apps: clean(&self.deny_apps),
            allow_types: clean(&self.allow_types),
            deny_types: clean(&self.deny_types),
            filter_rules: ctrm_core::notifications::compile_filter_rules(&self.filter_rules),
        }
    }

    /// Whether this config filters anything (a default config returns true:
    /// allow everything, today's behavior).
    pub fn is_allow_all(&self) -> bool {
        self.to_filter().is_allow_all()
    }

    /// Compile to the command-finished notification policy.
    pub fn to_command_finish_policy(&self) -> ctrm_core::notifications::CommandFinishPolicy {
        ctrm_core::notifications::CommandFinishPolicy {
            enabled: self.command_finished,
            min_duration: std::time::Duration::from_secs(self.command_finished_min_secs),
            only_when_unfocused: self.command_finished_only_unfocused,
        }
    }
}

/// A named remote host for daemon-backed sessions.
///
/// Templates can reference a remote by name. When launched, ctrm connects
/// to the remote's ctrmd via SSH (auto-installing if needed), and the
/// session runs on the remote daemon — surviving SSH disconnects.
///
/// ```toml
/// [[remotes]]
/// name = "dev-server"
/// host = "user@dev.example.com"
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteConfig {
    /// Display name / identifier (referenced by templates)
    pub name: String,
    /// SSH destination (user@hostname or just hostname)
    pub host: String,
    /// Enable SSH compression (-C flag). Defaults to true.
    /// Reduces bandwidth for remote connections, especially useful on slow/mobile networks.
    #[serde(default = "default_true")]
    pub ssh_compression: bool,
}

impl Config {
    /// Look up a remote by name.
    pub fn find_remote(&self, name: &str) -> Option<&RemoteConfig> {
        self.remotes.iter().find(|r| r.name == name)
    }
}

/// What happens to a window's daemon-backed shells when the window is closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WindowCloseBehavior {
    /// Detach from the daemon and keep every shell running (default).
    #[default]
    Keep,
    /// End the window's shells on close.
    End,
}

/// Resolve the effective window-close behavior.
///
/// Managed mode always ends its shells when the window closes so embedded
/// products cannot leave hidden background processes behind.
pub const fn effective_window_close_behavior(
    configured: WindowCloseBehavior,
    managed: bool,
) -> WindowCloseBehavior {
    if managed {
        WindowCloseBehavior::End
    } else {
        configured
    }
}

/// General settings
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    /// Default shell to use (None = system default)
    pub default_shell: Option<String>,
    /// Shell arguments
    pub shell_args: Vec<String>,
    /// Scrollback buffer size
    pub scrollback_lines: usize,
    /// What to do with shells when closing a window ("keep" or "end")
    #[serde(default)]
    pub on_window_close: WindowCloseBehavior,
    /// Confirm before closing with running process
    pub confirm_close_with_running: bool,
    /// Copy on select
    pub copy_on_select: bool,
    /// Working directory for new tabs
    pub working_directory: Option<PathBuf>,
    /// New tabs start in the active pane's foreground directory.
    #[serde(default = "default_true")]
    pub tab_inherit_cwd: bool,
    /// New split panes start in the active pane's foreground directory.
    #[serde(default = "default_true")]
    pub split_inherit_cwd: bool,
    /// Environment variables to set
    pub env: HashMap<String, String>,
    /// TERM environment variable (default: xterm-256color)
    /// Common values: xterm-256color, xterm-direct, screen-256color
    pub term: Option<String>,
    /// Show the Debug submenu under Help
    pub show_debug_menu: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            default_shell: None,
            shell_args: Vec::new(),
            scrollback_lines: 10000,
            on_window_close: WindowCloseBehavior::default(),
            confirm_close_with_running: true,
            copy_on_select: false,
            working_directory: None,
            tab_inherit_cwd: true,
            split_inherit_cwd: true,
            env: HashMap::new(),
            term: None,
            show_debug_menu: false,
        }
    }
}

/// How a background image fills the terminal window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackgroundImageFit {
    /// Scale to cover the window, cropping overflow.
    #[default]
    Cover,
    /// Scale to fit inside the window, letterboxing the rest.
    Contain,
    /// Stretch to the window exactly, ignoring aspect ratio.
    Stretch,
    /// Tile at native size.
    Tile,
}

/// Appearance settings
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppearanceConfig {
    /// Theme name or "custom"
    pub theme: String,
    /// Custom theme (if theme = "custom")
    pub custom_theme: Option<Theme>,
    /// Font configuration
    pub font: FontConfig,
    /// Cursor style
    pub cursor_style: CursorStyleConfig,
    /// Cursor blink
    pub cursor_blink: bool,
    /// Opacity (0.0 - 1.0)
    pub opacity: f64,
    /// Background image file (absolute path recommended). Painted under
    /// default cell backgrounds; explicit cell colors still cover it.
    pub background_image: Option<PathBuf>,
    /// Background image opacity (0.0 - 1.0).
    pub background_image_opacity: f64,
    /// Background image fit within the window.
    pub background_image_fit: BackgroundImageFit,
    /// Padding around terminal content
    pub padding: u32,
    /// Enable bold text
    pub bold_is_bright: bool,
}

impl Default for AppearanceConfig {
    fn default() -> Self {
        Self {
            theme: "Default Dark".into(),
            custom_theme: None,
            font: FontConfig::default(),
            cursor_style: CursorStyleConfig::Block,
            cursor_blink: true,
            opacity: 1.0,
            background_image: None,
            background_image_opacity: 1.0,
            background_image_fit: BackgroundImageFit::default(),
            padding: 4,
            bold_is_bright: false,
        }
    }
}

/// Cursor style options
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CursorStyleConfig {
    #[default]
    Block,
    Underline,
    Bar,
}

impl CursorStyleConfig {
    /// Convert the persisted native preference to the terminal-core shape.
    pub const fn core_style(self) -> ctrm_core::CursorStyle {
        match self {
            Self::Block => ctrm_core::CursorStyle::Block,
            Self::Underline => ctrm_core::CursorStyle::Underline,
            Self::Bar => ctrm_core::CursorStyle::Bar,
        }
    }
}

/// Tab settings
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TabsConfig {
    /// When to show tab bar
    pub show_tab_bar: TabBarVisibility,
    /// Tab bar position
    pub tab_bar_position: TabBarPosition,
    /// Where to insert new tabs
    pub new_tab_position: NewTabPosition,
    /// Show tab close button
    pub show_close_button: bool,
    /// Tab title format
    pub title_format: String,
}

impl Default for TabsConfig {
    fn default() -> Self {
        Self {
            show_tab_bar: TabBarVisibility::Always,
            tab_bar_position: TabBarPosition::Top,
            new_tab_position: NewTabPosition::End,
            show_close_button: true,
            title_format: "{title}".into(),
        }
    }
}

/// Tab bar visibility options
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TabBarVisibility {
    #[default]
    Always,
    Multiple,
    Never,
}

/// Tab bar position
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TabBarPosition {
    #[default]
    Top,
    Bottom,
}

/// Position for new tabs
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum NewTabPosition {
    #[default]
    End,
    AfterCurrent,
}

/// Docker mode for sticky tabs
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DockerMode {
    /// Connect to a running container with `docker exec`
    #[default]
    Exec,
    /// Start a new container with `docker run`
    Run,
    /// Start a devcontainer with project/config mounts (like Claude Code/Cursor)
    DevContainer,
}

/// Docker-specific configuration for a sticky tab
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DockerTabConfig {
    /// Docker mode: exec (connect to running container), run (start new container),
    /// or devcontainer (start with project/config mounts)
    pub mode: DockerMode,
    /// Container name or ID (for exec mode)
    pub container: Option<String>,
    /// Image name with optional tag (for run/devcontainer mode)
    pub image: Option<String>,
    /// Shell to use inside the container (default: /bin/sh, or /bin/zsh for devcontainer)
    pub shell: Option<String>,
    /// Additional docker exec/run arguments (e.g., -v, --env)
    #[serde(default)]
    pub docker_args: Vec<String>,
    /// Auto-remove container on exit (run/devcontainer mode, default: true)
    #[serde(default = "default_true")]
    pub auto_remove: bool,
    /// Project directory to mount (devcontainer mode, default: current directory)
    pub project_dir: Option<PathBuf>,
    /// Mount ~/.claude config directory (devcontainer mode, default: true)
    #[serde(default = "default_true")]
    pub mount_claude_config: bool,
    /// Mount ~/.ssh directory for git operations (devcontainer mode, default: false)
    #[serde(default)]
    pub mount_ssh: bool,
    /// Mount ~/.gitconfig (devcontainer mode, default: true)
    #[serde(default = "default_true")]
    pub mount_gitconfig: bool,
    /// Working directory inside the container (default: /workspace)
    pub workdir: Option<String>,
    /// Container name (for devcontainer mode, to allow reconnecting)
    pub container_name: Option<String>,
    /// Run post-start command (e.g., firewall init)
    pub post_start_command: Option<String>,
}

fn default_true() -> bool {
    true
}

/// SSH port forwarding configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SshPortForward {
    /// Local port to bind
    pub local_port: u16,
    /// Remote host (default: localhost)
    #[serde(default = "default_localhost")]
    pub remote_host: String,
    /// Remote port to forward to
    pub remote_port: u16,
}

impl SshPortForward {
    /// Parse port forwards from a comma-separated string.
    ///
    /// Supports two formats:
    /// - `local_port:remote_port` (assumes remote_host is "localhost")
    /// - `local_port:remote_host:remote_port`
    ///
    /// Example: "8080:80,3000:localhost:3000,5432:db.example.com:5432"
    pub fn parse_list(input: &str) -> Vec<SshPortForward> {
        if input.is_empty() {
            return Vec::new();
        }

        input
            .split(',')
            .filter_map(|part| {
                let parts: Vec<&str> = part.trim().split(':').collect();
                match parts.len() {
                    2 => {
                        // local_port:remote_port (assume localhost)
                        let local_port = parts[0].parse().ok()?;
                        let remote_port = parts[1].parse().ok()?;
                        Some(SshPortForward {
                            local_port,
                            remote_host: "localhost".to_string(),
                            remote_port,
                        })
                    }
                    3 => {
                        // local_port:host:remote_port
                        let local_port = parts[0].parse().ok()?;
                        let remote_host = parts[1].to_string();
                        let remote_port = parts[2].parse().ok()?;
                        Some(SshPortForward {
                            local_port,
                            remote_host,
                            remote_port,
                        })
                    }
                    _ => None,
                }
            })
            .collect()
    }
}

fn default_localhost() -> String {
    "localhost".to_string()
}

/// SSH-specific configuration for a sticky tab
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SshTabConfig {
    /// Remote host (hostname or IP address)
    pub host: String,
    /// SSH port (default: 22)
    pub port: Option<u16>,
    /// Username for SSH connection
    pub username: Option<String>,
    /// Path to identity file (private key)
    pub identity_file: Option<PathBuf>,
    /// Local port forwards (-L)
    #[serde(default)]
    pub local_forwards: Vec<SshPortForward>,
    /// Remote port forwards (-R)
    #[serde(default)]
    pub remote_forwards: Vec<SshPortForward>,
    /// Dynamic port forward / SOCKS proxy (-D)
    pub dynamic_forward: Option<u16>,
    /// Enable X11 forwarding (-X)
    #[serde(default)]
    pub x11_forward: bool,
    /// Enable SSH agent forwarding (-A)
    #[serde(default)]
    pub agent_forward: bool,
    /// Request a pseudo-terminal (default: true for interactive)
    #[serde(default = "default_true")]
    pub request_tty: bool,
    /// Remote command to execute (instead of shell)
    pub remote_command: Option<String>,
    /// Additional SSH options (passed as -o key=value)
    #[serde(default)]
    pub options: std::collections::HashMap<String, String>,
    /// Additional raw SSH arguments
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// Jump host / proxy (-J)
    pub jump_host: Option<String>,
}

impl SshTabConfig {
    /// Convert to a native [`ctrm_core::SshConfig`] for the puressh-based PTY
    /// backend. ctrm no longer spawns the system `ssh` binary; SSH tabs open a
    /// native connection instead.
    ///
    /// Prompt callbacks are left unset here; the layer that owns the UI fills
    /// them in so host-key / password / passphrase prompts can be surfaced.
    pub fn to_ssh_config(&self) -> ctrm_core::SshConfig {
        ctrm_core::SshConfig {
            host: self.host.clone(),
            port: self.port.unwrap_or(22),
            username: self.username.clone(),
            identity_files: self.identity_file.clone().into_iter().collect(),
            term: None,
            remote_command: self.remote_command.clone(),
            local_forwards: self
                .local_forwards
                .iter()
                .map(|f| ctrm_core::ssh::LocalForward {
                    local_port: f.local_port,
                    remote_host: f.remote_host.clone(),
                    remote_port: f.remote_port,
                })
                .collect(),
            jump_host: self.jump_host.clone(),
            agent_forward: self.agent_forward,
            x11_forward: self.x11_forward,
            // Interactive shell traffic is small and latency-sensitive; leave
            // compression off here (the gRPC daemon tunnel enables it itself).
            compress: false,
            host_key_prompt: None,
            password_prompt: None,
            passphrase_prompt: None,
        }
    }

    /// Convert to wire-level [`SshParams`] for a daemon `CreateSession` request.
    ///
    /// This is the serializable subset sent to the daemon, which reconstructs a
    /// [`ctrm_core::SshConfig`] on its side.
    pub fn to_ssh_params(&self) -> ctrm_proto::proto::SshParams {
        ctrm_proto::proto::SshParams {
            host: self.host.clone(),
            port: self.port.unwrap_or(22) as u32,
            username: self.username.clone(),
            identity_files: self
                .identity_file
                .as_ref()
                .map(|p| p.to_string_lossy().to_string())
                .into_iter()
                .collect(),
            remote_command: self.remote_command.clone(),
            jump_host: self.jump_host.clone(),
            agent_forward: self.agent_forward,
            x11_forward: self.x11_forward,
            local_forwards: self
                .local_forwards
                .iter()
                .map(|f| ctrm_proto::proto::PortForward {
                    local_port: f.local_port as u32,
                    remote_host: f.remote_host.clone(),
                    remote_port: f.remote_port as u32,
                })
                .collect(),
        }
    }
}

/// Keyboard shortcuts configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ShortcutsConfig {
    pub new_tab: String,
    pub close_tab: String,
    pub split_pane_horizontal: String,
    pub split_pane_vertical: String,
    pub close_pane: String,
    pub focus_pane_left: String,
    pub focus_pane_right: String,
    pub focus_pane_up: String,
    pub focus_pane_down: String,
    pub resize_pane_left: String,
    pub resize_pane_right: String,
    pub resize_pane_up: String,
    pub resize_pane_down: String,
    pub toggle_pane_zoom: String,
    pub broadcast_input: String,
    pub next_tab: String,
    pub prev_tab: String,
    pub new_window: String,
    pub close_window: String,
    pub copy: String,
    pub paste: String,
    pub select_all: String,
    pub zoom_in: String,
    pub zoom_out: String,
    pub zoom_reset: String,
    pub scroll_up: String,
    pub scroll_down: String,
    pub scroll_page_up: String,
    pub scroll_page_down: String,
    pub prompt_previous: String,
    pub prompt_next: String,
    pub preferences: String,
    pub find: String,
    pub find_next: String,
    pub find_previous: String,
    pub reset: String,
    /// Label the URLs and paths on screen and open the chosen one.
    pub hints_open: String,
    /// Same labels; the chosen text goes to the clipboard.
    pub hints_copy: String,
    /// Same labels; the chosen text is typed into the terminal.
    pub hints_paste: String,
}

impl Default for ShortcutsConfig {
    fn default() -> Self {
        Self {
            new_tab: "Ctrl+Shift+T".into(),
            close_tab: "Ctrl+Shift+W".into(),
            split_pane_horizontal: "Ctrl+Shift+Backslash".into(),
            split_pane_vertical: "Ctrl+Shift+Minus".into(),
            close_pane: "Ctrl+Shift+Delete".into(),
            focus_pane_left: "Ctrl+Alt+Left".into(),
            focus_pane_right: "Ctrl+Alt+Right".into(),
            focus_pane_up: "Ctrl+Alt+Up".into(),
            focus_pane_down: "Ctrl+Alt+Down".into(),
            resize_pane_left: "Ctrl+Alt+Shift+Left".into(),
            resize_pane_right: "Ctrl+Alt+Shift+Right".into(),
            resize_pane_up: "Ctrl+Alt+Shift+Up".into(),
            resize_pane_down: "Ctrl+Alt+Shift+Down".into(),
            toggle_pane_zoom: "Ctrl+Shift+Enter".into(),
            broadcast_input: "Ctrl+Shift+Y".into(),
            next_tab: "Ctrl+Tab".into(),
            prev_tab: "Ctrl+Shift+Tab".into(),
            new_window: "Ctrl+Shift+N".into(),
            close_window: "Ctrl+Shift+Q".into(),
            copy: "Ctrl+Shift+C".into(),
            paste: "Ctrl+Shift+V".into(),
            select_all: "Ctrl+Shift+A".into(),
            zoom_in: "Ctrl+Plus".into(),
            zoom_out: "Ctrl+Minus".into(),
            zoom_reset: "Ctrl+0".into(),
            scroll_up: "Shift+PageUp".into(),
            scroll_down: "Shift+PageDown".into(),
            scroll_page_up: "PageUp".into(),
            scroll_page_down: "PageDown".into(),
            prompt_previous: "Ctrl+Shift+Z".into(),
            prompt_next: "Ctrl+Shift+X".into(),
            preferences: "Ctrl+Comma".into(),
            find: "Ctrl+Shift+F".into(),
            find_next: "F3".into(),
            find_previous: "Shift+F3".into(),
            reset: "Ctrl+Shift+R".into(),
            hints_open: "Ctrl+Shift+H".into(),
            hints_copy: "Ctrl+Shift+J".into(),
            hints_paste: "Ctrl+Shift+K".into(),
        }
    }
}

/// Sticky tab configuration (tab template)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StickyTabConfig {
    /// Tab name (also used as unique identifier for the template)
    pub name: String,
    /// Command to run (None = default shell)
    pub command: Option<String>,
    /// Command arguments
    #[serde(default)]
    pub args: Vec<String>,
    /// Working directory
    pub working_directory: Option<PathBuf>,
    /// Git remote URL for the working directory (if set and directory doesn't exist, clone it)
    pub git_remote: Option<String>,
    /// Tab color (hex)
    pub color: Option<String>,
    /// Theme override for this tab (None = use default theme)
    pub theme: Option<String>,
    /// Locked background color (hex) - overrides theme background
    pub background_color: Option<String>,
    /// Keep tab open after process exits
    #[serde(default)]
    pub keep_open: bool,
    /// Unique tab - if true, opening this template focuses existing tab instead of creating new one
    #[serde(default)]
    pub unique: bool,
    /// Environment variables
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Docker-specific configuration (if present, this is a Docker tab)
    pub docker: Option<DockerTabConfig>,
    /// SSH-specific configuration (if present, this is an SSH remote tab)
    pub ssh: Option<SshTabConfig>,
    /// Remote host name (references a `[[remotes]]` entry).
    /// When set, the session runs on the remote ctrmd daemon instead of locally.
    pub remote: Option<String>,
}

impl Default for StickyTabConfig {
    fn default() -> Self {
        Self {
            name: "New Tab".into(),
            command: None,
            args: Vec::new(),
            working_directory: None,
            git_remote: None,
            color: None,
            theme: None,
            background_color: None,
            keep_open: false,
            unique: false,
            env: HashMap::new(),
            docker: None,
            ssh: None,
            remote: None,
        }
    }
}

impl StickyTabConfig {
    /// Create a Claude tab configuration
    pub fn claude() -> Self {
        Self {
            name: "Claude".into(),
            command: Some("claude".into()),
            args: Vec::new(),
            color: Some("#7c3aed".into()),
            keep_open: true,
            unique: true, // Claude tabs are unique by default
            ..Default::default()
        }
    }

    /// Create a Claude continue session tab configuration
    pub fn claude_continue() -> Self {
        Self {
            name: "Claude (Continue)".into(),
            command: Some("claude".into()),
            args: vec!["-c".into()],
            color: Some("#7c3aed".into()),
            keep_open: true,
            unique: true, // Claude tabs are unique by default
            ..Default::default()
        }
    }

    /// Create a Docker exec tab configuration (connect to running container)
    pub fn docker_exec(name: &str, container: &str) -> Self {
        Self {
            name: name.to_string(),
            color: Some("#0db7ed".to_string()), // Docker blue
            keep_open: true,
            docker: Some(DockerTabConfig {
                mode: DockerMode::Exec,
                container: Some(container.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// Create a Docker run tab configuration (start new container from image)
    pub fn docker_run(name: &str, image: &str) -> Self {
        Self {
            name: name.to_string(),
            color: Some("#0db7ed".to_string()), // Docker blue
            docker: Some(DockerTabConfig {
                mode: DockerMode::Run,
                image: Some(image.to_string()),
                auto_remove: true,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// Check if this is a Docker tab
    pub fn is_docker(&self) -> bool {
        self.docker.is_some()
    }

    /// Check if this is an SSH remote tab
    pub fn is_ssh(&self) -> bool {
        self.ssh.is_some()
    }

    /// Get the command and arguments for this sticky tab.
    ///
    /// For Docker tabs, this builds the appropriate docker exec/run command.
    /// For regular tabs, this returns the configured command and args.
    ///
    /// SSH tabs are *not* handled here: they no longer spawn a command (the
    /// system `ssh` binary), but open a native connection via
    /// [`SshTabConfig::to_ssh_config`] / `Pty::connect_ssh`. Callers must check
    /// [`Self::is_ssh`] and route SSH tabs through the native path.
    pub fn get_command_args(&self) -> (Option<String>, Vec<String>) {
        if let Some(ref docker) = self.docker {
            match docker.mode {
                DockerMode::Exec => {
                    let container = docker.container.as_deref().unwrap_or("");
                    let shell = docker.shell.as_deref();
                    let (cmd, args) = crate::docker::build_exec_command(container, shell);
                    (Some(cmd), args)
                }
                DockerMode::Run => {
                    let image = docker.image.as_deref().unwrap_or("");
                    let shell = docker.shell.as_deref();
                    let (cmd, args) = crate::docker::build_run_command(
                        image,
                        shell,
                        docker.auto_remove,
                        &docker.docker_args,
                    );
                    (Some(cmd), args)
                }
                DockerMode::DevContainer => {
                    let (cmd, args) = crate::docker::build_devcontainer_command(docker);
                    (Some(cmd), args)
                }
            }
        } else {
            (self.command.clone(), self.args.clone())
        }
    }

    /// Create a Claude devcontainer tab configuration
    ///
    /// This creates a container with:
    /// - Project directory mounted to /workspace
    /// - ~/.claude mounted for credentials
    /// - ~/.gitconfig mounted for git configuration
    /// - Claude Code pre-installed (using anthropic's devcontainer image)
    pub fn claude_devcontainer(project_dir: Option<PathBuf>) -> Self {
        Self {
            name: "Claude Container".into(),
            color: Some("#7c3aed".into()), // Claude purple
            keep_open: true,
            docker: Some(DockerTabConfig {
                mode: DockerMode::DevContainer,
                image: Some("node:20".into()), // Base image, Claude Code installed via npm
                shell: Some("/bin/bash".into()),
                auto_remove: true,
                project_dir,
                mount_claude_config: true,
                mount_ssh: false,
                mount_gitconfig: true,
                workdir: Some("/workspace".into()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// Create an Ubuntu container tab configuration
    pub fn ubuntu() -> Self {
        Self {
            name: "Ubuntu".into(),
            color: Some("#E95420".into()), // Ubuntu orange
            keep_open: true,
            docker: Some(DockerTabConfig {
                mode: DockerMode::Run,
                image: Some("ubuntu:latest".into()),
                shell: Some("/bin/bash".into()),
                auto_remove: true,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// Create an Alpine container tab configuration
    pub fn alpine() -> Self {
        Self {
            name: "Alpine".into(),
            color: Some("#0D597F".into()), // Alpine blue
            keep_open: true,
            docker: Some(DockerTabConfig {
                mode: DockerMode::Run,
                image: Some("alpine:latest".into()),
                shell: Some("/bin/sh".into()),
                auto_remove: true,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// Create a Node.js container tab configuration
    pub fn nodejs() -> Self {
        Self {
            name: "Node.js".into(),
            color: Some("#339933".into()), // Node.js green
            keep_open: true,
            docker: Some(DockerTabConfig {
                mode: DockerMode::Run,
                image: Some("node:20".into()),
                shell: Some("/bin/bash".into()),
                auto_remove: true,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// Create a Python container tab configuration
    pub fn python() -> Self {
        Self {
            name: "Python".into(),
            color: Some("#3776AB".into()), // Python blue
            keep_open: true,
            docker: Some(DockerTabConfig {
                mode: DockerMode::Run,
                image: Some("python:3.12".into()),
                shell: Some("/bin/bash".into()),
                auto_remove: true,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// Create an SSH remote connection tab configuration
    pub fn ssh(name: &str, host: &str, username: Option<&str>) -> Self {
        Self {
            name: name.to_string(),
            color: Some("#22c55e".into()), // Green for remote connections
            keep_open: true,
            ssh: Some(SshTabConfig {
                host: host.to_string(),
                username: username.map(|s| s.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// Create an SSH with agent forwarding tab configuration
    pub fn ssh_with_agent(name: &str, host: &str, username: Option<&str>) -> Self {
        Self {
            name: name.to_string(),
            color: Some("#22c55e".into()), // Green for remote connections
            keep_open: true,
            ssh: Some(SshTabConfig {
                host: host.to_string(),
                username: username.map(|s| s.to_string()),
                agent_forward: true,
                ..Default::default()
            }),
            ..Default::default()
        }
    }
}

/// Expand shell variables and tilde in a path string.
///
/// Supports:
/// - `~` or `~/...` → home directory
/// - `$VAR` or `${VAR}` → environment variable
fn expand_path(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();

    // Expand ~ at the start
    let home = || std::env::var_os("HOME").map(PathBuf::from);
    let s = if s == "~" {
        home()
            .map(|h| h.to_string_lossy().into_owned())
            .unwrap_or_else(|| s.into_owned())
    } else if let Some(rest) = s.strip_prefix("~/") {
        home()
            .map(|h| format!("{}/{}", h.to_string_lossy(), rest))
            .unwrap_or_else(|| s.into_owned())
    } else {
        s.into_owned()
    };

    // Expand $VAR and ${VAR}
    let mut result = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '$' {
            let braced = chars.peek() == Some(&'{');
            if braced {
                chars.next(); // consume '{'
            }
            let mut var_name = String::new();
            while let Some(&ch) = chars.peek() {
                if braced {
                    if ch == '}' {
                        chars.next();
                        break;
                    }
                } else if !ch.is_ascii_alphanumeric() && ch != '_' {
                    break;
                }
                var_name.push(ch);
                chars.next();
            }
            if let Ok(val) = std::env::var(&var_name) {
                result.push_str(&val);
            } else {
                // Keep original if variable not found
                result.push('$');
                if braced {
                    result.push('{');
                }
                result.push_str(&var_name);
                if braced {
                    result.push('}');
                }
            }
        } else {
            result.push(c);
        }
    }

    PathBuf::from(result)
}

/// Expand path fields in a sticky tab config (working_directory, docker.project_dir, ssh.identity_file)
fn expand_sticky_tab_paths(tab: &mut StickyTabConfig) {
    if let Some(ref wd) = tab.working_directory {
        tab.working_directory = Some(expand_path(wd));
    }
    if let Some(ref mut docker) = tab.docker {
        if let Some(ref pd) = docker.project_dir {
            docker.project_dir = Some(expand_path(pd));
        }
    }
    if let Some(ref mut ssh) = tab.ssh {
        if let Some(ref id) = ssh.identity_file {
            ssh.identity_file = Some(expand_path(id));
        }
    }
}

/// Get the config directory path
pub fn config_dir() -> Option<PathBuf> {
    if let Some(path) = CONFIG_DIR_OVERRIDE.get() {
        return Some(path.clone());
    }
    let dir = ProjectDirs::from("com", "ctrm", "ctrm")?
        .config_dir()
        .to_path_buf();
    // Up to 0.2.0 this program was called cterm. Take its settings over under the new name, so nobody loses them.
    if let Some(old) = ProjectDirs::from("com", "cterm", "cterm") {
        adopt_old_dir(old.config_dir(), &dir);
    }
    Some(dir)
}

/// Move a directory of the former name to the new name, once: only while nothing exists at the new name, so settings
/// written by ctrm are never overwritten. A failure is ignored; ctrm then starts with defaults and the old files stay.
pub(crate) fn adopt_old_dir(old: &Path, new: &Path) {
    if new.symlink_metadata().is_ok() || !old.is_dir() {
        return;
    }
    // Windows nests these (`<name>\<name>\config`), so the parent may not exist yet.
    if let Some(parent) = new.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::rename(old, new);
}

/// Override the process-wide configuration directory before loading any files.
/// Repeating the same value is harmless; changing it after initialization is
/// rejected so one process cannot mix two products' configuration.
pub fn set_config_dir_override(path: PathBuf) -> Result<(), String> {
    if !path.is_absolute() {
        return Err("configuration directory must be an absolute path".to_string());
    }
    if let Some(existing) = CONFIG_DIR_OVERRIDE.get() {
        return if existing == &path {
            Ok(())
        } else {
            Err("configuration directory was already configured differently".to_string())
        };
    }
    CONFIG_DIR_OVERRIDE
        .set(path)
        .map_err(|_| "configuration directory was already configured".to_string())
}

/// Get the config file path
pub fn config_path() -> Option<PathBuf> {
    config_dir().map(|p| p.join("config.toml"))
}

/// Get the sticky tabs file path
pub fn sticky_tabs_path() -> Option<PathBuf> {
    config_dir().map(|p| p.join("sticky_tabs.toml"))
}

/// Get the custom themes directory path
pub fn themes_dir() -> Option<PathBuf> {
    config_dir().map(|p| p.join("themes"))
}

/// Error encountered while reading or parsing a custom theme file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeLoadError {
    pub path: PathBuf,
    pub message: String,
}

impl std::fmt::Display for ThemeLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.message)
    }
}

impl std::error::Error for ThemeLoadError {}

#[derive(Debug, Clone, Copy)]
struct TomlRgb(Rgb);

impl<'de> Deserialize<'de> for TomlRgb {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct TomlRgbVisitor;

        impl<'de> serde::de::Visitor<'de> for TomlRgbVisitor {
            type Value = TomlRgb;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a hex color string like \"#1a1b26\" or an { r, g, b } table")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Rgb::from_hex(value)
                    .map(TomlRgb)
                    .ok_or_else(|| E::custom(format!("invalid hex color '{value}'")))
            }

            fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
            where
                M: serde::de::MapAccess<'de>,
            {
                let mut r: Option<u8> = None;
                let mut g: Option<u8> = None;
                let mut b: Option<u8> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "r" => {
                            if r.is_some() {
                                return Err(serde::de::Error::duplicate_field("r"));
                            }
                            r = Some(map.next_value()?);
                        }
                        "g" => {
                            if g.is_some() {
                                return Err(serde::de::Error::duplicate_field("g"));
                            }
                            g = Some(map.next_value()?);
                        }
                        "b" => {
                            if b.is_some() {
                                return Err(serde::de::Error::duplicate_field("b"));
                            }
                            b = Some(map.next_value()?);
                        }
                        other => {
                            return Err(serde::de::Error::unknown_field(other, &["r", "g", "b"]));
                        }
                    }
                }

                let r = r.ok_or_else(|| serde::de::Error::missing_field("r"))?;
                let g = g.ok_or_else(|| serde::de::Error::missing_field("g"))?;
                let b = b.ok_or_else(|| serde::de::Error::missing_field("b"))?;
                Ok(TomlRgb(Rgb::new(r, g, b)))
            }
        }

        deserializer.deserialize_any(TomlRgbVisitor)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawThemeColors {
    ansi: Option<Vec<TomlRgb>>,
    black: Option<TomlRgb>,
    red: Option<TomlRgb>,
    green: Option<TomlRgb>,
    yellow: Option<TomlRgb>,
    blue: Option<TomlRgb>,
    magenta: Option<TomlRgb>,
    cyan: Option<TomlRgb>,
    white: Option<TomlRgb>,
    bright_black: Option<TomlRgb>,
    bright_red: Option<TomlRgb>,
    bright_green: Option<TomlRgb>,
    bright_yellow: Option<TomlRgb>,
    bright_blue: Option<TomlRgb>,
    bright_magenta: Option<TomlRgb>,
    bright_cyan: Option<TomlRgb>,
    bright_white: Option<TomlRgb>,
    foreground: Option<TomlRgb>,
    background: Option<TomlRgb>,
    cursor: Option<TomlRgb>,
    selection: Option<TomlRgb>,
    selection_background: Option<TomlRgb>,
    #[allow(dead_code)]
    selection_foreground: Option<TomlRgb>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawUiColors {
    tab_bar_background: Option<TomlRgb>,
    tab_active_background: Option<TomlRgb>,
    tab_inactive_background: Option<TomlRgb>,
    tab_active_text: Option<TomlRgb>,
    tab_inactive_text: Option<TomlRgb>,
    border: Option<TomlRgb>,
    scrollbar: Option<TomlRgb>,
    scrollbar_hover: Option<TomlRgb>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawCursorTheme {
    color: Option<TomlRgb>,
    text_color: Option<TomlRgb>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawThemeFile {
    name: Option<String>,
    author: Option<String>,
    colors: RawThemeColors,
    ui: RawUiColors,
    cursor: RawCursorTheme,
}

fn parse_theme_toml(content: &str, fallback_name: &str) -> Result<Theme, String> {
    let raw: RawThemeFile = toml::from_str(content).map_err(|e| e.to_string())?;

    let mut colors = ColorPalette::default_dark();
    if let Some(ansi) = raw.colors.ansi {
        if ansi.len() != 16 {
            return Err(format!(
                "colors.ansi must contain exactly 16 colors, found {}",
                ansi.len()
            ));
        }
        for (i, c) in ansi.into_iter().enumerate() {
            colors.ansi[i] = c.0;
        }
    }

    let named_ansi = [
        raw.colors.black,
        raw.colors.red,
        raw.colors.green,
        raw.colors.yellow,
        raw.colors.blue,
        raw.colors.magenta,
        raw.colors.cyan,
        raw.colors.white,
        raw.colors.bright_black,
        raw.colors.bright_red,
        raw.colors.bright_green,
        raw.colors.bright_yellow,
        raw.colors.bright_blue,
        raw.colors.bright_magenta,
        raw.colors.bright_cyan,
        raw.colors.bright_white,
    ];
    for (i, entry) in named_ansi.into_iter().enumerate() {
        if let Some(c) = entry {
            colors.ansi[i] = c.0;
        }
    }

    if let Some(fg) = raw.colors.foreground {
        colors.foreground = fg.0;
    }
    if let Some(bg) = raw.colors.background {
        colors.background = bg.0;
    }
    if let Some(cursor) = raw.colors.cursor {
        colors.cursor = cursor.0;
    }
    if let Some(sel) = raw.colors.selection_background.or(raw.colors.selection) {
        colors.selection = sel.0;
    }

    let bg = colors.background;
    let luma = u32::from(bg.r) * 299 + u32::from(bg.g) * 587 + u32::from(bg.b) * 114;
    let mut ui = if luma >= 128_000 {
        UiColors::light()
    } else {
        UiColors::dark()
    };
    if let Some(c) = raw.ui.tab_bar_background {
        ui.tab_bar_background = c.0;
    }
    if let Some(c) = raw.ui.tab_active_background {
        ui.tab_active_background = c.0;
    }
    if let Some(c) = raw.ui.tab_inactive_background {
        ui.tab_inactive_background = c.0;
    }
    if let Some(c) = raw.ui.tab_active_text {
        ui.tab_active_text = c.0;
    }
    if let Some(c) = raw.ui.tab_inactive_text {
        ui.tab_inactive_text = c.0;
    }
    if let Some(c) = raw.ui.border {
        ui.border = c.0;
    }
    if let Some(c) = raw.ui.scrollbar {
        ui.scrollbar = c.0;
    }
    if let Some(c) = raw.ui.scrollbar_hover {
        ui.scrollbar_hover = c.0;
    }

    let cursor = CursorTheme {
        color: raw.cursor.color.map(|c| c.0).unwrap_or(colors.cursor),
        text_color: raw
            .cursor
            .text_color
            .map(|c| c.0)
            .unwrap_or(colors.background),
    };

    let name = raw
        .name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_name.to_string());

    Ok(Theme {
        name,
        author: raw.author,
        colors,
        ui,
        cursor,
    })
}

/// Load all custom `*.toml` themes from the given directory.
///
/// Missing directories are treated as empty (no errors). Files that fail to
/// read or parse are recorded in the returned error list rather than failing
/// the entire directory scan.
pub fn load_custom_themes_from_dir(dir: &Path) -> (Vec<(String, Theme)>, Vec<ThemeLoadError>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), Vec::new()),
        Err(e) => {
            return (
                Vec::new(),
                vec![ThemeLoadError {
                    path: dir.to_path_buf(),
                    message: format!("failed to read themes directory: {e}"),
                }],
            );
        }
    };

    let mut paths = Vec::new();
    let mut errors = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => {
                let path = entry.path();
                if path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
                {
                    paths.push(path);
                }
            }
            Err(e) => errors.push(ThemeLoadError {
                path: dir.to_path_buf(),
                message: format!("failed to read directory entry: {e}"),
            }),
        }
    }
    paths.sort();

    let mut themes = Vec::new();
    for path in paths {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("custom")
            .to_string();
        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(e) => {
                errors.push(ThemeLoadError {
                    path,
                    message: format!("failed to read theme file: {e}"),
                });
                continue;
            }
        };
        match parse_theme_toml(&content, &stem) {
            Ok(theme) => themes.push((stem, theme)),
            Err(message) => errors.push(ThemeLoadError { path, message }),
        }
    }

    (themes, errors)
}

/// Load configuration from a specific file path.
pub fn load_config_from_path(path: &Path) -> Result<Config, ConfigError> {
    if !path.exists() {
        return Ok(Config::default());
    }

    let content = std::fs::read_to_string(path)?;
    let mut config: Config = toml::from_str(&content)?;

    // Expand ~ and $VAR in path fields
    if let Some(ref wd) = config.general.working_directory {
        config.general.working_directory = Some(expand_path(wd));
    }

    Ok(config)
}

/// Load configuration from file
pub fn load_config() -> Result<Config, ConfigError> {
    let path = config_path().ok_or(ConfigError::NoConfigDir)?;
    load_config_from_path(&path)
}

/// Resolve the theme from configuration using a specific custom themes directory.
///
/// Parse or I/O errors in `themes/*.toml` are always collected and returned
/// alongside the resolved theme.
pub fn resolve_theme_in_dir(
    config: &Config,
    themes_dir: Option<&Path>,
) -> (Theme, Vec<ThemeLoadError>) {
    let (custom_themes, errors) = match themes_dir {
        Some(dir) => load_custom_themes_from_dir(dir),
        None => (Vec::new(), Vec::new()),
    };

    if let Some(ref custom) = config.appearance.custom_theme {
        return (custom.clone(), errors);
    }

    let theme_id = config.appearance.theme.trim();

    if let Some((_, theme)) = custom_themes.iter().find(|(_, t)| t.name == theme_id) {
        return (theme.clone(), errors);
    }

    if let Some((_, theme)) = custom_themes.iter().find(|(stem, t)| {
        t.name.eq_ignore_ascii_case(theme_id) || stem.eq_ignore_ascii_case(theme_id)
    }) {
        return (theme.clone(), errors);
    }

    let themes = Theme::builtin_themes();
    let resolved = themes
        .into_iter()
        .find(|t| {
            t.name == theme_id
                || matches!(
                    (t.name.as_str(), theme_id),
                    ("Default Dark", "dark")
                        | ("Default Light", "light")
                        | ("Tokyo Night", "tokyo_night")
                        | ("Tokyo Night", "tokyo-night")
                        | ("Dracula", "dracula")
                        | ("Nord", "nord")
                )
        })
        .unwrap_or_else(Theme::dark);

    (resolved, errors)
}

/// Resolve the theme from configuration, returning any custom theme load errors.
pub fn resolve_theme_with_errors(config: &Config) -> (Theme, Vec<ThemeLoadError>) {
    resolve_theme_in_dir(config, themes_dir().as_deref())
}

/// Resolve the theme from configuration.
///
/// Checks custom themes in `themes/*.toml` first, then built-in themes.
/// Handles both short IDs (`"dark"`) and display names (`"Default Dark"`)
/// for backwards compatibility with different config formats.
pub fn resolve_theme(config: &Config) -> Theme {
    let (theme, errors) = resolve_theme_with_errors(config);
    for err in errors {
        log::warn!("Failed to load custom theme: {err}");
    }
    theme
}

/// Save configuration to file
pub fn save_config(config: &Config) -> Result<(), ConfigError> {
    let dir = config_dir().ok_or(ConfigError::NoConfigDir)?;
    std::fs::create_dir_all(&dir)?;

    let path = dir.join("config.toml");
    let content = toml::to_string_pretty(config)?;
    std::fs::write(&path, content)?;

    Ok(())
}

/// Load sticky tabs configuration
pub fn load_sticky_tabs() -> Result<Vec<StickyTabConfig>, ConfigError> {
    let path = sticky_tabs_path().ok_or(ConfigError::NoConfigDir)?;

    if !path.exists() {
        return Ok(Vec::new());
    }

    let content = std::fs::read_to_string(&path)?;

    #[derive(Deserialize)]
    struct StickyTabsFile {
        tabs: Vec<StickyTabConfig>,
    }

    let file: StickyTabsFile = toml::from_str(&content)?;
    let mut tabs = file.tabs;
    for tab in &mut tabs {
        expand_sticky_tab_paths(tab);
    }
    Ok(tabs)
}

/// Save sticky tabs configuration
pub fn save_sticky_tabs(tabs: &[StickyTabConfig]) -> Result<(), ConfigError> {
    let dir = config_dir().ok_or(ConfigError::NoConfigDir)?;
    std::fs::create_dir_all(&dir)?;

    let path = dir.join("sticky_tabs.toml");

    #[derive(Serialize)]
    struct StickyTabsFile<'a> {
        tabs: &'a [StickyTabConfig],
    }

    let file = StickyTabsFile { tabs };
    let content = toml::to_string_pretty(&file)?;
    std::fs::write(&path, content)?;

    Ok(())
}

/// Perform background git pull if config is a git repo.
/// Returns true if config was updated and should be reloaded.
pub fn background_sync() -> bool {
    let Some(dir) = config_dir() else {
        return false;
    };

    if !crate::git_sync::is_git_repo(&dir) {
        return false;
    }

    match crate::git_sync::pull(&dir) {
        Ok(true) => {
            log::info!("Config updated from git remote");
            true
        }
        Ok(false) => {
            log::debug!("Config already up to date with git remote");
            false
        }
        Err(e) => {
            log::warn!("Git pull failed: {}", e);
            false
        }
    }
}

/// Save configuration to file with optional git sync.
/// If sync is true and config dir is a git repo, commits and pushes changes.
pub fn save_config_with_sync(config: &Config, sync: bool) -> Result<(), ConfigError> {
    // Save to file first
    save_config(config)?;

    if sync {
        if let Some(dir) = config_dir() {
            if crate::git_sync::is_git_repo(&dir) {
                if let Err(e) = crate::git_sync::commit_and_push(&dir, "Update configuration") {
                    log::warn!("Failed to sync config to git: {}", e);
                }
            }
        }
    }

    Ok(())
}

/// An external tool shortcut entry for the Tools menu
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolShortcutEntry {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}

impl ToolShortcutEntry {
    /// Execute this shortcut in the given working directory.
    /// Spawns the process detached (stdin/stdout/stderr null).
    pub fn execute(&self, cwd: &Path) -> Result<(), std::io::Error> {
        std::process::Command::new(&self.command)
            .args(&self.args)
            .current_dir(cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        Ok(())
    }
}

/// Get the platform-specific tool shortcuts file path
pub fn tool_shortcuts_path() -> Option<PathBuf> {
    let filename = if cfg!(target_os = "macos") {
        "shortcuts_macos.toml"
    } else if cfg!(target_os = "windows") {
        "shortcuts_windows.toml"
    } else {
        "shortcuts_linux.toml"
    };
    config_dir().map(|p| p.join(filename))
}

/// Return default tool shortcuts for the current platform
pub fn default_tool_shortcuts() -> Vec<ToolShortcutEntry> {
    #[cfg(target_os = "macos")]
    {
        vec![
            ToolShortcutEntry {
                name: "Open in Finder".into(),
                command: "open".into(),
                args: vec![".".into()],
            },
            ToolShortcutEntry {
                name: "Open in Xcode".into(),
                command: "xed".into(),
                args: vec![".".into()],
            },
            ToolShortcutEntry {
                name: "Open in VS Code".into(),
                command: "code".into(),
                args: vec![".".into()],
            },
            ToolShortcutEntry {
                name: "Open in Terminal".into(),
                command: "open".into(),
                args: vec!["-a".into(), "Terminal".into(), ".".into()],
            },
        ]
    }
    #[cfg(target_os = "windows")]
    {
        vec![
            ToolShortcutEntry {
                name: "Open in Explorer".into(),
                command: "explorer".into(),
                args: vec![".".into()],
            },
            ToolShortcutEntry {
                name: "Open in VS Code".into(),
                command: "code".into(),
                args: vec![".".into()],
            },
            ToolShortcutEntry {
                name: "Open in PowerShell".into(),
                command: "powershell".into(),
                args: vec!["-NoExit".into(), "-Command".into(), "cd .".into()],
            },
        ]
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        vec![
            ToolShortcutEntry {
                name: "Open File Manager".into(),
                command: "xdg-open".into(),
                args: vec![".".into()],
            },
            ToolShortcutEntry {
                name: "Open in VS Code".into(),
                command: "code".into(),
                args: vec![".".into()],
            },
            ToolShortcutEntry {
                name: "Open in Terminal".into(),
                command: "x-terminal-emulator".into(),
                args: vec![".".into()],
            },
        ]
    }
}

/// Load tool shortcuts from the platform-specific config file.
/// Returns defaults if the file doesn't exist.
pub fn load_tool_shortcuts() -> Result<Vec<ToolShortcutEntry>, ConfigError> {
    let path = tool_shortcuts_path().ok_or(ConfigError::NoConfigDir)?;

    if !path.exists() {
        return Ok(default_tool_shortcuts());
    }

    let content = std::fs::read_to_string(&path)?;

    #[derive(Deserialize)]
    struct ToolShortcutsFile {
        tools: Vec<ToolShortcutEntry>,
    }

    let file: ToolShortcutsFile = toml::from_str(&content)?;
    Ok(file.tools)
}

/// Save tool shortcuts to the platform-specific config file
pub fn save_tool_shortcuts(tools: &[ToolShortcutEntry]) -> Result<(), ConfigError> {
    let dir = config_dir().ok_or(ConfigError::NoConfigDir)?;
    std::fs::create_dir_all(&dir)?;

    let path = tool_shortcuts_path().ok_or(ConfigError::NoConfigDir)?;

    #[derive(Serialize)]
    struct ToolShortcutsFile<'a> {
        tools: &'a [ToolShortcutEntry],
    }

    let file = ToolShortcutsFile { tools };
    let content = toml::to_string_pretty(&file)?;
    std::fs::write(&path, content)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_directory_is_adopted_once_and_never_overwrites() {
        let temp = tempfile::tempdir().unwrap();
        let (old, new) = (
            temp.path().join("old"),
            temp.path().join("nested").join("new"),
        );
        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("config.toml"), "kept").unwrap();
        adopt_old_dir(&old, &new);
        assert_eq!(
            std::fs::read_to_string(new.join("config.toml")).unwrap(),
            "kept"
        );
        assert!(!old.exists());

        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("config.toml"), "stale").unwrap();
        adopt_old_dir(&old, &new);
        assert_eq!(
            std::fs::read_to_string(new.join("config.toml")).unwrap(),
            "kept"
        );
        assert!(old.exists());
    }

    #[test]
    fn test_default_config() {
        let config = Config::default();
        assert_eq!(config.general.scrollback_lines, 10000);
        assert!(config.general.confirm_close_with_running);
        // Working-directory inheritance is on unless configured off.
        assert!(config.general.tab_inherit_cwd);
        assert!(config.general.split_inherit_cwd);
    }

    #[test]
    fn test_working_directory_inheritance_parses() {
        let config: Config =
            toml::from_str("[general]\ntab_inherit_cwd = false\nsplit_inherit_cwd = false\n")
                .unwrap();
        assert!(!config.general.tab_inherit_cwd);
        assert!(!config.general.split_inherit_cwd);
    }

    #[test]
    fn test_config_serialize() {
        let config = Config::default();
        let serialized = toml::to_string_pretty(&config).unwrap();
        assert!(serialized.contains("[general]"));
        assert!(serialized.contains("[appearance]"));
    }

    #[test]
    fn test_sticky_tab_claude() {
        let tab = StickyTabConfig::claude();
        assert_eq!(tab.name, "Claude");
        assert_eq!(tab.command, Some("claude".into()));
        assert!(tab.keep_open);
    }

    #[test]
    fn test_parse_port_forwards_empty() {
        let forwards = SshPortForward::parse_list("");
        assert!(forwards.is_empty());
    }

    #[test]
    fn test_parse_port_forwards_simple() {
        let forwards = SshPortForward::parse_list("8080:80");
        assert_eq!(forwards.len(), 1);
        assert_eq!(forwards[0].local_port, 8080);
        assert_eq!(forwards[0].remote_host, "localhost");
        assert_eq!(forwards[0].remote_port, 80);
    }

    #[test]
    fn test_parse_port_forwards_with_host() {
        let forwards = SshPortForward::parse_list("5432:db.example.com:5432");
        assert_eq!(forwards.len(), 1);
        assert_eq!(forwards[0].local_port, 5432);
        assert_eq!(forwards[0].remote_host, "db.example.com");
        assert_eq!(forwards[0].remote_port, 5432);
    }

    #[test]
    fn test_parse_port_forwards_multiple() {
        let forwards = SshPortForward::parse_list("8080:80, 3000:localhost:3000");
        assert_eq!(forwards.len(), 2);
        assert_eq!(forwards[0].local_port, 8080);
        assert_eq!(forwards[1].local_port, 3000);
        assert_eq!(forwards[1].remote_host, "localhost");
    }

    #[test]
    fn test_parse_port_forwards_invalid() {
        // Invalid formats should be skipped
        let forwards = SshPortForward::parse_list("invalid,8080:80,too:many:parts:here");
        assert_eq!(forwards.len(), 1);
        assert_eq!(forwards[0].local_port, 8080);
    }

    // SSH config conversion tests (native puressh backend)
    #[test]
    fn test_ssh_to_config_basic() {
        let ssh = SshTabConfig {
            host: "example.com".to_string(),
            ..Default::default()
        };
        let cfg = ssh.to_ssh_config();
        assert_eq!(cfg.host, "example.com");
        // Unset port maps to the SSH default.
        assert_eq!(cfg.port, 22);
        assert!(cfg.username.is_none());
    }

    #[test]
    fn test_ssh_to_config_with_username() {
        let ssh = SshTabConfig {
            host: "example.com".to_string(),
            username: Some("admin".to_string()),
            ..Default::default()
        };
        let cfg = ssh.to_ssh_config();
        // Username stays a distinct field; no `user@host` string-building.
        assert_eq!(cfg.username, Some("admin".to_string()));
        assert_eq!(cfg.host, "example.com");
    }

    #[test]
    fn test_ssh_to_config_with_port() {
        let ssh = SshTabConfig {
            host: "example.com".to_string(),
            port: Some(2222),
            ..Default::default()
        };
        assert_eq!(ssh.to_ssh_config().port, 2222);
    }

    #[test]
    fn test_ssh_to_config_with_identity() {
        let ssh = SshTabConfig {
            host: "example.com".to_string(),
            identity_file: Some(PathBuf::from("/home/user/.ssh/id_rsa")),
            ..Default::default()
        };
        let cfg = ssh.to_ssh_config();
        assert_eq!(
            cfg.identity_files,
            vec![PathBuf::from("/home/user/.ssh/id_rsa")]
        );
    }

    #[test]
    fn test_ssh_to_config_flags_and_jump() {
        let ssh = SshTabConfig {
            host: "internal.example.com".to_string(),
            x11_forward: true,
            agent_forward: true,
            jump_host: Some("bastion.example.com".to_string()),
            remote_command: Some("ls -la".to_string()),
            ..Default::default()
        };
        let cfg = ssh.to_ssh_config();
        assert!(cfg.x11_forward);
        assert!(cfg.agent_forward);
        assert_eq!(cfg.jump_host, Some("bastion.example.com".to_string()));
        assert_eq!(cfg.remote_command, Some("ls -la".to_string()));
    }

    // StickyTabConfig tests
    #[test]
    fn test_sticky_tab_docker_exec() {
        let tab = StickyTabConfig::docker_exec("My Container", "container-name");
        assert_eq!(tab.name, "My Container");
        assert!(tab.is_docker());
        assert!(!tab.is_ssh());
        let docker = tab.docker.unwrap();
        assert_eq!(docker.mode, DockerMode::Exec);
        assert_eq!(docker.container, Some("container-name".to_string()));
    }

    #[test]
    fn test_sticky_tab_docker_run() {
        let tab = StickyTabConfig::docker_run("Ubuntu Test", "ubuntu:22.04");
        assert_eq!(tab.name, "Ubuntu Test");
        assert!(tab.is_docker());
        let docker = tab.docker.unwrap();
        assert_eq!(docker.mode, DockerMode::Run);
        assert_eq!(docker.image, Some("ubuntu:22.04".to_string()));
        assert!(docker.auto_remove);
    }

    #[test]
    fn test_sticky_tab_ssh() {
        let tab = StickyTabConfig::ssh("Production", "prod.example.com", Some("deploy"));
        assert_eq!(tab.name, "Production");
        assert!(tab.is_ssh());
        assert!(!tab.is_docker());
        let ssh = tab.ssh.unwrap();
        assert_eq!(ssh.host, "prod.example.com");
        assert_eq!(ssh.username, Some("deploy".to_string()));
    }

    #[test]
    fn test_sticky_tab_ssh_with_agent() {
        let tab = StickyTabConfig::ssh_with_agent("Server", "server.example.com", None);
        let ssh = tab.ssh.unwrap();
        assert!(ssh.agent_forward);
    }

    #[test]
    fn test_get_command_args_regular() {
        let tab = StickyTabConfig {
            command: Some("/bin/bash".to_string()),
            args: vec!["-c".to_string(), "echo hello".to_string()],
            ..Default::default()
        };
        let (cmd, args) = tab.get_command_args();
        assert_eq!(cmd, Some("/bin/bash".to_string()));
        assert_eq!(args, vec!["-c", "echo hello"]);
    }

    #[test]
    fn test_get_command_args_default_shell() {
        let tab = StickyTabConfig::default();
        let (cmd, args) = tab.get_command_args();
        assert!(cmd.is_none());
        assert!(args.is_empty());
    }

    #[test]
    fn test_ssh_tab_uses_native_config_not_command() {
        // SSH tabs no longer spawn the `ssh` binary: get_command_args does not
        // produce a command for them; the native SshConfig is used instead.
        let tab = StickyTabConfig::ssh("Test", "example.com", Some("user"));
        assert!(tab.is_ssh());
        let (cmd, args) = tab.get_command_args();
        assert!(cmd.is_none());
        assert!(args.is_empty());

        let cfg = tab.ssh.as_ref().unwrap().to_ssh_config();
        assert_eq!(cfg.host, "example.com");
        assert_eq!(cfg.username, Some("user".to_string()));
    }

    #[test]
    fn test_sticky_tab_claude_continue() {
        let tab = StickyTabConfig::claude_continue();
        assert_eq!(tab.name, "Claude (Continue)");
        assert_eq!(tab.command, Some("claude".to_string()));
        assert_eq!(tab.args, vec!["-c"]);
        assert!(tab.unique);
    }

    #[test]
    fn test_sticky_tab_ubuntu() {
        let tab = StickyTabConfig::ubuntu();
        assert_eq!(tab.name, "Ubuntu");
        let docker = tab.docker.unwrap();
        assert_eq!(docker.image, Some("ubuntu:latest".to_string()));
        assert_eq!(docker.shell, Some("/bin/bash".to_string()));
    }

    #[test]
    fn test_sticky_tab_alpine() {
        let tab = StickyTabConfig::alpine();
        assert_eq!(tab.name, "Alpine");
        let docker = tab.docker.unwrap();
        assert_eq!(docker.image, Some("alpine:latest".to_string()));
        assert_eq!(docker.shell, Some("/bin/sh".to_string()));
    }

    #[test]
    fn test_docker_mode_default() {
        let mode = DockerMode::default();
        assert_eq!(mode, DockerMode::Exec);
    }

    #[test]
    fn test_cursor_style_default() {
        let style = CursorStyleConfig::default();
        assert!(matches!(style, CursorStyleConfig::Block));
    }

    #[test]
    fn test_tab_bar_visibility_default() {
        let visibility = TabBarVisibility::default();
        assert!(matches!(visibility, TabBarVisibility::Always));
    }

    #[test]
    fn test_default_tool_shortcuts_not_empty() {
        let shortcuts = default_tool_shortcuts();
        assert!(!shortcuts.is_empty());
        // First entry should always have a name and command
        assert!(!shortcuts[0].name.is_empty());
        assert!(!shortcuts[0].command.is_empty());
    }

    #[test]
    fn test_tool_shortcut_serialize() {
        let shortcut = ToolShortcutEntry {
            name: "Test".into(),
            command: "echo".into(),
            args: vec!["hello".into()],
        };
        let serialized = toml::to_string(&shortcut).unwrap();
        assert!(serialized.contains("name = \"Test\""));
        assert!(serialized.contains("command = \"echo\""));
    }

    #[test]
    fn test_tool_shortcut_deserialize() {
        let toml_str = r#"
            [[tools]]
            name = "Open Finder"
            command = "open"
            args = ["."]
        "#;

        #[derive(Deserialize)]
        struct File {
            tools: Vec<ToolShortcutEntry>,
        }

        let file: File = toml::from_str(toml_str).unwrap();
        assert_eq!(file.tools.len(), 1);
        assert_eq!(file.tools[0].name, "Open Finder");
        assert_eq!(file.tools[0].command, "open");
        assert_eq!(file.tools[0].args, vec!["."]);
    }

    #[test]
    fn test_tool_shortcut_deserialize_no_args() {
        let toml_str = r#"
            name = "Test"
            command = "ls"
        "#;

        let entry: ToolShortcutEntry = toml::from_str(toml_str).unwrap();
        assert_eq!(entry.name, "Test");
        assert_eq!(entry.command, "ls");
        assert!(entry.args.is_empty());
    }

    #[test]
    fn test_transfer_config_defaults_to_todays_behavior() {
        let config = TransferConfig::default();
        assert_eq!(config.bypass_password, None);
        assert_eq!(config.effective_password(), None);
        assert_eq!(config.send, None);
        assert_eq!(config.receive, None);
        let direction = crate::kitty_file_transfer::TtyTransferDirection::Send;
        assert_eq!(config.resolve(direction), TransferConsentMode::Ask);
        assert!(!config.is_explicit_allow(direction));
        let direction = crate::kitty_file_transfer::TtyTransferDirection::Receive;
        assert_eq!(config.resolve(direction), TransferConsentMode::Ask);
        assert!(!config.is_explicit_allow(direction));
        // A fresh top-level config carries the same defaults.
        let top = Config::default();
        assert_eq!(top.transfer.effective_password(), None);
        assert_eq!(
            top.transfer
                .resolve(crate::kitty_file_transfer::TtyTransferDirection::Send),
            TransferConsentMode::Ask
        );
    }

    #[test]
    fn test_transfer_config_parses_explicit_values() {
        let toml_str = r#"
            [transfer]
            bypass_password = "s3cret"
            send = "allow"
            receive = "deny"
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.transfer.effective_password(), Some("s3cret"));
        assert!(config
            .transfer
            .is_explicit_allow(crate::kitty_file_transfer::TtyTransferDirection::Send));
        assert_eq!(
            config
                .transfer
                .resolve(crate::kitty_file_transfer::TtyTransferDirection::Receive),
            TransferConsentMode::Deny
        );
    }

    #[test]
    fn test_transfer_config_invalid_values_fail_closed_to_ask() {
        for invalid in [
            "",
            "Ask ",
            "ALLOW",
            "Allow",
            "DENY",
            "sometimes",
            "yes",
            "123",
        ] {
            let parsed = TransferConsentMode::parse(invalid);
            let expected = match invalid.trim().to_ascii_lowercase().as_str() {
                "allow" => TransferConsentMode::Allow,
                "deny" => TransferConsentMode::Deny,
                _ => TransferConsentMode::Ask,
            };
            assert_eq!(parsed, expected, "input {invalid:?}");
        }
        // Invalid words in a real file resolve to ask instead of erroring.
        let toml_str = r#"
            [transfer]
            send = "sometimes"
            receive = "yes please"
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.transfer.send, Some(TransferConsentMode::Ask));
        assert_eq!(config.transfer.receive, Some(TransferConsentMode::Ask));
        assert!(!config
            .transfer
            .is_explicit_allow(crate::kitty_file_transfer::TtyTransferDirection::Send));
        // A file without a [transfer] table behaves like the default.
        let config: Config = toml::from_str("[general]\n").unwrap();
        assert_eq!(config.transfer.effective_password(), None);
        assert_eq!(config.transfer.send, None);
    }

    #[test]
    fn test_transfer_config_empty_password_counts_as_unset() {
        let toml_str = r#"
            [transfer]
            bypass_password = ""
            send = "allow"
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.transfer.effective_password(), None);
        // Explicit allow is still recorded (the evaluation seam additionally
        // requires a password before it can auto-approve).
        assert!(config
            .transfer
            .is_explicit_allow(crate::kitty_file_transfer::TtyTransferDirection::Send));
    }

    #[test]
    fn test_transfer_config_round_trip_preserves_modes() {
        let config = TransferConfig {
            bypass_password: Some("s3cret".into()),
            send: Some(TransferConsentMode::Allow),
            receive: Some(TransferConsentMode::Deny),
        };
        let serialized = toml::to_string_pretty(&config).unwrap();
        assert!(serialized.contains("send = \"allow\""));
        assert!(serialized.contains("receive = \"deny\""));
        let parsed: TransferConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(parsed.send, Some(TransferConsentMode::Allow));
        assert_eq!(parsed.receive, Some(TransferConsentMode::Deny));
        assert_eq!(parsed.effective_password(), Some("s3cret"));
        // No password serializes without a password key.
        let serialized = toml::to_string_pretty(&TransferConfig::default()).unwrap();
        assert!(!serialized.contains("bypass_password"));
    }

    #[test]
    fn test_notification_config_defaults_to_allow_all() {
        let config = NotificationConfig::default();
        assert!(config.is_allow_all());
        assert!(config.to_filter().is_allow_all());
        // A fresh top-level config and a file without a [notifications]
        // table both behave like today (everything delivers).
        let top = Config::default();
        assert!(top.notifications.is_allow_all());
        let parsed: Config = toml::from_str("[general]\n").unwrap();
        assert!(parsed.notifications.is_allow_all());
        assert!(parsed.notifications.to_filter().is_allow_all());
    }

    #[test]
    fn test_notification_config_parses_explicit_lists() {
        let toml_str = r#"
            [notifications]
            allow_apps = ["myapp", "ci"]
            deny_apps = ["spammy"]
            allow_types = ["email"]
            deny_types = ["marketing"]
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.notifications.allow_apps, vec!["myapp", "ci"]);
        assert_eq!(config.notifications.deny_apps, vec!["spammy"]);
        let filter = config.notifications.to_filter();
        assert!(!filter.is_allow_all());
        assert!(filter.allows(Some("myapp"), &["email".to_owned()]));
        assert!(!filter.allows(Some("spammy"), &["email".to_owned()]));
        assert!(!filter.allows(Some("myapp"), &["marketing".to_owned()]));
        assert!(!filter.allows(Some("other"), &["email".to_owned()]));
        assert!(!filter.allows(None, &[]));
    }

    #[test]
    fn test_notification_config_normalizes_entries() {
        let toml_str = r#"
            [notifications]
            allow_apps = ["  myapp  ", "", "   "]
            deny_types = ["marketing"]
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();
        let filter = config.notifications.to_filter();
        assert_eq!(filter.allow_apps, vec!["myapp"]);
        assert_eq!(filter.deny_types, vec!["marketing"]);
        assert!(filter.allows(Some("myapp"), &[]));
        // A typeless notification passes the (empty) type dimension here.
        assert!(!filter.allows(Some("other"), &[]));
    }

    #[test]
    fn test_notification_config_compiles_filter_rules() {
        let toml_str = r#"
            [notifications]
            filter_rules = ["body:secret", "hello", "", "   "]
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();
        // The invalid rule is logged and ignored; blanks are skipped.
        let filter = config.notifications.to_filter();
        assert_eq!(
            filter
                .filter_rules
                .iter()
                .map(|rule| rule.source.as_str())
                .collect::<Vec<_>>(),
            ["body:secret"]
        );
        assert!(!filter.is_allow_all());
        assert!(!filter.allows_full(Some("ci"), &[], "build", "a secret note"));
        assert!(filter.allows_full(Some("ci"), &[], "build", "all green"));
    }

    #[test]
    fn test_notification_config_round_trip() {
        let config = NotificationConfig {
            allow_apps: vec!["myapp".into()],
            deny_apps: vec![],
            allow_types: vec!["email".into()],
            deny_types: vec![],
            filter_rules: vec!["body:secret".into()],
            command_finished: true,
            command_finished_min_secs: 10,
            command_finished_only_unfocused: false,
        };
        let serialized = toml::to_string_pretty(&config).unwrap();
        assert!(serialized.contains("allow_apps"));
        assert!(serialized.contains("command_finished"));
        let parsed: NotificationConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(parsed, config);
        let policy = parsed.to_command_finish_policy();
        assert!(policy.enabled);
        assert_eq!(policy.min_duration, std::time::Duration::from_secs(10));
        assert!(!policy.only_when_unfocused);
    }

    #[test]
    fn test_partial_font_config_uses_defaults() {
        let parsed: Config = toml::from_str(
            r#"
[appearance.font]
family = "Adwaita Mono"
size = 13
"#,
        )
        .unwrap();
        assert_eq!(parsed.appearance.font.family, "Adwaita Mono");
        assert_eq!(parsed.appearance.font.size, 13.0);
        assert!(parsed.appearance.font.ligatures);
        assert_eq!(parsed.appearance.font.line_height, 1.0);
        assert_eq!(parsed.appearance.font.letter_spacing, 0.0);
    }

    #[test]
    fn test_custom_theme_hex_format_resolves_by_name_and_stem() {
        let dir = tempfile::tempdir().unwrap();
        let theme_path = dir.path().join("my-ocean.toml");
        std::fs::write(
            &theme_path,
            r##"
name = "My Ocean"

[colors]
black = "#010203"
red = "#cc0000"
green = "#00cc00"
yellow = "#cccc00"
blue = "#0000cc"
magenta = "#cc00cc"
cyan = "#00cccc"
white = "#cccccc"
bright_black = "#555555"
bright_red = "#ff0000"
bright_green = "#00ff00"
bright_yellow = "#ffff00"
bright_blue = "#0000ff"
bright_magenta = "#ff00ff"
bright_cyan = "#00ffff"
bright_white = "#ffffff"
background = "#102030"
foreground = "#d0e0f0"
cursor = "#f0e0d0"
selection_background = "#334455"
selection_foreground = "#ffffff"
"##,
        )
        .unwrap();

        let mut config = Config::default();
        config.appearance.theme = "My Ocean".into();
        let (theme, errors) = resolve_theme_in_dir(&config, Some(dir.path()));
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        assert_eq!(theme.name, "My Ocean");
        assert_eq!(theme.colors.background, Rgb::new(0x10, 0x20, 0x30));
        assert_eq!(theme.colors.foreground, Rgb::new(0xd0, 0xe0, 0xf0));
        assert_eq!(theme.colors.cursor, Rgb::new(0xf0, 0xe0, 0xd0));
        assert_eq!(theme.colors.selection, Rgb::new(0x33, 0x44, 0x55));
        assert_eq!(theme.colors.ansi[0], Rgb::new(0x01, 0x02, 0x03));
        assert_eq!(theme.colors.ansi[15], Rgb::new(0xff, 0xff, 0xff));
        assert_eq!(theme.cursor.color, Rgb::new(0xf0, 0xe0, 0xd0));
        assert_eq!(theme.cursor.text_color, Rgb::new(0x10, 0x20, 0x30));

        // Match by file stem (case-insensitive)
        config.appearance.theme = "MY-OCEAN".into();
        let (by_stem, errors) = resolve_theme_in_dir(&config, Some(dir.path()));
        assert!(errors.is_empty());
        assert_eq!(by_stem.name, "My Ocean");
    }

    #[test]
    fn test_custom_theme_rgb_table_format_parses_repo_example() {
        let dir = tempfile::tempdir().unwrap();
        let repo_theme =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/themes/tokyo_night.toml");
        let content = std::fs::read_to_string(repo_theme).unwrap();
        std::fs::write(dir.path().join("custom_tokyo.toml"), content).unwrap();

        let mut config = Config::default();
        config.appearance.theme = "custom_tokyo".into();
        let (theme, errors) = resolve_theme_in_dir(&config, Some(dir.path()));
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        assert_eq!(theme.name, "Tokyo Night");
        assert_eq!(theme.author.as_deref(), Some("folke"));
        assert_eq!(theme.colors.background, Rgb::new(26, 27, 38));
        assert_eq!(theme.colors.ansi[0], Rgb::new(21, 22, 30));
        assert_eq!(theme.colors.ansi[15], Rgb::new(192, 202, 245));
        assert_eq!(theme.colors.selection, Rgb::new(40, 59, 97));
        assert_eq!(theme.ui.border, Rgb::new(40, 40, 64));
        assert_eq!(theme.cursor.text_color, Rgb::new(26, 27, 38));
    }

    #[test]
    fn test_custom_theme_errors_are_reported_and_fall_back() {
        let dir = tempfile::tempdir().unwrap();
        let bad_syntax = dir.path().join("a_syntax.toml");
        let bad_hex = dir.path().join("b_hex.toml");
        let bad_ansi = dir.path().join("c_ansi.toml");

        std::fs::write(&bad_syntax, "name = [unclosed").unwrap();
        std::fs::write(&bad_hex, "[colors]\nbackground = \"#zzzzzz\"\n").unwrap();
        std::fs::write(&bad_ansi, "[colors]\nansi = [{ r = 0, g = 0, b = 0 }]\n").unwrap();

        let mut config = Config::default();
        config.appearance.theme = "nord".into();
        let (theme, errors) = resolve_theme_in_dir(&config, Some(dir.path()));
        assert_eq!(theme.name, "Nord");
        assert_eq!(errors.len(), 3, "expected 3 errors, got: {errors:?}");
        assert_eq!(errors[0].path, bad_syntax);
        assert_eq!(errors[1].path, bad_hex);
        assert!(errors[1].message.contains("invalid hex color"));
        assert_eq!(errors[2].path, bad_ansi);
        assert!(errors[2].message.contains("16 colors"));
    }

    #[test]
    fn test_missing_themes_dir_produces_no_errors() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        let mut config = Config::default();
        config.appearance.theme = "dracula".into();
        let (theme, errors) = resolve_theme_in_dir(&config, Some(&missing));
        assert!(errors.is_empty());
        assert_eq!(theme.name, "Dracula");
    }

    #[test]
    fn test_documented_appearance_example_parses() {
        let parsed: Config = toml::from_str(
            r#"
[appearance]
theme = "Tokyo Night"
cursor_style = "underline"
cursor_blink = false

[appearance.font]
family = "JetBrains Mono"
size = 12
"#,
        )
        .unwrap();
        assert_eq!(parsed.appearance.theme, "Tokyo Night");
        assert_eq!(parsed.appearance.cursor_style, CursorStyleConfig::Underline);
        assert!(!parsed.appearance.cursor_blink);
        assert_eq!(parsed.appearance.font.family, "JetBrains Mono");
        assert_eq!(parsed.appearance.font.size, 12.0);
    }

    #[test]
    fn test_tab_bar_settings_parse() {
        for (raw, expected) in [
            ("always", TabBarVisibility::Always),
            ("multiple", TabBarVisibility::Multiple),
            ("never", TabBarVisibility::Never),
        ] {
            let parsed: Config =
                toml::from_str(&format!("[tabs]\nshow_tab_bar = \"{raw}\"\n")).unwrap();
            assert_eq!(parsed.tabs.show_tab_bar, expected);
        }
        for (raw, expected) in [
            ("top", TabBarPosition::Top),
            ("bottom", TabBarPosition::Bottom),
        ] {
            let parsed: Config =
                toml::from_str(&format!("[tabs]\ntab_bar_position = \"{raw}\"\n")).unwrap();
            assert_eq!(parsed.tabs.tab_bar_position, expected);
        }
    }

    #[test]
    fn test_partial_custom_theme_colors_uses_defaults() {
        use ctrm_core::color::{ColorPalette, Rgb};

        let parsed: Config = toml::from_str(
            r#"
[appearance.custom_theme.colors]
foreground = { r = 1, g = 2, b = 3 }
"#,
        )
        .unwrap();
        let colors = parsed
            .appearance
            .custom_theme
            .expect("custom_theme should be present")
            .colors;
        let default = ColorPalette::default();
        assert_eq!(colors.foreground, Rgb::new(1, 2, 3));
        assert_eq!(colors.background, default.background);
        assert_eq!(colors.cursor, default.cursor);
        assert_eq!(colors.selection, default.selection);
        assert_eq!(colors.ansi, default.ansi);
    }

    #[test]
    fn test_on_window_close_defaults_parses_and_roundtrips() {
        let default_cfg = Config::default();
        assert_eq!(
            default_cfg.general.on_window_close,
            WindowCloseBehavior::Keep
        );

        let keep_cfg: Config = toml::from_str("[general]\non_window_close = \"keep\"\n").unwrap();
        assert_eq!(keep_cfg.general.on_window_close, WindowCloseBehavior::Keep);

        let end_cfg: Config = toml::from_str("[general]\non_window_close = \"end\"\n").unwrap();
        assert_eq!(end_cfg.general.on_window_close, WindowCloseBehavior::End);

        let serialized = toml::to_string(&end_cfg).unwrap();
        assert!(serialized.contains("on_window_close = \"end\""));
        let reparsed: Config = toml::from_str(&serialized).unwrap();
        assert_eq!(reparsed.general.on_window_close, WindowCloseBehavior::End);

        assert_eq!(
            effective_window_close_behavior(WindowCloseBehavior::Keep, false),
            WindowCloseBehavior::Keep
        );
        assert_eq!(
            effective_window_close_behavior(WindowCloseBehavior::End, false),
            WindowCloseBehavior::End
        );
        assert_eq!(
            effective_window_close_behavior(WindowCloseBehavior::Keep, true),
            WindowCloseBehavior::End
        );
    }
}
