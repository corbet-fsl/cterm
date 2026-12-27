//! Remote connection manager
//!
//! Caches SSH tunnel handles and registry keys by remote name so that multiple
//! tabs targeting the same remote share a single SSH tunnel while dialing a
//! fresh gRPC `Channel` on the caller's own Tokio runtime.

use crate::connection::DaemonConnection;
#[cfg(unix)]
use crate::connection::SshTunnelHandle;
#[cfg(not(unix))]
use crate::error::ClientError;
use crate::error::Result;
#[cfg(unix)]
use std::collections::HashMap;
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::Arc;

/// One cached remote tunnel and the registry key used to dial fresh gRPC
/// channels over it (never a runtime-bound `tonic::transport::Channel`).
#[cfg(unix)]
struct TunnelSlot<T> {
    tunnel: T,
    tunnel_key: PathBuf,
}

#[cfg(unix)]
type RemoteSlot = Arc<tokio::sync::Mutex<Option<TunnelSlot<SshTunnelHandle>>>>;

#[cfg(unix)]
async fn resolve_slot<T, C, FAlive, FKill, FDial, FutDial, FConn, FutConn>(
    remote_name: &str,
    slot: &tokio::sync::Mutex<Option<TunnelSlot<T>>>,
    is_alive: FAlive,
    kill: FKill,
    dial_cached: FDial,
    connect_fresh: FConn,
) -> Result<C>
where
    FAlive: Fn(&T) -> bool,
    FKill: Fn(&T),
    FDial: Fn(PathBuf) -> FutDial,
    FutDial: std::future::Future<Output = Result<C>>,
    FConn: FnOnce() -> FutConn,
    FutConn: std::future::Future<Output = Result<(C, T, Option<PathBuf>)>>,
{
    let mut guard = slot.lock().await;
    if let Some(entry) = guard.as_ref() {
        if is_alive(&entry.tunnel) {
            match dial_cached(entry.tunnel_key.clone()).await {
                Ok(conn) => return Ok(conn),
                Err(err) => {
                    log::warn!(
                        "Cached SSH tunnel for remote '{}' failed ({err}); reconnecting",
                        remote_name
                    );
                }
            }
        } else {
            log::info!(
                "Cached SSH tunnel for remote '{}' is no longer alive; reconnecting",
                remote_name
            );
        }
        if let Some(stale) = guard.take() {
            kill(&stale.tunnel);
        }
    }

    let (conn, tunnel, tunnel_key) = connect_fresh().await?;
    if let Some(tunnel_key) = tunnel_key {
        *guard = Some(TunnelSlot { tunnel, tunnel_key });
    }
    Ok(conn)
}

/// Manages connections to remote ctermd instances.
///
/// Each remote (identified by name) gets at most one SSH tunnel.
/// Callers obtain a `DaemonConnection` through [`get_or_connect`],
/// which dials a fresh channel over an existing live tunnel on the caller's
/// runtime, or establishes a new tunnel if none exists or the old one died.
#[derive(Clone)]
pub struct RemoteManager {
    #[cfg(unix)]
    connections: Arc<std::sync::Mutex<HashMap<String, RemoteSlot>>>,
}

impl RemoteManager {
    pub fn new() -> Self {
        Self {
            #[cfg(unix)]
            connections: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    #[cfg(unix)]
    fn slot_for(&self, remote_name: &str) -> RemoteSlot {
        let mut map = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.entry(remote_name.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None)))
            .clone()
    }

    /// Get a connection for `remote_name` bound to the caller's Tokio runtime,
    /// reusing the cached SSH tunnel if alive or reconnecting to `host`.
    ///
    /// The `host` parameter is the SSH destination (e.g. `user@hostname`).
    /// When `compress` is true, SSH compression (`-C`) is enabled on the tunnel.
    #[cfg(unix)]
    pub async fn get_or_connect(
        &self,
        remote_name: &str,
        host: &str,
        compress: bool,
    ) -> Result<DaemonConnection> {
        let slot = self.slot_for(remote_name);
        resolve_slot(
            remote_name,
            &slot,
            |tunnel: &SshTunnelHandle| tunnel.is_alive(),
            |tunnel: &SshTunnelHandle| tunnel.kill(),
            |key: PathBuf| async move { DaemonConnection::connect_unix(&key, false).await },
            || async {
                log::info!("Connecting to remote '{}' ({})", remote_name, host);
                let (conn, tunnel) = DaemonConnection::connect_ssh(host, compress).await?;
                let key = tunnel
                    .tunnel_key()
                    .map(Path::to_path_buf)
                    .or_else(|| conn.info().socket_path.clone());
                Ok((conn, tunnel, key))
            },
        )
        .await
    }

