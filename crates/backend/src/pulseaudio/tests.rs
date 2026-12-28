use std::{
    cell::RefCell,
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    task::Poll,
    thread::ThreadId,
    time::{Duration, Instant},
};

use calloop::channel;
use libpulse_binding::{
    context::{Context, State},
    def::Retval,
};
use libpulse_tokio::TokioMain;
use tokio::sync::mpsc;

use super::{
    pa::{
        evaluate_tick, handle_command, run_pulseaudio_actor_with_config, wait_for_reconnect,
        MainloopEvent, ReconnectPolicy,
    },
    AudioEvent, DeviceInfo, DeviceKind, PaCommand, VInfo, PA,
};

struct TestRuntime {
    handle: tokio::runtime::Handle,
    tid: ThreadId,
    done_tx: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TestRuntime {
    fn start() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            let tid = std::thread::current().id();
            let rt = tokio::runtime::LocalRuntime::new().unwrap();
            tx.send((rt.handle().clone(), tid)).unwrap();
            rt.block_on(async {
                let _ = done_rx.await;
            });
        });
        let (handle, tid) = rx.recv().unwrap();
        Self {
            handle,
            tid,
            done_tx: Some(done_tx),
            thread: Some(thread),
        }
    }
}

impl Drop for TestRuntime {
    fn drop(&mut self) {
        if let Some(tx) = self.done_tx.take() {
            let _ = tx.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn vinfo(vol: f64, is_muted: bool) -> VInfo {
    VInfo { vol, is_muted }
}

fn dev(name: &str, label: &str, device_index: Option<usize>, device_count: usize) -> DeviceInfo {
    DeviceInfo {
        name: name.to_string(),
        label: label.to_string(),
        device_index,
        device_count,
    }
}

#[test]
fn register_sends_initial_event_prunes_closed_and_unregister_stops_delivery() {
    let mut pa = PA::default();
    let v0 = vinfo(0.5, false);
    pa.update_device(DeviceKind::Sink, 1, "sink0", "Speakers", v0, false);
    pa.set_default(DeviceKind::Sink, Some("sink0"));

    // Cached device -> DeviceChanged immediately.
    let (tx_cached, rx_cached) = channel::channel();
    pa.add_cb(0, tx_cached, DeviceKind::Sink, None);
    assert_eq!(
        rx_cached.try_recv().unwrap(),
        AudioEvent::DeviceChanged {
            device: dev("sink0", "Speakers", Some(0), 1),
            volume: v0,
        }
    );

    // Missing device -> Unavailable, kept subscribed until it appears.
    let (tx_missing, rx_missing) = channel::channel();
    pa.add_cb(1, tx_missing, DeviceKind::Sink, Some("sink1".to_string()));
    assert_eq!(rx_missing.try_recv().unwrap(), AudioEvent::Unavailable);
    assert!(pa.subscriptions.contains_key(&1));

    // Dropped receiver is not retained on registration.
    let (tx_dead, rx_dead) = channel::channel();
    drop(rx_dead);
    pa.add_cb(2, tx_dead, DeviceKind::Sink, None);
    assert!(!pa.subscriptions.contains_key(&2));

    // Closed receiver is pruned during dispatch without panicking.
    let (tx_drop_later, rx_drop_later) = channel::channel();
    pa.add_cb(3, tx_drop_later, DeviceKind::Sink, None);
    let _ = rx_drop_later.try_recv();
    drop(rx_drop_later);

    let v1 = vinfo(0.6, true);
    pa.update_device(DeviceKind::Sink, 1, "sink0", "Speakers", v1, false);
    assert!(!pa.subscriptions.contains_key(&3));
    assert_eq!(rx_cached.try_recv().unwrap(), AudioEvent::VolumeChanged(v1));

    // Unregister stops delivery cleanly.
    pa.remove_cb(0);
    pa.update_device(
        DeviceKind::Sink,
        1,
        "sink0",
        "Speakers",
        vinfo(0.7, true),
        false,
    );
    assert!(rx_cached.try_recv().is_err());

    // Missing device appears -> DeviceChanged (never VolumeChanged first).
    let v_new = vinfo(0.4, false);
    pa.update_device(DeviceKind::Sink, 2, "sink1", "Headphones", v_new, false);
    assert_eq!(
        rx_missing.try_recv().unwrap(),
        AudioEvent::DeviceChanged {
            device: dev("sink1", "Headphones", None, 1),
            volume: v_new,
        }
    );
}

#[test]
fn volume_updates_emit_volume_changed_deduplicate_and_coalesce_metadata() {
    let mut pa = PA::default();
    pa.update_device(
        DeviceKind::Sink,
        1,
        "sink_a",
        "Speakers",
        vinfo(0.5, false),
        false,
    );
    pa.update_device(
        DeviceKind::Sink,
        2,
        "sink_b",
        "HDMI",
        vinfo(0.8, false),
        false,
    );
    pa.set_default(DeviceKind::Sink, Some("sink_a"));

    let (tx_a, rx_a) = channel::channel();
    let (tx_b, rx_b) = channel::channel();
    pa.add_cb(0, tx_a, DeviceKind::Sink, None);
    pa.add_cb(1, tx_b, DeviceKind::Sink, Some("sink_b".to_string()));
    let _ = rx_a.try_recv();
    let _ = rx_b.try_recv();

    // Volume-only update -> VolumeChanged only, unrelated device not notified.
    let v1 = vinfo(0.65, true);
    pa.update_device(DeviceKind::Sink, 1, "sink_a", "Speakers", v1, false);
    assert_eq!(rx_a.try_recv().unwrap(), AudioEvent::VolumeChanged(v1));
    assert!(rx_b.try_recv().is_err());

    // Non-default volume update -> default subscriber is not notified.
    pa.update_device(
        DeviceKind::Sink,
        2,
        "sink_b",
        "HDMI",
        vinfo(0.9, false),
        false,
    );
    assert!(rx_a.try_recv().is_err());
    assert_eq!(
        rx_b.try_recv().unwrap(),
        AudioEvent::VolumeChanged(vinfo(0.9, false))
    );

    // Duplicate update -> no event.
    pa.update_device(DeviceKind::Sink, 1, "sink_a", "Speakers", v1, false);
    assert!(rx_a.try_recv().is_err());

    // Metadata + volume change together -> single DeviceChanged, no extra VolumeChanged.
    let v2 = vinfo(0.9, false);
    pa.update_device(DeviceKind::Sink, 1, "sink_a", "USB DAC", v2, false);
    assert_eq!(
        rx_a.try_recv().unwrap(),
        AudioEvent::DeviceChanged {
            device: dev("sink_a", "USB DAC", Some(0), 2),
            volume: v2,
        }
    );
    assert!(rx_a.try_recv().is_err());
}

#[test]
fn default_subscription_follows_switches_while_fixed_and_other_kind_stay_isolated() {
    let mut pa = PA::default();
    let va = vinfo(0.3, false);
    let vb = vinfo(0.7, true);
    let vsrc = vinfo(0.5, false);
    pa.update_device(DeviceKind::Sink, 1, "sink_a", "Speakers", va, false);
    pa.update_device(DeviceKind::Sink, 2, "sink_b", "Headphones", vb, false);
    pa.update_device(DeviceKind::Source, 1, "src_a", "Mic", vsrc, false);
    pa.set_default(DeviceKind::Sink, Some("sink_a"));
    pa.set_default(DeviceKind::Source, Some("src_a"));

    let (tx_def, rx_def) = channel::channel();
    let (tx_fixed, rx_fixed) = channel::channel();
    let (tx_src, rx_src) = channel::channel();
    pa.add_cb(0, tx_def, DeviceKind::Sink, None);
    pa.add_cb(1, tx_fixed, DeviceKind::Sink, Some("sink_a".to_string()));
    pa.add_cb(2, tx_src, DeviceKind::Source, None);
    let _ = rx_def.try_recv();
    let _ = rx_fixed.try_recv();
    let _ = rx_src.try_recv();

    // Switching default sink notifies default sink sub only; fixed & source are untouched.
    assert!(!pa.set_default(DeviceKind::Sink, Some("sink_b")));
    assert_eq!(
        rx_def.try_recv().unwrap(),
        AudioEvent::DeviceChanged {
            device: dev("sink_b", "Headphones", Some(1), 2),
            volume: vb,
        }
    );
    assert!(rx_fixed.try_recv().is_err());
    assert!(rx_src.try_recv().is_err());

    // Repeating same default produces no event.
    assert!(!pa.set_default(DeviceKind::Sink, Some("sink_b")));
    assert!(rx_def.try_recv().is_err());

    // Volume change on new default delivers VolumeChanged to default sub only.
    let vb2 = vinfo(0.85, false);
    pa.update_device(DeviceKind::Sink, 2, "sink_b", "Headphones", vb2, false);
    assert_eq!(rx_def.try_recv().unwrap(), AudioEvent::VolumeChanged(vb2));
    assert!(rx_fixed.try_recv().is_err());

    // Switching default to an uncached device sends Unavailable and requests fetch.
    assert!(pa.set_default(DeviceKind::Sink, Some("sink_c")));
    assert_eq!(rx_def.try_recv().unwrap(), AudioEvent::Unavailable);

    // Clearing default while already unavailable does not send duplicate Unavailable.
    assert!(!pa.set_default(DeviceKind::Sink, None));
    assert!(rx_def.try_recv().is_err());

    // Setting default to uncached sink_c then receiving sink_c info sends DeviceChanged first.
    assert!(pa.set_default(DeviceKind::Sink, Some("sink_c")));
    assert!(rx_def.try_recv().is_err());
    let vc = vinfo(0.25, false);
    pa.update_device(DeviceKind::Sink, 3, "sink_c", "Bluetooth", vc, false);
    assert_eq!(
        rx_def.try_recv().unwrap(),
        AudioEvent::DeviceChanged {
            device: dev("sink_c", "Bluetooth", Some(2), 3),
            volume: vc,
        }
    );
}

#[test]
fn removal_and_disconnect_emit_unavailable_and_recover_without_stale_cache() {
    let mut pa = PA::default();
    let va = vinfo(0.5, false);
    pa.update_device(DeviceKind::Sink, 1, "sink_a", "Speakers", va, false);
    pa.update_device(
        DeviceKind::Sink,
        2,
        "sink_b",
        "HDMI",
        vinfo(0.4, false),
        false,
    );
    pa.set_default(DeviceKind::Sink, Some("sink_a"));

    let (tx_def, rx_def) = channel::channel();
    let (tx_b, rx_b) = channel::channel();
    pa.add_cb(0, tx_def, DeviceKind::Sink, None);
    pa.add_cb(1, tx_b, DeviceKind::Sink, Some("sink_b".to_string()));
    let _ = rx_def.try_recv();
    let _ = rx_b.try_recv();

    // Removing non-default sink_b emits Unavailable to sink_b and updates default's device_count.
    pa.remove_device(DeviceKind::Sink, 2);
    assert_eq!(rx_b.try_recv().unwrap(), AudioEvent::Unavailable);
    assert_eq!(
        rx_def.try_recv().unwrap(),
        AudioEvent::DeviceChanged {
            device: dev("sink_a", "Speakers", Some(0), 1),
            volume: va,
        }
    );

    // sink_b reappearing sends DeviceChanged to sink_b and updates default's device_count back to 2.
    let vb_new = vinfo(0.6, true);
    pa.update_device(DeviceKind::Sink, 20, "sink_b", "HDMI", vb_new, false);
    assert_eq!(
        rx_b.try_recv().unwrap(),
        AudioEvent::DeviceChanged {
            device: dev("sink_b", "HDMI", None, 1),
            volume: vb_new,
        }
    );
    assert_eq!(
        rx_def.try_recv().unwrap(),
        AudioEvent::DeviceChanged {
            device: dev("sink_a", "Speakers", Some(0), 2),
            volume: va,
        }
    );

    // Removing default sink clears default and emits Unavailable.
    pa.remove_device(DeviceKind::Sink, 1);
    assert_eq!(rx_def.try_recv().unwrap(), AudioEvent::Unavailable);
    assert!(rx_b.try_recv().is_err());

    // Disconnect sends Unavailable only to currently-active subs (sink_b), not already-unavailable default.
    pa.on_disconnect();
    assert_eq!(rx_b.try_recv().unwrap(), AudioEvent::Unavailable);
    assert!(rx_def.try_recv().is_err());

    // Repeated disconnect while already empty does not spam Unavailable.
    pa.on_disconnect();
    assert!(rx_b.try_recv().is_err());

    // Widget registered while disconnected receives Unavailable (no stale cache).
    let (tx_new, rx_new) = channel::channel();
    pa.add_cb(2, tx_new, DeviceKind::Sink, None);
    assert_eq!(rx_new.try_recv().unwrap(), AudioEvent::Unavailable);

    // Reconnect populates fresh state and recovers both existing and newly registered subs.
    let v_rec = vinfo(0.9, false);
    pa.update_device(DeviceKind::Sink, 5, "sink_new", "USB", v_rec, false);
    pa.set_default(DeviceKind::Sink, Some("sink_new"));
    let expected = AudioEvent::DeviceChanged {
        device: dev("sink_new", "USB", Some(0), 1),
        volume: v_rec,
    };
    assert_eq!(rx_def.try_recv().unwrap(), expected);
    assert_eq!(rx_new.try_recv().unwrap(), expected);
}

#[test]
fn rapid_and_roundtrip_switches_track_pending_seq_and_exclude_monitors() {
    let mut pa = PA::default();
    pa.update_device(DeviceKind::Sink, 1, "a", "A", vinfo(0.3, false), false);
    pa.update_device(DeviceKind::Sink, 2, "b", "B", vinfo(0.5, false), false);
    pa.update_device(DeviceKind::Sink, 3, "c", "C", vinfo(0.7, false), false);
    pa.set_default(DeviceKind::Sink, Some("a"));

    // Two switches before PulseAudio acknowledges the first: a -> b -> c.
    let (seq1, t1) = pa.advance_switch_target(DeviceKind::Sink).unwrap();
    let (seq2, t2) = pa.advance_switch_target(DeviceKind::Sink).unwrap();
    assert_eq!(t1, "b");
    assert_eq!(t2, "c");

    // Older completion must not clobber newer pending target "c".
    pa.finish_pending_switch(DeviceKind::Sink, seq1, true);
    pa.set_default(DeviceKind::Sink, Some("b"));
    let (seq3, t3) = pa.advance_switch_target(DeviceKind::Sink).unwrap();
    assert_eq!(t3, "a");

    pa.finish_pending_switch(DeviceKind::Sink, seq2, true);
    assert!(pa.sinks.pending_switch.is_some());
    pa.finish_pending_switch(DeviceKind::Sink, seq3, true);
    assert_eq!(pa.sinks.pending_switch, None);

    // Roundtrip switch a -> b -> a followed by external switch to b.
    let (r1, rt1) = pa.advance_switch_target(DeviceKind::Sink).unwrap();
    let (r2, rt2) = pa.advance_switch_target(DeviceKind::Sink).unwrap();
    assert_eq!(rt1, "b");
    assert_eq!(rt2, "c");
    pa.finish_pending_switch(DeviceKind::Sink, r1, true);
    pa.finish_pending_switch(DeviceKind::Sink, r2, true);
    assert_eq!(pa.sinks.pending_switch, None);
    pa.set_default(DeviceKind::Sink, Some("b"));
    let (_r3, rt3) = pa.advance_switch_target(DeviceKind::Sink).unwrap();
    assert_eq!(rt3, "c");
}

#[test]
fn monitor_source_default_does_not_highlight_real_microphone_and_preserves_mute() {
    let mut pa = PA::default();
    let (tx, rx) = channel::channel();
    pa.add_cb(0, tx, DeviceKind::Source, None);
    assert_eq!(rx.try_recv().unwrap(), AudioEvent::Unavailable);

    pa.update_device(
        DeviceKind::Source,
        1,
        "mic_a",
        "Mic A",
        vinfo(0.6, true),
        false,
    );
    pa.update_device(
        DeviceKind::Source,
        2,
        "mic_b",
        "Mic B",
        vinfo(0.8, false),
        false,
    );
    pa.update_device(
        DeviceKind::Source,
        3,
        "sink_monitor",
        "Monitor of Speakers",
        vinfo(0.4, true),
        true,
    );
    pa.set_default(DeviceKind::Source, Some("sink_monitor"));

    assert_eq!(
        rx.try_recv().unwrap(),
        AudioEvent::DeviceChanged {
            device: dev("sink_monitor", "Monitor of Speakers", None, 2),
            volume: vinfo(0.4, true),
        }
    );

    // Switching from monitor targets first real mic; monitor is excluded from cycle.
    let (seq1, next1) = pa.advance_switch_target(DeviceKind::Source).unwrap();
    assert_eq!(next1, "mic_a");
    pa.finish_pending_switch(DeviceKind::Source, seq1, true);
    assert_eq!(
        rx.try_recv().unwrap(),
        AudioEvent::DeviceChanged {
            device: dev("mic_a", "Mic A", Some(0), 2),
            volume: vinfo(0.6, true),
        }
    );

    // Next switch goes mic_a -> mic_b; each device retains its own mute state.
    let (seq2, next2) = pa.advance_switch_target(DeviceKind::Source).unwrap();
    assert_eq!(next2, "mic_b");
    pa.finish_pending_switch(DeviceKind::Source, seq2, true);
    assert_eq!(
        rx.try_recv().unwrap(),
        AudioEvent::DeviceChanged {
            device: dev("mic_b", "Mic B", Some(1), 2),
            volume: vinfo(0.8, false),
        }
    );

    // Next switch wraps mic_b -> mic_a (skipping monitor).
    let (seq3, next3) = pa.advance_switch_target(DeviceKind::Source).unwrap();
    assert_eq!(next3, "mic_a");
    pa.finish_pending_switch(DeviceKind::Source, seq3, true);
    assert_eq!(
        rx.try_recv().unwrap(),
        AudioEvent::DeviceChanged {
            device: dev("mic_a", "Mic A", Some(0), 2),
            volume: vinfo(0.6, true),
        }
    );

    // Explicit monitor subscription reports device_index: None, device_count: 1.
    let (tx_mon, rx_mon) = channel::channel();
    pa.add_cb(
        1,
        tx_mon,
        DeviceKind::Source,
        Some("sink_monitor".to_string()),
    );
    assert_eq!(
        rx_mon.try_recv().unwrap(),
        AudioEvent::DeviceChanged {
            device: dev("sink_monitor", "Monitor of Speakers", None, 1),
            volume: vinfo(0.4, true),
        }
    );
}

#[test]
fn evaluate_tick_handles_pending_failures_ready_once_and_mainloop_exit() {
    assert_eq!(
        evaluate_tick(Poll::Pending, State::Failed, true),
        Poll::Ready(MainloopEvent::Disconnected(State::Failed))
    );
    assert_eq!(
        evaluate_tick(Poll::Pending, State::Terminated, true),
        Poll::Ready(MainloopEvent::Disconnected(State::Terminated))
    );
    assert_eq!(
        evaluate_tick(Poll::Pending, State::Ready, false),
        Poll::Ready(MainloopEvent::BecameReady)
    );
    assert_eq!(
        evaluate_tick(Poll::Ready(None), State::Ready, false),
        Poll::Ready(MainloopEvent::BecameReady)
    );
    // Initialized + Ready + Pending must stay Pending (no busy loop).
    assert_eq!(
        evaluate_tick(Poll::Pending, State::Ready, true),
        Poll::Pending
    );
    assert_eq!(
        evaluate_tick(Poll::Pending, State::Connecting, false),
        Poll::Pending
    );
    assert_eq!(
        evaluate_tick(Poll::Ready(None), State::Ready, true),
        Poll::Ready(MainloopEvent::Ticked)
    );
    assert_eq!(
        evaluate_tick(Poll::Ready(Some(Retval(7))), State::Ready, true),
        Poll::Ready(MainloopEvent::MainloopExited(Retval(7)))
    );
}

#[test]
fn reconnect_policy_backoff_caps_at_30s_and_resets_after_ready() {
    let policy = ReconnectPolicy::default();
    let mut backoff = policy.initial_delay;
    for secs in [1, 2, 4, 8, 16, 30, 30] {
        let (delay, next) = policy.on_disconnect(backoff, false);
        assert_eq!(delay, Duration::from_secs(secs));
        backoff = next;
    }

    let (delay_after_ready, next) = policy.on_disconnect(backoff, true);
    assert_eq!(delay_after_ready, Duration::from_secs(1));
    let (delay_next_fail, _) = policy.on_disconnect(next, false);
    assert_eq!(delay_next_fail, Duration::from_secs(2));
}

#[test]
fn handle_command_ignores_controls_on_non_ready_or_unknown_device_without_panicking() {
    let rt = tokio::runtime::LocalRuntime::new().unwrap();
    rt.block_on(async {
        let mainloop = TokioMain::new();
        let ctx = Rc::new(RefCell::new(
            Context::new(&mainloop, "NonReadyTest").expect("create context"),
        ));
        let pa = Rc::new(RefCell::new(PA::default()));
        pa.borrow_mut().update_device(
            DeviceKind::Sink,
            1,
            "sink0",
            "Speakers",
            vinfo(0.5, false),
            false,
        );

        // Context is Unconnected (not Ready) -> must not call into libpulse Operation::from_raw.
        for name in ["sink0", "missing", "", "invalid\0name"] {
            handle_command(
                PaCommand::SetVol {
                    kind: DeviceKind::Sink,
                    name: name.to_string(),
                    vol: 0.5,
                },
                &pa,
                Some(&ctx),
            );
            handle_command(
                PaCommand::SetMute {
                    kind: DeviceKind::Sink,
                    name: name.to_string(),
                    mute: true,
                },
                &pa,
                Some(&ctx),
            );
        }
        handle_command(
            PaCommand::SwitchNext {
                kind: DeviceKind::Sink,
            },
            &pa,
            Some(&ctx),
        );
        assert!(!pa.borrow().has_device(DeviceKind::Sink, "missing"));
        assert!(!pa.borrow().has_device(DeviceKind::Sink, "invalid\0name"));

        drop(ctx);
        drop(mainloop);
    });
}

#[test]
fn wait_for_reconnect_handles_register_unregister_and_ignores_controls() {
    let rt = tokio::runtime::LocalRuntime::new().unwrap();
    rt.block_on(async {
        let pa = Rc::new(RefCell::new(PA::default()));
        let (tx, mut rx) = mpsc::unbounded_channel();

        let (cb_tx0, _cb_rx0) = channel::channel();
        let (cb_tx1, _cb_rx1) = channel::channel();
        tx.send(PaCommand::Register {
            id: 0,
            cb: cb_tx0,
            kind: DeviceKind::Sink,
            name: None,
        })
        .unwrap();
        tx.send(PaCommand::Register {
            id: 1,
            cb: cb_tx1,
            kind: DeviceKind::Source,
            name: None,
        })
        .unwrap();
        tx.send(PaCommand::SetVol {
            kind: DeviceKind::Sink,
            name: "sink0".to_string(),
            vol: 0.3,
        })
        .unwrap();
        tx.send(PaCommand::SetMute {
            kind: DeviceKind::Sink,
            name: "sink0".to_string(),
            mute: true,
        })
        .unwrap();
        tx.send(PaCommand::Unregister { id: 0 }).unwrap();

        assert!(wait_for_reconnect(Duration::from_millis(30), &mut rx, &pa).await);
        assert!(!pa.borrow().subscriptions.contains_key(&0));
        assert!(pa.borrow().subscriptions.contains_key(&1));
        assert!(rx.try_recv().is_err());

        drop(tx);
        assert!(!wait_for_reconnect(Duration::from_secs(5), &mut rx, &pa).await);
    });
}

#[test]
fn disconnected_actor_handles_concurrent_reloads_without_leaks() {
    let runtime = TestRuntime::start();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<PaCommand>();
    let (verif_tx, verif_rx) = std::sync::mpsc::channel();

    let fake_socket = format!(
        "unix:/tmp/way-edges-nonexistent-pa-{}/native",
        std::process::id()
    );
    let policy = ReconnectPolicy {
        initial_delay: Duration::from_millis(20),
        max_delay: Duration::from_millis(60),
        connect_timeout: Duration::from_millis(200),
    };
    let backend_tid = runtime.tid;
    runtime.handle.spawn(async move {
        tokio::task::spawn_local(async move {
            assert_eq!(std::thread::current().id(), backend_tid);
            let pa = Rc::new(RefCell::new(PA::default()));
            run_pulseaudio_actor_with_config(cmd_rx, Rc::clone(&pa), Some(fake_socket), policy)
                .await;
            verif_tx
                .send((pa.borrow().subscriptions.len(), Rc::strong_count(&pa)))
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
                    kind: DeviceKind::Sink,
                    name: None,
                })
                .unwrap();
                tx.send(PaCommand::SetVol {
                    kind: DeviceKind::Sink,
                    name: "sink0".to_string(),
                    vol: 0.5,
                })
                .unwrap();
                tx.send(PaCommand::SetMute {
                    kind: DeviceKind::Sink,
                    name: "sink0".to_string(),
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

    let (remaining_subs, strong_count) = verif_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(remaining_subs, 0);
    assert_eq!(strong_count, 1);
}

#[test]
fn connect_timeout_retries_and_processes_commands_while_stalled() {
    let sock_path =
        std::env::temp_dir().join(format!("way-edges-pa-timeout-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind stall listener");
    listener.set_nonblocking(true).unwrap();

    let accept_count = Arc::new(AtomicUsize::new(0));
    let stop_server = Arc::new(AtomicBool::new(false));
    let accept_bg = Arc::clone(&accept_count);
    let stop_bg = Arc::clone(&stop_server);
    let server_thread = std::thread::spawn(move || {
        let mut held = Vec::new();
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    accept_bg.fetch_add(1, Ordering::SeqCst);
                    held.push(stream);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let runtime = TestRuntime::start();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<PaCommand>();
    let (verif_tx, verif_rx) = std::sync::mpsc::channel();

    let server_uri = format!("unix:{}", sock_path.display());
    let policy = ReconnectPolicy {
        initial_delay: Duration::from_millis(30),
        max_delay: Duration::from_millis(60),
        connect_timeout: Duration::from_millis(80),
    };
    runtime.handle.spawn(async move {
        tokio::task::spawn_local(async move {
            let pa = Rc::new(RefCell::new(PA::default()));
            run_pulseaudio_actor_with_config(cmd_rx, Rc::clone(&pa), Some(server_uri), policy)
                .await;
            verif_tx
                .send((pa.borrow().subscriptions.len(), Rc::strong_count(&pa)))
                .unwrap();
        });
    });

    for id in 0..10 {
        let (tx, _rx) = channel::channel();
        cmd_tx
            .send(PaCommand::Register {
                id,
                cb: tx,
                kind: DeviceKind::Sink,
                name: None,
            })
            .unwrap();
        cmd_tx
            .send(PaCommand::SetVol {
                kind: DeviceKind::Sink,
                name: "sink0".to_string(),
                vol: 0.4,
            })
            .unwrap();
        cmd_tx.send(PaCommand::Unregister { id }).unwrap();
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    while accept_count.load(Ordering::SeqCst) < 2 {
        assert!(Instant::now() < deadline, "timed out waiting for retry");
        std::thread::sleep(Duration::from_millis(10));
    }

    drop(cmd_tx);
    let (remaining_subs, strong_count) = verif_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(remaining_subs, 0);
    assert_eq!(strong_count, 1);

    stop_server.store(true, Ordering::Relaxed);
    server_thread.join().unwrap();
    let _ = std::fs::remove_file(&sock_path);
}

// ============================================================================
// Isolated PipeWire-Pulse integration test (never touches host audio service)
// ============================================================================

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

fn spawn_pipewire(runtime_dir: &Path) -> ChildGuard {
    ChildGuard(Some(
        Command::new("pipewire")
            .args(["-c", "/usr/share/pipewire/pipewire.conf"])
            .env("XDG_RUNTIME_DIR", runtime_dir)
            .env("PIPEWIRE_RUNTIME_DIR", runtime_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn pipewire"),
    ))
}

fn spawn_pipewire_pulse(runtime_dir: &Path) -> ChildGuard {
    ChildGuard(Some(
        Command::new("pipewire-pulse")
            .env("XDG_RUNTIME_DIR", runtime_dir)
            .env("PIPEWIRE_RUNTIME_DIR", runtime_dir)
            .env("PULSE_RUNTIME_PATH", runtime_dir.join("pulse"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn pipewire-pulse"),
    ))
}

fn wait_for_socket(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for {}", path.display());
}

fn wait_for_pactl(socket_uri: &str, runtime_dir: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if Command::new("pactl")
            .arg("info")
            .env("XDG_RUNTIME_DIR", runtime_dir)
            .env("PULSE_SERVER", socket_uri)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("isolated pipewire-pulse did not become ready in time");
}

fn run_pactl(socket_uri: &str, runtime_dir: &Path, args: &[&str]) {
    let status = Command::new("pactl")
        .args(args)
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env("PULSE_SERVER", socket_uri)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("execute pactl");
    assert!(status.success(), "pactl {args:?} failed");
}

fn wait_for_event(
    rx: &channel::Channel<AudioEvent>,
    timeout: Duration,
    pred: impl Fn(&AudioEvent) -> bool,
) -> AudioEvent {
    let deadline = Instant::now() + timeout;
    let mut last = None;
    while Instant::now() < deadline {
        while let Ok(ev) = rx.try_recv() {
            if pred(&ev) {
                return ev;
            }
            last = Some(ev);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for AudioEvent; last seen: {last:?}");
}

#[test]
#[ignore = "requires pipewire, pipewire-pulse, and pactl"]
fn isolated_pipewire_startup_restart_and_reload_reconnect() {
    let runtime_dir =
        std::env::temp_dir().join(format!("way-edges-pa-iso-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&runtime_dir);
    std::fs::create_dir_all(runtime_dir.join("pulse")).unwrap();
    let _dir_guard = TempDirGuard(runtime_dir.clone());

    let socket_uri = format!("unix:{}", runtime_dir.join("pulse/native").display());
    let runtime = TestRuntime::start();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<PaCommand>();
    let (verif_tx, verif_rx) = std::sync::mpsc::channel();

    let server_uri = socket_uri.clone();
    let policy = ReconnectPolicy {
        initial_delay: Duration::from_millis(100),
        max_delay: Duration::from_millis(500),
        connect_timeout: Duration::from_secs(3),
    };
    runtime.handle.spawn(async move {
        tokio::task::spawn_local(async move {
            let pa = Rc::new(RefCell::new(PA::default()));
            run_pulseaudio_actor_with_config(cmd_rx, Rc::clone(&pa), Some(server_uri), policy)
                .await;
            verif_tx
                .send((pa.borrow().subscriptions.len(), Rc::strong_count(&pa)))
                .unwrap();
        });
    });

    // 1. Register before server exists -> Unavailable; reload while disconnected.
    let (widget_tx, widget_rx) = channel::channel();
    cmd_tx
        .send(PaCommand::Register {
            id: 1,
            cb: widget_tx,
            kind: DeviceKind::Sink,
            name: Some("test_sink".to_string()),
        })
        .unwrap();
    wait_for_event(&widget_rx, Duration::from_secs(2), |e| {
        matches!(e, AudioEvent::Unavailable)
    });

    for id in 10..20 {
        let (tmp_tx, _tmp_rx) = channel::channel();
        cmd_tx
            .send(PaCommand::Register {
                id,
                cb: tmp_tx,
                kind: DeviceKind::Sink,
                name: None,
            })
            .unwrap();
        cmd_tx
            .send(PaCommand::SetVol {
                kind: DeviceKind::Sink,
                name: "test_sink".to_string(),
                vol: 0.2,
            })
            .unwrap();
        cmd_tx.send(PaCommand::Unregister { id }).unwrap();
    }

    // Start isolated pipewire + pipewire-pulse and create test_sink.
    let mut pw_guard = spawn_pipewire(&runtime_dir);
    wait_for_socket(&runtime_dir.join("pipewire-0"), Duration::from_secs(3));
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

    // Must connect automatically and deliver DeviceChanged, then VolumeChanged on updates.
    wait_for_event(&widget_rx, Duration::from_secs(5), |e| match e {
        AudioEvent::DeviceChanged { device, volume } => {
            device.name == "test_sink" && (volume.vol - 0.42).abs() < 0.03 && volume.is_muted
        }
        AudioEvent::VolumeChanged(v) => (v.vol - 0.42).abs() < 0.03 && v.is_muted,
        AudioEvent::Unavailable => false,
    });

    run_pactl(
        &socket_uri,
        &runtime_dir,
        &["set-sink-volume", "test_sink", "55%"],
    );
    wait_for_event(
        &widget_rx,
        Duration::from_secs(5),
        |e| matches!(e, AudioEvent::VolumeChanged(v) if (v.vol - 0.55).abs() < 0.03),
    );

    // 2. Kill pipewire-pulse -> Unavailable; reload & send ignored controls while disconnected.
    pwp_guard.kill_and_wait();
    wait_for_event(&widget_rx, Duration::from_secs(5), |e| {
        matches!(e, AudioEvent::Unavailable)
    });
    for id in 100..115 {
        let (tmp_tx, _tmp_rx) = channel::channel();
        cmd_tx
            .send(PaCommand::Register {
                id,
                cb: tmp_tx,
                kind: DeviceKind::Sink,
                name: Some("test_sink".to_string()),
            })
            .unwrap();
        cmd_tx
            .send(PaCommand::SetMute {
                kind: DeviceKind::Sink,
                name: "test_sink".to_string(),
                mute: true,
            })
            .unwrap();
        cmd_tx.send(PaCommand::Unregister { id }).unwrap();
    }

    // 3. Restart pipewire-pulse -> automatic reconnect with DeviceChanged + working controls.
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

    wait_for_event(&widget_rx, Duration::from_secs(5), |e| match e {
        AudioEvent::DeviceChanged { device, volume } => {
            device.name == "test_sink" && (volume.vol - 0.75).abs() < 0.03 && !volume.is_muted
        }
        AudioEvent::VolumeChanged(v) => (v.vol - 0.75).abs() < 0.03 && !v.is_muted,
        AudioEvent::Unavailable => false,
    });

    // Control command by concrete device name works after reconnect.
    cmd_tx
        .send(PaCommand::SetMute {
            kind: DeviceKind::Sink,
            name: "test_sink".to_string(),
            mute: true,
        })
        .unwrap();
    wait_for_event(
        &widget_rx,
        Duration::from_secs(5),
        |e| matches!(e, AudioEvent::VolumeChanged(v) if v.is_muted),
    );

    drop(cmd_tx);
    let (remaining_subs, strong_count) = verif_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(remaining_subs, 1);
    assert_eq!(strong_count, 1);

    pwp_guard.kill_and_wait();
    pw_guard.kill_and_wait();
}
