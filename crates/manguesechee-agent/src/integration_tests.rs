// Exercise the daemon entry point and IPC with separate homes and test devices.
use anyhow::{Context, Result};
use manguesechee_core::{
    config::{Config, PeerConfig},
    ipc::{AgentEvent, GuiCommand, PairingRequest},
};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Device {
    child: Child,
    socket: PathBuf,
}
impl Drop for Device {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Device {
    fn start(root: &Path, cfg: &Config) -> Result<Self> {
        let config = root.join("config/manguesechee");
        fs::create_dir_all(&config)?;
        fs::write(config.join("config.toml"), toml::to_string(cfg)?)?;
        fs::write(
            config.join("known_peers.json"),
            r#"{"peers":[{"id":"old-peer","name":"Legacy"}]}"#,
        )?;
        let child = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "integration_tests::upgrade_pair_transfer_disconnect",
                "--nocapture",
            ])
            .env("MANGUE_TEST_DEVICE", "1")
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_RUNTIME_DIR", root.join("run"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let device = Self {
            child,
            socket: root.join("run/manguesechee/agent.sock"),
        };
        wait_for(|| device.request(&GuiCommand::GetStatus).ok())?;
        Ok(device)
    }
    fn stream(&self, cmd: &GuiCommand) -> Result<BufReader<UnixStream>> {
        let mut conn = UnixStream::connect(&self.socket)?;
        conn.set_read_timeout(Some(Duration::from_secs(5)))?;
        writeln!(conn, "{}", serde_json::to_string(cmd)?)?;
        Ok(BufReader::new(conn))
    }
    fn request(&self, cmd: &GuiCommand) -> Result<AgentEvent> {
        read_event(&mut self.stream(cmd)?)
    }
    fn pending(&self) -> Option<PairingRequest> {
        match self.request(&GuiCommand::GetStatus).ok()? {
            AgentEvent::Status {
                pending_pairings, ..
            } => pending_pairings.into_iter().next(),
            _ => None,
        }
    }
}
fn wait_for<T>(mut check: impl FnMut() -> Option<T>) -> Result<T> {
    let start = Instant::now();
    loop {
        if let Some(value) = check() {
            return Ok(value);
        }
        anyhow::ensure!(
            start.elapsed() < Duration::from_secs(10),
            "daemon state timed out"
        );
        thread::sleep(Duration::from_millis(15));
    }
}
fn read_event(stream: &mut BufReader<UnixStream>) -> Result<AgentEvent> {
    let mut line = String::new();
    stream.read_line(&mut line)?;
    serde_json::from_str(&line).context(line)
}
#[test]
fn upgrade_pair_transfer_disconnect() -> Result<()> {
    if std::env::var_os("MANGUE_TEST_DEVICE").is_some() {
        return super::main();
    }
    let root = tempfile::tempdir()?;
    let a = root.path().join("controller");
    let b = root.path().join("peer");
    let mut rcfg = Config::default();
    rcfg.network.port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    rcfg.network.discovery = false;
    rcfg.network.tls = false;
    rcfg.input.enabled = false;
    rcfg.device.id = "old-peer".into();
    let remote = Device::start(&b, &rcfg)?;
    let mut cfg = Config::default();
    cfg.network.discovery = false;
    cfg.network.tls = false;
    cfg.network.port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    cfg.input.mouse_device = Some(a.join("fake-mouse").display().to_string());
    cfg.input.keyboard_device = Some(a.join("fake-keyboard").display().to_string());
    let addr = format!("127.0.0.1:{}", rcfg.network.port);
    let legacy_addr = "fe80::1:24800".to_owned();
    cfg.peers.push(PeerConfig::with_coords(
        "old-peer",
        Some(legacy_addr.clone()),
        2,
        1,
    ));
    let local = Device::start(&a, &cfg)?;
    assert!(matches!(
        local.request(&GuiCommand::Connect { address: legacy_addr })?,
        AgentEvent::Error { message } if message.contains("invalid peer address")
    ));
    assert!(matches!(
        local.request(&GuiCommand::Connect {
            address: addr.clone()
        })?,
        AgentEvent::Ok
    ));
    let lp = wait_for(|| local.pending())?;
    let rp = wait_for(|| remote.pending())?;
    assert_eq!(lp.code, rp.code);
    for (device, p) in [(&local, lp), (&remote, rp)] {
        assert!(matches!(
            device.request(&GuiCommand::DecidePairing {
                request: p.request,
                approve: true
            })?,
            AgentEvent::Ok
        ));
    }
    wait_for(|| match local.request(&GuiCommand::GetStatus).ok()? {
        AgentEvent::Status { peers, .. }
            if peers
                .iter()
                .any(|p| p.connected && (p.grid_x, p.grid_y) == (2, 1)) =>
        {
            Some(())
        }
        _ => None,
    })?;
    let path = a.join("config/manguesechee/config.toml");
    wait_for(|| {
        let saved: Config = toml::from_str(&fs::read_to_string(&path).ok()?).ok()?;
        (saved.peers.len() == 1
            && saved.peers[0].address.as_deref() == Some(&addr)
            && saved.peers[0].coordinates() == (2, 1))
            .then_some(())
    })?;
    let source = a.join("folder");
    fs::create_dir_all(source.join("nested/empty-dir"))?;
    fs::write(source.join("payload"), b"hello")?;
    fs::write(source.join("empty"), [])?;
    let mut wire = local.stream(&GuiCommand::SendFile {
        path: source.clone(),
    })?;
    let AgentEvent::TransferUpdate {
        transfer_id: id,
        received: false,
        ..
    } = read_event(&mut wire)?
    else {
        anyhow::bail!("expected sending")
    };
    let result = read_event(&mut wire)?;
    anyhow::ensure!(
        matches!(&result,AgentEvent::TransferUpdate{transfer_id,received:true,..} if *transfer_id==id),
        "transfer: {result:?}"
    );
    let staged = b.join("cache/manguesechee/staged");
    let folder = fs::read_dir(&staged)?
        .next()
        .context("missing delivery")??
        .path()
        .join("folder");
    assert!(folder.join("nested/empty-dir").is_dir());
    assert_eq!(fs::read(folder.join("payload"))?, b"hello");
    assert_eq!(fs::metadata(folder.join("empty"))?.len(), 0);
    let big = a.join("interrupted");
    fs::File::create(&big)?.set_len(32 * 1024 * 1024)?;
    let mut wire = local.stream(&GuiCommand::SendFile { path: big })?;
    assert!(matches!(
        read_event(&mut wire)?,
        AgentEvent::TransferUpdate {
            received: false,
            ..
        }
    ));
    wait_for(|| match remote.request(&GuiCommand::GetStatus).ok()? {
        AgentEvent::Status {
            active_transfers, ..
        } if active_transfers.iter().any(|t| t.bytes_transferred > 0) => Some(()),
        _ => None,
    })?;
    assert!(matches!(
        local.request(&GuiCommand::ForgetPeer { address: addr })?,
        AgentEvent::Ok
    ));
    assert!(matches!(read_event(&mut wire)?, AgentEvent::Error { .. }));
    wait_for(|| match remote.request(&GuiCommand::GetStatus).ok()? {
        AgentEvent::Status {
            active_transfers,
            transfer_history,
            ..
        } if active_transfers.is_empty() && transfer_history.len() == 1 => Some(()),
        _ => None,
    })?;
    assert_eq!(fs::read_dir(&staged)?.count(), 1);
    Ok(())
}