    /// Get an existing connection for `remote_name`, or connect via SSH to `host`.
    #[cfg(not(unix))]
    pub async fn get_or_connect(
        &self,
        remote_name: &str,
        _host: &str,
        _compress: bool,
    ) -> Result<DaemonConnection> {
        Err(ClientError::Connection(format!(
            "Remote connections are not supported on this platform (remote: {})",
            remote_name
        )))
    }

    /// Disconnect from a remote: kill the SSH tunnel (which breaks every
    /// gRPC channel using it) and drop the cache entry. The remote ctermd's
    /// sessions are NOT killed — they survive on the server, ready to be
    /// reattached on a future `get_or_connect`.
    pub async fn disconnect(&self, remote_name: &str) {
        #[cfg(unix)]
        {
            let slot = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(remote_name);
            if let Some(slot) = slot {
                if let Some(entry) = slot.lock().await.take() {
                    entry.tunnel.kill();
                }
            }
        }
        #[cfg(not(unix))]
        let _ = remote_name;
    }
}

impl Default for RemoteManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::error::ClientError;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct FakeTunnel {
        id: usize,
        alive: Arc<AtomicBool>,
        killed: Arc<AtomicBool>,
    }

    impl FakeTunnel {
        fn new(id: usize, alive: bool) -> Self {
            Self {
                id,
                alive: Arc::new(AtomicBool::new(alive)),
                killed: Arc::new(AtomicBool::new(false)),
            }
        }
    }

    #[test]
    fn reuses_cached_tunnel_across_ephemeral_runtimes() {
        let slot: Arc<tokio::sync::Mutex<Option<TunnelSlot<FakeTunnel>>>> =
            Arc::new(tokio::sync::Mutex::new(None));
        let connect_calls = Arc::new(AtomicUsize::new(0));
        let dial_calls = Arc::new(AtomicUsize::new(0));

        // First ephemeral runtime establishes the tunnel.
        let rt1 = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let conn1 = rt1
            .block_on(resolve_slot(
                "dev",
                &slot,
                |t| t.alive.load(Ordering::Relaxed),
                |t| t.killed.store(true, Ordering::Relaxed),
                |_key| async { panic!("should not dial before tunnel is cached") },
                || {
                    let connect_calls = Arc::clone(&connect_calls);
                    async move {
                        let id = connect_calls.fetch_add(1, Ordering::Relaxed) + 1;
                        Ok((
                            format!("conn-initial-{id}"),
                            FakeTunnel::new(id, true),
                            Some(PathBuf::from("/tmp/ctermd-ssh-fake-1")),
                        ))
                    }
                },
            ))
            .unwrap();
        drop(rt1);
        assert_eq!(conn1, "conn-initial-1");

        // Second ephemeral runtime dials a fresh channel using the cached key.
        let rt2 = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let conn2 = rt2
            .block_on(resolve_slot(
                "dev",
                &slot,
                |t| t.alive.load(Ordering::Relaxed),
                |t| t.killed.store(true, Ordering::Relaxed),
                |key| {
                    let dial_calls = Arc::clone(&dial_calls);
                    async move {
                        assert_eq!(key, PathBuf::from("/tmp/ctermd-ssh-fake-1"));
                        let n = dial_calls.fetch_add(1, Ordering::Relaxed) + 1;
                        Ok(format!("conn-dialed-{n}"))
                    }
                },
                || async { panic!("should reuse live cached tunnel") },
            ))
            .unwrap();
        drop(rt2);
        assert_eq!(conn2, "conn-dialed-1");
        assert_eq!(connect_calls.load(Ordering::Relaxed), 1);
        assert_eq!(dial_calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn evicts_and_reconnects_when_tunnel_dead_or_dial_fails() {
        let slot: Arc<tokio::sync::Mutex<Option<TunnelSlot<FakeTunnel>>>> =
            Arc::new(tokio::sync::Mutex::new(None));
        let first = FakeTunnel::new(1, false);
        let first_killed = Arc::clone(&first.killed);
        *slot.lock().await = Some(TunnelSlot {
            tunnel: first,
            tunnel_key: PathBuf::from("/tmp/ctermd-ssh-dead"),
        });

        let second = FakeTunnel::new(2, true);
        let second_killed = Arc::clone(&second.killed);
        let conn = resolve_slot(
            "dev",
            &slot,
            |t| t.alive.load(Ordering::Relaxed),
            |t| t.killed.store(true, Ordering::Relaxed),
            |_key| async { panic!("dead tunnel should not be dialed") },
            || async {
                Ok((
                    "reconnected-after-dead",
                    second,
                    Some(PathBuf::from("/tmp/ctermd-ssh-live")),
                ))
            },
        )
        .await
        .unwrap();
        assert_eq!(conn, "reconnected-after-dead");
        assert!(first_killed.load(Ordering::Relaxed));

        // Now dial fails on the live tunnel -> evict, kill, reconnect.
        let conn = resolve_slot(
            "dev",
            &slot,
            |t| t.alive.load(Ordering::Relaxed),
            |t| t.killed.store(true, Ordering::Relaxed),
            |_key| async { Err(ClientError::Connection("channel failed".into())) },
            || async {
                Ok((
                    "reconnected-after-dial-err",
                    FakeTunnel::new(3, true),
                    Some(PathBuf::from("/tmp/ctermd-ssh-live-2")),
                ))
            },
        )
        .await
        .unwrap();
        assert_eq!(conn, "reconnected-after-dial-err");
        assert!(second_killed.load(Ordering::Relaxed));
        assert_eq!(slot.lock().await.as_ref().unwrap().tunnel.id, 3);
    }

    #[tokio::test]
    async fn connecting_one_remote_does_not_block_another() {
        let mgr = RemoteManager::new();
        let slot_a = mgr.slot_for("remote-a");
        let mgr_b = mgr.clone();

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        let task_a = tokio::spawn(async move {
            resolve_slot(
                "remote-a",
                &slot_a,
                SshTunnelHandle::is_alive,
                SshTunnelHandle::kill,
                |_key| async { Err(ClientError::Connection("unused".into())) },
                || async move {
                    let _ = entered_tx.send(());
                    let _ = release_rx.await;
                    Ok((
                        "conn-a",
                        SshTunnelHandle::default(),
                        Some(PathBuf::from("/tmp/ctermd-ssh-a")),
                    ))
                },
            )
            .await
        });

        entered_rx.await.unwrap();
        let conn_b = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let slot_b = mgr_b.slot_for("remote-b");
            resolve_slot(
                "remote-b",
                &slot_b,
                SshTunnelHandle::is_alive,
                SshTunnelHandle::kill,
                |_key| async { Err(ClientError::Connection("unused".into())) },
                || async {
                    Ok((
                        "conn-b",
                        SshTunnelHandle::default(),
                        Some(PathBuf::from("/tmp/ctermd-ssh-b")),
                    ))
                },
            )
            .await
        })
        .await
        .expect("remote-b was blocked by remote-a connect")
        .unwrap();
        assert_eq!(conn_b, "conn-b");

        let _ = release_tx.send(());
        assert_eq!(task_a.await.unwrap().unwrap(), "conn-a");
    }

    #[tokio::test]
    async fn disconnect_removes_slot_and_clears_entry() {
        let mgr = RemoteManager::new();
        let slot = mgr.slot_for("dev");
        *slot.lock().await = Some(TunnelSlot {
            tunnel: SshTunnelHandle::default(),
            tunnel_key: PathBuf::from("/tmp/ctermd-ssh-disconnect"),
        });

        mgr.disconnect("dev").await;
        assert!(slot.lock().await.is_none());
        assert!(!mgr.connections.lock().unwrap().contains_key("dev"));
    }
}
