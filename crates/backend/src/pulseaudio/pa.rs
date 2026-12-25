use std::{
    cell::RefCell,
    rc::{Rc, Weak},
    task::Poll,
    time::Duration,
};

use futures_util::FutureExt;
use libpulse_binding::{
    self as pulse,
    callbacks::ListResult,
    context::{
        introspect::{Introspector, ServerInfo, SinkInfo, SourceInfo},
        subscribe::{Facility, InterestMaskSet, Operation},
        Context, FlagSet, State,
    },
    volume::{ChannelVolumes, Volume},
};
use libpulse_tokio::TokioMain;
use tokio::sync::mpsc;

use crate::runtime::get_backend_runtime_handle;

use super::{PaCommand, PulseAudioDevice, ResolvedDevice, VInfo, PA};

const INITIAL_RECONNECT_DELAY: Duration = Duration::from_secs(1);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug)]
pub(super) struct ReconnectPolicy {
    pub(super) initial_delay: Duration,
    pub(super) max_delay: Duration,
    pub(super) connect_timeout: Duration,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            initial_delay: INITIAL_RECONNECT_DELAY,
            max_delay: MAX_RECONNECT_DELAY,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
        }
    }
}

impl ReconnectPolicy {
    fn next_delay(&self, current: Duration) -> Duration {
        current.saturating_mul(2).min(self.max_delay)
    }

