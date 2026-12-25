use crate::runtime::get_backend_runtime_handle;

use super::{send_command_if_inited, PaCommand, PulseAudioDevice};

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
