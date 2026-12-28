use std::{collections::HashMap, sync::Mutex};

use cairo::ImageSurface;
use log::{error, warn};
use system_tray::{
    item::{IconPixmap, StatusNotifierItem, Tooltip},
    menu::MenuDiff,
};

use super::icon::{
    fallback_icon, parse_icon_given_data, parse_icon_given_name, parse_icon_given_pixmaps,
    IconThemeNameOrPath,
};

#[derive(Debug, Hash, PartialEq, Eq)]
struct IconCacheKey {
    size: i32,
    t: IconCacheType,
}

#[derive(Debug, Hash, PartialEq, Eq)]
enum IconCacheType {
    Name {
        name: String,
        theme: Option<String>,
        theme_path: Option<String>,
    },
    PngData,
    Pixmap,
}

#[derive(Debug)]
// Using Mutex instead of RefCell for thread safety to be consistent with Arc<Mutex<TrayMap>>
// sharing pattern and to satisfy clippy::arc_with_non_send_sync. While this application
// uses single-threaded async runtime, Wayland API constraints require Send+Sync types.
pub struct IconHandle {
    cache: Mutex<HashMap<IconCacheKey, ImageSurface>>,
    icon: Option<Icon>,
}
impl IconHandle {
    pub fn new(icon: Option<Icon>) -> Self {
        Self {
            cache: Mutex::new(HashMap::new()),
            icon,
        }
    }
    pub fn draw_icon(
        &self,
        size: i32,
        theme: Option<&str>,
        theme_path: Option<&str>,
    ) -> ImageSurface {
        let Some(icon) = self.icon.as_ref() else {
            return ImageSurface::create(cairo::Format::ARgb32, size, size).unwrap();
        };

        // cache
        let cache_key = IconCacheKey {
            size,
            t: match icon {
                Icon::Named(name) | Icon::NamedWithPixmap { name, .. } => IconCacheType::Name {
                    name: name.clone(),
                    theme: theme.map(ToString::to_string),
                    theme_path: theme_path.map(ToString::to_string),
                },
                Icon::PngData(_) => IconCacheType::PngData,
                Icon::Pixmap(_) => IconCacheType::Pixmap,
            },
        };
        if let Some(cache) = self.cache.lock().unwrap().get(&cache_key).cloned() {
            return cache;
        }

        if let Some(content) = icon.draw_icon(size, theme, theme_path) {
            self.cache
                .lock()
                .unwrap()
                .insert(cache_key, content.clone());
            return content;
        }

        fallback_icon(size, theme)
            .unwrap_or(ImageSurface::create(cairo::Format::ARgb32, size, size).unwrap())
    }
}

#[derive(Debug)]
pub enum Icon {
    Named(String),
    PngData(Vec<u8>),
    Pixmap(Vec<IconPixmap>),
    NamedWithPixmap {
        name: String,
        pixmaps: Vec<IconPixmap>,
    },
}
impl Icon {
    /// Retains both sources so a missing named icon can fall back at draw time.
    pub(super) fn from_tray_sources(
        name: Option<String>,
        pixmaps: Option<Vec<IconPixmap>>,
    ) -> Option<Self> {
        let name = name.filter(|name| !name.is_empty());
        let pixmaps = pixmaps.filter(|pixmaps| !pixmaps.is_empty());
        match (name, pixmaps) {
            (Some(name), Some(pixmaps)) => Some(Self::NamedWithPixmap { name, pixmaps }),
            (Some(name), None) => Some(Self::Named(name)),
            (None, Some(pixmaps)) => Some(Self::Pixmap(pixmaps)),
            (None, None) => None,
        }
    }

    pub fn draw_icon(
        &self,
        size: i32,
        theme: Option<&str>,
        theme_path: Option<&str>,
    ) -> Option<ImageSurface> {
        match self {
            Icon::Named(name) => {
                let theme_or_path = theme_path
                    .filter(|path| !path.is_empty())
                    .map(IconThemeNameOrPath::Path)
                    .unwrap_or_else(|| IconThemeNameOrPath::Name(theme));
                parse_icon_given_name(name, size, theme_or_path)
            }
            Icon::NamedWithPixmap { name, pixmaps } => Icon::Named(name.clone())
                .draw_icon(size, theme, theme_path)
                .or_else(|| parse_icon_given_pixmaps(pixmaps, size)),
            Icon::PngData(items) => parse_icon_given_data(items, size),
            Icon::Pixmap(icon_pixmap) => parse_icon_given_pixmaps(icon_pixmap, size),
        }
    }
}
impl PartialEq for Icon {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Named(l0), Self::Named(r0)) => l0 == r0,
            // THIS OPERATION IS HEAVY
            (Self::PngData(_), Self::PngData(_))
            | (Self::Pixmap(_), Self::Pixmap(_))
            | (Self::NamedWithPixmap { .. }, Self::NamedWithPixmap { .. }) => false,
            _ => core::mem::discriminant(self) == core::mem::discriminant(other),
        }
    }
}

