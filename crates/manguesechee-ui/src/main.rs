slint::include_modules!();

mod tray;

use manguesechee_core::{config, ipc};
use slint::Model;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use tracing::{info, warn};

type TrayHandle = Option<ksni::blocking::Handle<tray::ManguesecheeTray>>;

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    let window = MainWindow::new()?;

    setup_lifecycle(&window);
    let tray = tray::ManguesecheeTray::new(window.as_weak());
    let tray_handle = tray.spawn_tray();
    // Without a tray, a hidden window could never be shown again.
    if tray_handle.is_none() {
        window.window().on_close_requested(|| {
            let _ = slint::quit_event_loop();
            slint::CloseRequestResponse::HideWindow
        });
        let w = window.as_weak();
        window.on_hide_to_tray(move || {
            if let Some(w) = w.upgrade() {
                show_toast(&w, "No system tray available on this desktop", true);
            }
        });
    }

    init_app_state(&window, tray_handle.is_some());

    if let Ok(cfg) = config::load() {
        populate_settings_from_config(&window, &cfg);
    }

    setup_theme_and_toast(&window);
    setup_modals(&window);
    setup_service_controls(&window);
    setup_wizard(&window);
    setup_settings(&window);
    setup_topology(&window);
    setup_logs(&window);
    setup_cursor_and_edge(&window, tray_handle.clone());
    setup_peers(&window);
    setup_connection_controls(&window, tray_handle.clone());

    let _poll_timer = setup_polling_timer(&window, tray_handle);

    window.run()?;
    Ok(())
}

fn setup_lifecycle(window: &MainWindow) {
    window.window().on_close_requested(move || {
        info!("Window close requested — minimizing to system tray");
        slint::CloseRequestResponse::HideWindow
    });

    let w = window.as_weak();
    window.on_hide_to_tray(move || {
        if let Some(w) = w.upgrade() {
            info!("Hide to tray clicked");
            let _ = w.hide();
        }
    });
}

type Job = Box<dyn FnOnce() + Send>;

/// Run socket, process and disk work on one ordered worker thread, then apply
/// the result on the UI thread.
fn background<T: Send + 'static>(
    w: &MainWindow,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(MainWindow, T) + Send + 'static,
) {
    static WORKER: std::sync::LazyLock<std::sync::mpsc::Sender<Job>> =
        std::sync::LazyLock::new(|| {
            let (tx, rx) = std::sync::mpsc::channel::<Job>();
            std::thread::spawn(move || rx.into_iter().for_each(|job| job()));
            tx
        });
    let w = w.as_weak();
    let _ = WORKER.send(Box::new(move || {
        let result = work();
        let _ = w.upgrade_in_event_loop(move |w| done(w, result));
    }));
}

/// Send a command and report its real outcome.
fn command(w: &MainWindow, cmd: ipc::GuiCommand, done: impl FnOnce(MainWindow) + Send + 'static) {
    background(
        w,
        move || ipc::request(&cmd).map(|_| ()),
        move |w, result| match result {
            Ok(()) => done(w),
            Err(e) => show_toast(&w, &format!("{e:#}"), true),
        },
    );
}

/// Run `systemctl --user` and wait for its verdict.
fn systemctl(args: &[&str]) -> anyhow::Result<()> {
    let status = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .status()?;
    anyhow::ensure!(status.success(), "systemctl {} failed", args.join(" "));
    Ok(())
}

fn init_app_state(window: &MainWindow, has_tray: bool) {
    let first_run = !config::config_path().exists();

    if first_run {
        info!("first run — showing wizard");
        window.set_view(AppView::Wizard);
    } else {
        window.set_view(AppView::Connecting);
        window.set_status("Connecting to agent…".into());
        background(
            window,
            || {
                ensure_agent_running();
                is_service_active()
            },
            |w, running| {
                w.set_is_service_running(running);
                w.set_status(if running {
                    "Ready".into()
                } else {
                    "Service Stopped".into()
                });
            },
        );
        window.set_view(AppView::Main);

        let start_in_tray =
            std::env::args().any(|a| a == "--tray" || a == "--minimized" || a == "-m");
        if start_in_tray && has_tray {
            info!("Started with --tray / --minimized flag; hiding window to system tray");
            let w = window.as_weak();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = w.upgrade() {
                    let _ = w.hide();
                }
            });
        }
    }
}

fn setup_theme_and_toast(window: &MainWindow) {
    let w = window.as_weak();
    window.on_dismiss_toast(move || {
        if let Some(w) = w.upgrade() {
            w.set_toast_visible(false);
        }
    });

    let w = window.as_weak();
    window.on_toggle_theme(move || {
        if let Some(w) = w.upgrade() {
            apply_theme(&w, !w.get_is_dark());
        }
    });

    let w = window.as_weak();
    window.on_theme_changed(move |idx| {
        if let Some(w) = w.upgrade() {
            apply_theme(&w, idx == 0);
        }
    });
}

fn apply_theme(w: &MainWindow, dark: bool) {
    w.set_is_dark(dark);
    let theme = if dark { "dark" } else { "light" };
    background(
        w,
        move || config::update(|cfg| cfg.theme = theme.into()),
        move |w, saved| match saved {
            Ok(_) if dark => show_toast(&w, "Switched to Dark theme", false),
            Ok(_) => show_toast(&w, "Switched to Light theme", false),
            Err(e) => show_toast(&w, &format!("Config error: {e:#}"), true),
        },
    );
}

