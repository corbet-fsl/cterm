//! gRPC integration tests for ctermd
//!
//! These tests spawn a ctermd server and test the gRPC API.

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::Duration;

use cterm_headless::proto::terminal_service_client::TerminalServiceClient;
use cterm_headless::proto::*;
use tonic::transport::{Channel, Endpoint};

fn ctermd_path() -> std::path::PathBuf {
    let workspace_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();

    let debug_path = if cfg!(windows) {
        workspace_root.join("target/debug/ctermd.exe")
    } else {
        workspace_root.join("target/debug/ctermd")
    };
    let release_path = if cfg!(windows) {
        workspace_root.join("target/release/ctermd.exe")
    } else {
        workspace_root.join("target/release/ctermd")
    };

    if debug_path.exists() {
        debug_path
    } else if release_path.exists() {
        release_path
    } else {
        panic!(
            "ctermd binary not found. Tried:\n  {}\n  {}\nPlease build with: cargo build -p cterm-headless",
            debug_path.display(),
            release_path.display()
        );
    }
}

/// Helper to find an available port
fn find_available_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

/// Helper to spawn ctermd server
struct CtermdServer {
    child: Child,
    port: u16,
}

impl CtermdServer {
    fn spawn() -> Self {
        Self::spawn_with_identity("cterm")
    }

    fn spawn_with_identity(identity: &str) -> Self {
        let port = find_available_port();

        let ctermd_path = ctermd_path();

        let mut command = Command::new(&ctermd_path);
        command.args([
            "--tcp",
            "--port",
            &port.to_string(),
            "--bind",
            "127.0.0.1",
            "--identity",
            identity,
        ]);
        let child = command.spawn().unwrap_or_else(|e| {
            panic!("Failed to spawn ctermd at {}: {}", ctermd_path.display(), e)
        });

        // Give the server time to start
        std::thread::sleep(Duration::from_millis(500));

        Self { child, port }
    }

    fn address(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

fn write_auth_file(directory: &Path, byte: u8) -> PathBuf {
    let path = directory.join(format!("daemon-auth-{byte:02x}"));
    let secret = format!("{byte:02x}").repeat(32);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700)).unwrap();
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
        file.sync_all().unwrap();
    }
    path
}

