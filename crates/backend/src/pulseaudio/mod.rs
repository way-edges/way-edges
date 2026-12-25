pub mod change;
mod pa;

use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicI32, Ordering},
        OnceLock,
    },
};

use calloop::channel::Sender;
use tokio::sync::mpsc;

pub use pa::PulseAudioDevice;
pub use pa::VInfo;

#[derive(Default)]
struct VInfoMap(HashMap<String, VInfo>);
impl VInfoMap {
    fn get_by_name(&self, n: &str) -> Option<VInfo> {
        self.0.get(n).copied()
    }
    fn set_by_name(&mut self, n: String, v: VInfo) {
        self.0.insert(n, v);
    }
}

type CallbackID = i32;

pub(super) enum ResolvedDevice {
    Sink(String),
    Source(String),
}

pub(super) enum PaCommand {
    Register {
        id: CallbackID,
        cb: Sender<VInfo>,
        device: PulseAudioDevice,
    },
    Unregister {
        id: CallbackID,
    },
    SetVol {
        device: PulseAudioDevice,
        vol: f64,
    },
    SetMute {
        device: PulseAudioDevice,
        mute: bool,
    },
}

pub(super) struct PA {
    cbs: HashMap<CallbackID, (PulseAudioDevice, Sender<VInfo>)>,
    device_map: HashMap<PulseAudioDevice, HashSet<CallbackID>>,

    sink_vinfo_map: VInfoMap,
    source_vinfo_map: VInfoMap,
    default_sink: Option<String>,
    default_source: Option<String>,
}

impl PA {
    pub(super) fn new() -> Self {
        PA {
            cbs: HashMap::new(),
            device_map: HashMap::new(),

            sink_vinfo_map: VInfoMap::default(),
            source_vinfo_map: VInfoMap::default(),
            default_sink: None,
            default_source: None,
        }
    }

    pub(super) fn set_default_sink(&mut self, name: String) {
        self.default_sink.replace(name);
    }

    pub(super) fn set_default_source(&mut self, name: String) {
        self.default_source.replace(name);
    }

    pub(super) fn resolve_device(&self, device: PulseAudioDevice) -> Option<ResolvedDevice> {
        match device {
            PulseAudioDevice::DefaultSink => self.default_sink.clone().map(ResolvedDevice::Sink),
            PulseAudioDevice::DefaultSource => {
                self.default_source.clone().map(ResolvedDevice::Source)
            }
            PulseAudioDevice::NamedSink(name) => Some(ResolvedDevice::Sink(name)),
            PulseAudioDevice::NamedSource(name) => Some(ResolvedDevice::Source(name)),
        }
    }

    fn call_device(&mut self, device: &PulseAudioDevice, vinfo: VInfo) {
        let mut stale_ids = Vec::new();
        if let Some(ids) = self.device_map.get(device) {
            for &id in ids {
                if let Some((_, cb)) = self.cbs.get(&id) {
                    if cb.send(vinfo).is_err() {
                        stale_ids.push(id);
                    }
                } else {
                    stale_ids.push(id);
                }
            }
        }
        for id in stale_ids {
            self.remove_cb(id);
        }
    }

    pub(super) fn call(&mut self, device: PulseAudioDevice, vinfo: VInfo) {
        match &device {
            PulseAudioDevice::NamedSink(name) => {
                if self.default_sink.as_ref().is_some_and(|dt| dt == name) {
                    self.call_device(&PulseAudioDevice::DefaultSink, vinfo);
                }
                self.sink_vinfo_map.set_by_name(name.clone(), vinfo);
            }
            PulseAudioDevice::NamedSource(name) => {
                if self.default_source.as_ref().is_some_and(|dt| dt == name) {
                    self.call_device(&PulseAudioDevice::DefaultSource, vinfo);
                }
                self.source_vinfo_map.set_by_name(name.clone(), vinfo);
            }
            _ => unreachable!(),
        }
        self.call_device(&device, vinfo);
    }