fn setup_modals(window: &MainWindow) {
    let w = window.as_weak();
    window.on_open_connect_modal(move || {
        if let Some(w) = w.upgrade() {
            w.set_active_modal(1);
        }
    });

    let w = window.as_weak();
    window.on_close_modal(move || {
        if let Some(w) = w.upgrade() {
            if w.get_active_modal() == 3 {
                let request = w.get_modal_target_addr().to_string();
                command(
                    &w,
                    ipc::GuiCommand::DecidePairing {
                        request,
                        approve: false,
                    },
                    |_| {},
                );
            }
            w.set_active_modal(0);
            w.set_modal_target_addr("".into());
        }
    });

    let w = window.as_weak();
    window.on_open_unpair_modal(move |addr| {
        let Some(w) = w.upgrade() else { return };
        let addr_str = addr.to_string();
        w.set_modal_target_addr(addr_str.clone().into());
        w.set_modal_title("Unpair Machine".into());
        w.set_modal_message(format!("Are you sure you want to unpair {addr_str}? You will need to pair again to share controls.").into());
        w.set_active_modal(2);
    });

    let w = window.as_weak();
    window.on_modal_connect_submitted(move |addr, side| {
        let Some(w) = w.upgrade() else { return };
        let addr_str = addr.trim().to_string();
        let side_str = side.trim().to_lowercase();
        w.set_active_modal(0);
        if addr_str.is_empty() {
            return;
        }

        let address = match manguesechee_core::files::normalize_address(&addr_str) {
            Ok(address) => address,
            Err(e) => return show_toast(&w, &e.to_string(), true),
        };
        let cell = side_cell(&side_str);
        let target = address.clone();
        background(
            &w,
            move || {
                config::update(|cfg| cfg.place_peer(&target, cell))?;
                ipc::request(&ipc::GuiCommand::Connect { address: target })
            },
            move |w, result| match result {
                Ok(_) => show_toast(&w, &format!("Connecting to {address}…"), false),
                Err(e) => show_toast(&w, &format!("{e:#}"), true),
            },
        );
    });

    let w = window.as_weak();
    window.on_modal_confirm_submitted(move || {
        let Some(w) = w.upgrade() else { return };
        let addr_str = w.get_modal_target_addr().to_string();
        if w.get_active_modal() == 3 {
            command(
                &w,
                ipc::GuiCommand::DecidePairing {
                    request: addr_str,
                    approve: true,
                },
                |_| {},
            );
            w.set_active_modal(0);
            return;
        }
        w.set_active_modal(0);
        w.set_modal_target_addr("".into());

        if !addr_str.is_empty() {
            forget(&w, addr_str);
        }
    });
}

/// The agent owns trust removal: nothing is shown as removed unless it says so.
fn forget(w: &MainWindow, address: String) {
    let cmd = ipc::GuiCommand::ForgetPeer {
        address: address.clone(),
    };
    command(w, cmd, move |w| {
        let mut peers: Vec<PeerEntry> = w.get_peers().iter().collect();
        peers.retain(|p| p.address != address.as_str());
        w.set_peers(peers.as_slice().into());
        show_toast(&w, &format!("Unpaired {address}"), false);
    });
}

fn side_cell(side: &str) -> (i32, i32) {
    match side {
        "left" => (-1, 0),
        "above" => (0, 1),
        "below" => (0, -1),
        _ => (1, 0),
    }
}

fn setup_service_controls(window: &MainWindow) {
    let w = window.as_weak();
    window.on_start_service(move || {
        if let Some(w) = w.upgrade() {
            service_action(&w, "start", "Running", "Agent daemon started");
        }
    });

    let w = window.as_weak();
    window.on_stop_service(move || {
        if let Some(w) = w.upgrade() {
            service_action(&w, "stop", "Service Stopped", "Agent daemon stopped");
        }
    });

    let w = window.as_weak();
    window.on_restart_service(move || {
        if let Some(w) = w.upgrade() {
            w.set_status("Restarting…".into());
            service_action(&w, "restart", "Ready", "Agent daemon restarted");
        }
    });
}

fn service_action(w: &MainWindow, action: &'static str, status: &'static str, toast: &'static str) {
    info!("{action} agent service");
    background(
        w,
        move || {
            let result = systemctl(&[action, "manguesechee-agent"]);
            match action {
                // Also covers an agent started outside systemd.
                "stop" => {
                    let shutdown = ipc::request(&ipc::GuiCommand::Shutdown).map(|_| ());
                    result.or(shutdown)
                }
                "start" => {
                    ensure_agent_running();
                    anyhow::ensure!(is_service_active(), "the agent did not start");
                    Ok(())
                }
                _ => result,
            }
        },
        move |w, result| match result {
            Ok(()) => {
                w.set_is_service_running(action != "stop");
                w.set_status(status.into());
                show_toast(&w, toast, false);
            }
            Err(e) => show_toast(&w, &format!("{e:#}"), true),
        },
    );
}

