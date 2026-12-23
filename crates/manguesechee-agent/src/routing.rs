use crate::capture::{Group, Kind, Report};
use crate::{edge::EdgeDetector, ipc_server::SharedState, Opts};
use manguesechee_core::ipc::PeerInfo;
use manguesechee_core::{
    config,
    events::InputEvent,
    protocol::{Edge, Message},
};
use manguesechee_input::{HotkeyAction, HotkeyMatcher};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};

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
    /// Take local control back now.
    Release,
}
struct Route {
    address: String,
    session: [u8; 32],
    writer: mpsc::Sender<Message>,
}
struct Reader {
    kind: Kind,
    grabbed: u64,
}
/// A destination waiting for the exclusive grab to be confirmed.
struct Pending {
    id: String,
    edge: Edge,
    ratio: Option<f32>,
}

/// Single owner of input routing: the active destination, the grab epoch and
/// the physical key state. Every method leaves the three consistent.
struct Router {
    routes: BTreeMap<String, Route>,
    active: Option<String>,
    pending: Option<Pending>,
    readers: BTreeMap<u64, Reader>,
    grab: watch::Sender<u64>,
    epoch: u64,
    hotkeys: HotkeyMatcher,
    edge: EdgeDetector,
    /// Keys physically down, per device.
    down: BTreeSet<(u64, u16)>,
    /// A shortcut pressed while local, run once every key is up: grabbing
    /// earlier would hide the releases from the local desktop.
    armed: Option<HotkeyAction>,
}

impl Router {
    fn new(hotkeys: HotkeyMatcher, edge: EdgeDetector) -> Self {
        Self {
            routes: BTreeMap::new(),
            active: None,
            pending: None,
            readers: BTreeMap::new(),
            grab: watch::channel(0).0,
            epoch: 0,
            hotkeys,
            edge,
            down: BTreeSet::new(),
            armed: None,
        }
    }

    fn send(&mut self, id: &str, msg: Message) -> bool {
        if self
            .routes
            .get(id)
            .is_some_and(|r| r.writer.try_send(msg).is_ok())
        {
            return true;
        }
        // Dropping the sender closes the session. Its remote guard releases held input.
        self.remove(id);
        false
    }

    fn remove(&mut self, id: &str) {
        self.routes.remove(id);
        if self.pending.as_ref().is_some_and(|p| p.id == id) {
            self.pending = None;
        }
        if self.active.as_deref() == Some(id) {
            self.active = None;
        }
        self.settle();
    }

    /// Release the hardware whenever no destination needs it.
    fn settle(&mut self) {
        if self.active.is_none() && self.pending.is_none() && *self.grab.borrow() != 0 {
            self.grab.send_replace(0);
            self.edge.arm_cooldown(Duration::from_millis(500));
        }
    }

    fn holds_hardware(&self) -> bool {
        let epoch = *self.grab.borrow();
        epoch != 0
            && self.readers.values().any(|r| r.kind == Kind::Keyboard)
            && self.readers.values().all(|r| r.grabbed == epoch)
    }

    fn handoff(&mut self, destination: Option<String>, edge: Edge, ratio: Option<f32>) {
        self.pending = None;
        let was_remote = self.active.take().map(|previous| {
            self.send(&previous, Message::ReturnControl { edge, ratio });
        });
        if let Some(id) = destination.filter(|id| self.routes.contains_key(id)) {
            if was_remote.is_some() || self.holds_hardware() {
                self.activate(id, edge, ratio);
            } else if self.typing() {
                // Grabbing now would hide the release from the local desktop,
                // which would repeat the key forever.
                debug!("not switching to {id}: a key is held");
            } else if self.readers.values().any(|r| r.kind == Kind::Keyboard) {
                // The emergency shortcut needs a captured keyboard.
                self.pending = Some(Pending { id, edge, ratio });
                self.epoch += 1;
                self.grab.send_replace(self.epoch);
            } else {
                warn!("not switching to {id}: no readable keyboard");
            }
        }
        self.settle();
    }