#[derive(Debug)]
pub struct RootMenu {
    #[allow(dead_code)]
    pub id: i32,
    pub submenus: Vec<MenuItem>,
}
impl RootMenu {
    pub(super) fn from_tray_menu(tray_menu: system_tray::menu::TrayMenu) -> Self {
        Self {
            id: tray_menu.id as i32,
            submenus: tray_menu
                .submenus
                .into_iter()
                .map(MenuItem::from_menu_item)
                .collect(),
        }
    }
}

#[derive(Debug)]
pub struct MenuItem {
    pub id: i32,
    pub enabled: bool,
    pub label: Option<String>,
    pub icon: Option<IconHandle>,
    pub menu_type: MenuType,

    pub submenu: Option<Vec<MenuItem>>,
}

impl MenuItem {
    fn from_menu_item(value: system_tray::menu::MenuItem) -> Self {
        let system_tray::menu::MenuItem {
            id,
            menu_type,
            label,
            enabled,
            icon_name,
            icon_data,
            toggle_type,
            toggle_state,
            children_display,
            submenu,
            ..
            // shortcut,
            // visible,
            // disposition,
        } = value;

        let icon = icon_data
            .map(Icon::PngData)
            .or_else(|| icon_name.map(Icon::Named))
            .map(Some)
            .map(IconHandle::new);

        let menu_type = match menu_type {
            system_tray::menu::MenuType::Separator => MenuType::Separator,
            system_tray::menu::MenuType::Standard => {
                match toggle_type {
                    system_tray::menu::ToggleType::Checkmark => {
                        MenuType::Check(match toggle_state {
                            system_tray::menu::ToggleState::On => true,
                            system_tray::menu::ToggleState::Off => false,
                            system_tray::menu::ToggleState::Indeterminate => {
                                log::error!("THIS SHOULD NOT HAPPEN. menu item has toggle but not toggle state");
                                // ???
                                false
                            }
                        })
                    }
                    system_tray::menu::ToggleType::Radio => {
                        MenuType::Radio(match toggle_state {
                            system_tray::menu::ToggleState::On => true,
                            system_tray::menu::ToggleState::Off => false,
                            system_tray::menu::ToggleState::Indeterminate => {
                                log::error!("THIS SHOULD NOT HAPPEN. menu item has toggle but not toggle state");
                                // ???
                                false
                            }
                        })
                    }
                    system_tray::menu::ToggleType::CannotBeToggled => MenuType::Normal,
                }
            }
        };

        let submenu = if let Some("submenu") = children_display.as_deref() {
            Some(submenu.into_iter().map(MenuItem::from_menu_item).collect())
        } else {
            None
        };

        Self {
            id,
            label,
            enabled,
            icon,
            menu_type,
            submenu,
        }
    }
}

#[derive(Debug)]
pub enum MenuType {
    Radio(bool),
    Check(bool),
    // should the menu wtih submenus have toggle states?
    Separator,
    Normal,
}

#[derive(Debug)]
pub struct Tray {
    pub id: String,
    pub title: Option<String>,
    pub tooltip_title: Option<String>,
    pub app_name: Option<String>,
    pub icon: IconHandle,
    pub icon_theme_path: Option<String>,
    pub menu_path: Option<String>,
    pub menu: Option<RootMenu>,
}
unsafe impl Send for Tray {}

fn normalize_title(s: Option<&str>) -> Option<&str> {
    s.and_then(|s| s.lines().map(str::trim).find(|line| !line.is_empty()))
}

impl Tray {
    pub fn display_title(&self) -> Option<&str> {
        normalize_title(self.title.as_deref())
            .or_else(|| normalize_title(self.tooltip_title.as_deref()))
            .or_else(|| normalize_title(self.app_name.as_deref()))
            .or_else(|| normalize_title(Some(self.id.as_str())))
    }