fn setup_wizard(window: &MainWindow) {
    let w = window.as_weak();
    window.on_wizard_finish(move |role, peer_addr, side| {
        let Some(w) = w.upgrade() else { return };
        w.set_status("Saving configuration…".into());
        let peer_addr = peer_addr.trim().to_string();
        let side = side.trim().to_lowercase();
        background(
            &w,
            move || -> anyhow::Result<config::Config> {
                let detected = manguesechee_input::try_detect_screen_size();
                let cfg = config::update(|cfg| {
                    cfg.input.enabled = role != 1;
                    cfg.update_primary_peer(&peer_addr, &side);
                    if cfg.screen.width == 1920 && cfg.screen.height == 1080 {
                        if let Some((width, height)) = detected {
                            cfg.screen.width = width;
                            cfg.screen.height = height;
                        }
                    }
                    cfg.clone()
                })?;
                ensure_agent_running();
                systemctl(&["enable", "--now", "manguesechee-agent"])?;
                Ok(cfg)
            },
            |w, result| match result {
                Ok(cfg) => {
                    populate_settings_from_config(&w, &cfg);
                    w.set_is_service_running(true);
                    w.set_status("Ready".into());
                    w.set_view(AppView::Main);
                }
                Err(e) => w.set_status(format!("Setup error: {e:#}").into()),
            },
        );
    });
}

