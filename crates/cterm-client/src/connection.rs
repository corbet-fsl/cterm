//! DaemonConnection - manages connection to a ctermd instance

use crate::error::{ClientError, Result};
use crate::session::SessionHandle;
use crate::socket;
use cterm_proto::proto::terminal_service_client::TerminalServiceClient;
use cterm_proto::proto::*;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use tokio::sync::Mutex;
use tonic::transport::Channel;

/// Repository and forge host for downloading ctermd releases.
#[cfg(unix)]
const CTERM_REPOSITORY: &str = "corbet-fsl/cterm";
#[cfg(unix)]
const CTERM_FORGE_HOST: &str = "git.corbet.ch";
/// The name the forge itself puts into download URLs.
#[cfg(unix)]
const CTERM_FORGE_DOWNLOAD_HOST: &str = "forge.corbet.ch";

/// Max time to establish the HTTP/2 transport to the daemon. A wedged daemon can
/// accept the socket connection (the listen backlog is kernel-side) yet never
/// complete the HTTP/2 settings exchange, so this guards the transport handshake.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Max time to wait for the daemon to answer the Handshake RPC. The handler is
/// trivial (no I/O), so a healthy daemon replies in milliseconds; a larger budget
/// only tolerates a cold/loaded daemon. Without this, a deadlocked daemon makes the
/// client hang forever at startup.
const HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Parse an SSH host string, extracting an optional port suffix.
///
/// Accepts `user@host:port`, `host:port`, `user@host`, or `host`.
/// Returns the SSH destination (without port) and the port if present.
#[cfg(unix)]
fn parse_ssh_host(input: &str) -> (String, Option<u16>) {
    // Check for user@host:port or host:port
    // The port is the part after the last colon, but only if it parses as u16
    if let Some(colon_pos) = input.rfind(':') {
        let maybe_port = &input[colon_pos + 1..];
        if let Ok(port) = maybe_port.parse::<u16>() {
            let dest = &input[..colon_pos];
            return (dest.to_string(), Some(port));
        }
    }
    (input.to_string(), None)
}

/// Generate a shell script that finds ctermd on the remote host, installs it
/// if needed, starts the daemon, and prints the socket path on stdout.
///
/// The script:
/// 1. Checks if `ctermd` is in PATH or at `~/.local/bin/ctermd`
/// 2. If found, checks if daemon is already running (socket exists) — if so, just prints path
/// 3. If binary not found, detects the platform and downloads the newest Forgejo release
///    that provides an archive for this platform, verified against `SHA256SUMS`
/// 4. Starts the daemon (daemonizes, returns immediately)
/// 5. Prints the socket path
#[cfg(unix)]
fn remote_setup_script() -> String {
    format!(
        r#"set -e
CTERMD=""
if command -v ctermd >/dev/null 2>&1; then
  CTERMD=$(command -v ctermd)
elif [ -x "$HOME/.local/bin/ctermd" ]; then
  CTERMD="$HOME/.local/bin/ctermd"
fi
if [ -n "$CTERMD" ]; then
  SOCK=$("$CTERMD" --print-socket-path 2>/dev/null || echo "")
  if [ -n "$SOCK" ] && [ -S "$SOCK" ]; then
    echo "$SOCK"
    exit 0
  fi
fi
if [ -z "$CTERMD" ]; then
  ARCH=$(uname -m)
  case "$(uname -s)" in
    Linux) case "$ARCH" in
      x86_64) PLATFORM=linux-x86_64;;
      aarch64) PLATFORM=linux-arm64;;
      *) echo "Unsupported architecture: $ARCH" >&2; exit 1;; esac;;
    Darwin) case "$ARCH" in
      arm64|aarch64) PLATFORM=macos-arm64;;
      x86_64) PLATFORM=macos-x86_64;;
      *) echo "Unsupported architecture: $ARCH" >&2; exit 1;; esac;;
    *) echo "Unsupported OS: $(uname -s)" >&2; exit 1;;
  esac
  fetch() {{
    if command -v curl >/dev/null 2>&1; then
      curl -fsSL "$1"
    elif command -v wget >/dev/null 2>&1; then
      wget -qO- "$1"
    else
      echo "curl or wget required to install ctermd" >&2
      exit 1
    fi
  }}
  select_release() {{
    PLAT="$1"
    if command -v jq >/dev/null 2>&1; then
      jq -r --arg plat "$PLAT" '
        [ .[]?
          | select((.draft // false) == false and (.prerelease // false) == false)
          | (.tag_name // "") as $tag
          | select($tag | test("^v[0-9]+\\.[0-9]+\\.[0-9]+$"))
          | ($tag | ltrimstr("v")) as $ver
          | ("ctermd-v" + $ver + "-" + $plat) as $stem
          | ($stem + ".tar.gz") as $file
          | ([.assets[]? | select(.name == $file) | .browser_download_url // empty][0]) as $url
          | ([.assets[]? | select(.name == "SHA256SUMS") | .browser_download_url // empty][0]) as $sum
          | select($url != null and $url != "" and $sum != null and $sum != "")
          | {{ ver: ($ver | split(".") | map(tonumber)), stem: $stem, url: $url, sum: $sum }}
        ]
        | sort_by(.ver)
        | last
        | if . then "\(.stem)\t\(.url)\t\(.sum)" else empty end
      '
    elif command -v python3 >/dev/null 2>&1; then
      python3 -c '
import json, re, sys
plat = sys.argv[1]
best = None
for rel in json.load(sys.stdin) or []:
    if rel.get("draft") or rel.get("prerelease"):
        continue
    tag = rel.get("tag_name") or ""
    m = re.match(r"^v([0-9]+)\.([0-9]+)\.([0-9]+)$", tag)
    if not m:
        continue
    ver = tuple(int(x) for x in m.groups())
    vstr = f"{{ver[0]}}.{{ver[1]}}.{{ver[2]}}"
    stem = f"ctermd-v{{vstr}}-{{plat}}"
    fname = f"{{stem}}.tar.gz"
    assets = {{a.get("name"): a.get("browser_download_url", "") for a in (rel.get("assets") or [])}}
    url = assets.get(fname, "")
    surl = assets.get("SHA256SUMS", "")
    if url and surl and (best is None or ver > best[0]):
        best = (ver, stem, url, surl)
if best:
    print(f"{{best[1]}}\t{{best[2]}}\t{{best[3]}}")
' "$PLAT"
    else
      awk -v plat="$PLAT" '
        function unescape(s,    out, i, c, n) {{
          out = ""
          n = length(s)
          for (i = 1; i <= n; i++) {{
            c = substr(s, i, 1)
            if (c == "\\" && i < n) {{
              i++
              c = substr(s, i, 1)
              if (c == "n") out = out "\n"
              else if (c == "r") out = out "\r"
              else if (c == "t") out = out "\t"
              else out = out c
            }} else {{
              out = out c
            }}
          }}
          return out
        }}
        function reset_rel() {{
          rel_tag = ""
          rel_draft = 0
          rel_pre = 0
          split("", rel_urls)
        }}
        function finish_rel(    vstr, parts, maj, min, pat, stem, fname, url, surl, better) {{
          if (rel_draft || rel_pre) return
          if (rel_tag !~ /^v[0-9]+\.[0-9]+\.[0-9]+$/) return
          vstr = substr(rel_tag, 2)
          split(vstr, parts, ".")
          maj = parts[1] + 0
          min = parts[2] + 0
          pat = parts[3] + 0
          stem = "ctermd-v" vstr "-" plat
          fname = stem ".tar.gz"
          url = rel_urls[fname]
          surl = rel_urls["SHA256SUMS"]
          if (url == "" || surl == "") return
          better = 0
          if (!have_best) better = 1
          else if (maj > best_maj) better = 1
          else if (maj == best_maj && min > best_min) better = 1
          else if (maj == best_maj && min == best_min && pat > best_pat) better = 1
          if (better) {{
            have_best = 1
            best_maj = maj; best_min = min; best_pat = pat
            best_stem = stem; best_url = url; best_sum = surl
          }}
        }}
        function on_val(val, is_str,    k) {{
          k = (lvl > 0 && kind[lvl] == "o") ? key[lvl] : ""
          if (lvl == 2 && kind[2] == "o") {{
            if (k == "tag_name" && is_str) rel_tag = val
            else if (k == "draft") rel_draft = (val == "true")
            else if (k == "prerelease") rel_pre = (val == "true")
          }} else if (lvl == 4 && in_assets && kind[4] == "o") {{
            if (k == "name" && is_str) asset_name = val
            else if (k == "browser_download_url" && is_str) asset_url = val
          }}
          if (lvl > 0 && kind[lvl] == "o") expect_val[lvl] = 0
        }}
        {{
          line = $0
          len = length(line)
          i = 1
          while (i <= len) {{
            c = substr(line, i, 1)
            if (c == " " || c == "\t" || c == "\r" || c == "\n") {{ i++; continue }}
            if (c == "{{") {{
              if (lvl == 1 && kind[1] == "a") reset_rel()
              else if (lvl == 3 && in_assets && kind[3] == "a") {{ asset_name = ""; asset_url = "" }}
              lvl++; kind[lvl] = "o"; key[lvl] = ""; expect_val[lvl] = 0
              i++; continue
            }}
            if (c == "}}") {{
              if (lvl == 2 && kind[2] == "o") finish_rel()
              else if (lvl == 4 && in_assets && kind[4] == "o") {{
                if (asset_name != "" && asset_url != "") rel_urls[asset_name] = asset_url
              }}
              if (lvl > 0) lvl--
              if (lvl > 0 && kind[lvl] == "o") expect_val[lvl] = 0
              i++; continue
            }}
            if (c == "[") {{
              if (lvl == 2 && kind[2] == "o" && key[2] == "assets" && expect_val[2]) in_assets = 1
              lvl++; kind[lvl] = "a"; key[lvl] = ""; expect_val[lvl] = 0
              i++; continue
            }}
            if (c == "]") {{
              if (lvl == 3 && in_assets) in_assets = 0
              if (lvl > 0) lvl--
              if (lvl > 0 && kind[lvl] == "o") expect_val[lvl] = 0
              i++; continue
            }}
            if (c == ":") {{
              if (lvl > 0 && kind[lvl] == "o") expect_val[lvl] = 1
              i++; continue
            }}
            if (c == ",") {{
              if (lvl > 0 && kind[lvl] == "o") {{ key[lvl] = ""; expect_val[lvl] = 0 }}
              i++; continue
            }}
            if (c == "\"") {{
              start = i + 1; i++
              raw = ""
              while (i <= len) {{
                ch = substr(line, i, 1)
                if (ch == "\\") {{
                  raw = raw substr(line, i, 2)
                  i += 2
                  continue
                }}
                if (ch == "\"") break
                raw = raw ch
                i++
              }}
              str = unescape(raw)
              if (lvl > 0 && kind[lvl] == "o" && !expect_val[lvl]) key[lvl] = str
              else on_val(str, 1)
              i++; continue
            }}
            # bare literal (true, false, null, number)
            tok = ""
            while (i <= len) {{
              ch = substr(line, i, 1)
              if (index(" \t\r\n,}}]", ch)) break
              tok = tok ch
              i++
            }}
            if (tok != "") on_val(tok, 0)
          }}
        }}
        END {{
          if (have_best) print best_stem "\t" best_url "\t" best_sum
        }}
      '
    fi
  }}
  RELEASE_API="https://{host}/api/v1/repos/{repo}/releases?draft=false&pre-release=false&limit=50"
  echo "Resolving ctermd release for $PLATFORM from $RELEASE_API" >&2
  RELEASES_JSON=$(fetch "$RELEASE_API")
  SELECTED=$(printf '%s' "$RELEASES_JSON" | select_release "$PLATFORM")
  TAB=$(printf '\t')
  IFS="$TAB" read -r ASSET_STEM ASSET_URL SUM_URL <<EOF
$SELECTED
EOF
  ASSET_FILE="$ASSET_STEM.tar.gz"
  if [ -z "$ASSET_STEM" ]; then
    echo "Could not find a ctermd release for $PLATFORM" >&2
    exit 1
  fi
  valid_url() {{
    case "$1" in
      https://{host}//*|https://{download_host}//*|*[[:space:]]*|*\\*) return 1;;
      https://{host}/?*|https://{download_host}/?*) return 0;;
      *) return 1;;
    esac
  }}
  if ! valid_url "$ASSET_URL"; then
    echo "Could not resolve HTTPS {host} browser_download_url for $ASSET_FILE" >&2
    exit 1
  fi
  if ! valid_url "$SUM_URL"; then
    echo "Could not resolve HTTPS {host} browser_download_url for SHA256SUMS" >&2
    exit 1
  fi
  DOWNLOAD_DIR=$(mktemp -d)
  trap 'rm -rf "$DOWNLOAD_DIR"' EXIT
  echo "Installing ctermd from $ASSET_URL" >&2
  fetch "$ASSET_URL" > "$DOWNLOAD_DIR/$ASSET_FILE"
  fetch "$SUM_URL" > "$DOWNLOAD_DIR/SHA256SUMS"
  EXPECTED_SUM=$(awk -v target="$ASSET_FILE" '{{
    sub(/\r$/, "")
    if (NF < 2) next
    h = $1
    sub(/^[0-9a-fA-F]+[ \t]+/, "")
    sub(/^\*/, "")
    sub(/^\.\//, "")
    if ($0 == target) {{ print tolower(h); exit }}
  }}' "$DOWNLOAD_DIR/SHA256SUMS")
  case "$EXPECTED_SUM" in
    [0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]) ;;
    *) echo "Invalid or missing SHA-256 checksum for $ASSET_FILE in SHA256SUMS" >&2; exit 1;;
  esac
  if command -v sha256sum >/dev/null 2>&1; then
    ACTUAL_SUM=$(sha256sum "$DOWNLOAD_DIR/$ASSET_FILE" | awk '{{ print $1 }}' | tr '[:upper:]' '[:lower:]')
  elif command -v shasum >/dev/null 2>&1; then
    ACTUAL_SUM=$(shasum -a 256 "$DOWNLOAD_DIR/$ASSET_FILE" | awk '{{ print $1 }}' | tr '[:upper:]' '[:lower:]')
  else
    echo "sha256sum or shasum required to verify ctermd" >&2; exit 1
  fi
  if [ "$ACTUAL_SUM" != "$EXPECTED_SUM" ]; then
    echo "SHA-256 checksum mismatch for $ASSET_FILE" >&2
    exit 1
  fi
  mkdir -p "$HOME/.local/bin"
  tar xzf "$DOWNLOAD_DIR/$ASSET_FILE" --strip-components=1 -C "$HOME/.local/bin" "$ASSET_STEM/ctermd"
  chmod +x "$HOME/.local/bin/ctermd"
  CTERMD="$HOME/.local/bin/ctermd"
  echo "Installed ctermd to $CTERMD" >&2
fi
"$CTERMD" >/dev/null 2>&1 || true
"$CTERMD" --print-socket-path"#,
        repo = CTERM_REPOSITORY,
        host = CTERM_FORGE_HOST,
        download_host = CTERM_FORGE_DOWNLOAD_HOST
    )
}

/// Information about the connected daemon
#[derive(Debug, Clone)]
pub struct DaemonInfo {
    pub daemon_id: String,
    pub daemon_version: String,
    pub protocol_version: u32,
    pub daemon_identity: String,
    pub hostname: String,
    pub is_local: bool,
    /// Socket path used for this connection (allows reconnecting from a different runtime).
    /// Set for Unix socket and SSH-tunneled connections; None for TCP.
    pub socket_path: Option<PathBuf>,
}

/// Exact local-daemon contract for an embedded or managed cterm product.
///
/// Unlike the default desktop mode, this never searches `PATH`, requires a
/// stable daemon identity, and requires the UI and daemon package versions to
/// match exactly in addition to the wire protocol version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedDaemonConfig {
    pub socket_path: PathBuf,
    pub executable: PathBuf,
    pub identity: String,
    pub auth_file: PathBuf,
    auth_secret: cterm_proto::DaemonAuthSecret,
}

impl ManagedDaemonConfig {
    pub fn new(
        socket_path: PathBuf,
        executable: PathBuf,
        identity: String,
        auth_file: PathBuf,
    ) -> std::result::Result<Self, String> {
        if socket_path.as_os_str().is_empty() {
            return Err("managed daemon socket cannot be empty".to_string());
        }
        if socket_path.to_str().is_none() {
            return Err("managed daemon socket must be valid Unicode".to_string());
        }
        if !executable.is_absolute() {
            return Err("managed daemon executable must resolve to an absolute path".to_string());
        }
        if !executable.is_file() {
            return Err(format!(
                "managed daemon executable does not exist: {}",
                executable.display()
            ));
        }
        if identity.is_empty()
            || identity.len() > 128
            || !identity
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(
                "managed daemon identity must be 1-128 ASCII letters, digits, '.', '_' or '-'"
                    .to_string(),
            );
        }
        #[cfg(windows)]
        if !socket_path.to_string_lossy().starts_with(r"\\.\pipe\") {
            return Err("managed Windows daemon socket must be \\\\.\\pipe\\...".to_string());
        }
        #[cfg(unix)]
        if !socket_path.is_absolute() {
            return Err("managed daemon socket must be an absolute path".to_string());
        }
        let auth_secret = cterm_proto::load_daemon_auth_secret(&auth_file).map_err(|error| {
            format!(
                "invalid managed daemon authentication file {}: {error}",
                auth_file.display()
            )
        })?;

        Ok(Self {
            socket_path,
            executable,
            identity,
            auth_file,
            auth_secret,
        })
    }
}

