use crate::ipc_server::SharedState;
use anyhow::{ensure, Context};
use manguesechee_core::ipc::PairingRequest;
use manguesechee_core::protocol::Message;
use manguesechee_network::{TcpTransport, Transport};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::oneshot;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct KnownPeers {
    pub peers: Vec<KnownPeer>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnownPeer {
    pub id: String,
    pub name: String,
    #[serde(default)]
    fingerprint: Option<String>,
    #[serde(default)]
    addresses: Vec<String>,
}

impl KnownPeers {
    pub fn contains(&self, id: &str) -> bool {
        self.peers
            .iter()
            .any(|p| p.id == id && p.fingerprint.is_some())
    }

    fn verified(&self, id: &str, fingerprint: &str) -> anyhow::Result<bool> {
        for peer in &self.peers {
            if let Some(pin) = &peer.fingerprint {
                if peer.id == id || pin == fingerprint {
                    ensure!(
                        peer.id == id && pin == fingerprint,
                        "peer identity changed; forget the previous pairing first"
                    );
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

pub fn known_peers_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("manguesechee/known_peers.json")
}

fn read_store(path: &Path) -> anyhow::Result<KnownPeers> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(KnownPeers::default()),
        Err(e) => Err(e.into()),
    }
}
pub fn load_known_peers() -> anyhow::Result<KnownPeers> {
    read_store(&known_peers_path())
}

fn save_store(path: &Path, known: &KnownPeers) -> anyhow::Result<()> {
    use std::io::Write;
    let parent = path.parent().context("missing trust store directory")?;
    std::fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(&serde_json::to_vec_pretty(known)?)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

#[derive(Debug)]
pub struct Pending {
    pub info: PairingRequest,
    id: String,
    address: String,
    decision: Option<oneshot::Sender<bool>>,
}

impl Pending {
    pub fn waiting(&self) -> bool {
        self.decision.is_some()
    }
}

#[derive(Debug)]
pub struct Connection {
    pub files_enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub id: String,
    pub address: String,
    pub fingerprint: String,
    socket: TcpStream,
    children: HashMap<Uuid, TcpStream>,
}
impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
        for stream in self.children.values() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

#[derive(Debug, Default)]
pub struct Sessions {
    pub pending: std::collections::BTreeMap<String, Pending>,
    pub live: HashMap<[u8; 32], Connection>,
    // Override in tests to isolate each device's trust store.
    pub store: Option<PathBuf>,
}

impl Sessions {
    fn path(&self) -> PathBuf {
        self.store.clone().unwrap_or_else(known_peers_path)
    }
    pub fn decide(&mut self, request: &str, approve: bool) -> anyhow::Result<()> {
        self.pending
            .get_mut(request)
            .and_then(|p| p.decision.take())
            .context("pairing request expired")?
            .send(approve)
            .map_err(|_| anyhow::anyhow!("pairing request closed"))
    }
    pub fn forget(&mut self, address: &str) -> anyhow::Result<Vec<String>> {
        let path = self.path();
        let mut known = read_store(&path)?;
        let ids: Vec<_> = known
            .peers
            .iter()
            .filter(|p| p.id == address || p.addresses.iter().any(|a| a == address))
            .map(|p| p.id.clone())
            .collect();
        known.peers.retain(|p| !ids.contains(&p.id));
        save_store(&path, &known)?;
        self.pending
            .retain(|_, p| p.address != address && !ids.contains(&p.id) && p.id != address);
        self.live
            .retain(|_, c| c.address != address && !ids.contains(&c.id) && c.id != address);
        Ok(ids)
    }
}

struct PendingGuard(SharedState, String);
impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.0.lock().unwrap().sessions.pending.remove(&self.1);
    }
}

pub struct SessionGuard(pub SharedState, pub [u8; 32]);
impl SessionGuard {
    pub async fn exchange_file_status(
        &self,
        transport: &mut TcpTransport,
        updates: &tokio::sync::broadcast::Sender<Message>,
    ) -> anyhow::Result<(
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        tokio::sync::broadcast::Receiver<Message>,
    )> {
        let (enabled, remote_flag, changes) = {
            let state = self.0.lock().unwrap();
            let connection = state
                .sessions
                .live
                .get(&self.1)
                .context("control session closed")?;
            (
                state.file_transfer_enabled,
                connection.files_enabled.clone(),
                updates.subscribe(),
            )
        };
        // Both peers have registered the authenticated control session before offering files.
        transport
            .send(&Message::FileTransferStatus { enabled })
            .await?;
        let Message::FileTransferStatus { enabled } =
            tokio::time::timeout(Duration::from_secs(10), transport.receive()).await??
        else {
            anyhow::bail!("expected initial file transfer status");
        };
        remote_flag.store(enabled, std::sync::atomic::Ordering::SeqCst);
        Ok((remote_flag, changes))
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.0.lock().unwrap().sessions.live.remove(&self.1);
    }
}

pub struct FileGuard(SharedState, [u8; 32], Uuid);
impl Drop for FileGuard {
    fn drop(&mut self) {
        if let Some(c) = self.0.lock().unwrap().sessions.live.get_mut(&self.1) {
            c.children.remove(&self.2);
        }
    }
}

pub fn attach_file(
    state: &SharedState,
    ticket: [u8; 32],
    transport: &TcpTransport,
) -> anyhow::Result<FileGuard> {
    let (pin, _, _) = transport.peer_binding()?;
    let mut s = state.lock().unwrap();
    ensure!(s.file_transfer_enabled, "file transfer disabled");
    let conn = s
        .sessions
        .live
        .get_mut(&ticket)
        .context("control session closed")?;
    ensure!(conn.fingerprint == pin, "file channel identity mismatch");
    let key = Uuid::new_v4();
    conn.children.insert(key, transport.shutdown_handle()?);
    Ok(FileGuard(state.clone(), ticket, key))
}

pub async fn client_tls(transport: &mut TcpTransport, local_name: &str) -> anyhow::Result<()> {
    let (certs, key) = manguesechee_network::tls::load_or_generate_identity(local_name)?;
    let config = manguesechee_network::tls::create_client_config(certs, key)?;
    transport
        .upgrade_to_tls_client(config, "manguesechee.local")
        .await
}

pub async fn authenticate(
    transport: &mut TcpTransport,
    id: &str,
    name: &str,
    address: &str,
    state: &SharedState,
) -> anyhow::Result<SessionGuard> {
    let (fingerprint, code, ticket) = transport.peer_binding()?;
    let request = Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel();
    let already_verified = {
        let s = state.lock().unwrap();
        read_store(&s.sessions.path())?.verified(id, &fingerprint)?
    };
    transport
        .send(&Message::PairingState {
            known: already_verified,
        })
        .await?;
    let Message::PairingState {
        known: remote_verified,
    } = tokio::time::timeout(Duration::from_secs(10), transport.receive()).await??
    else {
        anyhow::bail!("expected pairing state");
    };
    let needs_approval = !already_verified || !remote_verified;
    {
        let mut s = state.lock().unwrap();
        let sessions = &mut s.sessions;
        ensure!(sessions.pending.len() < 64, "too many pending handshakes");
        sessions.pending.insert(
            request.clone(),
            Pending {
                info: PairingRequest {
                    request: request.clone(),
                    code,
                    name: name.into(),
                },
                id: id.into(),
                address: address.into(),
                decision: needs_approval.then_some(tx),
            },
        );
    }
    let guard = PendingGuard(state.clone(), request.clone());
    if needs_approval {
        ensure!(
            tokio::time::timeout(Duration::from_secs(120), rx).await??,
            "pairing rejected"
        );
    }
    transport.send(&Message::SessionReady).await?;
    ensure!(
        matches!(
            tokio::time::timeout(Duration::from_secs(125), transport.receive()).await??,
            Message::SessionReady
        ),
        "peer has not approved this session"
    );
    {
        let mut s = state.lock().unwrap();
        let sessions = &mut s.sessions;
        ensure!(sessions.pending.contains_key(&request), "pairing revoked");
        let path = sessions.path();
        let mut known = read_store(&path)?;
        let verified = known.verified(id, &fingerprint)?;
        ensure!(!already_verified || verified, "pairing revoked");
        if !verified
            || !known
                .peers
                .iter()
                .any(|p| p.id == id && p.addresses.iter().any(|a| a == address))
        {
            let mut addresses = known
                .peers
                .iter()
                .find(|p| p.id == id)
                .map(|p| p.addresses.clone())
                .unwrap_or_default();
            if !addresses.iter().any(|a| a == address) {
                addresses.push(address.into());
            }
            known.peers.retain(|p| p.id != id);
            known.peers.push(KnownPeer {
                id: id.into(),
                name: name.into(),
                fingerprint: Some(fingerprint.clone()),
                addresses,
            });
            save_store(&path, &known)?;
        }
        sessions.live.insert(
            ticket,
            Connection {
                files_enabled: Default::default(),
                id: id.into(),
                address: address.into(),
                fingerprint,
                socket: transport.shutdown_handle()?,
                children: HashMap::new(),
            },
        );
    }
    drop(guard);
    Ok(SessionGuard(state.clone(), ticket))
}

#[cfg(test)]
mod tests {
    use super::*;
    use manguesechee_network::tls;
    use std::sync::{Arc, Mutex};
    use tokio::net::{TcpListener, TcpStream as AsyncTcp};
    type Handshake = tokio::task::JoinHandle<anyhow::Result<(TcpTransport, SessionGuard)>>;

    fn device(dir: &Path) -> SharedState {
        let mut state = crate::ipc_server::AgentState::default();
        state.sessions.store = Some(dir.join("trust.json"));
        Arc::new(Mutex::new(state))
    }
    async fn connect(
        a: &Path,
        b: &Path,
        left: SharedState,
        right: SharedState,
    ) -> anyhow::Result<(Handshake, Handshake)> {
        let (cert, key) = tls::load_identity_in(a, "left")?;
        let client = tls::create_client_config(cert, key)?;
        let (cert, key) = tls::load_identity_in(b, "right")?;
        let server = tls::create_server_config(cert, key)?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let r = tokio::spawn(async move {
            let mut t = TcpTransport::new(listener.accept().await?.0);
            t.upgrade_to_tls_server(server).await?;
            let guard = authenticate(&mut t, "left", "Left", "left:24800", &right).await?;
            Ok((t, guard))
        });
        let l = tokio::spawn(async move {
            let mut t = TcpTransport::new(AsyncTcp::connect(addr).await?);
            t.upgrade_to_tls_client(client, "localhost").await?;
            let guard = authenticate(&mut t, "right", "Right", "right:24800", &left).await?;
            Ok((t, guard))
        });
        Ok((l, r))
    }
    async fn pending(state: &SharedState) -> PairingRequest {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(p) = state
                    .lock()
                    .unwrap()
                    .sessions
                    .pending
                    .values()
                    .find(|p| p.waiting())
                {
                    return p.info.clone();
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap()
    }
    #[tokio::test]
    async fn pair_reconnect_revoke() -> anyhow::Result<()> {
        let a = tempfile::tempdir()?;
        let b = tempfile::tempdir()?;
        let left = device(a.path());
        let right = device(b.path());
        let (l, r) = connect(a.path(), b.path(), left.clone(), right.clone()).await?;
        let (lp, rp) = tokio::join!(pending(&left), pending(&right));
        assert_eq!(lp.code, rp.code);
        assert!(!l.is_finished() && !r.is_finished());
        left.lock().unwrap().sessions.decide(&lp.request, true)?;
        right.lock().unwrap().sessions.decide(&rp.request, true)?;
        drop(l.await??);
        drop(r.await??);
        let right = device(b.path());
        let left = device(a.path());
        let (l, r) = connect(a.path(), b.path(), left.clone(), right.clone()).await?;
        let (mut transport, local_session) = l.await??;
        let (mut remote, remote_session) = r.await??;
        right.lock().unwrap().file_transfer_enabled = false;
        let (updates, _) = tokio::sync::broadcast::channel(8);
        let ((right_files, _), (left_files, _)) = tokio::try_join!(
            local_session.exchange_file_status(&mut transport, &updates),
            remote_session.exchange_file_status(&mut remote, &updates),
        )?;
        assert!(!right_files.load(std::sync::atomic::Ordering::SeqCst));
        assert!(left_files.load(std::sync::atomic::Ordering::SeqCst));
        right.lock().unwrap().sessions.forget("left:24800")?;
        assert!(
            tokio::time::timeout(Duration::from_secs(2), transport.receive())
                .await?
                .is_err()
        );
        let (l, r) = connect(a.path(), b.path(), left.clone(), right.clone()).await?;
        let (lp, rp) = tokio::join!(pending(&left), pending(&right));
        right.lock().unwrap().sessions.decide(&rp.request, false)?;
        left.lock().unwrap().sessions.decide(&lp.request, true)?;
        assert!(l.await?.is_err() && r.await?.is_err());
        Ok(())
    }
    #[test]
    fn legacy_records_and_key_changes_require_attention() {
        let mut store: KnownPeers =
            serde_json::from_str(r#"{"peers":[{"id":"p","name":"Peer"}]}"#).unwrap();
        assert!(!store.verified("p", "cert").unwrap());
        store.peers[0].fingerprint = Some("cert".into());
        assert!(store.verified("p", "other").is_err());
        assert!(store.verified("other", "cert").is_err());
    }
}
