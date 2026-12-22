//! Physical device readers: one task per device, supervised by the router.
//!
//! The router owns the grab epoch (0 = released). Every reader confirms each
//! non-zero epoch once its exclusive grab holds, and reports its own loss.

use manguesechee_core::events::{InputEvent, KeyCode};
use manguesechee_input::{KeyboardCapture, MouseCapture};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::time::SystemTime;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::warn;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Mouse,
    Keyboard,
}

#[derive(Debug)]
pub enum Report {
    Ready {
        device: u64,
        kind: Kind,
        held: Vec<KeyCode>,
    },
    Grabbed {
        device: u64,
        epoch: u64,
    },
    /// The reader stopped and closed its descriptor.
    Lost {
        device: u64,
        error: String,
    },
}

pub trait Device: Send + 'static {
    fn next_event(&mut self) -> impl Future<Output = anyhow::Result<InputEvent>> + Send;
    /// An error means the device must be closed to guarantee its release.
    fn set_grab(&mut self, grab: bool) -> anyhow::Result<()>;
    fn held(&self) -> Vec<KeyCode> {
        Vec::new()
    }
}

impl Device for MouseCapture {
    fn next_event(&mut self) -> impl Future<Output = anyhow::Result<InputEvent>> + Send {
        MouseCapture::next_event(self)
    }
    fn set_grab(&mut self, grab: bool) -> anyhow::Result<()> {
        if grab {
            self.grab()
        } else {
            self.ungrab()
        }
    }
}

impl Device for KeyboardCapture {
    fn next_event(&mut self) -> impl Future<Output = anyhow::Result<InputEvent>> + Send {
        KeyboardCapture::next_event(self)
    }
    fn set_grab(&mut self, grab: bool) -> anyhow::Result<()> {
        if grab {
            self.grab()
        } else {
            self.ungrab()
        }
    }
    fn held(&self) -> Vec<KeyCode> {
        KeyboardCapture::held(self)
    }
}

#[derive(Clone)]
pub struct Links {
    pub events: mpsc::Sender<(u64, InputEvent)>,
    pub reports: mpsc::UnboundedSender<Report>,
    pub grab: watch::Receiver<u64>,
}

fn apply_grab<D: Device>(
    id: u64,
    device: &mut D,
    grab: &mut watch::Receiver<u64>,
    reports: &mpsc::UnboundedSender<Report>,
) -> anyhow::Result<()> {
    let epoch = *grab.borrow_and_update();
    device.set_grab(epoch > 0)?;
    if epoch > 0 {
        let _ = reports.send(Report::Grabbed { device: id, epoch });
    }
    Ok(())
}

async fn read<D: Device>(id: u64, device: &mut D, links: &mut Links) -> anyhow::Result<()> {
    // Apply whatever ownership is current when the reader starts.
    let Links {
        events,
        reports,
        grab,
    } = links;
    grab.mark_changed();
    loop {
        let event = tokio::select! {
            biased;
            changed = grab.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
                apply_grab(id, device, grab, reports)?;
                continue;
            }
            event = device.next_event() => event?,
        };
        // A full event queue must never delay a grab change.
        loop {
            tokio::select! {
                biased;
                changed = grab.changed() => {
                    if changed.is_err() {
                        return Ok(());
                    }
                    apply_grab(id, device, grab, reports)?;
                }
                permit = events.reserve() => {
                    let Ok(permit) = permit else { return Ok(()) };
                    permit.send((id, event));
                    break;
                }
            }
        }
    }
}

pub fn spawn_reader<D: Device>(
    id: u64,
    kind: Kind,
    mut device: D,
    mut links: Links,
) -> JoinHandle<()> {
    let _ = links.reports.send(Report::Ready {
        device: id,
        kind,
        held: device.held(),
    });
    tokio::spawn(async move {
        let error = match read(id, &mut device, &mut links).await {
            Ok(()) => "capture stopped".to_string(),
            Err(e) => format!("{e:#}"),
        };
        // Close the descriptor before announcing the loss.
        drop(device);
        let _ = links.reports.send(Report::Lost { device: id, error });
    })
}

/// The device readers that exist while at least one peer can be controlled.
pub struct Group {
    pub events: mpsc::Receiver<(u64, InputEvent)>,
    pub reports: mpsc::UnboundedReceiver<Report>,
    links: Links,
    mice: Option<PathBuf>,
    keyboards: Option<PathBuf>,
    running: HashMap<(Kind, PathBuf), JoinHandle<()>>,
    next_id: u64,
    seen: Option<SystemTime>,
    /// Scans left to run: new nodes get their permissions slightly later.
    retries: u8,
}

impl Group {
    pub fn new(
        grab: watch::Receiver<u64>,
        mice: Option<PathBuf>,
        keyboards: Option<PathBuf>,
    ) -> Self {
        let (events_tx, events) = mpsc::channel(512);
        let (reports_tx, reports) = mpsc::unbounded_channel();
        Self {
            events,
            reports,
            links: Links {
                events: events_tx,
                reports: reports_tx,
                grab,
            },
            mice,
            keyboards,
            running: HashMap::new(),
            next_id: 0,
            seen: None,
            retries: 0,
        }
    }

