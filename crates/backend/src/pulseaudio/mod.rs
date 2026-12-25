pub mod change;
mod pa;

use std::{
    collections::{HashMap, HashSet},
    sync::atomic::{AtomicBool, AtomicPtr, Ordering},
};

use calloop::channel::Sender;
use pa::DeviceRecord;
pub use pa::PulseAudioDevice;
pub use pa::VInfo;

use crate::runtime::get_backend_runtime_handle;

#[derive(Default)]
struct DeviceMap(HashMap<String, DeviceRecord>);

impl DeviceMap {
    fn upsert(&mut self, record: DeviceRecord) {
        self.0.insert(record.name.clone(), record);
    }

    fn remove_by_index(&mut self, index: u32) -> Option<String> {
        let key = self
            .0
            .iter()
            .find(|(_, record)| record.index == index)
            .map(|(name, _)| name.clone())?;
        self.0.remove(&key);
        Some(key)
    }

    fn get_by_name(&self, name: &str) -> Option<&DeviceRecord> {
        self.0.get(name)
    }

    fn switchable_names(&self) -> Vec<&str> {
        let mut items: Vec<&DeviceRecord> = self
            .0
            .values()
            .filter(|record| !record.is_monitor)
            .collect();
        items.sort_by(|a, b| a.index.cmp(&b.index).then_with(|| a.name.cmp(&b.name)));
        items
            .into_iter()
            .map(|record| record.name.as_str())
            .collect()
    }

    fn vinfo_for(&self, name: &str, include_list_info: bool) -> Option<VInfo> {
        let record = self.get_by_name(name)?;
        let (device_index, device_count) = if include_list_info {
            let switchable = self.switchable_names();
            let count = switchable.len();
            let index = switchable.iter().position(|candidate| *candidate == name);
            (index, count)
        } else {
            (None, 1)
        };

        Some(VInfo {
            vol: record.vol,
            is_muted: record.is_muted,
            device_name: record.name.clone(),
            device_label: record.label.clone(),
            device_index,
            device_count,
        })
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
}

type CallbackID = i32;

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingSwitch {
    seq: u64,
    target: String,
}

struct PA {
    count: i32,
    cbs: HashMap<CallbackID, Sender<VInfo>>,
    device_map: HashMap<PulseAudioDevice, HashSet<CallbackID>>,
    last_sent: HashMap<PulseAudioDevice, VInfo>,

    sinks: DeviceMap,
    sources: DeviceMap,
    default_sink: Option<String>,
    default_source: Option<String>,
    next_switch_seq: u64,
    pending_default_sink: Option<PendingSwitch>,
    pending_default_source: Option<PendingSwitch>,
}

impl PA {
    fn new() -> Self {
        PA {
            count: 0,
            cbs: HashMap::new(),
            device_map: HashMap::new(),
            last_sent: HashMap::new(),

            sinks: DeviceMap::default(),
            sources: DeviceMap::default(),
            default_sink: None,
            default_source: None,
            next_switch_seq: 0,
            pending_default_sink: None,
            pending_default_source: None,
        }
    }

    fn call_device(&mut self, device: &PulseAudioDevice, vinfo: VInfo) {
        let Some(ids) = self.device_map.get(device) else {
            return;
        };
        if self.last_sent.get(device) == Some(&vinfo) {
            return;
        }
        self.last_sent.insert(device.clone(), vinfo.clone());
        for id in ids {
            if let Some(cb) = self.cbs.get(id) {
                let _ = cb.send(vinfo.clone());
            }
        }
    }

    fn notify_default_sink(&mut self) {
        let vinfo = self
            .default_sink
            .as_deref()
            .and_then(|name| self.sinks.vinfo_for(name, true))
            .unwrap_or_default();
        self.call_device(&PulseAudioDevice::DefaultSink, vinfo);
    }

    fn notify_default_source(&mut self) {
        let vinfo = self
            .default_source
            .as_deref()
            .and_then(|name| self.sources.vinfo_for(name, true))
            .unwrap_or_default();
        self.call_device(&PulseAudioDevice::DefaultSource, vinfo);
    }

    fn set_default_sink(&mut self, name: String) {
        self.default_sink = Some(name);
        self.notify_default_sink();
    }

    fn set_default_source(&mut self, name: String) {
        self.default_source = Some(name);
        self.notify_default_source();
    }