fn setup_settings(window: &MainWindow) {
    let w = window.as_weak();
    window.on_save_settings(move || {
        let Some(w) = w.upgrade() else { return };
        let form = match SettingsForm::read(&w) {
            Ok(form) => form,
            Err(e) => return show_toast(&w, &e.to_string(), true),
        };
        let autostart = w.get_setting_autostart();
        background(
            &w,
            move || -> anyhow::Result<config::Config> {
                let cfg = config::update(|cfg| {
                    form.apply(cfg);
                    cfg.clone()
                })?;
                info!("configuration saved");
                let toggle = if autostart { "enable" } else { "disable" };
                systemctl(&[toggle, "manguesechee-agent"])
                    .and_then(|()| systemctl(&["restart", "manguesechee-agent"]))
                    .map_err(|e| anyhow::anyhow!("settings saved, but {e}"))?;
                Ok(cfg)
            },
            |w, result| match result {
                Ok(cfg) => {
                    populate_settings_from_config(&w, &cfg);
                    show_toast(&w, "Settings saved & service restarted", false);
                }
                Err(e) => {
                    warn!("settings: {e:#}");
                    show_toast(&w, &format!("{e:#}"), true);
                }
            },
        );
    });

    let w = window.as_weak();
    window.on_randomize_display_name(move || {
        let Some(w) = w.upgrade() else { return };
        let mut excluded: Vec<String> = w
            .get_peers()
            .iter()
            .map(|p| p.display_name.to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let current_local = w.get_local_display_name().to_string();
        if !current_local.is_empty() {
            excluded.push(current_local);
        }
        let rand_name = manguesechee_core::names::generate_free_name(&excluded);
        // The same button serves the settings form and the peer rename dialog.
        if w.get_active_modal() == 4 {
            w.set_modal_rename_name(rand_name.clone().into());
        } else {
            w.set_setting_display_name(rand_name.clone().into());
        }
        show_toast(&w, &format!("🎲 Generated free name: {rand_name}"), false);
    });

    let w = window.as_weak();
    window.on_rename_peer(move |addr, new_name| {
        let Some(w) = w.upgrade() else { return };
        let addr_str = addr.to_string();
        let name_str = new_name.trim().to_string();
        if name_str.is_empty() {
            return;
        }

        let cmd = ipc::GuiCommand::SetPeerDisplayName {
            address: addr_str,
            display_name: name_str.clone(),
        };
        command(&w, cmd, move |w| {
            show_toast(&w, &format!("Renamed to: {name_str}"), false);
        });
    });

    let w = window.as_weak();
    window.on_auto_detect_screen(move || {
        let Some(w) = w.upgrade() else { return };
        if let Some((width, height)) = manguesechee_input::try_detect_screen_size() {
            w.set_setting_width(width.to_string().into());
            w.set_setting_height(height.to_string().into());
            show_toast(
                &w,
                &format!("Auto-detected screen geometry: {width}×{height}"),
                false,
            );
        } else {
            show_toast(
                &w,
                "Hardware detection unavailable; keeping current geometry",
                true,
            );
        }
    });
}

fn setup_topology(window: &MainWindow) {
    let w = window.as_weak();
    window.on_save_topology(move |pos| {
        let Some(w) = w.upgrade() else { return };
        let position = pos.trim().to_lowercase();
        let address = w.get_connected_peer().to_string();
        move_peer(&w, address, side_cell(&position));
    });

    let w = window.as_weak();
    window.on_save_topology_grid(move |addr, gx, gy| {
        if let Some(w) = w.upgrade() {
            move_peer(&w, addr.to_string(), (gx, gy));
        }
    });
}

/// The agent validates, persists and synchronizes the layout.
fn move_peer(w: &MainWindow, address: String, (x, y): (i32, i32)) {
    let cmd = ipc::GuiCommand::SyncTopologyGrid {
        address,
        grid_x: x,
        grid_y: y,
    };
    command(w, cmd, move |w| {
        show_toast(&w, &format!("Screen placed at ({x}, {y})"), false);
        w.set_topology_configured(true);
        w.set_topology_notice(
            format!("Screen grid coordinates set to ({x}, {y}). Traversable via mouse and Ctrl+Alt+Arrows.").into(),
        );
    });
}

fn setup_logs(window: &MainWindow) {
    let w = window.as_weak();
    window.on_copy_logs(move || {
        let Some(w) = w.upgrade() else { return };
        let lines: Vec<String> = w.get_log_lines().iter().map(|s| s.to_string()).collect();
        background(
            &w,
            move || {
                let all_text = if lines.is_empty() {
                    fetch_journal_logs().join("\n")
                } else {
                    lines.join("\n")
                };
                let _ = std::fs::write("/tmp/manguesechee-latest-logs.txt", &all_text);
                copy_to_clipboard(&all_text)
            },
            |w, copied| {
                let message = if copied {
                    "Logs copied to clipboard"
                } else {
                    "Logs saved to /tmp/manguesechee-latest-logs.txt"
                };
                show_toast(&w, message, false);
            },
        );
    });

    // The journal is read on demand; filtering works on that copy.
    let journal = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

    let w = window.as_weak();
    let cache = journal.clone();
    window.on_refresh_logs(move || {
        let Some(w) = w.upgrade() else { return };
        let cache = cache.clone();
        background(&w, fetch_journal_logs, move |w, logs| {
            *cache.lock().unwrap() = logs;
            let filter = w.get_log_filter();
            show_logs(
                &w,
                &cache.lock().unwrap(),
                w.get_log_level_filter(),
                &filter,
            );
        });
    });

    let w = window.as_weak();
    let cache = journal.clone();
    window.on_filter_logs_level(move |level| {
        if let Some(w) = w.upgrade() {
            show_logs(&w, &cache.lock().unwrap(), level, &w.get_log_filter());
        }
    });

    let w = window.as_weak();
    window.on_filter_logs_text(move |q| {
        if let Some(w) = w.upgrade() {
            show_logs(&w, &journal.lock().unwrap(), w.get_log_level_filter(), &q);
        }
    });

    let w = window.as_weak();
    window.on_clear_logs(move || {
        let Some(w) = w.upgrade() else { return };
        w.set_log_lines((&[] as &[slint::SharedString]).into());
    });
}

fn show_logs(w: &MainWindow, logs: &[String], level: i32, query: &str) {
    let lines: Vec<slint::SharedString> = apply_log_filters(logs, level, query)
        .into_iter()
        .map(Into::into)
        .collect();
    w.set_log_lines(lines.as_slice().into());
}

fn setup_cursor_and_edge(window: &MainWindow, tray_handle: TrayHandle) {
    let w = window.as_weak();
    let th = tray_handle;
    window.on_toggle_cursor_lock(move || {
        let Some(w) = w.upgrade() else { return };
        let new_lock = !w.get_cursor_locked();
        let th = th.clone();
        let cmd = ipc::GuiCommand::SetCursorLock { locked: new_lock };
        command(&w, cmd, move |w| {
            w.set_cursor_locked(new_lock);
            if let Some(handle) = th {
                handle.update(move |t| t.cursor_locked = new_lock);
            }
            show_toast(
                &w,
                if new_lock {
                    "Cursor locked to local screen"
                } else {
                    "Cursor unlocked — edge switching enabled"
                },
                false,
            );
        });
    });
}

fn setup_peers(window: &MainWindow) {
    let w = window.as_weak();
    window.on_ping_peer(move |addr| {
        let Some(w) = w.upgrade() else { return };
        let addr_str = addr.to_string();

        let mut peers: Vec<PeerEntry> = w.get_peers().iter().collect();
        for p in &mut peers {
            if p.address == addr_str.as_str() || addr_str.contains(p.address.as_str()) {
                p.ping_status = "Pinging…".into();
            }
        }
        w.set_peers(peers.as_slice().into());

        let w_async = w.as_weak();
        let target_addr = addr_str.clone();
        std::thread::spawn(move || {
            use std::net::ToSocketAddrs;
            let host_port = if target_addr.contains(':') {
                target_addr.clone()
            } else {
                format!("{target_addr}:24800")
            };

            let start = std::time::Instant::now();
            let ping_res = match host_port.to_socket_addrs() {
                Ok(mut addrs) => {
                    if let Some(sock_addr) = addrs.next() {
                        match std::net::TcpStream::connect_timeout(
                            &sock_addr,
                            std::time::Duration::from_millis(1500),
                        ) {
                            Ok(_) => {
                                let ms = start.elapsed().as_millis();
                                format!("{ms}ms")
                            }
                            Err(_) => "Timeout".to_string(),
                        }
                    } else {
                        "Invalid".to_string()
                    }
                }
                Err(_) => "Unresolved".to_string(),
            };

            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = w_async.upgrade() {
                    let mut peers: Vec<PeerEntry> = w.get_peers().iter().collect();
                    for p in &mut peers {
                        if p.address == target_addr.as_str()
                            || target_addr.contains(p.address.as_str())
                        {
                            p.ping_status = ping_res.clone().into();
                        }
                    }
                    w.set_peers(peers.as_slice().into());
                }
            });
        });
    });

    let w = window.as_weak();
    window.on_forget_peer(move |addr| {
        if let Some(w) = w.upgrade() {
            forget(&w, addr.to_string());
        }
    });

    let w = window.as_weak();
    window.on_update_peer_position(move |addr, pos| {
        if let Some(w) = w.upgrade() {
            move_peer(&w, addr.to_string(), side_cell(&pos.to_lowercase()));
        }
    });

    let w = window.as_weak();
    window.on_toggle_discovery(move |enabled| {
        if let Some(w) = w.upgrade() {
            command(&w, ipc::GuiCommand::SetDiscovery { enabled }, |_| {});
        }
    });

    let w = window.as_weak();
    window.on_toggle_file_transfer(move |enabled| {
        if let Some(w) = w.upgrade() {
            command(&w, ipc::GuiCommand::SetFileTransfer { enabled }, move |w| {
                w.set_setting_file_transfer(enabled)
            });
        }
    });

    let w = window.as_weak();
    window.on_toggle_tls(move |enabled| {
        if let Some(w) = w.upgrade() {
            // TLS is mandatory: the agent refuses to turn it off.
            w.set_setting_tls(true);
            command(&w, ipc::GuiCommand::SetTls { enabled }, |_| {});
        }
    });
}