    /// Rescan when devices changed or a kind has no working reader.
    pub fn refresh(&mut self) {
        let changed = std::fs::metadata("/dev/input")
            .and_then(|m| m.modified())
            .ok();
        if changed != self.seen {
            self.seen = changed;
            self.retries = 5;
        }
        let missing = [Kind::Mouse, Kind::Keyboard].iter().any(|kind| {
            !self
                .running
                .iter()
                .any(|((k, _), task)| k == kind && !task.is_finished())
        });
        if self.retries == 0 && !missing {
            return;
        }
        self.retries = self.retries.saturating_sub(1);
        self.scan();
    }

    /// Note a lost reader so that its replacement is looked for.
    pub fn lost(&mut self) {
        self.retries = 5;
    }

    pub fn scan(&mut self) {
        self.running.retain(|_, task| !task.is_finished());
        let mice = self
            .mice
            .clone()
            .map(|p| vec![p])
            .unwrap_or_else(manguesechee_input::find_all_mice);
        let keyboards = self
            .keyboards
            .clone()
            .map(|p| vec![p])
            .unwrap_or_else(manguesechee_input::find_all_keyboards);
        let paths = mice
            .into_iter()
            .map(|p| (Kind::Mouse, p))
            .chain(keyboards.into_iter().map(|p| (Kind::Keyboard, p)));
        for (kind, path) in paths {
            let key = (kind, path);
            if self.running.contains_key(&key) {
                continue;
            }
            self.next_id += 1;
            let (id, links) = (self.next_id, self.links.clone());
            let task = match kind {
                Kind::Mouse => MouseCapture::open(&key.1).map(|d| spawn_reader(id, kind, d, links)),
                Kind::Keyboard => {
                    KeyboardCapture::open(&key.1).map(|d| spawn_reader(id, kind, d, links))
                }
            };
            match task {
                Ok(task) => {
                    self.running.insert(key, task);
                }
                Err(e) => warn!("{kind:?} {}: {e:#}", key.1.display()),
            }
        }
    }
}

/// Dropping a `JoinHandle` detaches its task: without this an idle reader keeps
/// its device open and later grabs it against the next group's reader.
impl Drop for Group {
    fn drop(&mut self) {
        self.running.values().for_each(JoinHandle::abort);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        input: mpsc::Receiver<InputEvent>,
        refuse: bool,
    }

    impl Device for Fake {
        async fn next_event(&mut self) -> anyhow::Result<InputEvent> {
            self.input
                .recv()
                .await
                .ok_or_else(|| anyhow::anyhow!("unplugged"))
        }
        fn set_grab(&mut self, grab: bool) -> anyhow::Result<()> {
            anyhow::ensure!(!(grab && self.refuse), "busy");
            Ok(())
        }
    }

    type Ends = (
        Links,
        watch::Sender<u64>,
        mpsc::UnboundedReceiver<Report>,
        mpsc::Receiver<(u64, InputEvent)>,
    );

    fn links() -> Ends {
        let (events, events_rx) = mpsc::channel(1);
        let (reports, reports_rx) = mpsc::unbounded_channel();
        let (grab_tx, grab) = watch::channel(0);
        let links = Links {
            events,
            reports,
            grab,
        };
        (links, grab_tx, reports_rx, events_rx)
    }

    #[tokio::test]
    async fn a_saturated_queue_does_not_delay_grab_changes_or_loss() {
        let (links, grab, mut reports, _events) = links();
        let (input, rx) = mpsc::channel(8);
        let fake = Fake {
            input: rx,
            refuse: false,
        };
        spawn_reader(7, Kind::Keyboard, fake, links);
        assert!(matches!(reports.recv().await, Some(Report::Ready { .. })));
        // The second event blocks on the full queue, which nobody drains.
        for _ in 0..2 {
            input
                .send(InputEvent::MouseMove { dx: 1, dy: 0 })
                .await
                .unwrap();
        }
        tokio::task::yield_now().await;
        grab.send_replace(3);
        assert!(matches!(
            reports.recv().await,
            Some(Report::Grabbed {
                device: 7,
                epoch: 3
            })
        ));
    }

    #[tokio::test]
    async fn dropping_the_group_closes_idle_devices() {
        let (links, _grab, _reports, _events) = links();
        let (input, rx) = mpsc::channel(1);
        let fake = Fake {
            input: rx,
            refuse: false,
        };
        let mut group = Group::new(links.grab.clone(), None, None);
        let task = spawn_reader(1, Kind::Mouse, fake, links);
        group.running.insert((Kind::Mouse, PathBuf::new()), task);
        drop(group);
        input.closed().await;
    }

    #[tokio::test]
    async fn refused_grab_and_unplug_end_the_reader() {
        let (links, grab, mut reports, _events) = links();
        let (_input, rx) = mpsc::channel(1);
        let fake = Fake {
            input: rx,
            refuse: true,
        };
        let task = spawn_reader(1, Kind::Mouse, fake, links.clone());
        let (unplug, rx) = mpsc::channel(1);
        let fake = Fake {
            input: rx,
            refuse: false,
        };
        spawn_reader(2, Kind::Keyboard, fake, links);
        drop(unplug);
        grab.send_replace(1);
        task.await.unwrap();
        let mut lost = Vec::new();
        while lost.len() < 2 {
            if let Some(Report::Lost { device, .. }) = reports.recv().await {
                lost.push(device);
            }
        }
        lost.sort_unstable();
        assert_eq!(lost, [1, 2]);
    }
}