#[tokio::test]
async fn test_handshake_reports_exact_protocol_version_and_daemon_identity() {
    let server = CtermdServer::spawn_with_identity("managed-integration");
    let mut client = connect(&server.address()).await;
    let response = client
        .handshake(HandshakeRequest {
            client_id: "integration-test".to_string(),
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            protocol_version: cterm_proto::PROTOCOL_VERSION,
            daemon_auth_challenge: Vec::new(),
        })
        .await
        .expect("handshake failed")
        .into_inner();

    assert_eq!(response.daemon_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(response.protocol_version, cterm_proto::PROTOCOL_VERSION);
    assert_eq!(response.daemon_identity, "managed-integration");
    assert!(response.daemon_auth_proof.is_empty());
}

#[tokio::test]
async fn test_handshake_rejects_a_different_protocol_version() {
    let server = CtermdServer::spawn();
    let mut client = connect(&server.address()).await;
    let error = client
        .handshake(HandshakeRequest {
            client_id: "outdated-integration-test".to_string(),
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            protocol_version: cterm_proto::PROTOCOL_VERSION - 1,
            daemon_auth_challenge: Vec::new(),
        })
        .await
        .expect_err("daemon accepted a mismatched protocol version");

    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
}

#[tokio::test]
async fn test_authenticated_handshake_is_fresh_and_does_not_echo_secret() {
    let directory = tempfile::tempdir().unwrap();
    let auth_file = write_auth_file(directory.path(), 0x42);
    let secret = cterm_proto::load_daemon_auth_secret(&auth_file).unwrap();
    let socket_path = if cfg!(windows) {
        PathBuf::from(format!(
            r"\\.\pipe\cterm-auth-proof-{}",
            uuid::Uuid::new_v4()
        ))
    } else {
        directory.path().join("authenticated.sock")
    };
    let _server = LocalCtermdServer::spawn(&socket_path, "managed-integration", Some(&auth_file));
    let mut client = connect_local_transport(&socket_path).await;

    let first_request = HandshakeRequest {
        client_id: "integration-test".to_string(),
        client_version: env!("CARGO_PKG_VERSION").to_string(),
        protocol_version: cterm_proto::PROTOCOL_VERSION,
        daemon_auth_challenge: vec![1; cterm_proto::DAEMON_AUTH_CHALLENGE_BYTES],
    };
    let first_response = client
        .handshake(first_request.clone())
        .await
        .expect("authenticated handshake failed")
        .into_inner();
    assert!(cterm_proto::verify_managed_daemon_auth_proof(
        &secret,
        &first_request,
        &first_response,
    ));
    assert_ne!(first_response.daemon_auth_proof, vec![0x42; 32]);

    let second_request = HandshakeRequest {
        daemon_auth_challenge: vec![2; cterm_proto::DAEMON_AUTH_CHALLENGE_BYTES],
        ..first_request.clone()
    };
    let second_response = client
        .handshake(second_request.clone())
        .await
        .expect("second authenticated handshake failed")
        .into_inner();
    assert!(cterm_proto::verify_managed_daemon_auth_proof(
        &secret,
        &second_request,
        &second_response,
    ));
    assert!(!cterm_proto::verify_managed_daemon_auth_proof(
        &secret,
        &second_request,
        &first_response,
    ));
    assert_ne!(
        first_response.daemon_auth_proof,
        second_response.daemon_auth_proof
    );

    let missing_challenge = HandshakeRequest {
        daemon_auth_challenge: Vec::new(),
        ..first_request
    };
    assert!(client.handshake(missing_challenge).await.is_err());
}

#[tokio::test]
async fn test_managed_daemon_launches_on_the_exact_local_transport() {
    let temp = tempfile::tempdir().unwrap();
    let socket_path = if cfg!(windows) {
        std::path::PathBuf::from(format!(
            r"\\.\pipe\cterm-managed-integration-{}",
            uuid::Uuid::new_v4()
        ))
    } else {
        temp.path().join("managed.sock")
    };
    let auth_file = write_auth_file(temp.path(), 0x42);
    let config = cterm_client::ManagedDaemonConfig::new(
        socket_path.clone(),
        ctermd_path(),
        "managed-integration".to_string(),
        auth_file,
    )
    .unwrap();

    let connection = cterm_client::DaemonConnection::connect_managed(&config)
        .await
        .expect("managed daemon connection failed");
    assert_eq!(connection.info().socket_path.as_ref(), Some(&socket_path));
    assert_eq!(connection.info().daemon_identity, "managed-integration");
    assert_eq!(
        connection.info().protocol_version,
        cterm_proto::PROTOCOL_VERSION
    );
    assert_eq!(connection.info().daemon_version, env!("CARGO_PKG_VERSION"));

    let relaunch_error = connection.relaunch_daemon("").await.unwrap_err();
    assert!(matches!(
        relaunch_error,
        cterm_client::ClientError::Grpc(status)
            if status.code() == tonic::Code::FailedPrecondition
    ));
    connection.shutdown(false).await.unwrap();
}

struct LocalCtermdServer {
    child: Child,
}

impl LocalCtermdServer {
    fn spawn(socket_path: &Path, identity: &str, auth_file: Option<&Path>) -> Self {
        let mut command = Command::new(ctermd_path());
        command
            .arg("--listen")
            .arg(socket_path)
            .arg("--foreground")
            .arg("--identity")
            .arg(identity);
        if let Some(path) = auth_file {
            command.arg("--daemon-auth-file").arg(path);
        }
        let child = command.spawn().expect("failed to spawn local ctermd");
        std::thread::sleep(Duration::from_millis(500));
        Self { child }
    }
}

impl Drop for LocalCtermdServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn test_managed_connection_rejects_wrong_or_missing_server_proof() {
    for server_secret in [Some(0x11), None] {
        let directory = tempfile::tempdir().unwrap();
        let socket_path = if cfg!(windows) {
            PathBuf::from(format!(
                r"\\.\pipe\cterm-auth-rejection-{}",
                uuid::Uuid::new_v4()
            ))
        } else {
            directory.path().join("managed.sock")
        };
        let server_auth = server_secret.map(|byte| write_auth_file(directory.path(), byte));
        let client_auth = write_auth_file(directory.path(), 0x42);
        let _server =
            LocalCtermdServer::spawn(&socket_path, "managed-integration", server_auth.as_deref());
        let config = cterm_client::ManagedDaemonConfig::new(
            socket_path,
            ctermd_path(),
            "managed-integration".to_string(),
            client_auth,
        )
        .unwrap();

        let error = match cterm_client::DaemonConnection::connect_managed(&config).await {
            Ok(_) => panic!("managed connection accepted an invalid server proof"),
            Err(error) => error,
        };
        assert!(matches!(
            error,
            cterm_client::ClientError::DaemonAuthenticationFailed
        ));
    }
}

impl Drop for CtermdServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Connect to the gRPC server
async fn connect(addr: &str) -> TerminalServiceClient<Channel> {
    // Retry connection a few times
    for i in 0..10 {
        match TerminalServiceClient::connect(addr.to_string()).await {
            Ok(client) => return client,
            Err(_) if i < 9 => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(e) => panic!("Failed to connect to ctermd: {}", e),
        }
    }
    unreachable!()
}

async fn connect_local_transport(path: &Path) -> TerminalServiceClient<Channel> {
    let endpoint = Endpoint::try_from("http://[::]:50051").unwrap();

    #[cfg(unix)]
    let channel = {
        let path = path.to_owned();
        endpoint
            .connect_with_connector(tower::service_fn(move |_| {
                let path = path.clone();
                async move {
                    tokio::net::UnixStream::connect(path)
                        .await
                        .map(hyper_util::rt::TokioIo::new)
                }
            }))
            .await
            .unwrap()
    };

    #[cfg(windows)]
    let channel = {
        let name = path.to_string_lossy().into_owned();
        endpoint
            .connect_with_connector(tower::service_fn(move |_| {
                let name = name.clone();
                async move {
                    tokio::net::windows::named_pipe::ClientOptions::new()
                        .open(&name)
                        .map(hyper_util::rt::TokioIo::new)
                }
            }))
            .await
            .unwrap()
    };

    TerminalServiceClient::new(channel)
}

#[tokio::test]
async fn test_create_and_list_sessions() {
    let server = CtermdServer::spawn();
    let mut client = connect(&server.address()).await;

    // Initially no sessions
    let response = client
        .list_sessions(ListSessionsRequest {})
        .await
        .expect("list_sessions failed");
    assert!(
        response.get_ref().sessions.is_empty(),
        "Expected no sessions initially"
    );

    // Create a session
    let create_response = client
        .create_session(CreateSessionRequest {
            cols: 80,
            rows: 24,
            shell: None,
            args: vec![],
            cwd: None,
            env: Default::default(),
            term: None,
            ssh: None,
            pixel_width: 0,
            pixel_height: 0,
            base_palette: None,
            theme_appearance: 0,
            window_visibility: 0,
            cursor_style: None,
            cursor_blink: None,
        })
        .await
        .expect("create_session failed");

    let session_id = create_response.get_ref().session_id.clone();
    assert!(!session_id.is_empty(), "Session ID should not be empty");
    assert_eq!(create_response.get_ref().cols, 80);
    assert_eq!(create_response.get_ref().rows, 24);

    // Keep the daemon alive across the post-destroy list check just like a UI client.
    let _events = client
        .stream_daemon_events(StreamDaemonEventsRequest {})
        .await
        .expect("stream_daemon_events failed")
        .into_inner();

    // List sessions should now show one
    let response = client
        .list_sessions(ListSessionsRequest {})
        .await
        .expect("list_sessions failed");
    assert_eq!(response.get_ref().sessions.len(), 1);
    assert_eq!(response.get_ref().sessions[0].session_id, session_id);

    // Destroy the session
    let destroy_response = client
        .destroy_session(DestroySessionRequest {
            session_id: session_id.clone(),
            signal: None,
        })
        .await
        .expect("destroy_session failed");
    assert!(destroy_response.get_ref().success);

    // List should be empty again
    let response = client
        .list_sessions(ListSessionsRequest {})
        .await
        .expect("list_sessions failed");
    assert!(response.get_ref().sessions.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn test_tty_file_transfer_consent_replay_and_relaunch_refusal() {
    let server = CtermdServer::spawn();
    let mut client = connect(&server.address()).await;
    let create_response = client
        .create_session(CreateSessionRequest {
            cols: 80,
            rows: 24,
            shell: Some("/bin/sh".to_string()),
            args: vec![
                "-c".to_string(),
                "printf '\\033]5113;ac=send;id=grpc-consent\\033\\\\'; sleep 30".to_string(),
            ],
            cwd: None,
            env: Default::default(),
            term: Some("xterm-256color".to_string()),
            ssh: None,
            pixel_width: 0,
            pixel_height: 0,
            base_palette: None,
            theme_appearance: 0,
            window_visibility: 0,
            cursor_style: None,
            cursor_blink: None,
        })
        .await
        .expect("create_session failed")
        .into_inner();

    // Subscribe after the child has emitted its request. The daemon must replay
    // the live consent token rather than losing it between UI reconnects.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut events = client
        .stream_events(StreamEventsRequest {
            session_id: create_response.session_id.clone(),
            fail_on_lag: true,
        })
        .await
        .expect("stream_events failed")
        .into_inner();
    let approval = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let event = events
                .message()
                .await
                .expect("event stream failed")
                .expect("event stream closed before consent");
            if let Some(terminal_event::Event::TtyFileTransferApproval(approval)) = event.event {
                break approval;
            }
        }
    })
    .await
    .expect("OSC 5113 consent event timed out");
    assert_eq!(approval.transfer_id, "grpc-consent");
    assert_eq!(approval.direction, TtyFileTransferDirection::Send as i32);
    assert!((1..=60_000).contains(&approval.expires_in_ms));

    let relaunch_error = client
        .relaunch_daemon(RelaunchDaemonRequest {
            binary_path: String::new(),
        })
        .await
        .expect_err("daemon relaunched with a live filesystem consent token");
    assert_eq!(relaunch_error.code(), tonic::Code::FailedPrecondition);

    let decision = client
        .respond_tty_file_transfer_approval(RespondTtyFileTransferApprovalRequest {
            session_id: create_response.session_id.clone(),
            request_id: approval.request_id,
            approve: false,
        })
        .await
        .expect("denial RPC failed")
        .into_inner();
    assert!(decision.success);
    let duplicate = client
        .respond_tty_file_transfer_approval(RespondTtyFileTransferApprovalRequest {
            session_id: create_response.session_id.clone(),
            request_id: approval.request_id,
            approve: true,
        })
        .await
        .expect("duplicate decision RPC failed")
        .into_inner();
    assert!(!duplicate.success);

    client
        .destroy_session(DestroySessionRequest {
            session_id: create_response.session_id,
            signal: None,
        })
        .await
        .expect("destroy_session failed");
}

