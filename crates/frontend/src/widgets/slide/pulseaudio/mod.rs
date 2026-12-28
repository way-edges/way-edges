mod draw;

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use backend::pulseaudio::{
    change::{set_mute, set_vol, switch_next_device},
    unregister_callback, AudioEvent, CallbackID, DeviceInfo, DeviceKind, VInfo,
};
use cairo::ImageSurface;
use calloop::{
    ping::Ping,
    timer::{TimeoutAction, Timer},
    LoopHandle, RegistrationToken,
};
use config::def::{
    shared::Curve,
    widgets::slide::{base::SlideConfig, preset::PulseAudioConfig},
};
use cosmic_text::Color;
use smithay_client_toolkit::{
    seat::pointer::{BTN_LEFT, BTN_RIGHT},
    shell::wlr_layer::Anchor,
};
use util::color::color_transition;

use super::base::{
    draw::DrawConfig,
    event::{setup_event, ProgressData, ProgressState},
};
use crate::{
    animation::{ToggleAnimationRc, ToggleDirection},
    mouse_state::{MouseEvent, MouseStateData},
    wayland::app::{App, WidgetBuilder},
    widgets::WidgetContext,
};

use draw::{
    draw_audio_overlay, resolve_overlay_layout, AliasCache, AudioOverlayState, OverlayLayout,
};

const DRAG_THRESHOLD_PX: f64 = 4.0;
const DIAL_SETTLE_MS: u64 = 620;
const HOT_ANIM_MS: u64 = 140;
const DIAL_ANIM_MS: u64 = 190;
const TURN_ANIM_MS: u64 = 210;

#[derive(Debug)]
struct Progress(Rc<Cell<VInfo>>);

impl ProgressData for Progress {
    fn get(&self) -> f64 {
        self.0.get().vol
    }

    fn set(&mut self, value: f64) {
        let mut v = self.0.get();
        v.vol = value;
        self.0.set(v);
    }
}

impl From<Rc<Cell<VInfo>>> for Progress {
    fn from(vinfo: Rc<Cell<VInfo>>) -> Self {
        Progress(vinfo)
    }
}

impl Progress {
    fn is_muted(&self) -> bool {
        self.0.get().is_muted
    }
}

#[derive(Debug, Default)]
struct ActiveTarget {
    device: Option<DeviceInfo>,
    debounce_ctx: Option<Arc<()>>,
}

impl ActiveTarget {
    fn device_count(&self) -> usize {
        self.device.as_ref().map_or(0, |d| d.device_count)
    }

