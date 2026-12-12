// SPDX-License-Identifier: MIT
//! The tray icons, drawn in code.
//!
//! Every glyph is defined as geometry on a 32-unit grid and rendered with
//! anti-aliasing (4×4 samples per pixel) at each published size. The same
//! pixels are published as SNI pixmaps and written as PNGs into a small
//! icon theme, so the pixmaps and the theme can never disagree.
use std::path::PathBuf;

use ksni::Icon;

use crate::view::Glyph;

/// Pixmap sizes published for the tray icon (theme-independent fallback).
const SIZES: [i32; 2] = [16, 32];

/// Light gray: close to the secondary text of dark themes, and still
/// visible on light panels.
const RGB: [u8; 3] = [0xC0, 0xC0, 0xC0];

/// Opacity of the unlit parts of the Wi-Fi fan.
const DIM: f32 = 0.3;

/// Opacity of the struck-through fan in the offline glyph.
const OFFLINE_DIM: f32 = 0.35;

/// Samples per pixel along each axis.
const SAMPLES: usize = 4;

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
            .join(format!("32x32/apps/{}.png", glyph.icon_name()))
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

    let mut writes: Vec<(String, Vec<u8>)> =
        vec![("index.theme".to_string(), index.as_bytes().to_vec())];
    for glyph in Glyph::ALL {
        for icon in icons(glyph) {
            writes.push((
                format!(
                    "{size}x{size}/apps/{}.png",
                    glyph.icon_name(),
                    size = icon.width
                ),
                png(&icon),
            ));
        }
    }

    let current: Vec<String> = writes
        .iter()
        .map(|(relative, _)| relative.clone())
        .collect();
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

    remove_unused_icons(&theme_dir, &current);
    Some(theme_dir)
}

/// Removes icons that earlier nettray versions wrote and this one no
/// longer uses (renamed or dropped glyphs). Only `nettray-*.png` files in
/// the theme's own size directories are considered; `current` lists the
/// theme-relative paths just written.
fn remove_unused_icons(theme_dir: &std::path::Path, current: &[String]) {
    for size in SIZES {
        let relative_dir = format!("{size}x{size}/apps");
        let Ok(entries) = std::fs::read_dir(theme_dir.join(&relative_dir)) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let ours = name.starts_with("nettray-") && name.ends_with(".png");
            if !ours || current.contains(&format!("{relative_dir}/{name}")) {
                continue;
            }
            if let Err(error) = std::fs::remove_file(entry.path()) {
                log::warn!("failed to remove unused icon {name}: {error}");
            }
        }
    }
}

