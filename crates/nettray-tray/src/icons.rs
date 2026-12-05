// SPDX-License-Identifier: MIT
use std::path::PathBuf;

use ksni::Icon;

use crate::view::Glyph;

/// Pixmap sizes published for the tray icon (theme-independent fallback).
const SIZES: [i32; 2] = [16, 32];

/// Neutral gray that stays visible on both light and dark panels.
const COLOR: [u8; 4] = [0xFF, 0x9E, 0x9E, 0x9E];

/// Icon names used inside the embedded theme (and as SNI icon names).
const GLYPH_NAMES: [(Glyph, &str); 4] = [
    (Glyph::Airplane, "nettray-airplane"),
    (Glyph::Wireless, "nettray-wireless"),
    (Glyph::Wired, "nettray-wired"),
    (Glyph::Offline, "nettray-offline"),
];

/// Embedded PNGs for hosts that resolve icon names from `IconThemePath`.
///
/// The layout matches the freedesktop icon theme spec and mirrors the
/// ARGB32 pixmaps below exactly.
fn png(glyph: Glyph, size: i32) -> &'static [u8] {
    match (glyph, size) {
        (Glyph::Airplane, 16) => {
            include_bytes!("../assets/icons/16x16/apps/nettray-airplane.png")
        }
        (Glyph::Airplane, 32) => {
            include_bytes!("../assets/icons/32x32/apps/nettray-airplane.png")
        }
        (Glyph::Wireless, 16) => {
            include_bytes!("../assets/icons/16x16/apps/nettray-wireless.png")
        }
        (Glyph::Wireless, 32) => {
            include_bytes!("../assets/icons/32x32/apps/nettray-wireless.png")
        }
        (Glyph::Wired, 16) => include_bytes!("../assets/icons/16x16/apps/nettray-wired.png"),
        (Glyph::Wired, 32) => include_bytes!("../assets/icons/32x32/apps/nettray-wired.png"),
        (Glyph::Offline, 16) => {
            include_bytes!("../assets/icons/16x16/apps/nettray-offline.png")
        }
        (Glyph::Offline, 32) => {
            include_bytes!("../assets/icons/32x32/apps/nettray-offline.png")
        }
        _ => unreachable!("png is only called with published sizes"),
    }
}

fn glyph_name(glyph: Glyph) -> &'static str {
    GLYPH_NAMES
        .iter()
        .find(|(candidate, _)| *candidate == glyph)
        .map(|(_, name)| *name)
        .expect("every glyph has a name")
}

/// Directory of the installed embedded icon theme, if `install_icon_theme`
/// ran successfully.
static THEME_PATH: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();

/// Writes the embedded icon theme to the user's cache directory.
///
/// Idempotent: existing files with identical content are left alone.
pub fn install_icon_theme() {
    let _ = THEME_PATH.get_or_init(install);
}

/// The installed theme directory, for the SNI `IconThemePath` property.
pub fn icon_theme_path() -> Option<String> {
    THEME_PATH
        .get_or_init(install)
        .as_ref()
        .map(|path| path.display().to_string())
}

/// Absolute path to the PNG for `glyph`, usable directly as the SNI icon
/// name: hosts like ironbar resolve an existing file path as a local image,
/// and hosts that do not fall back to the pixmaps.
pub fn icon_file_path(glyph: Glyph) -> Option<String> {
    let theme_dir = THEME_PATH.get_or_init(install).as_ref()?;
    Some(
        theme_dir
            .join(format!("32x32/apps/{}.png", glyph_name(glyph)))
            .display()
            .to_string(),
    )
}

fn install() -> Option<PathBuf> {
    let base = match std::env::var("XDG_CACHE_HOME")
        .ok()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    {
        Some(base) => base,
        None => {
            let home = std::env::var("HOME").ok()?;
            PathBuf::from(home).join(".cache")
        }
    };

    let theme_dir = base.join("nettray").join("icons");
    let index = concat!(
        "[Icon Theme]\n",
        "Name=nettray\n",
        "Comment=Nettray embedded icons\n",
        "Inherits=hicolor\n",
        "Directories=16x16/apps,32x32/apps\n",
        "\n",
        "[16x16/apps]\n",
        "Size=16\n",
        "Type=Fixed\n",
        "\n",
        "[32x32/apps]\n",
        "Size=32\n",
        "Type=Fixed\n",
    );

    let mut writes: Vec<(String, &[u8])> = vec![("index.theme".to_string(), index.as_bytes())];
    for (glyph, _) in GLYPH_NAMES {
        for size in SIZES {
            writes.push((
                format!("{size}x{size}/apps/{}.png", glyph_name(glyph)),
                png(glyph, size),
            ));
        }
    }

    for (relative, content) in writes {
        let path = theme_dir.join(relative);
        if std::fs::read(&path).is_ok_and(|existing| existing == content) {
            continue;
        }
        if let Some(parent) = path.parent()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            log::warn!("failed to create icon theme directory: {error}");
            return None;
        }
        if let Err(error) = std::fs::write(&path, content) {
            log::warn!("failed to write {}: {error}", path.display());
            return None;
        }
    }

    Some(theme_dir)
}

/// Renders the glyph for `glyph` at every supported size.
///
/// The returned icons use ARGB32 in network byte order, as the
/// StatusNotifierItem specification requires.
pub fn icons(glyph: Glyph) -> Vec<Icon> {
    SIZES.iter().map(|&size| render(glyph, size)).collect()
}