    /// Whether anything but a modifier is down.
    fn typing(&self) -> bool {
        let modifiers = self.hotkeys.held_modifiers();
        self.down
            .iter()
            .any(|(_, code)| !modifiers.iter().any(|m| m.0 == *code))
    }

    fn activate(&mut self, id: String, edge: Edge, ratio: Option<f32>) {
        if !self.send(&id, Message::EdgeCrossed { edge, ratio }) {
            return;
        }
        self.active = Some(id.clone());
        let pressed_keys = self.hotkeys.held_modifiers();
        if !pressed_keys.is_empty() {
            self.send(
                &id,
                Message::InputEvent(InputEvent::KeySync { pressed_keys }),
            );
        }
    }

    fn forward(&mut self, event: InputEvent) {
        if let Some(id) = self.active.clone() {
            self.send(&id, Message::InputEvent(event));
        }
    }

    fn close(&mut self, id: &str, session: [u8; 32]) {
        if self.routes.get(id).is_some_and(|r| r.session == session) {
            self.remove(id);
        }
    }

    fn report(&mut self, report: Report, state: &SharedState) {
        match report {
            Report::Ready { device, kind, held } => {
                for key in held {
                    self.down.insert((device, key.0));
                    self.hotkeys.track(device, key, true);
                }
                self.readers.insert(device, Reader { kind, grabbed: 0 });
            }
            Report::Grabbed { device, epoch } => {
                if let Some(reader) = self.readers.get_mut(&device) {
                    reader.grabbed = epoch;
                }
                if self.holds_hardware() {
                    if let Some(p) = self.pending.take() {
                        self.activate(p.id, p.edge, p.ratio);
                        self.settle();
                    }
                }
            }
            Report::Lost { device, error } => {
                if self.readers.remove(&device).is_none() {
                    return;
                }
                warn!("input device lost: {error}");
                self.hotkeys.remove_device(device);
                self.down.retain(|(d, _)| *d != device);
                self.armed = None;
                if self.active.is_some() || self.pending.is_some() {
                    state.lock().unwrap().last_error =
                        Some(format!("Input device lost, control returned: {error}"));
                    self.handoff(None, Edge::Right, None);
                }
            }
        }
    }

    /// What lies beyond `edge`: a peer, this machine (`Some(None)`) or nothing.
    fn neighbour(&self, state: &SharedState, edge: Edge) -> Option<Option<String>> {
        let s = state.lock().unwrap();
        let coords = |id: &str| {
            self.routes
                .get(id)
                .and_then(|r| peer_of(&s.peers, id, &r.address))
                .map(|p| (p.grid_x, p.grid_y))
        };
        let (x, y) = self.active.as_deref().and_then(coords).unwrap_or((0, 0));
        let (dx, dy) = edge.delta();
        let cell = (x.saturating_add(dx), y.saturating_add(dy));
        if cell == (0, 0) {
            return Some(None);
        }
        let mut found = self.routes.keys().filter(|id| coords(id) == Some(cell));
        // Never guess between two machines.
        match (found.next(), found.next()) {
            (Some(id), None) => Some(Some(id.clone())),
            (Some(_), Some(_)) => {
                warn!("two peers share grid cell {cell:?}; not switching");
                None
            }
            _ => None,
        }
    }

    fn cross(&mut self, state: &SharedState, edge: Edge, ratio: Option<f32>) {
        let dest = self.neighbour(state, edge).flatten();
        self.handoff(dest, edge, ratio);
    }

    fn shortcut(&mut self, action: HotkeyAction, state: &SharedState) {
        match action {
            HotkeyAction::SwitchScreen => self.toggle(state),
            HotkeyAction::DirectionalJump(direction) => self.cross(state, direction, None),
            _ => {}
        }
    }