static MANAGED_DAEMON: std::sync::OnceLock<ManagedDaemonConfig> = std::sync::OnceLock::new();

/// Install the process-wide local-daemon contract before any UI connection.
pub fn configure_managed_daemon(config: ManagedDaemonConfig) -> std::result::Result<(), String> {
    if let Some(existing) = MANAGED_DAEMON.get() {
        return if existing == &config {
            Ok(())
        } else {
            Err("managed daemon was already configured differently".to_string())
        };
    }
    MANAGED_DAEMON
        .set(config)
        .map_err(|_| "managed daemon was already configured".to_string())
}

/// Handle for a native (puressh) SSH tunnel. Allows another part of the app
/// (typically `RemoteManager::disconnect`) to terminate the tunnel.
///
/// Cloning is cheap (Arc); calling `kill()` is idempotent. The tunnel is also
/// torn down when the last handle is dropped.
#[cfg(unix)]
#[derive(Clone, Default)]
pub struct SshTunnelHandle {
    tunnel: Option<Arc<cterm_core::SshTunnel>>,
    /// Registry key under which the tunnel is registered, so `kill` can
    /// deregister it (stopping reconnects from reaching a dead connection).
    key: Option<PathBuf>,
}

#[cfg(unix)]
impl SshTunnelHandle {
    /// Registry key used to dial fresh gRPC channels over this SSH tunnel.
    pub(crate) fn tunnel_key(&self) -> Option<&Path> {
        self.key.as_deref()
    }

    /// Whether the underlying SSH tunnel serve loop is still alive.
    pub(crate) fn is_alive(&self) -> bool {
        self.tunnel.as_ref().is_some_and(|t| t.is_alive())
    }

    /// Stop the tunnel and remove it from the registry. No-op if already gone.
    pub fn kill(&self) {
        if let Some(key) = &self.key {
            unregister_ssh_tunnel(key);
        }
        if let Some(tunnel) = &self.tunnel {
            tunnel.close();
        }
    }
}

/// Cursor defaults installed before the daemon consumes child output.
#[derive(Debug, Clone, Copy)]
pub struct CursorDefaults {
    pub style: cterm_core::CursorStyle,
    pub blink: bool,
}