    pub(super) fn add_cb(&mut self, key: CallbackID, cb: Sender<VInfo>, device: PulseAudioDevice) {
        let cached = match &device {
            PulseAudioDevice::DefaultSink => self
                .default_sink
                .as_ref()
                .and_then(|name| self.sink_vinfo_map.get_by_name(name)),
            PulseAudioDevice::DefaultSource => self
                .default_source
                .as_ref()
                .and_then(|name| self.source_vinfo_map.get_by_name(name)),
            PulseAudioDevice::NamedSink(name) => self.sink_vinfo_map.get_by_name(name),
            PulseAudioDevice::NamedSource(name) => self.source_vinfo_map.get_by_name(name),
        };

        if let Some(vinfo) = cached {
            if cb.send(vinfo).is_err() {
                return;
            }
        }

        self.cbs.insert(key, (device.clone(), cb));
        self.device_map.entry(device).or_default().insert(key);
    }

    pub(super) fn remove_cb(&mut self, key: CallbackID) {
        if let Some((device, _)) = self.cbs.remove(&key) {
            if let Some(ids) = self.device_map.get_mut(&device) {
                ids.remove(&key);
                if ids.is_empty() {
                    self.device_map.remove(&device);
                }
            }
        }
    }
}

static NEXT_CALLBACK_ID: AtomicI32 = AtomicI32::new(0);
static PA_TX: OnceLock<mpsc::UnboundedSender<PaCommand>> = OnceLock::new();

fn pa_sender() -> &'static mpsc::UnboundedSender<PaCommand> {
    PA_TX.get_or_init(|| {
        let (tx, rx) = mpsc::unbounded_channel();
        pa::init_pulseaudio_subscriber(rx);
        tx
    })
}

pub(super) fn send_command_if_inited(cmd: PaCommand) {
    if let Some(tx) = PA_TX.get() {
        let _ = tx.send(cmd);
    }
}

pub fn try_init_pulseaudio() -> Result<(), String> {
    let tx = pa_sender();
    if tx.is_closed() {
        return Err("PulseAudio backend is not running".to_string());
    }
    Ok(())
}

pub fn register_callback(cb: Sender<VInfo>, device: PulseAudioDevice) -> Result<i32, String> {
    let tx = pa_sender();
    let id = NEXT_CALLBACK_ID.fetch_add(1, Ordering::Relaxed);
    tx.send(PaCommand::Register { id, cb, device })
        .map_err(|_| "PulseAudio backend is not running".to_string())?;
    Ok(id)
}

pub fn unregister_callback(key: i32) {
    send_command_if_inited(PaCommand::Unregister { id: key });
}

#[cfg(test)]
mod tests {
    use super::*;
    use calloop::channel;

    #[test]
    fn remove_cb_cleans_device_map_and_subsequent_events_do_not_panic() {
        let mut pa = PA::new();
        pa.set_default_sink("sink0".to_string());

        let (tx1, rx1) = channel::channel();
        let (tx2, rx2) = channel::channel();
        pa.add_cb(0, tx1, PulseAudioDevice::DefaultSink);
        pa.add_cb(1, tx2, PulseAudioDevice::DefaultSink);

        pa.remove_cb(0);
        assert!(!pa.cbs.contains_key(&0));
        assert_eq!(
            pa.device_map
                .get(&PulseAudioDevice::DefaultSink)
                .unwrap()
                .len(),
            1
        );

        let info = VInfo {
            vol: 0.5,
            is_muted: false,
        };
        pa.call(PulseAudioDevice::NamedSink("sink0".to_string()), info);

        assert!(rx1.try_recv().is_err());
        assert_eq!(rx2.try_recv().unwrap(), info);

        pa.remove_cb(1);
        assert!(!pa.device_map.contains_key(&PulseAudioDevice::DefaultSink));

        // Dispatching with no listeners left must not panic.
        pa.call(
            PulseAudioDevice::NamedSink("sink0".to_string()),
            VInfo {
                vol: 0.8,
                is_muted: true,
            },
        );
    }

    #[test]
    fn call_device_prunes_closed_channels_without_panicking() {
        let mut pa = PA::new();
        pa.set_default_sink("sink0".to_string());

        let (tx_dropped, rx_dropped) = channel::channel();
        let (tx_alive, rx_alive) = channel::channel();
        pa.add_cb(0, tx_dropped, PulseAudioDevice::DefaultSink);
        pa.add_cb(1, tx_alive, PulseAudioDevice::DefaultSink);
        drop(rx_dropped);

        let info = VInfo {
            vol: 0.4,
            is_muted: true,
        };
        pa.call(PulseAudioDevice::NamedSink("sink0".to_string()), info);

        assert!(!pa.cbs.contains_key(&0));
        assert_eq!(pa.cbs.len(), 1);
        assert_eq!(rx_alive.try_recv().unwrap(), info);
    }

