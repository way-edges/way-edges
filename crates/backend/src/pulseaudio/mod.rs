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
    pub device_index: Option<usize>,
    pub device_count: usize,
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
    SwitchNext {
        kind: DeviceKind,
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
    is_monitor: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingSwitch {
    seq: u64,
    target: String,
}

#[derive(Default)]
struct DeviceStore {
    devices: HashMap<String, DeviceRecord>,
    default: Option<String>,
    pending_switch: Option<PendingSwitch>,
}

impl DeviceStore {
    fn has_device(&self, name: &str) -> bool {
        self.devices.contains_key(name)
    }

    fn is_default(&self, name: &str) -> bool {
        self.default.as_deref() == Some(name)
    }

    fn switchable_names(&self) -> Vec<&str> {
        let mut items: Vec<(&str, u32)> = self
            .devices
            .iter()
            .filter(|(_, record)| !record.is_monitor)
            .map(|(name, record)| (name.as_str(), record.index))
            .collect();
        items.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(b.0)));
        items.into_iter().map(|(name, _)| name).collect()
    }

    fn list_position(&self, name: &str) -> (Option<usize>, usize) {
        let switchable = self.switchable_names();
        let count = switchable.len();
        let index = switchable.iter().position(|candidate| *candidate == name);
        (index, count)
    }

    fn default_list_position(&self) -> Option<(Option<usize>, usize)> {
        let name = self.default.as_deref()?;
        self.devices
            .contains_key(name)
            .then(|| self.list_position(name))
    }

    fn next_switchable(&self, current: Option<&str>) -> Option<String> {
        let switchable = self.switchable_names();
        if switchable.len() <= 1 {
            return None;
        }
        let next = match current.and_then(|name| switchable.iter().position(|item| *item == name)) {
            Some(index) => switchable[(index + 1) % switchable.len()],
            None => switchable[0],
        };
        Some(next.to_string())
    }

    fn target_record(&self, sub_name: Option<&str>) -> Option<(&str, &DeviceRecord)> {
        let name = sub_name.or(self.default.as_deref())?;
        self.devices
            .get_key_value(name)
            .map(|(k, v)| (k.as_str(), v))
    }

    fn device_event(&self, sub_name: Option<&str>) -> Option<AudioEvent> {
        let (name, record) = self.target_record(sub_name)?;
        let (device_index, device_count) = if sub_name.is_none() {
            self.list_position(name)
        } else {
            (None, 1)
        };
        Some(AudioEvent::DeviceChanged {
            device: DeviceInfo {
                name: name.to_string(),
                label: record.label.clone(),
                device_index,
                device_count,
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
        if self
            .pending_switch
            .as_ref()
            .is_some_and(|pending| pending.target == name)
        {
            self.pending_switch = None;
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
    next_switch_seq: u64,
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

    fn retain_and_notify(
        &mut self,
        mut event_for: impl FnMut(&Subscription, &DeviceStore) -> Option<AudioEvent>,
    ) {
        let sinks = &self.sinks;
        let sources = &self.sources;
        self.subscriptions.retain(|_, sub| {
            let store = match sub.kind {
                DeviceKind::Sink => sinks,
                DeviceKind::Source => sources,
            };
            match event_for(sub, store) {
                Some(event) => sub.cb.send(event).is_ok(),
                None => true,
            }
        });
    }

    fn notify_matching(
        &mut self,
        kind: DeviceKind,
        device_name: &str,
        is_default: bool,
        mut make_event: impl FnMut() -> AudioEvent,
    ) {
        self.retain_and_notify(|sub, _| {
            sub.matches(kind, device_name, is_default)
                .then(&mut make_event)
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
        is_monitor: bool,
    ) {
        // Fast path for volume/mute-only updates: zero allocations and no switchable list scans.
        let volume_only = {
            let store = self.store_mut(kind);
            if let Some(record) = store.devices.get_mut(name) {
                let metadata_changed = record.index != index
                    || record.label != label
                    || record.is_monitor != is_monitor;
                if !metadata_changed {
                    if record.volume == volume {
                        return;
                    }
                    record.volume = volume;
                    Some(store.is_default(name))
                } else {
                    None
                }
            } else {
                None
            }
        };

        if let Some(is_default) = volume_only {
            self.notify_matching(kind, name, is_default, || AudioEvent::VolumeChanged(volume));
            return;
        }

        let (is_default, default_list_changed) = {
            let store = self.store_mut(kind);
            let is_default = store.is_default(name);
            let prev_list_pos = store.default_list_position();
            if let Some(record) = store.devices.get_mut(name) {
                record.index = index;
                record.is_monitor = is_monitor;
                if record.label != label {
                    record.label.clear();
                    record.label.push_str(label);
                }
                record.volume = volume;
            } else {
                store.devices.insert(
                    name.to_string(),
                    DeviceRecord {
                        index,
                        label: label.to_string(),
                        volume,
                        is_monitor,
                    },
                );
            }
            let default_list_changed =
                prev_list_pos.is_some() && store.default_list_position() != prev_list_pos;
            (is_default, default_list_changed)
        };

        self.retain_and_notify(|sub, store| {
            if sub.matches(kind, name, is_default) {
                store.device_event(sub.name.as_deref())
            } else if default_list_changed && sub.kind == kind && sub.name.is_none() {
                store.device_event(None)
            } else {
                None
            }
        });
    }

    /// Updates the default device name for `kind`.
    /// Returns `true` when `new_default` is `Some` and not yet cached in the store.
    fn set_default(&mut self, kind: DeviceKind, new_default: Option<&str>) -> bool {
        let store = self.store_mut(kind);
        if new_default.is_none() {
            store.pending_switch = None;
        }
        if store.default.as_deref() == new_default {
            return new_default.is_some_and(|name| !store.has_device(name));
        }

        let had_device = store.target_record(None).is_some();
        store.default = new_default.map(str::to_string);
        let has_new_device = store.target_record(None).is_some();

        if has_new_device || had_device {
            self.retain_and_notify(|sub, store| {
                (sub.kind == kind && sub.name.is_none())
                    .then(|| store.device_event(None).unwrap_or(AudioEvent::Unavailable))
            });
        }
        new_default.is_some() && !has_new_device
    }

    fn remove_device(&mut self, kind: DeviceKind, index: u32) {
        let (removed_name, was_default, default_list_changed) = {
            let store = self.store_mut(kind);
            let prev_list_pos = store.default_list_position();
            let Some((removed_name, was_default)) = store.remove_by_index(index) else {
                return;
            };
            let default_list_changed = !was_default
                && prev_list_pos.is_some()
                && store.default_list_position() != prev_list_pos;
            (removed_name, was_default, default_list_changed)
        };

        self.retain_and_notify(|sub, store| {
            if sub.matches(kind, &removed_name, was_default) {
                Some(AudioEvent::Unavailable)
            } else if default_list_changed && sub.kind == kind && sub.name.is_none() {
                store.device_event(None)
            } else {
                None
            }
        });
    }

    fn advance_switch_target(&mut self, kind: DeviceKind) -> Option<(u64, String)> {
        let next = {
            let store = self.store(kind);
            let current = store
                .pending_switch
                .as_ref()
                .map(|pending| pending.target.as_str())
                .or(store.default.as_deref());
            store.next_switchable(current)?
        };
        self.next_switch_seq += 1;
        let seq = self.next_switch_seq;
        self.store_mut(kind).pending_switch = Some(PendingSwitch {
            seq,
            target: next.clone(),
        });
        Some((seq, next))
    }

    fn finish_pending_switch(&mut self, kind: DeviceKind, seq: u64, ok: bool) {
        let target = {
            let store = self.store_mut(kind);
            if store
                .pending_switch
                .as_ref()
                .is_some_and(|pending| pending.seq == seq)
            {
                store
                    .pending_switch
                    .take()
                    .filter(|pending| ok && store.has_device(&pending.target))
            } else {
                None
            }
        };
        if let Some(pending) = target {
            self.set_default(kind, Some(&pending.target));
        }
    }

    fn on_disconnect(&mut self) {
        self.retain_and_notify(|sub, store| {
            store
                .target_record(sub.name.as_deref())
                .map(|_| AudioEvent::Unavailable)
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