/// Encodes an ARGB32 icon as an RGBA PNG.
///
/// The image data is stored uncompressed (deflate "stored" blocks): the
/// icons are a few kilobytes, so a compressor is not worth a dependency.
fn png(icon: &Icon) -> Vec<u8> {
    let width = icon.width as usize;
    let mut raw = Vec::with_capacity(icon.data.len() + icon.height as usize);
    for row in icon.data.chunks(width * 4) {
        raw.push(0); // filter type: none
        for pixel in row.chunks(4) {
            raw.extend_from_slice(&[pixel[1], pixel[2], pixel[3], pixel[0]]);
        }
    }

    let mut zlib = vec![0x78, 0x01];
    let mut blocks = raw.chunks(0xFFFF).peekable();
    while let Some(block) = blocks.next() {
        zlib.push(u8::from(blocks.peek().is_none()));
        let len = block.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(block);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(icon.width as u32).to_be_bytes());
    ihdr.extend_from_slice(&(icon.height as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA, no interlace

    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    for (kind, data) in [(b"IHDR", ihdr), (b"IDAT", zlib), (b"IEND", Vec::new())] {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(&data);
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }
    out
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in data {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// Renders `glyph` at every published size.
///
/// The returned icons use ARGB32 in network byte order, as the
/// StatusNotifierItem specification requires.
pub fn icons(glyph: Glyph) -> Vec<Icon> {
    SIZES.iter().map(|&size| render(glyph, size)).collect()
}

fn render(glyph: Glyph, size: i32) -> Icon {
    let pixels = size as usize;
    let unit = 32.0 / size as f32;
    let mut data = Vec::with_capacity(pixels * pixels * 4);

    for y in 0..pixels {
        for x in 0..pixels {
            let mut sum = 0.0;
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let px = (x as f32 + (sx as f32 + 0.5) / SAMPLES as f32) * unit;
                    let py = (y as f32 + (sy as f32 + 0.5) / SAMPLES as f32) * unit;
                    sum += coverage(glyph, px, py);
                }
            }
            let alpha = (sum / (SAMPLES * SAMPLES) as f32 * 255.0).round() as u8;
            if alpha == 0 {
                data.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                data.extend_from_slice(&[alpha, RGB[0], RGB[1], RGB[2]]);
            }
        }
    }

    Icon {
        width: size,
        height: size,
        data,
    }
}

/// Opacity of `glyph` at the point (`x`, `y`) of the 32-unit grid.
fn coverage(glyph: Glyph, x: f32, y: f32) -> f32 {
    match glyph {
        Glyph::Airplane => solid(airplane(x, y)),
        Glyph::Offline => {
            if near_segment(x, y, (6.0, 6.0), (26.0, 26.0), 1.5) {
                1.0
            } else if near_segment(x, y, (5.0, 5.0), (27.0, 27.0), 3.5) {
                // Gap that keeps the slash apart from the fan.
                0.0
            } else if wifi_part(x, y).is_some() {
                OFFLINE_DIM
            } else {
                0.0
            }
        }
        Glyph::Wired { vpn } => with_lock(vpn, x, y, solid(ethernet_jack(x, y))),
        Glyph::Wireless { level, vpn } => {
            let fan = match wifi_part(x, y) {
                // Part 0 is the dot, always lit; arc n is lit from level n+1.
                Some(part) if part < level.clamp(1, 4) => 1.0,
                Some(_) => DIM,
                None => 0.0,
            };
            with_lock(vpn, x, y, fan)
        }
    }
}

fn solid(inside: bool) -> f32 {
    if inside { 1.0 } else { 0.0 }
}

/// Draws the VPN lock in the bottom-right corner, with a gap cut out of
/// the base glyph around it.
fn with_lock(vpn: bool, x: f32, y: f32, base: f32) -> f32 {
    if !vpn {
        base
    } else if lock(x, y) {
        1.0
    } else if in_rounded_rect(x, y, (17.0, 14.5), (32.5, 32.5), 3.0) {
        0.0
    } else {
        base
    }
}

/// Padlock: a body and a shackle.
fn lock(x: f32, y: f32) -> bool {
    if in_rounded_rect(x, y, (19.0, 22.5), (31.0, 31.0), 1.75) {
        return true;
    }
    let legs = (x - 21.75).abs() <= 1.25 || (x - 28.25).abs() <= 1.25;
    if legs && (20.0..=22.5).contains(&y) {
        return true;
    }
    y <= 20.0 && (distance(x, y, 25.0, 20.0) - 3.25).abs() <= 1.25
}

/// Which part of the Wi-Fi fan covers the point: 0 is the dot, 1–3 the
/// arcs from the inside out.
fn wifi_part(x: f32, y: f32) -> Option<u8> {
    const CENTER: (f32, f32) = (16.0, 26.0);
    const RADII: [f32; 3] = [7.0, 12.0, 17.0];
    const HALF_WIDTH: f32 = 1.5;

    if distance(x, y, CENTER.0, CENTER.1) <= 2.75 {
        return Some(0);
    }
    let d = distance(x, y, CENTER.0, CENTER.1);
    let (dx, dy) = (x - CENTER.0, y - CENTER.1);
    // Each arc spans 45° to either side of straight up, with round caps.
    let half = std::f32::consts::FRAC_1_SQRT_2;
    for (index, radius) in RADII.into_iter().enumerate() {
        let in_span = dy < 0.0 && dx.abs() <= -dy;
        let on_arc = in_span && (d - radius).abs() <= HALF_WIDTH;
        let end_y = CENTER.1 - radius * half;
        let on_cap = [CENTER.0 - radius * half, CENTER.0 + radius * half]
            .into_iter()
            .any(|end_x| distance(x, y, end_x, end_y) <= HALF_WIDTH);
        if on_arc || on_cap {
            return Some(index as u8 + 1);
        }
    }
    None
}

/// Front view of an RJ45 jack: the port outline and four contacts.
fn ethernet_jack(x: f32, y: f32) -> bool {
    const OUTLINE: [(f32, f32); 8] = [
        (5.5, 6.0),
        (26.5, 6.0),
        (26.5, 21.5),
        (21.5, 21.5),
        (21.5, 26.0),
        (10.5, 26.0),
        (10.5, 21.5),
        (5.5, 21.5),
    ];
    let on_outline = (0..OUTLINE.len()).any(|index| {
        let next = OUTLINE[(index + 1) % OUTLINE.len()];
        near_segment(x, y, OUTLINE[index], next, 1.5)
    });
    on_outline
        || [11.0, 14.33, 17.67, 21.0]
            .into_iter()
            .any(|cx| near_segment(x, y, (cx, 10.0), (cx, 14.0), 1.0))
}

/// Filled airplane silhouette, nose up.
fn airplane(x: f32, y: f32) -> bool {
    const OUTLINE: [(f32, f32); 22] = [
        (16.0, 2.5),
        (17.0, 2.8),
        (17.7, 3.6),
        (18.0, 5.5),
        (18.0, 12.0),
        (29.0, 18.5),
        (29.0, 21.5),
        (18.0, 18.0),
        (18.0, 25.0),
        (21.5, 27.5),
        (21.5, 30.0),
        (16.0, 28.5),
        (10.5, 30.0),
        (10.5, 27.5),
        (14.0, 25.0),
        (14.0, 18.0),
        (3.0, 21.5),
        (3.0, 18.5),
        (14.0, 12.0),
        (14.0, 5.5),
        (14.3, 3.6),
        (15.0, 2.8),
    ];
    in_polygon(x, y, &OUTLINE)
}

fn distance(x: f32, y: f32, cx: f32, cy: f32) -> f32 {
    ((x - cx).powi(2) + (y - cy).powi(2)).sqrt()
}

/// Whether the point lies within `half_width` of the segment `a`–`b`
/// (a stroke with round caps).
fn near_segment(x: f32, y: f32, a: (f32, f32), b: (f32, f32), half_width: f32) -> bool {
    let (vx, vy) = (b.0 - a.0, b.1 - a.1);
    let t = (((x - a.0) * vx + (y - a.1) * vy) / (vx * vx + vy * vy)).clamp(0.0, 1.0);
    distance(x, y, a.0 + t * vx, a.1 + t * vy) <= half_width
}

/// Even-odd point-in-polygon test.
fn in_polygon(x: f32, y: f32, points: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let mut previous = points[points.len() - 1];
    for &point in points {
        if (point.1 > y) != (previous.1 > y)
            && x < previous.0 + (y - previous.1) * (point.0 - previous.0) / (point.1 - previous.1)
        {
            inside = !inside;
        }
        previous = point;
    }
    inside
}

fn in_rounded_rect(x: f32, y: f32, min: (f32, f32), max: (f32, f32), radius: f32) -> bool {
    if x < min.0 || x > max.0 || y < min.1 || y > max.1 {
        return false;
    }
    let dx = (min.0 + radius - x).max(x - (max.0 - radius)).max(0.0);
    let dy = (min.1 + radius - y).max(y - (max.1 - radius)).max(0.0);
    dx * dx + dy * dy <= radius * radius
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPAQUE: [u8; 4] = [0xFF, RGB[0], RGB[1], RGB[2]];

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

    /// The 32 px rendering, where one pixel is one grid unit.
    fn large(glyph: Glyph) -> Icon {
        icons(glyph).pop().expect("32 px icon")
    }

    fn alpha(glyph: Glyph, x: usize, y: usize) -> u8 {
        pixel_at(&large(glyph), x, y)[0]
    }

    const WIRED: Glyph = Glyph::Wired { vpn: false };
    const WIRED_VPN: Glyph = Glyph::Wired { vpn: true };

    #[test]
    fn glyphs_render_at_every_published_size() {
        for glyph in Glyph::ALL {
            let icons = icons(glyph);
            assert_eq!(icons.len(), SIZES.len());
            for (icon, &size) in icons.iter().zip(&SIZES) {
                assert_eq!(icon.width, size);
                assert_eq!(icon.height, size);
                assert!(icon.data.chunks(4).any(|pixel| pixel[0] == 0xFF));
            }
        }
    }

    #[test]
    fn edges_are_anti_aliased() {
        let icon = &icons(Glyph::Offline)[0];
        assert!(
            icon.data
                .chunks(4)
                .any(|pixel| pixel[0] > 0 && pixel[0] < 0xFF),
            "a 16 px slash has partly covered pixels"
        );
    }

    #[test]
    fn airplane_is_a_filled_silhouette() {
        let icon = large(Glyph::Airplane);
        assert_eq!(pixel_at(&icon, 15, 15), OPAQUE, "fuselage");
        assert_eq!(pixel_at(&icon, 25, 19), OPAQUE, "wing");
        assert_eq!(pixel_at(&icon, 1, 1)[0], 0);
    }

    #[test]
    fn ethernet_jack_is_an_outline_with_contacts() {
        assert_eq!(alpha(WIRED, 16, 6), 0xFF, "top edge");
        assert_eq!(alpha(WIRED, 11, 11), 0xFF, "first contact");
        assert_eq!(alpha(WIRED, 16, 18), 0, "hollow port");
    }

    #[test]
    fn wifi_arcs_light_up_with_the_level() {
        let weak = Glyph::Wireless {
            level: 1,
            vpn: false,
        };
        let strong = Glyph::Wireless {
            level: 4,
            vpn: false,
        };
        assert_eq!(alpha(weak, 15, 25), 0xFF, "the dot is always lit");
        assert_eq!(alpha(strong, 15, 8), 0xFF, "outer arc lit");
        assert_eq!(
            alpha(weak, 15, 8),
            (DIM * 255.0).round() as u8,
            "outer arc dimmed"
        );
        assert_eq!(alpha(strong, 15, 2), 0, "nothing above the arcs");
    }

    #[test]
    fn offline_is_a_dimmed_fan_struck_through() {
        assert_eq!(alpha(Glyph::Offline, 15, 15), 0xFF, "slash");
        assert_eq!(
            alpha(Glyph::Offline, 15, 8),
            (OFFLINE_DIM * 255.0).round() as u8,
            "dimmed outer arc"
        );
    }

    #[test]
    fn the_vpn_lock_is_cut_into_the_base_glyph() {
        assert_eq!(alpha(WIRED, 25, 27), 0, "no lock without a VPN");
        assert_eq!(alpha(WIRED_VPN, 25, 27), 0xFF, "lock body");
        assert_eq!(alpha(WIRED, 18, 25), 0xFF, "jack bottom edge");
        assert_eq!(alpha(WIRED_VPN, 18, 25), 0, "gap around the lock");
    }

    /// Decodes the stored-block PNG written by [`png`] back to ARGB32.
    fn decode(png: &[u8]) -> (u32, u32, Vec<u8>) {
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let mut offset = 8;
        let (mut width, mut height, mut zlib) = (0, 0, Vec::new());
        while offset < png.len() {
            let len = u32::from_be_bytes(png[offset..offset + 4].try_into().unwrap()) as usize;
            let kind = &png[offset + 4..offset + 8];
            let data = &png[offset + 8..offset + 8 + len];
            let crc =
                u32::from_be_bytes(png[offset + 8 + len..offset + 12 + len].try_into().unwrap());
            assert_eq!(crc, crc32(&png[offset + 4..offset + 8 + len]), "chunk CRC");
            match kind {
                b"IHDR" => {
                    width = u32::from_be_bytes(data[0..4].try_into().unwrap());
                    height = u32::from_be_bytes(data[4..8].try_into().unwrap());
                    assert_eq!(&data[8..], &[8, 6, 0, 0, 0]);
                }
                b"IDAT" => zlib.extend_from_slice(data),
                _ => {}
            }
            offset += 12 + len;
        }

        let mut raw = Vec::new();
        let mut at = 2;
        loop {
            let last = zlib[at] == 1;
            let len = u16::from_le_bytes([zlib[at + 1], zlib[at + 2]]) as usize;
            let nlen = u16::from_le_bytes([zlib[at + 3], zlib[at + 4]]);
            assert_eq!(nlen, !(len as u16));
            raw.extend_from_slice(&zlib[at + 5..at + 5 + len]);
            at += 5 + len;
            if last {
                break;
            }
        }
        assert_eq!(&zlib[at..], &adler32(&raw).to_be_bytes());

        let mut argb = Vec::new();
        for row in raw.chunks(width as usize * 4 + 1) {
            assert_eq!(row[0], 0, "filter type");
            for pixel in row[1..].chunks(4) {
                argb.extend_from_slice(&[pixel[3], pixel[0], pixel[1], pixel[2]]);
            }
        }
        (width, height, argb)
    }

    #[test]
    fn theme_pngs_hold_the_same_pixels_as_the_pixmaps() {
        for glyph in Glyph::ALL {
            for icon in icons(glyph) {
                let (width, height, argb) = decode(&png(&icon));
                assert_eq!((width as i32, height as i32), (icon.width, icon.height));
                assert_eq!(argb, icon.data, "{glyph:?} at {} px", icon.width);
            }
        }
    }

    #[test]
    fn unused_icons_are_removed_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!("nettray-icons-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let apps = dir.join("32x32/apps");
        std::fs::create_dir_all(&apps).unwrap();
        for name in [
            "nettray-wired.png",
            "nettray-wireless.png",
            "other.png",
            "nettray-notes.txt",
        ] {
            std::fs::write(apps.join(name), "").unwrap();
        }

        remove_unused_icons(&dir, &["32x32/apps/nettray-wired.png".to_string()]);

        let mut left: Vec<_> = std::fs::read_dir(&apps)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            left,
            ["nettray-notes.txt", "nettray-wired.png", "other.png"]
        );
    }

    #[test]
    fn checksums_match_known_values() {
        assert_eq!(crc32(b"IEND"), 0xAE42_6082);
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
    }
}
