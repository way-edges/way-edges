use std::{
    cell::RefCell,
    rc::{Rc, Weak},
    time::Duration,
};

use futures_util::FutureExt;
use libpulse_binding::{
    self as pulse,
    callbacks::ListResult,
    context::{
        introspect::{ServerInfo, SinkInfo, SourceInfo},
        subscribe::{Facility, InterestMaskSet, Operation},
        Context, FlagSet,
    },
    volume::{ChannelVolumes, Volume},
};
use libpulse_tokio::TokioMain;
use tokio::sync::mpsc;

use crate::runtime::get_backend_runtime_handle;

use super::{change, PaCommand, PA};

const INITIAL_RECONNECT_DELAY: Duration = Duration::from_secs(1);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug)]
pub(super) struct ReconnectPolicy {
    pub(super) initial_delay: Duration,
    pub(super) max_delay: Duration,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            initial_delay: INITIAL_RECONNECT_DELAY,
            max_delay: MAX_RECONNECT_DELAY,
        }
    }
}

impl ReconnectPolicy {
    pub(super) fn next_delay(&self, current: Duration) -> Duration {
        current.saturating_mul(2).min(self.max_delay)
    }
}

fn get_avg_volume(cv: ChannelVolumes) -> f64 {
    cv.avg().0 as f64 / Volume::NORMAL.0 as f64
}

