pub mod change;
mod pa;
#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicI32, Ordering},
        OnceLock,
    },
};

use calloop::channel::Sender;
use tokio::sync::mpsc;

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

type CallbackID = i32;

enum ResolvedDevice {
    Sink(String),
    Source(String),
}

enum PaCommand {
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
struct DeviceState {
    sinks: HashMap<String, VInfo>,
    sources: HashMap<String, VInfo>,
    default_sink: Option<String>,
    default_source: Option<String>,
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
struct PA {
    cbs: HashMap<CallbackID, (PulseAudioDevice, Sender<VInfo>)>,
    devices: DeviceState,
}

impl PA {
    fn reset_devices(&mut self) {
        self.devices = DeviceState::default();
    }

    fn resolve_device(&self, device: PulseAudioDevice) -> Option<ResolvedDevice> {
        self.devices.resolve_device(device)
    }

    fn call_device(&mut self, device: &PulseAudioDevice, vinfo: VInfo) {
        self.cbs
            .retain(|_, (dev, cb)| dev != device || cb.send(vinfo).is_ok());
    }

    fn call(&mut self, device: PulseAudioDevice, vinfo: VInfo) {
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

    fn add_cb(&mut self, key: CallbackID, cb: Sender<VInfo>, device: PulseAudioDevice) {
        if let Some(vinfo) = self.devices.cached_vinfo(&device) {
            if cb.send(vinfo).is_err() {
                return;
            }
        }
        self.cbs.insert(key, (device, cb));
    }

    fn remove_cb(&mut self, key: CallbackID) {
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

fn send_command_if_inited(cmd: PaCommand) {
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
