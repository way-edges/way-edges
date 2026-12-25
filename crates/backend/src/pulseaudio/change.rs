use std::{cell::RefCell, rc::Rc};

use libpulse_binding::{
    context::Context,
    volume::{ChannelVolumes, Volume},
};

use crate::runtime::get_backend_runtime_handle;

use super::{pa, send_command_if_inited, PaCommand, PulseAudioDevice, ResolvedDevice};

fn calculate_volumn(channel_volumns: &mut ChannelVolumes, vol_percentage: f64) {
    let cv_len = channel_volumns.len();
    let v = Volume((vol_percentage * (Volume::NORMAL.0 as f64)) as u32);
    channel_volumns.set(cv_len, v);
}

fn change_sink_vol(ctx: &Rc<RefCell<Context>>, name: &str, vol_percentage: f64) {
    let ctx_weak = Rc::downgrade(ctx);
    ctx.borrow()
        .introspect()
        .get_sink_info_by_name(name, move |list| {
            if let Some(sink_info) = pa::drain_list(list) {
                let index = sink_info.index;
                let mut channel_volumns = sink_info.volume;
                calculate_volumn(&mut channel_volumns, vol_percentage);
                if let Some(ctx) = ctx_weak.upgrade() {
                    ctx.borrow().introspect().set_sink_volume_by_index(
                        index,
                        &channel_volumns,
                        None,
                    );
                }
            }
        });
}

fn change_source_vol(ctx: &Rc<RefCell<Context>>, name: &str, vol_percentage: f64) {
    let ctx_weak = Rc::downgrade(ctx);
    ctx.borrow()
        .introspect()
        .get_source_info_by_name(name, move |list| {
            if let Some(source_info) = pa::drain_list(list) {
                let index = source_info.index;
                let mut channel_volumns = source_info.volume;
                calculate_volumn(&mut channel_volumns, vol_percentage);
                if let Some(ctx) = ctx_weak.upgrade() {
                    ctx.borrow().introspect().set_source_volume_by_index(
                        index,
                        &channel_volumns,
                        None,
                    );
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
    let mut ins = ctx.borrow().introspect();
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