#[tokio::test]
async fn test_get_session() {
    let server = CtermdServer::spawn();
    let mut client = connect(&server.address()).await;

    // Create a session
    let create_response = client
        .create_session(CreateSessionRequest {
            cols: 100,
            rows: 30,
            shell: None,
            args: vec![],
            cwd: None,
            env: Default::default(),
            term: None,
            ssh: None,
            pixel_width: 0,
            pixel_height: 0,
            base_palette: None,
            theme_appearance: 0,
            window_visibility: 0,
            cursor_style: None,
            cursor_blink: None,
        })
        .await
        .expect("create_session failed");

    let session_id = create_response.get_ref().session_id.clone();

    // Get session info
    let response = client
        .get_session(GetSessionRequest {
            session_id: session_id.clone(),
        })
        .await
        .expect("get_session failed");

    let session = response.get_ref().session.as_ref().unwrap();
    assert_eq!(session.session_id, session_id);
    assert_eq!(session.cols, 100);
    assert_eq!(session.rows, 30);
    assert!(session.running);

    let response = client
        .set_session_frontend_state(SetSessionFrontendStateRequest {
            session_id: session_id.clone(),
            theme_appearance: Some(FrontendTheme::Light as i32),
            window_visibility: Some(FrontendVisibility::Hidden as i32),
        })
        .await
        .expect("set_session_frontend_state failed");
    assert!(response.get_ref().success);

    let error = client
        .set_session_frontend_state(SetSessionFrontendStateRequest {
            session_id: session_id.clone(),
            theme_appearance: None,
            window_visibility: None,
        })
        .await
        .expect_err("empty frontend state update should fail");
    assert_eq!(error.code(), tonic::Code::InvalidArgument);

    // Cleanup
    let _ = client
        .destroy_session(DestroySessionRequest {
            session_id,
            signal: None,
        })
        .await;
}

// This test uses `cat` to echo input back, which requires Unix-like behavior.
// On Windows, cmd.exe's `more` doesn't work the same way.
#[cfg(unix)]
#[tokio::test]
async fn test_write_input_and_get_screen() {
    let server = CtermdServer::spawn();
    let mut client = connect(&server.address()).await;

    // Create a session with cat command to echo input
    let create_response = client
        .create_session(CreateSessionRequest {
            cols: 80,
            rows: 24,
            shell: Some("/bin/sh".to_string()),
            args: vec!["-c".to_string(), "cat".to_string()],
            cwd: None,
            env: Default::default(),
            term: Some("xterm".to_string()),
            ssh: None,
            pixel_width: 0,
            pixel_height: 0,
            base_palette: None,
            theme_appearance: 0,
            window_visibility: 0,
            cursor_style: None,
            cursor_blink: None,
        })
        .await
        .expect("create_session failed");

    let session_id = create_response.get_ref().session_id.clone();

    // Give the shell time to start
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Write some input
    let write_response = client
        .write_input(WriteInputRequest {
            session_id: session_id.clone(),
            data: b"hello\n".to_vec(),
        })
        .await
        .expect("write_input failed");

    assert!(write_response.get_ref().bytes_written > 0);

    // Give it time to process
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Get screen text
    let screen_response = client
        .get_screen_text(GetScreenTextRequest {
            session_id: session_id.clone(),
            include_scrollback: false,
            start_row: None,
            end_row: None,
        })
        .await
        .expect("get_screen_text failed");

    // The output should contain "hello" somewhere
    let screen_text = screen_response.get_ref().lines.join("\n");
    assert!(
        screen_text.contains("hello"),
        "Screen should contain 'hello', got: {:?}",
        screen_text
    );

    // Cleanup
    let _ = client
        .destroy_session(DestroySessionRequest {
            session_id,
            signal: None,
        })
        .await;
}