    fn has_device(&self) -> bool {
        self.device.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum PressMode {
    Selector { start_axis: f64 },
    Track,
    Mute,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum PointerAction {
    None,
    Redraw,
    SetVolume { vol: f64, schedule_settle: bool },
    SwitchDevice,
    ToggleMute,
}

#[derive(Debug)]
struct AudioInteraction {
    edge: Anchor,
    length: f64,
    thickness: f64,
    border_width: f64,
    drag_threshold: f64,
    layout: OverlayLayout,
    can_switch: bool,

    hot: bool,
    dial: bool,
    press: Option<PressMode>,
}

impl AudioInteraction {
    fn new(edge: Anchor, draw_conf: &DrawConfig, can_switch: bool) -> Self {
        let thickness = draw_conf.thickness() as f64;
        let layout = resolve_overlay_layout(draw_conf.inner_size(), draw_conf.safe_side_inset());
        Self {
            edge,
            length: draw_conf.length() as f64,
            thickness,
            border_width: draw_conf.border_width() as f64,
            drag_threshold: (thickness * 0.10).max(DRAG_THRESHOLD_PX),
            layout,
            can_switch,
            hot: false,
            dial: false,
            press: None,
        }
    }

    fn axis_coord(&self, pos: (f64, f64)) -> f64 {
        match self.edge {
            Anchor::TOP | Anchor::BOTTOM => pos.0,
            Anchor::LEFT | Anchor::RIGHT => pos.1,
            _ => pos.0,
        }
    }

    fn is_in_icon_zone(&self, pos: (f64, f64)) -> bool {
        if !self.layout.show_icon {
            return false;
        }
        let hit_span = self.border_width + self.layout.content_left + self.layout.lead;
        match self.edge {
            Anchor::TOP | Anchor::BOTTOM => {
                pos.0 >= 0.0 && pos.0 <= hit_span && pos.1 >= 0.0 && pos.1 <= self.thickness
            }
            Anchor::LEFT => {
                pos.0 >= 0.0
                    && pos.0 <= self.thickness
                    && pos.1 >= self.length - hit_span
                    && pos.1 <= self.length
            }
            Anchor::RIGHT => {
                pos.0 >= 0.0 && pos.0 <= self.thickness && pos.1 >= 0.0 && pos.1 <= hit_span
            }
            _ => false,
        }
    }

    fn switch_enabled(&self, device_count: usize) -> bool {
        self.can_switch && self.layout.show_icon && device_count > 1
    }

    fn effective_hot(&self, device_count: usize) -> bool {
        self.hot && self.switch_enabled(device_count) && self.press.is_none() && !self.dial
    }

    fn cancel_press(&mut self) {
        self.press = None;
    }

    fn on_unavailable(&mut self) {
        self.press = None;
        self.dial = false;
    }

    fn settle_dial(&mut self) -> bool {
        if self.dial {
            self.dial = false;
            true
        } else {
            false
        }
    }

    fn handle_event(
        &mut self,
        event: &MouseEvent,
        has_device: bool,
        device_count: usize,
        calc_vol: impl Fn((f64, f64)) -> f64,
        current_vol: f64,
        scroll_unit: f64,
    ) -> PointerAction {
        let effective_count = if has_device { device_count } else { 0 };
        match *event {
            MouseEvent::Enter(pos) => {
                let prev = self.effective_hot(effective_count);
                self.hot = self.is_in_icon_zone(pos);
                if self.effective_hot(effective_count) != prev {
                    PointerAction::Redraw
                } else {
                    PointerAction::None
                }
            }
            MouseEvent::Leave => {
                let prev_hot = self.effective_hot(effective_count);
                self.hot = false;
                if self.effective_hot(effective_count) != prev_hot {
                    PointerAction::Redraw
                } else {
                    PointerAction::None
                }
            }
            MouseEvent::Motion(pos) => {
                let prev_hot = self.effective_hot(effective_count);
                self.hot = self.is_in_icon_zone(pos);
                if !has_device {
                    self.press = None;
                    return if self.effective_hot(effective_count) != prev_hot {
                        PointerAction::Redraw
                    } else {
                        PointerAction::None
                    };
                }
                match self.press {
                    Some(PressMode::Selector { start_axis }) => {
                        if (self.axis_coord(pos) - start_axis).abs() > self.drag_threshold {
                            self.press = Some(PressMode::Track);
                            self.dial = true;
                            PointerAction::SetVolume {
                                vol: calc_vol(pos),
                                schedule_settle: false,
                            }
                        } else if self.effective_hot(effective_count) != prev_hot {
                            PointerAction::Redraw
                        } else {
                            PointerAction::None
                        }
                    }
                    Some(PressMode::Track) => {
                        self.dial = true;
                        PointerAction::SetVolume {
                            vol: calc_vol(pos),
                            schedule_settle: false,
                        }
                    }
                    Some(PressMode::Mute) | None => {
                        if self.effective_hot(effective_count) != prev_hot {
                            PointerAction::Redraw
                        } else {
                            PointerAction::None
                        }
                    }
                }
            }
            MouseEvent::Press(pos, BTN_LEFT) => {
                self.hot = self.is_in_icon_zone(pos);
                if !has_device {
                    return PointerAction::None;
                }
                if self.switch_enabled(effective_count) && self.hot {
                    self.press = Some(PressMode::Selector {
                        start_axis: self.axis_coord(pos),
                    });
                    PointerAction::Redraw
                } else {
                    self.press = Some(PressMode::Track);
                    self.dial = true;
                    PointerAction::SetVolume {
                        vol: calc_vol(pos),
                        schedule_settle: false,
                    }
                }
            }
            MouseEvent::Release(pos, BTN_LEFT) => {
                self.hot = self.is_in_icon_zone(pos);
                if !has_device {
                    self.press = None;
                    return PointerAction::None;
                }
                match self.press {
                    Some(PressMode::Selector { .. }) => {
                        self.press = None;
                        if self.switch_enabled(effective_count) && self.hot {
                            self.dial = false;
                            PointerAction::SwitchDevice
                        } else {
                            PointerAction::Redraw
                        }
                    }
                    Some(PressMode::Track) => {
                        self.press = None;
                        PointerAction::SetVolume {
                            vol: calc_vol(pos),
                            schedule_settle: true,
                        }
                    }
                    Some(PressMode::Mute) | None => PointerAction::None,
                }
            }
            MouseEvent::Press(_, BTN_RIGHT) => {
                if has_device {
                    self.press = Some(PressMode::Mute);
                }
                PointerAction::None
            }
            MouseEvent::Release(_, BTN_RIGHT) => {
                if self.press == Some(PressMode::Mute) {
                    self.press = None;
                    if has_device {
                        PointerAction::ToggleMute
                    } else {
                        PointerAction::None
                    }
                } else {
                    PointerAction::None
                }
            }
            MouseEvent::Scroll(_, v) => {
                if !has_device || v.absolute == 0.0 || !v.absolute.is_finite() {
                    return PointerAction::None;
                }
                let vol = (current_vol + scroll_unit * v.absolute).clamp(0.0, 1.0);
                self.dial = true;
                PointerAction::SetVolume {
                    vol,
                    schedule_settle: self.press != Some(PressMode::Track),
                }
            }
            _ => PointerAction::None,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_audio_event(
    vinfo: &Cell<VInfo>,
    target: &mut ActiveTarget,
    interaction: &mut AudioInteraction,
    mute_animation: &ToggleAnimationRc,
    turn_animation: &ToggleAnimationRc,
    hot_animation: &ToggleAnimationRc,
    dial_animation: &ToggleAnimationRc,
    turn_from_vol: &Cell<f64>,
    displayed_vol: &Cell<f64>,
    event: AudioEvent,
) {
    let volume = match event {
        AudioEvent::DeviceChanged { device, volume } => {
            let prev_name = target.device.as_ref().map(|d| d.name.as_str());
            let name_changed = prev_name != Some(device.name.as_str());
            let switched_device = prev_name.is_some() && name_changed;

            if name_changed {
                target.debounce_ctx = None;
                interaction.cancel_press();
            }
            if switched_device {
                turn_from_vol.set(displayed_vol.get());
                turn_animation.borrow_mut().restart();
            }

            let count = device.device_count;
            target.device = Some(device);
            hot_animation
                .borrow_mut()
                .set_direction(interaction.effective_hot(count).into());
            volume
        }
        AudioEvent::VolumeChanged(volume) => volume,
        AudioEvent::Unavailable => {
            *target = ActiveTarget::default();
            vinfo.set(VInfo::default());
            interaction.on_unavailable();
            mute_animation
                .borrow_mut()
                .finish_at(ToggleDirection::Backward);
            turn_animation
                .borrow_mut()
                .finish_at(ToggleDirection::Forward);
            dial_animation
                .borrow_mut()
                .set_direction(ToggleDirection::Backward);
            hot_animation
                .borrow_mut()
                .set_direction(ToggleDirection::Backward);
            return;
        }
    };

    if vinfo.replace(volume).is_muted != volume.is_muted {
        mute_animation
            .borrow_mut()
            .set_direction(volume.is_muted.into());
    }
}

struct SettleTimer<D: 'static> {
    handle: LoopHandle<'static, D>,
    token: Rc<Cell<Option<RegistrationToken>>>,
}

impl<D: 'static> SettleTimer<D> {
    fn new(handle: LoopHandle<'static, D>) -> Self {
        Self {
            handle,
            token: Rc::new(Cell::new(None)),
        }
    }

    fn cancel(&self) {
        if let Some(token) = self.token.take() {
            self.handle.remove(token);
        }
    }

    fn schedule(&self, duration: Duration, mut on_fire: impl FnMut() + 'static) {
        self.cancel();
        let token_weak = Rc::downgrade(&self.token);
        if let Ok(token) =
            self.handle
                .insert_source(Timer::from_duration(duration), move |_, _, _| {
                    if let Some(token_cell) = token_weak.upgrade() {
                        token_cell.set(None);
                        on_fire();
                    }
                    TimeoutAction::Drop
                })
        {
            self.token.set(Some(token));
        }
    }

    #[cfg(test)]
    fn is_armed(&self) -> bool {
        self.token.get().is_some()
    }
}

impl<D: 'static> Drop for SettleTimer<D> {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub struct PulseAudioContext {
    backend_id: Option<CallbackID>,
    kind: DeviceKind,
    edge: Anchor,
    is_input: bool,
    target: Rc<RefCell<ActiveTarget>>,

    non_mute_color: Color,
    mute_color: Color,
    non_mute_text_color: Color,
    mute_text_color: Option<Color>,

    pop_animation: ToggleAnimationRc,
    mute_animation: ToggleAnimationRc,
    hot_animation: ToggleAnimationRc,
    dial_animation: ToggleAnimationRc,
    turn_animation: ToggleAnimationRc,
    turn_from_vol: Rc<Cell<f64>>,
    displayed_vol: Rc<Cell<f64>>,
    alias_cache: AliasCache,

    interaction: Rc<RefCell<AudioInteraction>>,
    settle_timer: Rc<SettleTimer<App>>,
    redraw_ping: Ping,

    draw_conf: DrawConfig,
    progress_state: ProgressState<Progress>,
    only_redraw_on_internal_update: bool,
}

impl std::fmt::Debug for PulseAudioContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PulseAudioContext")
            .field("backend_id", &self.backend_id)
            .field("kind", &self.kind)
            .field("edge", &self.edge)
            .field("is_input", &self.is_input)
            .finish()
    }
}

impl Drop for PulseAudioContext {
    fn drop(&mut self) {
        self.settle_timer.cancel();
        if let Some(id) = self.backend_id {
            unregister_callback(id);
        }
    }
}

impl PulseAudioContext {
    fn sync_animations(&self, device_count: usize) {
        let interaction = self.interaction.borrow();
        self.hot_animation
            .borrow_mut()
            .set_direction(interaction.effective_hot(device_count).into());
        self.dial_animation
            .borrow_mut()
            .set_direction(interaction.dial.into());
    }

