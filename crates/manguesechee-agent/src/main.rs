//! Manguesechee agent
//!
//! Config: ~/.config/manguesechee/config.toml (created on first run)
//! CLI args override config values.
//!
//! Usage:
//!   manguesechee-agent                            # controlled peer
//!   manguesechee-agent --connect <host:port>      # controller
//!
//! Options:
//!   --port      <n>         Listen port     (default from config: 24800)
//!   --connect   <host:port> Peer address
//!   --mouse     <path>      Mouse device    (default: auto-detect)
//!   --keyboard  <path>      Keyboard device (default: auto-detect)
//!   --width     <px>        Screen width    (default from config: 1920)
//!   --height    <px>        Screen height   (default from config: 1080)

mod capture;
mod client;
mod clipboard;
mod discovery;
mod edge;
mod file_clipboard;
mod file_transfer;
mod ipc_server;
mod peers;
mod routing;
mod server;
mod session;

use anyhow::Context;
use manguesechee_core::config;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::info;

#[derive(Debug, Clone)]
struct AgentIdentity {
    name: String,
    id: String,
    display_name: String,
}

struct Opts {
    port: u16,
    peer_addr: Option<String>,
    mouse_path: Option<PathBuf>,
    keyboard_path: Option<PathBuf>,
    screen_width: u32,
    screen_height: u32,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    clipboard::ensure_display_env();

    // One agent per user: taken before anything is written.
    let _pid_guard = ipc_server::PidGuard::acquire()?;
    let cfg = config::ensure_default().context("load config")?;
    let args: Vec<String> = std::env::args().collect();
    let opts = parse_args(&args, &cfg)?;

    let identity = AgentIdentity {
        name: cfg.device.name.clone(),
        id: cfg.device.id.clone(),
        display_name: cfg.device.display_name.clone(),
    };

    info!(
        name    = %identity.name,
        display = %identity.display_name,
        id      = %identity.id,
        port    = opts.port,
        screen  = format!("{}×{}", opts.screen_width, opts.screen_height),
        "manguesechee-agent starting"
    );

    file_clipboard::remove_interrupted_receives();
    let known_store = session::load_known_peers().unwrap_or_default();
    let initial_peers = build_initial_peers(&cfg, &known_store);

    let shutdown = Arc::new(tokio::sync::Notify::new());
    let ipc_state: ipc_server::SharedState =
        Arc::new(std::sync::Mutex::new(ipc_server::AgentState {
            local_name: identity.name.clone(),
            local_display_name: identity.display_name.clone(),
            discovery: cfg.network.discovery,
            discovery_changes: tokio::sync::watch::channel(cfg.network.discovery).0,
            clipboard_enabled: cfg.clipboard.enabled,
            file_transfer_enabled: cfg.clipboard.files_enabled,
            tls_enabled: true,
            peers: initial_peers,
            cursor_locked: cfg.input.cursor_locked,
            edge_delay_ms: cfg.input.switch_delay_ms,
            shutdown: shutdown.clone(),
            ..Default::default()
        }));

