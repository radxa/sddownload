use anyhow::{Context, Result};
use sdeasyboot::usb::{self, DeviceInfo, HotplugEvent, Port};
use std::{
    collections::HashMap,
    sync::{mpsc, Arc},
    thread,
};

pub(super) struct Arrival {
    pub info: DeviceInfo,
    pub adb: bool,
    pub handoff: mpsc::Receiver<DeviceInfo>,
}

enum Event {
    Usb(HotplugEvent),
    Finished(Port, bool),
    MonitorFailed(anyhow::Error),
}

#[derive(Default)]
struct Slot {
    connection: Option<(u8, u8)>,
    active: bool,
    handoff: Option<mpsc::Sender<DeviceInfo>>,
}

impl Slot {
    fn arrived(&mut self, connection: (u8, u8)) -> bool {
        self.connection = Some(connection);
        if self.active {
            return false;
        }
        self.active = true;
        true
    }

    fn left(&mut self, connection: (u8, u8)) {
        if self.connection == Some(connection) {
            self.connection = None;
        }
    }

    fn removable(&self) -> bool {
        !self.active && self.connection.is_none()
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Completion {
    succeeded: usize,
    failed: usize,
}

impl Completion {
    fn record<'a>(
        &mut self,
        succeeded: bool,
        mut slots: impl Iterator<Item = &'a Slot>,
    ) -> Option<Self> {
        if succeeded {
            self.succeeded += 1;
        } else {
            self.failed += 1;
        }
        if slots.any(|slot| slot.active) {
            return None;
        }
        Some(std::mem::take(self))
    }
}

pub(super) fn run(
    include_adb: bool,
    operation: Arc<impl Fn(Arrival) -> Result<()> + Send + Sync + 'static>,
) -> Result<()> {
    let (sender, events) = mpsc::channel();
    let monitor = sender.clone();
    thread::Builder::new()
        .name("usb-hotplug".into())
        .spawn(move || {
            let usb_events = monitor.clone();
            if let Err(error) = usb::monitor_downloads(include_adb, move |event| {
                let _ = usb_events.send(Event::Usb(event));
            }) {
                let _ = monitor.send(Event::MonitorFailed(error));
            }
        })
        .context("start USB hotplug monitor")?;

    let mut ports = HashMap::<Port, Slot>::new();
    let mut connections = HashMap::new();
    let mut completion = Completion::default();
    sdeasyboot::statusln!("Waiting for SemiDrive USB devices");
    loop {
        match events.recv().context("receive USB hotplug event")? {
            Event::Usb(HotplugEvent::Arrived { info, adb }) => {
                let port = match info.port() {
                    Ok(port) => port,
                    Err(error) => {
                        sdeasyboot::statusln!("USB {:03}:{:03}: {error:#}", info.bus(), info.address());
                        continue;
                    }
                };
                let connection = (info.bus(), info.address());
                connections.insert(connection, port.clone());
                let slot = ports.entry(port.clone()).or_default();
                if slot.connection == Some(connection) {
                    continue;
                }
                if !slot.arrived(connection) {
                    if let Some(handoff) = slot.handoff.as_ref().filter(|_| !adb) {
                        let _ = handoff.send(info);
                    }
                    continue;
                }
                let (handoff, next) = mpsc::channel();
                slot.handoff = Some(handoff);
                let worker_port = port.clone();
                let done = sender.clone();
                let operation = Arc::clone(&operation);
                if let Err(error) = thread::Builder::new()
                    .name(format!("usb-{port}"))
                    .spawn(move || {
                        sdeasyboot::statusln!("[USB {worker_port}] Starting download");
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            operation(Arrival { info, adb, handoff: next })
                        }));
                        let succeeded = matches!(&result, Ok(Ok(())));
                        match result {
                            Ok(Ok(())) => sdeasyboot::statusln!("[USB {worker_port}] Download successfully"),
                            Ok(Err(error)) => sdeasyboot::statusln!("[USB {worker_port}] {error:#}"),
                            Err(_) => sdeasyboot::statusln!("[USB {worker_port}] Worker panicked"),
                        }
                        let _ = done.send(Event::Finished(worker_port, succeeded));
                    })
                {
                    sdeasyboot::statusln!("[USB {port}] Could not start worker: {error}");
                    sender.send(Event::Finished(port, false))?;
                }
            }
            Event::Usb(HotplugEvent::Left { bus, address }) => {
                let connection = (bus, address);
                if let Some(port) = connections.remove(&connection) {
                    if let Some(slot) = ports.get_mut(&port) {
                        slot.left(connection);
                        if slot.removable() {
                            ports.remove(&port);
                        }
                    }
                }
            }
            Event::Finished(port, succeeded) => {
                let slot = ports.get_mut(&port).expect("worker port");
                slot.active = false;
                slot.handoff = None;
                if slot.removable() {
                    ports.remove(&port);
                }
                if let Some(completed) = completion.record(succeeded, ports.values()) {
                    sdeasyboot::statusln!(
                        "All current device jobs completed ({} succeeded, {} failed)",
                        completed.succeeded,
                        completed.failed
                    );
                }
            }
            Event::MonitorFailed(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Completion, Slot};

    #[test]
    fn reports_when_all_jobs_finish_even_if_completed_boards_stay_connected() {
        let mut slots = [Slot::default(), Slot::default(), Slot::default()];
        assert!(slots[0].arrived((1, 2)));
        assert!(slots[1].arrived((1, 3)));
        let mut completion = Completion::default();

        slots[0].active = false;
        assert_eq!(completion.record(true, slots.iter()), None);
        slots[1].left((1, 3));
        assert!(!slots[1].arrived((1, 4)));
        slots[1].active = false;
        assert_eq!(
            completion.record(false, slots.iter()),
            Some(Completion { succeeded: 1, failed: 1 })
        );

        assert!(slots[2].arrived((1, 5)));
        slots[2].active = false;
        assert_eq!(
            completion.record(true, slots.iter()),
            Some(Completion { succeeded: 1, failed: 0 })
        );
    }

    #[test]
    fn two_ports_keep_independent_workers_during_rom_handoff() {
        let mut first = Slot::default();
        let mut second = Slot::default();
        assert!(first.arrived((1, 2)));
        assert!(second.arrived((1, 3)));

        first.left((1, 2));
        assert!(!first.removable());
        assert!(!first.arrived((1, 4)));
        first.left((1, 2));
        assert_eq!(first.connection, Some((1, 4)));
        assert_eq!(second.connection, Some((1, 3)));

        first.active = false;
        assert!(!first.removable());
        first.left((1, 4));
        assert!(first.removable());
        assert!(first.arrived((1, 5)));
        assert!(second.active);
    }
}
