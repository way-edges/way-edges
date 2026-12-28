use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use cairo::ImageSurface;
use smithay_client_toolkit::seat::pointer::{BTN_LEFT, BTN_RIGHT};
use system_tray::client::ActivateRequest;

use backend::tray::{
    item::{MenuItem, RootMenu, Tray},
    tray_about_to_show_menuitem, tray_active_request,
};
use config::def::widgets::wrapbox::tray::TrayConfig;

use crate::{
    animation::{AnimationList, ToggleAnimationRc, ToggleDirection},
    buffer::Buffer,
    mouse_state::MouseEvent,
};

use super::{draw::apply_presence_transition, layout::TrayLayout};

#[derive(Default, Debug)]
struct MenuHoverState {
    from: HashMap<i32, f64>,
    target: Option<i32>,
}

impl MenuHoverState {
    fn retarget(&mut self, target: Option<i32>, progress: f64) -> bool {
        if self.target == target {
            return false;
        }
        self.from = self
            .from
            .keys()
            .copied()
            .chain(self.target)
            .map(|id| (id, self.opacity(id, progress)))
            .filter(|(_, opacity)| *opacity > 0.0)
            .collect();
        self.target = target;
        true
    }

    fn opacity(&self, id: i32, progress: f64) -> f64 {
        let from = self.from.get(&id).copied().unwrap_or_default();
        let to = if self.target == Some(id) { 1.0 } else { 0.0 };
        from + (to - from) * progress.clamp(0.0, 1.0)
    }

    fn retain_ids(&mut self, valid_ids: &HashSet<i32>, progress: f64) -> bool {
        self.from.retain(|id, _| valid_ids.contains(id));
        if let Some(target) = self.target {
            if !valid_ids.contains(&target) {
                return self.retarget(None, progress);
            }
        }
        false
    }
}

#[derive(Debug)]
pub struct SubmenuSlot {
    pub parent_id: i32,
    pub animation: ToggleAnimationRc,
    pub from_size: (f64, f64),
    pub last_size: (f64, f64),
}

#[derive(Debug)]
pub struct MenuState {
    pub open_state: Box<[i32]>,
    submenu_slots: Vec<SubmenuSlot>,
    hover: MenuHoverState,
    hover_animation: ToggleAnimationRc,
}

impl MenuState {
    pub fn new(conf: &TrayConfig, animations: &mut AnimationList) -> Self {
        let hover_animation = animations.new_transition_finished(
            conf.hover_transition_duration,
            conf.hover_animation_curve,
            ToggleDirection::Forward,
        );
        Self {
            open_state: Box::default(),
            submenu_slots: Vec::new(),
            hover: MenuHoverState::default(),
            hover_animation,
        }
    }

    pub fn submenu_slots(&self) -> &[SubmenuSlot] {
        &self.submenu_slots
    }

    pub fn submenu_slots_mut(&mut self) -> &mut [SubmenuSlot] {
        &mut self.submenu_slots
    }

    pub fn hover_opacity(&self, id: i32) -> f64 {
        let progress = self.hover_animation.borrow().progress_abs().clamp(0.0, 1.0);
        self.hover.opacity(id, progress)
    }

    fn set_hovering(&mut self, target: Option<i32>) -> bool {
        let progress = self.hover_animation.borrow().progress_abs().clamp(0.0, 1.0);
        if self.hover.retarget(target, progress) {
            self.hover_animation.borrow_mut().restart();
            true
        } else {
            false
        }
    }

    fn set_open_id(
        &mut self,
        mut id_chain: Vec<i32>,
        conf: &TrayConfig,
        animations: &mut AnimationList,
    ) {
        let clicked_one = id_chain.last().unwrap();
        if self.open_state.contains(clicked_one) {
            id_chain.pop();
        }
        self.open_state = id_chain.into_boxed_slice();
        self.sync_submenu_animations(conf, animations);
    }