    #[test]
    fn add_cb_sends_cached_vinfo_and_skips_dropped_receiver() {
        let mut pa = PA::new();
        pa.set_default_source("src0".to_string());

        let cached = VInfo {
            vol: 0.75,
            is_muted: false,
        };
        pa.call(PulseAudioDevice::NamedSource("src0".to_string()), cached);

        let (tx_alive, rx_alive) = channel::channel();
        pa.add_cb(10, tx_alive, PulseAudioDevice::DefaultSource);
        assert_eq!(rx_alive.try_recv().unwrap(), cached);
        assert!(pa.cbs.contains_key(&10));

        let (tx_dead, rx_dead) = channel::channel();
        drop(rx_dead);
        pa.add_cb(11, tx_dead, PulseAudioDevice::DefaultSource);
        assert!(!pa.cbs.contains_key(&11));
    }

    #[test]
    fn local_runtime_spawn_local_handles_cross_thread_commands_exclusively() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let (handle_tx, handle_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let backend_thread = std::thread::spawn(move || {
            let backend_tid = std::thread::current().id();
            let rt = tokio::runtime::LocalRuntime::new().unwrap();
            handle_tx.send((rt.handle().clone(), backend_tid)).unwrap();
            rt.block_on(async {
                let _ = done_rx.await;
            });
        });

        let (handle, backend_tid) = handle_rx.recv().unwrap();
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<PaCommand>();
        let (verif_tx, verif_rx) = std::sync::mpsc::channel();

        // Mirrors init_pulseaudio_subscriber: Send wrapper enters LocalRuntime,
        // then spawns !Send actor owning Rc<RefCell<PA>> on the backend thread.
        handle.spawn(async move {
            tokio::task::spawn_local(async move {
                let pa = Rc::new(RefCell::new(PA::new()));
                pa.borrow_mut().set_default_sink("sink0".to_string());
                let mut resolved_targets = Vec::new();

                while let Some(cmd) = cmd_rx.recv().await {
                    assert_eq!(std::thread::current().id(), backend_tid);
                    match cmd {
                        PaCommand::Register { id, cb, device } => {
                            pa.borrow_mut().add_cb(id, cb, device);
                        }
                        PaCommand::Unregister { id } => {
                            pa.borrow_mut().remove_cb(id);
                        }
                        PaCommand::SetVol { device, .. } | PaCommand::SetMute { device, .. } => {
                            if let Some(ResolvedDevice::Sink(name)) =
                                pa.borrow().resolve_device(device)
                            {
                                resolved_targets.push(name);
                            }
                        }
                    }
                    // Simulate backend PA callback running on the same thread.
                    pa.borrow_mut().call(
                        PulseAudioDevice::NamedSink("sink0".to_string()),
                        VInfo {
                            vol: 0.6,
                            is_muted: false,
                        },
                    );
                }

                verif_tx
                    .send((pa.borrow().cbs.len(), resolved_targets))
                    .unwrap();
            });
        });

        let mut threads = Vec::new();
        for t in 0..4 {
            let tx = cmd_tx.clone();
            threads.push(std::thread::spawn(move || {
                for i in 0..50 {
                    let id = t * 100 + i;
                    let (cb_tx, _cb_rx) = channel::channel();
                    tx.send(PaCommand::Register {
                        id,
                        cb: cb_tx,
                        device: PulseAudioDevice::DefaultSink,
                    })
                    .unwrap();
                    tx.send(PaCommand::SetMute {
                        device: PulseAudioDevice::DefaultSink,
                        mute: i % 2 == 0,
                    })
                    .unwrap();
                    tx.send(PaCommand::Unregister { id }).unwrap();
                }
            }));
        }
        for th in threads {
            th.join().unwrap();
        }
        drop(cmd_tx);

        let (remaining_cbs, resolved_targets) = verif_rx.recv().unwrap();
        assert_eq!(remaining_cbs, 0);
        assert_eq!(resolved_targets.len(), 200);
        assert!(resolved_targets.iter().all(|name| name == "sink0"));

        done_tx.send(()).unwrap();
        backend_thread.join().unwrap();
    }
}
