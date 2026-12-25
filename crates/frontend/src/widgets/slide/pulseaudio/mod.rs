use cairo::ImageSurface;
use cosmic_text::Color;
use smithay_client_toolkit::seat::pointer::BTN_RIGHT;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use util::color::color_transition;

use super::base::{
    draw::DrawConfig,
    event::{setup_event, ProgressState},
};
use crate::widgets::slide::base::event::ProgressData;
use crate::{
    animation::ToggleAnimationRc,
    mouse_state::{MouseEvent, MouseStateData},
    wayland::app::WidgetBuilder,
    widgets::WidgetContext,
};

use backend::pulseaudio::{
    change::{set_mute, set_vol},
    AudioEvent, CallbackID, DeviceInfo, DeviceKind, VInfo,
};
use config::def::widgets::slide::{base::SlideConfig, preset::PulseAudioConfig};

#[derive(Debug)]
struct Progress(Rc<Cell<VInfo>>);
impl ProgressData for Progress {
    fn get(&self) -> f64 {
        Cell::get(&self.0).vol
    }

    fn set(&mut self, value: f64) {
        let mut v = Cell::get(&self.0);
        v.vol = value;
        Cell::set(&self.0, v);
    }
}
impl From<Rc<Cell<VInfo>>> for Progress {
    fn from(vinfo: Rc<Cell<VInfo>>) -> Self {
        Progress(vinfo)
    }
}
impl Progress {
    fn is_muted(&self) -> bool {
        Cell::get(&self.0).is_muted
    }
}

#[derive(Debug, Default)]
struct ActiveTarget {
    device: Option<DeviceInfo>,
    debounce_ctx: Option<Arc<()>>,
}

#[derive(Debug)]
pub struct PulseAudioContext {
    backend_id: Option<CallbackID>,
    kind: DeviceKind,
    target: Rc<RefCell<ActiveTarget>>,

    non_mute_color: Color,
    mute_color: Color,
    non_mute_text_color: Color,
    mute_text_color: Option<Color>,
    mute_animation: ToggleAnimationRc,
    draw_conf: DrawConfig,

    progress_state: ProgressState<Progress>,
    only_redraw_on_internal_update: bool,
}

impl Drop for PulseAudioContext {
    fn drop(&mut self) {
        if let Some(id) = self.backend_id {
            backend::pulseaudio::unregister_callback(id);
        }
    }
}
impl WidgetContext for PulseAudioContext {
    fn redraw(&mut self) -> ImageSurface {
        let mute_y = self.mute_animation.borrow_mut().progress();
        let fg_color = color_transition(self.non_mute_color, self.mute_color, mute_y as f32);
        self.draw_conf.fg_color = fg_color;

        if let Some(mute_text_color) = self.mute_text_color {
            let bg_text_color =
                color_transition(self.non_mute_text_color, mute_text_color, mute_y as f32);
            self.draw_conf.bg_text_color = Some(bg_text_color);
        }

        let p = self.progress_state.p();
        self.draw_conf.draw(p)
    }

    fn on_mouse_event(&mut self, _: &MouseStateData, event: MouseEvent) -> bool {
        let device_name = self.target.borrow().device.as_ref().map(|d| d.name.clone());
        let Some(device_name) = device_name else {
            return false;
        };

        if let MouseEvent::Release(_, BTN_RIGHT) = event {
            set_mute(
                self.kind,
                device_name.clone(),
                !self.progress_state.data().is_muted(),
            );
        }

        if let Some(p) = self
            .progress_state
            .if_change_progress(event, !self.only_redraw_on_internal_update)
        {
            // debounce
            let ctx = Arc::new(());
            set_vol(self.kind, device_name, p, Arc::downgrade(&ctx));
            self.target.borrow_mut().debounce_ctx = Some(ctx);
            !self.only_redraw_on_internal_update
        } else {
            false
        }
    }
}

fn common(
    builder: &mut WidgetBuilder,
    w_conf: SlideConfig,
    preset_conf: PulseAudioConfig,
    kind: DeviceKind,
    device_name: Option<String>,
) -> impl WidgetContext {
    // TODO: PUT TIME COST INTO CONFIG?
    let mute_animation = builder.new_animation(200, preset_conf.animation_curve);
    let non_mute_color = w_conf.fg_color;
    let mute_color = preset_conf.mute_color;
    let non_mute_text_color = w_conf.bg_text_color.unwrap_or(w_conf.fg_color);
    let mute_text_color = preset_conf.mute_text_color;
    let vinfo = Rc::new(Cell::new(VInfo::default()));
    let target = Rc::new(RefCell::new(ActiveTarget::default()));

    let vinfo_weak = Rc::downgrade(&vinfo);
    let mute_animation_weak = mute_animation.downgrade();
    let target_weak = Rc::downgrade(&target);
    let redraw_signal = builder.make_redraw_channel(move |_, event: AudioEvent| {
        let Some(vinfo_old) = vinfo_weak.upgrade() else {
            return;
        };
        let Some(mute_animation) = mute_animation_weak.upgrade() else {
            return;
        };
        let Some(target) = target_weak.upgrade() else {
            return;
        };

        let apply_volume = |volume: VInfo| {
            if vinfo_old.get().is_muted != volume.is_muted {
                mute_animation
                    .borrow_mut()
                    .set_direction(volume.is_muted.into());
            }
            vinfo_old.set(volume);
        };

        match event {
            AudioEvent::DeviceChanged { device, volume } => {
                {
                    let mut target_mut = target.borrow_mut();
                    if target_mut.device.as_ref().map(|d| d.name.as_str())
                        != Some(device.name.as_str())
                    {
                        target_mut.debounce_ctx = None;
                    }
                    target_mut.device = Some(device);
                }
                apply_volume(volume);
            }
            AudioEvent::VolumeChanged(volume) => apply_volume(volume),
            AudioEvent::Unavailable => {
                let mut target_mut = target.borrow_mut();
                target_mut.device = None;
                target_mut.debounce_ctx = None;
            }
        }
    });
    let backend_id =
        match backend::pulseaudio::register_callback(redraw_signal, kind, device_name.clone()) {
            Ok(id) => Some(id),
            Err(e) => {
                log::error!(
                    "Failed to register PulseAudio callback for ({kind:?}, {device_name:?}): {e}"
                );
                None
            }
        };

    let edge = builder.common_config.edge;
    PulseAudioContext {
        backend_id,
        kind,
        target,
        non_mute_color,
        mute_color,
        non_mute_text_color,
        mute_text_color,
        mute_animation,
        draw_conf: DrawConfig::new(edge, &w_conf),
        progress_state: setup_event(edge, &w_conf, vinfo.into()),
        only_redraw_on_internal_update: w_conf.redraw_only_on_internal_update,
    }
}

pub fn speaker(
    builder: &mut WidgetBuilder,
    w_conf: SlideConfig,
    mut preset_conf: PulseAudioConfig,
) -> impl WidgetContext {
    let device_name = preset_conf.device.take();
    common(builder, w_conf, preset_conf, DeviceKind::Sink, device_name)
}

pub fn microphone(
    builder: &mut WidgetBuilder,
    w_conf: SlideConfig,
    mut preset_conf: PulseAudioConfig,
) -> impl WidgetContext {
    let device_name = preset_conf.device.take();
    common(
        builder,
        w_conf,
        preset_conf,
        DeviceKind::Source,
        device_name,
    )
}