    pub(super) fn new(value: StatusNotifierItem) -> Self {
        let StatusNotifierItem {
            id,
            title,
            tool_tip,
            icon_theme_path,
            icon_name,
            icon_pixmap,
            menu,
            ..
            // category,
            // status,
            // window_id,
            // overlay_icon_name,
            // overlay_icon_pixmap,
            // attention_icon_name,
            // attention_icon_pixmap,
            // attention_movie_name,
            // item_is_menu,
        } = value;

        let icon = Icon::from_tray_sources(icon_name, icon_pixmap);

        let icon = IconHandle::new(icon);

        let menu_path = menu;
        let tooltip_title = tool_tip.map(|t| t.title);

        Tray {
            id,
            title,
            tooltip_title,
            app_name: None,
            icon,
            menu_path,
            menu: None,
            icon_theme_path,
        }
    }
    pub(super) fn update_title(&mut self, title: Option<String>) -> bool {
        let old = self.display_title().map(str::to_owned);
        self.title = title;
        self.display_title() != old.as_deref()
    }
    pub(super) fn update_tooltip(&mut self, tooltip: Option<Tooltip>) -> bool {
        let old = self.display_title().map(str::to_owned);
        self.tooltip_title = tooltip.map(|t| t.title);
        self.display_title() != old.as_deref()
    }
    pub(super) fn update_app_name(&mut self, app_name: Option<String>) -> bool {
        let old = self.display_title().map(str::to_owned);
        self.app_name = app_name;
        self.display_title() != old.as_deref()
    }
    pub(super) fn update_icon(&mut self, icon: Option<Icon>) -> bool {
        if self.icon.icon != icon {
            self.icon = IconHandle::new(icon);
            true
        } else {
            false
        }
    }
    pub(super) fn update_menu(&mut self, new: RootMenu) {
        self.menu.replace(new);
    }
    pub(super) fn update_menu_item(&mut self, diff: MenuDiff) {
        if let Some(root) = &mut self.menu {
            fn find_menu_by_id(v: &mut [MenuItem], id: i32) -> Option<&mut MenuItem> {
                v.iter_mut().find_map(|item| {
                    if item.id == id {
                        Some(item)
                    } else {
                        if let Some(submenu) = &mut item.submenu {
                            return find_menu_by_id(submenu, id);
                        }
                        None
                    }
                })
            }
            if let Some(item) = find_menu_by_id(&mut root.submenus, diff.id) {
                // update
                if let Some(label) = diff.update.label {
                    item.label = label
                }
                if let Some(enabled) = diff.update.enabled {
                    item.enabled = enabled;
                }
                if let Some(icon_name) = diff.update.icon_name {
                    item.icon = Some(IconHandle::new(icon_name.map(Icon::Named)));
                }
                if let Some(icon_data) = diff.update.icon_data {
                    item.icon = Some(IconHandle::new(icon_data.map(Icon::PngData)));
                }
                if let Some(toggle_state) = diff.update.toggle_state {
                    use system_tray::menu::ToggleState::*;
                    match toggle_state {
                        On | Off => match &mut item.menu_type {
                            MenuType::Radio(v) | MenuType::Check(v) => *v = toggle_state == On,
                            _ => error!("Menu item with toggle state but not toggle type"),
                        },
                        Indeterminate => {
                            warn!(
                                "Menu item with toggle state Indeterminate, this should not happen"
                            );
                            item.menu_type = MenuType::Normal;
                        }
                    }
                }

                // remove
                for i in diff.remove {
                    #[allow(clippy::single_match)]
                    match i.as_str() {
                        "enabled" => {
                            item.enabled = true;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_tray(
        id: &str,
        title: Option<&str>,
        tooltip_title: Option<&str>,
        app_name: Option<&str>,
    ) -> Tray {
        Tray {
            id: id.to_string(),
            title: title.map(ToString::to_string),
            tooltip_title: tooltip_title.map(ToString::to_string),
            app_name: app_name.map(ToString::to_string),
            icon: IconHandle::new(None),
            icon_theme_path: None,
            menu_path: None,
            menu: None,
        }
    }

    fn tooltip(title: &str) -> Tooltip {
        Tooltip {
            icon_name: String::new(),
            icon_data: Vec::new(),
            title: title.to_string(),
            description: String::new(),
        }
    }

    #[test]
    fn display_title_follows_fallback_priority_and_normalizes_whitespace() {
        let mut tray = test_tray(
            "chrome_status_icon_1",
            Some("   \n  "),
            Some(""),
            None,
        );
        assert_eq!(tray.display_title(), Some("chrome_status_icon_1"));

        assert!(tray.update_app_name(Some("QQ".into())));
        assert_eq!(tray.display_title(), Some("QQ"));
        assert!(!tray.update_app_name(Some("QQ".into())));

        assert!(tray.update_tooltip(Some(tooltip("  TUXEDO Control Center \nExtra "))));
        assert_eq!(tray.display_title(), Some("TUXEDO Control Center"));

        assert!(tray.update_title(Some("Custom Title".into())));
        assert_eq!(tray.display_title(), Some("Custom Title"));

        // Tooltip update while explicit Title is set does not change effective display title
        assert!(!tray.update_tooltip(Some(tooltip("Updated Tooltip"))));
        assert_eq!(tray.display_title(), Some("Custom Title"));

        // Clearing Title falls back to latest Tooltip title
        assert!(tray.update_title(Some(String::new())));
        assert_eq!(tray.display_title(), Some("Updated Tooltip"));

        // Clearing Tooltip falls back to app_name
        assert!(tray.update_tooltip(Some(tooltip(""))));
        assert_eq!(tray.display_title(), Some("QQ"));
    }
}