#[derive(Debug, Hash, PartialEq, Eq, Clone)]
pub enum PulseAudioDevice {
    DefaultSink,
    DefaultSource,
    NamedSink(String),
    NamedSource(String),
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct VInfo {
    pub vol: f64,
    pub is_muted: bool,
}

pub(super) fn drain_list<'a, T: 'a>(ls: ListResult<&'a T>) -> Option<&'a T> {
    match ls {
        pulse::callbacks::ListResult::Item(res) => Some(res),
        pulse::callbacks::ListResult::End => None,
        pulse::callbacks::ListResult::Error => {
            log::error!("Error getting list result info");
            None
        }
    }
}

fn sink_cb(list_result: ListResult<&SinkInfo>, pa: &Rc<RefCell<PA>>) {
    if let Some(sink_info) = drain_list(list_result) {
        let avg = get_avg_volume(sink_info.volume);
        let desc = sink_info.name.clone().unwrap().to_string();
        pa.borrow_mut().call(
            PulseAudioDevice::NamedSink(desc),
            VInfo {
                vol: avg,
                is_muted: sink_info.mute,
            },
        );
    }
}

fn source_cb(list_result: ListResult<&SourceInfo>, pa: &Rc<RefCell<PA>>) {
    if let Some(source_info) = drain_list(list_result) {
        let avg = get_avg_volume(source_info.volume);
        let desc = source_info.name.clone().unwrap().to_string();

        pa.borrow_mut().call(
            PulseAudioDevice::NamedSource(desc),
            VInfo {
                vol: avg,
                is_muted: source_info.mute,
            },
        );
    }
}

fn server_cb(server_info: &ServerInfo, pa: &Rc<RefCell<PA>>, ctx: &Weak<RefCell<Context>>) {
    if let Some(name) = &server_info.default_sink_name {
        let name = name.to_string();
        pa.borrow_mut().set_default_sink(name.clone());
        if let Some(ctx) = ctx.upgrade() {
            let pa_cb = Rc::clone(pa);
            ctx.borrow()
                .introspect()
                .get_sink_info_by_name(&name, move |list| sink_cb(list, &pa_cb));
        }
    }

    if let Some(name) = &server_info.default_source_name {
        let name = name.to_string();
        pa.borrow_mut().set_default_source(name.clone());
        if let Some(ctx) = ctx.upgrade() {
            let pa_cb = Rc::clone(pa);
            ctx.borrow()
                .introspect()
                .get_source_info_by_name(&name, move |list| source_cb(list, &pa_cb));
        }
    }
}

fn subscribe_cb(
    facility: Option<Facility>,
    _: Option<Operation>,
    index: u32,
    pa: &Rc<RefCell<PA>>,
    ctx: &Weak<RefCell<Context>>,
) {
    let Some(facility) = facility else {
        return;
    };
    let Some(ctx_rc) = ctx.upgrade() else {
        return;
    };

    let ins = ctx_rc.borrow().introspect();
    match facility {
        Facility::Sink => {
            let pa_cb = Rc::clone(pa);
            ins.get_sink_info_by_index(index, move |list| sink_cb(list, &pa_cb));
        }
        Facility::Source => {
            let pa_cb = Rc::clone(pa);
            ins.get_source_info_by_index(index, move |list| source_cb(list, &pa_cb));
        }
        Facility::Server => {
            let pa_cb = Rc::clone(pa);
            let ctx_cb = Weak::clone(ctx);
            ins.get_server_info(move |info| server_cb(info, &pa_cb, &ctx_cb));
        }
        _ => {}
    }
}

fn setup_subscribe(ctx: &Rc<RefCell<Context>>, pa: &Rc<RefCell<PA>>) {
    let ctx_weak = Rc::downgrade(ctx);
    let pa_sub = Rc::clone(pa);
    let mut ctx_mut = ctx.borrow_mut();

    ctx_mut.subscribe(
        InterestMaskSet::SINK | InterestMaskSet::SOURCE | InterestMaskSet::SERVER,
        |s| {
            if !s {
                log::warn!("Fail to subscribe pulseaudio");
            }
        },
    );

    ctx_mut.set_subscribe_callback(Some(Box::new(move |facility, op, index| {
        subscribe_cb(facility, op, index, &pa_sub, &ctx_weak);
    })));
}

fn get_initial_data(ctx: &Rc<RefCell<Context>>, pa: &Rc<RefCell<PA>>) {
    let ins = ctx.borrow().introspect();
    {
        let pa_cb = Rc::clone(pa);
        let ctx_weak = Rc::downgrade(ctx);
        ins.get_server_info(move |info| server_cb(info, &pa_cb, &ctx_weak));
    }
    {
        let pa_cb = Rc::clone(pa);
        ins.get_sink_info_list(move |list| sink_cb(list, &pa_cb));
    }
    {
        let pa_cb = Rc::clone(pa);
        ins.get_source_info_list(move |list| source_cb(list, &pa_cb));
    }
}

fn with_pulse_audio_connected(ctx: &Rc<RefCell<Context>>, pa: &Rc<RefCell<PA>>) {
    log::debug!("start subscribe pulseaudio sink and source");
    setup_subscribe(ctx, pa);
    get_initial_data(ctx, pa);
}

pub(super) fn handle_command(
    cmd: PaCommand,
    pa: &Rc<RefCell<PA>>,
    active_ctx: Option<&Rc<RefCell<Context>>>,
) {
    match cmd {
        PaCommand::Register { id, cb, device } => {
            pa.borrow_mut().add_cb(id, cb, device);
        }
        PaCommand::Unregister { id } => {
            pa.borrow_mut().remove_cb(id);
        }
        PaCommand::SetVol { device, vol } => {
            let Some(ctx) = active_ctx else {
                log::debug!("PulseAudio context is not ready, ignoring set_vol");
                return;
            };
            let target = pa.borrow().resolve_device(device);
            if let Some(target) = target {
                change::apply_vol(ctx, target, vol);
            }
        }
        PaCommand::SetMute { device, mute } => {
            let Some(ctx) = active_ctx else {
                log::debug!("PulseAudio context is not ready, ignoring set_mute");
                return;
            };
            let target = pa.borrow().resolve_device(device);
            if let Some(target) = target {
                change::apply_mute(ctx, target, mute);
            }
        }
    }
}

enum SessionOutcome {
    ChannelClosed,
    Disconnected { was_ready: bool },
}

async fn run_connection_session(
    server: Option<&str>,
    rx: &mut mpsc::UnboundedReceiver<PaCommand>,
    pa: &Rc<RefCell<PA>>,
) -> SessionOutcome {
    // Declare mainloop before context so context drops while mainloop is still alive.
    let mut mainloop = TokioMain::new();
    let Some(context) = Context::new(&mainloop, "Volume Monitor") else {
        log::error!("Failed to create PulseAudio context");
        return SessionOutcome::Disconnected { was_ready: false };
    };
    let ctx = Rc::new(RefCell::new(context));
    let connect_res = ctx.borrow_mut().connect(server, FlagSet::NOFLAGS, None);
    if let Err(e) = connect_res {
        log::error!("Failed to connect context: {e}");
        drop(ctx);
        let _ = std::future::poll_fn(|cx| mainloop.tick(cx)).now_or_never();
        drop(mainloop);
        return SessionOutcome::Disconnected { was_ready: false };
    }

    let mut ready = false;
    let outcome = loop {
        tokio::select! {
            tick_res = std::future::poll_fn(|cx| mainloop.tick(cx)) => {
                if let Some(retval) = tick_res {
                    log::error!("Pulse mainloop exited with retval: {retval:?}");
                    break SessionOutcome::Disconnected { was_ready: ready };
                }
                let state = ctx.borrow().get_state();
                match state {
                    pulse::context::State::Ready if !ready => {
                        ready = true;
                        with_pulse_audio_connected(&ctx, pa);
                    }
                    pulse::context::State::Failed | pulse::context::State::Terminated => {
                        log::error!("Pulse context {:?}, scheduling reconnect", state);
                        break SessionOutcome::Disconnected { was_ready: ready };
                    }
                    _ => {}
                }
            }
            cmd = rx.recv() => {
                match cmd {
                    Some(cmd) => {
                        let active_ctx = if ready { Some(&ctx) } else { None };
                        handle_command(cmd, pa, active_ctx);
                    }
                    None => break SessionOutcome::ChannelClosed,
                }
            }
        }
    };

    // Release callback closures and disconnect before dropping Context and TokioMain.
    {
        let mut ctx_mut = ctx.borrow_mut();
        ctx_mut.set_subscribe_callback(None);
        ctx_mut.disconnect();
    }
    debug_assert_eq!(Rc::strong_count(&ctx), 1);
    drop(ctx);
    // Sweep dead mainloop items marked by pa_context_unref so destroy callbacks run cleanly.
    let _ = std::future::poll_fn(|cx| mainloop.tick(cx)).now_or_never();
    drop(mainloop);

    outcome
}

/// Wait for `delay` while continuing to handle Register/Unregister and ignoring control commands.
/// Returns `false` if the command channel has been closed.
pub(super) async fn wait_for_reconnect(
    delay: Duration,
    rx: &mut mpsc::UnboundedReceiver<PaCommand>,
    pa: &Rc<RefCell<PA>>,
) -> bool {
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);

    loop {
        tokio::select! {
            _ = &mut sleep => return true,
            cmd = rx.recv() => match cmd {
                Some(cmd) => handle_command(cmd, pa, None),
                None => return false,
            }
        }
    }
}

pub(super) async fn run_pulseaudio_actor_with_config(
    mut rx: mpsc::UnboundedReceiver<PaCommand>,
    pa: Rc<RefCell<PA>>,
    server: Option<String>,
    policy: ReconnectPolicy,
) {
    let mut backoff = policy.initial_delay;

    loop {
        match run_connection_session(server.as_deref(), &mut rx, &pa).await {
            SessionOutcome::ChannelClosed => break,
            SessionOutcome::Disconnected { was_ready } => {
                pa.borrow_mut().clear_runtime_state();
                let delay = if was_ready {
                    backoff = policy.next_delay(policy.initial_delay);
                    policy.initial_delay
                } else {
                    let current = backoff;
                    backoff = policy.next_delay(backoff);
                    current
                };
                log::warn!("PulseAudio disconnected, retrying in {delay:?}");
                if !wait_for_reconnect(delay, &mut rx, &pa).await {
                    break;
                }
            }
        }
    }
}

async fn run_pulseaudio_actor(rx: mpsc::UnboundedReceiver<PaCommand>) {
    let pa = Rc::new(RefCell::new(PA::new()));
    run_pulseaudio_actor_with_config(rx, pa, None, ReconnectPolicy::default()).await;
}

pub(super) fn init_pulseaudio_subscriber(rx: mpsc::UnboundedReceiver<PaCommand>) {
    get_backend_runtime_handle().spawn(async move {
        tokio::task::spawn_local(run_pulseaudio_actor(rx));
    });
}
