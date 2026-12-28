use std::{collections::HashMap, ops::Deref, sync::Arc};

use backend::tray::{item::Tray, TrayMap};
use cairo::ImageSurface;

use config::def::widgets::wrapbox::tray::TrayConfig;
use util::Or;

use crate::{
    animation::AnimationList,
    mouse_state::MouseEvent,
    widgets::wrapbox::grid::GridBox,
};

use super::item::TrayState;

#[derive(Debug)]
pub struct ModuleState {
    current_mouse_in: Option<Destination>,
}
impl ModuleState {
    fn new() -> Self {
        Self {
            current_mouse_in: None,
        }
    }
    pub fn set_current_tray(&mut self, dest: Destination) -> Option<Destination> {
        match &mut self.current_mouse_in {
            Some(old) if *old != dest => {
                let ret = old.clone();
                *old = dest;
                Some(ret)
            }
            Some(_) => None,
            None => {
                self.current_mouse_in = Some(dest);
                None
            }
        }
    }
}

type Destination = Arc<String>;

#[derive(Debug)]
pub struct TrayModule {
    // id
    pub grid: GridBox<Destination>,
    pub id_tray_map: HashMap<Destination, TrayState>,
    pub module_state: ModuleState,
    pub config: TrayConfig,
    pub animations: AnimationList,
}
impl TrayModule {
    pub fn draw_content(&mut self, tray_map: &TrayMap) -> ImageSurface {
        let finished: Vec<Destination> = self
            .id_tray_map
            .iter()
            .filter(|(_, state)| state.is_remove_finished())
            .map(|(dest, _)| dest.clone())
            .collect();
        for dest in finished {
            if let Some(mut state) = self.id_tray_map.remove(&dest) {
                state.cleanup(&mut self.animations);
            }
            self.grid.rm(&dest);
            if self
                .module_state
                .current_mouse_in
                .as_ref()
                .is_some_and(|cur| cur == &dest)
            {
                self.module_state.current_mouse_in = None;
            }
        }

        let id_tray_map = &mut self.id_tray_map;
        let config = &self.config;
        let animations = &mut self.animations;
        self.grid.draw(|dest| {
            let tray_state = id_tray_map.get_mut(dest).unwrap();
            if tray_state.is_removing() {
                tray_state.draw_removing()
            } else if let Some(tray) = tray_map.get(dest) {
                let tray = tray.lock().unwrap();
                tray_state.draw(tray.deref(), config, animations)
            } else {
                tray_state.draw_removing()
            }
        })
    }
    pub fn add_tray(&mut self, dest: Arc<String>, tray: &Tray, animate: bool) {
        if let Some(state) = self.id_tray_map.get_mut(&dest) {
            if state.is_removing() {
                state.cancel_remove(tray, &self.config, &mut self.animations);
            }
            return;
        }

        let state = TrayState::new(
            dest.clone(),
            tray,
            &self.config,
            &mut self.animations,
            animate,
        );

        self.grid.add(dest.clone());
        self.id_tray_map.insert(dest, state);
    }
    pub fn remove_tray(&mut self, id: &String) {
        if self
            .module_state
            .current_mouse_in
            .as_ref()
            .is_some_and(|cur| cur.as_str() == id.as_str())
        {
            self.module_state.current_mouse_in = None;
        }

        if self.config.transition_duration == 0 {
            self.grid.rm(id);
            if let Some(mut state) = self.id_tray_map.remove(id) {
                state.cleanup(&mut self.animations);
            }
            return;
        }

        if let Some(state) = self.id_tray_map.get_mut(id) {
            state.start_remove();
        }
    }

    pub fn update_tray(&mut self, dest: &String, tray: &Tray) {
        let config = &self.config;
        let animations = &mut self.animations;
        if let Some(state) = self.id_tray_map.get_mut(dest) {
            state.update_tray(tray, config, animations);
        }
    }

    pub fn match_tray_pos(&self, pos: (f64, f64)) -> Option<(Destination, (f64, f64))> {
        let (dest, pos) = self
            .grid
            .position_map
            .as_ref()?
            .match_item(pos, &self.grid.item_map)?;

        Some((dest.clone(), pos))
    }