fn setup_connection_controls(window: &MainWindow, tray_handle: TrayHandle) {
    let w = window.as_weak();
    window.on_connect_requested(move |addr| {
        let Some(w) = w.upgrade() else { return };
        w.set_connection_error("".into());
        w.set_topology_configured(false);
        w.set_topology_notice("".into());
        w.set_status(format!("Connecting to {addr}…").into());
        let cmd = ipc::GuiCommand::Connect {
            address: addr.to_string(),
        };
        command(&w, cmd, |_| {});
    });

    let w = window.as_weak();
    window.on_disconnect_requested(move || {
        let Some(w) = w.upgrade() else { return };
        let th = tray_handle.clone();
        command(&w, ipc::GuiCommand::Disconnect, move |w| {
            if let Some(handle) = th {
                handle.update(|t| {
                    t.status_text = "Disconnected".into();
                    t.connected_to = None;
                    t.is_forwarding = false;
                });
            }
            w.set_connected_peer("".into());
            w.set_topology_configured(false);
            w.set_topology_notice("".into());
            w.set_status("Disconnected".into());
        });
    });

    let w = window.as_weak();
    window.on_dismiss_error(move || {
        if let Some(w) = w.upgrade() {
            w.set_dismissed_error(w.get_connection_error());
            w.set_connection_error("".into());
        }
    });
}

fn setup_polling_timer(window: &MainWindow, tray_handle: TrayHandle) -> slint::Timer {
    let w = window.as_weak();
    let th = tray_handle;
    let pending = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_secs(2),
        move || {
            use std::sync::atomic::Ordering;
            let Some(w) = w.upgrade() else { return };
            // A slow agent must not pile up polls.
            if w.get_view() != AppView::Main || pending.swap(true, Ordering::SeqCst) {
                return;
            }
            let (th, pending) = (th.clone(), pending.clone());
            background(
                &w,
                || {
                    let status = ipc::request(&ipc::GuiCommand::GetStatus).ok();
                    let running = status.is_some() || agent_alive() || is_service_active();
                    (running, status)
                },
                move |w, (running, status)| {
                    pending.store(false, Ordering::SeqCst);
                    apply_status(&w, th, running, status);
                },
            );
        },
    );
    timer
}