    fn toggle(&mut self, state: &SharedState) {
        if self.active.is_some() || self.pending.is_some() {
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
                    peer_of(&s.peers, id, &r.address)
                        .map(|p| Edge::from_str(&p.position))
                        .unwrap_or(Edge::Right),
                )
            });
        drop(s);
        if let Some((id, edge)) = target {
            self.handoff(Some(id), edge, None);
        }
    }

    fn command(&mut self, cmd: Command, state: &SharedState) {
        match cmd {
            Command::Register {
                id,
                address,
                session,
                writer,
            } => {
                self.routes.entry(id).or_insert(Route {
                    address,
                    session,
                    writer,
                });
            }
            Command::Closed { id, session } => self.close(&id, session),
            Command::Returned {
                id,
                session,
                edge,
                ratio,
            } => {
                if self.active.as_ref() == Some(&id)
                    && self.routes.get(&id).is_some_and(|r| r.session == session)
                {
                    self.cross(state, edge, ratio);
                    if self.active.is_none() {
                        self.edge.place_at_entry_ratio(&edge.opposite(), ratio);
                    }
                }
            }
            Command::Switch => self.toggle(state),
            Command::Release => self.handoff(None, Edge::Right, None),
        }
    }

    fn input(&mut self, device: u64, event: InputEvent, state: &SharedState) {
        if let InputEvent::Key { key, pressed } = &event {
            if *pressed {
                self.down.insert((device, key.0));
            } else {
                self.down.remove(&(device, key.0));
            }
        }
        self.dispatch(device, event, state);
        if self.down.is_empty() {
            if let Some(action) = self.armed.take() {
                self.shortcut(action, state);
            }
        }
    }

    fn dispatch(&mut self, device: u64, event: InputEvent, state: &SharedState) {
        let action = match &event {
            InputEvent::Key { key, pressed } => self.hotkeys.process(device, *key, *pressed),
            _ => None,
        };
        match action {
            Some(HotkeyAction::ToggleCursorLock) => {
                let locked = {
                    let mut s = state.lock().unwrap();
                    s.cursor_locked = !s.cursor_locked;
                    s.cursor_locked
                };
                // Disk access must not stall input routing.
                std::thread::spawn(move || {
                    if let Err(e) = config::update(|c| c.input.cursor_locked = locked) {
                        warn!("cannot save cursor lock: {e:#}");
                    }
                });
            }
            Some(HotkeyAction::EmergencyEscape) => {
                self.armed = None;
                // Also evict a remote controller of this machine.
                state.lock().unwrap().seat = None;
                self.handoff(None, Edge::Right, None);
            }
            // Nothing that way: the arrow belongs to the remote application.
            Some(HotkeyAction::DirectionalJump(direction))
                if self.active.is_some() && self.neighbour(state, direction).is_none() =>
            {
                self.forward(event)
            }
            Some(action) if self.active.is_none() && self.pending.is_none() => {
                self.armed = Some(action)
            }
            Some(action) => self.shortcut(action, state),
            None if self.active.is_some() => self.forward(event),
            None if self.pending.is_some() => {}
            None => {
                if let InputEvent::MouseMove { dx, dy } = event {
                    let s = state.lock().unwrap();
                    self.edge.set_locked(s.cursor_locked);
                    self.edge
                        .set_switch_delay(Duration::from_millis(s.edge_delay_ms.into()));
                    drop(s);
                    if let Some(exit) = self.edge.update(dx, dy) {
                        let ratio = self.edge.current_ratio(exit);
                        self.cross(state, exit, Some(ratio));
                        if self.active.is_none() && self.pending.is_none() {
                            self.edge.reject(exit);
                        }
                    }
                }
            }
        }
    }
}

/// Discovery moves a peer between its addresses while a session stays up, so
/// the identity decides and the address is only the fallback.
fn peer_of<'a>(peers: &'a [PeerInfo], id: &str, address: &str) -> Option<&'a PeerInfo> {
    let by_id = peers.iter().find(|p| p.id == id);
    by_id.or_else(|| peers.iter().find(|p| p.address == address))
}

async fn next_input(group: &mut Option<Group>) -> (Option<Report>, Option<(u64, InputEvent)>) {
    let Some(group) = group else {
        return std::future::pending().await;
    };
    // Reports first: a lost device or a confirmed grab outranks queued input.
    tokio::select! {
        biased;
        report = group.reports.recv() => (report, None),
        event = group.events.recv() => (None, event),
    }
}