    pub fn leave_last_tray(&mut self) -> bool {
        if let Some(f) = self.module_state.current_mouse_in.take() {
            let config = &self.config;
            let animations = &mut self.animations;
            self.id_tray_map
                .get_mut(&f)
                .map(|state| state.on_mouse_event(MouseEvent::Leave, config, animations))
                .unwrap_or_default()
        } else {
            false
        }
    }

    pub fn replace_current_tray(&mut self, dest: Destination) -> bool {
        if let Some(f) = self.module_state.set_current_tray(dest) {
            let config = &self.config;
            let animations = &mut self.animations;
            self.id_tray_map
                .get_mut(&f)
                .map(|state| state.on_mouse_event(MouseEvent::Leave, config, animations))
                .unwrap_or_default()
        } else {
            false
        }
    }

    pub fn on_mouse_event(&mut self, e: MouseEvent) -> bool {
        let mut redraw = Or(false);

        match e {
            MouseEvent::Release(pos, key) => {
                if let Some((dest, pos)) = self.match_tray_pos(pos) {
                    let is_removing = if let Some(tray) = self.id_tray_map.get_mut(&dest) {
                        redraw.or(tray.on_mouse_event(
                            MouseEvent::Release(pos, key),
                            &self.config,
                            &mut self.animations,
                        ));
                        tray.is_removing()
                    } else {
                        true
                    };
                    if !is_removing {
                        redraw.or(self.replace_current_tray(dest));
                    }
                }
            }
            MouseEvent::Enter(pos) | MouseEvent::Motion(pos) => {
                if let Some((dest, pos)) = self.match_tray_pos(pos) {
                    let is_removing = if let Some(tray) = self.id_tray_map.get_mut(&dest) {
                        redraw.or(tray.on_mouse_event(
                            MouseEvent::Motion(pos),
                            &self.config,
                            &mut self.animations,
                        ));
                        tray.is_removing()
                    } else {
                        true
                    };
                    if is_removing {
                        redraw.or(self.leave_last_tray());
                    } else {
                        redraw.or(self.replace_current_tray(dest));
                    }
                } else {
                    redraw.or(self.leave_last_tray());
                }
            }
            MouseEvent::Leave => {
                redraw.or(self.leave_last_tray());
            }
            _ => {}
        }

        redraw.res()
    }
}

pub fn new_tray_module(config: TrayConfig, animations: AnimationList) -> TrayModule {
    let grid = GridBox::new(config.tray_gap as f64, config.grid_align);

    TrayModule {
        grid,
        config,
        id_tray_map: HashMap::new(),
        module_state: ModuleState::new(),
        animations,
    }
}

impl GridBox<Destination> {
    fn arrangement(num_icons: usize) -> (usize, usize) {
        let num_icons = num_icons as f64;
        let mut best_cols = 1.;
        let mut min_rows = f64::INFINITY;

        let max_col = num_icons.sqrt().ceil();

        let mut cols = 1.;
        while cols <= max_col {
            let rows = (num_icons / cols).ceil();
            if rows < min_rows {
                min_rows = rows;
                best_cols = cols;
            }
            cols += 1.;
        }

        (min_rows as usize, best_cols as usize)
    }

    fn rearrange(&mut self) {
        let len = self.item_map.items.len();

        if len == 0 {
            self.row_col_num = (0, 0);
            self.item_map.row_index.clear();
            return;
        }

        let arrangement = Self::arrangement(len);
        self.row_col_num = arrangement;
        self.item_map.row_index.clear();
        for raw_num in 0..arrangement.0 {
            self.item_map.row_index.push(raw_num * arrangement.1);
        }
    }

    fn add(&mut self, v: Arc<String>) {
        self.item_map.items.push(v);
        self.rearrange();
    }