    fn clear_default_sink(&mut self) {
        self.default_sink = None;
        self.pending_default_sink = None;
        self.notify_default_sink();
    }

    fn clear_default_source(&mut self) {
        self.default_source = None;
        self.pending_default_source = None;
        self.notify_default_source();
    }

    fn finish_pending_sink(&mut self, seq: u64, ok: bool) {
        if self
            .pending_default_sink
            .as_ref()
            .is_some_and(|pending| pending.seq == seq)
        {
            if let Some(pending) = self.pending_default_sink.take() {
                if ok && self.sinks.get_by_name(&pending.target).is_some() {
                    self.default_sink = Some(pending.target);
                }
            }
        }
    }

    fn finish_pending_source(&mut self, seq: u64, ok: bool) {
        if self
            .pending_default_source
            .as_ref()
            .is_some_and(|pending| pending.seq == seq)
        {
            if let Some(pending) = self.pending_default_source.take() {
                if ok && self.sources.get_by_name(&pending.target).is_some() {
                    self.default_source = Some(pending.target);
                }
            }
        }
    }

    fn upsert_sink(&mut self, record: DeviceRecord) {
        let name = record.name.clone();
        self.sinks.upsert(record);
        if let Some(vinfo) = self.sinks.vinfo_for(&name, false) {
            self.call_device(&PulseAudioDevice::NamedSink(name), vinfo);
        }
        self.notify_default_sink();
    }

    fn upsert_source(&mut self, record: DeviceRecord) {
        let name = record.name.clone();
        self.sources.upsert(record);
        if let Some(vinfo) = self.sources.vinfo_for(&name, false) {
            self.call_device(&PulseAudioDevice::NamedSource(name), vinfo);
        }
        self.notify_default_source();
    }

    fn remove_sink_by_index(&mut self, index: u32) {
        if let Some(removed) = self.sinks.remove_by_index(index) {
            if self.default_sink.as_deref() == Some(removed.as_str()) {
                self.default_sink = None;
            }
            if self
                .pending_default_sink
                .as_ref()
                .is_some_and(|pending| pending.target == removed)
            {
                self.pending_default_sink = None;
            }
            self.call_device(&PulseAudioDevice::NamedSink(removed), VInfo::default());
            self.notify_default_sink();
        }
    }

    fn remove_source_by_index(&mut self, index: u32) {
        if let Some(removed) = self.sources.remove_by_index(index) {
            if self.default_source.as_deref() == Some(removed.as_str()) {
                self.default_source = None;
            }
            if self
                .pending_default_source
                .as_ref()
                .is_some_and(|pending| pending.target == removed)
            {
                self.pending_default_source = None;
            }
            self.call_device(&PulseAudioDevice::NamedSource(removed), VInfo::default());
            self.notify_default_source();
        }
    }

    fn advance_sink_target(&mut self) -> Option<(u64, String)> {
        let current = self
            .pending_default_sink
            .as_ref()
            .map(|pending| pending.target.as_str())
            .or(self.default_sink.as_deref());
        let next = self.sinks.next_switchable(current)?;
        self.next_switch_seq += 1;
        let seq = self.next_switch_seq;
        self.pending_default_sink = Some(PendingSwitch {
            seq,
            target: next.clone(),
        });
        Some((seq, next))
    }

    fn advance_source_target(&mut self) -> Option<(u64, String)> {
        let current = self
            .pending_default_source
            .as_ref()
            .map(|pending| pending.target.as_str())
            .or(self.default_source.as_deref());
        let next = self.sources.next_switchable(current)?;
        self.next_switch_seq += 1;
        let seq = self.next_switch_seq;
        self.pending_default_source = Some(PendingSwitch {
            seq,
            target: next.clone(),
        });
        Some((seq, next))
    }

    fn add_cb(&mut self, cb: Sender<VInfo>, device: PulseAudioDevice) -> i32 {
        let key = self.count;
        self.count += 1;

        match &device {
            PulseAudioDevice::DefaultSink => self
                .default_sink
                .as_deref()
                .and_then(|name| self.sinks.vinfo_for(name, true)),
            PulseAudioDevice::DefaultSource => self
                .default_source
                .as_deref()
                .and_then(|name| self.sources.vinfo_for(name, true)),
            PulseAudioDevice::NamedSink(name) => self.sinks.vinfo_for(name, false),
            PulseAudioDevice::NamedSource(name) => self.sources.vinfo_for(name, false),
        }
        .map(|vinfo| cb.send(vinfo));

        self.cbs.insert(key, cb);
        self.device_map.entry(device).or_default().insert(key);

        key
    }