fn render(glyph: Glyph, size: i32) -> Icon {
    let size = size as usize;
    let mut data = vec![0u8; size * size * 4];

    for y in 0..size {
        for x in 0..size {
            let u = (x as f32 + 0.5) / size as f32;
            let v = (y as f32 + 0.5) / size as f32;
            if is_opaque(glyph, u, v) {
                let offset = (y * size + x) * 4;
                data[offset..offset + 4].copy_from_slice(&COLOR);
            }
        }
    }

    Icon {
        width: size as i32,
        height: size as i32,
        data,
    }
}

fn is_opaque(glyph: Glyph, u: f32, v: f32) -> bool {
    match glyph {
        Glyph::Airplane => airplane(u, v),
        Glyph::Wireless => wireless(u, v),
        Glyph::Wired => wired(u, v),
        Glyph::Offline => offline(u, v),
    }
}

/// Simple airplane silhouette: fuselage bar, swept wings, tail.
fn airplane(u: f32, v: f32) -> bool {
    let cx = (u - 0.5).abs();

    if cx <= 0.045 && (0.06..=0.94).contains(&v) {
        return true;
    }

    let wing_w = if !(0.38..=0.56).contains(&v) {
        0.0
    } else if v <= 0.50 {
        0.05 + 0.39 * ((v - 0.38) / 0.12)
    } else {
        0.44 - 0.30 * ((v - 0.50) / 0.06)
    };
    if cx <= wing_w {
        return true;
    }

    let tail_w = if !(0.80..=0.90).contains(&v) {
        0.0
    } else if v <= 0.85 {
        0.05 + 0.16 * ((v - 0.80) / 0.05)
    } else {
        0.21 - 0.10 * ((v - 0.85) / 0.05)
    };
    cx <= tail_w
}

/// Wi-Fi symbol: a dot with three arcs centered at the bottom middle.
fn wireless(u: f32, v: f32) -> bool {
    let d = ((u - 0.5).powi(2) + (v - 1.0).powi(2)).sqrt();

    if d < 0.10 {
        return true;
    }
    if (u - 0.5).abs() > d * 0.85 {
        return false;
    }

    (0.28..=0.34).contains(&d) || (0.48..=0.54).contains(&d) || (0.68..=0.74).contains(&d)
}

/// Ethernet-plug-like glyph: rounded body with a pin on each side.
fn wired(u: f32, v: f32) -> bool {
    if in_rounded_rect(u, v, 0.18, 0.82, 0.30, 0.62, 0.08) {
        return true;
    }

    let pin_v = (0.43..=0.49).contains(&v);
    ((0.03..=0.14).contains(&u) || (0.86..=0.97).contains(&u)) && pin_v
}

/// Empty ring: nothing is connected.
fn offline(u: f32, v: f32) -> bool {
    let d = ((u - 0.5).powi(2) + (v - 0.5).powi(2)).sqrt();
    (0.28..=0.35).contains(&d)
}

fn in_rounded_rect(u: f32, v: f32, x0: f32, x1: f32, y0: f32, y1: f32, r: f32) -> bool {
    if !(x0..=x1).contains(&u) || !(y0..=y1).contains(&v) {
        return false;
    }

    let dx = if u < x0 + r {
        x0 + r - u
    } else if u > x1 - r {
        u - (x1 - r)
    } else {
        0.0
    };
    let dy = if v < y0 + r {
        y0 + r - v
    } else if v > y1 - r {
        v - (y1 - r)
    } else {
        0.0
    };

    dx * dx + dy * dy <= r * r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel_at(icon: &Icon, x: usize, y: usize) -> [u8; 4] {
        assert_eq!(
            (icon.width * icon.height * 4) as usize,
            icon.data.len(),
            "ARGB data must match the icon dimensions"
        );
        let offset = (y * icon.width as usize + x) * 4;
        icon.data[offset..offset + 4]
            .try_into()
            .expect("4-byte pixel slice")
    }

    #[test]
    fn glyphs_render_at_every_published_size() {
        for glyph in [
            Glyph::Airplane,
            Glyph::Wireless,
            Glyph::Wired,
            Glyph::Offline,
        ] {
            let icons = icons(glyph);
            assert_eq!(icons.len(), SIZES.len());
            for (icon, &size) in icons.iter().zip(&SIZES) {
                assert_eq!(icon.width, size);
                assert_eq!(icon.height, size);
            }
        }
    }

    #[test]
    fn airplane_body_is_opaque() {
        let icon = &icons(Glyph::Airplane)[0];
        assert_eq!(pixel_at(icon, 8, 8), COLOR);
        assert_eq!(pixel_at(icon, 8, 2), COLOR, "fuselage nose");
        // Far outside the silhouette.
        assert_eq!(pixel_at(icon, 1, 1)[3], 0);
    }

    #[test]
    fn wireless_dot_is_opaque_and_top_is_empty() {
        let icon = &icons(Glyph::Wireless)[0];
        assert_eq!(pixel_at(icon, 8, 14), COLOR, "signal dot");
        assert_eq!(pixel_at(icon, 8, 1)[3], 0, "no signal above the arcs");
    }

    #[test]
    fn wired_body_is_opaque() {
        let icon = &icons(Glyph::Wired)[0];
        assert_eq!(pixel_at(icon, 8, 8), COLOR, "plug body");
        assert_eq!(pixel_at(icon, 1, 7), COLOR, "left pin");
    }

    #[test]
    fn offline_is_an_empty_ring() {
        let icon = &icons(Glyph::Offline)[0];
        assert_eq!(pixel_at(icon, 8, 8)[3], 0, "hollow center");
        assert_eq!(pixel_at(icon, 8, 3), COLOR, "ring top");
    }
}