pub fn spawn(opts: &Opts, cfg: &config::Config, state: SharedState) -> Control {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mouse = opts.mouse_path.clone();
    let keyboard = opts.keyboard_path.clone();
    let edge = EdgeDetector::new(opts.screen_width.max(1), opts.screen_height.max(1))
        .with_settings(
            cfg.input.corner_deadzone_px,
            cfg.input.switch_delay_ms,
            cfg.input.cursor_locked,
            cfg.input.edge_velocity_threshold,
        );
    let mut router = Router::new(HotkeyMatcher::from_config(&cfg.hotkeys), edge);
    tokio::spawn(async move {
        let mut group: Option<Group> = None;
        let mut rescan = tokio::time::interval(Duration::from_secs(2));
        rescan.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut published = None;
        loop {
            tokio::select! {
                biased;
                cmd = rx.recv() => match cmd {
                    None => break,
                    Some(cmd) => {
                        router.command(cmd, &state);
                        if group.is_none() && !router.routes.is_empty() {
                            let mut new = Group::new(
                                router.grab.subscribe(),
                                mouse.clone(),
                                keyboard.clone(),
                            );
                            new.scan();
                            group = Some(new);
                        }
                    }
                },
                _ = rescan.tick(), if group.is_some() => {
                    if let Some(group) = &mut group {
                        group.refresh();
                    }
                }
                input = next_input(&mut group) => match input {
                    (Some(report), _) => {
                        if matches!(report, Report::Lost { .. }) {
                            if let Some(group) = &mut group {
                                group.lost();
                            }
                        }
                        router.report(report, &state);
                    }
                    (None, Some((device, event))) => router.input(device, event, &state),
                    (None, None) => {}
                },
            }
            if router.routes.is_empty() && group.is_some() {
                // Dropping the group stops every reader and closes its device.
                group = None;
                for device in std::mem::take(&mut router.readers).into_keys() {
                    router.hotkeys.remove_device(device);
                }
                router.down.clear();
                router.armed = None;
            }
            if published != router.active {
                published = router.active.clone();
                let mut s = state.lock().unwrap();
                s.is_forwarding = published.is_some();
                s.active_peer = published.clone();
                if let Some(r) = published.as_ref().and_then(|id| router.routes.get(id)) {
                    s.connected_to = Some(r.address.clone());
                }
            }
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::*;
    use manguesechee_core::events::KeyCode;
    use manguesechee_core::ipc::PeerInfo;

    fn router() -> Router {
        Router::new(
            HotkeyMatcher::from_config(&Default::default()),
            EdgeDetector::new(1920, 1080),
        )
    }

    fn add(
        r: &mut Router,
        s: &SharedState,
        name: &str,
        x: i32,
        session: u8,
    ) -> mpsc::Receiver<Message> {
        let (writer, rx) = mpsc::channel(8);
        let mut p = PeerInfo::new(name, name, true, true, "right");
        p.grid_x = x;
        s.lock().unwrap().peers.push(p);
        r.command(
            Command::Register {
                id: name.into(),
                address: name.into(),
                session: [session; 32],
                writer,
            },
            s,
        );
        rx
    }

    fn ready(r: &mut Router, s: &SharedState, device: u64, kind: Kind) {
        r.report(
            Report::Ready {
                device,
                kind,
                held: Vec::new(),
            },
            s,
        );
    }

    fn confirm(r: &mut Router, s: &SharedState, device: u64) {
        let epoch = *r.grab.borrow();
        r.report(Report::Grabbed { device, epoch }, s);
    }

    fn key(r: &mut Router, s: &SharedState, key: KeyCode, pressed: bool) {
        r.input(1, InputEvent::Key { key, pressed }, s);
    }

    #[test]
    fn nothing_is_routed_until_every_device_is_grabbed() {
        let mut r = router();
        let s: SharedState = Default::default();
        let mut b = add(&mut r, &s, "B", 1, 1);
        ready(&mut r, &s, 1, Kind::Keyboard);
        ready(&mut r, &s, 2, Kind::Mouse);
        r.cross(&s, Edge::Right, None);
        confirm(&mut r, &s, 2);
        key(&mut r, &s, KeyCode::KEY_TAB, true);
        assert!(r.active.is_none() && b.try_recv().is_err());
        confirm(&mut r, &s, 1);
        assert_eq!(r.active.as_deref(), Some("B"));
        assert!(matches!(b.try_recv(), Ok(Message::EdgeCrossed { .. })));
    }

    #[test]
    fn a_peer_whose_address_changed_is_still_reachable() {
        let mut r = router();
        let s: SharedState = Default::default();
        let _b = add(&mut r, &s, "B", 1, 1);
        let mut state = s.lock().unwrap();
        state.peers[0].id = "B".into();
        state.peers[0].address = "[::1]:1".into();
        drop(state);
        ready(&mut r, &s, 1, Kind::Keyboard);
        r.cross(&s, Edge::Right, None);
        assert!(r.pending.is_some());
    }

    #[test]
    fn a_local_shortcut_waits_for_every_key_to_be_released() {
        let mut r = router();
        let s: SharedState = Default::default();
        let _b = add(&mut r, &s, "B", 1, 1);
        ready(&mut r, &s, 1, Kind::Keyboard);
        let keys = [
            KeyCode::KEY_LEFTCTRL,
            KeyCode::KEY_LEFTALT,
            KeyCode::KEY_TAB,
        ];
        for k in keys {
            key(&mut r, &s, k, true);
        }
        key(&mut r, &s, keys[2], false);
        key(&mut r, &s, keys[1], false);
        assert_eq!(*r.grab.borrow(), 0, "grabbed with Ctrl still down");
        key(&mut r, &s, keys[0], false);
        assert!(r.pending.is_some() && *r.grab.borrow() != 0);
    }

    #[test]
    fn an_arrow_with_no_neighbour_goes_to_the_remote() {
        let mut r = router();
        let s: SharedState = Default::default();
        let mut b = add(&mut r, &s, "B", 1, 1);
        ready(&mut r, &s, 1, Kind::Keyboard);
        r.cross(&s, Edge::Right, None);
        confirm(&mut r, &s, 1);
        key(&mut r, &s, KeyCode::KEY_LEFTCTRL, true);
        key(&mut r, &s, KeyCode::KEY_LEFTALT, true);
        while b.try_recv().is_ok() {}
        key(&mut r, &s, KeyCode::KEY_UP, true);
        assert_eq!(r.active.as_deref(), Some("B"));
        assert!(matches!(b.try_recv(), Ok(Message::InputEvent(_))));
    }

    #[test]
    fn a_held_letter_keeps_control_local() {
        let mut r = router();
        let s: SharedState = Default::default();
        let _b = add(&mut r, &s, "B", 1, 1);
        ready(&mut r, &s, 1, Kind::Keyboard);
        key(&mut r, &s, KeyCode::KEY_V, true);
        r.cross(&s, Edge::Right, None);
        assert!(r.pending.is_none() && *r.grab.borrow() == 0);
        key(&mut r, &s, KeyCode::KEY_V, false);
        r.cross(&s, Edge::Right, None);
        assert!(r.pending.is_some());
    }

    #[test]
    fn a_failed_or_partial_grab_stays_local() {
        let mut r = router();
        let s: SharedState = Default::default();
        let mut b = add(&mut r, &s, "B", 1, 1);
        ready(&mut r, &s, 1, Kind::Keyboard);
        ready(&mut r, &s, 2, Kind::Mouse);
        r.cross(&s, Edge::Right, None);
        confirm(&mut r, &s, 2);
        r.report(
            Report::Lost {
                device: 1,
                error: "busy".into(),
            },
            &s,
        );
        assert!(r.active.is_none() && r.pending.is_none() && *r.grab.borrow() == 0);
        assert!(b.try_recv().is_err());
        // Without any keyboard no destination can be activated.
        r.cross(&s, Edge::Right, None);
        assert!(r.pending.is_none() && *r.grab.borrow() == 0);
    }

    #[test]
    fn losing_a_device_while_remote_returns_control() {
        let mut r = router();
        let s: SharedState = Default::default();
        let mut b = add(&mut r, &s, "B", 1, 1);
        ready(&mut r, &s, 1, Kind::Keyboard);
        ready(&mut r, &s, 2, Kind::Mouse);
        r.cross(&s, Edge::Right, None);
        confirm(&mut r, &s, 1);
        confirm(&mut r, &s, 2);
        key(&mut r, &s, KeyCode::KEY_LEFTCTRL, true);
        r.report(
            Report::Lost {
                device: 1,
                error: "unplugged".into(),
            },
            &s,
        );
        assert!(r.active.is_none() && *r.grab.borrow() == 0);
        assert!(!r.hotkeys.ctrl_held());
        let sent: Vec<_> = std::iter::from_fn(|| b.try_recv().ok()).collect();
        assert!(matches!(sent.last(), Some(Message::ReturnControl { .. })));
    }

    #[test]
    fn held_modifiers_survive_a_switch_and_reach_the_new_peer() {
        let mut r = router();
        let s: SharedState = Default::default();
        let mut b = add(&mut r, &s, "B", 1, 1);
        ready(&mut r, &s, 1, Kind::Keyboard);
        key(&mut r, &s, KeyCode::KEY_LEFTCTRL, true);
        key(&mut r, &s, KeyCode::KEY_LEFTALT, true);
        // Crossing the edge mid-drag keeps the modifiers; shortcuts wait instead.
        r.cross(&s, Edge::Right, None);
        confirm(&mut r, &s, 1);
        assert!(matches!(b.try_recv(), Ok(Message::EdgeCrossed { .. })));
        assert!(matches!(
            b.try_recv(),
            Ok(Message::InputEvent(InputEvent::KeySync { pressed_keys })) if pressed_keys.len() == 2
        ));
        key(&mut r, &s, KeyCode::KEY_ESC, true);
        assert!(r.active.is_none() && *r.grab.borrow() == 0);
    }

    #[test]
    fn handoff_routes_next_key_to_c_and_disconnect_restores_local() {
        let mut r = router();
        let s: SharedState = Default::default();
        let mut b = add(&mut r, &s, "B", 1, 1);
        let mut c = add(&mut r, &s, "C", 2, 2);
        ready(&mut r, &s, 1, Kind::Keyboard);
        r.cross(&s, Edge::Right, None);
        confirm(&mut r, &s, 1);
        r.cross(&s, Edge::Right, None);
        key(&mut r, &s, KeyCode(46), true);
        assert!(matches!(b.try_recv(), Ok(Message::EdgeCrossed { .. })));
        assert!(matches!(b.try_recv(), Ok(Message::ReturnControl { .. })));
        assert!(b.try_recv().is_err());
        assert!(matches!(c.try_recv(), Ok(Message::EdgeCrossed { .. })));
        assert!(matches!(
            c.try_recv(),
            Ok(Message::InputEvent(InputEvent::Key { .. }))
        ));
        r.close("C", [2; 32]);
        assert!(r.active.is_none() && *r.grab.borrow() == 0);
    }

    #[test]
    fn a_saturated_route_releases_the_hardware() {
        let mut r = router();
        let s: SharedState = Default::default();
        let _b = add(&mut r, &s, "B", 1, 1);
        ready(&mut r, &s, 1, Kind::Keyboard);
        r.cross(&s, Edge::Right, None);
        confirm(&mut r, &s, 1);
        for _ in 0..16 {
            r.forward(InputEvent::MouseMove { dx: 1, dy: 0 });
        }
        assert!(r.routes.is_empty() && r.active.is_none() && *r.grab.borrow() == 0);
    }

    #[test]
    fn shared_cells_are_never_guessed() {
        let mut r = router();
        let s: SharedState = Default::default();
        let _b = add(&mut r, &s, "B", 1, 1);
        let _c = add(&mut r, &s, "C", 1, 2);
        ready(&mut r, &s, 1, Kind::Keyboard);
        r.cross(&s, Edge::Right, None);
        assert!(r.pending.is_none() && r.active.is_none());
    }
}
