use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};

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

fn handle_command(cmd: PaCommand, pa: &Rc<RefCell<PA>>, ctx: &Rc<RefCell<Context>>, ready: bool) {
    match cmd {
        PaCommand::Register { id, cb, device } => {
            pa.borrow_mut().add_cb(id, cb, device);
        }
        PaCommand::Unregister { id } => {
            pa.borrow_mut().remove_cb(id);
        }
        PaCommand::SetVol { device, vol } => {
            if !ready {
                log::debug!("PulseAudio context is not ready yet, ignoring set_vol");
                return;
            }
            let target = pa.borrow().resolve_device(device);
            if let Some(target) = target {
                change::apply_vol(ctx, target, vol);
            }
        }
        PaCommand::SetMute { device, mute } => {
            if !ready {
                log::debug!("PulseAudio context is not ready yet, ignoring set_mute");
                return;
            }
            let target = pa.borrow().resolve_device(device);
            if let Some(target) = target {
                change::apply_mute(ctx, target, mute);
            }
        }
    }
}

async fn run_pulseaudio_actor(mut rx: mpsc::UnboundedReceiver<PaCommand>) {
    // Declare mainloop before context so context drops while mainloop is still alive.
    let mut mainloop = TokioMain::new();
    let Some(context) = Context::new(&mainloop, "Volume Monitor") else {
        log::error!("Failed to create PulseAudio context");
        return;
    };
    let ctx = Rc::new(RefCell::new(context));
    if let Err(e) = ctx.borrow_mut().connect(None, FlagSet::NOFAIL, None) {
        log::error!("Failed to connect context: {e}");
        return;
    }

    let pa = Rc::new(RefCell::new(PA::new()));
    let mut ready = false;

    loop {
        tokio::select! {
            tick_res = std::future::poll_fn(|cx| mainloop.tick(cx)) => {
                if let Some(retval) = tick_res {
                    log::error!("Pulse mainloop exited with retval: {retval:?}");
                    break;
                }
                let state = ctx.borrow().get_state();
                match state {
                    pulse::context::State::Ready if !ready => {
                        ready = true;
                        with_pulse_audio_connected(&ctx, &pa);
                    }
                    pulse::context::State::Failed | pulse::context::State::Terminated => {
                        log::error!("Pulse context {:?}, not continuing", state);
                        break;
                    }
                    _ => {}
                }
            }
            cmd = rx.recv() => {
                match cmd {
                    Some(cmd) => handle_command(cmd, &pa, &ctx, ready),
                    None => break,
                }
            }
        }
    }

    ctx.borrow_mut().set_subscribe_callback(None);
    ctx.borrow_mut().disconnect();
}

pub(super) fn init_pulseaudio_subscriber(rx: mpsc::UnboundedReceiver<PaCommand>) {
    get_backend_runtime_handle().spawn(async move {
        tokio::task::spawn_local(run_pulseaudio_actor(rx));
    });
}