#[cfg(windows)]
#[tokio::test]
async fn test_stream_input_reaches_conpty() {
    let server = CtermdServer::spawn();
    let mut client = connect(&server.address()).await;

    let create_response = client
        .create_session(CreateSessionRequest {
            cols: 80,
            rows: 24,
            shell: Some("cmd.exe".to_string()),
            args: vec!["/Q".to_string()],
            cwd: None,
            env: Default::default(),
            term: Some("xterm".to_string()),
            ssh: None,
            pixel_width: 640,
            pixel_height: 384,
            base_palette: None,
            theme_appearance: 0,
            window_visibility: 0,
            cursor_style: None,
            cursor_blink: None,
        })
        .await
        .expect("create_session failed");

    let session_id = create_response.get_ref().session_id.clone();
    let marker = "cterm_windows_stream_input";
    let input = tokio_stream::iter([WriteInputRequest {
        session_id: session_id.clone(),
        data: format!("echo {marker}\r").into_bytes(),
    }]);
    let response = client
        .stream_input(input)
        .await
        .expect("stream_input failed");
    assert!(response.get_ref().total_bytes_written > 0);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let screen_text = loop {
        let response = client
            .get_screen_text(GetScreenTextRequest {
                session_id: session_id.clone(),
                include_scrollback: false,
                start_row: None,
                end_row: None,
            })
            .await
            .expect("get_screen_text failed");
        let text = response.get_ref().lines.join("\n");
        if text.contains(marker) || tokio::time::Instant::now() >= deadline {
            break text;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(
        screen_text.contains(marker),
        "streamed input did not reach ConPTY; screen was: {screen_text:?}"
    );

    let _ = client
        .destroy_session(DestroySessionRequest {
            session_id,
            signal: None,
        })
        .await;
}

#[tokio::test]
async fn test_resize() {
    let server = CtermdServer::spawn();
    let mut client = connect(&server.address()).await;

    // Create a session
    let create_response = client
        .create_session(CreateSessionRequest {
            cols: 80,
            rows: 24,
            shell: None,
            args: vec![],
            cwd: None,
            env: Default::default(),
            term: None,
            ssh: None,
            pixel_width: 640,
            pixel_height: 384,
            base_palette: None,
            theme_appearance: 0,
            window_visibility: 0,
            cursor_style: None,
            cursor_blink: None,
        })
        .await
        .expect("create_session failed");

    let session_id = create_response.get_ref().session_id.clone();

    // Resize
    let resize_response = client
        .resize(ResizeRequest {
            session_id: session_id.clone(),
            cols: 120,
            rows: 40,
            pixel_width: 1080,
            pixel_height: 800,
        })
        .await
        .expect("resize failed");

    assert!(resize_response.get_ref().success);

    // Verify new size
    let response = client
        .get_session(GetSessionRequest {
            session_id: session_id.clone(),
        })
        .await
        .expect("get_session failed");

    let session = response.get_ref().session.as_ref().unwrap();
    assert_eq!(session.cols, 120);
    assert_eq!(session.rows, 40);

    // Cleanup
    let _ = client
        .destroy_session(DestroySessionRequest {
            session_id,
            signal: None,
        })
        .await;
}

#[tokio::test]
async fn test_get_cursor() {
    let server = CtermdServer::spawn();
    let mut client = connect(&server.address()).await;

    // Create a session
    let create_response = client
        .create_session(CreateSessionRequest {
            cols: 80,
            rows: 24,
            shell: None,
            args: vec![],
            cwd: None,
            env: Default::default(),
            term: None,
            ssh: None,
            pixel_width: 0,
            pixel_height: 0,
            base_palette: None,
            theme_appearance: 0,
            window_visibility: 0,
            cursor_style: Some(CursorStyle::Bar as i32),
            cursor_blink: Some(false),
        })
        .await
        .expect("create_session failed");

    let session_id = create_response.get_ref().session_id.clone();

    // Give shell time to start
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Get cursor position
    let cursor_response = client
        .get_cursor(GetCursorRequest {
            session_id: session_id.clone(),
        })
        .await
        .expect("get_cursor failed");

    let cursor = cursor_response.get_ref().cursor.as_ref().unwrap();
    // Cursor should be visible
    assert!(cursor.visible);
    assert_eq!(cursor.style, CursorStyle::Bar as i32);

    // Cleanup
    let _ = client
        .destroy_session(DestroySessionRequest {
            session_id,
            signal: None,
        })
        .await;
}

#[tokio::test]
async fn test_get_screen_full() {
    let server = CtermdServer::spawn();
    let mut client = connect(&server.address()).await;

    // Create a session
    let create_response = client
        .create_session(CreateSessionRequest {
            cols: 80,
            rows: 24,
            shell: None,
            args: vec![],
            cwd: None,
            env: Default::default(),
            term: None,
            ssh: None,
            pixel_width: 0,
            pixel_height: 0,
            base_palette: None,
            theme_appearance: 0,
            window_visibility: 0,
            cursor_style: None,
            cursor_blink: None,
        })
        .await
        .expect("create_session failed");

    let session_id = create_response.get_ref().session_id.clone();

    // Give shell time to start
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Get full screen state
    let screen_response = client
        .get_screen(GetScreenRequest {
            session_id: session_id.clone(),
            include_scrollback: false,
        })
        .await
        .expect("get_screen failed");

    let screen = screen_response.get_ref();
    assert_eq!(screen.cols, 80);
    assert_eq!(screen.rows, 24);
    assert!(screen.cursor.is_some());
    // Should have 24 visible rows
    assert_eq!(screen.visible_rows.len(), 24);

    // Cleanup
    let _ = client
        .destroy_session(DestroySessionRequest {
            session_id,
            signal: None,
        })
        .await;
}

#[tokio::test]
async fn test_multiple_sessions() {
    let server = CtermdServer::spawn();
    let mut client = connect(&server.address()).await;

    // Create multiple sessions
    let mut session_ids = Vec::new();
    for _ in 0..3 {
        let response = client
            .create_session(CreateSessionRequest {
                cols: 80,
                rows: 24,
                shell: None,
                args: vec![],
                cwd: None,
                env: Default::default(),
                term: None,
                ssh: None,
                pixel_width: 0,
                pixel_height: 0,
                base_palette: None,
                theme_appearance: 0,
                window_visibility: 0,
                cursor_style: None,
                cursor_blink: None,
            })
            .await
            .expect("create_session failed");
        session_ids.push(response.get_ref().session_id.clone());
    }

    // Keep the daemon alive across the post-destroy list check just like a UI client.
    let _events = client
        .stream_daemon_events(StreamDaemonEventsRequest {})
        .await
        .expect("stream_daemon_events failed")
        .into_inner();

    // List should show 3 sessions
    let response = client
        .list_sessions(ListSessionsRequest {})
        .await
        .expect("list_sessions failed");
    assert_eq!(response.get_ref().sessions.len(), 3);

    // Destroy all
    for session_id in session_ids {
        let _ = client
            .destroy_session(DestroySessionRequest {
                session_id,
                signal: None,
            })
            .await;
    }

    // Should be empty
    let response = client
        .list_sessions(ListSessionsRequest {})
        .await
        .expect("list_sessions failed");
    assert!(response.get_ref().sessions.is_empty());
}

#[tokio::test]
async fn test_invalid_session_id() {
    let server = CtermdServer::spawn();
    let mut client = connect(&server.address()).await;

    // Try to get a non-existent session
    let result = client
        .get_session(GetSessionRequest {
            session_id: "nonexistent-session-id".to_string(),
        })
        .await;

    assert!(result.is_err(), "Should fail for invalid session ID");
}

/// Read the next daemon-wide event, failing on timeout, stream error, or
/// a closed stream.
async fn next_daemon_event(stream: &mut tonic::Streaming<DaemonEvent>) -> DaemonEvent {
    tokio::time::timeout(Duration::from_secs(10), stream.message())
        .await
        .expect("timed out waiting for daemon event")
        .expect("daemon event stream failed")
        .expect("daemon event stream ended early")
}

fn spawn_session_request() -> CreateSessionRequest {
    CreateSessionRequest {
        cols: 80,
        rows: 24,
        shell: None,
        args: vec![],
        cwd: None,
        env: Default::default(),
        term: None,
        ssh: None,
        pixel_width: 0,
        pixel_height: 0,
        base_palette: None,
        theme_appearance: 0,
        window_visibility: 0,
        cursor_style: None,
        cursor_blink: None,
    }
}

#[tokio::test]
async fn test_daemon_events_broadcast_session_lifecycle() {
    let server = CtermdServer::spawn();
    let mut subscriber = connect(&server.address()).await;
    let mut actor = connect(&server.address()).await;

    let mut events = subscriber
        .stream_daemon_events(StreamDaemonEventsRequest {})
        .await
        .expect("stream_daemon_events failed")
        .into_inner();

    // A session created by another client arrives as SessionCreated.
    let session_id = actor
        .create_session(spawn_session_request())
        .await
        .expect("create_session failed")
        .get_ref()
        .session_id
        .clone();
    match next_daemon_event(&mut events).await.event {
        Some(daemon_event::Event::SessionCreated(event)) => {
            let info = event.session.expect("created event without session");
            assert_eq!(info.session_id, session_id);
        }
        other => panic!("expected SessionCreated, got {other:?}"),
    }

    // Destroying it arrives as SessionDestroyed.
    actor
        .destroy_session(DestroySessionRequest {
            session_id: session_id.clone(),
            signal: None,
        })
        .await
        .expect("destroy_session failed");
    match next_daemon_event(&mut events).await.event {
        Some(daemon_event::Event::SessionDestroyed(event)) => {
            assert_eq!(event.session_id, session_id);
        }
        other => panic!("expected SessionDestroyed, got {other:?}"),
    }
}

#[tokio::test]
async fn test_daemon_events_broadcast_metadata_changes() {
    let server = CtermdServer::spawn();
    let mut subscriber = connect(&server.address()).await;
    let mut actor = connect(&server.address()).await;

    let mut events = subscriber
        .stream_daemon_events(StreamDaemonEventsRequest {})
        .await
        .expect("stream_daemon_events failed")
        .into_inner();

    let session_id = actor
        .create_session(spawn_session_request())
        .await
        .expect("create_session failed")
        .get_ref()
        .session_id
        .clone();
    // Drain the creation event so only metadata events remain.
    assert!(matches!(
        next_daemon_event(&mut events).await.event,
        Some(daemon_event::Event::SessionCreated(_))
    ));

    // A title change broadcasts the full current metadata.
    actor
        .set_session_title(SetSessionTitleRequest {
            session_id: session_id.clone(),
            custom_title: "renamed".to_string(),
        })
        .await
        .expect("set_session_title failed");
    match next_daemon_event(&mut events).await.event {
        Some(daemon_event::Event::SessionMetadataChanged(event)) => {
            assert_eq!(event.session_id, session_id);
            assert_eq!(event.custom_title, "renamed");
        }
        other => panic!("expected SessionMetadataChanged, got {other:?}"),
    }

    // A masked metadata update broadcasts the merged values.
    actor
        .set_session_metadata(SetSessionMetadataRequest {
            session_id: session_id.clone(),
            custom_title: String::new(),
            tab_color: "#ff0000".to_string(),
            template_name: String::new(),
            fields_mask: 0b010,
        })
        .await
        .expect("set_session_metadata failed");
    match next_daemon_event(&mut events).await.event {
        Some(daemon_event::Event::SessionMetadataChanged(event)) => {
            assert_eq!(event.session_id, session_id);
            assert_eq!(event.custom_title, "renamed");
            assert_eq!(event.tab_color, "#ff0000");
        }
        other => panic!("expected SessionMetadataChanged, got {other:?}"),
    }

    // A zero mask changes nothing and broadcasts nothing.
    actor
        .set_session_metadata(SetSessionMetadataRequest {
            session_id: session_id.clone(),
            custom_title: "ignored".to_string(),
            tab_color: String::new(),
            template_name: String::new(),
            fields_mask: 0,
        })
        .await
        .expect("set_session_metadata failed");
    let quiet = tokio::time::timeout(Duration::from_secs(1), events.message()).await;
    assert!(
        quiet.is_err(),
        "zero-mask metadata update must not broadcast, got {quiet:?}"
    );

    actor
        .destroy_session(DestroySessionRequest {
            session_id,
            signal: None,
        })
        .await
        .expect("destroy_session failed");
}

#[tokio::test]
async fn test_transfer_preauth_mint_list_revoke_roundtrip() {
    let server = CtermdServer::spawn();
    let mut client = connect(&server.address()).await;
    let session_id = client
        .create_session(spawn_session_request())
        .await
        .expect("create_session failed")
        .get_ref()
        .session_id
        .clone();

    // Unknown sessions fail closed with NotFound on every pre-auth RPC.
    for result in [
        client
            .pre_authorize_transfer(PreAuthorizeTransferRequest {
                session_id: "no-such-session".to_string(),
                transfer_id: None,
            })
            .await
            .map(|_| ()),
        client
            .list_transfer_pre_authorizations(ListTransferPreAuthorizationsRequest {
                session_id: "no-such-session".to_string(),
            })
            .await
            .map(|_| ()),
        client
            .revoke_transfer_pre_authorization(RevokeTransferPreAuthorizationRequest {
                session_id: "no-such-session".to_string(),
                transfer_id: None,
            })
            .await
            .map(|_| ()),
    ] {
        let error = result.expect_err("pre-auth RPC must fail for unknown sessions");
        assert_eq!(error.code(), tonic::Code::NotFound);
    }

    let list = async |client: &mut TerminalServiceClient<Channel>| {
        client
            .list_transfer_pre_authorizations(ListTransferPreAuthorizationsRequest {
                session_id: session_id.clone(),
            })
            .await
            .expect("list failed")
            .into_inner()
            .authorizations
    };
    assert!(list(&mut client).await.is_empty());

    // Mint an exact binding and a wildcard; listing shows both, exact first.
    assert!(
        client
            .pre_authorize_transfer(PreAuthorizeTransferRequest {
                session_id: session_id.clone(),
                transfer_id: Some("xfer-1".to_string()),
            })
            .await
            .expect("mint failed")
            .get_ref()
            .success
    );
    assert!(
        client
            .pre_authorize_transfer(PreAuthorizeTransferRequest {
                session_id: session_id.clone(),
                transfer_id: None,
            })
            .await
            .expect("mint failed")
            .get_ref()
            .success
    );
    let entries: Vec<Option<String>> = list(&mut client)
        .await
        .into_iter()
        .map(|entry| entry.transfer_id)
        .collect();
    assert_eq!(entries, vec![Some("xfer-1".to_string()), None]);

    // Revoking the exact binding leaves the wildcard; revoking the wildcard
    // empties the set; revoking again reports nothing armed.
    assert!(
        client
            .revoke_transfer_pre_authorization(RevokeTransferPreAuthorizationRequest {
                session_id: session_id.clone(),
                transfer_id: Some("xfer-1".to_string()),
            })
            .await
            .expect("revoke failed")
            .get_ref()
            .revoked
    );
    let entries: Vec<Option<String>> = list(&mut client)
        .await
        .into_iter()
        .map(|entry| entry.transfer_id)
        .collect();
    assert_eq!(entries, vec![None]);
    assert!(
        client
            .revoke_transfer_pre_authorization(RevokeTransferPreAuthorizationRequest {
                session_id: session_id.clone(),
                transfer_id: None,
            })
            .await
            .expect("revoke failed")
            .get_ref()
            .revoked
    );
    assert!(list(&mut client).await.is_empty());
    assert!(
        !client
            .revoke_transfer_pre_authorization(RevokeTransferPreAuthorizationRequest {
                session_id: session_id.clone(),
                transfer_id: None,
            })
            .await
            .expect("revoke failed")
            .get_ref()
            .revoked
    );

    client
        .destroy_session(DestroySessionRequest {
            session_id,
            signal: None,
        })
        .await
        .expect("destroy_session failed");
}

#[cfg(unix)]
#[tokio::test]
async fn test_transfer_preauth_skips_one_live_dialog() {
    let server = CtermdServer::spawn();
    let mut client = connect(&server.address()).await;
    // The shell emits two sends; the minted wildcard must skip exactly the
    // first dialog while the second one still prompts.
    let create_response = client
        .create_session(CreateSessionRequest {
            cols: 80,
            rows: 24,
            shell: Some("/bin/sh".to_string()),
            args: vec![
                "-c".to_string(),
                "sleep 1; printf '\\033]5113;ac=send;id=preauth-first\\033\\\\'; sleep 3; printf '\\033]5113;ac=send;id=preauth-second\\033\\\\'; sleep 30".to_string(),
            ],
            cwd: None,
            env: Default::default(),
            term: Some("xterm-256color".to_string()),
            ssh: None,
            pixel_width: 0,
            pixel_height: 0,
            base_palette: None,
            theme_appearance: 0,
            window_visibility: 0,
            cursor_style: None,
            cursor_blink: None,
        })
        .await
        .expect("create_session failed")
        .into_inner();

    client
        .pre_authorize_transfer(PreAuthorizeTransferRequest {
            session_id: create_response.session_id.clone(),
            transfer_id: None,
        })
        .await
        .expect("mint failed");

    let mut events = client
        .stream_events(StreamEventsRequest {
            session_id: create_response.session_id.clone(),
            fail_on_lag: true,
        })
        .await
        .expect("stream_events failed")
        .into_inner();
    // After the first send the wildcard must be consumed (bisects worker
    // evaluation from event delivery if anything below fails).
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let authorizations = client
        .list_transfer_pre_authorizations(ListTransferPreAuthorizationsRequest {
            session_id: create_response.session_id.clone(),
        })
        .await
        .expect("list failed")
        .into_inner()
        .authorizations;
    assert!(
        authorizations.is_empty(),
        "first send must consume the wildcard"
    );

    // The only approval that may ever arrive is the second send's.
    let approval = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = events
                .message()
                .await
                .expect("event stream failed")
                .expect("event stream closed before the second consent");
            if let Some(terminal_event::Event::TtyFileTransferApproval(approval)) = event.event {
                break approval;
            }
        }
    })
    .await
    .expect("second send must still prompt after one pre-authorized skip");
    assert_eq!(approval.transfer_id, "preauth-second");

    client
        .destroy_session(DestroySessionRequest {
            session_id: create_response.session_id,
            signal: None,
        })
        .await
        .expect("destroy_session failed");
}