    fn sync_submenu_animations(&mut self, conf: &TrayConfig, animations: &mut AnimationList) {
        for level in 0..self.open_state.len() {
            let target_id = self.open_state[level];
            if level < self.submenu_slots.len() {
                if self.submenu_slots[level].parent_id == target_id {
                    self.submenu_slots[level]
                        .animation
                        .borrow_mut()
                        .set_direction(ToggleDirection::Forward);
                } else {
                    let prev_w: f64 = self.submenu_slots[level..]
                        .iter()
                        .map(|slot| slot.last_size.0)
                        .sum();
                    let prev_h: f64 = self.submenu_slots[level..]
                        .iter()
                        .map(|slot| slot.last_size.1)
                        .fold(0.0, f64::max);
                    for slot in self.submenu_slots.drain(level + 1..) {
                        animations.remove_item(&slot.animation);
                    }
                    let slot = &mut self.submenu_slots[level];
                    slot.parent_id = target_id;
                    slot.from_size = (prev_w, prev_h);
                    slot.animation.borrow_mut().restart();
                }
            } else {
                let animation = animations.new_transition_finished(
                    conf.transition_duration,
                    conf.animation_curve,
                    ToggleDirection::Backward,
                );
                animation
                    .borrow_mut()
                    .set_direction(ToggleDirection::Forward);
                self.submenu_slots.push(SubmenuSlot {
                    parent_id: target_id,
                    animation,
                    from_size: (0.0, 0.0),
                    last_size: (0.0, 0.0),
                });
            }
        }

        for slot in self.submenu_slots.iter_mut().skip(self.open_state.len()) {
            slot.from_size = (0.0, 0.0);
            slot.animation
                .borrow_mut()
                .set_direction(ToggleDirection::Backward);
        }
    }

    pub fn prune_finished_submenus(&mut self, animations: &mut AnimationList) {
        for slot in &mut self.submenu_slots {
            let anim = slot.animation.borrow();
            if anim.direction == ToggleDirection::Forward
                && !anim.is_in_progress()
                && anim.progress() >= 1.0
            {
                slot.from_size = (0.0, 0.0);
            }
        }

        while let Some(last) = self.submenu_slots.last() {
            let can_remove = {
                let anim = last.animation.borrow();
                anim.direction == ToggleDirection::Backward
                    && !anim.is_in_progress()
                    && anim.progress() <= 0.0
            };
            if can_remove {
                let removed = self.submenu_slots.pop().unwrap();
                animations.remove_item(&removed.animation);
            } else {
                break;
            }
        }
    }

    pub fn prune_missing_submenu_from(&mut self, depth: usize, animations: &mut AnimationList) {
        if depth < self.submenu_slots.len() {
            for slot in self.submenu_slots.drain(depth..) {
                animations.remove_item(&slot.animation);
            }
        }
    }

    fn clear_menu(&mut self, animations: &mut AnimationList) {
        self.open_state = Box::default();
        self.prune_missing_submenu_from(0, animations);
        self.hover = MenuHoverState::default();
        self.hover_animation
            .borrow_mut()
            .finish_at(ToggleDirection::Forward);
    }

    fn filter_state_with_new_menu(
        &mut self,
        menu: &RootMenu,
        conf: &TrayConfig,
        animations: &mut AnimationList,
    ) {
        fn collect_ids(items: &[MenuItem], out: &mut HashSet<i32>) {
            for item in items {
                out.insert(item.id);
                if let Some(sub) = &item.submenu {
                    collect_ids(sub, out);
                }
            }
        }

        let mut valid_ids = HashSet::new();
        collect_ids(&menu.submenus, &mut valid_ids);

        if !self.open_state.is_empty() {
            let mut new_open_state = Vec::with_capacity(self.open_state.len());
            let mut current_items: &[MenuItem] = &menu.submenus;
            for &id in self.open_state.iter() {
                if let Some(found) = current_items
                    .iter()
                    .find(|item| item.id == id && item.submenu.is_some())
                {
                    new_open_state.push(id);
                    current_items = found.submenu.as_deref().unwrap();
                } else {
                    break;
                }
            }
            self.open_state = new_open_state.into_boxed_slice();
        }
        self.sync_submenu_animations(conf, animations);

        let progress = self.hover_animation.borrow().progress_abs().clamp(0.0, 1.0);
        if self.hover.retain_ids(&valid_ids, progress) {
            self.hover_animation.borrow_mut().restart();
        }
    }

    pub fn has_in_progress_animation(&self) -> bool {
        self.hover_animation.borrow().is_in_progress()
            || self
                .submenu_slots
                .iter()
                .any(|slot| slot.animation.borrow().is_in_progress())
    }

    pub fn cleanup(&mut self, animations: &mut AnimationList) {
        animations.remove_item(&self.hover_animation);
        for slot in self.submenu_slots.drain(..) {
            animations.remove_item(&slot.animation);
        }
    }
}

#[derive(Debug)]
struct MenuIDTreeNode {
    id: i32,
    sub: Option<Vec<MenuIDTreeNode>>,
}
impl MenuIDTreeNode {
    fn from_root_menu(root: &RootMenu) -> Self {
        Self {
            id: root.id,
            sub: Some(Self::from_menu(&root.submenus)),
        }
    }
    fn from_menu(menu: &[MenuItem]) -> Vec<Self> {
        menu.iter()
            .map(|m| Self {
                id: m.id,
                sub: m.submenu.as_deref().map(Self::from_menu),
            })
            .collect()
    }
}