    fn remove_cb(&mut self, key: i32) {
        self.cbs.remove(&key);
        for ids in self.device_map.values_mut() {
            ids.remove(&key);
        }
        self.device_map.retain(|device, ids| {
            let keep = !ids.is_empty();
            if !keep {
                self.last_sent.remove(device);
            }
            keep
        });
    }
}

static IS_PA_INITIALIZED: AtomicBool = AtomicBool::new(false);
static GLOBAL_PA: AtomicPtr<PA> = AtomicPtr::new(std::ptr::null_mut());
fn init_pa() {
    IS_PA_INITIALIZED.store(true, Ordering::Release);
    GLOBAL_PA.store(Box::into_raw(Box::new(PA::new())), Ordering::Release);
}
fn is_pa_inited() -> bool {
    IS_PA_INITIALIZED.load(Ordering::Acquire)
}
fn get_pa() -> &'static mut PA {
    unsafe { GLOBAL_PA.load(Ordering::Acquire).as_mut().unwrap() }
}

pub fn try_init_pulseaudio() -> Result<(), String> {
    if !is_pa_inited() {
        init_pa();
        pa::init_pulseaudio_subscriber();
    }
    Ok(())
}

pub fn register_callback(cb: Sender<VInfo>, device: PulseAudioDevice) -> Result<i32, String> {
    get_backend_runtime_handle().block_on(async move {
        try_init_pulseaudio()?;
        Ok(get_pa().add_cb(cb, device))
    })
}

