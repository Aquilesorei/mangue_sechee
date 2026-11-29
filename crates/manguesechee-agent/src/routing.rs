use crate::{edge::EdgeDetector, ipc_server::SharedState, Opts};
use manguesechee_core::{
    config,
    events::InputEvent,
    protocol::{Edge, Message},
};
use manguesechee_input::{HotkeyAction, HotkeyMatcher};
use std::{collections::BTreeMap, time::Duration};
use tokio::sync::{mpsc, watch};

pub type Control = mpsc::UnboundedSender<Command>;
#[derive(Debug)]
pub enum Command {
    Register {
        id: String,
        address: String,
        session: [u8; 32],
        writer: mpsc::Sender<Message>,
    },
    Closed {
        id: String,
        session: [u8; 32],
    },
    Returned {
        id: String,
        session: [u8; 32],
        edge: Edge,
        ratio: Option<f32>,
    },
    Switch,
}
struct Route {
    address: String,
    session: [u8; 32],
    writer: mpsc::Sender<Message>,
}
#[derive(Default)]
struct Router {
    routes: BTreeMap<String, Route>,
    active: Option<String>,
}

impl Router {
    fn send(&mut self, id: &str, msg: Message) -> bool {
        if self
            .routes
            .get(id)
            .is_some_and(|r| r.writer.try_send(msg).is_ok())
        {
            return true;
        }
        // Dropping the sender closes the session. Its remote guard releases held input.
        self.routes.remove(id);
        if self.active.as_deref() == Some(id) {
            self.active = None;
        }
        false
    }
    fn handoff(&mut self, destination: Option<String>, edge: Edge, ratio: Option<f32>) {
        if let Some(previous) = self.active.take() {
            self.send(&previous, Message::ReturnControl { edge, ratio });
        }
        if let Some(id) = destination {
            if self.send(&id, Message::EdgeCrossed { edge, ratio }) {
                self.active = Some(id);
            }
        }
    }
    fn forward(&mut self, event: InputEvent) {
        if let Some(id) = self.active.clone() {
            self.send(&id, Message::InputEvent(event));
        }
    }
    fn close(&mut self, id: &str, session: [u8; 32]) {
        if self.routes.get(id).is_some_and(|r| r.session == session) {
            self.routes.remove(id);
            if self.active.as_deref() == Some(id) {
                self.active = None;
            }
        }
    }
    fn cross(&mut self, state: &SharedState, edge: Edge, ratio: Option<f32>) {
        let s = state.lock().unwrap();
        let coords = |id: &str| {
            self.routes
                .get(id)
                .and_then(|r| s.peers.iter().find(|p| p.address == r.address))
                .map(|p| (p.grid_x, p.grid_y))
        };
        let (x, y) = self.active.as_deref().and_then(coords).unwrap_or((0, 0));
        let (dx, dy) = edge.delta();
        let dest = self
            .routes
            .keys()
            .find(|id| coords(id) == Some((x.saturating_add(dx), y.saturating_add(dy))))
            .cloned();
        drop(s);
        self.handoff(dest, edge, ratio);
    }
    fn toggle(&mut self, state: &SharedState) {
        if self.active.is_some() {
            self.handoff(None, Edge::Right, None);
            return;
        }
        let s = state.lock().unwrap();
        let target = self
            .routes
            .iter()
            .find(|(_, r)| Some(&r.address) == s.connected_to.as_ref())
            .or_else(|| self.routes.first_key_value())
            .map(|(id, r)| {
                (
                    id.clone(),
                    s.peers
                        .iter()
                        .find(|p| p.address == r.address)
                        .map(|p| Edge::from_str(&p.position))
                        .unwrap_or(Edge::Right),
                )
            });
        drop(s);
        if let Some((id, edge)) = target {
            self.handoff(Some(id), edge, None);
        }
    }
}

type Capture = (
    mpsc::Receiver<InputEvent>,
    watch::Sender<bool>,
    watch::Sender<bool>,
);

async fn next_input(capture: &mut Option<Capture>) -> Option<InputEvent> {
    match capture {
        Some((events, _, _)) => events.recv().await,
        None => std::future::pending().await,
    }
}