#[derive(Debug)]
struct TrayCacheData {
    dest: Arc<String>,
    menu_path: Option<String>,
    menu_id_tree: Option<MenuIDTreeNode>,
}

#[derive(Debug)]
pub struct TrayState {
    tray_cache_data: TrayCacheData,
    pub menu_state: MenuState,
    pub is_open: bool,
    pub updated: bool,
    did_last_frame: bool,
    removing: bool,

    open_animation: ToggleAnimationRc,
    presence_animation: ToggleAnimationRc,

    layout: TrayLayout,
    buffer: Buffer,
    rendered_buffer: Buffer,
}

// update
impl TrayState {
    pub fn new(
        dest: Arc<String>,
        tray: &Tray,
        conf: &TrayConfig,
        animations: &mut AnimationList,
        animate_appear: bool,
    ) -> Self {
        let open_animation = animations.new_transition_finished(
            conf.transition_duration,
            conf.animation_curve,
            ToggleDirection::Backward,
        );
        let presence_animation = if animate_appear && conf.transition_duration > 0 {
            let anim = animations.new_transition_finished(
                conf.transition_duration,
                conf.animation_curve,
                ToggleDirection::Backward,
            );
            anim.borrow_mut().set_direction(ToggleDirection::Forward);
            anim
        } else {
            animations.new_transition_finished(
                conf.transition_duration,
                conf.animation_curve,
                ToggleDirection::Forward,
            )
        };

        Self {
            tray_cache_data: TrayCacheData {
                dest,
                menu_path: tray.menu_path.clone(),
                menu_id_tree: tray.menu.as_ref().map(MenuIDTreeNode::from_root_menu),
            },
            menu_state: MenuState::new(conf, animations),

            is_open: false,
            updated: true,
            did_last_frame: true,
            removing: false,
            open_animation,
            presence_animation,
            layout: TrayLayout::default(),
            buffer: Buffer::default(),
            rendered_buffer: Buffer::default(),
        }
    }

    pub fn update_tray(
        &mut self,
        tray: &Tray,
        conf: &TrayConfig,
        animations: &mut AnimationList,
    ) {
        self.updated = true;
        self.tray_cache_data.menu_path = tray.menu_path.clone();
        if let Some(menu) = tray.menu.as_ref() {
            self.tray_cache_data.menu_id_tree = Some(MenuIDTreeNode::from_root_menu(menu));
            self.menu_state
                .filter_state_with_new_menu(menu, conf, animations);
        } else {
            self.tray_cache_data.menu_id_tree = None;
            self.menu_state.clear_menu(animations);
        }
    }

    pub fn open_progress(&self) -> f64 {
        self.open_animation.borrow().progress().clamp(0.0, 1.0)
    }

    pub fn presence_progress(&self) -> f64 {
        self.presence_animation.borrow().progress().clamp(0.0, 1.0)
    }

    pub fn has_in_progress_animation(&self) -> bool {
        self.open_animation.borrow().is_in_progress()
            || self.presence_animation.borrow().is_in_progress()
            || self.menu_state.has_in_progress_animation()
    }

    pub fn start_remove(&mut self) {
        if self.removing {
            return;
        }
        self.removing = true;
        self.updated = true;
        self.presence_animation
            .borrow_mut()
            .set_direction(ToggleDirection::Backward);
    }

    pub fn cancel_remove(
        &mut self,
        tray: &Tray,
        conf: &TrayConfig,
        animations: &mut AnimationList,
    ) {
        self.removing = false;
        self.presence_animation
            .borrow_mut()
            .set_direction(ToggleDirection::Forward);
        self.update_tray(tray, conf, animations);
    }

    pub fn is_removing(&self) -> bool {
        self.removing
    }

    pub fn is_remove_finished(&self) -> bool {
        self.removing
            && !self.presence_animation.borrow().is_in_progress()
            && self.presence_progress() <= 0.0
    }

    pub fn cleanup(&mut self, animations: &mut AnimationList) {
        animations.remove_item(&self.open_animation);
        animations.remove_item(&self.presence_animation);
        self.menu_state.cleanup(animations);
    }
}