#[cfg(unix)]
#[tokio::test]
async fn test_transfer_preauth_client_methods_roundtrip() {
    let directory = tempfile::tempdir().expect("tempdir failed");
    let socket_path = directory.path().join("preauth-ctermd.sock");
    let _server = LocalCtermdServer::spawn(&socket_path, "cterm", None);
    let connection = cterm_client::DaemonConnection::connect_unix(&socket_path, false).await;

    // DaemonConnection may need a moment while a cold daemon starts.
    let connection = match connection {
        Ok(connection) => connection,
        Err(_) => {
            tokio::time::sleep(Duration::from_millis(500)).await;
            cterm_client::DaemonConnection::connect_unix(&socket_path, false)
                .await
                .expect("daemon client connect failed")
        }
    };

    let sessions = connection
        .list_sessions()
        .await
        .expect("list_sessions failed");
    assert!(sessions.is_empty());

    // Pre-auth RPCs through the UI client surface fail closed on ghosts.
    assert!(connection
        .pre_authorize_transfer("no-such-session", None)
        .await
        .is_err());
    assert!(connection
        .list_transfer_pre_authorizations("no-such-session")
        .await
        .is_err());
    assert!(connection
        .revoke_transfer_pre_authorization("no-such-session", None)
        .await
        .is_err());
}

