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
    fn clear(&mut self) {
        self.0.clear();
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

    pub(super) fn clear_runtime_state(&mut self) {
        self.sink_vinfo_map.clear();
        self.source_vinfo_map.clear();
        self.default_sink = None;
        self.default_source = None;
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
    use std::{cell::RefCell, rc::Rc, time::Duration};

    use calloop::channel;

    use super::{
        pa::{
            handle_command, run_pulseaudio_actor_with_config, wait_for_reconnect, ReconnectPolicy,
        },
        *,
    };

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
    fn clear_runtime_state_preserves_callbacks_and_drops_stale_cache() {
        let mut pa = PA::new();
        pa.set_default_sink("sink0".to_string());
        pa.set_default_source("src0".to_string());

        let (tx_existing, rx_existing) = channel::channel();
        pa.add_cb(0, tx_existing, PulseAudioDevice::DefaultSink);

        let old_info = VInfo {
            vol: 0.5,
            is_muted: false,
        };
        pa.call(PulseAudioDevice::NamedSink("sink0".to_string()), old_info);
        assert_eq!(rx_existing.try_recv().unwrap(), old_info);

        pa.clear_runtime_state();
        assert!(pa.default_sink.is_none());
        assert!(pa.default_source.is_none());
        assert!(pa.sink_vinfo_map.get_by_name("sink0").is_none());
        assert!(pa.source_vinfo_map.get_by_name("src0").is_none());
        assert!(pa.cbs.contains_key(&0));
        assert!(pa
            .device_map
            .get(&PulseAudioDevice::DefaultSink)
            .unwrap()
            .contains(&0));

        // Widget registered while disconnected must not receive stale cached data.
        let (tx_during_disconnect, rx_during_disconnect) = channel::channel();
        pa.add_cb(1, tx_during_disconnect, PulseAudioDevice::DefaultSink);
        assert!(rx_during_disconnect.try_recv().is_err());

        // Reconnect populates fresh state and updates both old and new listeners.
        let new_info = VInfo {
            vol: 0.9,
            is_muted: true,
        };
        pa.set_default_sink("sink1".to_string());
        pa.call(PulseAudioDevice::NamedSink("sink1".to_string()), new_info);

        assert_eq!(rx_existing.try_recv().unwrap(), new_info);
        assert_eq!(rx_during_disconnect.try_recv().unwrap(), new_info);
    }

    #[test]
    fn reconnect_policy_exponential_backoff_caps_at_30s() {
        let policy = ReconnectPolicy::default();
        let mut delay = policy.initial_delay;
        let expected = [1, 2, 4, 8, 16, 30, 30];
        for secs in expected {
            assert_eq!(delay, Duration::from_secs(secs));
            delay = policy.next_delay(delay);
        }
    }

    #[test]
    fn wait_for_reconnect_processes_register_unregister_and_ignores_controls() {
        let rt = tokio::runtime::LocalRuntime::new().unwrap();
        rt.block_on(async {
            let pa = Rc::new(RefCell::new(PA::new()));
            let (tx, mut rx) = mpsc::unbounded_channel();

            let (cb_tx0, _cb_rx0) = channel::channel();
            let (cb_tx1, _cb_rx1) = channel::channel();
            tx.send(PaCommand::Register {
                id: 0,
                cb: cb_tx0,
                device: PulseAudioDevice::DefaultSink,
            })
            .unwrap();
            tx.send(PaCommand::Register {
                id: 1,
                cb: cb_tx1,
                device: PulseAudioDevice::DefaultSource,
            })
            .unwrap();
            tx.send(PaCommand::SetVol {
                device: PulseAudioDevice::DefaultSink,
                vol: 0.3,
            })
            .unwrap();
            tx.send(PaCommand::SetMute {
                device: PulseAudioDevice::DefaultSink,
                mute: true,
            })
            .unwrap();
            tx.send(PaCommand::Unregister { id: 0 }).unwrap();

            let should_retry = wait_for_reconnect(Duration::from_millis(30), &mut rx, &pa).await;
            assert!(should_retry);
            assert!(!pa.borrow().cbs.contains_key(&0));
            assert!(pa.borrow().cbs.contains_key(&1));
            assert!(rx.try_recv().is_err());

            drop(tx);
            let should_retry = wait_for_reconnect(Duration::from_secs(5), &mut rx, &pa).await;
            assert!(!should_retry);
        });
    }

    #[test]
    fn production_handle_command_and_disconnected_actor_handle_cross_thread_reloads() {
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
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<PaCommand>();
        let (verif_tx, verif_rx) = std::sync::mpsc::channel();

        // Point to an isolated nonexistent socket so the real production actor cycles through
        // connection failure, teardown, clear_runtime_state, and wait_for_reconnect.
        let fake_socket = format!(
            "unix:/tmp/way-edges-nonexistent-pa-{}/native",
            std::process::id()
        );
        let policy = ReconnectPolicy {
            initial_delay: Duration::from_millis(20),
            max_delay: Duration::from_millis(60),
        };

        handle.spawn(async move {
            tokio::task::spawn_local(async move {
                assert_eq!(std::thread::current().id(), backend_tid);
                let pa = Rc::new(RefCell::new(PA::new()));
                // Exercise production handle_command directly before entering reconnect loop.
                let (pre_tx, _pre_rx) = channel::channel();
                handle_command(
                    PaCommand::Register {
                        id: 9999,
                        cb: pre_tx,
                        device: PulseAudioDevice::DefaultSink,
                    },
                    &pa,
                    None,
                );
                handle_command(PaCommand::Unregister { id: 9999 }, &pa, None);

                run_pulseaudio_actor_with_config(cmd_rx, Rc::clone(&pa), Some(fake_socket), policy)
                    .await;

                let state = pa.borrow();
                let remaining_cbs = state.cbs.len();
                let remaining_devices = state.device_map.len();
                let strong_count = Rc::strong_count(&pa);
                verif_tx
                    .send((remaining_cbs, remaining_devices, strong_count))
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
                    tx.send(PaCommand::SetVol {
                        device: PulseAudioDevice::DefaultSink,
                        vol: 0.5,
                    })
                    .unwrap();
                    tx.send(PaCommand::SetMute {
                        device: PulseAudioDevice::DefaultSink,
                        mute: i % 2 == 0,
                    })
                    .unwrap();
                    if i % 10 == 0 {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    tx.send(PaCommand::Unregister { id }).unwrap();
                }
            }));
        }
        for th in threads {
            th.join().unwrap();
        }
        drop(cmd_tx);

        let (remaining_cbs, remaining_devices, strong_count) = verif_rx.recv().unwrap();
        assert_eq!(remaining_cbs, 0);
        assert_eq!(remaining_devices, 0);
        // Ensures no Rc<RefCell<PA>> references leaked in old Context/subscribe callbacks.
        assert_eq!(strong_count, 1);

        done_tx.send(()).unwrap();
        backend_thread.join().unwrap();
    }

    #[test]
    #[ignore = "requires pipewire, pipewire-pulse, and pactl"]
    fn isolated_pipewire_startup_restart_and_reload_reconnect() {
        use std::path::PathBuf;
        use std::process::{Child, Command, Stdio};
        use std::time::Instant;

        struct ChildGuard(Option<Child>);
        impl ChildGuard {
            fn kill_and_wait(&mut self) {
                if let Some(mut child) = self.0.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                self.kill_and_wait();
            }
        }

        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        fn spawn_pipewire_pulse(runtime_dir: &std::path::Path) -> ChildGuard {
            let child = Command::new("pipewire-pulse")
                .env("XDG_RUNTIME_DIR", runtime_dir)
                .env("PIPEWIRE_RUNTIME_DIR", runtime_dir)
                .env("PULSE_RUNTIME_PATH", runtime_dir.join("pulse"))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("failed to spawn isolated pipewire-pulse");
            ChildGuard(Some(child))
        }

        fn wait_for_pactl(socket_uri: &str, runtime_dir: &std::path::Path) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                let ok = Command::new("pactl")
                    .arg("info")
                    .env("XDG_RUNTIME_DIR", runtime_dir)
                    .env("PULSE_SERVER", socket_uri)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                if ok {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            panic!("isolated pipewire-pulse did not become ready in time");
        }

        fn run_pactl(socket_uri: &str, runtime_dir: &std::path::Path, args: &[&str]) {
            let status = Command::new("pactl")
                .args(args)
                .env("XDG_RUNTIME_DIR", runtime_dir)
                .env("PULSE_SERVER", socket_uri)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .expect("failed to execute pactl");
            assert!(status.success(), "pactl {args:?} failed");
        }

        fn wait_for_vinfo(
            rx: &channel::Channel<VInfo>,
            timeout: Duration,
            pred: impl Fn(VInfo) -> bool,
        ) -> VInfo {
            let deadline = Instant::now() + timeout;
            let mut last = None;
            while Instant::now() < deadline {
                while let Ok(info) = rx.try_recv() {
                    last = Some(info);
                    if pred(info) {
                        return info;
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("timed out waiting for expected VInfo; last seen: {last:?}");
        }

        let runtime_dir =
            std::env::temp_dir().join(format!("way-edges-pa-iso-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&runtime_dir);
        std::fs::create_dir_all(runtime_dir.join("pulse")).unwrap();
        let _dir_guard = TempDirGuard(runtime_dir.clone());

        let socket_uri = format!("unix:{}", runtime_dir.join("pulse/native").display());

        let (handle_tx, handle_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let backend_thread = std::thread::spawn(move || {
            let rt = tokio::runtime::LocalRuntime::new().unwrap();
            handle_tx.send(rt.handle().clone()).unwrap();
            rt.block_on(async {
                let _ = done_rx.await;
            });
        });

        let handle = handle_rx.recv().unwrap();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<PaCommand>();
        let (verif_tx, verif_rx) = std::sync::mpsc::channel();

        let server_uri = socket_uri.clone();
        let policy = ReconnectPolicy {
            initial_delay: Duration::from_millis(100),
            max_delay: Duration::from_millis(500),
        };
        handle.spawn(async move {
            tokio::task::spawn_local(async move {
                let pa = Rc::new(RefCell::new(PA::new()));
                run_pulseaudio_actor_with_config(cmd_rx, Rc::clone(&pa), Some(server_uri), policy)
                    .await;
                let state = pa.borrow();
                verif_tx
                    .send((
                        state.cbs.len(),
                        state.device_map.len(),
                        Rc::strong_count(&pa),
                    ))
                    .unwrap();
            });
        });

        // 1. Startup with audio server unavailable: register widget + reload while disconnected.
        let (widget_tx, widget_rx) = channel::channel();
        cmd_tx
            .send(PaCommand::Register {
                id: 1,
                cb: widget_tx,
                device: PulseAudioDevice::NamedSink("test_sink".to_string()),
            })
            .unwrap();
        for id in 10..20 {
            let (tmp_tx, _tmp_rx) = channel::channel();
            cmd_tx
                .send(PaCommand::Register {
                    id,
                    cb: tmp_tx,
                    device: PulseAudioDevice::DefaultSink,
                })
                .unwrap();
            cmd_tx
                .send(PaCommand::SetVol {
                    device: PulseAudioDevice::NamedSink("test_sink".to_string()),
                    vol: 0.2,
                })
                .unwrap();
            cmd_tx.send(PaCommand::Unregister { id }).unwrap();
        }
        std::thread::sleep(Duration::from_millis(250));

        // Bring up isolated pipewire + pipewire-pulse and create a null sink.
        let mut pw_guard = ChildGuard(Some(
            Command::new("pipewire")
                .args(["-c", "/usr/share/pipewire/pipewire.conf"])
                .env("XDG_RUNTIME_DIR", &runtime_dir)
                .env("PIPEWIRE_RUNTIME_DIR", &runtime_dir)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("failed to spawn isolated pipewire"),
        ));
        std::thread::sleep(Duration::from_millis(300));
        let mut pwp_guard = spawn_pipewire_pulse(&runtime_dir);
        wait_for_pactl(&socket_uri, &runtime_dir);
        run_pactl(
            &socket_uri,
            &runtime_dir,
            &["load-module", "module-null-sink", "sink_name=test_sink"],
        );
        run_pactl(
            &socket_uri,
            &runtime_dir,
            &["set-sink-volume", "test_sink", "42%"],
        );
        run_pactl(
            &socket_uri,
            &runtime_dir,
            &["set-sink-mute", "test_sink", "1"],
        );

        // Existing widget must automatically connect and receive initial volume/mute state.
        let initial = wait_for_vinfo(&widget_rx, Duration::from_secs(5), |v| {
            (v.vol - 0.42).abs() < 0.03 && v.is_muted
        });
        assert!(initial.is_muted);

        // 2. Restart pipewire-pulse while running; also reload widgets while disconnected.
        pwp_guard.kill_and_wait();
        for id in 100..115 {
            let (tmp_tx, _tmp_rx) = channel::channel();
            cmd_tx
                .send(PaCommand::Register {
                    id,
                    cb: tmp_tx,
                    device: PulseAudioDevice::NamedSink("test_sink".to_string()),
                })
                .unwrap();
            cmd_tx
                .send(PaCommand::SetMute {
                    device: PulseAudioDevice::NamedSink("test_sink".to_string()),
                    mute: true,
                })
                .unwrap();
            cmd_tx.send(PaCommand::Unregister { id }).unwrap();
        }
        std::thread::sleep(Duration::from_millis(250));

        // Restart isolated pipewire-pulse; existing widget must automatically reconnect and sync.
        pwp_guard = spawn_pipewire_pulse(&runtime_dir);
        wait_for_pactl(&socket_uri, &runtime_dir);
        run_pactl(
            &socket_uri,
            &runtime_dir,
            &["load-module", "module-null-sink", "sink_name=test_sink"],
        );
        run_pactl(
            &socket_uri,
            &runtime_dir,
            &["set-sink-volume", "test_sink", "75%"],
        );
        run_pactl(
            &socket_uri,
            &runtime_dir,
            &["set-sink-mute", "test_sink", "0"],
        );

        let recovered = wait_for_vinfo(&widget_rx, Duration::from_secs(5), |v| {
            (v.vol - 0.75).abs() < 0.03 && !v.is_muted
        });
        assert!(!recovered.is_muted);

        // Verify control commands work again after reconnect.
        cmd_tx
            .send(PaCommand::SetMute {
                device: PulseAudioDevice::NamedSink("test_sink".to_string()),
                mute: true,
            })
            .unwrap();
        let after_control = wait_for_vinfo(&widget_rx, Duration::from_secs(5), |v| v.is_muted);
        assert!(after_control.is_muted);

        // Clean shutdown and verify no leaked callbacks or Rc references.
        drop(cmd_tx);
        let (remaining_cbs, remaining_devices, strong_count) = verif_rx.recv().unwrap();
        assert_eq!(remaining_cbs, 1);
        assert_eq!(remaining_devices, 1);
        assert_eq!(strong_count, 1);

        done_tx.send(()).unwrap();
        backend_thread.join().unwrap();
        pwp_guard.kill_and_wait();
        pw_guard.kill_and_wait();
    }
}
