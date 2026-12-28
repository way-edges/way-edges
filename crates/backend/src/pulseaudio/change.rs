use crate::runtime::get_backend_runtime_handle;

use super::{send_command_if_inited, DeviceKind, PaCommand};

pub fn set_vol(kind: DeviceKind, name: String, vol: f64, debounce_ctx: std::sync::Weak<()>) {
    get_backend_runtime_handle().spawn(async move {
        // debounce 1ms
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;

        if debounce_ctx.upgrade().is_none() {
            return;
        }
        send_command_if_inited(PaCommand::SetVol { kind, name, vol });
    });
}

pub fn set_mute(kind: DeviceKind, name: String, mute: bool) {
    send_command_if_inited(PaCommand::SetMute { kind, name, mute });
}

pub fn switch_next_device(kind: DeviceKind) {
    send_command_if_inited(PaCommand::SwitchNext { kind });
}
