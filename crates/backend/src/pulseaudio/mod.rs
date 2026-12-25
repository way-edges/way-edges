pub mod change;
mod pa;

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicI32, Ordering},
        OnceLock,
    },
};

use calloop::channel::Sender;
use tokio::sync::mpsc;

pub use pa::PulseAudioDevice;
pub use pa::VInfo;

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

/// Per-connection PulseAudio device state, reset as a whole on disconnect.
#[derive(Default)]
pub(super) struct DeviceState {
    pub(super) sinks: HashMap<String, VInfo>,
    pub(super) sources: HashMap<String, VInfo>,
    pub(super) default_sink: Option<String>,
    pub(super) default_source: Option<String>,
}

impl DeviceState {
    fn cached_vinfo(&self, device: &PulseAudioDevice) -> Option<VInfo> {
        match device {
            PulseAudioDevice::DefaultSink => self
                .default_sink
                .as_deref()
                .and_then(|name| self.sinks.get(name).copied()),
            PulseAudioDevice::DefaultSource => self
                .default_source
                .as_deref()
                .and_then(|name| self.sources.get(name).copied()),
            PulseAudioDevice::NamedSink(name) => self.sinks.get(name).copied(),
            PulseAudioDevice::NamedSource(name) => self.sources.get(name).copied(),
        }
    }

    fn resolve_device(&self, device: PulseAudioDevice) -> Option<ResolvedDevice> {
        match device {
            PulseAudioDevice::DefaultSink => self.default_sink.clone().map(ResolvedDevice::Sink),
            PulseAudioDevice::DefaultSource => {
                self.default_source.clone().map(ResolvedDevice::Source)
            }
            PulseAudioDevice::NamedSink(name) => Some(ResolvedDevice::Sink(name)),
            PulseAudioDevice::NamedSource(name) => Some(ResolvedDevice::Source(name)),
        }
    }
}

/// Actor-owned PulseAudio state: long-lived callback registry paired with resettable device state.
#[derive(Default)]
pub(super) struct PA {
    cbs: HashMap<CallbackID, (PulseAudioDevice, Sender<VInfo>)>,
    pub(super) devices: DeviceState,
}

impl PA {
    pub(super) fn reset_devices(&mut self) {
        self.devices = DeviceState::default();
    }

    pub(super) fn resolve_device(&self, device: PulseAudioDevice) -> Option<ResolvedDevice> {
        self.devices.resolve_device(device)
    }

    fn call_device(&mut self, device: &PulseAudioDevice, vinfo: VInfo) {
        self.cbs
            .retain(|_, (dev, cb)| dev != device || cb.send(vinfo).is_ok());
    }

    pub(super) fn call(&mut self, device: PulseAudioDevice, vinfo: VInfo) {
        match &device {
            PulseAudioDevice::NamedSink(name) => {
                if self.devices.default_sink.as_deref() == Some(name.as_str()) {
                    self.call_device(&PulseAudioDevice::DefaultSink, vinfo);
                }
                self.devices.sinks.insert(name.clone(), vinfo);
            }
            PulseAudioDevice::NamedSource(name) => {
                if self.devices.default_source.as_deref() == Some(name.as_str()) {
                    self.call_device(&PulseAudioDevice::DefaultSource, vinfo);
                }
                self.devices.sources.insert(name.clone(), vinfo);
            }
            _ => unreachable!(),
        }
        self.call_device(&device, vinfo);
    }

    pub(super) fn add_cb(&mut self, key: CallbackID, cb: Sender<VInfo>, device: PulseAudioDevice) {
        if let Some(vinfo) = self.devices.cached_vinfo(&device) {
            if cb.send(vinfo).is_err() {
                return;
            }
        }
        self.cbs.insert(key, (device, cb));
    }