pub fn unregister_callback(key: i32) {
    get_backend_runtime_handle().block_on(async move {
        if is_pa_inited() {
            get_pa().remove_cb(key);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(
        index: u32,
        name: &str,
        label: &str,
        vol: f64,
        is_muted: bool,
        is_monitor: bool,
    ) -> DeviceRecord {
        DeviceRecord {
            index,
            name: name.to_string(),
            label: label.to_string(),
            vol,
            is_muted,
            is_monitor,
        }
    }

    #[test]
    fn device_map_cycles_non_monitor_devices_in_index_order() {
        let mut map = DeviceMap::default();
        map.upsert(record(5, "mic_usb", "USB Mic", 0.8, false, false));
        map.upsert(record(
            2,
            "sink_monitor",
            "Monitor of Speakers",
            1.0,
            false,
            true,
        ));
        map.upsert(record(1, "mic_internal", "Internal Mic", 1.0, true, false));

        assert_eq!(map.switchable_names(), vec!["mic_internal", "mic_usb"]);
        assert_eq!(
            map.next_switchable(Some("mic_internal")).as_deref(),
            Some("mic_usb")
        );
        assert_eq!(
            map.next_switchable(Some("mic_usb")).as_deref(),
            Some("mic_internal")
        );

        let vinfo = map.vinfo_for("mic_usb", true).unwrap();
        assert_eq!(vinfo.device_index, Some(1));
        assert_eq!(vinfo.device_count, 2);
        assert_eq!(vinfo.device_label, "USB Mic");

        // Named device sliders do not expose multi-device switching counts.
        let named = map.vinfo_for("mic_usb", false).unwrap();
        assert_eq!(named.device_index, None);
        assert_eq!(named.device_count, 1);
    }

    #[test]
    fn monitor_source_default_does_not_highlight_real_microphone() {
        // 1. Two real mics + one monitor, default is monitor.
        let mut pa = PA::new();
        let (tx, rx) = calloop::channel::channel();
        pa.add_cb(tx, PulseAudioDevice::DefaultSource);
        pa.upsert_source(record(1, "mic_a", "Mic A", 0.6, false, false));
        pa.upsert_source(record(2, "mic_b", "Mic B", 0.8, false, false));
        pa.upsert_source(record(
            3,
            "sink_monitor",
            "Monitor of Speakers",
            0.4,
            true,
            true,
        ));
        pa.set_default_source("sink_monitor".to_string());

        let mut last = None;
        while let Ok(msg) = rx.try_recv() {
            last = Some(msg);
        }
        let mon = last.unwrap();
        assert_eq!(mon.device_name, "sink_monitor");
        assert_eq!(mon.device_label, "Monitor of Speakers");
        assert_eq!(mon.vol, 0.4);
        assert!(mon.is_muted);
        assert_eq!(mon.device_index, None);
        assert_eq!(mon.device_count, 2);

        // Switching from monitor goes to the first real mic; monitor is not part of the cycle.
        let (seq, next) = pa.advance_source_target().unwrap();
        assert_eq!(next, "mic_a");
        pa.finish_pending_source(seq, true);
        pa.set_default_source("mic_a".to_string());
        let mic_a = rx.try_recv().unwrap();
        assert_eq!(mic_a.device_name, "mic_a");
        assert_eq!(mic_a.device_index, Some(0));
        assert_eq!(mic_a.device_count, 2);

        // Next switch cycles only between real mics (mic_a -> mic_b -> mic_a).
        let (seq2, next2) = pa.advance_source_target().unwrap();
        assert_eq!(next2, "mic_b");
        pa.finish_pending_source(seq2, true);
        let (seq3, next3) = pa.advance_source_target().unwrap();
        assert_eq!(next3, "mic_a");
        pa.finish_pending_source(seq3, true);

        // 2. Explicit NamedSource for monitor still displays its own state and disables switching.
        let (ntx, nrx) = calloop::channel::channel();
        pa.add_cb(
            ntx,
            PulseAudioDevice::NamedSource("sink_monitor".to_string()),
        );
        let named_mon = nrx.try_recv().unwrap();
        assert_eq!(named_mon.device_name, "sink_monitor");
        assert_eq!(named_mon.device_index, None);
        assert_eq!(named_mon.device_count, 1);

        // 3. Only one real mic + monitor: count = 1, switching disabled.
        pa.remove_source_by_index(2);
        pa.set_default_source("mic_a".to_string());
        let mut last = None;
        while let Ok(msg) = rx.try_recv() {
            last = Some(msg);
        }
        let single_mic = last.unwrap();
        assert_eq!(single_mic.device_index, Some(0));
        assert_eq!(single_mic.device_count, 1);
        assert_eq!(pa.advance_source_target(), None);

        // 4. Only monitor source remaining: still valid device (not empty), index = None, count = 0.
        pa.remove_source_by_index(1);
        pa.set_default_source("sink_monitor".to_string());
        let mut last = None;
        while let Ok(msg) = rx.try_recv() {
            last = Some(msg);
        }
        let only_mon = last.unwrap();
        assert_eq!(only_mon.device_name, "sink_monitor");
        assert_eq!(only_mon.device_index, None);
        assert_eq!(only_mon.device_count, 0);
        assert_eq!(pa.advance_source_target(), None);
    }

    #[test]
    fn device_removal_updates_count_and_disables_cycling_when_single() {
        let mut pa = PA::new();
        let (tx, rx) = calloop::channel::channel();
        pa.add_cb(tx, PulseAudioDevice::DefaultSink);

        pa.set_default_sink("speakers".to_string());
        pa.upsert_sink(record(1, "speakers", "Speakers", 0.47, false, false));
        pa.upsert_sink(record(2, "headset", "PS Link", 0.17, false, false));

        let mut last = None;
        while let Ok(msg) = rx.try_recv() {
            last = Some(msg);
        }
        let info = last.unwrap();
        assert_eq!(info.device_name, "speakers");
        assert_eq!(info.device_index, Some(0));
        assert_eq!(info.device_count, 2);

        pa.remove_sink_by_index(2);
        let updated = rx.try_recv().unwrap();
        assert_eq!(updated.device_name, "speakers");
        assert_eq!(updated.device_index, Some(0));
        assert_eq!(updated.device_count, 1);
        assert_eq!(pa.advance_sink_target(), None);

        // Removing the last remaining device emits an empty VInfo state.
        pa.remove_sink_by_index(1);
        let empty = rx.try_recv().unwrap();
        assert_eq!(empty, VInfo::default());
    }

    #[test]
    fn rapid_consecutive_switches_advance_through_all_devices() {
        let mut pa = PA::new();
        pa.set_default_sink("a".to_string());
        pa.upsert_sink(record(1, "a", "A", 0.3, false, false));
        pa.upsert_sink(record(2, "b", "B", 0.5, false, false));
        pa.upsert_sink(record(3, "c", "C", 0.7, false, false));

        // Two switches before PulseAudio acknowledges the first one: A -> B -> C.
        let (seq1, target1) = pa.advance_sink_target().unwrap();
        let (seq2, target2) = pa.advance_sink_target().unwrap();
        assert_eq!(target1, "b");
        assert_eq!(target2, "c");

        // Completion of the older request must not clobber pending target "c".
        pa.finish_pending_sink(seq1, true);
        pa.set_default_sink("b".to_string());
        let (seq3, target3) = pa.advance_sink_target().unwrap();
        assert_eq!(target3, "a");

        // Earlier seq2 finishing does not clear seq3; seq3 finishing clears pending.
        pa.finish_pending_sink(seq2, true);
        assert!(pa.pending_default_sink.is_some());
        pa.finish_pending_sink(seq3, true);
        assert_eq!(pa.pending_default_sink, None);
    }

    #[test]
    fn merged_roundtrip_switch_does_not_leave_stale_pending_before_external_change() {
        let mut pa = PA::new();
        pa.set_default_source("mic_a".to_string());
        pa.upsert_source(record(1, "mic_a", "Mic A", 0.8, false, false));
        pa.upsert_source(record(2, "mic_b", "Mic B", 0.5, false, false));

        // Rapidly switch A -> B -> A; PipeWire may merge both requests and omit server_cb.
        let (seq1, t1) = pa.advance_source_target().unwrap();
        let (seq2, t2) = pa.advance_source_target().unwrap();
        assert_eq!(t1, "mic_b");
        assert_eq!(t2, "mic_a");

        pa.finish_pending_source(seq1, true);
        pa.finish_pending_source(seq2, true);
        assert_eq!(pa.pending_default_source, None);

        // External command switches default source to B.
        pa.set_default_source("mic_b".to_string());

        // Next switch from widget must advance from B -> A.
        let (_seq3, t3) = pa.advance_source_target().unwrap();
        assert_eq!(t3, "mic_a");
    }

    #[test]
    fn switching_default_source_preserves_each_devices_own_mute_state() {
        let mut pa = PA::new();
        let (tx, rx) = calloop::channel::channel();
        pa.add_cb(tx, PulseAudioDevice::DefaultSource);

        pa.set_default_source("mic_a".to_string());
        pa.upsert_source(record(1, "mic_a", "Mic A", 0.8, true, false));
        pa.upsert_source(record(2, "mic_b", "Mic B", 0.5, false, false));
        while rx.try_recv().is_ok() {}

        let (seq1, next1) = pa.advance_source_target().unwrap();
        assert_eq!(next1, "mic_b");
        pa.finish_pending_source(seq1, true);
        pa.set_default_source("mic_b".to_string());
        let b = rx.try_recv().unwrap();
        assert_eq!(b.device_name, "mic_b");
        assert!(!b.is_muted);
        assert_eq!(b.vol, 0.5);

        let (seq2, next2) = pa.advance_source_target().unwrap();
        assert_eq!(next2, "mic_a");
        pa.finish_pending_source(seq2, true);
        pa.set_default_source("mic_a".to_string());
        let a = rx.try_recv().unwrap();
        assert_eq!(a.device_name, "mic_a");
        assert!(a.is_muted);
        assert_eq!(a.vol, 0.8);
    }

    #[test]
    fn remove_cb_cleans_up_device_map_without_panicking_on_notify() {
        let mut pa = PA::new();
        let (tx, _rx) = calloop::channel::channel();
        let id = pa.add_cb(tx, PulseAudioDevice::DefaultSink);
        pa.remove_cb(id);

        pa.set_default_sink("speakers".to_string());
        pa.upsert_sink(record(1, "speakers", "Speakers", 0.5, false, false));
    }

    #[test]
    fn unchanged_default_vinfo_is_not_resent_on_other_device_updates() {
        let mut pa = PA::new();
        let (tx, rx) = calloop::channel::channel();
        pa.add_cb(tx, PulseAudioDevice::DefaultSink);

        pa.set_default_sink("speakers".to_string());
        pa.upsert_sink(record(1, "speakers", "Speakers", 0.5, false, false));
        pa.upsert_sink(record(2, "headset", "Headset", 0.2, false, false));
        while rx.try_recv().is_ok() {}

        // Updating a non-default device's volume does not change default sink's VInfo.
        pa.upsert_sink(record(2, "headset", "Headset", 0.9, false, false));
        assert!(rx.try_recv().is_err());

        // Updating the default device's volume does notify.
        pa.upsert_sink(record(1, "speakers", "Speakers", 0.6, false, false));
        let updated = rx.try_recv().unwrap();
        assert_eq!(updated.vol, 0.6);
    }
}