/// Every view shows the latest answer in full, or that there is none.
fn apply_status(
    w: &MainWindow,
    th: TrayHandle,
    service_running: bool,
    status: Option<ipc::AgentEvent>,
) {
    w.set_is_service_running(service_running);
    let Some(ipc::AgentEvent::Status {
        local_name,
        local_display_name,
        connected_to,
        discovery,
        file_transfer_enabled,
        tls_enabled,
        tls_active,
        peers,
        cursor_locked,
        last_error,
        topology_configured,
        active_transfers,
        transfer_history,
        active_peer,
        pending_pairings,
        ..
    }) = status
    else {
        let text = if service_running {
            "Agent not responding"
        } else {
            "Service Stopped"
        };
        w.set_status(text.into());
        w.set_connected_peer("".into());
        w.set_connection_error("".into());
        w.set_tls_active(false);
        w.set_topology_configured(false);
        w.set_active_transfers((&[] as &[TransferItem]).into());
        w.set_topology_peers((&[] as &[PeerEntry]).into());
        w.set_peers((&[] as &[PeerEntry]).into());
        if let Some(handle) = th {
            handle.update(move |t| {
                t.status_text = text.into();
                t.is_service_running = service_running;
                t.is_forwarding = false;
                t.connected_to = None;
                t.peers.clear();
            });
        }
        return;
    };
    if w.get_active_modal() == 3
        && !pending_pairings
            .iter()
            .any(|p| p.request == w.get_modal_target_addr().as_str())
    {
        w.set_active_modal(0);
    }
    if w.get_active_modal() == 0 {
        if let Some(p) = pending_pairings.first() {
            w.set_modal_title(p.name.clone().into());
            w.set_modal_pin_code(p.code.clone().into());
            w.set_modal_target_addr(p.request.clone().into());
            w.set_active_modal(3);
        }
    }
    let status_str = match &connected_to {
        Some(p) => {
            let peer_disp = peers
                .iter()
                .find(|item| item.address == *p || p.contains(&item.address))
                .map(|item| item.effective_display_name())
                .unwrap_or_else(|| manguesechee_core::names::clean_display_name("", p));
            if active_peer.is_some() {
                format!("Forwarding → {peer_disp}")
            } else {
                format!("Connected to {peer_disp}")
            }
        }
        None => "Ready".into(),
    };

    if let Some(handle) = th {
        let is_fwd = active_peer.is_some();
        let locked = cursor_locked;
        let conn = connected_to.clone();
        let p_list = peers.clone();
        let s_str = status_str.clone();
        handle.update(move |t| {
            t.status_text = s_str;
            t.is_service_running = true;
            t.is_forwarding = is_fwd;
            t.cursor_locked = locked;
            t.connected_to = conn;
            t.peers = p_list;
        });
    }

    w.set_local_name(local_name.into());
    if !local_display_name.trim().is_empty() {
        let prev_disp = w.get_local_display_name().to_string();
        if prev_disp != local_display_name {
            w.set_local_display_name(local_display_name.clone().into());
            w.set_setting_display_name(local_display_name.clone().into());
            if !prev_disp.is_empty() && prev_disp != "Quantum Toaster" && prev_disp != "unknown" {
                show_toast(
                    w,
                    &format!("LAN collision resolved: renamed to '{local_display_name}'"),
                    false,
                );
            }
        }
    }
    w.set_discovery(discovery);
    w.set_setting_file_transfer(file_transfer_enabled);
    w.set_setting_tls(tls_enabled);
    w.set_tls_active(tls_active);
    w.set_cursor_locked(cursor_locked);
    w.set_status(status_str.into());

    let transfers: Vec<TransferItem> = active_transfers
        .iter()
        .map(|t| {
            let pct = if t.total_bytes > 0 {
                (t.bytes_transferred as f32 / t.total_bytes as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            TransferItem {
                name: t.filename.clone().into(),
                size_text: format!(
                    "{}/{}",
                    format_bytes_ui(t.bytes_transferred),
                    format_bytes_ui(t.total_bytes)
                )
                .into(),
                progress: pct,
                status_text: format!("{:.0}%", pct * 100.0).into(),
                is_receiving: t.is_receiving,
            }
        })
        .collect();
    w.set_active_transfers(transfers.as_slice().into());

    let history: Vec<HistoryItem> = transfer_history
        .iter()
        .map(|h| HistoryItem {
            name: h.filename.clone().into(),
            size_text: format_bytes_ui(h.total_bytes).into(),
            time_text: h.completed_at.clone().into(),
            is_receiving: h.is_receiving,
        })
        .collect();
    w.set_transfer_history(history.as_slice().into());

    let error = last_error
        .filter(|e| w.get_dismissed_error() != e.as_str())
        .unwrap_or_default();
    w.set_connection_error(error.into());
    w.set_connected_peer(connected_to.unwrap_or_default().into());

    w.set_topology_configured(topology_configured);

    let entries: Vec<PeerEntry> = peers
        .iter()
        .map(|p| {
            let disp = p.effective_display_name();
            PeerEntry {
                name: p.name.clone().into(),
                display_name: disp.into(),
                address: p.address.clone().into(),
                paired: p.paired,
                connected: p.connected,
                ping_status: "".into(),
                position: p.position.clone().into(),
                grid_x: p.grid_x,
                grid_y: p.grid_y,
            }
        })
        .collect();
    let verified: Vec<PeerEntry> = entries
        .iter()
        .filter(|p| p.paired || p.connected)
        .cloned()
        .collect();
    w.set_topology_peers(verified.as_slice().into());
    w.set_peers(entries.as_slice().into());
}

fn show_toast(w: &MainWindow, msg: &str, is_error: bool) {
    w.set_toast_text(msg.into());
    w.set_toast_is_error(is_error);
    w.set_toast_visible(true);
    let w_weak = w.as_weak();
    slint::Timer::single_shot(std::time::Duration::from_millis(3500), move || {
        if let Some(w) = w_weak.upgrade() {
            w.set_toast_visible(false);
        }
    });
}

/// The settings form, validated before anything is written.
struct SettingsForm {
    name: String,
    display_name: String,
    receive_only: bool,
    port: u16,
    width: u32,
    height: u32,
    discovery: bool,
    clipboard: bool,
    files: bool,
    delay: u32,
    deadzone: u32,
    velocity: u32,
    cursor_locked: bool,
    hotkeys: [String; 3],
    peer: String,
    side: String,
    dark: bool,
}

fn number<T: std::str::FromStr>(field: &str, value: &str) -> anyhow::Result<T> {
    value
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("{field}: '{value}' is not a valid number"))
}

fn nonzero<T: std::str::FromStr + Default + PartialEq>(
    field: &str,
    value: &str,
) -> anyhow::Result<T> {
    let parsed: T = number(field, value)?;
    anyhow::ensure!(parsed != T::default(), "{field} cannot be zero");
    Ok(parsed)
}

impl SettingsForm {
    fn read(w: &MainWindow) -> anyhow::Result<Self> {
        let text = |v: slint::SharedString| v.trim().to_string();
        Ok(Self {
            name: text(w.get_setting_name()),
            display_name: text(w.get_setting_display_name()),
            receive_only: w.get_setting_role() == 1,
            port: nonzero("Port", &w.get_setting_port())?,
            width: nonzero("Screen width", &w.get_setting_width())?,
            height: nonzero("Screen height", &w.get_setting_height())?,
            discovery: w.get_setting_discovery(),
            clipboard: w.get_setting_clipboard(),
            files: w.get_setting_file_transfer(),
            delay: number("Edge delay", &w.get_setting_switch_delay())?,
            deadzone: number("Corner dead zone", &w.get_setting_deadzone())?,
            velocity: number("Flick velocity", &w.get_setting_velocity())?,
            cursor_locked: w.get_cursor_locked(),
            hotkeys: [
                text(w.get_setting_hotkey_lock()),
                text(w.get_setting_hotkey_switch()),
                text(w.get_setting_hotkey_escape()),
            ],
            peer: text(w.get_setting_peer_addr()),
            side: text(w.get_setting_peer_pos()).to_lowercase(),
            dark: w.get_is_dark(),
        })
    }

    fn apply(&self, cfg: &mut config::Config) {
        if !self.name.is_empty() {
            cfg.device.name = self.name.clone();
        }
        if !self.display_name.is_empty() {
            cfg.device.display_name = self.display_name.clone();
        }
        cfg.input.enabled = !self.receive_only;
        cfg.network.port = self.port;
        cfg.network.discovery = self.discovery;
        cfg.network.tls = true;
        cfg.clipboard.enabled = self.clipboard;
        cfg.clipboard.files_enabled = self.files;
        cfg.screen.width = self.width;
        cfg.screen.height = self.height;
        cfg.input.switch_delay_ms = self.delay;
        cfg.input.corner_deadzone_px = self.deadzone;
        cfg.input.edge_velocity_threshold = self.velocity;
        cfg.input.cursor_locked = self.cursor_locked;
        let [lock, switch, escape] = self.hotkeys.clone();
        cfg.hotkeys.enabled =
            !lock.eq_ignore_ascii_case("disabled") || !switch.eq_ignore_ascii_case("disabled");
        cfg.hotkeys.toggle_cursor_lock = lock;
        cfg.hotkeys.switch_screen = switch;
        cfg.hotkeys.emergency_escape = escape;
        cfg.update_primary_peer(&self.peer, &self.side);
        cfg.theme = if self.dark { "dark" } else { "light" }.into();
    }
}

fn populate_settings_from_config(w: &MainWindow, cfg: &config::Config) {
    let is_dark = cfg.theme.as_str() != "light";
    w.set_is_dark(is_dark);
    w.set_local_ip(detect_local_ip().into());
    w.set_local_name(cfg.device.name.clone().into());
    w.set_local_display_name(cfg.device.display_name.clone().into());
    w.set_setting_name(cfg.device.name.clone().into());
    w.set_setting_display_name(cfg.device.display_name.clone().into());
    w.set_setting_port(cfg.network.port.to_string().into());
    w.set_setting_discovery(cfg.network.discovery);
    w.set_setting_clipboard(cfg.clipboard.enabled);
    w.set_setting_file_transfer(cfg.clipboard.files_enabled);
    w.set_setting_tls(true);
    w.set_setting_autostart(is_autostart_enabled());
    w.set_setting_width(cfg.screen.width.to_string().into());
    w.set_setting_height(cfg.screen.height.to_string().into());
    w.set_setting_switch_delay(cfg.input.switch_delay_ms.to_string().into());
    w.set_setting_deadzone(cfg.input.corner_deadzone_px.to_string().into());
    w.set_setting_velocity(cfg.input.edge_velocity_threshold.to_string().into());
    w.set_cursor_locked(cfg.input.cursor_locked);
    w.set_setting_hotkey_lock(cfg.hotkeys.toggle_cursor_lock.clone().into());
    w.set_setting_hotkey_switch(cfg.hotkeys.switch_screen.clone().into());
    w.set_setting_hotkey_escape(cfg.hotkeys.emergency_escape.clone().into());

    // Role: 0=Both, 1=Receive only (`input.enabled`)
    let role = if !cfg.input.enabled {
        w.set_role_label("Receive only".into());
        1
    } else {
        w.set_role_label("Server + Client (Bidirectional)".into());
        0
    };
    w.set_setting_role(role);

    if let Some(p) = cfg.peers.first() {
        w.set_setting_peer_addr(p.address.clone().unwrap_or_default().into());
        w.set_setting_peer_pos(p.position.clone().into());
    } else {
        w.set_setting_peer_pos("right".into());
    }
}

fn is_autostart_enabled() -> bool {
    let out = Command::new("systemctl")
        .args(["--user", "is-enabled", "manguesechee-agent"])
        .output();
    if let Ok(o) = out {
        String::from_utf8_lossy(&o.stdout).trim() == "enabled"
    } else {
        false
    }
}

fn apply_log_filters(raw_logs: &[String], level: i32, query: &str) -> Vec<String> {
    let q_lower = query.trim().to_lowercase();
    raw_logs
        .iter()
        .filter(|line| {
            let l_upper = line.to_uppercase();
            let matches_level = match level {
                1 => {
                    l_upper.contains("ERROR")
                        || l_upper.contains("ERR")
                        || l_upper.contains("FAILED")
                        || l_upper.contains("PANICKED")
                }
                2 => l_upper.contains("WARN"),
                3 => l_upper.contains("INFO"),
                _ => true,
            };
            if !matches_level {
                return false;
            }
            if q_lower.is_empty() {
                return true;
            }
            line.to_lowercase().contains(&q_lower)
        })
        .cloned()
        .collect()
}

fn detect_local_ip() -> String {
    if let Ok(socket) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if socket.connect("8.8.8.8:80").is_ok() {
            if let Ok(addr) = socket.local_addr() {
                let ip = addr.ip();
                if !ip.is_loopback() {
                    return ip.to_string();
                }
            }
        }
    }
    let out = Command::new("hostname").arg("-I").output();
    if let Ok(o) = out {
        let s = String::from_utf8_lossy(&o.stdout);
        if let Some(first_ip) = s.split_whitespace().next() {
            return first_ip.to_string();
        }
    }
    "127.0.0.1".to_string()
}