#[tokio::test]
async fn test_attached_clients_tracks_active_streams_only() {
    let server = CtermdServer::spawn();
    let mut client = connect(&server.address()).await;

    let session_id = client
        .create_session(spawn_session_request())
        .await
        .expect("create_session failed")
        .into_inner()
        .session_id;

    async fn get_attached(c: &mut TerminalServiceClient<Channel>, sid: &str) -> u32 {
        c.get_session(GetSessionRequest {
            session_id: sid.to_string(),
        })
        .await
        .unwrap()
        .into_inner()
        .session
        .unwrap()
        .attached_clients
    }

    assert_eq!(get_attached(&mut client, &session_id).await, 0);

    // Stateless attach_session snapshot call does not bump attached_clients.
    let _ = client
        .attach_session(AttachSessionRequest {
            session_id: session_id.clone(),
            cols: 80,
            rows: 24,
            want_screen_snapshot: true,
        })
        .await
        .expect("attach_session failed");
    assert_eq!(get_attached(&mut client, &session_id).await, 0);

    // Each live output stream increments and decrements attached_clients via RAII.
    let stream1 = client
        .stream_output(StreamOutputRequest {
            session_id: session_id.clone(),
            after_sequence: None,
            fail_on_lag: false,
        })
        .await
        .expect("stream_output 1 failed")
        .into_inner();
    assert_eq!(get_attached(&mut client, &session_id).await, 1);

    let stream2 = client
        .stream_output(StreamOutputRequest {
            session_id: session_id.clone(),
            after_sequence: None,
            fail_on_lag: false,
        })
        .await
        .expect("stream_output 2 failed")
        .into_inner();
    assert_eq!(get_attached(&mut client, &session_id).await, 2);

    drop(stream1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(get_attached(&mut client, &session_id).await, 1);

    drop(stream2);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(get_attached(&mut client, &session_id).await, 0);

    // Destroying the last session with no active streams shuts the daemon down.
    client
        .destroy_session(DestroySessionRequest {
            session_id,
            signal: None,
        })
        .await
        .expect("destroy_session failed");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        client.list_sessions(ListSessionsRequest {}).await.is_err(),
        "daemon should have exited after destroying the last session"
    );
}

/// Minimal wrapper reproducing v0.1.0 (`148369d`) `AttachSession` /
/// `DetachSession` attachment-counting semantics on top of the current service.
struct LegacyV010TerminalService {
    inner: cterm_headless::service::TerminalServiceImpl,
    sessions: std::sync::Arc<cterm_headless::session::SessionManager>,
}