// proxy request
impl TrayState {
    fn send_active_request(req: ActivateRequest) {
        tray_active_request(req)
    }
    fn tray_clicked_req(&self) {
        let address = String::clone(&self.tray_cache_data.dest);
        Self::send_active_request(ActivateRequest::Default {
            address,
            x: 0,
            y: 0,
        });
    }
    fn menu_item_clicked_req(&self, submenu_id: i32) {
        if let Some(menu_path) = self.tray_cache_data.menu_path.as_ref() {
            let address = String::clone(&self.tray_cache_data.dest);
            let menu_path = menu_path.clone();

            Self::send_active_request(ActivateRequest::MenuItem {
                address,
                menu_path,
                submenu_id,
            });
        }
    }
    fn menuitem_about_to_show(&self, menuitem_id: i32) {
        if let Some(path) = self.tray_cache_data.menu_path.as_ref() {
            tray_about_to_show_menuitem(
                self.tray_cache_data.dest.to_string(),
                path.to_string(),
                menuitem_id,
            );
        }
    }
}

// content
impl TrayState {
    // recalculate id chain
    // for menu:
    // a:
    //  - b
    //  - c:
    //    - e
    //  - d
    //
    //  pressing e will produce id chain: a,c,e
    //  but the result is e,c,a so we need to reverse it after this
    fn recalculate_open_id_chain(
        &mut self,
        id: i32,
        conf: &TrayConfig,
        animations: &mut AnimationList,
    ) -> bool {
        fn calculate_id_chain(menu: &[MenuIDTreeNode], id: i32, chain: &mut Vec<i32>) -> bool {
            for i in menu.iter() {
                // only happens for a parent menu
                if let Some(submenu) = &i.sub {
                    if i.id == id || calculate_id_chain(submenu, id, chain) {
                        chain.push(i.id);
                        return true;
                    }
                }
            }
            false
        }

        let Some(root_sub) = self
            .tray_cache_data
            .menu_id_tree
            .as_ref()
            .and_then(|t| t.sub.as_deref())
        else {
            return false;
        };

        let mut id_chain = vec![];
        calculate_id_chain(root_sub, id, &mut id_chain);
        id_chain.reverse();

        if !id_chain.is_empty() {
            self.menu_state.set_open_id(id_chain, conf, animations);
            true
        } else {
            false
        }
    }
    fn set_updated(&mut self) {
        self.updated = true;
    }
    pub fn draw(
        &mut self,
        tray: &Tray,
        conf: &TrayConfig,
        animations: &mut AnimationList,
    ) -> ImageSurface {
        let in_progress = self.has_in_progress_animation();
        let should_redraw = if in_progress {
            self.did_last_frame = false;
            true
        } else if !self.did_last_frame {
            self.did_last_frame = true;
            true
        } else {
            false
        };

        if self.updated || should_redraw {
            self.updated = false;
            let (buf, ly) = TrayLayout::draw_and_create(self, tray, conf, animations);
            self.menu_state.prune_finished_submenus(animations);
            let rendered = apply_presence_transition(&buf, self.presence_progress());
            self.buffer.update_buffer(buf);
            self.rendered_buffer.update_buffer(rendered);
            self.layout = ly;
        }

        self.rendered_buffer.get_buffer()
    }

    pub fn draw_removing(&mut self) -> ImageSurface {
        let in_progress = self.presence_animation.borrow().is_in_progress();
        let should_redraw = if in_progress {
            self.did_last_frame = false;
            true
        } else if !self.did_last_frame {
            self.did_last_frame = true;
            true
        } else {
            false
        };

        if self.updated || should_redraw {
            self.updated = false;
            let buf = self.buffer.get_buffer();
            let rendered = apply_presence_transition(&buf, self.presence_progress());
            self.rendered_buffer.update_buffer(rendered);
        }

        self.rendered_buffer.get_buffer()
    }
}

impl TrayState {
    pub fn on_mouse_event(
        &mut self,
        e: MouseEvent,
        conf: &TrayConfig,
        animations: &mut AnimationList,
    ) -> bool {
        use super::layout::HoveringItem;
        if self.removing {
            return false;
        }

        let mut redraw = false;

        match e {
            MouseEvent::Release(pos, key) => {
                let Some(hovering) = self.layout.get_hovering(pos) else {
                    return false;
                };

                if key == BTN_RIGHT {
                    // toggle state
                    let menuitem_id = match hovering {
                        HoveringItem::TrayIcon => {
                            self.is_open = !self.is_open;
                            self.open_animation
                                .borrow_mut()
                                .set_direction(self.is_open.into());
                            if !self.is_open {
                                self.menu_state.set_hovering(None);
                            }
                            Some(0)
                        }
                        HoveringItem::MenuItem(id) => {
                            if self.recalculate_open_id_chain(id, conf, animations) {
                                Some(id)
                            } else {
                                None
                            }
                        }
                    };

                    // send about to show request or else some menu won't appear
                    if let Some(id) = menuitem_id {
                        self.set_updated();
                        redraw = true;
                        self.menuitem_about_to_show(id);
                    }
                } else if key == BTN_LEFT {
                    match hovering {
                        HoveringItem::TrayIcon => self.tray_clicked_req(),
                        HoveringItem::MenuItem(id) => self.menu_item_clicked_req(id),
                    }
                }
            }
            MouseEvent::Enter(pos) | MouseEvent::Motion(pos) => {
                let hover_target = match self.layout.get_hovering(pos) {
                    Some(HoveringItem::MenuItem(id)) => Some(id),
                    _ => None,
                };

                if self.menu_state.set_hovering(hover_target) {
                    self.set_updated();
                    redraw = true
                }
            }
            MouseEvent::Leave if self.menu_state.set_hovering(None) => {
                self.set_updated();
                redraw = true
            }
            // ignore press
            _ => {}
        }
        redraw
    }