    fn rm(&mut self, v: &str) {
        if let Some(index) = self
            .item_map
            .items
            .iter()
            .position(|tray| tray.as_str() == v)
        {
            self.item_map.items.remove(index);
            self.rearrange();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use backend::tray::item::{IconHandle, MenuItem, MenuType, RootMenu};
    use config::def::shared::Curve;
    use smithay_client_toolkit::seat::pointer::BTN_RIGHT;
    use std::{sync::Mutex, time::Duration};

    fn make_tray(id: &str, labels: &[&str]) -> Tray {
        Tray {
            id: id.to_string(),
            title: None,
            tooltip_title: None,
            app_name: None,
            icon: IconHandle::new(None),
            icon_theme_path: None,
            menu_path: None,
            menu: Some(RootMenu {
                id: 0,
                submenus: labels
                    .iter()
                    .enumerate()
                    .map(|(idx, label)| MenuItem {
                        id: (idx + 1) as i32,
                        enabled: true,
                        label: Some((*label).to_string()),
                        icon: None,
                        menu_type: MenuType::Normal,
                        submenu: None,
                    })
                    .collect(),
            }),
        }
    }

    fn make_module(transition_ms: u64, hover_ms: u64) -> TrayModule {
        let conf = TrayConfig {
            icon_size: 20,
            tray_gap: 2,
            transition_duration: transition_ms,
            animation_curve: Curve::Linear,
            hover_transition_duration: hover_ms,
            hover_animation_curve: Curve::Linear,
            ..TrayConfig::default()
        };
        new_tray_module(conf, AnimationList::new())
    }

    #[test]
    fn live_add_remove_cancel_and_cleanup_animate_presence_properly() {
        let mut module = make_module(250, 150);
        let mut tray_map = TrayMap::default();

        let dest1 = Arc::new("tray-1".to_string());
        let tray1 = Arc::new(Mutex::new(make_tray("tray-1", &["One"])));
        tray_map.add_tray(dest1.clone(), tray1.clone());
        module.add_tray(dest1.clone(), tray1.lock().unwrap().deref(), false);

        // Initial add settles immediately without requesting frames
        assert!(!module.animations.has_in_progress());
        assert_eq!(module.animations.len(), 3);
        let initial_surf = module.draw_content(&tray_map);
        assert_eq!((initial_surf.width(), initial_surf.height()), (20, 20));

        // Live add starts appear animation
        let dest2 = Arc::new("tray-2".to_string());
        let tray2 = Arc::new(Mutex::new(make_tray("tray-2", &["Two"])));
        tray_map.add_tray(dest2.clone(), tray2.clone());
        module.add_tray(dest2.clone(), tray2.lock().unwrap().deref(), true);
        assert!(module.animations.has_in_progress());
        assert_eq!(module.animations.len(), 6);

        module
            .id_tray_map
            .get_mut(&dest2)
            .unwrap()
            .set_presence_elapsed_for_test(Duration::from_millis(125));
        let appear_mid = module.draw_content(&tray_map);
        assert_eq!(appear_mid.height(), 20);
        // tray1 (20) + gap (2) + tray2 (~10) => strictly less than full 20 + 2 + 20 = 42
        assert!(appear_mid.width() > 22 && appear_mid.width() < 42);

        module
            .id_tray_map
            .get_mut(&dest2)
            .unwrap()
            .set_presence_elapsed_for_test(Duration::from_millis(250));
        let appear_full = module.draw_content(&tray_map);
        assert_eq!((appear_full.width(), appear_full.height()), (42, 20));
        assert!(!module.animations.has_in_progress());

        // Remove tray2 from TrayMap and trigger animated removal
        tray_map.remove_tray(&dest2);
        module.remove_tray(&dest2);
        assert!(module.animations.has_in_progress());
        assert!(module.id_tray_map.get(&dest2).unwrap().is_removing());

        module
            .id_tray_map
            .get_mut(&dest2)
            .unwrap()
            .set_presence_elapsed_for_test(Duration::from_millis(125));
        let rm_mid = module.draw_content(&tray_map);
        assert!(rm_mid.width() > 22 && rm_mid.width() < 42);
        assert_eq!(module.grid.item_map.items.len(), 2);

        // Re-add mid-removal cancels removal and restores tray2
        tray_map.add_tray(dest2.clone(), tray2.clone());
        module.add_tray(dest2.clone(), tray2.lock().unwrap().deref(), true);
        assert!(!module.id_tray_map.get(&dest2).unwrap().is_removing());
        module
            .id_tray_map
            .get_mut(&dest2)
            .unwrap()
            .set_presence_elapsed_for_test(Duration::from_millis(250));
        let restored = module.draw_content(&tray_map);
        assert_eq!((restored.width(), restored.height()), (42, 20));

        // Now complete removal to pruning
        tray_map.remove_tray(&dest2);
        module.remove_tray(&dest2);
        module
            .id_tray_map
            .get_mut(&dest2)
            .unwrap()
            .set_presence_elapsed_for_test(Duration::from_millis(250));
        let after_prune = module.draw_content(&tray_map);
        assert_eq!((after_prune.width(), after_prune.height()), (20, 20));
        assert_eq!(module.grid.item_map.items.len(), 1);
        assert!(!module.id_tray_map.contains_key(&dest2));
        assert_eq!(module.animations.len(), 3);
        assert!(!module.animations.has_in_progress());
    }

    #[test]
    fn zero_duration_removes_immediately_and_hover_leave_fires_between_trays() {
        let mut zero_module = make_module(0, 0);
        let mut zero_map = TrayMap::default();
        let dest = Arc::new("z1".to_string());
        let tray = Arc::new(Mutex::new(make_tray("z1", &["Z"])));
        zero_map.add_tray(dest.clone(), tray.clone());
        zero_module.add_tray(dest.clone(), tray.lock().unwrap().deref(), true);
        assert!(!zero_module.animations.has_in_progress());
        let _ = zero_module.draw_content(&zero_map);
        zero_map.remove_tray(&dest);
        zero_module.remove_tray(&dest);
        assert!(zero_module.grid.item_map.items.is_empty());
        assert!(zero_module.id_tray_map.is_empty());
        assert_eq!(zero_module.animations.len(), 0);

        // Verify ModuleState::set_current_tray tracks first entry and triggers Leave when moving to tray2
        let mut module = make_module(0, 150);
        let mut tray_map = TrayMap::default();
        let d1 = Arc::new("t1".to_string());
        let d2 = Arc::new("t2".to_string());
        let t1 = Arc::new(Mutex::new(make_tray("t1", &["Item One"])));
        let t2 = Arc::new(Mutex::new(make_tray("t2", &["Item Two"])));
        tray_map.add_tray(d1.clone(), t1.clone());
        tray_map.add_tray(d2.clone(), t2.clone());
        module.add_tray(d1.clone(), t1.lock().unwrap().deref(), false);
        module.add_tray(d2.clone(), t2.lock().unwrap().deref(), false);
        let _ = module.draw_content(&tray_map);

        // Open t1 and settle
        assert!(module.on_mouse_event(MouseEvent::Release((5.0, 5.0), BTN_RIGHT)));
        let _ = module.draw_content(&tray_map);

        // Hover t1's menu item (row 0 below 20px icon + 6px gap)
        let metrics = module.id_tray_map.get(&d1).unwrap().layout().test_metrics();
        let y_ends = module.id_tray_map.get(&d1).unwrap().layout().menu_col_row_y_ends(0);
        let menu_pos = (
            10.0,
            (metrics.header_size.1 + metrics.gap_header_menu) as f64 + y_ends[0] / 2.0,
        );
        assert!(module.on_mouse_event(MouseEvent::Motion(menu_pos)));
        module
            .id_tray_map
            .get_mut(&d1)
            .unwrap()
            .set_hover_elapsed_for_test(Duration::from_millis(150));
        assert_eq!(
            module
                .id_tray_map
                .get(&d1)
                .unwrap()
                .menu_state
                .hover_opacity(1),
            1.0
        );

        // Move pointer into t2's cell -> should trigger MouseEvent::Leave on t1!
        let t2_x = metrics.total_size.0 as f64 + 5.0;
        assert!(module.on_mouse_event(MouseEvent::Motion((t2_x, 5.0))));
        module
            .id_tray_map
            .get_mut(&d1)
            .unwrap()
            .set_hover_elapsed_for_test(Duration::from_millis(75));
        let opacity = module
            .id_tray_map
            .get(&d1)
            .unwrap()
            .menu_state
            .hover_opacity(1);
        assert!((opacity - 0.5).abs() < 0.05, "expected ~0.5 after Leave, got {opacity}");
    }
}