    pub(super) fn on_disconnect(
        &self,
        current_backoff: Duration,
        was_ready: bool,
    ) -> (Duration, Duration) {
        if was_ready {
            (self.initial_delay, self.next_delay(self.initial_delay))
        } else {
            (current_backoff, self.next_delay(current_backoff))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MainloopEvent {
    Ticked,
    BecameReady,
    Disconnected(State),
    MainloopExited(pulse::def::Retval),
}

/// Evaluates one `TokioMain::tick` poll alongside live `Context` state.
///
/// `TokioMain::tick` does not return `Poll::Ready` when an `Item::Defer` callback
/// transitions `Context` to `Failed` / `Terminated` / `Ready`, so live state must
/// be checked even on `Poll::Pending`.
pub(super) fn evaluate_tick(
    tick_poll: Poll<Option<pulse::def::Retval>>,
    state: State,
    initialized: bool,
) -> Poll<MainloopEvent> {
    if let Poll::Ready(Some(retval)) = tick_poll {
        return Poll::Ready(MainloopEvent::MainloopExited(retval));
    }

    match state {
        State::Ready if !initialized => Poll::Ready(MainloopEvent::BecameReady),
        State::Failed | State::Terminated => Poll::Ready(MainloopEvent::Disconnected(state)),
        _ => match tick_poll {
            Poll::Ready(None) => Poll::Ready(MainloopEvent::Ticked),
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(_)) => unreachable!(),
        },
    }
}

fn is_context_ready(ctx: &Rc<RefCell<Context>>) -> bool {
    ctx.borrow().get_state() == State::Ready
}

fn ready_introspector(ctx: &Rc<RefCell<Context>>) -> Option<Introspector> {
    let ctx_ref = ctx.borrow();
    if ctx_ref.get_state() == State::Ready {
        Some(ctx_ref.introspect())
    } else {
        None
    }
}

fn get_avg_volume(cv: ChannelVolumes) -> f64 {
    cv.avg().0 as f64 / Volume::NORMAL.0 as f64
}

fn calculate_volume(channel_volumes: &mut ChannelVolumes, vol_percentage: f64) {
    let cv_len = channel_volumes.len();
    let v = Volume((vol_percentage * (Volume::NORMAL.0 as f64)) as u32);
    channel_volumes.set(cv_len, v);
}

fn drain_list<'a, T: 'a>(ls: ListResult<&'a T>) -> Option<&'a T> {
    match ls {
        ListResult::Item(res) => Some(res),
        ListResult::End => None,
        ListResult::Error => {
            log::error!("Error getting list result info");
            None
        }
    }
}

fn change_sink_vol(ctx: &Rc<RefCell<Context>>, name: &str, vol_percentage: f64) {
    let Some(ins) = ready_introspector(ctx) else {
        return;
    };
    let ctx_weak = Rc::downgrade(ctx);
    ins.get_sink_info_by_name(name, move |list| {
        if let Some(sink_info) = drain_list(list) {
            let index = sink_info.index;
            let mut channel_volumes = sink_info.volume;
            calculate_volume(&mut channel_volumes, vol_percentage);
            if let Some(mut ins) = ctx_weak.upgrade().and_then(|c| ready_introspector(&c)) {
                ins.set_sink_volume_by_index(index, &channel_volumes, None);
            }
        }
    });
}

fn change_source_vol(ctx: &Rc<RefCell<Context>>, name: &str, vol_percentage: f64) {
    let Some(ins) = ready_introspector(ctx) else {
        return;
    };
    let ctx_weak = Rc::downgrade(ctx);
    ins.get_source_info_by_name(name, move |list| {
        if let Some(source_info) = drain_list(list) {
            let index = source_info.index;
            let mut channel_volumes = source_info.volume;
            calculate_volume(&mut channel_volumes, vol_percentage);
            if let Some(mut ins) = ctx_weak.upgrade().and_then(|c| ready_introspector(&c)) {
                ins.set_source_volume_by_index(index, &channel_volumes, None);
            }
        }
    });
}

fn apply_vol(ctx: &Rc<RefCell<Context>>, target: ResolvedDevice, vol: f64) {
    match target {
        ResolvedDevice::Sink(name) => change_sink_vol(ctx, &name, vol),
        ResolvedDevice::Source(name) => change_source_vol(ctx, &name, vol),
    }
}

fn apply_mute(ctx: &Rc<RefCell<Context>>, target: ResolvedDevice, mute: bool) {
    let Some(mut ins) = ready_introspector(ctx) else {
        return;
    };
    match target {
        ResolvedDevice::Sink(name) => {
            ins.set_sink_mute_by_name(&name, mute, None);
        }
        ResolvedDevice::Source(name) => {
            ins.set_source_mute_by_name(&name, mute, None);
        }
    }
}

fn sink_cb(list_result: ListResult<&SinkInfo>, pa: &Rc<RefCell<PA>>, ctx: &Weak<RefCell<Context>>) {
    if !ctx.upgrade().is_some_and(|c| is_context_ready(&c)) {
        return;
    }
    if let Some(sink_info) = drain_list(list_result) {
        let Some(name) = sink_info.name.as_deref() else {
            return;
        };
        let avg = get_avg_volume(sink_info.volume);
        pa.borrow_mut().call(
            PulseAudioDevice::NamedSink(name.to_string()),
            VInfo {
                vol: avg,
                is_muted: sink_info.mute,
            },
        );
    }
}

fn source_cb(
    list_result: ListResult<&SourceInfo>,
    pa: &Rc<RefCell<PA>>,
    ctx: &Weak<RefCell<Context>>,
) {
    if !ctx.upgrade().is_some_and(|c| is_context_ready(&c)) {
        return;
    }
    if let Some(source_info) = drain_list(list_result) {
        let Some(name) = source_info.name.as_deref() else {
            return;
        };
        let avg = get_avg_volume(source_info.volume);
        pa.borrow_mut().call(
            PulseAudioDevice::NamedSource(name.to_string()),
            VInfo {
                vol: avg,
                is_muted: source_info.mute,
            },
        );
    }
}

fn server_cb(server_info: &ServerInfo, pa: &Rc<RefCell<PA>>, ctx: &Weak<RefCell<Context>>) {
    if !ctx.upgrade().is_some_and(|c| is_context_ready(&c)) {
        return;
    }

    let default_sink = server_info.default_sink_name.as_deref().map(str::to_string);
    let default_source = server_info
        .default_source_name
        .as_deref()
        .map(str::to_string);

    {
        let mut pa_mut = pa.borrow_mut();
        pa_mut.devices.default_sink = default_sink.clone();
        pa_mut.devices.default_source = default_source.clone();
    }

    if let Some(name) = default_sink {
        if let Some(ins) = ctx.upgrade().and_then(|c| ready_introspector(&c)) {
            let pa_cb = Rc::clone(pa);
            let ctx_cb = Weak::clone(ctx);
            ins.get_sink_info_by_name(&name, move |list| sink_cb(list, &pa_cb, &ctx_cb));
        }
    }

    if let Some(name) = default_source {
        if let Some(ins) = ctx.upgrade().and_then(|c| ready_introspector(&c)) {
            let pa_cb = Rc::clone(pa);
            let ctx_cb = Weak::clone(ctx);
            ins.get_source_info_by_name(&name, move |list| source_cb(list, &pa_cb, &ctx_cb));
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
    let Some(ins) = ctx.upgrade().and_then(|c| ready_introspector(&c)) else {
        return;
    };

    match facility {
        Facility::Sink => {
            let pa_cb = Rc::clone(pa);
            let ctx_cb = Weak::clone(ctx);
            ins.get_sink_info_by_index(index, move |list| sink_cb(list, &pa_cb, &ctx_cb));
        }
        Facility::Source => {
            let pa_cb = Rc::clone(pa);
            let ctx_cb = Weak::clone(ctx);
            ins.get_source_info_by_index(index, move |list| source_cb(list, &pa_cb, &ctx_cb));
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
    if ctx_mut.get_state() != State::Ready {
        return;
    }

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
    if let Some(ins) = ready_introspector(ctx) {
        let pa_cb = Rc::clone(pa);
        let ctx_weak = Rc::downgrade(ctx);
        ins.get_server_info(move |info| server_cb(info, &pa_cb, &ctx_weak));
    }
    if let Some(ins) = ready_introspector(ctx) {
        let pa_cb = Rc::clone(pa);
        let ctx_weak = Rc::downgrade(ctx);
        ins.get_sink_info_list(move |list| sink_cb(list, &pa_cb, &ctx_weak));
    }
    if let Some(ins) = ready_introspector(ctx) {
        let pa_cb = Rc::clone(pa);
        let ctx_weak = Rc::downgrade(ctx);
        ins.get_source_info_list(move |list| source_cb(list, &pa_cb, &ctx_weak));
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
            let Some(ctx) = active_ctx.filter(|c| is_context_ready(c)) else {
                log::debug!("PulseAudio context is not ready, ignoring set_vol");
                return;
            };
            let target = pa.borrow().resolve_device(device);
            if let Some(target) = target {
                apply_vol(ctx, target, vol);
            }
        }
        PaCommand::SetMute { device, mute } => {
            let Some(ctx) = active_ctx.filter(|c| is_context_ready(c)) else {
                log::debug!("PulseAudio context is not ready, ignoring set_mute");
                return;
            };
            let target = pa.borrow().resolve_device(device);
            if let Some(target) = target {
                apply_mute(ctx, target, mute);
            }
        }
    }
}

/// Owns a single PulseAudio `Context` and its `TokioMain`, guaranteeing teardown order.
struct ConnectionHandle {
    // Field order matches drop order: `ctx` is always dropped before `mainloop`.
    ctx: Option<Rc<RefCell<Context>>>,
    mainloop: TokioMain,
}

impl ConnectionHandle {
    fn new() -> Option<Self> {
        let mainloop = TokioMain::new();
        let context = Context::new(&mainloop, "Volume Monitor")?;
        Some(Self {
            ctx: Some(Rc::new(RefCell::new(context))),
            mainloop,
        })
    }

    fn ctx(&self) -> &Rc<RefCell<Context>> {
        self.ctx
            .as_ref()
            .expect("ConnectionHandle context is always present before drop")
    }
}

impl Drop for ConnectionHandle {
    fn drop(&mut self) {
        if let Some(ctx) = self.ctx.take() {
            {
                let mut ctx_mut = ctx.borrow_mut();
                ctx_mut.set_subscribe_callback(None);
                if !matches!(ctx_mut.get_state(), State::Unconnected | State::Terminated) {
                    ctx_mut.disconnect();
                }
            }
            debug_assert_eq!(Rc::strong_count(&ctx), 1);
            drop(ctx);
        }
        // Sweep dead mainloop items marked by pa_context_unref so C destroy callbacks run.
        let _ = std::future::poll_fn(|cx| self.mainloop.tick(cx)).now_or_never();
    }
}

enum SessionOutcome {
    ChannelClosed,
    Disconnected { was_ready: bool },
}

async fn run_connection_session(
    server: Option<&str>,
    connect_timeout: Duration,
    rx: &mut mpsc::UnboundedReceiver<PaCommand>,
    pa: &Rc<RefCell<PA>>,
) -> SessionOutcome {
    let Some(mut conn) = ConnectionHandle::new() else {
        log::error!("Failed to create PulseAudio context");
        return SessionOutcome::Disconnected { was_ready: false };
    };

    let connect_res = conn
        .ctx()
        .borrow_mut()
        .connect(server, FlagSet::NOFLAGS, None);
    if let Err(e) = connect_res {
        log::error!("Failed to connect context: {e}");
        return SessionOutcome::Disconnected { was_ready: false };
    }

    let connect_deadline = tokio::time::sleep(connect_timeout);
    tokio::pin!(connect_deadline);

    let mut initialized = false;
    loop {
        tokio::select! {
            event = std::future::poll_fn(|cx| {
                let tick_poll = conn.mainloop.tick(cx);
                let state = conn.ctx().borrow().get_state();
                evaluate_tick(tick_poll, state, initialized)
            }) => {
                match event {
                    MainloopEvent::Ticked => {}
                    MainloopEvent::BecameReady => {
                        initialized = true;
                        with_pulse_audio_connected(conn.ctx(), pa);
                    }
                    MainloopEvent::Disconnected(state) => {
                        log::error!("Pulse context {:?}, scheduling reconnect", state);
                        return SessionOutcome::Disconnected { was_ready: initialized };
                    }
                    MainloopEvent::MainloopExited(retval) => {
                        log::error!("Pulse mainloop exited with retval: {retval:?}");
                        return SessionOutcome::Disconnected { was_ready: initialized };
                    }
                }
            }
            _ = &mut connect_deadline, if !initialized => {
                log::warn!(
                    "PulseAudio connection timed out after {connect_timeout:?}, scheduling reconnect"
                );
                return SessionOutcome::Disconnected { was_ready: false };
            }
            cmd = rx.recv() => {
                match cmd {
                    Some(cmd) => {
                        let active_ctx = if initialized { Some(conn.ctx()) } else { None };
                        handle_command(cmd, pa, active_ctx);
                    }
                    None => return SessionOutcome::ChannelClosed,
                }
            }
        }
    }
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
        match run_connection_session(server.as_deref(), policy.connect_timeout, &mut rx, &pa).await
        {
            SessionOutcome::ChannelClosed => break,
            SessionOutcome::Disconnected { was_ready } => {
                pa.borrow_mut().reset_devices();
                let (delay, next_backoff) = policy.on_disconnect(backoff, was_ready);
                backoff = next_backoff;
                log::warn!("PulseAudio disconnected, retrying in {delay:?}");
                if !wait_for_reconnect(delay, &mut rx, &pa).await {
                    break;
                }
            }
        }
    }
}

async fn run_pulseaudio_actor(rx: mpsc::UnboundedReceiver<PaCommand>) {
    let pa = Rc::new(RefCell::new(PA::default()));
    run_pulseaudio_actor_with_config(rx, pa, None, ReconnectPolicy::default()).await;
}

pub(super) fn init_pulseaudio_subscriber(rx: mpsc::UnboundedReceiver<PaCommand>) {
    get_backend_runtime_handle().spawn(async move {
        tokio::task::spawn_local(run_pulseaudio_actor(rx));
    });
}