    #[cfg(test)]
    pub(super) fn set_open_elapsed_for_test(&mut self, elapsed: std::time::Duration) {
        self.open_animation
            .borrow_mut()
            .set_elapsed_for_test(elapsed);
    }

    #[cfg(test)]
    pub(super) fn set_presence_elapsed_for_test(&mut self, elapsed: std::time::Duration) {
        self.presence_animation
            .borrow_mut()
            .set_elapsed_for_test(elapsed);
    }

    #[cfg(test)]
    pub(super) fn set_hover_elapsed_for_test(&mut self, elapsed: std::time::Duration) {
        self.menu_state
            .hover_animation
            .borrow_mut()
            .set_elapsed_for_test(elapsed);
    }

    #[cfg(test)]
    pub(super) fn set_submenu_elapsed_for_test(
        &mut self,
        depth: usize,
        elapsed: std::time::Duration,
    ) {
        self.menu_state.submenu_slots[depth]
            .animation
            .borrow_mut()
            .set_elapsed_for_test(elapsed);
    }

    #[cfg(test)]
    pub(super) fn layout(&self) -> &TrayLayout {
        &self.layout
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use backend::tray::item::{IconHandle, MenuType};
    use config::def::shared::Curve;
    use std::time::Duration;

    fn leaf_item(id: i32, label: &str) -> MenuItem {
        MenuItem {
            id,
            enabled: true,
            label: Some(label.to_string()),
            icon: None,
            menu_type: MenuType::Normal,
            submenu: None,
        }
    }

    fn submenu_item(id: i32, label: &str, children: Vec<MenuItem>) -> MenuItem {
        MenuItem {
            id,
            enabled: true,
            label: Some(label.to_string()),
            icon: None,
            menu_type: MenuType::Normal,
            submenu: Some(children),
        }
    }

    fn make_tray(title: Option<&str>, submenus: Vec<MenuItem>) -> Tray {
        Tray {
            id: if title.is_some() {
                "test-tray".to_string()
            } else {
                String::new()
            },
            title: title.map(ToString::to_string),
            tooltip_title: None,
            app_name: None,
            icon: IconHandle::new(None),
            icon_theme_path: None,
            menu_path: None,
            menu: Some(RootMenu { id: 0, submenus }),
        }
    }

    fn test_config(transition_ms: u64, hover_ms: u64) -> TrayConfig {
        TrayConfig {
            transition_duration: transition_ms,
            animation_curve: Curve::Linear,
            hover_transition_duration: hover_ms,
            hover_animation_curve: Curve::Linear,
            ..TrayConfig::default()
        }
    }

    fn item_center_in_col(layout: &TrayLayout, col: usize, row: usize) -> (f64, f64) {
        let m = layout.test_metrics();
        let x_ends = layout.menu_col_x_ends();
        let col_start = if col == 0 { 0 } else { x_ends[col - 1] };
        let col_end = x_ends[col];
        let full_x = (col_start + col_end) as f64 / 2.0;

        let y_ends = layout.menu_col_row_y_ends(col);
        let row_start = if row == 0 { 0.0 } else { y_ends[row - 1] };
        let row_end = y_ends[row];
        let full_y = (row_start + row_end) / 2.0;

        let local_x = full_x + m.content_offset.0 as f64;
        let local_y = full_y + m.content_offset.1 as f64;
        assert!(local_x >= 0.0 && local_x < m.visible_size.0 as f64);
        (
            local_x,
            local_y + m.header_size.1 as f64 + m.gap_header_menu as f64,
        )
    }

    #[test]
    fn open_close_animates_size_reverses_mid_flight_and_zero_duration_snaps() {
        let conf = test_config(250, 150);
        let tray = make_tray(
            Some("TrayTitle"),
            vec![leaf_item(1, "First Entry"), leaf_item(2, "Second Entry")],
        );
        let mut animations = AnimationList::new();
        let mut state = TrayState::new(Arc::new("tray".into()), &tray, &conf, &mut animations, false);

        let closed = state.draw(&tray, &conf, &mut animations);
        assert_eq!((closed.width(), closed.height()), (conf.icon_size, conf.icon_size));
        assert!(!state.has_in_progress_animation());
        assert!(!animations.has_in_progress());

        assert!(state.on_mouse_event(
            MouseEvent::Release((5.0, 5.0), BTN_RIGHT),
            &conf,
            &mut animations,
        ));
        assert!(state.is_open);
        assert!(state.has_in_progress_animation());

        state.set_open_elapsed_for_test(Duration::from_millis(125));
        let mid = state.draw(&tray, &conf, &mut animations);
        assert!((state.open_progress() - 0.5).abs() < 0.05);

        state.set_open_elapsed_for_test(Duration::from_millis(260));
        let full = state.draw(&tray, &conf, &mut animations);
        assert!(!state.has_in_progress_animation());
        assert_eq!(state.open_progress(), 1.0);
        assert!(mid.width() > closed.width() && mid.width() < full.width());
        assert!(mid.height() > closed.height() && mid.height() < full.height());

        // Reverse from 50% closing back to open, then close from 50% open back to closed
        assert!(state.on_mouse_event(
            MouseEvent::Release((5.0, 5.0), BTN_RIGHT),
            &conf,
            &mut animations,
        ));
        assert!(!state.is_open);
        state.set_open_elapsed_for_test(Duration::from_millis(125));
        let _ = state.draw(&tray, &conf, &mut animations);
        let mid_closing = state.open_progress();
        assert!(state.on_mouse_event(
            MouseEvent::Release((5.0, 5.0), BTN_RIGHT),
            &conf,
            &mut animations,
        ));
        assert!(state.is_open);
        assert!(state.has_in_progress_animation());
        assert!((state.open_progress() - mid_closing).abs() < 0.05);

        state.set_open_elapsed_for_test(Duration::from_millis(125));
        let _ = state.draw(&tray, &conf, &mut animations);
        let mid_reopen = state.open_progress();
        assert!(state.on_mouse_event(
            MouseEvent::Release((5.0, 5.0), BTN_RIGHT),
            &conf,
            &mut animations,
        ));
        assert!(!state.is_open);
        assert!(state.has_in_progress_animation());
        assert!((state.open_progress() - mid_reopen).abs() < 0.05);

        state.set_open_elapsed_for_test(Duration::from_millis(300));
        let reclosed = state.draw(&tray, &conf, &mut animations);
        assert!(!state.has_in_progress_animation());
        assert_eq!(state.open_progress(), 0.0);
        assert_eq!(
            (reclosed.width(), reclosed.height()),
            (conf.icon_size, conf.icon_size)
        );

        // Zero duration snaps immediately without active animations
        let zero_conf = test_config(0, 0);
        let mut zero_anims = AnimationList::new();
        let mut zero_state = TrayState::new(
            Arc::new("zero".into()),
            &tray,
            &zero_conf,
            &mut zero_anims,
            false,
        );
        let _ = zero_state.draw(&tray, &zero_conf, &mut zero_anims);
        assert!(zero_state.on_mouse_event(
            MouseEvent::Release((5.0, 5.0), BTN_RIGHT),
            &zero_conf,
            &mut zero_anims,
        ));
        assert!(!zero_state.has_in_progress_animation());
        assert!(!zero_anims.has_in_progress());
        let zero_open = zero_state.draw(&tray, &zero_conf, &mut zero_anims);
        assert_eq!((zero_open.width(), zero_open.height()), (full.width(), full.height()));
    }

    #[test]
    fn submenus_nested_depth2_sibling_switch_and_cleanup_work_without_leaks() {
        let conf = test_config(250, 150);
        let tray = make_tray(
            None,
            vec![
                submenu_item(
                    10,
                    "A",
                    vec![submenu_item(
                        11,
                        "A1 Longer Label",
                        vec![leaf_item(12, "Leaf A1.1 Very Wide")],
                    )],
                ),
                submenu_item(
                    20,
                    "B",
                    vec![
                        leaf_item(21, "B1"),
                        leaf_item(22, "B2"),
                        leaf_item(23, "B3"),
                        leaf_item(24, "B4"),
                    ],
                ),
            ],
        );
        let mut animations = AnimationList::new();
        let mut state = TrayState::new(Arc::new("tray".into()), &tray, &conf, &mut animations, false);
        let baseline_len = animations.len();

        // Open tray and settle
        let _ = state.draw(&tray, &conf, &mut animations);
        state.on_mouse_event(
            MouseEvent::Release((5.0, 5.0), BTN_RIGHT),
            &conf,
            &mut animations,
        );
        state.set_open_elapsed_for_test(Duration::from_millis(250));
        let col0_only = state.draw(&tray, &conf, &mut animations);
        let col0_w = col0_only.width();

        // Open depth-1 submenu (10)
        let pos_10 = item_center_in_col(state.layout(), 0, 0);
        assert!(state.on_mouse_event(
            MouseEvent::Release(pos_10, BTN_RIGHT),
            &conf,
            &mut animations,
        ));
        assert_eq!(&*state.menu_state.open_state, &[10]);
        assert_eq!(animations.len(), baseline_len + 1);

        state.set_submenu_elapsed_for_test(0, Duration::from_millis(125));
        let sub1_mid = state.draw(&tray, &conf, &mut animations);
        state.set_submenu_elapsed_for_test(0, Duration::from_millis(250));
        let sub1_full = state.draw(&tray, &conf, &mut animations);
        assert!(sub1_mid.width() > col0_w && sub1_mid.width() < sub1_full.width());

        // Open depth-2 submenu (11) - verifies id_chain.reverse() fix
        let pos_11 = item_center_in_col(state.layout(), 1, 0);
        assert!(state.on_mouse_event(
            MouseEvent::Release(pos_11, BTN_RIGHT),
            &conf,
            &mut animations,
        ));
        assert_eq!(&*state.menu_state.open_state, &[10, 11]);
        assert_eq!(animations.len(), baseline_len + 2);
        state.set_submenu_elapsed_for_test(1, Duration::from_millis(250));
        let sub2_full = state.draw(&tray, &conf, &mut animations);
        assert!(sub2_full.width() > sub1_full.width());

        // Toggle depth-2 (11) off while keeping depth-1 (10) open
        let pos_11_again = item_center_in_col(state.layout(), 1, 0);
        assert!(state.on_mouse_event(
            MouseEvent::Release(pos_11_again, BTN_RIGHT),
            &conf,
            &mut animations,
        ));
        assert_eq!(&*state.menu_state.open_state, &[10]);
        state.set_submenu_elapsed_for_test(1, Duration::from_millis(250));
        let after_close_d2 = state.draw(&tray, &conf, &mut animations);
        assert_eq!(after_close_d2.width(), sub1_full.width());
        assert_eq!(animations.len(), baseline_len + 1);

        // Re-open depth-2 (11) and switch sibling to (20)
        assert!(state.on_mouse_event(
            MouseEvent::Release(pos_11, BTN_RIGHT),
            &conf,
            &mut animations,
        ));
        state.set_submenu_elapsed_for_test(1, Duration::from_millis(250));
        let sub2_again = state.draw(&tray, &conf, &mut animations);

        let pos_20 = item_center_in_col(state.layout(), 0, 1);
        assert!(state.on_mouse_event(
            MouseEvent::Release(pos_20, BTN_RIGHT),
            &conf,
            &mut animations,
        ));
        assert_eq!(&*state.menu_state.open_state, &[20]);
        assert_eq!(animations.len(), baseline_len + 1);

        // Immediately after switching, width starts from previous open submenus (no snap to col0_w)
        let switch_start = state.draw(&tray, &conf, &mut animations);
        assert!(switch_start.width() >= sub2_again.width() - 2);
        assert!(switch_start.width() > col0_w);

        state.set_submenu_elapsed_for_test(0, Duration::from_millis(250));
        let switch_end = state.draw(&tray, &conf, &mut animations);
        assert!(switch_end.height() > sub2_again.height());

        // Close (20) and verify animation list returns to baseline
        let pos_20_again = item_center_in_col(state.layout(), 0, 1);
        assert!(state.on_mouse_event(
            MouseEvent::Release(pos_20_again, BTN_RIGHT),
            &conf,
            &mut animations,
        ));
        assert!(state.menu_state.open_state.is_empty());
        state.set_submenu_elapsed_for_test(0, Duration::from_millis(250));
        let closed_subs = state.draw(&tray, &conf, &mut animations);
        assert_eq!(closed_subs.width(), col0_w);
        assert!(state.menu_state.submenu_slots().is_empty());
        assert_eq!(animations.len(), baseline_len);

        // Re-open (20) + start hover, then update_tray with menu == None and ensure clean reset
        assert!(state.on_mouse_event(
            MouseEvent::Release(pos_20_again, BTN_RIGHT),
            &conf,
            &mut animations,
        ));
        assert!(state.on_mouse_event(MouseEvent::Motion(pos_20_again), &conf, &mut animations));
        assert_eq!(&*state.menu_state.open_state, &[20]);
        assert_eq!(animations.len(), baseline_len + 1);

        let mut tray_no_menu = make_tray(None, vec![]);
        tray_no_menu.menu = None;
        state.update_tray(&tray_no_menu, &conf, &mut animations);
        assert!(state.menu_state.open_state.is_empty());
        assert!(state.menu_state.submenu_slots().is_empty());
        assert_eq!(animations.len(), baseline_len);
        assert!(!state.has_in_progress_animation());
    }

    #[test]
    fn menu_hover_fades_crossfades_and_zero_duration_snaps() {
        let conf = test_config(250, 150);
        let tray = make_tray(None, vec![leaf_item(1, "First"), leaf_item(2, "Second")]);
        let mut animations = AnimationList::new();
        let mut state = TrayState::new(Arc::new("tray".into()), &tray, &conf, &mut animations, false);

        let _ = state.draw(&tray, &conf, &mut animations);
        state.on_mouse_event(
            MouseEvent::Release((5.0, 5.0), BTN_RIGHT),
            &conf,
            &mut animations,
        );
        state.set_open_elapsed_for_test(Duration::from_millis(250));
        let _ = state.draw(&tray, &conf, &mut animations);

        let pos_1 = item_center_in_col(state.layout(), 0, 0);
        let pos_2 = item_center_in_col(state.layout(), 0, 1);

        assert!(state.on_mouse_event(MouseEvent::Motion(pos_1), &conf, &mut animations));
        assert!(state.has_in_progress_animation());
        state.set_hover_elapsed_for_test(Duration::from_millis(75));
        let _ = state.draw(&tray, &conf, &mut animations);
        assert!((state.menu_state.hover_opacity(1) - 0.5).abs() < 0.05);

        state.set_hover_elapsed_for_test(Duration::from_millis(150));
        let _ = state.draw(&tray, &conf, &mut animations);
        assert_eq!(state.menu_state.hover_opacity(1), 1.0);
        assert!(!state.has_in_progress_animation());

        // Crossfade from item 1 to item 2
        assert!(state.on_mouse_event(MouseEvent::Motion(pos_2), &conf, &mut animations));
        state.set_hover_elapsed_for_test(Duration::from_millis(75));
        let _ = state.draw(&tray, &conf, &mut animations);
        assert!((state.menu_state.hover_opacity(1) - 0.5).abs() < 0.05);
        assert!((state.menu_state.hover_opacity(2) - 0.5).abs() < 0.05);

        state.set_hover_elapsed_for_test(Duration::from_millis(150));
        let _ = state.draw(&tray, &conf, &mut animations);
        assert_eq!(state.menu_state.hover_opacity(1), 0.0);
        assert_eq!(state.menu_state.hover_opacity(2), 1.0);

        // Leave fades item 2 out
        assert!(state.on_mouse_event(MouseEvent::Leave, &conf, &mut animations));
        state.set_hover_elapsed_for_test(Duration::from_millis(75));
        assert!((state.menu_state.hover_opacity(2) - 0.5).abs() < 0.05);
        state.set_hover_elapsed_for_test(Duration::from_millis(150));
        let _ = state.draw(&tray, &conf, &mut animations);
        assert_eq!(state.menu_state.hover_opacity(2), 0.0);
        assert!(!state.has_in_progress_animation());

        // Zero hover duration applies immediately
        let zero_conf = test_config(0, 0);
        let mut zero_anims = AnimationList::new();
        let mut zero_state = TrayState::new(
            Arc::new("zero".into()),
            &tray,
            &zero_conf,
            &mut zero_anims,
            false,
        );
        let _ = zero_state.draw(&tray, &zero_conf, &mut zero_anims);
        zero_state.on_mouse_event(
            MouseEvent::Release((5.0, 5.0), BTN_RIGHT),
            &zero_conf,
            &mut zero_anims,
        );
        let _ = zero_state.draw(&tray, &zero_conf, &mut zero_anims);
        let z_pos_1 = item_center_in_col(zero_state.layout(), 0, 0);
        assert!(zero_state.on_mouse_event(
            MouseEvent::Motion(z_pos_1),
            &zero_conf,
            &mut zero_anims,
        ));
        assert_eq!(zero_state.menu_state.hover_opacity(1), 1.0);
        assert!(!zero_state.has_in_progress_animation());
    }
}