impl Default for CursorDefaults {
    fn default() -> Self {
        Self {
            style: cterm_core::CursorStyle::Block,
            blink: true,
        }
    }
}

/// Options for creating a new terminal session
#[derive(Default)]
pub struct CreateSessionOpts {
    pub cols: u32,
    pub rows: u32,
    /// Total terminal viewport width in pixels.
    pub pixel_width: u32,
    /// Total terminal viewport height in pixels.
    pub pixel_height: u32,
    pub shell: Option<String>,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
    pub term: Option<String>,
    /// When set, the daemon opens a native SSH session instead of a local shell.
    pub ssh: Option<SshParams>,
    /// Active frontend palette for authoritative OSC color-query replies.
    pub base_palette: Option<cterm_core::ColorPalette>,
    /// Native theme and window state for foot-compatible protocol reports.
    pub frontend_state: cterm_core::FrontendState,
    /// Native cursor defaults for daemon-authoritative DECSCUSR reports.
    pub cursor: CursorDefaults,
}

impl CreateSessionOpts {
    /// Keep daemon-authoritative cursor queries aligned with native rendering.
    pub fn set_cursor_defaults(&mut self, style: cterm_core::CursorStyle, blink: bool) {
        self.cursor = CursorDefaults { style, blink };
    }
}

