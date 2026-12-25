use std::sync::atomic::{AtomicPtr, Ordering};

use libpulse_binding::{
    self as pulse,
    callbacks::ListResult,
    context::{
        introspect::{ServerInfo, SinkInfo, SourceInfo},
        subscribe::{Facility, InterestMaskSet, Operation},
        Context, FlagSet,
    },
    proplist::Proplist,
    volume::{ChannelVolumes, Volume},
};

fn get_avg_volume(cv: ChannelVolumes) -> f64 {
    cv.avg().0 as f64 / Volume::NORMAL.0 as f64
}

fn resolve_device_label(proplist: &Proplist, description: Option<&str>, name: &str) -> String {
    proplist
        .get_str("node.nick")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            proplist
                .get_str("device.nick")
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            description
                .filter(|s| !s.trim().is_empty())
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| name.to_string())
}

fn set_default_sink(s: String) {
    get_pa().set_default_sink(s);
}
fn set_default_source(s: String) {
    get_pa().set_default_source(s);
}

#[derive(Debug, Hash, PartialEq, Eq, Clone)]
pub enum PulseAudioDevice {
    DefaultSink,
    DefaultSource,
    NamedSink(String),
    NamedSource(String),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VInfo {
    pub vol: f64,
    pub is_muted: bool,
    pub device_name: String,
    pub device_label: String,
    pub device_index: Option<usize>,
    pub device_count: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct DeviceRecord {
    pub index: u32,
    pub name: String,
    pub label: String,
    pub vol: f64,
    pub is_muted: bool,
    pub is_monitor: bool,
}

static CONTEXT: AtomicPtr<Context> = AtomicPtr::new(std::ptr::null_mut());

pub fn with_context<T>(f: impl FnOnce(&mut Context) -> T) -> T {
    let a = unsafe { CONTEXT.load(Ordering::Acquire).as_mut().unwrap() };
    f(a)
}

pub fn drain_list<'a, T: 'a>(ls: ListResult<&'a T>) -> Option<&'a T> {
    match ls {
        pulse::callbacks::ListResult::Item(res) => {
            return Some(res);
        }
        pulse::callbacks::ListResult::End => {}
        pulse::callbacks::ListResult::Error => {
            log::error!("Error getting list result info");
        }
    };
    None
}

use libpulse_tokio::TokioMain;

use crate::runtime::get_backend_runtime;

use super::get_pa;

pub fn sink_cb(list_result: ListResult<&SinkInfo>) {
    if let Some(sink_info) = drain_list(list_result) {
        let Some(name) = sink_info.name.as_deref() else {
            return;
        };
        let avg = get_avg_volume(sink_info.volume);
        let label =
            resolve_device_label(&sink_info.proplist, sink_info.description.as_deref(), name);
        get_pa().upsert_sink(DeviceRecord {
            index: sink_info.index,
            name: name.to_string(),
            label,
            vol: avg,
            is_muted: sink_info.mute,
            is_monitor: false,
        });
    };
}

pub fn source_cb(list_result: ListResult<&SourceInfo>) {
    if let Some(source_info) = drain_list(list_result) {
        let Some(name) = source_info.name.as_deref() else {
            return;
        };
        let avg = get_avg_volume(source_info.volume);
        let label = resolve_device_label(
            &source_info.proplist,
            source_info.description.as_deref(),
            name,
        );
        get_pa().upsert_source(DeviceRecord {
            index: source_info.index,
            name: name.to_string(),
            label,
            vol: avg,
            is_muted: source_info.mute,
            is_monitor: source_info.monitor_of_sink.is_some(),
        });
    };
}

fn server_cb(server_info: &ServerInfo) {
    if let Some(name) = &server_info.default_sink_name {
        set_default_sink(name.to_string());
        with_context(|ctx| {
            ctx.introspect().get_sink_info_by_name(name, sink_cb);
        });
    } else {
        get_pa().clear_default_sink();
    }

    if let Some(name) = &server_info.default_source_name {
        set_default_source(name.to_string());
        with_context(|ctx| {
            ctx.introspect().get_source_info_by_name(name, source_cb);
        });
    } else {
        get_pa().clear_default_source();
    }
}

pub fn subscribe_cb(facility: Option<Facility>, op: Option<Operation>, index: u32) {
    let Some(facility) = facility else {
        return;
    };

    if op == Some(Operation::Removed) {
        match facility {
            Facility::Sink => get_pa().remove_sink_by_index(index),
            Facility::Source => get_pa().remove_source_by_index(index),
            _ => {}
        }
        return;
    }

    with_context(|ctx| {
        let ins = ctx.introspect();
        match facility {
            Facility::Sink => {
                ins.get_sink_info_by_index(index, sink_cb);
            }
            Facility::Source => {
                ins.get_source_info_by_index(index, source_cb);
            }
            Facility::Server => {
                ins.get_server_info(server_cb);
            }
            _ => {}
        };
    });
}

fn setup_subscribe(ctx: &mut Context) {
    ctx.subscribe(
        InterestMaskSet::SINK | InterestMaskSet::SOURCE | InterestMaskSet::SERVER,
        move |s| {
            if !s {
                log::warn!("Fail to subscribe pulseaudio");
            }
        },
    );

    ctx.set_subscribe_callback(Some(Box::new(subscribe_cb)));
}

fn get_initial_data(ctx: &mut Context) {
    let ins = ctx.introspect();
    ins.get_server_info(server_cb);
    ins.get_sink_info_list(sink_cb);
    ins.get_source_info_list(source_cb);
}

fn with_pulse_audio_connected(ctx: &mut Context) {
    log::debug!("start subscribe pulseaudio sink and source");
    setup_subscribe(ctx);
    get_initial_data(ctx);
}

fn init_mainloop_and_context() -> (TokioMain, &'static mut Context) {
    let m = libpulse_tokio::TokioMain::new();
    let c = Context::new(&m, "Volume Monitor").expect("Failed to create context");
    CONTEXT.store(Box::into_raw(Box::new(c)), Ordering::Release);

    (m, unsafe {
        CONTEXT.load(Ordering::Acquire).as_mut().unwrap()
    })
}

pub fn init_pulseaudio_subscriber() {
    get_backend_runtime().spawn_local(async {
        let (mut m, ctx) = init_mainloop_and_context();

        ctx.connect(None, FlagSet::NOFAIL, None)
            .map_err(|e| format!("Failed to connect context: {e}"))
            .unwrap();

        match m.wait_for_ready(ctx).await {
            Ok(pulse::context::State::Ready) => {}
            Ok(c) => {
                log::error!("Pulse context {:?}, not continuing", c);
            }
            Err(_) => {
                log::error!("Pulse mainloop exited while waiting on context, not continuing");
            }
        }

        with_pulse_audio_connected(ctx);

        let res = m.run().await;

        log::error!("Pulse mainloop exited with retval: {res:?}");
    });
}
