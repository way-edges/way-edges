use std::{cell::RefCell, rc::Rc};

use libpulse_binding::{
    context::Context,
    volume::{ChannelVolumes, Volume},
};

use crate::runtime::get_backend_runtime_handle;

use super::{pa, send_command_if_inited, PaCommand, PulseAudioDevice, ResolvedDevice};

fn calculate_volume(channel_volumes: &mut ChannelVolumes, vol_percentage: f64) {
    let cv_len = channel_volumes.len();
    let v = Volume((vol_percentage * (Volume::NORMAL.0 as f64)) as u32);
    channel_volumes.set(cv_len, v);
}

fn change_sink_vol(ctx: &Rc<RefCell<Context>>, name: &str, vol_percentage: f64) {
    let Some(ins) = pa::ready_introspector(ctx) else {
        return;
    };
    let ctx_weak = Rc::downgrade(ctx);
    ins.get_sink_info_by_name(name, move |list| {
        if let Some(sink_info) = pa::drain_list(list) {
            let index = sink_info.index;
            let mut channel_volumes = sink_info.volume;
            calculate_volume(&mut channel_volumes, vol_percentage);
            if let Some(mut ins) = ctx_weak.upgrade().and_then(|c| pa::ready_introspector(&c)) {
                ins.set_sink_volume_by_index(index, &channel_volumes, None);
            }
        }
    });
}

fn change_source_vol(ctx: &Rc<RefCell<Context>>, name: &str, vol_percentage: f64) {
    let Some(ins) = pa::ready_introspector(ctx) else {
        return;
    };
    let ctx_weak = Rc::downgrade(ctx);
    ins.get_source_info_by_name(name, move |list| {
        if let Some(source_info) = pa::drain_list(list) {
            let index = source_info.index;
            let mut channel_volumes = source_info.volume;
            calculate_volume(&mut channel_volumes, vol_percentage);
            if let Some(mut ins) = ctx_weak.upgrade().and_then(|c| pa::ready_introspector(&c)) {
                ins.set_source_volume_by_index(index, &channel_volumes, None);
            }
        }
    });
}

pub(super) fn apply_vol(ctx: &Rc<RefCell<Context>>, target: ResolvedDevice, vol: f64) {
    match target {
        ResolvedDevice::Sink(name) => change_sink_vol(ctx, &name, vol),
        ResolvedDevice::Source(name) => change_source_vol(ctx, &name, vol),
    }
}

pub(super) fn apply_mute(ctx: &Rc<RefCell<Context>>, target: ResolvedDevice, mute: bool) {
    let Some(mut ins) = pa::ready_introspector(ctx) else {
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

pub fn set_vol(os: PulseAudioDevice, v: f64, debounce_ctx: std::sync::Weak<()>) {
    get_backend_runtime_handle().spawn(async move {
        // debounce 1ms
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;

        if debounce_ctx.upgrade().is_none() {
            return;
        }
        send_command_if_inited(PaCommand::SetVol { device: os, vol: v });
    });
}

pub fn set_mute(os: PulseAudioDevice, mute: bool) {
    send_command_if_inited(PaCommand::SetMute { device: os, mute });
}
