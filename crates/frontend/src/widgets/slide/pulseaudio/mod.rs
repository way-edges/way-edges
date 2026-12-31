use cairo::ImageSurface;
use cosmic_text::Color;
use smithay_client_toolkit::seat::pointer::{BTN_LEFT, BTN_RIGHT};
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
    animation::{ToggleAnimationRc, ToggleDirection},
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
    pressed: Option<u32>,
}

impl ActiveTarget {
    // A press belongs to the device that was active when it began.
    fn device_for_event(&mut self, event: &MouseEvent) -> Option<&str> {
        let device = self.device.as_ref()?;
        match *event {
            MouseEvent::Press(_, button) => self.pressed = Some(button),
            MouseEvent::Release(_, button) if self.pressed.take() != Some(button) => return None,
            MouseEvent::Motion(_) if self.pressed != Some(BTN_LEFT) => return None,
            _ => {}
        }
        Some(&device.name)
    }
}

fn apply_audio_event(
    vinfo: &Cell<VInfo>,
    mute_animation: &ToggleAnimationRc,
    target: &mut ActiveTarget,
    event: AudioEvent,
) {
    let volume = match event {
        AudioEvent::DeviceChanged { device, volume } => {
            if target.device.as_ref().map(|d| &d.name) != Some(&device.name) {
                target.pressed = None;
                target.debounce_ctx = None;
            }
            target.device = Some(device);
            volume
        }
        AudioEvent::VolumeChanged(volume) => volume,
        AudioEvent::Unavailable => {
            *target = ActiveTarget::default();
            vinfo.set(VInfo::default());
            mute_animation
                .borrow_mut()
                .finish_at(ToggleDirection::Backward);
            return;
        }
    };
    if vinfo.replace(volume).is_muted != volume.is_muted {
        mute_animation
            .borrow_mut()
            .set_direction(volume.is_muted.into());
    }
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
        let mut target = self.target.borrow_mut();
        let Some(name) = target.device_for_event(&event) else {
            return false;
        };
        if let MouseEvent::Release(_, BTN_RIGHT) = event {
            set_mute(
                self.kind,
                name.to_owned(),
                !self.progress_state.data().is_muted(),
            );
            return false;
        }

        let redraw = !self.only_redraw_on_internal_update;
        let Some(volume) = self.progress_state.if_change_progress(event, redraw) else {
            return false;
        };
        let name = name.to_owned();
        let debounce = target.debounce_ctx.insert(Arc::new(()));
        set_vol(self.kind, name, volume, Arc::downgrade(debounce));
        redraw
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
        let (Some(vinfo), Some(mute_animation), Some(target)) = (
            vinfo_weak.upgrade(),
            mute_animation_weak.upgrade(),
            target_weak.upgrade(),
        ) else {
            return;
        };
        apply_audio_event(&vinfo, &mute_animation, &mut target.borrow_mut(), event);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::animation::AnimationList;
    use config::def::shared::{CommonSize, Curve, NumOrRelative};
    use smithay_client_toolkit::shell::wlr_layer::Anchor;

    fn test_progress(vinfo: Rc<Cell<VInfo>>) -> ProgressState<Progress> {
        let color = Color::rgba(0, 0, 0, 255);
        let conf = SlideConfig {
            size: CommonSize {
                thickness: NumOrRelative::Num(20.0),
                length: NumOrRelative::Num(100.0),
            },
            border_width: 0,
            obtuse_angle: 120.0,
            radius: 5.0,
            bg_color: color,
            fg_color: color,
            border_color: color,
            fg_text_color: None,
            bg_text_color: None,
            redraw_only_on_internal_update: false,
            scroll_unit: 0.05,
            preset: Default::default(),
        };
        setup_event(Anchor::TOP, &conf, vinfo.into())
    }

    fn device(name: &str, vol: f64, is_muted: bool) -> AudioEvent {
        AudioEvent::DeviceChanged {
            device: DeviceInfo {
                name: name.into(),
                label: name.into(),
            },
            volume: VInfo { vol, is_muted },
        }
    }

    #[test]
    fn drag_cancelled_across_unavailable_and_device_switch() {
        let vinfo = Rc::new(Cell::new(VInfo::default()));
        let mute_anim = AnimationList::new().new_transition(200, Curve::Linear);
        let mut target = ActiveTarget::default();
        let mut progress = test_progress(Rc::clone(&vinfo));
        let mut mouse = |target: &mut ActiveTarget, event| {
            target.device_for_event(&event)?;
            progress.if_change_progress(event, true)
        };
        let update =
            |target: &mut ActiveTarget, event| apply_audio_event(&vinfo, &mute_anim, target, event);
        let press = MouseEvent::Press((30.0, 0.0), BTN_LEFT);
        let motion = MouseEvent::Motion((60.0, 0.0));
        let release = MouseEvent::Release((70.0, 0.0), BTN_LEFT);

        update(&mut target, device("a", 0.5, true));
        assert_eq!(mouse(&mut target, press.clone()), Some(0.3));
        update(&mut target, AudioEvent::Unavailable);
        assert_eq!(vinfo.get(), VInfo::default());
        assert_eq!(mute_anim.borrow().progress(), 0.0);
        assert_eq!(mouse(&mut target, release.clone()), None);

        update(&mut target, device("b", 0.4, false));
        assert_eq!(mouse(&mut target, motion.clone()), None);
        assert_eq!(vinfo.get().vol, 0.4);
        assert_eq!(mouse(&mut target, press.clone()), Some(0.3));
        update(&mut target, device("c", 0.8, false));
        assert_eq!(mouse(&mut target, motion.clone()), None);
        assert_eq!(mouse(&mut target, release.clone()), None);
        assert_eq!(vinfo.get().vol, 0.8);

        assert_eq!(mouse(&mut target, press), Some(0.3));
        update(&mut target, device("c", 0.3, true));
        assert_eq!(mouse(&mut target, motion), Some(0.6));
        assert_eq!(mouse(&mut target, release), Some(0.7));
    }

    #[test]
    fn right_release_requires_a_press_on_the_current_device() {
        let vinfo = Cell::new(VInfo::default());
        let anim = AnimationList::new().new_transition(200, Curve::Linear);
        let mut target = ActiveTarget::default();
        let update =
            |target: &mut ActiveTarget, event| apply_audio_event(&vinfo, &anim, target, event);
        let press = MouseEvent::Press((0., 0.), BTN_RIGHT);
        let release = MouseEvent::Release((0., 0.), BTN_RIGHT);

        assert_eq!(target.device_for_event(&press), None);
        update(&mut target, device("a", 0.5, false));
        assert_eq!(target.device_for_event(&release), None);

        target.device_for_event(&press);
        update(&mut target, device("b", 0.5, false));
        assert_eq!(target.device_for_event(&release), None);

        target.device_for_event(&press);
        update(&mut target, AudioEvent::Unavailable);
        update(&mut target, device("b", 0.5, false));
        assert_eq!(target.device_for_event(&release), None);

        target.device_for_event(&press);
        assert_eq!(target.device_for_event(&release), Some("b"));
        assert_eq!(target.device_for_event(&release), None);
    }
}
