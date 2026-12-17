/// Agnostic icon loading and caching module for the Dock widget.
/// This module handles freedesktop icon lookup, SVG rasterization via `resvg`,
/// PNG/JPEG decoding via `image`, and RGBA-to-BGRA pixel format conversion
/// for Cairo compatibility. It is entirely independent of any Window Manager.
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, RwLock};

use image::imageops::FilterType;
use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg::{Options, Tree};

use crate::runtime::get_backend_runtime_handle;

// ==========================================
// ICON TYPES
// ==========================================

/// Unique cache key for an application icon.
/// Composed of the app_id, desired pixel size, icon theme name, and fallback path.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct IconKey {
    pub app_id: String,
    pub size: u32,
    pub theme: Option<String>,
    pub fallback: Option<String>,
}

/// Represents the current loading state of an icon in the backend pixel cache.
#[derive(Clone, Debug)]
pub enum IconStatus {
    /// Icon lookup/rasterization is in progress on a background thread.
    Loading(Arc<()>),
    /// Icon has been successfully rasterized into pre-multiplied BGRA pixels.
    Ready {
        pixels: Arc<[u8]>,
        width: i32,
        height: i32,
        fallback: bool,
    },
    /// Icon could not be found via freedesktop lookup or fallback path.
    NotFound,
}

// ==========================================
// ICON CACHE MANAGEMENT
// ==========================================

/// Checks if a given icon is already in the cache. If not, triggers an
/// asynchronous background load. When the icon finishes loading, `on_ready`
/// is called so that the caller can trigger a redraw notification.
pub fn ensure_icon_loaded(
    icon_cache: &Arc<RwLock<HashMap<IconKey, IconStatus>>>,
    icon_key: IconKey,
    on_ready: impl FnOnce(&IconKey) + Send + Sync + 'static,
) {
    let ticket = Arc::new(());
    {
        let mut cache = icon_cache.write().unwrap();
        let std::collections::hash_map::Entry::Vacant(slot) = cache.entry(icon_key.clone()) else {
            return;
        };
        slot.insert(IconStatus::Loading(ticket.clone()));
    }
    let cache = Arc::clone(icon_cache);
    get_backend_runtime_handle().spawn(async move {
        let status = load_and_rasterize_icon_async(&icon_key).await;
        let ready = matches!(status, IconStatus::Ready { .. });
        {
            let mut cache = cache.write().unwrap();
            // Closing and reopening a window can start another load for the same key.
            if !matches!(cache.get(&icon_key), Some(IconStatus::Loading(current)) if Arc::ptr_eq(current, &ticket)) {
                return;
            }
            cache.insert(icon_key.clone(), status);
        }
        if ready {
            on_ready(&icon_key);
        }
    });
}

// ==========================================
// ICON LOADING (ASYNC)
// ==========================================

/// Main async entry point for icon loading.
/// Attempts to find the icon by app_id first, then falls back to the configured
/// fallback path if provided.
async fn load_and_rasterize_icon_async(icon: &IconKey) -> IconStatus {
    if let Some((pixels, width, height)) = fetch_icon_pixels(icon).await {
        return IconStatus::Ready {
            pixels: pixels.into(),
            width,
            height,
            fallback: false,
        };
    }

    let fallback_str = match &icon.fallback {
        Some(path) if Path::new(path).is_file() => path.clone(),
        _ => return IconStatus::NotFound,
    };

    let fb_key = IconKey {
        app_id: fallback_str,
        size: icon.size,
        theme: icon.theme.clone(),
        fallback: icon.fallback.clone(),
    };

    match fetch_icon_pixels(&fb_key).await {
        Some((pixels, width, height)) => IconStatus::Ready {
            pixels: pixels.into(),
            width,
            height,
            fallback: true,
        },
        None => IconStatus::NotFound,
    }
}

// ==========================================
// ICON RESOLUTION (FREEDESKTOP)
// ==========================================

/// Only read the main entry; desktop actions can have their own icons.
fn desktop_icon(content: &str) -> Option<(&str, Option<&str>)> {
    let mut lines = content.lines().map(str::trim);
    lines.find(|line| *line == "[Desktop Entry]")?;
    let mut icon = None;
    let mut class = None;
    for line in lines.take_while(|line| !line.starts_with('[')) {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "Icon" => icon = Some(value),
            "StartupWMClass" => class = Some(value),
            _ => {}
        }
    }
    Some((icon?, class))
}

fn get_icon_from_desktop_file(app_id: &str) -> Option<String> {
    if app_id.is_empty() || app_id.contains('/') {
        return None;
    }
    let dirs = xdg::BaseDirectories::new();
    let entry = dirs
        .find_data_file(format!("applications/{app_id}.desktop"))
        .and_then(|path| std::fs::read_to_string(path).ok());
    if let Some((icon, _)) = entry.as_deref().and_then(desktop_icon) {
        return Some(icon.to_owned());
    }

    // Some windows use StartupWMClass instead of the desktop file ID.
    // Scan the XDG directories only on the first miss, across all docks.
    static CLASS_ICONS: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
        let mut icons = HashMap::new();
        for path in xdg::BaseDirectories::new().list_data_files_once("applications") {
            if path.extension().is_none_or(|ext| ext != "desktop") || !path.is_file() {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(path) else {
                continue;
            };
            if let Some((icon, Some(class))) = desktop_icon(&content) {
                icons
                    .entry(class.to_owned())
                    .or_insert_with(|| icon.to_owned());
            }
        }
        icons
    });
    CLASS_ICONS.get(app_id).cloned()
}