    fn cancel_settle_timer(&self) {
        self.settle_timer.cancel();
    }

    fn schedule_settle_timer(&self) {
        let interaction = Rc::downgrade(&self.interaction);
        let dial_animation = self.dial_animation.downgrade();
        let hot_animation = self.hot_animation.downgrade();
        let target = Rc::downgrade(&self.target);
        let redraw_ping = self.redraw_ping.clone();

        self.settle_timer
            .schedule(Duration::from_millis(DIAL_SETTLE_MS), move || {
                let (Some(interaction), Some(dial_animation), Some(hot_animation), Some(target)) = (
                    interaction.upgrade(),
                    dial_animation.upgrade(),
                    hot_animation.upgrade(),
                    target.upgrade(),
                ) else {
                    return;
                };

                let mut interaction = interaction.borrow_mut();
                if interaction.press == Some(PressMode::Track) {
                    return;
                }

                if interaction.settle_dial() {
                    let count = target.borrow().device_count();
                    dial_animation
                        .borrow_mut()
                        .set_direction(ToggleDirection::Backward);
                    hot_animation
                        .borrow_mut()
                        .set_direction(interaction.effective_hot(count).into());
                    redraw_ping.ping();
                }
            });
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

        let turn_progress = self.turn_animation.borrow().progress();
        let target_vol = self.progress_state.p();
        let display_vol = if self.turn_animation.borrow().is_in_progress() {
            let from = self.turn_from_vol.get();
            from + (target_vol - from) * turn_progress
        } else {
            target_vol
        };
        self.displayed_vol.set(display_vol);

        let target = self.target.borrow();
        let (has_device, device_label, device_index, device_count) = match target.device.as_ref() {
            Some(device) => (
                true,
                device.label.as_str(),
                device.device_index,
                device.device_count,
            ),
            None => (false, "", None, 0),
        };
        let (can_switch, layout) = {
            let interaction = self.interaction.borrow();
            (interaction.can_switch, interaction.layout)
        };
        let reveal_progress = self.pop_animation.borrow().progress();
        let overlay = draw_audio_overlay(
            self.draw_conf.inner_size(),
            &layout,
            &AudioOverlayState {
                is_input: self.is_input,
                is_muted: self.progress_state.data().is_muted(),
                has_device,
                can_switch,
                device_label,
                device_index,
                device_count,
                progress: display_vol,
                reveal_progress,
                dial_progress: self.dial_animation.borrow().progress(),
                hot_progress: self.hot_animation.borrow().progress(),
                turn_progress,
            },
            &mut self.alias_cache,
        );

        self.draw_conf
            .draw_with_overlay(self.edge, display_vol, &overlay)
    }