    let (connect_tx, connect_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let (broadcast_tx, _) =
        tokio::sync::broadcast::channel::<manguesechee_core::protocol::Message>(16);

    let router = routing::spawn(&opts, &cfg, ipc_state.clone());
    ipc_state.lock().unwrap().router = Some(router.clone());
    let ipc = tokio::spawn(ipc_server::run(
        Arc::clone(&ipc_state),
        connect_tx.clone(),
        broadcast_tx.clone(),
    ));
    tokio::spawn(discovery::run(
        identity.name.clone(),
        identity.id.clone(),
        opts.port,
        Arc::clone(&ipc_state),
        connect_tx.clone(),
        broadcast_tx.clone(),
    ));

    let listener = manguesechee_network::listen(opts.port)
        .await
        .context("failed to start listener")?;

    spawn_connect_manager(
        identity.clone(),
        opts.port,
        Arc::clone(&ipc_state),
        broadcast_tx.clone(),
        connect_rx,
    );

    if cfg.input.enabled {
        let mut addresses = std::collections::BTreeSet::new();
        addresses.extend(opts.peer_addr.clone());
        addresses.extend(cfg.peers.iter().filter_map(|p| p.address.clone()));
        for addr in addresses {
            let _ = connect_tx.send(addr);
        }
    }

    let server = server::run(
        listener,
        server::Local {
            name: identity.name,
            id: identity.id,
            screen: (opts.screen_width, opts.screen_height),
            port: opts.port,
            state: Arc::clone(&ipc_state),
            connect_tx,
            broadcast_tx,
        },
    );

    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    // Losing an essential task must end the process so that it gets restarted.
    let outcome = tokio::select! {
        _ = server => Err(anyhow::anyhow!("listener stopped")),
        ipc = ipc => Err(ipc
            .context("IPC task failed")
            .and_then(|r| r)
            .err()
            .unwrap_or_else(|| anyhow::anyhow!("IPC server stopped"))),
        _ = router.closed() => Err(anyhow::anyhow!("input router stopped")),
        _ = shutdown.notified() => Ok(()),
        _ = terminate.recv() => Ok(()),
        signal = tokio::signal::ctrl_c() => signal.map_err(Into::into),
    };
    // Closes every peer socket. Returning drops the tasks and their resources.
    let _ = router.send(routing::Command::Release);
    ipc_state.lock().unwrap().sessions.live.clear();
    outcome
}

fn number<T: std::str::FromStr + Default + PartialEq>(
    option: &str,
    value: Option<&String>,
) -> anyhow::Result<T> {
    value
        .and_then(|v| v.parse::<T>().ok())
        .filter(|v| *v != T::default())
        .with_context(|| format!("{option} requires a nonzero number in range"))
}

fn parse_args(args: &[String], cfg: &config::Config) -> anyhow::Result<Opts> {
    let mut port = cfg.network.port;
    let mut peer_addr = None;
    let mut mouse_path = cfg.input.mouse_device.as_deref().map(PathBuf::from);
    let mut keyboard_path = cfg.input.keyboard_device.as_deref().map(PathBuf::from);
    let mut cli_width = None;
    let mut cli_height = None;
    let mut i = 1;

    while i < args.len() {
        match args[i].as_str() {
            "--port" => {
                i += 1;
                port = number("--port", args.get(i))?;
            }
            "--connect" => {
                i += 1;
                peer_addr = args.get(i).cloned();
            }
            "--mouse" => {
                i += 1;
                mouse_path = args.get(i).map(PathBuf::from);
            }
            "--keyboard" => {
                i += 1;
                keyboard_path = args.get(i).map(PathBuf::from);
            }
            "--width" => {
                i += 1;
                cli_width = Some(number("--width", args.get(i))?);
            }
            "--height" => {
                i += 1;
                cli_height = Some(number("--height", args.get(i))?);
            }
            _ => {}
        }
        i += 1;
    }

    // Screen dimension detection is the default; use config as fallback
    let (detected_width, detected_height) = match manguesechee_input::try_detect_screen_size() {
        Some((w, h)) if w > 0 && h > 0 => {
            info!("using auto-detected display dimensions: {w}×{h}");
            (w, h)
        }
        _ => {
            let fw = if cfg.screen.width > 0 {
                cfg.screen.width
            } else {
                1920
            };
            let fh = if cfg.screen.height > 0 {
                cfg.screen.height
            } else {
                1080
            };
            info!("screen detection unavailable, using fallback dimensions from config: {fw}×{fh}");
            (fw, fh)
        }
    };

    let screen_width = cli_width.unwrap_or(detected_width);
    let screen_height = cli_height.unwrap_or(detected_height);

    let peer_addr = peer_addr.or_else(|| cfg.peers.iter().find_map(|p| p.address.clone()));

    anyhow::ensure!(port != 0, "network.port must be between 1 and 65535");

    Ok(Opts {
        port,
        peer_addr,
        mouse_path,
        keyboard_path,
        screen_width,
        screen_height,
    })
}

fn build_initial_peers(
    cfg: &config::Config,
    known: &session::KnownPeers,
) -> Vec<manguesechee_core::ipc::PeerInfo> {
    cfg.peers
        .iter()
        .filter_map(|p| {
            p.address.as_ref().map(|addr| {
                let address = manguesechee_network::connection::normalize_address(addr)
                    .unwrap_or_else(|_| addr.clone());
                let is_paired = known.contains(&p.id);
                let (gx, gy) = p.coordinates();
                let disp = p.effective_display_name();
                manguesechee_core::ipc::PeerInfo {
                    id: p.id.clone(),
                    name: p.id.clone(),
                    display_name: disp,
                    address,
                    paired: is_paired,
                    connected: false,
                    position: p.position.clone(),
                    grid_x: gx,
                    grid_y: gy,
                }
            })
        })
        .collect()
}

/// Releases the address reservation however the connection loop ends.
struct Attempt {
    state: ipc_server::SharedState,
    address: String,
    epoch: u64,
}

impl Attempt {
    fn wanted(&self) -> bool {
        let s = self.state.lock().unwrap();
        !s.disconnect_requested
            && s.epoch == self.epoch
            && s.peers.iter().any(|p| p.address == self.address)
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        let mut s = self.state.lock().unwrap();
        if s.attempts.get(&self.address) == Some(&self.epoch) {
            s.attempts.remove(&self.address);
        }
    }
}

fn spawn_connect_manager(
    identity: AgentIdentity,
    local_port: u16,
    state: ipc_server::SharedState,
    broadcast_tx: tokio::sync::broadcast::Sender<manguesechee_core::protocol::Message>,
    mut connect_rx: tokio::sync::mpsc::UnboundedReceiver<String>,
) {
    tokio::spawn(async move {
        while let Some(address) = connect_rx.recv().await {
            let addr = match manguesechee_network::connection::normalize_address(&address) {
                Ok(addr) => addr,
                Err(e) => {
                    tracing::warn!("skipping invalid peer address {address}: {e}");
                    continue;
                }
            };
            let epoch = {
                let mut s = state.lock().unwrap();
                if s.disconnect_requested || s.attempts.contains_key(&addr) {
                    tracing::debug!("ignoring duplicate connection request to {addr}");
                    continue;
                }
                let epoch = s.epoch;
                s.attempts.insert(addr.clone(), epoch);
                epoch
            };

            let ident = identity.clone();
            let attempt = Attempt {
                state: Arc::clone(&state),
                address: addr,
                epoch,
            };
            let b_tx = broadcast_tx.clone();
            tokio::spawn(async move {
                let addr = &attempt.address;
                loop {
                    info!("Starting controller connection to {addr}");
                    let display_name = attempt.state.lock().unwrap().local_display_name.clone();
                    let mut delay = 3;
                    let target = client::Target {
                        addr,
                        local_name: ident.name.clone(),
                        local_id: ident.id.clone(),
                        local_display_name: display_name,
                        local_port,
                        epoch,
                    };
                    if let Err(e) =
                        client::connect_to(target, Arc::clone(&attempt.state), b_tx.clone()).await
                    {
                        if e.is::<session::Duplicate>() {
                            // Another address of this machine is in use.
                            tracing::debug!("{addr}: {e}");
                            delay = 30;
                        } else {
                            tracing::error!("controller session to {addr} failed: {e:#}");
                            attempt.state.lock().unwrap().last_error =
                                Some(format!("Connection to {addr} failed: {e}"));
                        }
                    }

                    if !attempt.wanted() {
                        break;
                    }
                    info!("will retry controller connection to {addr} in {delay} seconds…");
                    tokio::time::sleep(tokio::time::Duration::from_secs(delay)).await;
                    if !attempt.wanted() {
                        break;
                    }
                }
            });
        }
    });
}

#[cfg(test)]
mod integration_tests;

#[cfg(test)]
mod argument_tests {
    #[test]
    fn zero_and_garbage_are_rejected() {
        for bad in ["0", "x", "70000"] {
            let value = bad.to_owned();
            assert!(
                super::number::<u16>("--port", Some(&value)).is_err(),
                "{bad}"
            );
        }
        assert!(super::number::<u32>("--width", None).is_err());
    }
}