#[tonic::async_trait]
impl cterm_headless::proto::terminal_service_server::TerminalService for LegacyV010TerminalService {
    async fn create_session(
        &self,
        req: tonic::Request<CreateSessionRequest>,
    ) -> Result<tonic::Response<CreateSessionResponse>, tonic::Status> {
        self.inner.create_session(req).await
    }
    async fn list_sessions(
        &self,
        req: tonic::Request<ListSessionsRequest>,
    ) -> Result<tonic::Response<ListSessionsResponse>, tonic::Status> {
        self.inner.list_sessions(req).await
    }
    async fn get_session(
        &self,
        req: tonic::Request<GetSessionRequest>,
    ) -> Result<tonic::Response<GetSessionResponse>, tonic::Status> {
        self.inner.get_session(req).await
    }
    async fn destroy_session(
        &self,
        req: tonic::Request<DestroySessionRequest>,
    ) -> Result<tonic::Response<DestroySessionResponse>, tonic::Status> {
        self.inner.destroy_session(req).await
    }
    async fn set_session_title(
        &self,
        req: tonic::Request<SetSessionTitleRequest>,
    ) -> Result<tonic::Response<SetSessionTitleResponse>, tonic::Status> {
        self.inner.set_session_title(req).await
    }
    async fn pre_authorize_transfer(
        &self,
        req: tonic::Request<PreAuthorizeTransferRequest>,
    ) -> Result<tonic::Response<PreAuthorizeTransferResponse>, tonic::Status> {
        self.inner.pre_authorize_transfer(req).await
    }
    async fn list_transfer_pre_authorizations(
        &self,
        req: tonic::Request<ListTransferPreAuthorizationsRequest>,
    ) -> Result<tonic::Response<ListTransferPreAuthorizationsResponse>, tonic::Status> {
        self.inner.list_transfer_pre_authorizations(req).await
    }
    async fn revoke_transfer_pre_authorization(
        &self,
        req: tonic::Request<RevokeTransferPreAuthorizationRequest>,
    ) -> Result<tonic::Response<RevokeTransferPreAuthorizationResponse>, tonic::Status> {
        self.inner.revoke_transfer_pre_authorization(req).await
    }
    async fn set_session_metadata(
        &self,
        req: tonic::Request<SetSessionMetadataRequest>,
    ) -> Result<tonic::Response<SetSessionMetadataResponse>, tonic::Status> {
        self.inner.set_session_metadata(req).await
    }
    async fn set_session_palette(
        &self,
        req: tonic::Request<SetSessionPaletteRequest>,
    ) -> Result<tonic::Response<SetSessionPaletteResponse>, tonic::Status> {
        self.inner.set_session_palette(req).await
    }
    async fn set_session_frontend_state(
        &self,
        req: tonic::Request<SetSessionFrontendStateRequest>,
    ) -> Result<tonic::Response<SetSessionFrontendStateResponse>, tonic::Status> {
        self.inner.set_session_frontend_state(req).await
    }
    async fn write_input(
        &self,
        req: tonic::Request<WriteInputRequest>,
    ) -> Result<tonic::Response<WriteInputResponse>, tonic::Status> {
        self.inner.write_input(req).await
    }
    async fn stream_input(
        &self,
        req: tonic::Request<tonic::Streaming<WriteInputRequest>>,
    ) -> Result<tonic::Response<StreamInputResponse>, tonic::Status> {
        self.inner.stream_input(req).await
    }
    async fn send_key(
        &self,
        req: tonic::Request<SendKeyRequest>,
    ) -> Result<tonic::Response<SendKeyResponse>, tonic::Status> {
        self.inner.send_key(req).await
    }
    type StreamOutputStream =
        <cterm_headless::service::TerminalServiceImpl as cterm_headless::proto::terminal_service_server::TerminalService>::StreamOutputStream;
    async fn stream_output(
        &self,
        req: tonic::Request<StreamOutputRequest>,
    ) -> Result<tonic::Response<Self::StreamOutputStream>, tonic::Status> {
        self.inner.stream_output(req).await
    }
    async fn get_screen(
        &self,
        req: tonic::Request<GetScreenRequest>,
    ) -> Result<tonic::Response<GetScreenResponse>, tonic::Status> {
        self.inner.get_screen(req).await
    }
    async fn get_cell(
        &self,
        req: tonic::Request<GetCellRequest>,
    ) -> Result<tonic::Response<GetCellResponse>, tonic::Status> {
        self.inner.get_cell(req).await
    }
    async fn get_cursor(
        &self,
        req: tonic::Request<GetCursorRequest>,
    ) -> Result<tonic::Response<GetCursorResponse>, tonic::Status> {
        self.inner.get_cursor(req).await
    }
    async fn get_screen_text(
        &self,
        req: tonic::Request<GetScreenTextRequest>,
    ) -> Result<tonic::Response<GetScreenTextResponse>, tonic::Status> {
        self.inner.get_screen_text(req).await
    }
    async fn resize(
        &self,
        req: tonic::Request<ResizeRequest>,
    ) -> Result<tonic::Response<ResizeResponse>, tonic::Status> {
        self.inner.resize(req).await
    }
    async fn send_signal(
        &self,
        req: tonic::Request<SendSignalRequest>,
    ) -> Result<tonic::Response<SendSignalResponse>, tonic::Status> {
        self.inner.send_signal(req).await
    }
    async fn clear_alert(
        &self,
        req: tonic::Request<ClearAlertRequest>,
    ) -> Result<tonic::Response<ClearAlertResponse>, tonic::Status> {
        self.inner.clear_alert(req).await
    }
    type StreamEventsStream =
        <cterm_headless::service::TerminalServiceImpl as cterm_headless::proto::terminal_service_server::TerminalService>::StreamEventsStream;
    async fn stream_events(
        &self,
        req: tonic::Request<StreamEventsRequest>,
    ) -> Result<tonic::Response<Self::StreamEventsStream>, tonic::Status> {
        self.inner.stream_events(req).await
    }
    type StreamDaemonEventsStream =
        <cterm_headless::service::TerminalServiceImpl as cterm_headless::proto::terminal_service_server::TerminalService>::StreamDaemonEventsStream;
    async fn stream_daemon_events(
        &self,
        req: tonic::Request<StreamDaemonEventsRequest>,
    ) -> Result<tonic::Response<Self::StreamDaemonEventsStream>, tonic::Status> {
        self.inner.stream_daemon_events(req).await
    }
    async fn respond_prompt(
        &self,
        req: tonic::Request<RespondPromptRequest>,
    ) -> Result<tonic::Response<RespondPromptResponse>, tonic::Status> {
        self.inner.respond_prompt(req).await
    }
    async fn respond_tty_file_transfer_approval(
        &self,
        req: tonic::Request<RespondTtyFileTransferApprovalRequest>,
    ) -> Result<tonic::Response<RespondTtyFileTransferApprovalResponse>, tonic::Status> {
        self.inner.respond_tty_file_transfer_approval(req).await
    }
    async fn handshake(
        &self,
        req: tonic::Request<HandshakeRequest>,
    ) -> Result<tonic::Response<HandshakeResponse>, tonic::Status> {
        self.inner.handshake(req).await
    }
    async fn attach_session(
        &self,
        req: tonic::Request<AttachSessionRequest>,
    ) -> Result<tonic::Response<AttachSessionResponse>, tonic::Status> {
        let sid = req.get_ref().session_id.clone();
        if let Ok(session) = self.sessions.get_session(&sid) {
            session.attach();
        }
        self.inner.attach_session(req).await
    }
    async fn detach_session(
        &self,
        req: tonic::Request<DetachSessionRequest>,
    ) -> Result<tonic::Response<DetachSessionResponse>, tonic::Status> {
        let sid = req.get_ref().session_id.clone();
        if let Ok(session) = self.sessions.get_session(&sid) {
            session.detach();
        }
        self.inner.detach_session(req).await
    }
    type StreamScreenUpdatesStream =
        <cterm_headless::service::TerminalServiceImpl as cterm_headless::proto::terminal_service_server::TerminalService>::StreamScreenUpdatesStream;
    async fn stream_screen_updates(
        &self,
        req: tonic::Request<StreamScreenUpdatesRequest>,
    ) -> Result<tonic::Response<Self::StreamScreenUpdatesStream>, tonic::Status> {
        self.inner.stream_screen_updates(req).await
    }
    async fn get_daemon_info(
        &self,
        req: tonic::Request<GetDaemonInfoRequest>,
    ) -> Result<tonic::Response<GetDaemonInfoResponse>, tonic::Status> {
        self.inner.get_daemon_info(req).await
    }
    async fn shutdown(
        &self,
        req: tonic::Request<ShutdownRequest>,
    ) -> Result<tonic::Response<ShutdownResponse>, tonic::Status> {
        self.inner.shutdown(req).await
    }
    async fn relaunch_daemon(
        &self,
        req: tonic::Request<RelaunchDaemonRequest>,
    ) -> Result<tonic::Response<RelaunchDaemonResponse>, tonic::Status> {
        self.inner.relaunch_daemon(req).await
    }
}