/// Per-socket-path mutex serializing daemon auto-start across threads and runtimes.
fn daemon_start_lock(socket_path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    let map = LOCKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        guard
            .entry(socket_path.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

fn is_fatal_connect_error(err: &ClientError) -> bool {
    matches!(
        err,
        ClientError::DaemonUnresponsive(_)
            | ClientError::VersionMismatch { .. }
            | ClientError::ProtocolMismatch { .. }
            | ClientError::DaemonIdentityMismatch { .. }
            | ClientError::DaemonAuthenticationFailed
            | ClientError::PermissionDenied(_)
    )
}

/// Connect to a daemon endpoint, serializing `start_daemon` per socket path so
/// concurrent startup callers (e.g. initial tab creation and daemon-event
/// listener) never spawn two `ctermd` processes in a race.
async fn connect_with_auto_start<T, C, CFut, S>(
    socket_path: &Path,
    auto_start: bool,
    retry_base_delay: std::time::Duration,
    mut try_connect: C,
    mut start_daemon: S,
) -> Result<T>
where
    C: FnMut() -> CFut,
    CFut: std::future::Future<Output = Result<T>>,
    S: FnMut() -> Result<()>,
{
    match try_connect().await {
        Ok(conn) => return Ok(conn),
        // A wedged daemon (socket exists and accepts connections, but never answers
        // the handshake) must NOT trigger auto-start: spawning a second ctermd would
        // just fail to bind the same socket and exit, and we'd keep retrying against
        // the wedged one. Surface it immediately so the UI can report it.
        Err(e) if !auto_start || is_fatal_connect_error(&e) => return Err(e),
        Err(_) => {}
    }

    let lock = daemon_start_lock(socket_path);
    let _guard = lock.lock().await;

    // Re-check after acquiring the lock: another caller may have started the
    // daemon while we waited.
    match try_connect().await {
        Ok(conn) => return Ok(conn),
        Err(e) if is_fatal_connect_error(&e) => return Err(e),
        Err(_) => {}
    }

    start_daemon()?;

    for i in 0..20 {
        tokio::time::sleep(retry_base_delay * (i + 1)).await;
        match try_connect().await {
            Ok(conn) => return Ok(conn),
            Err(e) if is_fatal_connect_error(&e) => return Err(e),
            Err(_) => {}
        }
    }

    Err(ClientError::DaemonNotRunning(
        "Failed to connect after starting daemon".to_string(),
    ))
}

/// Connection to a ctermd instance
#[derive(Clone)]
pub struct DaemonConnection {
    client: Arc<Mutex<TerminalServiceClient<Channel>>>,
    info: Arc<DaemonInfo>,
}

impl DaemonConnection {
    /// Connect to the local ctermd, auto-starting if needed.
    ///
    /// On Unix, connects via Unix socket. On Windows, connects via named pipe.
    pub async fn connect_local() -> Result<Self> {
        if let Some(config) = MANAGED_DAEMON.get() {
            return Self::connect_managed(config).await;
        }
        let socket_path = socket::default_socket_path();
        Self::connect_unix(&socket_path, true).await
    }

    /// Connect using an exact managed-product daemon contract.
    pub async fn connect_managed(config: &ManagedDaemonConfig) -> Result<Self> {
        Self::connect_path(&config.socket_path, true, Some(config)).await
    }

    /// Connect to ctermd via a specific socket/pipe path.
    ///
    /// On Unix, `socket_path` is a Unix socket path.
    /// On Windows, `socket_path` is a named pipe path (e.g., `\\.\pipe\ctermd-user`).
    /// If `auto_start` is true, spawn ctermd if not already running.
    pub async fn connect_unix(socket_path: &Path, auto_start: bool) -> Result<Self> {
        // SSH-tunneled connections have no socket file: if this path is a
        // registered SSH tunnel key, dial a fresh channel over the shared SSH
        // connection instead of a Unix socket.
        #[cfg(unix)]
        if let Some(opener) = ssh_opener_for(socket_path) {
            return Self::connect_via_ssh(socket_path, opener).await;
        }

        let managed = MANAGED_DAEMON
            .get()
            .filter(|config| config.socket_path == socket_path);
        Self::connect_path(socket_path, auto_start, managed).await
    }

    async fn connect_path(
        socket_path: &Path,
        auto_start: bool,
        managed: Option<&ManagedDaemonConfig>,
    ) -> Result<Self> {
        connect_with_auto_start(
            socket_path,
            auto_start,
            std::time::Duration::from_millis(100),
            || Self::try_connect(socket_path, managed),
            || Self::start_daemon(socket_path, managed),
        )
        .await
    }

    /// Connect to ctermd via TCP (for testing or remote fallback).
    pub async fn connect_tcp(addr: &str) -> Result<Self> {
        let channel = Channel::from_shared(addr.to_string())
            .map_err(|e| ClientError::Connection(e.to_string()))?
            .connect()
            .await?;

        Self::handshake(channel, None, None).await
    }

    /// Connect to a remote ctermd via SSH socket forwarding.
    ///
    /// This:
    /// 1. Finds ctermd on the remote host, auto-installing from Forgejo releases if needed
    /// 2. Starts the daemon if not already running
    /// 3. Sets up SSH local forwarding (`-L`) to tunnel the remote socket locally
    /// 4. Connects the gRPC client to the local forwarded socket
    ///
    /// Auto-install detects the remote platform via `uname` and downloads the
    /// newest matching ctermd release, verified against `SHA256SUMS`.
    ///
    /// Because ctermd runs as a daemon on the remote with its own Unix socket,
    /// sessions survive SSH disconnects and can be reattached.
    ///
    /// The `host` parameter can be `user@hostname` or just `hostname`.
    /// When `compress` is true, SSH compression (`-C`) is enabled on the tunnel,
    /// which significantly reduces bandwidth for terminal data (scrollback, screen snapshots).
    #[cfg(unix)]
    pub async fn connect_ssh(host: &str, compress: bool) -> Result<(Self, SshTunnelHandle)> {
        Self::connect_ssh_with_prompts(host, compress, cterm_core::SshPrompts::default()).await
    }

    /// Like [`Self::connect_ssh`], but with interactive prompt callbacks for
    /// host-key verification, password, and key passphrase. Because the tunnel
    /// runs in the UI process, these can show native dialogs directly (unlike
    /// daemon-side SSH tabs, which round-trip prompts over gRPC).
    #[cfg(unix)]
    pub async fn connect_ssh_with_prompts(
        host: &str,
        compress: bool,
        prompts: cterm_core::SshPrompts,
    ) -> Result<(Self, SshTunnelHandle)> {
        log::info!("Connecting to {} via SSH (native puressh)", host);

        // Parse optional port and split user@host. A `>`-separated jump chain
        // (`bastion:2222>10.0.0.5`) is passed through whole: cterm-core parses
        // per-segment `[user@]host[:port]` itself, and splitting on the first
        // `@` here would corrupt chains like `a>user@b`.
        let (username, hostname, port) = if host.contains('>') {
            (None, host.to_string(), None)
        } else {
            let (ssh_dest, port) = parse_ssh_host(host);
            match ssh_dest.split_once('@') {
                Some((u, h)) => (Some(u.to_string()), h.to_string(), port),
                None => (None, ssh_dest, port),
            }
        };

        // The setup script finds/installs ctermd, starts the daemon, and prints
        // the remote socket path; we then talk gRPC directly over the SSH
        // connection — no local socket file is ever created.
        let script = remote_setup_script();
        // Synthetic key, carried through the app as this connection's
        // `socket_path`. Readers reconnect through it (see `connect_unix`);
        // nothing is written to this path.
        let tunnel_key = Self::ssh_tunnel_key(host);

        let ssh_config = cterm_core::SshConfig {
            host: hostname,
            port: port.unwrap_or(22),
            username,
            compress,
            host_key_prompt: prompts.host_key,
            password_prompt: prompts.password,
            passphrase_prompt: prompts.passphrase,
            ..Default::default()
        };

        // puressh is blocking and spawns its own pump thread; run the
        // connect+setup on a blocking task so we don't stall the reactor.
        let host_owned = host.to_string();
        let tunnel = tokio::task::spawn_blocking(move || {
            cterm_core::SshTunnel::connect(ssh_config, &script)
        })
        .await
        .map_err(|e| ClientError::Connection(format!("SSH tunnel task panicked: {e}")))?
        .map_err(|e| ClientError::Connection(format!("SSH tunnel to {host_owned}: {e}")))?;

        // Keep the SSH connection alive in a registry so reconnects (output
        // streams run in their own runtimes) can open fresh channels over it,
        // and so dropping the returned handle doesn't tear it down.
        let tunnel = Arc::new(tunnel);
        register_ssh_tunnel(tunnel_key.clone(), Arc::clone(&tunnel));

        // Dial the gRPC connection directly over the SSH channel. If the
        // initial dial or handshake fails, unregister and close the tunnel so
        // it doesn't leak in `SSH_TUNNELS` with a live pump thread.
        let conn = match Self::connect_via_ssh(&tunnel_key, tunnel.opener()).await {
            Ok(conn) => conn,
            Err(err) => {
                unregister_ssh_tunnel(&tunnel_key);
                return Err(err);
            }
        };
        let tunnel_handle = SshTunnelHandle {
            tunnel: Some(tunnel),
            key: Some(tunnel_key),
        };
        Ok((conn, tunnel_handle))
    }

    /// Process-unique key identifying an SSH tunnel in the registry. It reuses
    /// the daemon socket directory for a recognizable value but is never created
    /// as a file — it only flows through the app as a connection's `socket_path`.
    ///
    /// Distinct `RemoteManager`s may intentionally open the same host (for
    /// example one manager per native window). A per-host key would make the
    /// newer connection replace the older registry entry and let either
    /// manager tear down the other's tunnel.
    #[cfg(unix)]
    fn ssh_tunnel_key(host: &str) -> PathBuf {
        static NEXT_TUNNEL_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

        let safe_host: String = host
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '-' || c == '.' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let tunnel_id = NEXT_TUNNEL_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let mut path = socket::default_socket_path();
        path.set_file_name(format!(
            "ctermd-ssh-{}-{}-{}",
            safe_host,
            std::process::id(),
            tunnel_id
        ));
        path
    }

    /// Build a gRPC connection that runs over a fresh `direct-streamlocal`
    /// channel on the shared SSH connection. `key` is recorded as the
    /// connection's `socket_path` so reconnects route back through the registry.
    #[cfg(unix)]
    async fn connect_via_ssh(key: &Path, opener: cterm_core::SshChannelOpener) -> Result<Self> {
        let endpoint = tonic::transport::Endpoint::try_from("http://[::]:0")
            .map_err(|e| ClientError::Connection(e.to_string()))?;
        let connect =
            endpoint.connect_with_connector(tower::service_fn(move |_: tonic::transport::Uri| {
                let opener = opener.clone();
                async move {
                    // `open_direct_streamlocal` blocks until the remote peer
                    // confirms the channel open; run it off the reactor thread
                    // so `CONNECT_TIMEOUT` can fire on `current_thread` runtimes.
                    let (reader, writer) = tokio::task::spawn_blocking(move || opener.open())
                        .await
                        .map_err(|e| {
                            std::io::Error::other(format!("ssh open channel task panicked: {e}"))
                        })??;
                    Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(ssh_channel_io(
                        reader, writer,
                    )))
                }
            }));
        let channel = tokio::time::timeout(CONNECT_TIMEOUT, connect)
            .await
            .map_err(|_| {
                ClientError::DaemonUnresponsive(format!(
                    "connect timed out after {}s",
                    CONNECT_TIMEOUT.as_secs()
                ))
            })??;
        let mut connection = Self::handshake(channel, Some(key.to_owned()), None).await?;
        // `HandshakeResponse::is_local` is from the daemon's own perspective;
        // a daemon reached through our SSH transport still reports itself as
        // local. The client transport is authoritative for pane inheritance.
        Arc::make_mut(&mut connection.info).is_local = false;
        log::info!(
            "Connected to remote ctermd on {} through SSH",
            connection.info.hostname
        );
        Ok(connection)
    }

    /// Try to connect to the daemon at the given path (platform-dispatched).
    async fn try_connect(
        socket_path: &Path,
        managed: Option<&ManagedDaemonConfig>,
    ) -> Result<Self> {
        #[cfg(unix)]
        {
            Self::try_connect_unix(socket_path, managed).await
        }
        #[cfg(windows)]
        {
            Self::try_connect_named_pipe(socket_path, managed).await
        }
    }

    /// Validate that `socket_path` is a non-symlink Unix socket owned by `expected_uid`.
    #[cfg(unix)]
    fn validate_unix_socket_owner(socket_path: &Path, expected_uid: u32) -> Result<()> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};

        let meta = match std::fs::symlink_metadata(socket_path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(ClientError::Connection(format!(
                    "Socket not found: {}",
                    socket_path.display()
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                return Err(ClientError::PermissionDenied(format!(
                    "Cannot inspect daemon socket {}: {e}",
                    socket_path.display()
                )));
            }
            Err(e) => {
                return Err(ClientError::Connection(format!(
                    "Cannot inspect daemon socket {}: {e}",
                    socket_path.display()
                )));
            }
        };
        if meta.file_type().is_symlink() {
            return Err(ClientError::PermissionDenied(format!(
                "Refusing to connect to symlink daemon socket: {}",
                socket_path.display()
            )));
        }
        if !meta.file_type().is_socket() {
            return Err(ClientError::Connection(format!(
                "Path is not a Unix socket: {}",
                socket_path.display()
            )));
        }
        if meta.uid() != expected_uid {
            return Err(ClientError::PermissionDenied(format!(
                "Refusing to connect to daemon socket {} owned by uid {} (expected {})",
                socket_path.display(),
                meta.uid(),
                expected_uid
            )));
        }
        Ok(())
    }

    #[cfg(unix)]
    fn error_has_permission_denied(error: &(dyn std::error::Error + 'static)) -> bool {
        let mut current = Some(error);
        while let Some(err) = current {
            if let Some(io_err) = err.downcast_ref::<std::io::Error>() {
                if io_err.kind() == std::io::ErrorKind::PermissionDenied {
                    return true;
                }
            }
            current = err.source();
        }
        false
    }

    /// Try to connect to an existing Unix socket
    #[cfg(unix)]
    async fn try_connect_unix(
        socket_path: &Path,
        managed: Option<&ManagedDaemonConfig>,
    ) -> Result<Self> {
        let expected_uid = unsafe { libc::geteuid() };
        Self::validate_unix_socket_owner(socket_path, expected_uid)?;

        let owned_path = socket_path.to_owned();
        let endpoint = tonic::transport::Endpoint::try_from("http://[::]:0")
            .map_err(|e| ClientError::Connection(e.to_string()))?;
        let connect =
            endpoint.connect_with_connector(tower::service_fn(move |_: tonic::transport::Uri| {
                let path = owned_path.clone();
                async move {
                    let stream = tokio::net::UnixStream::connect(path).await?;
                    let cred = stream.peer_cred()?;
                    if cred.uid() != expected_uid {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            format!(
                                "daemon peer uid {} does not match current uid {}",
                                cred.uid(),
                                expected_uid
                            ),
                        ));
                    }
                    Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(stream))
                }
            }));
        let channel = tokio::time::timeout(CONNECT_TIMEOUT, connect)
            .await
            .map_err(|_| {
                ClientError::DaemonUnresponsive(format!(
                    "connect timed out after {}s",
                    CONNECT_TIMEOUT.as_secs()
                ))
            })?
            .map_err(|e| {
                if Self::error_has_permission_denied(&e) {
                    ClientError::PermissionDenied(e.to_string())
                } else {
                    ClientError::Transport(e)
                }
            })?;

        Self::handshake(channel, Some(socket_path.to_owned()), managed).await
    }

    /// Try to connect to an existing named pipe (Windows)
    #[cfg(windows)]
    async fn try_connect_named_pipe(
        pipe_path: &Path,
        managed: Option<&ManagedDaemonConfig>,
    ) -> Result<Self> {
        let pipe_name = pipe_path.to_string_lossy().to_string();
        let endpoint = tonic::transport::Endpoint::try_from("http://[::]:0")
            .map_err(|e| ClientError::Connection(e.to_string()))?;
        let connect =
            endpoint.connect_with_connector(tower::service_fn(move |_: tonic::transport::Uri| {
                let name = pipe_name.clone();
                async move {
                    let client =
                        tokio::net::windows::named_pipe::ClientOptions::new().open(&name)?;
                    Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(client))
                }
            }));
        let channel = tokio::time::timeout(CONNECT_TIMEOUT, connect)
            .await
            .map_err(|_| {
                ClientError::DaemonUnresponsive(format!(
                    "connect timed out after {}s",
                    CONNECT_TIMEOUT.as_secs()
                ))
            })??;
        Self::handshake(channel, Some(pipe_path.to_owned()), managed).await
    }

    /// Perform the initial handshake with the daemon
    async fn handshake(
        channel: Channel,
        socket_path: Option<PathBuf>,
        managed: Option<&ManagedDaemonConfig>,
    ) -> Result<Self> {
        let mut client =
            TerminalServiceClient::new(channel).max_decoding_message_size(64 * 1024 * 1024);

        let mut daemon_auth_challenge = Vec::new();
        if managed.is_some() {
            daemon_auth_challenge.resize(cterm_proto::DAEMON_AUTH_CHALLENGE_BYTES, 0);
            getrandom::fill(&mut daemon_auth_challenge).map_err(|error| {
                ClientError::Connection(format!(
                    "cannot generate managed daemon authentication challenge: {error}"
                ))
            })?;
        }
        let request = HandshakeRequest {
            client_id: uuid::Uuid::new_v4().to_string(),
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            protocol_version: cterm_proto::PROTOCOL_VERSION,
            daemon_auth_challenge,
        };
        let response = tokio::time::timeout(HANDSHAKE_TIMEOUT, client.handshake(request.clone()))
            .await
            .map_err(|_| {
                ClientError::DaemonUnresponsive(format!(
                    "handshake timed out after {}s",
                    HANDSHAKE_TIMEOUT.as_secs()
                ))
            })??;

        let resp = response.into_inner();
        Self::verify_handshake(&request, &resp, managed)?;
        let info = DaemonInfo {
            daemon_id: resp.daemon_id,
            daemon_version: resp.daemon_version,
            protocol_version: resp.protocol_version,
            daemon_identity: resp.daemon_identity,
            hostname: resp.hostname,
            is_local: resp.is_local,
            socket_path,
        };

        log::info!(
            "Connected to ctermd {} on {} (local={})",
            info.daemon_version,
            info.hostname,
            info.is_local
        );

        Ok(Self {
            client: Arc::new(Mutex::new(client)),
            info: Arc::new(info),
        })
    }

    fn verify_handshake(
        request: &HandshakeRequest,
        response: &HandshakeResponse,
        managed: Option<&ManagedDaemonConfig>,
    ) -> Result<()> {
        if response.protocol_version != cterm_proto::PROTOCOL_VERSION {
            return Err(ClientError::ProtocolMismatch {
                daemon: response.protocol_version,
                client: cterm_proto::PROTOCOL_VERSION,
            });
        }

        if let Some(config) = managed {
            let client_version = env!("CARGO_PKG_VERSION");
            if response.daemon_version != client_version {
                return Err(ClientError::VersionMismatch {
                    daemon: response.daemon_version.clone(),
                    client: client_version.to_string(),
                });
            }
            if response.daemon_identity != config.identity {
                return Err(ClientError::DaemonIdentityMismatch {
                    expected: config.identity.clone(),
                    actual: response.daemon_identity.clone(),
                });
            }
            if request.daemon_auth_challenge.len() != cterm_proto::DAEMON_AUTH_CHALLENGE_BYTES
                || !cterm_proto::verify_managed_daemon_auth_proof(
                    &config.auth_secret,
                    request,
                    response,
                )
            {
                return Err(ClientError::DaemonAuthenticationFailed);
            }
        }

        Ok(())
    }

    /// Start a local ctermd daemon process
    fn start_daemon(socket_path: &Path, managed: Option<&ManagedDaemonConfig>) -> Result<()> {
        let mut command = Self::daemon_command(socket_path, managed)?;
        let ctermd = command.get_program().to_owned();

        log::info!("Starting ctermd: {}", Path::new(&ctermd).display());

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;

            // Run auto-started ctermd in its own session so process-group
            // signals aimed at the UI process do not kill detached shells.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;

            // cterm is a GUI-subsystem application on Windows. Without this
            // flag, starting the console-subsystem daemon opens an unrelated
            // console window alongside the managed terminal window.
            command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        }

        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| {
                ClientError::DaemonNotRunning(format!(
                    "Failed to spawn {}: {}",
                    Path::new(&ctermd).display(),
                    e
                ))
            })?;

        Ok(())
    }

    fn daemon_command(
        socket_path: &Path,
        managed: Option<&ManagedDaemonConfig>,
    ) -> Result<Command> {
        let ctermd = match managed {
            Some(config) => config.executable.clone(),
            None => Self::find_ctermd()?,
        };

        let mut command = Command::new(&ctermd);
        command.arg("--listen").arg(socket_path).arg("--foreground");
        if let Some(config) = managed {
            command.args(["--identity", &config.identity]);
            command.arg("--daemon-auth-file").arg(&config.auth_file);
        }
        Ok(command)
    }

    /// Find the ctermd binary
    fn find_ctermd() -> Result<PathBuf> {
        // First: next to the current executable
        if let Ok(exe) = std::env::current_exe() {
            let dir = exe.parent().unwrap_or(Path::new("."));
            let candidate = dir.join("ctermd");
            if candidate.exists() {
                return Ok(candidate);
            }
            #[cfg(windows)]
            {
                let candidate = dir.join("ctermd.exe");
                if candidate.exists() {
                    return Ok(candidate);
                }
            }
        }

        // Second: in PATH
        #[cfg(unix)]
        let which_cmd = "which";
        #[cfg(windows)]
        let which_cmd = "where";
        if let Ok(output) = Command::new(which_cmd).arg("ctermd").output() {
            if output.status.success() {
                let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
                // `where` on Windows may return multiple lines; take the first
                let path = path.lines().next().unwrap_or("").trim();
                if !path.is_empty() {
                    return Ok(PathBuf::from(path));
                }
            }
        }

        Err(ClientError::DaemonNotRunning(
            "ctermd binary not found".to_string(),
        ))
    }

    /// Get information about the connected daemon
    pub fn info(&self) -> &DaemonInfo {
        &self.info
    }

    /// Create a new terminal session
    pub async fn create_session(&self, opts: CreateSessionOpts) -> Result<SessionHandle> {
        let (theme_appearance, window_visibility) =
            cterm_proto::convert::frontend_state_to_proto(opts.frontend_state);
        let response = self
            .client
            .lock()
            .await
            .create_session(CreateSessionRequest {
                cols: opts.cols,
                rows: opts.rows,
                shell: opts.shell,
                args: opts.args,
                cwd: opts.cwd,
                env: opts.env.into_iter().collect(),
                term: opts.term,
                ssh: opts.ssh,
                pixel_width: opts.pixel_width,
                pixel_height: opts.pixel_height,
                base_palette: opts
                    .base_palette
                    .as_ref()
                    .map(cterm_proto::convert::palette_to_proto),
                theme_appearance,
                window_visibility,
                cursor_style: Some(
                    cterm_proto::convert::cursor_style_to_proto(opts.cursor.style) as i32,
                ),
                cursor_blink: Some(opts.cursor.blink),
            })
            .await?;

        let resp = response.into_inner();
        Ok(SessionHandle::new(
            resp.session_id,
            self.client.clone(),
            self.info.clone(),
        ))
    }

    /// List all sessions on this daemon
    pub async fn list_sessions(&self) -> Result<Vec<SessionInfo>> {
        // Clone the client out of the mutex so the RPC isn't held under the lock
        // for its whole duration — otherwise concurrent RPCs (e.g. attaching many
        // sessions at once during reconnect) would serialize behind each other.
        let mut client = self.client.lock().await.clone();
        let response = client.list_sessions(ListSessionsRequest {}).await?;

        Ok(response.into_inner().sessions)
    }

    /// Subscribe to the daemon-wide event stream: session lifecycle
    /// (created/destroyed) and tab metadata (title/color/template) changes made
    /// by any client. Lets a UI keep its tab list in sync with other clients.
    pub async fn stream_daemon_events(&self) -> Result<tonic::Streaming<DaemonEvent>> {
        // Clone the client out of the mutex so this long-lived stream doesn't
        // hold the connection lock for its whole lifetime.
        let mut client = self.client.lock().await.clone();
        let response = client
            .stream_daemon_events(StreamDaemonEventsRequest {})
            .await?;

        Ok(response.into_inner())
    }

    /// Mint a single-use same-TTY transfer pre-authorization: `Some`
    /// transfer id binds exactly that transfer, `None` arms the next
    /// session-start in the named session. Explicit operator action over
    /// the daemon socket (decided policy).
    pub async fn pre_authorize_transfer(
        &self,
        session_id: &str,
        transfer_id: Option<String>,
    ) -> Result<bool> {
        let response = self
            .client
            .lock()
            .await
            .pre_authorize_transfer(PreAuthorizeTransferRequest {
                session_id: session_id.to_string(),
                transfer_id,
            })
            .await?;

        Ok(response.into_inner().success)
    }

    /// List live pre-authorizations for a session: exact transfer ids plus
    /// at most one armed next-request wildcard (`None`).
    pub async fn list_transfer_pre_authorizations(
        &self,
        session_id: &str,
    ) -> Result<Vec<Option<String>>> {
        let response = self
            .client
            .lock()
            .await
            .list_transfer_pre_authorizations(ListTransferPreAuthorizationsRequest {
                session_id: session_id.to_string(),
            })
            .await?;

        Ok(response
            .into_inner()
            .authorizations
            .into_iter()
            .map(|entry| entry.transfer_id)
            .collect())
    }

    /// Revoke a pre-authorization before it is consumed: one exact transfer
    /// id, or the armed wildcard when absent. Returns whether anything was
    /// armed for that scope.
    pub async fn revoke_transfer_pre_authorization(
        &self,
        session_id: &str,
        transfer_id: Option<String>,
    ) -> Result<bool> {
        let response = self
            .client
            .lock()
            .await
            .revoke_transfer_pre_authorization(RevokeTransferPreAuthorizationRequest {
                session_id: session_id.to_string(),
                transfer_id,
            })
            .await?;

        Ok(response.into_inner().revoked)
    }

    /// Get info about a specific session
    pub async fn get_session(&self, session_id: &str) -> Result<SessionInfo> {
        let response = self
            .client
            .lock()
            .await
            .get_session(GetSessionRequest {
                session_id: session_id.to_string(),
            })
            .await?;

        response
            .into_inner()
            .session
            .ok_or_else(|| crate::error::ClientError::SessionNotFound(session_id.to_string()))
    }

    /// Destroy a session on the daemon (optionally sending a specific signal).
    pub async fn destroy_session_with_signal(
        &self,
        session_id: &str,
        signal: Option<i32>,
    ) -> Result<()> {
        self.client
            .lock()
            .await
            .destroy_session(DestroySessionRequest {
                session_id: session_id.to_string(),
                signal,
            })
            .await?;
        Ok(())
    }

    /// Destroy a session on the daemon using the default termination signal.
    pub async fn destroy_session(&self, session_id: &str) -> Result<()> {
        self.destroy_session_with_signal(session_id, None).await
    }

    /// Attach to an existing session by ID
    pub async fn attach_session(
        &self,
        session_id: &str,
        cols: u32,
        rows: u32,
    ) -> Result<(SessionHandle, Option<GetScreenResponse>)> {
        // Clone the client so the RPC (which streams a full screen snapshot,
        // scrollback included) doesn't hold the connection mutex for its whole
        // duration. This lets `reconnect_all_sessions_on` attach every session
        // concurrently over the multiplexed HTTP/2 channel instead of serially.
        let mut client = self.client.lock().await.clone();
        let response = client
            .attach_session(AttachSessionRequest {
                session_id: session_id.to_string(),
                cols,
                rows,
                want_screen_snapshot: true,
            })
            .await?;

        let resp = response.into_inner();
        let handle = SessionHandle::new(
            session_id.to_string(),
            self.client.clone(),
            self.info.clone(),
        );

        Ok((handle, resp.initial_screen))
    }

    /// Attach to a session without fetching a screen snapshot.
    ///
    /// Output-stream readers open their own connection purely to receive the
    /// PTY stream; the screen state was already fetched and applied by the
    /// reconnect that created the tab. Skipping the snapshot here avoids
    /// re-transferring the full scrollback (up to 10k lines) a second time per
    /// session. Passing `cols`/`rows` of 0 leaves the daemon-side size
    /// unchanged — the UI sends a real resize once the view is laid out, so we
    /// avoid a spurious reflow to a placeholder size.
    pub async fn attach_session_no_snapshot(
        &self,
        session_id: &str,
        cols: u32,
        rows: u32,
    ) -> Result<SessionHandle> {
        let mut client = self.client.lock().await.clone();
        client
            .attach_session(AttachSessionRequest {
                session_id: session_id.to_string(),
                cols,
                rows,
                want_screen_snapshot: false,
            })
            .await?;

        Ok(SessionHandle::new(
            session_id.to_string(),
            self.client.clone(),
            self.info.clone(),
        ))
    }

    /// Get daemon info
    pub async fn get_daemon_info(&self) -> Result<GetDaemonInfoResponse> {
        let response = self
            .client
            .lock()
            .await
            .get_daemon_info(GetDaemonInfoRequest {})
            .await?;

        Ok(response.into_inner())
    }

    /// Request daemon shutdown
    pub async fn shutdown(&self, force: bool) -> Result<ShutdownResponse> {
        let response = self
            .client
            .lock()
            .await
            .shutdown(ShutdownRequest { force })
            .await?;

        Ok(response.into_inner())
    }

    /// Request daemon relaunch (exec-in-place, preserving PTY FDs).
    ///
    /// If `binary_path` is empty, the daemon re-execs the current binary.
    /// The connection will be dropped when the daemon execs — callers
    /// should reconnect after a brief delay.
    pub async fn relaunch_daemon(&self, binary_path: &str) -> Result<RelaunchDaemonResponse> {
        let response = self
            .client
            .lock()
            .await
            .relaunch_daemon(RelaunchDaemonRequest {
                binary_path: binary_path.to_string(),
            })
            .await?;

        Ok(response.into_inner())
    }
}