pub fn spawn(opts: &Opts, cfg: &config::Config, state: SharedState) -> Control {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mouse = opts.mouse_path.clone();
    let keyboard = opts.keyboard_path.clone();
    let mut edge = EdgeDetector::new(opts.screen_width.max(1), opts.screen_height.max(1))
        .with_settings(
            cfg.input.corner_deadzone_px,
            cfg.input.switch_delay_ms,
            cfg.input.cursor_locked,
            cfg.input.edge_velocity_threshold,
        );
    let mut hotkeys = HotkeyMatcher::from_config(&cfg.hotkeys);
    tokio::spawn(async move {
        let mut router = Router::default();
        let mut capture: Option<Capture> = None;
        loop {
            let previous = router.active.clone();
            tokio::select! {
                cmd = rx.recv() => match cmd {
                    None => break,
                    Some(Command::Register {
                        id,
                        address,
                        session,
                        writer,
                    }) => {
                        if router.routes.contains_key(&id) {
                            continue;
                        }
                        router.routes.insert(
                            id,
                            Route {
                                address,
                                session,
                                writer,
                            },
                        );
                        if capture.is_none() {
                            let mice = mouse
                                .clone()
                                .map(|p| vec![p])
                                .unwrap_or_else(manguesechee_input::find_all_mice);
                            let keys = keyboard
                                .clone()
                                .map(|p| vec![p])
                                .unwrap_or_else(manguesechee_input::find_all_keyboards);
                            capture = Some(crate::client::spawn_capture_workers(mice, keys));
                        }
                    }
                    Some(Command::Closed { id, session }) => router.close(&id, session),
                    Some(Command::Returned {
                        id,
                        session,
                        edge: exit,
                        ratio,
                    }) => {
                        if router.active.as_ref() == Some(&id)
                            && router.routes.get(&id).is_some_and(|r| r.session == session)
                        {
                            router.cross(&state, exit, ratio);
                            if router.active.is_none() {
                                edge.place_at_entry_ratio(&exit.opposite(), ratio);
                            }
                        }
                    }
                    Some(Command::Switch) => router.toggle(&state),
                },
                ev = next_input(&mut capture) => {
                    if let Some(ev) = ev {
                        let action = match &ev {
                            InputEvent::Key { key, pressed } => hotkeys.process_key(*key, *pressed),
                            _ => None,
                        };
                        match action {
                            Some(HotkeyAction::ToggleCursorLock) => {
                                let mut s = state.lock().unwrap();
                                s.cursor_locked = !s.cursor_locked;
                                if let Ok(mut cfg) = config::load() {
                                    cfg.input.cursor_locked = s.cursor_locked;
                                    let _ = config::save(&cfg);
                                }
                            }
                            Some(HotkeyAction::SwitchScreen) => router.toggle(&state),
                            Some(HotkeyAction::EmergencyEscape) => router.handoff(None, Edge::Right, None),
                            Some(HotkeyAction::DirectionalJump(direction)) => {
                                router.cross(&state, direction, None)
                            }
                            None if router.active.is_some() => router.forward(ev),
                            None => {
                                if let InputEvent::MouseMove { dx, dy } = ev {
                                    let s = state.lock().unwrap();
                                    edge.set_locked(s.cursor_locked);
                                    edge.set_switch_delay(Duration::from_millis(s.edge_delay_ms.into()));
                                    drop(s);
                                    if let Some(exit) = edge.update(dx, dy) {
                                        router.cross(&state, exit, Some(edge.current_ratio(exit)));
                                    }
                                }
                            }
                        }
                    } else {
                        router.handoff(None, Edge::Right, None);
                        capture = None;
                    }
                },
            }
            if previous != router.active {
                if let Some((_, mouse, keys)) = &capture {
                    let grabbed = router.active.is_some();
                    mouse.send_replace(grabbed);
                    keys.send_replace(grabbed);
                }
                hotkeys.reset_modifiers();
                if router.active.is_none() {
                    edge.arm_cooldown(Duration::from_millis(500));
                }
            }
            if router.routes.is_empty() {
                capture = None;
            }
            let mut s = state.lock().unwrap();
            s.is_forwarding = router.active.is_some();
            s.active_peer = router.active.clone();
            if let Some(r) = router.active.as_ref().and_then(|id| router.routes.get(id)) {
                s.connected_to = Some(r.address.clone());
            }
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::*;
    use manguesechee_core::ipc::PeerInfo;
    #[test]
    fn handoff_routes_next_key_to_c_and_disconnect_restores_local() {
        let mut r = Router::default();
        let s: SharedState = Default::default();
        let mut add = |name: &str, x: i32, session: [u8; 32]| {
            let (writer, rx) = mpsc::channel(8);
            let mut p = PeerInfo::new(name, name, true, true, "right");
            p.grid_x = x;
            s.lock().unwrap().peers.push(p);
            r.routes.insert(
                name.into(),
                Route {
                    address: name.into(),
                    session,
                    writer,
                },
            );
            rx
        };
        let mut b = add("B", 1, [1; 32]);
        let mut c = add("C", 2, [2; 32]);
        r.cross(&s, Edge::Right, None);
        r.cross(&s, Edge::Right, None);
        r.forward(InputEvent::Key {
            key: manguesechee_core::events::KeyCode::KEY_C,
            pressed: true,
        });
        assert!(matches!(b.try_recv(), Ok(Message::EdgeCrossed { .. })));
        assert!(matches!(b.try_recv(), Ok(Message::ReturnControl { .. })));
        assert!(b.try_recv().is_err());
        assert!(matches!(c.try_recv(), Ok(Message::EdgeCrossed { .. })));
        assert!(matches!(
            c.try_recv(),
            Ok(Message::InputEvent(InputEvent::Key { .. }))
        ));
        r.close("C", [2; 32]);
        assert!(r.active.is_none());
    }
}