/// Fetches the raw BGRA pixel data for the given icon key.
/// Runs the blocking filesystem I/O and image processing on a dedicated
/// Tokio blocking thread to avoid stalling the async executor.
async fn fetch_icon_pixels(icon: &IconKey) -> Option<(Vec<u8>, i32, i32)> {
    let (app_id, theme, size) = (icon.app_id.to_string(), icon.theme.clone(), icon.size);

    tokio::task::spawn_blocking(move || {
        let load = |path: &Path| {
            let mut pixels = process_image_file(path, size)?;
            swizzle_rgba_to_bgra(&mut pixels);
            Some((pixels, size as i32, size as i32))
        };
        let path = Path::new(&app_id);
        if path.is_file() {
            return load(path);
        }

        let (app_id_lower, app_id_short) = generate_search_variants(&app_id);
        let ordered_sizes = generate_ordered_sizes(size);

        let mut names_to_try = Vec::new();

        if let Some(desktop_icon_name) = get_icon_from_desktop_file(&app_id) {
            names_to_try.push(desktop_icon_name);
        }

        for name in [app_id.clone(), app_id_lower, app_id_short] {
            if !names_to_try.contains(&name) {
                names_to_try.push(name);
            }
        }

        for name in &names_to_try {
            let path = Path::new(name);
            if path.is_absolute() {
                if let Some(image) = load(path) {
                    return Some(image);
                }
                continue;
            }
            for &size_u16 in &ordered_sizes {
                let mut builder = freedesktop_icons::lookup(name).with_size(size_u16);
                if let Some(t) = &theme {
                    if !t.is_empty() {
                        builder = builder.with_theme(t);
                    }
                }
                if let Some(image) = builder.find().and_then(|path| load(&path)) {
                    return Some(image);
                }
            }
        }
        None
    })
    .await
    .unwrap_or(None)
}

// ==========================================
// IMAGE PROCESSING
// ==========================================

/// Dispatches image processing based on file extension (SVG vs raster).
fn process_image_file(path: &Path, size: u32) -> Option<Vec<u8>> {
    let extension = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    match extension {
        "svg" => rasterize_svg(path, size),
        "png" | "jpg" | "jpeg" => decode_and_resize_raster(path, size),
        _ => None,
    }
}

/// Rasterizes an SVG file to RGBA pixels at the given target size using `resvg`.
fn rasterize_svg(path: &Path, size: u32) -> Option<Vec<u8>> {
    let svg_data = std::fs::read(path).ok()?;
    let opt = Options::default();
    let tree = Tree::from_data(&svg_data, &opt).ok()?;
    let mut pixmap = Pixmap::new(size, size)?;

    let svg_size = tree.size();
    let scale = (size as f32 / svg_size.width()).min(size as f32 / svg_size.height());
    let transform = Transform::from_scale(scale, scale);

    resvg::render(&tree, transform, &mut pixmap.as_mut());
    Some(pixmap.take())
}

/// Decodes a raster image (PNG/JPEG) and resizes it to the target size.
/// Pre-multiplies alpha for Cairo compatibility.
fn decode_and_resize_raster(path: &Path, size: u32) -> Option<Vec<u8>> {
    let img = image::open(path).ok()?;
    let resized = img.resize_exact(size, size, FilterType::Lanczos3);
    let mut rgba_img = resized.into_rgba8();

    for pixel in rgba_img.pixels_mut() {
        let alpha = pixel[3] as f32 / 255.0;
        pixel[0] = (pixel[0] as f32 * alpha) as u8;
        pixel[1] = (pixel[1] as f32 * alpha) as u8;
        pixel[2] = (pixel[2] as f32 * alpha) as u8;
    }
    Some(rgba_img.into_raw())
}

/// Converts RGBA pixel data to BGRA format (required by Cairo's ARgb32).
#[inline(always)]
fn swizzle_rgba_to_bgra(pixels: &mut [u8]) {
    for chunk in pixels.chunks_exact_mut(4) {
        let r = chunk[0];
        let b = chunk[2];
        chunk[0] = b;
        chunk[2] = r;
    }
}

/// Generates lowercase and short (last dot-segment) variants of an app_id
/// for fuzzy icon lookup.
fn generate_search_variants(app_id: &str) -> (String, String) {
    let app_id_lower = app_id.to_lowercase();
    let app_id_short = app_id_lower
        .split('.')
        .last()
        .unwrap_or(&app_id_lower)
        .to_string();
    (app_id_lower, app_id_short)
}

/// Generates an ordered list of standard icon sizes to try, starting from
/// the closest size >= target and then falling back to smaller sizes.
fn generate_ordered_sizes(target_size: u32) -> Vec<u16> {
    const STANDARD_SIZES: [u16; 21] = [
        8, 16, 20, 22, 24, 28, 32, 36, 42, 44, 48, 64, 72, 96, 128, 150, 192, 256, 384, 512, 1024,
    ];
    let partition_point = STANDARD_SIZES.partition_point(|&x| x < target_size as u16);
    STANDARD_SIZES[partition_point..]
        .iter()
        .chain(STANDARD_SIZES[..partition_point].iter().rev())
        .copied()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_class_after_absolute_icon_path() {
        let entry = "[Desktop Entry]\nIcon=/opt/example/icon.png\nStartupWMClass=org.example.dev\n";
        assert_eq!(
            desktop_icon(entry),
            Some(("/opt/example/icon.png", Some("org.example.dev")))
        );
    }

    #[test]
    fn ignores_action_icons_and_classes() {
        let entry =
            "[Desktop Entry]\nIcon=example\n[Desktop Action New]\nIcon=new\nStartupWMClass=other";
        assert_eq!(desktop_icon(entry), Some(("example", None)));
        assert_eq!(desktop_icon(&entry.replace("Icon=example", "")), None);
    }
}