async fn run_frontend_attach_cycle(addr: &str) {
    let conn = cterm_client::DaemonConnection::connect_tcp(addr)
        .await
        .expect("connect_tcp failed");
    let created = conn
        .create_session(cterm_client::CreateSessionOpts {
            shell: Some(if cfg!(windows) {
                "cmd.exe".to_string()
            } else {
                "/bin/sh".to_string()
            }),
            args: if cfg!(windows) {
                vec![
                    "/C".to_string(),
                    "echo ready & ping -n 5 127.0.0.1 >NUL".to_string(),
                ]
            } else {
                vec!["-c".to_string(), "sleep 30".to_string()]
            },
            cols: 80,
            rows: 24,
            ..Default::default()
        })
        .await
        .expect("create_session failed");
    let sid = created.session_id().to_string();

    // Exact frontend restore sequence: snapshot attach -> reader no-snapshot
    // attach -> stream_output_after -> release_legacy_attach(2) -> drop stream.
    let (_snap_handle, _screen) = conn
        .attach_session(&sid, 80, 24)
        .await
        .expect("snapshot attach failed");
    let reader_handle = conn
        .attach_session_no_snapshot(&sid, 0, 0)
        .await
        .expect("reader attach failed");
    let stream = reader_handle
        .stream_output_after(None)
        .await
        .expect("stream_output_after failed");
    reader_handle.release_legacy_attach(2).await;

    let info = conn.get_session(&sid).await.expect("get_session failed");
    assert_eq!(
        info.attached_clients, 1,
        "expected 1 attached client while streaming"
    );

    drop(stream);
    tokio::time::sleep(Duration::from_millis(80)).await;

    let info = conn.get_session(&sid).await.expect("get_session failed");
    assert_eq!(
        info.attached_clients, 0,
        "expected 0 attached clients after stream drop"
    );

    let saved = cterm_app::session_layout::DetachedLayout::new();
    let (plan, _) = cterm_app::session_layout::reconcile_restore(&saved, &[info]);
    assert_eq!(
        plan.windows.len(),
        1,
        "detached session must be reclaimable"
    );

    conn.destroy_session(&sid)
        .await
        .expect("destroy_session failed");
}

#[tokio::test]
async fn test_frontend_attach_sequence_balances_v010_and_current_daemon() {
    use cterm_headless::proto::terminal_service_server::TerminalServiceServer;
    use tokio_stream::wrappers::TcpListenerStream;

    // 1. Legacy v0.1.0 semantics.
    let legacy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let legacy_addr = format!("http://{}", legacy_listener.local_addr().unwrap());
    let legacy_sessions = std::sync::Arc::new(cterm_headless::session::SessionManager::new());
    let legacy_service = LegacyV010TerminalService {
        inner: cterm_headless::service::TerminalServiceImpl::new(
            legacy_sessions.clone(),
            std::sync::Arc::new(tokio::sync::Notify::new()),
        ),
        sessions: legacy_sessions,
    };
    let legacy_task = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(TerminalServiceServer::new(legacy_service))
            .serve_with_incoming(TcpListenerStream::new(legacy_listener))
            .await
            .unwrap();
    });
    run_frontend_attach_cycle(&legacy_addr).await;
    legacy_task.abort();

    // 2. Current daemon semantics.
    let current_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let current_addr = format!("http://{}", current_listener.local_addr().unwrap());
    let current_sessions = std::sync::Arc::new(cterm_headless::session::SessionManager::new());
    let current_service = cterm_headless::service::TerminalServiceImpl::new(
        current_sessions,
        std::sync::Arc::new(tokio::sync::Notify::new()),
    );
    let current_task = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(TerminalServiceServer::new(current_service))
            .serve_with_incoming(TcpListenerStream::new(current_listener))
            .await
            .unwrap();
    });
    run_frontend_attach_cycle(&current_addr).await;
    current_task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn test_concurrent_local_restore_serializes_and_preserves_layout_on_crash() {
    use cterm_app::session_layout::{
        begin_local_restore_at, layout_file_path_for, save_layout_at, DetachedLayout,
        SavedWindowEntry,
    };
    use cterm_app::upgrade::{TabUpgradeState, WindowUpgradeState};
    use cterm_headless::proto::terminal_service_server::TerminalServiceServer;
    use tokio_stream::wrappers::UnixListenerStream;

    let temp = tempfile::tempdir().unwrap();
    let sock_path = temp.path().join("ctermd.sock");
    let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
    let sessions = std::sync::Arc::new(cterm_headless::session::SessionManager::new());
    let service = cterm_headless::service::TerminalServiceImpl::new(
        sessions.clone(),
        std::sync::Arc::new(tokio::sync::Notify::new()),
    );
    let server_task = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(TerminalServiceServer::new(service))
            .serve_with_incoming(UnixListenerStream::new(listener))
            .await
            .unwrap();
    });

    let conn = cterm_client::DaemonConnection::connect_unix(&sock_path, false)
        .await
        .expect("connect_unix failed");
    let s1 = conn
        .create_session(cterm_client::CreateSessionOpts {
            shell: Some("/bin/sh".to_string()),
            args: vec!["-c".to_string(), "sleep 30".to_string()],
            cols: 80,
            rows: 24,
            ..Default::default()
        })
        .await
        .unwrap();
    let s2 = conn
        .create_session(cterm_client::CreateSessionOpts {
            shell: Some("/bin/sh".to_string()),
            args: vec!["-c".to_string(), "sleep 30".to_string()],
            cols: 80,
            rows: 24,
            ..Default::default()
        })
        .await
        .unwrap();

    // Save a 2-tab window layout on disk.
    let mut tab0 = TabUpgradeState::new(1);
    tab0.title = "Tab One".to_string();
    tab0.session_id = Some(s1.session_id().to_string());
    let mut tab1 = TabUpgradeState::new(2);
    tab1.title = "Tab Two".to_string();
    tab1.session_id = Some(s2.session_id().to_string());
    let mut win = WindowUpgradeState::new();
    win.tabs = vec![tab0, tab1];
    win.active_tab = 1;
    let layout_path = layout_file_path_for(&sock_path);
    save_layout_at(
        &layout_path,
        &DetachedLayout {
            format_version: DetachedLayout::FORMAT_VERSION,
            windows: vec![SavedWindowEntry {
                window_id: "win-1".to_string(),
                state: win,
            }],
        },
    )
    .unwrap();

    // Launch 1 acquires the restore lock and claims the 2-tab window.
    let first = begin_local_restore_at(&sock_path)
        .await
        .expect("first restore should claim detached window");
    assert_eq!(first.plan.windows.len(), 1);
    assert_eq!(first.plan.windows[0].tabs.len(), 2);
    assert_eq!(first.plan.windows[0].active_tab, 1);

    // Launch 2 starts while Launch 1 holds the lock (before streams open).
    let sock_for_second = sock_path.clone();
    let second_task = tokio::spawn(async move { begin_local_restore_at(&sock_for_second).await });
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        !second_task.is_finished(),
        "second restore must wait while first holds restore lock"
    );

    // Launch 1 opens output streams and releases the lock.
    let stream1 = s1.stream_output_after(None).await.unwrap();
    let stream2 = s2.stream_output_after(None).await.unwrap();
    drop(first);

    // Launch 2 unblocks, sees attached_clients == 1 on both, and claims nothing.
    let second = tokio::time::timeout(Duration::from_secs(2), second_task)
        .await
        .expect("second restore timed out")
        .unwrap();
    assert!(
        second.is_none(),
        "second concurrent restore must not duplicate attached sessions"
    );

    // The layout file must still exist on disk after Launch 1 attached.
    assert!(
        layout_path.exists(),
        "live layout file must remain on disk to survive crashes"
    );

    // Simulate a crash (drop output streams without graceful close).
    drop(stream1);
    drop(stream2);
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Next startup must recover the exact saved 2-tab layout (active_tab == 1).
    let after_crash = begin_local_restore_at(&sock_path)
        .await
        .expect("restore after crash should reclaim detached window");
    assert_eq!(after_crash.plan.windows.len(), 1);
    assert_eq!(after_crash.plan.windows[0].tabs.len(), 2);
    assert_eq!(after_crash.plan.windows[0].active_tab, 1);
    drop(after_crash);

    conn.destroy_session(s1.session_id()).await.unwrap();
    conn.destroy_session(s2.session_id()).await.unwrap();
    server_task.abort();
}
