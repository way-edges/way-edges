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

pub type CallbackID = i32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeviceKind {
    Sink,
    Source,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct VInfo {
    pub vol: f64,
    pub is_muted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub name: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AudioEvent {
    DeviceChanged { device: DeviceInfo, volume: VInfo },
    VolumeChanged(VInfo),
    Unavailable,
}

enum PaCommand {
    Register {
        id: CallbackID,
        cb: Sender<AudioEvent>,
        kind: DeviceKind,
        name: Option<String>,
    },
    Unregister {
        id: CallbackID,
    },
    SetVol {
        kind: DeviceKind,
        name: String,
        vol: f64,
    },
    SetMute {
        kind: DeviceKind,
        name: String,
        mute: bool,
    },
}

struct Subscription {
    kind: DeviceKind,
    name: Option<String>,
    cb: Sender<AudioEvent>,
}

impl Subscription {
    fn matches(&self, kind: DeviceKind, device_name: &str, is_default: bool) -> bool {
        if self.kind != kind {
            return false;
        }
        match self.name.as_deref() {
            Some(target) => target == device_name,
            None => is_default,
        }
    }
}

struct DeviceRecord {
    index: u32,
    label: String,
    volume: VInfo,
}

#[derive(Default)]
struct DeviceStore {
    devices: HashMap<String, DeviceRecord>,
    default: Option<String>,
}

impl DeviceStore {
    fn has_device(&self, name: &str) -> bool {
        self.devices.contains_key(name)
    }

    fn is_default(&self, name: &str) -> bool {
        self.default.as_deref() == Some(name)
    }

    fn target_record(&self, sub_name: Option<&str>) -> Option<(&str, &DeviceRecord)> {
        let name = sub_name.or(self.default.as_deref())?;
        self.devices
            .get_key_value(name)
            .map(|(k, v)| (k.as_str(), v))
    }

    fn device_event(&self, sub_name: Option<&str>) -> Option<AudioEvent> {
        let (name, record) = self.target_record(sub_name)?;
        Some(AudioEvent::DeviceChanged {
            device: DeviceInfo {
                name: name.to_string(),
                label: record.label.clone(),
            },
            volume: record.volume,
        })
    }

    fn remove_by_index(&mut self, index: u32) -> Option<(String, bool)> {
        let name = self
            .devices
            .iter()
            .find(|(_, record)| record.index == index)
            .map(|(name, _)| name.clone())?;
        self.devices.remove(&name);
        let was_default = self.default.as_deref() == Some(name.as_str());
        if was_default {
            self.default = None;
        }
        Some((name, was_default))
    }
}

/// Actor-owned PulseAudio state: long-lived subscriptions paired with per-connection device stores.
#[derive(Default)]
struct PA {
    subscriptions: HashMap<CallbackID, Subscription>,
    sinks: DeviceStore,
    sources: DeviceStore,
}

impl PA {
    fn store(&self, kind: DeviceKind) -> &DeviceStore {
        match kind {
            DeviceKind::Sink => &self.sinks,
            DeviceKind::Source => &self.sources,
        }
    }

    fn store_mut(&mut self, kind: DeviceKind) -> &mut DeviceStore {
        match kind {
            DeviceKind::Sink => &mut self.sinks,
            DeviceKind::Source => &mut self.sources,
        }
    }

    fn has_device(&self, kind: DeviceKind, name: &str) -> bool {
        self.store(kind).has_device(name)
    }

    fn notify_matching(
        &mut self,
        kind: DeviceKind,
        device_name: &str,
        is_default: bool,
        mut make_event: impl FnMut() -> AudioEvent,
    ) {
        self.subscriptions.retain(|_, sub| {
            !sub.matches(kind, device_name, is_default) || sub.cb.send(make_event()).is_ok()
        });
    }

    fn add_cb(
        &mut self,
        id: CallbackID,
        cb: Sender<AudioEvent>,
        kind: DeviceKind,
        name: Option<String>,
    ) {
        let initial = self
            .store(kind)
            .device_event(name.as_deref())
            .unwrap_or(AudioEvent::Unavailable);
        if cb.send(initial).is_err() {
            return;
        }
        self.subscriptions
            .insert(id, Subscription { kind, name, cb });
    }

    fn remove_cb(&mut self, id: CallbackID) {
        self.subscriptions.remove(&id);
    }

    fn update_device(
        &mut self,
        kind: DeviceKind,
        index: u32,
        name: &str,
        label: &str,
        volume: VInfo,
    ) {
        let (is_default, device_changed) = {
            let store = self.store_mut(kind);
            let is_default = store.is_default(name);
            if let Some(record) = store.devices.get_mut(name) {
                let metadata_changed = record.index != index || record.label != label;
                if !metadata_changed && record.volume == volume {
                    return;
                }
                if metadata_changed {
                    record.index = index;
                    if record.label != label {
                        record.label.clear();
                        record.label.push_str(label);
                    }
                }
                record.volume = volume;
                (is_default, metadata_changed)
            } else {
                store.devices.insert(
                    name.to_string(),
                    DeviceRecord {
                        index,
                        label: label.to_string(),
                        volume,
                    },
                );
                (is_default, true)
            }
        };

        if device_changed {
            self.notify_matching(kind, name, is_default, || AudioEvent::DeviceChanged {
                device: DeviceInfo {
                    name: name.to_string(),
                    label: label.to_string(),
                },
                volume,
            });
        } else {
            self.notify_matching(kind, name, is_default, || AudioEvent::VolumeChanged(volume));
        }
    }

    /// Updates the default device name for `kind`.
    /// Returns `true` when `new_default` is `Some` and not yet cached in the store.
    fn set_default(&mut self, kind: DeviceKind, new_default: Option<&str>) -> bool {
        let (store, subs) = match kind {
            DeviceKind::Sink => (&mut self.sinks, &mut self.subscriptions),
            DeviceKind::Source => (&mut self.sources, &mut self.subscriptions),
        };
        if store.default.as_deref() == new_default {
            return new_default.is_some_and(|name| !store.has_device(name));
        }

        let had_device = store.target_record(None).is_some();
        store.default = new_default.map(str::to_string);

        if let Some((name, record)) = store.target_record(None) {
            subs.retain(|_, sub| {
                if sub.kind == kind && sub.name.is_none() {
                    sub.cb
                        .send(AudioEvent::DeviceChanged {
                            device: DeviceInfo {
                                name: name.to_string(),
                                label: record.label.clone(),
                            },
                            volume: record.volume,
                        })
                        .is_ok()
                } else {
                    true
                }
            });
            false
        } else {
            if had_device {
                subs.retain(|_, sub| {
                    sub.kind != kind
                        || sub.name.is_some()
                        || sub.cb.send(AudioEvent::Unavailable).is_ok()
                });
            }
            new_default.is_some()
        }
    }

    fn remove_device(&mut self, kind: DeviceKind, index: u32) {
        let Some((removed_name, was_default)) = self.store_mut(kind).remove_by_index(index) else {
            return;
        };
        self.notify_matching(kind, &removed_name, was_default, || AudioEvent::Unavailable);
    }

    fn on_disconnect(&mut self) {
        let sinks = &self.sinks;
        let sources = &self.sources;
        self.subscriptions.retain(|_, sub| {
            let store = match sub.kind {
                DeviceKind::Sink => sinks,
                DeviceKind::Source => sources,
            };
            if store.target_record(sub.name.as_deref()).is_some() {
                sub.cb.send(AudioEvent::Unavailable).is_ok()
            } else {
                true
            }
        });
        self.sinks = DeviceStore::default();
        self.sources = DeviceStore::default();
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

pub fn register_callback(
    cb: Sender<AudioEvent>,
    kind: DeviceKind,
    name: Option<String>,
) -> Result<CallbackID, String> {
    let tx = pa_sender();
    let id = NEXT_CALLBACK_ID.fetch_add(1, Ordering::Relaxed);
    tx.send(PaCommand::Register { id, cb, kind, name })
        .map_err(|_| "PulseAudio backend is not running".to_string())?;
    Ok(id)
}

pub fn unregister_callback(key: CallbackID) {
    send_command_if_inited(PaCommand::Unregister { id: key });
}