    fn on_mouse_event(&mut self, _: &MouseStateData, event: MouseEvent) -> bool {
        let (has_device, device_count) = {
            let target = self.target.borrow();
            (target.has_device(), target.device_count())
        };
        let current_vol = self.progress_state.p();
        let scroll_unit = self.progress_state.scroll_unit();

        let action = self.interaction.borrow_mut().handle_event(
            &event,
            has_device,
            device_count,
            |pos| self.progress_state.calculate(pos),
            current_vol,
            scroll_unit,
        );

        match action {
            PointerAction::None => false,
            PointerAction::Redraw => {
                self.sync_animations(device_count);
                true
            }
            PointerAction::ToggleMute => {
                let Some(name) = self.target.borrow().device.as_ref().map(|d| d.name.clone())
                else {
                    return false;
                };
                set_mute(self.kind, name, !self.progress_state.data().is_muted());
                false
            }
            PointerAction::SwitchDevice => {
                self.cancel_settle_timer();
                self.sync_animations(device_count);
                switch_next_device(self.kind);
                true
            }
            PointerAction::SetVolume {
                vol,
                schedule_settle,
            } => {
                let Some(name) = self.target.borrow().device.as_ref().map(|d| d.name.clone())
                else {
                    return false;
                };
                self.turn_animation
                    .borrow_mut()
                    .finish_at(ToggleDirection::Forward);
                if !self.only_redraw_on_internal_update {
                    self.progress_state.data().set(vol);
                }

                let ctx = Arc::new(());
                set_vol(self.kind, name, vol, Arc::downgrade(&ctx));
                self.target.borrow_mut().debounce_ctx = Some(ctx);

                if schedule_settle {
                    self.schedule_settle_timer();
                } else {
                    self.cancel_settle_timer();
                }
                self.sync_animations(device_count);
                true
            }
        }
    }
}

fn common(
    builder: &mut WidgetBuilder,
    w_conf: SlideConfig,
    preset_conf: PulseAudioConfig,
    kind: DeviceKind,
    name: Option<String>,
) -> impl WidgetContext {
    let is_input = matches!(kind, DeviceKind::Source);
    let can_switch = name.is_none();

    let pop_animation = builder.window_pop_state.pop_animation.clone();
    builder.animation_list.add_item(pop_animation.clone());

    let mute_animation = builder.animation_list.new_transition_finished(
        200,
        preset_conf.animation_curve,
        ToggleDirection::Backward,
    );
    let hot_animation = builder.animation_list.new_transition_finished(
        HOT_ANIM_MS,
        Curve::EaseQuad,
        ToggleDirection::Backward,
    );
    let dial_animation = builder.animation_list.new_transition_finished(
        DIAL_ANIM_MS,
        Curve::EaseCubic,
        ToggleDirection::Backward,
    );
    let turn_animation = builder.animation_list.new_transition_finished(
        TURN_ANIM_MS,
        Curve::EaseCubic,
        ToggleDirection::Forward,
    );

    let non_mute_color = w_conf.fg_color;
    let mute_color = preset_conf.mute_color;
    let non_mute_text_color = w_conf.bg_text_color.unwrap_or(w_conf.fg_color);
    let mute_text_color = preset_conf.mute_text_color;

    let vinfo = Rc::new(Cell::new(VInfo::default()));
    let target = Rc::new(RefCell::new(ActiveTarget::default()));
    let turn_from_vol = Rc::new(Cell::new(0.0));
    let displayed_vol = Rc::new(Cell::new(0.0));
    let edge = builder.common_config.edge;
    let draw_conf = DrawConfig::new(edge, &w_conf);
    let interaction = Rc::new(RefCell::new(AudioInteraction::new(
        edge, &draw_conf, can_switch,
    )));
    let settle_timer = Rc::new(SettleTimer::new(builder.app.event_loop_handle.clone()));

    let vinfo_weak = Rc::downgrade(&vinfo);
    let target_weak = Rc::downgrade(&target);
    let interaction_weak = Rc::downgrade(&interaction);
    let mute_animation_weak = mute_animation.downgrade();
    let turn_animation_weak = turn_animation.downgrade();
    let hot_animation_weak = hot_animation.downgrade();
    let dial_animation_weak = dial_animation.downgrade();
    let turn_from_vol_weak = Rc::downgrade(&turn_from_vol);
    let displayed_vol_weak = Rc::downgrade(&displayed_vol);
    let settle_timer_weak = Rc::downgrade(&settle_timer);

    let redraw_signal = builder.make_redraw_channel(move |_, event: AudioEvent| {
        let (
            Some(vinfo_cell),
            Some(target_cell),
            Some(interaction_cell),
            Some(mute_animation),
            Some(turn_animation),
            Some(hot_animation),
            Some(dial_animation),
            Some(turn_from),
            Some(displayed),
        ) = (
            vinfo_weak.upgrade(),
            target_weak.upgrade(),
            interaction_weak.upgrade(),
            mute_animation_weak.upgrade(),
            turn_animation_weak.upgrade(),
            hot_animation_weak.upgrade(),
            dial_animation_weak.upgrade(),
            turn_from_vol_weak.upgrade(),
            displayed_vol_weak.upgrade(),
        )
        else {
            return;
        };

        if matches!(event, AudioEvent::Unavailable) {
            if let Some(timer) = settle_timer_weak.upgrade() {
                timer.cancel();
            }
        }

        apply_audio_event(
            &vinfo_cell,
            &mut target_cell.borrow_mut(),
            &mut interaction_cell.borrow_mut(),
            &mute_animation,
            &turn_animation,
            &hot_animation,
            &dial_animation,
            &turn_from,
            &displayed,
            event,
        );
    });

    let backend_id = match backend::pulseaudio::register_callback(redraw_signal, kind, name) {
        Ok(id) => Some(id),
        Err(e) => {
            log::error!("Failed to register PulseAudio callback: {e}");
            None
        }
    };
    let redraw_ping = builder.make_redraw_ping_with_func(|_| {});

    PulseAudioContext {
        backend_id,
        kind,
        edge,
        is_input,
        target,
        non_mute_color,
        mute_color,
        non_mute_text_color,
        mute_text_color,
        pop_animation,
        mute_animation,
        hot_animation,
        dial_animation,
        turn_animation,
        turn_from_vol,
        displayed_vol,
        alias_cache: AliasCache::default(),
        interaction,
        settle_timer,
        redraw_ping,
        draw_conf,
        progress_state: setup_event(edge, &w_conf, vinfo.into()),
        only_redraw_on_internal_update: w_conf.redraw_only_on_internal_update,
    }
}

pub fn speaker(
    builder: &mut WidgetBuilder,
    w_conf: SlideConfig,
    mut preset_conf: PulseAudioConfig,
) -> impl WidgetContext {
    let name = preset_conf.device.take();
    common(builder, w_conf, preset_conf, DeviceKind::Sink, name)
}

pub fn microphone(
    builder: &mut WidgetBuilder,
    w_conf: SlideConfig,
    mut preset_conf: PulseAudioConfig,
) -> impl WidgetContext {
    let name = preset_conf.device.take();
    common(builder, w_conf, preset_conf, DeviceKind::Source, name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::animation::AnimationList;
    use config::def::{
        shared::{CommonSize, NumOrRelative},
        widgets::slide::preset::Preset,
    };
    use smithay_client_toolkit::seat::pointer::AxisScroll;
    use util::color::parse_color;

    fn make_draw_conf_with(edge: Anchor, length: f64, obtuse_angle: f64) -> DrawConfig {
        let mut conf = SlideConfig {
            size: CommonSize {
                thickness: NumOrRelative::Num(40.0),
                length: NumOrRelative::Num(length),
            },
            border_width: 3,
            obtuse_angle,
            radius: 11.5,
            bg_color: parse_color("#101925").unwrap(),
            fg_color: parse_color("#18a558cc").unwrap(),
            border_color: parse_color("#18a558").unwrap(),
            fg_text_color: Some(parse_color("#ffffff").unwrap()),
            bg_text_color: Some(parse_color("#edf3fa").unwrap()),
            redraw_only_on_internal_update: false,
            scroll_unit: 0.02,
            preset: Preset::default(),
        };
        conf.size.calculate_relative((1920, 1080), edge);
        DrawConfig::new(edge, &conf)
    }

    fn make_draw_conf(edge: Anchor) -> DrawConfig {
        make_draw_conf_with(edge, 320.0, 120.0)
    }

    fn calc_horizontal(pos: (f64, f64)) -> f64 {
        ((pos.0 - 3.0) / 314.0).clamp(0.0, 1.0)
    }

    fn device_event(
        name: &str,
        vol: f64,
        is_muted: bool,
        device_index: Option<usize>,
        device_count: usize,
    ) -> AudioEvent {
        AudioEvent::DeviceChanged {
            device: DeviceInfo {
                name: name.into(),
                label: name.into(),
                device_index,
                device_count,
            },
            volume: VInfo { vol, is_muted },
        }
    }

    #[test]
    fn icon_click_switches_device_and_drag_from_icon_adjusts_volume_to_zero() {
        let conf = make_draw_conf(Anchor::TOP);
        let mut interaction = AudioInteraction::new(Anchor::TOP, &conf, true);

        // Hovering over the icon zone enables hot state when multiple devices exist.
        assert_eq!(
            interaction.handle_event(
                &MouseEvent::Motion((18.0, 20.0)),
                true,
                2,
                calc_horizontal,
                0.4,
                0.02
            ),
            PointerAction::Redraw
        );
        assert!(interaction.effective_hot(2));

        // Clicking inside icon zone with <= 4px drift switches device without changing volume.
        assert_eq!(
            interaction.handle_event(
                &MouseEvent::Press((18.0, 20.0), BTN_LEFT),
                true,
                2,
                calc_horizontal,
                0.4,
                0.02,
            ),
            PointerAction::Redraw
        );
        assert_eq!(
            interaction.handle_event(
                &MouseEvent::Motion((20.0, 20.0)),
                true,
                2,
                calc_horizontal,
                0.4,
                0.02,
            ),
            PointerAction::None
        );
        assert_eq!(
            interaction.handle_event(
                &MouseEvent::Release((20.0, 20.0), BTN_LEFT),
                true,
                2,
                calc_horizontal,
                0.4,
                0.02,
            ),
            PointerAction::SwitchDevice
        );

        // Starting a press on the icon and dragging left beyond 4px reaches 0% volume.
        assert_eq!(
            interaction.handle_event(
                &MouseEvent::Press((18.0, 20.0), BTN_LEFT),
                true,
                2,
                calc_horizontal,
                0.4,
                0.02,
            ),
            PointerAction::Redraw
        );
        assert_eq!(
            interaction.handle_event(
                &MouseEvent::Motion((2.0, 20.0)),
                true,
                2,
                calc_horizontal,
                0.4,
                0.02,
            ),
            PointerAction::SetVolume {
                vol: 0.0,
                schedule_settle: false,
            }
        );
        assert!(interaction.dial);
        assert_eq!(
            interaction.handle_event(
                &MouseEvent::Release((2.0, 20.0), BTN_LEFT),
                true,
                2,
                calc_horizontal,
                0.0,
                0.02,
            ),
            PointerAction::SetVolume {
                vol: 0.0,
                schedule_settle: true,
            }
        );
    }

    #[test]
    fn explicit_device_or_single_device_disables_switching() {
        let conf = make_draw_conf(Anchor::TOP);

        // Explicit device (can_switch = false) treats icon clicks as track volume changes.
        let mut pinned_device = AudioInteraction::new(Anchor::TOP, &conf, false);
        assert!(!pinned_device.effective_hot(3));
        assert!(matches!(
            pinned_device.handle_event(
                &MouseEvent::Press((18.0, 20.0), BTN_LEFT),
                true,
                3,
                calc_horizontal,
                0.5,
                0.02,
            ),
            PointerAction::SetVolume {
                schedule_settle: false,
                ..
            }
        ));

        // Default device with only 1 available device also disables switching.
        let mut single = AudioInteraction::new(Anchor::TOP, &conf, true);
        assert_eq!(
            single.handle_event(
                &MouseEvent::Motion((18.0, 20.0)),
                true,
                1,
                calc_horizontal,
                0.5,
                0.02
            ),
            PointerAction::None
        );
        assert!(!single.effective_hot(1));
        assert!(matches!(
            single.handle_event(
                &MouseEvent::Press((18.0, 20.0), BTN_LEFT),
                true,
                1,
                calc_horizontal,
                0.5,
                0.02,
            ),
            PointerAction::SetVolume {
                schedule_settle: false,
                ..
            }
        ));
    }

    #[test]
    fn scroll_and_right_click_behave_as_expected_and_all_edges_hit_test_icon() {
        for (edge, icon_pos, track_pos) in [
            (Anchor::TOP, (20.0, 20.0), (160.0, 20.0)),
            (Anchor::BOTTOM, (20.0, 20.0), (160.0, 20.0)),
            (Anchor::LEFT, (20.0, 300.0), (20.0, 160.0)),
            (Anchor::RIGHT, (20.0, 20.0), (20.0, 160.0)),
        ] {
            let conf = make_draw_conf(edge);
            let mut interaction = AudioInteraction::new(edge, &conf, true);
            assert!(
                interaction.is_in_icon_zone(icon_pos),
                "edge {edge:?} icon pos"
            );
            assert!(
                !interaction.is_in_icon_zone(track_pos),
                "edge {edge:?} track pos"
            );

            assert_eq!(
                interaction.handle_event(
                    &MouseEvent::Press(track_pos, BTN_RIGHT),
                    true,
                    2,
                    calc_horizontal,
                    0.5,
                    0.02,
                ),
                PointerAction::None
            );
            assert_eq!(
                interaction.handle_event(
                    &MouseEvent::Release(track_pos, BTN_RIGHT),
                    true,
                    2,
                    calc_horizontal,
                    0.5,
                    0.02,
                ),
                PointerAction::ToggleMute
            );

            let scroll = AxisScroll {
                absolute: 1.0,
                discrete: 1,
                stop: false,
                ..AxisScroll::default()
            };
            assert_eq!(
                interaction.handle_event(
                    &MouseEvent::Scroll(AxisScroll::default(), scroll),
                    true,
                    2,
                    calc_horizontal,
                    0.5,
                    0.02,
                ),
                PointerAction::SetVolume {
                    vol: 0.52,
                    schedule_settle: true,
                }
            );
            assert!(interaction.dial);
        }
    }

    #[test]
    fn drag_and_right_click_cancelled_across_unavailable_and_device_switch() {
        let conf = make_draw_conf(Anchor::TOP);
        let vinfo = Cell::new(VInfo::default());
        let mut target = ActiveTarget::default();
        let mut interaction = AudioInteraction::new(Anchor::TOP, &conf, true);
        let mut anims = AnimationList::new();
        let mute_anim = anims.new_transition(200, Curve::Linear);
        let turn_anim = anims.new_transition(TURN_ANIM_MS, Curve::Linear);
        let hot_anim = anims.new_transition(HOT_ANIM_MS, Curve::Linear);
        let dial_anim = anims.new_transition(DIAL_ANIM_MS, Curve::Linear);
        let turn_from = Cell::new(0.0);
        let displayed = Cell::new(0.0);

        let update =
            |target: &mut ActiveTarget, interaction: &mut AudioInteraction, event: AudioEvent| {
                apply_audio_event(
                    &vinfo,
                    target,
                    interaction,
                    &mute_anim,
                    &turn_anim,
                    &hot_anim,
                    &dial_anim,
                    &turn_from,
                    &displayed,
                    event,
                );
            };

        let press_l = MouseEvent::Press((120.0, 20.0), BTN_LEFT);
        let motion_l = MouseEvent::Motion((180.0, 20.0));
        let release_l = MouseEvent::Release((200.0, 20.0), BTN_LEFT);
        let press_r = MouseEvent::Press((120.0, 20.0), BTN_RIGHT);
        let release_r = MouseEvent::Release((120.0, 20.0), BTN_RIGHT);

        // No device: presses/releases are ignored.
        assert_eq!(
            interaction.handle_event(
                &press_r,
                target.has_device(),
                target.device_count(),
                calc_horizontal,
                0.0,
                0.02
            ),
            PointerAction::None
        );

        // Device A arrives; start drag then become Unavailable -> drag cancelled and state reset.
        update(
            &mut target,
            &mut interaction,
            device_event("a", 0.5, true, Some(0), 2),
        );
        assert!(matches!(
            interaction.handle_event(
                &press_l,
                target.has_device(),
                target.device_count(),
                calc_horizontal,
                0.5,
                0.02
            ),
            PointerAction::SetVolume { .. }
        ));
        update(&mut target, &mut interaction, AudioEvent::Unavailable);
        assert_eq!(vinfo.get(), VInfo::default());
        assert_eq!(mute_anim.borrow().progress(), 0.0);
        assert_eq!(
            interaction.handle_event(
                &release_l,
                target.has_device(),
                target.device_count(),
                calc_horizontal,
                0.0,
                0.02
            ),
            PointerAction::None
        );

        // Device B arrives; stale motion does not drag, right release without press does not mute.
        update(
            &mut target,
            &mut interaction,
            device_event("b", 0.4, false, Some(1), 2),
        );
        assert_eq!(
            interaction.handle_event(
                &motion_l,
                target.has_device(),
                target.device_count(),
                calc_horizontal,
                0.4,
                0.02
            ),
            PointerAction::None
        );
        assert_eq!(
            interaction.handle_event(
                &release_r,
                target.has_device(),
                target.device_count(),
                calc_horizontal,
                0.4,
                0.02
            ),
            PointerAction::None
        );

        // Press left on B, switch to C -> motion & release cancelled.
        assert!(matches!(
            interaction.handle_event(
                &press_l,
                target.has_device(),
                target.device_count(),
                calc_horizontal,
                0.4,
                0.02
            ),
            PointerAction::SetVolume { .. }
        ));
        update(
            &mut target,
            &mut interaction,
            device_event("c", 0.8, false, Some(0), 2),
        );
        assert_eq!(
            interaction.handle_event(
                &motion_l,
                target.has_device(),
                target.device_count(),
                calc_horizontal,
                0.8,
                0.02
            ),
            PointerAction::None
        );
        assert_eq!(
            interaction.handle_event(
                &release_l,
                target.has_device(),
                target.device_count(),
                calc_horizontal,
                0.8,
                0.02
            ),
            PointerAction::None
        );

        // Press right on C, switch to B -> right release does NOT mute B.
        interaction.handle_event(
            &press_r,
            target.has_device(),
            target.device_count(),
            calc_horizontal,
            0.8,
            0.02,
        );
        update(
            &mut target,
            &mut interaction,
            device_event("b", 0.4, false, Some(1), 2),
        );
        assert_eq!(
            interaction.handle_event(
                &release_r,
                target.has_device(),
                target.device_count(),
                calc_horizontal,
                0.4,
                0.02
            ),
            PointerAction::None
        );

        // Press & release right on same device B -> toggles mute once.
        interaction.handle_event(
            &press_r,
            target.has_device(),
            target.device_count(),
            calc_horizontal,
            0.4,
            0.02,
        );
        assert_eq!(
            interaction.handle_event(
                &release_r,
                target.has_device(),
                target.device_count(),
                calc_horizontal,
                0.4,
                0.02
            ),
            PointerAction::ToggleMute
        );
        assert_eq!(
            interaction.handle_event(
                &release_r,
                target.has_device(),
                target.device_count(),
                calc_horizontal,
                0.4,
                0.02
            ),
            PointerAction::None
        );
    }

    #[test]
    fn audio_overlay_renders_on_all_edges_and_states() {
        let mut cache = AliasCache::default();
        for edge in [Anchor::TOP, Anchor::BOTTOM, Anchor::LEFT, Anchor::RIGHT] {
            let conf = make_draw_conf(edge);
            let layout = resolve_overlay_layout(conf.inner_size(), conf.safe_side_inset());
            for (is_input, is_muted, dial_progress, hot_progress, turn_progress) in [
                (false, false, 0.0, 0.0, 1.0),
                (false, true, 0.0, 1.0, 0.5),
                (true, false, 1.0, 0.0, 1.0),
                (true, true, 0.4, 0.5, 0.8),
            ] {
                let overlay = draw_audio_overlay(
                    conf.inner_size(),
                    &layout,
                    &AudioOverlayState {
                        is_input,
                        is_muted,
                        has_device: true,
                        can_switch: true,
                        device_label: "PlayStation Link Adapter With Very Long Name",
                        device_index: Some(1),
                        device_count: 3,
                        progress: 0.47,
                        reveal_progress: 1.0,
                        dial_progress,
                        hot_progress,
                        turn_progress,
                    },
                    &mut cache,
                );
                let surf = conf.draw_with_overlay(edge, 0.47, &overlay);
                match edge {
                    Anchor::TOP | Anchor::BOTTOM => {
                        assert_eq!((surf.width(), surf.height()), (320, 40));
                    }
                    Anchor::LEFT | Anchor::RIGHT => {
                        assert_eq!((surf.width(), surf.height()), (40, 320));
                    }
                    _ => unreachable!(),
                }
            }
        }
    }

    #[test]
    fn collapsed_overlay_is_blank_and_alias_rendering_is_cached() {
        let conf = make_draw_conf(Anchor::TOP);
        let layout = resolve_overlay_layout(conf.inner_size(), conf.safe_side_inset());
        let mut cache = AliasCache::default();

        // Collapsed state (reveal_progress = 0.0) hides all foreground elements including marks.
        let mut collapsed = draw_audio_overlay(
            conf.inner_size(),
            &layout,
            &AudioOverlayState {
                is_input: false,
                is_muted: false,
                has_device: true,
                can_switch: true,
                device_label: "PlayStation Link Adapter",
                device_index: Some(0),
                device_count: 3,
                progress: 0.47,
                reveal_progress: 0.0,
                dial_progress: 0.0,
                hot_progress: 0.0,
                turn_progress: 1.0,
            },
            &mut cache,
        );
        let data = collapsed.data().unwrap();
        assert!(
            data.iter().all(|&b| b == 0),
            "collapsed overlay must have no visible pixels"
        );
        assert_eq!(cache.misses, 0);

        // Repeated draws with the same label reuse the cached alias surface.
        for _ in 0..3 {
            let _ = draw_audio_overlay(
                conf.inner_size(),
                &layout,
                &AudioOverlayState {
                    is_input: false,
                    is_muted: false,
                    has_device: true,
                    can_switch: true,
                    device_label: "PlayStation Link Adapter With Very Long Name",
                    device_index: Some(0),
                    device_count: 3,
                    progress: 0.47,
                    reveal_progress: 1.0,
                    dial_progress: 0.0,
                    hot_progress: 0.0,
                    turn_progress: 1.0,
                },
                &mut cache,
            );
        }
        assert_eq!(cache.misses, 1);

        // Changing the label invalidates and re-renders once.
        let _ = draw_audio_overlay(
            conf.inner_size(),
            &layout,
            &AudioOverlayState {
                is_input: false,
                is_muted: false,
                has_device: true,
                can_switch: true,
                device_label: "Built-in Speakers",
                device_index: Some(1),
                device_count: 3,
                progress: 0.47,
                reveal_progress: 1.0,
                dial_progress: 0.0,
                hot_progress: 0.0,
                turn_progress: 1.0,
            },
            &mut cache,
        );
        assert_eq!(cache.misses, 2);
    }

    #[test]
    fn slanted_bevel_and_short_sliders_stay_within_safe_area_and_degrade_cleanly() {
        let conf = make_draw_conf(Anchor::TOP);
        let inset = conf.safe_side_inset();
        assert!(
            inset > 15.0,
            "expected 120deg bevel inset > 15px, got {inset}"
        );

        let layout = draw::compute_layout(conf.inner_size(), inset, 75.0, 24);
        assert!(layout.show_icon);
        assert!(layout.show_name);
        assert!(layout.content_left >= inset);
        assert!(layout.readout_rest_x + 75.0 <= layout.content_right);

        // Medium-short bar drops device name while keeping icon + readout inside bevel.
        let compact = draw::compute_layout((150.0, 37.0), inset, 62.0, 20);
        assert!(compact.show_icon);
        assert!(!compact.show_name);
        assert!(compact.readout_rest_x + 62.0 <= compact.content_right);

        // Very short bar drops icon & name and centers readout cleanly inside safe bounds.
        let minimal = draw::compute_layout((96.0, 37.0), inset, 50.0, 18);
        assert!(!minimal.show_icon);
        assert!(!minimal.show_name);
        assert!(minimal.readout_rest_x >= minimal.content_left);
        assert!(minimal.readout_rest_x + 50.0 <= minimal.content_right);

        // Unavailable device renders cleanly without panicking.
        let resolved = resolve_overlay_layout(conf.inner_size(), inset);
        let mut cache = AliasCache::default();
        let empty_overlay = draw_audio_overlay(
            conf.inner_size(),
            &resolved,
            &AudioOverlayState {
                is_input: false,
                is_muted: false,
                has_device: false,
                can_switch: true,
                device_label: "",
                device_index: Some(0),
                device_count: 0,
                progress: 0.0,
                reveal_progress: 1.0,
                dial_progress: 0.0,
                hot_progress: 0.0,
                turn_progress: 1.0,
            },
            &mut cache,
        );
        let surf = conf.draw_with_overlay(Anchor::TOP, 0.0, &empty_overlay);
        assert_eq!((surf.width(), surf.height()), (320, 40));
    }

    #[test]
    fn short_sliders_share_layout_between_draw_and_hit_test_without_hidden_hotspot() {
        for (length, angle) in [(100.0, 90.0), (128.0, 120.0), (128.0, 90.0)] {
            let conf = make_draw_conf_with(Anchor::TOP, length, angle);
            let mut interaction = AudioInteraction::new(Anchor::TOP, &conf, true);
            let layout = interaction.layout;

            // Clicking the left icon region must only trigger SwitchDevice when the icon is visible.
            let click_x = conf.border_width() as f64 + layout.content_left + layout.lead * 0.5;
            let press = interaction.handle_event(
                &MouseEvent::Press((click_x, 20.0), BTN_LEFT),
                true,
                2,
                calc_horizontal,
                0.5,
                0.02,
            );
            let release = interaction.handle_event(
                &MouseEvent::Release((click_x, 20.0), BTN_LEFT),
                true,
                2,
                calc_horizontal,
                0.5,
                0.02,
            );

            if layout.show_icon {
                assert!(interaction.is_in_icon_zone((click_x, 20.0)));
                assert_eq!(press, PointerAction::Redraw);
                assert_eq!(release, PointerAction::SwitchDevice);
            } else {
                assert!(!interaction.is_in_icon_zone((click_x, 20.0)));
                assert!(!interaction.switch_enabled(2));
                assert!(matches!(press, PointerAction::SetVolume { .. }));
                assert!(matches!(release, PointerAction::SetVolume { .. }));
            }

            // Rendering at 7% and 100% uses the same resolved layout (icon never flickers away).
            let mut cache = AliasCache::default();
            for progress in [0.07, 1.0] {
                let overlay = draw_audio_overlay(
                    conf.inner_size(),
                    &layout,
                    &AudioOverlayState {
                        is_input: true,
                        is_muted: false,
                        has_device: true,
                        can_switch: true,
                        device_label: "PlayStation Link",
                        device_index: Some(0),
                        device_count: 2,
                        progress,
                        reveal_progress: 1.0,
                        dial_progress: 0.0,
                        hot_progress: 0.0,
                        turn_progress: 1.0,
                    },
                    &mut cache,
                );
                let _ = conf.draw_with_overlay(Anchor::TOP, progress, &overlay);
            }
        }
    }

    #[test]
    fn zero_scroll_events_do_not_adjust_volume_or_mutate_dial_state() {
        let conf = make_draw_conf(Anchor::TOP);
        let mut interaction = AudioInteraction::new(Anchor::TOP, &conf, true);

        // 1. Pure horizontal scroll
        let horiz = AxisScroll {
            absolute: 15.0,
            discrete: 1,
            stop: false,
            ..AxisScroll::default()
        };
        assert_eq!(
            interaction.handle_event(
                &MouseEvent::Scroll(horiz, AxisScroll::default()),
                true,
                2,
                calc_horizontal,
                0.5,
                0.02,
            ),
            PointerAction::None
        );
        assert!(!interaction.dial);

        // 2. axis_stop with zero vertical delta
        let stop = AxisScroll {
            absolute: 0.0,
            discrete: 0,
            stop: true,
            ..AxisScroll::default()
        };
        assert_eq!(
            interaction.handle_event(
                &MouseEvent::Scroll(AxisScroll::default(), stop),
                true,
                2,
                calc_horizontal,
                0.5,
                0.02,
            ),
            PointerAction::None
        );
        assert!(!interaction.dial);

        // 3. Zero displacement event
        assert_eq!(
            interaction.handle_event(
                &MouseEvent::Scroll(AxisScroll::default(), AxisScroll::default()),
                true,
                2,
                calc_horizontal,
                0.5,
                0.02,
            ),
            PointerAction::None
        );
        assert!(!interaction.dial);

        // 4. Normal positive and negative vertical scroll
        let up = AxisScroll {
            absolute: 1.0,
            discrete: 1,
            stop: false,
            ..AxisScroll::default()
        };
        assert_eq!(
            interaction.handle_event(
                &MouseEvent::Scroll(AxisScroll::default(), up),
                true,
                2,
                calc_horizontal,
                0.5,
                0.02,
            ),
            PointerAction::SetVolume {
                vol: 0.52,
                schedule_settle: true,
            }
        );
        assert!(interaction.dial);

        let down = AxisScroll {
            absolute: -2.0,
            discrete: -2,
            stop: false,
            ..AxisScroll::default()
        };
        match interaction.handle_event(
            &MouseEvent::Scroll(AxisScroll::default(), down),
            true,
            2,
            calc_horizontal,
            0.52,
            0.02,
        ) {
            PointerAction::SetVolume {
                vol,
                schedule_settle: true,
            } => assert!((vol - 0.48).abs() < 1e-9, "expected ~0.48, got {vol}"),
            other => panic!("unexpected action: {other:?}"),
        }

        // 5. Already in dial state: zero scroll returns None and leaves dial untouched
        assert!(interaction.dial);
        assert_eq!(
            interaction.handle_event(
                &MouseEvent::Scroll(AxisScroll::default(), stop),
                true,
                2,
                calc_horizontal,
                0.48,
                0.02,
            ),
            PointerAction::None
        );
        assert!(interaction.dial);

        // 6. Current volume > 100% (e.g. 125%): zero scroll must not clamp or return SetVolume
        assert_eq!(
            interaction.handle_event(
                &MouseEvent::Scroll(horiz, AxisScroll::default()),
                true,
                2,
                calc_horizontal,
                1.25,
                0.02,
            ),
            PointerAction::None
        );
    }

    #[test]
    fn alias_truncation_and_icon_stay_stable_across_volume_digit_changes() {
        let conf = make_draw_conf(Anchor::TOP);
        let layout = resolve_overlay_layout(conf.inner_size(), conf.safe_side_inset());
        assert!(layout.show_icon);
        assert!(layout.show_name);

        let mut cache = AliasCache::default();
        for progress in [0.0, 0.0999, 0.10, 0.9999, 1.0, 1.25] {
            let overlay = draw_audio_overlay(
                conf.inner_size(),
                &layout,
                &AudioOverlayState {
                    is_input: false,
                    is_muted: false,
                    has_device: true,
                    can_switch: true,
                    device_label: "PlayStation Link Adapter With Very Long Name",
                    device_index: Some(0),
                    device_count: 3,
                    progress,
                    reveal_progress: 1.0,
                    dial_progress: 0.0,
                    hot_progress: 0.0,
                    turn_progress: 1.0,
                },
                &mut cache,
            );
            let _ = conf.draw_with_overlay(Anchor::TOP, progress, &overlay);
        }
        assert_eq!(
            cache.misses, 1,
            "volume changes across 0%..125% must not invalidate AliasCache"
        );
    }

    #[test]
    fn hidpi_scales_layout_proportionally_without_1x_clamping() {
        for angle in [90.0, 120.0] {
            for edge in [Anchor::TOP, Anchor::BOTTOM, Anchor::LEFT, Anchor::RIGHT] {
                let make_scaled = |scale: f64| {
                    let mut w_conf = SlideConfig {
                        size: CommonSize {
                            thickness: NumOrRelative::Num(40.0 * scale),
                            length: NumOrRelative::Num(320.0 * scale),
                        },
                        border_width: (3.0 * scale).round() as i32,
                        obtuse_angle: angle,
                        radius: 11.5 * scale,
                        bg_color: parse_color("#101925").unwrap(),
                        fg_color: parse_color("#18a558cc").unwrap(),
                        border_color: parse_color("#18a558").unwrap(),
                        fg_text_color: Some(parse_color("#ffffff").unwrap()),
                        bg_text_color: Some(parse_color("#edf3fa").unwrap()),
                        redraw_only_on_internal_update: false,
                        scroll_unit: 0.02,
                        preset: Preset::default(),
                    };
                    w_conf.size.calculate_relative((3840, 2160), edge);
                    DrawConfig::new(edge, &w_conf)
                };

                let c1 = make_scaled(1.0);
                let c15 = make_scaled(1.5);
                let c2 = make_scaled(2.0);

                let i1 = AudioInteraction::new(edge, &c1, true);
                let i15 = AudioInteraction::new(edge, &c15, true);
                let i2 = AudioInteraction::new(edge, &c2, true);

                let l1 = i1.layout;
                let l15 = i15.layout;
                let l2 = i2.layout;

                assert!(l1.show_icon && l15.show_icon && l2.show_icon);
                assert!(l1.show_name && l15.show_name && l2.show_name);
                assert!(l1.show_scale && l15.show_scale && l2.show_scale);

                // Font size, lead width, and drag threshold scale ~1.5x and ~2x.
                let ratio_font_2 = (l2.readout_font_size as f64) / (l1.readout_font_size as f64);
                let ratio_lead_2 = l2.lead / l1.lead;
                let ratio_lead_15 = l15.lead / l1.lead;
                assert!(
                    (ratio_font_2 - 2.0).abs() < 0.15,
                    "2x font ratio expected ~2.0, got {ratio_font_2}"
                );
                assert!(
                    (ratio_lead_2 - 2.0).abs() < 0.1,
                    "2x lead ratio expected ~2.0, got {ratio_lead_2}"
                );
                assert!(
                    (ratio_lead_15 - 1.5).abs() < 0.1,
                    "1.5x lead ratio expected ~1.5, got {ratio_lead_15}"
                );
                assert!((i2.drag_threshold / i1.drag_threshold - 2.0).abs() < 0.1);
            }
        }
    }

    #[test]
    fn settle_timer_replaces_existing_timer_and_cleans_up_on_cancel_and_drop() {
        let mut event_loop: calloop::EventLoop<'static, ()> =
            calloop::EventLoop::try_new().unwrap();
        let handle = event_loop.handle();
        let fired = Rc::new(Cell::new(0usize));

        // 1. 100 consecutive reschedules only fire once after the final delay.
        {
            let timer = SettleTimer::new(handle.clone());
            for _ in 0..100 {
                let fired_clone = fired.clone();
                timer.schedule(Duration::from_millis(20), move || {
                    fired_clone.set(fired_clone.get() + 1);
                });
            }
            assert!(timer.is_armed());
            event_loop
                .dispatch(Some(Duration::from_millis(60)), &mut ())
                .unwrap();
            assert_eq!(fired.get(), 1);
            assert!(!timer.is_armed());
        }

        // 2. Cancel prevents firing (e.g., drag started before settle).
        {
            let timer = SettleTimer::new(handle.clone());
            let fired_clone = fired.clone();
            timer.schedule(Duration::from_millis(20), move || {
                fired_clone.set(fired_clone.get() + 1);
            });
            timer.cancel();
            assert!(!timer.is_armed());
            event_loop
                .dispatch(Some(Duration::from_millis(50)), &mut ())
                .unwrap();
            assert_eq!(fired.get(), 1);
        }

        // 3. Dropping the timer removes it from calloop so no callback fires.
        {
            let timer = SettleTimer::new(handle);
            let fired_clone = fired.clone();
            timer.schedule(Duration::from_millis(20), move || {
                fired_clone.set(fired_clone.get() + 1);
            });
            drop(timer);
            event_loop
                .dispatch(Some(Duration::from_millis(50)), &mut ())
                .unwrap();
            assert_eq!(fired.get(), 1);
        }
    }

    #[test]
    fn monitor_source_overlay_renders_device_without_highlighting_any_mark() {
        let conf = make_draw_conf(Anchor::TOP);
        let layout = resolve_overlay_layout(conf.inner_size(), conf.safe_side_inset());
        let mut cache = AliasCache::default();

        let mut with_active = draw_audio_overlay(
            conf.inner_size(),
            &layout,
            &AudioOverlayState {
                is_input: true,
                is_muted: false,
                has_device: true,
                can_switch: true,
                device_label: "Monitor of Speakers",
                device_index: Some(0),
                device_count: 2,
                progress: 0.5,
                reveal_progress: 1.0,
                dial_progress: 0.0,
                hot_progress: 0.0,
                turn_progress: 1.0,
            },
            &mut cache,
        );
        let mut without_active = draw_audio_overlay(
            conf.inner_size(),
            &layout,
            &AudioOverlayState {
                is_input: true,
                is_muted: false,
                has_device: true,
                can_switch: true,
                device_label: "Monitor of Speakers",
                device_index: None,
                device_count: 2,
                progress: 0.5,
                reveal_progress: 1.0,
                dial_progress: 0.0,
                hot_progress: 0.0,
                turn_progress: 1.0,
            },
            &mut cache,
        );

        // Compare the bottom marks strip: `with_active` has higher alpha pixels (0.90)
        // than `without_active` (all marks at 0.24).
        let h = with_active.height() as usize;
        let stride = with_active.stride() as usize;
        let max_alpha_bottom = |surf: &mut ImageSurface| -> u8 {
            let data = surf.data().unwrap();
            let mut max_a = 0u8;
            for y in (h - 6)..h {
                for x in (layout.name_x as usize)..((layout.name_x + 30.0) as usize) {
                    let a = data[y * stride + x * 4 + 3];
                    max_a = max_a.max(a);
                }
            }
            max_a
        };
        let active_max = max_alpha_bottom(&mut with_active);
        let monitor_max = max_alpha_bottom(&mut without_active);
        assert!(
            active_max > 180,
            "expected active mark alpha > 180, got {active_max}"
        );
        assert!(
            monitor_max > 30 && monitor_max < 100,
            "expected monitor marks all dimmed (30..100), got {monitor_max}"
        );
    }
}