fn is_service_active() -> bool {
    let out = Command::new("systemctl")
        .args(["--user", "is-active", "manguesechee-agent"])
        .output();
    if let Ok(o) = out {
        if String::from_utf8_lossy(&o.stdout).trim() == "active" {
            return true;
        }
    }
    agent_alive()
}

fn fetch_journal_logs() -> Vec<String> {
    let output = Command::new("journalctl")
        .args([
            "--user",
            "-u",
            "manguesechee-agent",
            "-n",
            "100",
            "--no-pager",
            "-o",
            "short-iso",
        ])
        .output();

    match output {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            let lines: Vec<String> = text
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| l.to_string())
                .collect();
            if lines.is_empty() {
                vec!["[Notice] No journalctl entries available for manguesechee-agent.".into()]
            } else {
                lines
            }
        }
        _ => vec!["[Notice] No journalctl entries available for manguesechee-agent.".into()],
    }
}

static CLIPBOARD: std::sync::Mutex<Option<arboard::Clipboard>> = std::sync::Mutex::new(None);

fn copy_to_clipboard(text: &str) -> bool {
    let mut copied = false;

    // 1. Native cross-platform via arboard with Wayland data-control support
    // Keeping CLIPBOARD alive in static Mutex ensures Wayland data source thread
    // stays alive to serve paste requests when user switches windows.
    if let Ok(mut guard) = CLIPBOARD.lock() {
        if guard.is_none() {
            *guard = arboard::Clipboard::new().ok();
        }
        if let Some(board) = guard.as_mut() {
            if board.set_text(text).is_ok() {
                copied = true;
            } else {
                // Reconnect clipboard if compositor connection dropped
                *guard = arboard::Clipboard::new().ok();
                if let Some(board) = guard.as_mut() {
                    if board.set_text(text).is_ok() {
                        copied = true;
                    }
                }
            }
        }
    }

    // 2. Wayland native fallback via wl-copy (standard on COSMIC & wlroots)
    if let Ok(mut child) = Command::new("wl-copy")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            let _ = stdin.write_all(text.as_bytes());
            drop(stdin);
            let _ = child.wait();
            copied = true;
        }
    }

    // 3. X11 / Xwayland fallback via xclip
    if let Ok(mut child) = Command::new("xclip")
        .args(["-selection", "clipboard"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            let _ = stdin.write_all(text.as_bytes());
            drop(stdin);
            let _ = child.wait();
            copied = true;
        }
    }

    // 4. Fallback via xsel
    if let Ok(mut child) = Command::new("xsel")
        .args(["--clipboard", "--input"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            let _ = stdin.write_all(text.as_bytes());
            drop(stdin);
            let _ = child.wait();
            copied = true;
        }
    }

    copied
}

fn ensure_agent_running() {
    if is_service_active() {
        return;
    }
    let _ = Command::new("systemctl")
        .args(["--user", "start", "manguesechee-agent"])
        .status();
    if agent_alive() {
        return;
    }

    let bin = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("manguesechee-agent")))
        .filter(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("manguesechee-agent"));

    match Command::new(&bin)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
            std::thread::sleep(std::time::Duration::from_millis(600));
        }
        Err(e) => warn!("spawn failed: {e}"),
    }
}

fn agent_alive() -> bool {
    let Ok(s) = std::fs::read_to_string(ipc::pid_file()) else {
        return false;
    };
    let Ok(pid) = s.trim().parse::<i32>() else {
        return false;
    };
    unsafe { libc::kill(pid, 0) == 0 }
}

fn format_bytes_ui(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;

    if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_and_garbage_are_rejected_in_numeric_settings() {
        assert_eq!(nonzero::<u16>("Port", " 24800 ").unwrap(), 24800);
        for bad in ["0", "", "x", "70000"] {
            assert!(nonzero::<u16>("Port", bad).is_err(), "{bad}");
        }
        assert_eq!(number::<u32>("Delay", "0").unwrap(), 0);
    }
}