// ===========================================================================
// SSH transport: gRPC over an SSH channel with no local socket file.
//
// Each SSH connection's `SshChannelOpener` is held in a registry keyed by the
// synthetic path that flows through the app as the connection's `socket_path`.
// Reconnects (output-stream readers run in their own runtimes) look the opener
// up and dial a fresh `direct-streamlocal` channel over the shared SSH
// connection, which is bridged to async with in-process channels (no sockets).
// ===========================================================================

#[cfg(unix)]
static SSH_TUNNELS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<cterm_core::SshTunnel>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

#[cfg(unix)]
fn register_ssh_tunnel(key: PathBuf, tunnel: Arc<cterm_core::SshTunnel>) {
    SSH_TUNNELS.lock().unwrap().insert(key, tunnel);
}

#[cfg(unix)]
fn ssh_opener_for(key: &Path) -> Option<cterm_core::SshChannelOpener> {
    SSH_TUNNELS.lock().unwrap().get(key).map(|t| t.opener())
}

#[cfg(unix)]
fn unregister_ssh_tunnel(key: &Path) {
    if let Some(tunnel) = SSH_TUNNELS.lock().unwrap().remove(key) {
        tunnel.close();
    }
}

/// An async-I/O bridge over a blocking SSH channel. The read direction
/// (daemon -> client) is bounded so a slow consumer applies backpressure to
/// the remote via the SSH channel's own flow control; the write direction
/// (client -> daemon: input, resize, control) is small and unbounded.
#[cfg(unix)]
struct SshChannelIo {
    rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
    read_buf: Vec<u8>,
    read_pos: usize,
    tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
}