    pub(super) fn remove_cb(&mut self, key: CallbackID) {
        self.cbs.remove(&key);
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
            evaluate_tick, handle_command, run_pulseaudio_actor_with_config, wait_for_reconnect,
            MainloopEvent, ReconnectPolicy,
        },
        *,
    };

    #[test]
    fn remove_cb_stops_delivery_and_subsequent_events_do_not_panic() {
        let mut pa = PA::default();
        pa.devices.default_sink = Some("sink0".to_string());

        let (tx1, rx1) = channel::channel();
        let (tx2, rx2) = channel::channel();
        pa.add_cb(0, tx1, PulseAudioDevice::DefaultSink);
        pa.add_cb(1, tx2, PulseAudioDevice::DefaultSink);

        pa.remove_cb(0);
        assert!(!pa.cbs.contains_key(&0));
        assert_eq!(pa.cbs.len(), 1);

        let info = VInfo {
            vol: 0.5,
            is_muted: false,
        };
        pa.call(PulseAudioDevice::NamedSink("sink0".to_string()), info);

        assert!(rx1.try_recv().is_err());
        assert_eq!(rx2.try_recv().unwrap(), info);

        pa.remove_cb(1);
        assert!(pa.cbs.is_empty());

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
        let mut pa = PA::default();
        pa.devices.default_sink = Some("sink0".to_string());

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
        let mut pa = PA::default();
        pa.devices.default_source = Some("src0".to_string());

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
    fn default_and_named_subscriptions_dispatch_independently_and_clear_none_default() {
        let mut pa = PA::default();
        pa.devices.default_sink = Some("sink_a".to_string());

        let (tx_default, rx_default) = channel::channel();
        let (tx_named_a, rx_named_a) = channel::channel();
        let (tx_named_b, rx_named_b) = channel::channel();
        pa.add_cb(0, tx_default, PulseAudioDevice::DefaultSink);
        pa.add_cb(
            1,
            tx_named_a,
            PulseAudioDevice::NamedSink("sink_a".to_string()),
        );
        pa.add_cb(
            2,
            tx_named_b,
            PulseAudioDevice::NamedSink("sink_b".to_string()),
        );

        let info_a = VInfo {
            vol: 0.3,
            is_muted: false,
        };
        pa.call(PulseAudioDevice::NamedSink("sink_a".to_string()), info_a);
        assert_eq!(rx_default.try_recv().unwrap(), info_a);
        assert_eq!(rx_named_a.try_recv().unwrap(), info_a);
        assert!(rx_named_b.try_recv().is_err());

        let info_b = VInfo {
            vol: 0.7,
            is_muted: true,
        };
        pa.call(PulseAudioDevice::NamedSink("sink_b".to_string()), info_b);
        assert!(rx_default.try_recv().is_err());
        assert!(rx_named_a.try_recv().is_err());
        assert_eq!(rx_named_b.try_recv().unwrap(), info_b);

        // When default sink becomes None, DefaultSink stops matching old default sink_a.
        pa.devices.default_sink = None;
        let info_a2 = VInfo {
            vol: 0.9,
            is_muted: true,
        };
        pa.call(PulseAudioDevice::NamedSink("sink_a".to_string()), info_a2);
        assert!(rx_default.try_recv().is_err());
        assert_eq!(rx_named_a.try_recv().unwrap(), info_a2);
        assert!(pa.resolve_device(PulseAudioDevice::DefaultSink).is_none());
    }

    #[test]
    fn reset_devices_preserves_callbacks_and_drops_stale_cache() {
        let mut pa = PA::default();
        pa.devices.default_sink = Some("sink0".to_string());
        pa.devices.default_source = Some("src0".to_string());

        let (tx_existing, rx_existing) = channel::channel();
        pa.add_cb(0, tx_existing, PulseAudioDevice::DefaultSink);

        let old_info = VInfo {
            vol: 0.5,
            is_muted: false,
        };
        pa.call(PulseAudioDevice::NamedSink("sink0".to_string()), old_info);
        assert_eq!(rx_existing.try_recv().unwrap(), old_info);

        pa.reset_devices();
        assert!(pa.devices.default_sink.is_none());
        assert!(pa.devices.default_source.is_none());
        assert!(pa.devices.sinks.is_empty());
        assert!(pa.devices.sources.is_empty());
        assert!(pa.cbs.contains_key(&0));

        // Widget registered while disconnected must not receive stale cached data.
        let (tx_during_disconnect, rx_during_disconnect) = channel::channel();
        pa.add_cb(1, tx_during_disconnect, PulseAudioDevice::DefaultSink);
        assert!(rx_during_disconnect.try_recv().is_err());

        // Reconnect populates fresh state and updates both old and new listeners.
        let new_info = VInfo {
            vol: 0.9,
            is_muted: true,
        };
        pa.devices.default_sink = Some("sink1".to_string());
        pa.call(PulseAudioDevice::NamedSink("sink1".to_string()), new_info);

        assert_eq!(rx_existing.try_recv().unwrap(), new_info);
        assert_eq!(rx_during_disconnect.try_recv().unwrap(), new_info);
    }

    #[test]
    fn reconnect_policy_exponential_backoff_caps_at_30s_and_resets_after_ready() {
        let policy = ReconnectPolicy::default();
        let mut backoff = policy.initial_delay;
        for secs in [1, 2, 4, 8, 16, 30, 30] {
            let (delay, next) = policy.on_disconnect(backoff, false);
            assert_eq!(delay, Duration::from_secs(secs));
            backoff = next;
        }

        // After reaching Ready, next disconnect resets delay back to 1s and resumes 2s on failure.
        let (delay_after_ready, next) = policy.on_disconnect(backoff, true);
        assert_eq!(delay_after_ready, Duration::from_secs(1));
        backoff = next;

        let (delay_next_fail, _) = policy.on_disconnect(backoff, false);
        assert_eq!(delay_next_fail, Duration::from_secs(2));
    }

    #[test]
    fn wait_for_reconnect_processes_register_unregister_and_ignores_controls() {
        let rt = tokio::runtime::LocalRuntime::new().unwrap();
        rt.block_on(async {
            let pa = Rc::new(RefCell::new(PA::default()));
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
        // connection failure, teardown, reset_devices, and wait_for_reconnect.
        let fake_socket = format!(
            "unix:/tmp/way-edges-nonexistent-pa-{}/native",
            std::process::id()
        );
        let policy = ReconnectPolicy {
            initial_delay: Duration::from_millis(20),
            max_delay: Duration::from_millis(60),
            connect_timeout: Duration::from_millis(200),
        };

        handle.spawn(async move {
            tokio::task::spawn_local(async move {
                assert_eq!(std::thread::current().id(), backend_tid);
                let pa = Rc::new(RefCell::new(PA::default()));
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
                let strong_count = Rc::strong_count(&pa);
                verif_tx.send((remaining_cbs, strong_count)).unwrap();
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

        let (remaining_cbs, strong_count) = verif_rx.recv().unwrap();
        assert_eq!(remaining_cbs, 0);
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
            connect_timeout: Duration::from_secs(3),
        };
        handle.spawn(async move {
            tokio::task::spawn_local(async move {
                let pa = Rc::new(RefCell::new(PA::default()));
                run_pulseaudio_actor_with_config(cmd_rx, Rc::clone(&pa), Some(server_uri), policy)
                    .await;
                let state = pa.borrow();
                verif_tx
                    .send((state.cbs.len(), Rc::strong_count(&pa)))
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
        let (remaining_cbs, strong_count) = verif_rx.recv().unwrap();
        assert_eq!(remaining_cbs, 1);
        assert_eq!(strong_count, 1);

        done_tx.send(()).unwrap();
        backend_thread.join().unwrap();
        pwp_guard.kill_and_wait();
        pw_guard.kill_and_wait();
    }

    #[test]
    fn evaluate_tick_handles_pending_failures_ready_once_and_mainloop_exit() {
        use std::task::Poll;

        use libpulse_binding::{context::State, def::Retval};

        // Pending tick with Failed / Terminated must wake immediately.
        assert_eq!(
            evaluate_tick(Poll::Pending, State::Failed, true),
            Poll::Ready(MainloopEvent::Disconnected(State::Failed))
        );
        assert_eq!(
            evaluate_tick(Poll::Pending, State::Terminated, true),
            Poll::Ready(MainloopEvent::Disconnected(State::Terminated))
        );
        assert_eq!(
            evaluate_tick(Poll::Pending, State::Failed, false),
            Poll::Ready(MainloopEvent::Disconnected(State::Failed))
        );

        // First transition to Ready triggers initialization once, even on Pending tick.
        assert_eq!(
            evaluate_tick(Poll::Pending, State::Ready, false),
            Poll::Ready(MainloopEvent::BecameReady)
        );
        assert_eq!(
            evaluate_tick(Poll::Ready(None), State::Ready, false),
            Poll::Ready(MainloopEvent::BecameReady)
        );

        // Once initialized, Ready + Pending must stay Pending (no busy loop).
        assert_eq!(
            evaluate_tick(Poll::Pending, State::Ready, true),
            Poll::Pending
        );
        assert_eq!(
            evaluate_tick(Poll::Pending, State::Connecting, false),
            Poll::Pending
        );

        // Non-exit Ready(None) pumps mainloop without stalling.
        assert_eq!(
            evaluate_tick(Poll::Ready(None), State::Ready, true),
            Poll::Ready(MainloopEvent::Ticked)
        );

        // Mainloop exit retval is never swallowed.
        assert_eq!(
            evaluate_tick(Poll::Ready(Some(Retval(7))), State::Ready, true),
            Poll::Ready(MainloopEvent::MainloopExited(Retval(7)))
        );
        assert_eq!(
            evaluate_tick(Poll::Ready(Some(Retval(0))), State::Failed, true),
            Poll::Ready(MainloopEvent::MainloopExited(Retval(0)))
        );
    }

    #[test]
    fn handle_command_ignores_controls_on_non_ready_context_without_panicking() {
        use libpulse_binding::context::Context;
        use libpulse_tokio::TokioMain;

        let rt = tokio::runtime::LocalRuntime::new().unwrap();
        rt.block_on(async {
            let mainloop = TokioMain::new();
            let ctx = Rc::new(RefCell::new(
                Context::new(&mainloop, "NonReadyTest").expect("create context"),
            ));
            let pa = Rc::new(RefCell::new(PA::default()));
            pa.borrow_mut().devices.default_sink = Some("sink0".to_string());

            // Context is Unconnected (not Ready); passing Some(&ctx) must NOT call into
            // libpulse Operation::from_raw (which would panic on null pointer).
            handle_command(
                PaCommand::SetVol {
                    device: PulseAudioDevice::DefaultSink,
                    vol: 0.5,
                },
                &pa,
                Some(&ctx),
            );
            handle_command(
                PaCommand::SetMute {
                    device: PulseAudioDevice::NamedSink("sink0".to_string()),
                    mute: true,
                },
                &pa,
                Some(&ctx),
            );

            drop(ctx);
            drop(mainloop);
        });
    }

    #[test]
    fn connect_timeout_retries_and_processes_commands_while_stalled() {
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let sock_path =
            std::env::temp_dir().join(format!("way-edges-pa-timeout-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).expect("bind stall listener");
        listener.set_nonblocking(true).unwrap();

        let accept_count = Arc::new(AtomicUsize::new(0));
        let stop_server = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let accept_count_bg = Arc::clone(&accept_count);
        let stop_server_bg = Arc::clone(&stop_server);
        let server_thread = std::thread::spawn(move || {
            let mut held_streams = Vec::new();
            while !stop_server_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        accept_count_bg.fetch_add(1, Ordering::SeqCst);
                        // Hold connection open without speaking PulseAudio protocol so
                        // Context stays stuck in Connecting/Authorizing until timeout.
                        held_streams.push(stream);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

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

        let server_uri = format!("unix:{}", sock_path.display());
        let policy = ReconnectPolicy {
            initial_delay: Duration::from_millis(30),
            max_delay: Duration::from_millis(60),
            connect_timeout: Duration::from_millis(80),
        };
        handle.spawn(async move {
            tokio::task::spawn_local(async move {
                let pa = Rc::new(RefCell::new(PA::default()));
                run_pulseaudio_actor_with_config(cmd_rx, Rc::clone(&pa), Some(server_uri), policy)
                    .await;
                verif_tx
                    .send((pa.borrow().cbs.len(), Rc::strong_count(&pa)))
                    .unwrap();
            });
        });

        // Register/unregister and send control commands while stalled in Connecting.
        for id in 0..10 {
            let (tx, _rx) = channel::channel();
            cmd_tx
                .send(PaCommand::Register {
                    id,
                    cb: tx,
                    device: PulseAudioDevice::DefaultSink,
                })
                .unwrap();
            cmd_tx
                .send(PaCommand::SetVol {
                    device: PulseAudioDevice::DefaultSink,
                    vol: 0.4,
                })
                .unwrap();
            cmd_tx.send(PaCommand::Unregister { id }).unwrap();
        }

        // Wait (with bounded timeout) for at least 2 connection attempts, proving timeout retried.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while accept_count.load(Ordering::SeqCst) < 2 {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for connect timeout retry; accepts={}",
                accept_count.load(Ordering::SeqCst)
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        drop(cmd_tx);
        let (remaining_cbs, strong_count) = verif_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(remaining_cbs, 0);
        assert_eq!(strong_count, 1);

        stop_server.store(true, Ordering::Relaxed);
        server_thread.join().unwrap();
        done_tx.send(()).unwrap();
        backend_thread.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
    }

    #[test]
    #[ignore = "requires pipewire, pipewire-pulse, and pactl"]
    fn isolated_pipewire_pending_tick_failed_context_recovers() {
        use std::io::{Read, Write};
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::path::PathBuf;
        use std::process::{Child, Command, Stdio};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::Instant;

        struct ChildGuard(Option<Child>);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if let Some(mut child) = self.0.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }

        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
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
            std::env::temp_dir().join(format!("way-edges-pa-relay-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&runtime_dir);
        std::fs::create_dir_all(runtime_dir.join("pulse")).unwrap();
        let _dir_guard = TempDirGuard(runtime_dir.clone());

        let _pw_guard = ChildGuard(Some(
            Command::new("pipewire")
                .args(["-c", "/usr/share/pipewire/pipewire.conf"])
                .env("XDG_RUNTIME_DIR", &runtime_dir)
                .env("PIPEWIRE_RUNTIME_DIR", &runtime_dir)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn pipewire"),
        ));
        std::thread::sleep(Duration::from_millis(300));
        let _pwp_guard = ChildGuard(Some(
            Command::new("pipewire-pulse")
                .env("XDG_RUNTIME_DIR", &runtime_dir)
                .env("PIPEWIRE_RUNTIME_DIR", &runtime_dir)
                .env("PULSE_RUNTIME_PATH", runtime_dir.join("pulse"))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn pipewire-pulse"),
        ));

        let real_sock = runtime_dir.join("pulse/native");
        let real_uri = format!("unix:{}", real_sock.display());
        wait_for_pactl(&real_uri, &runtime_dir);
        run_pactl(
            &real_uri,
            &runtime_dir,
            &["load-module", "module-null-sink", "sink_name=relay_sink"],
        );
        run_pactl(
            &real_uri,
            &runtime_dir,
            &["set-sink-volume", "relay_sink", "35%"],
        );

        // Start controllable Unix socket relay in front of real pipewire-pulse socket.
        let relay_sock = runtime_dir.join("relay.sock");
        let relay_uri = format!("unix:{}", relay_sock.display());
        let relay_listener = UnixListener::bind(&relay_sock).expect("bind relay");
        relay_listener.set_nonblocking(true).unwrap();

        let relay_enabled = Arc::new(AtomicBool::new(true));
        let relay_cut = Arc::new(AtomicBool::new(false));
        let relay_stop = Arc::new(AtomicBool::new(false));

        let enabled_bg = Arc::clone(&relay_enabled);
        let cut_bg = Arc::clone(&relay_cut);
        let stop_bg = Arc::clone(&relay_stop);
        let target_sock = real_sock.clone();
        let relay_thread = std::thread::spawn(move || {
            let mut active_workers = Vec::new();
            while !stop_bg.load(Ordering::Relaxed) {
                if !enabled_bg.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                match relay_listener.accept() {
                    Ok((client, _)) => {
                        let Ok(server) = UnixStream::connect(&target_sock) else {
                            continue;
                        };
                        let _ = client.set_read_timeout(Some(Duration::from_millis(15)));
                        let _ = server.set_read_timeout(Some(Duration::from_millis(15)));
                        let mut c_read = client.try_clone().unwrap();
                        let mut s_write = server.try_clone().unwrap();
                        let mut s_read = server;
                        let mut c_write = client;

                        let cut1 = Arc::clone(&cut_bg);
                        let stop1 = Arc::clone(&stop_bg);
                        active_workers.push(std::thread::spawn(move || {
                            let mut buf = [0u8; 4096];
                            while !stop1.load(Ordering::Relaxed) && !cut1.load(Ordering::SeqCst) {
                                match c_read.read(&mut buf) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        if s_write.write_all(&buf[..n]).is_err() {
                                            break;
                                        }
                                    }
                                    Err(e)
                                        if e.kind() == std::io::ErrorKind::WouldBlock
                                            || e.kind() == std::io::ErrorKind::TimedOut => {}
                                    Err(_) => break,
                                }
                            }
                            let _ = c_read.shutdown(std::net::Shutdown::Both);
                            let _ = s_write.shutdown(std::net::Shutdown::Both);
                        }));

                        let cut2 = Arc::clone(&cut_bg);
                        let stop2 = Arc::clone(&stop_bg);
                        active_workers.push(std::thread::spawn(move || {
                            let mut buf = [0u8; 4096];
                            while !stop2.load(Ordering::Relaxed) && !cut2.load(Ordering::SeqCst) {
                                match s_read.read(&mut buf) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        if c_write.write_all(&buf[..n]).is_err() {
                                            break;
                                        }
                                    }
                                    Err(e)
                                        if e.kind() == std::io::ErrorKind::WouldBlock
                                            || e.kind() == std::io::ErrorKind::TimedOut => {}
                                    Err(_) => break,
                                }
                            }
                            let _ = s_read.shutdown(std::net::Shutdown::Both);
                            let _ = c_write.shutdown(std::net::Shutdown::Both);
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for w in active_workers {
                let _ = w.join();
            }
        });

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

        let policy = ReconnectPolicy {
            initial_delay: Duration::from_millis(80),
            max_delay: Duration::from_millis(400),
            connect_timeout: Duration::from_secs(3),
        };
        let relay_uri_actor = relay_uri.clone();
        handle.spawn(async move {
            tokio::task::spawn_local(async move {
                let pa = Rc::new(RefCell::new(PA::default()));
                run_pulseaudio_actor_with_config(
                    cmd_rx,
                    Rc::clone(&pa),
                    Some(relay_uri_actor),
                    policy,
                )
                .await;
                verif_tx
                    .send((pa.borrow().cbs.len(), Rc::strong_count(&pa)))
                    .unwrap();
            });
        });

        let (widget_tx, widget_rx) = channel::channel();
        cmd_tx
            .send(PaCommand::Register {
                id: 1,
                cb: widget_tx,
                device: PulseAudioDevice::NamedSink("relay_sink".to_string()),
            })
            .unwrap();

        wait_for_vinfo(&widget_rx, Duration::from_secs(5), |v| {
            (v.vol - 0.35).abs() < 0.03
        });

        // Phase A: cut relay and immediately send rapid SetVol/SetMute commands
        // (reproduces Pending + Failed deferred-write crash on broken code).
        relay_enabled.store(false, Ordering::SeqCst);
        relay_cut.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(40));

        for vol in [0.5, 0.6, 0.7] {
            cmd_tx
                .send(PaCommand::SetVol {
                    device: PulseAudioDevice::NamedSink("relay_sink".to_string()),
                    vol,
                })
                .unwrap();
        }
        cmd_tx
            .send(PaCommand::SetMute {
                device: PulseAudioDevice::NamedSink("relay_sink".to_string()),
                mute: true,
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(120));

        // Re-enable relay and verify actor recovers cleanly and accepts control commands again.
        relay_cut.store(false, Ordering::SeqCst);
        relay_enabled.store(true, Ordering::SeqCst);

        run_pactl(
            &real_uri,
            &runtime_dir,
            &["set-sink-volume", "relay_sink", "60%"],
        );
        wait_for_vinfo(&widget_rx, Duration::from_secs(5), |v| {
            (v.vol - 0.60).abs() < 0.03
        });

        // Phase B: cut relay WITHOUT sending any control commands, verify automatic reconnect.
        relay_enabled.store(false, Ordering::SeqCst);
        relay_cut.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(120));
        relay_cut.store(false, Ordering::SeqCst);
        relay_enabled.store(true, Ordering::SeqCst);

        run_pactl(
            &real_uri,
            &runtime_dir,
            &["set-sink-volume", "relay_sink", "80%"],
        );
        wait_for_vinfo(&widget_rx, Duration::from_secs(5), |v| {
            (v.vol - 0.80).abs() < 0.03
        });

        // Verify control command works after reconnect.
        cmd_tx
            .send(PaCommand::SetMute {
                device: PulseAudioDevice::NamedSink("relay_sink".to_string()),
                mute: true,
            })
            .unwrap();
        wait_for_vinfo(&widget_rx, Duration::from_secs(5), |v| v.is_muted);

        drop(cmd_tx);
        let (remaining_cbs, strong_count) = verif_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(remaining_cbs, 1);
        assert_eq!(strong_count, 1);

        relay_stop.store(true, Ordering::Relaxed);
        relay_cut.store(true, Ordering::SeqCst);
        relay_thread.join().unwrap();
        done_tx.send(()).unwrap();
        backend_thread.join().unwrap();
    }
}