#[cfg(unix)]
fn ssh_channel_io(
    reader: cterm_core::SshChannelReader,
    writer: cterm_core::SshChannelWriter,
) -> SshChannelIo {
    use std::io::{Read, Write};

    let (read_tx, read_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
    let (write_tx, mut write_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();

    // Daemon output: blocking-read the channel, hand chunks to the async side.
    let mut reader = reader;
    std::thread::spawn(move || {
        let mut buf = [0u8; 32 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if read_tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
        // `read_tx` drops here -> the async receiver sees EOF.
    });

    // Client input: blocking-write each chunk the async side produces.
    let mut writer = writer;
    std::thread::spawn(move || {
        while let Some(chunk) = write_rx.blocking_recv() {
            if writer.write_all(&chunk).is_err() {
                break;
            }
        }
        // `writer` drops here -> SshChannelWriter sends EOF/Close to the channel.
    });

    SshChannelIo {
        rx: read_rx,
        read_buf: Vec::new(),
        read_pos: 0,
        tx: write_tx,
    }
}

#[cfg(unix)]
impl tokio::io::AsyncRead for SshChannelIo {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use std::task::Poll;
        let this = self.get_mut();
        if this.read_pos >= this.read_buf.len() {
            match this.rx.poll_recv(cx) {
                Poll::Ready(Some(chunk)) => {
                    this.read_buf = chunk;
                    this.read_pos = 0;
                }
                // Channel closed: report EOF (0 bytes read).
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
        let n = (this.read_buf.len() - this.read_pos).min(buf.remaining());
        buf.put_slice(&this.read_buf[this.read_pos..this.read_pos + n]);
        this.read_pos += n;
        Poll::Ready(Ok(()))
    }
}

#[cfg(unix)]
impl tokio::io::AsyncWrite for SshChannelIo {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.tx.send(buf.to_vec()) {
            Ok(()) => std::task::Poll::Ready(Ok(buf.len())),
            Err(_) => std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "ssh channel closed",
            ))),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_setup_leaves_the_exported_tmpdir_alone() {
        // The script starts the long-lived daemon, which would inherit a changed TMPDIR
        // pointing at the download directory the script removes on exit.
        assert!(!remote_setup_script().contains("TMPDIR"));
    }

    fn write_auth_file(directory: &Path, byte: u8) -> PathBuf {
        let path = directory.join("daemon-auth");
        let secret = format!("{byte:02x}").repeat(32);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            std::fs::write(&path, &secret).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        #[cfg(windows)]
        {
            use std::io::Write;
            use std::os::windows::fs::OpenOptionsExt;

            const FILE_ALL_ACCESS: u32 = 0x001f_01ff;
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .access_mode(FILE_ALL_ACCESS)
                .open(&path)
                .unwrap();
            cterm_proto::set_private_daemon_auth_file_acl(&file).unwrap();
            file.write_all(secret.as_bytes()).unwrap();
        }
        path
    }

    fn managed_config(identity: &str) -> (tempfile::TempDir, ManagedDaemonConfig) {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join(if cfg!(windows) {
            "ctermd.exe"
        } else {
            "ctermd"
        });
        std::fs::write(&executable, b"test daemon").unwrap();
        let socket_path = if cfg!(windows) {
            PathBuf::from(r"\\.\pipe\cterm-test-managed")
        } else {
            dir.path().join("ctermd.sock")
        };
        let auth_file = write_auth_file(dir.path(), 0x42);
        let config =
            ManagedDaemonConfig::new(socket_path, executable, identity.to_string(), auth_file)
                .expect("valid managed config");
        (dir, config)
    }

    fn handshake_request(challenge: u8) -> HandshakeRequest {
        HandshakeRequest {
            client_id: "client".to_string(),
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            protocol_version: cterm_proto::PROTOCOL_VERSION,
            daemon_auth_challenge: vec![challenge; cterm_proto::DAEMON_AUTH_CHALLENGE_BYTES],
        }
    }

    fn handshake(
        config: &ManagedDaemonConfig,
        request: &HandshakeRequest,
        identity: &str,
    ) -> HandshakeResponse {
        let mut response = HandshakeResponse {
            daemon_id: "instance".to_string(),
            daemon_version: env!("CARGO_PKG_VERSION").to_string(),
            is_local: true,
            hostname: "localhost".to_string(),
            protocol_version: cterm_proto::PROTOCOL_VERSION,
            daemon_identity: identity.to_string(),
            daemon_auth_proof: Vec::new(),
        };
        response.daemon_auth_proof =
            cterm_proto::managed_daemon_auth_proof(&config.auth_secret, request, &response);
        response
    }

    #[test]
    fn managed_command_uses_only_the_exact_executable_endpoint_and_identity() {
        let (_dir, config) = managed_config("product-alpha");
        let command = DaemonConnection::daemon_command(&config.socket_path, Some(&config)).unwrap();
        let args: Vec<_> = command.get_args().map(|arg| arg.to_owned()).collect();

        assert_eq!(command.get_program(), config.executable.as_os_str());
        assert_eq!(
            args,
            [
                "--listen".into(),
                config.socket_path.as_os_str().to_owned(),
                "--foreground".into(),
                "--identity".into(),
                "product-alpha".into(),
                "--daemon-auth-file".into(),
                config.auth_file.as_os_str().to_owned(),
            ]
        );
        let secret = "42".repeat(32);
        assert!(!args.iter().any(|argument| argument == secret.as_str()));
    }

    #[test]
    fn managed_handshake_requires_exact_protocol_version_and_identity() {
        let (_dir, config) = managed_config("product-alpha");
        let request = handshake_request(1);
        assert!(DaemonConnection::verify_handshake(
            &request,
            &handshake(&config, &request, "product-alpha"),
            Some(&config),
        )
        .is_ok());

        let mut wrong_protocol = handshake(&config, &request, "product-alpha");
        wrong_protocol.protocol_version += 1;
        assert!(matches!(
            DaemonConnection::verify_handshake(&request, &wrong_protocol, Some(&config)),
            Err(ClientError::ProtocolMismatch { .. })
        ));

        let mut wrong_version = handshake(&config, &request, "product-alpha");
        wrong_version.daemon_version = "0.0.0".to_string();
        assert!(matches!(
            DaemonConnection::verify_handshake(&request, &wrong_version, Some(&config)),
            Err(ClientError::VersionMismatch { .. })
        ));

        assert!(matches!(
            DaemonConnection::verify_handshake(
                &request,
                &handshake(&config, &request, "other-product"),
                Some(&config),
            ),
            Err(ClientError::DaemonIdentityMismatch { .. })
        ));

        let replayed = handshake(&config, &request, "product-alpha");
        let next_request = handshake_request(2);
        assert!(matches!(
            DaemonConnection::verify_handshake(&next_request, &replayed, Some(&config)),
            Err(ClientError::DaemonAuthenticationFailed)
        ));

        let mut missing_proof = handshake(&config, &request, "product-alpha");
        missing_proof.daemon_auth_proof.clear();
        assert!(matches!(
            DaemonConnection::verify_handshake(&request, &missing_proof, Some(&config)),
            Err(ClientError::DaemonAuthenticationFailed)
        ));
    }

    #[test]
    fn managed_config_rejects_unsafe_or_ambiguous_values() {
        let (_dir, config) = managed_config("safe.identity-1");
        assert_eq!(config.identity, "safe.identity-1");

        assert!(ManagedDaemonConfig::new(
            config.socket_path.clone(),
            PathBuf::from("ctermd"),
            "safe".to_string(),
            config.auth_file.clone(),
        )
        .is_err());
        assert!(ManagedDaemonConfig::new(
            config.socket_path,
            config.executable,
            "contains spaces".to_string(),
            config.auth_file,
        )
        .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn remote_setup_downloads_from_product_repository() {
        let script = remote_setup_script();

        assert!(script.contains(
            "https://git.corbet.ch/api/v1/repos/corbet-fsl/cterm/releases?draft=false&pre-release=false&limit=50"
        ));
        assert!(script.contains("browser_download_url"));
        assert!(script.contains("SHA256SUMS"));
        assert!(script.contains("macos-arm64"));
        assert!(script.contains("macos-x86_64"));
        assert!(!script.contains("/releases/latest"));
        assert!(!script.contains(".tar.gz.sha256"));
        assert!(!script.contains("macos-universal"));
        assert!(!script.contains("KarpelesLab/cterm"));
        assert!(!script.contains("github.com/corbet-labs"));
    }

    #[cfg(unix)]
    fn detect_test_ctermd_platform() -> Option<&'static str> {
        let os = std::env::consts::OS;
        let arch = std::env::consts::ARCH;
        match (os, arch) {
            ("linux", "x86_64") => Some("linux-x86_64"),
            ("linux", "aarch64") => Some("linux-arm64"),
            ("macos", "aarch64") => Some("macos-arm64"),
            ("macos", "x86_64") => Some("macos-x86_64"),
            _ => None,
        }
    }

    #[cfg(unix)]
    fn run_remote_setup_with_mock_curl(
        tamper_checksum: bool,
        extra_parser: Option<&str>,
        minified: bool,
        awk_cmd: Option<(&str, &[&str])>,
    ) -> (std::process::Output, PathBuf) {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let platform = detect_test_ctermd_platform().expect("supported unix test platform");
        let asset = format!("ctermd-v0.10.0-{platform}");
        let asset_file = format!("{asset}.tar.gz");
        let other_platform = if platform == "linux-x86_64" {
            "macos-arm64"
        } else {
            "linux-x86_64"
        };
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let bin = root.path().join("bin");
        let fixtures = root.path().join("fixtures");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(fixtures.join(&asset)).unwrap();

        let mock_ctermd = fixtures.join(&asset).join("ctermd");
        std::fs::write(
            &mock_ctermd,
            "#!/bin/sh\nif [ \"$1\" = \"--print-socket-path\" ]; then echo /tmp/mock-ctermd.sock; fi\n",
        )
        .unwrap();
        std::fs::set_permissions(&mock_ctermd, std::fs::Permissions::from_mode(0o755)).unwrap();

        let archive = fixtures.join(&asset_file);
        let tar_status = Command::new("tar")
            .arg("czf")
            .arg(&archive)
            .arg("-C")
            .arg(&fixtures)
            .arg(&asset)
            .status()
            .unwrap();
        assert!(tar_status.success(), "tar failed to create test archive");

        let sha_output = if let Ok(out) = Command::new("sha256sum").arg(&archive).output() {
            out
        } else {
            Command::new("shasum")
                .args(["-a", "256"])
                .arg(&archive)
                .output()
                .unwrap()
        };
        assert!(sha_output.status.success(), "checksum command failed");
        let mut digest = String::from_utf8(sha_output.stdout)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_string();
        if tamper_checksum {
            digest = "0".repeat(64);
        }
        let sum_file = fixtures.join("SHA256SUMS");
        let other_digest = "a".repeat(64);
        std::fs::write(
            &sum_file,
            format!("{other_digest}  cterm-v0.10.0-{platform}.tar.gz\n{digest}  {asset_file}\n"),
        )
        .unwrap();

        let asset_url = format!(
            "https://forge.corbet.ch/corbet-fsl/cterm/releases/download/v0.10.0/{asset_file}"
        );
        let sum_url =
            "https://forge.corbet.ch/corbet-fsl/cterm/releases/download/v0.10.0/SHA256SUMS";
        let releases_json = format!(
            r#"[
  {{
    "id": 1,
    "tag_name": "v9.9.9",
    "draft": true,
    "prerelease": false,
    "assets": [
      {{"name": "ctermd-v9.9.9-{platform}.tar.gz", "browser_download_url": "https://git.corbet.ch/corbet-fsl/cterm/releases/download/v9.9.9/ctermd-v9.9.9-{platform}.tar.gz"}},
      {{"name": "SHA256SUMS", "browser_download_url": "https://git.corbet.ch/corbet-fsl/cterm/releases/download/v9.9.9/SHA256SUMS"}}
    ]
  }},
  {{
    "id": 2,
    "tag_name": "v2.0.0",
    "draft": false,
    "prerelease": true,
    "assets": [
      {{"name": "ctermd-v2.0.0-{platform}.tar.gz", "browser_download_url": "https://git.corbet.ch/corbet-fsl/cterm/releases/download/v2.0.0/ctermd-v2.0.0-{platform}.tar.gz"}},
      {{"name": "SHA256SUMS", "browser_download_url": "https://git.corbet.ch/corbet-fsl/cterm/releases/download/v2.0.0/SHA256SUMS"}}
    ]
  }},
  {{
    "id": 3,
    "tag_name": "v0.10.1",
    "draft": false,
    "prerelease": false,
    "body": "patch with \"quotes\" and {{braces}}",
    "author": {{"name": "bot"}},
    "assets": [
      {{"name": "ctermd-v0.10.1-{other_platform}.tar.gz", "browser_download_url": "https://git.corbet.ch/corbet-fsl/cterm/releases/download/v0.10.1/ctermd-v0.10.1-{other_platform}.tar.gz"}},
      {{"name": "SHA256SUMS", "browser_download_url": "https://git.corbet.ch/corbet-fsl/cterm/releases/download/v0.10.1/SHA256SUMS"}}
    ]
  }},
  {{
    "id": 4,
    "tag_name": "v0.2.0",
    "draft": false,
    "prerelease": false,
    "assets": [
      {{"name": "ctermd-v0.2.0-{platform}.tar.gz", "browser_download_url": "https://git.corbet.ch/corbet-fsl/cterm/releases/download/v0.2.0/ctermd-v0.2.0-{platform}.tar.gz"}},
      {{"name": "SHA256SUMS", "browser_download_url": "https://git.corbet.ch/corbet-fsl/cterm/releases/download/v0.2.0/SHA256SUMS"}}
    ]
  }},
  {{
    "id": 5,
    "tag_name": "v0.10.0",
    "draft": false,
    "prerelease": false,
    "body": "full release",
    "assets": [
      {{"name": "unrelated.tar.gz", "browser_download_url": "https://git.corbet.ch/corbet-fsl/cterm/releases/download/v0.10.0/unrelated.tar.gz"}},
      {{"browser_download_url": "{asset_url}", "name": "{asset_file}"}},
      {{"name": "SHA256SUMS", "browser_download_url": "{sum_url}"}}
    ]
  }}
]"#
        );
        let releases_json = if minified {
            releases_json.replace(['\n', '\r'], "")
        } else {
            releases_json
        };
        let release_file = fixtures.join("releases.json");
        std::fs::write(&release_file, releases_json).unwrap();

        // Symlink only basic utilities (plus optional extra_parser) to exercise each JSON branch.
        let host_path = std::env::var_os("PATH").unwrap_or_default();
        let mut tools = vec![
            "uname",
            "mkdir",
            "mktemp",
            "rm",
            "tar",
            "chmod",
            "tr",
            "sha256sum",
            "shasum",
            "gzip",
            "cat",
            "sh",
        ];
        if awk_cmd.is_none() {
            tools.push("awk");
        }
        if let Some(parser) = extra_parser {
            tools.push(parser);
        }
        for tool in tools {
            for dir in std::env::split_paths(&host_path) {
                let candidate = dir.join(tool);
                if candidate.is_file() {
                    let _ = symlink(&candidate, bin.join(tool));
                    break;
                }
            }
        }
        if let Some((prog, args)) = awk_cmd {
            let awk_wrapper = bin.join("awk");
            let args_str = args.join(" ");
            std::fs::write(
                &awk_wrapper,
                format!("#!/bin/sh\nexec {prog} {args_str} \"$@\"\n"),
            )
            .unwrap();
            std::fs::set_permissions(&awk_wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let mock_curl = bin.join("curl");
        std::fs::write(
            &mock_curl,
            format!(
                r#"#!/bin/sh
URL=""
for arg in "$@"; do URL="$arg"; done
case "$URL" in
  "https://git.corbet.ch/api/v1/repos/corbet-fsl/cterm/releases?draft=false&pre-release=false&limit=50") cat "{release}" ;;
  "{asset_url}") cat "{archive}" ;;
  "{sum_url}") cat "{sum}" ;;
  *) echo "unexpected url: $URL" >&2; exit 22 ;;
esac
"#,
                release = release_file.display(),
                archive = archive.display(),
                sum = sum_file.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&mock_curl, std::fs::Permissions::from_mode(0o755)).unwrap();

        let script = remote_setup_script();
        let output = Command::new("sh")
            .arg("-c")
            .arg(&script)
            .env("HOME", &home)
            .env("PATH", &bin)
            .output()
            .unwrap();
        let installed = home.join(".local/bin/ctermd");
        let installed_exists = installed.exists();
        // Keep a marker path reflecting whether installation occurred before tempdir drops.
        let result_path = if installed_exists {
            PathBuf::from("installed")
        } else {
            PathBuf::from("absent")
        };
        (output, result_path)
    }

    #[cfg(unix)]
    #[test]
    fn remote_setup_selects_newest_matching_release_and_verifies_sha256sums() {
        // Always test the POSIX awk fallback (no jq/python3), both pretty and single-line minified JSON.
        for minified in [false, true] {
            let (output, status) = run_remote_setup_with_mock_curl(false, None, minified, None);
            assert!(
                output.status.success(),
                "awk fallback (minified={minified}) failed: stderr={}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(status, PathBuf::from("installed"));
            assert_eq!(
                String::from_utf8_lossy(&output.stdout).trim(),
                "/tmp/mock-ctermd.sock"
            );
        }

        // Also test alternative awk implementations against single-line minified JSON when available.
        let host_path = std::env::var_os("PATH").unwrap_or_default();
        for (label, bin_name, extra_args) in [
            ("busybox awk", "busybox", &["awk"][..]),
            ("mawk", "mawk", &[][..]),
            ("gawk --posix", "gawk", &["--posix"][..]),
        ] {
            if let Some(full_path) = std::env::split_paths(&host_path)
                .map(|d| d.join(bin_name))
                .find(|p| p.is_file())
            {
                let prog = full_path.to_str().unwrap();
                let (output, status) =
                    run_remote_setup_with_mock_curl(false, None, true, Some((prog, extra_args)));
                assert!(
                    output.status.success(),
                    "{label} fallback (minified) failed: stderr={}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(status, PathBuf::from("installed"));
                assert_eq!(
                    String::from_utf8_lossy(&output.stdout).trim(),
                    "/tmp/mock-ctermd.sock"
                );
            }
        }

        // Also test jq / python3 branches when available on the host.
        for parser in ["jq", "python3"] {
            let available = std::env::split_paths(&host_path).any(|d| d.join(parser).is_file());
            if available {
                let (output, status) =
                    run_remote_setup_with_mock_curl(false, Some(parser), false, None);
                assert!(
                    output.status.success(),
                    "{parser} branch failed: stderr={}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(status, PathBuf::from("installed"));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn remote_setup_rejects_checksum_mismatch_without_installing() {
        let (output, status) = run_remote_setup_with_mock_curl(true, None, false, None);
        assert!(
            !output.status.success(),
            "script should fail on bad checksum"
        );
        assert_eq!(status, PathBuf::from("absent"));
        assert!(String::from_utf8_lossy(&output.stderr).contains("mismatch"));
    }

    #[cfg(unix)]
    #[test]
    fn remote_setup_rejects_insecure_and_off_host_urls() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let platform = detect_test_ctermd_platform().expect("supported unix test platform");
        let asset_file = format!("ctermd-v0.10.0-{platform}.tar.gz");
        let good_asset = format!(
            "https://forge.corbet.ch/corbet-fsl/cterm/releases/download/v0.10.0/{asset_file}"
        );
        let good_sum =
            "https://git.corbet.ch/corbet-fsl/cterm/releases/download/v0.10.0/SHA256SUMS";

        for (asset_url, sum_url) in [
            (
                format!("http://git.corbet.ch/corbet-fsl/cterm/releases/download/v0.10.0/{asset_file}"),
                good_sum.to_string(),
            ),
            (
                format!("https://example.invalid/corbet-fsl/cterm/releases/download/v0.10.0/{asset_file}"),
                good_sum.to_string(),
            ),
            (
                good_asset.clone(),
                "http://git.corbet.ch/corbet-fsl/cterm/releases/download/v0.10.0/SHA256SUMS".to_string(),
            ),
            (
                good_asset,
                "https://example.invalid/corbet-fsl/cterm/releases/download/v0.10.0/SHA256SUMS".to_string(),
            ),
        ] {
            let root = tempfile::tempdir().unwrap();
            let home = root.path().join("home");
            let bin = root.path().join("bin");
            std::fs::create_dir_all(&home).unwrap();
            std::fs::create_dir_all(&bin).unwrap();

            let release_file = root.path().join("releases.json");
            let releases_json = format!(
                r#"[{{"id":1,"tag_name":"v0.10.0","draft":false,"prerelease":false,"assets":[{{"name":"{asset_file}","browser_download_url":"{asset_url}"}},{{"name":"SHA256SUMS","browser_download_url":"{sum_url}"}}]}}]"#
            );
            std::fs::write(&release_file, releases_json).unwrap();

            let host_path = std::env::var_os("PATH").unwrap_or_default();
            for tool in ["uname", "mktemp", "rm", "awk", "cat", "sh"] {
                for dir in std::env::split_paths(&host_path) {
                    let candidate = dir.join(tool);
                    if candidate.is_file() {
                        let _ = symlink(&candidate, bin.join(tool));
                        break;
                    }
                }
            }

            let mock_curl = bin.join("curl");
            std::fs::write(
                &mock_curl,
                format!(
                    r#"#!/bin/sh
URL=""
for arg in "$@"; do URL="$arg"; done
case "$URL" in
  "https://git.corbet.ch/api/v1/repos/corbet-fsl/cterm/releases?draft=false&pre-release=false&limit=50") cat "{release}" ;;
  *) echo "should not fetch invalid url: $URL" >&2; exit 22 ;;
esac
"#,
                    release = release_file.display(),
                ),
            )
            .unwrap();
            std::fs::set_permissions(&mock_curl, std::fs::Permissions::from_mode(0o755)).unwrap();

            let output = Command::new("sh")
                .arg("-c")
                .arg(remote_setup_script())
                .env("HOME", &home)
                .env("PATH", &bin)
                .output()
                .unwrap();
            assert!(
                !output.status.success(),
                "expected rejection for asset={asset_url} sum={sum_url}"
            );
            assert!(
                !home.join(".local/bin/ctermd").exists(),
                "ctermd must not be installed for asset={asset_url} sum={sum_url}"
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("Could not resolve HTTPS git.corbet.ch"),
                "unexpected stderr for asset={asset_url} sum={sum_url}: {stderr}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn ssh_tunnel_registry_keys_are_unique_for_the_same_host() {
        let first = DaemonConnection::ssh_tunnel_key("dev@example.test:2222");
        let second = DaemonConnection::ssh_tunnel_key("dev@example.test:2222");

        assert_ne!(first, second);
        assert!(first
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("ctermd-ssh-dev_example.test_2222-")));
    }

    #[test]
    fn concurrent_auto_start_spawns_daemon_only_once() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Barrier;
        use std::time::Duration;

        let socket_path = PathBuf::from(format!(
            "/tmp/cterm-test-autostart-{}.sock",
            std::process::id()
        ));
        let ready = Arc::new(AtomicBool::new(false));
        let starts = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(2));

        let mut handles = Vec::new();
        for _ in 0..2 {
            let path = socket_path.clone();
            let ready = Arc::clone(&ready);
            let starts = Arc::clone(&starts);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async move {
                    barrier.wait();
                    connect_with_auto_start(
                        &path,
                        true,
                        Duration::from_millis(5),
                        || {
                            let ready = Arc::clone(&ready);
                            async move {
                                if ready.load(Ordering::SeqCst) {
                                    Ok(())
                                } else {
                                    Err(ClientError::Connection("not started".into()))
                                }
                            }
                        },
                        || {
                            starts.fetch_add(1, Ordering::SeqCst);
                            let ready = Arc::clone(&ready);
                            std::thread::spawn(move || {
                                std::thread::sleep(Duration::from_millis(20));
                                ready.store(true, Ordering::SeqCst);
                            });
                            Ok(())
                        },
                    )
                    .await
                })
            }));
        }

        for handle in handles {
            handle.join().unwrap().expect("both callers should connect");
        }
        assert_eq!(starts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn auto_start_skipped_for_fatal_errors_and_disabled_flag() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let path = PathBuf::from(format!(
            "/tmp/cterm-test-autostart-fatal-{}.sock",
            std::process::id()
        ));

        let starts = AtomicUsize::new(0);
        let res: Result<()> = rt.block_on(connect_with_auto_start(
            &path,
            false,
            Duration::from_millis(1),
            || async { Err(ClientError::Connection("missing".into())) },
            || {
                starts.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        ));
        assert!(res.is_err());
        assert_eq!(starts.load(Ordering::SeqCst), 0);

        for fatal in [
            || ClientError::DaemonUnresponsive("wedged".into()),
            || ClientError::VersionMismatch {
                daemon: "0.0.1".into(),
                client: "0.0.2".into(),
            },
        ] {
            let res: Result<()> = rt.block_on(connect_with_auto_start(
                &path,
                true,
                Duration::from_millis(1),
                || async { Err(fatal()) },
                || {
                    starts.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            ));
            assert!(res.is_err());
            assert_eq!(starts.load(Ordering::SeqCst), 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn validate_unix_socket_owner_rejects_mismatched_uid_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("ctermd.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let euid = unsafe { libc::geteuid() };

        assert!(DaemonConnection::validate_unix_socket_owner(&sock, euid).is_ok());
        assert!(matches!(
            DaemonConnection::validate_unix_socket_owner(&sock, euid.wrapping_add(1)),
            Err(ClientError::PermissionDenied(_))
        ));

        let link = dir.path().join("link.sock");
        std::os::unix::fs::symlink(&sock, &link).unwrap();
        assert!(matches!(
            DaemonConnection::validate_unix_socket_owner(&link, euid),
            Err(ClientError::PermissionDenied(_))
        ));
    }
}
