//! The Penguin Quality icon, drawn in code so there is no binary asset to keep in sync.
//! Used for the window icon and written as a `.ico` for the Desktop shortcut.

/// Which app the icon is for. The Match Simulator gets an amber badge instead of green.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    App,
    MatchSim,
}

/// Square RGBA pixels, row-major from the top.
pub fn rgba(size: u32, variant: Variant) -> Vec<u8> {
    const SS: u32 = 4; // supersampling per axis
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let mut acc = [0f32; 4];
            for sy in 0..SS {
                for sx in 0..SS {
                    let u = (x as f32 + (sx as f32 + 0.5) / SS as f32) / size as f32;
                    let v = (y as f32 + (sy as f32 + 0.5) / SS as f32) / size as f32;
                    let c = sample(u, v, variant);
                    // premultiplied accumulate
                    acc[0] += c[0] * c[3];
                    acc[1] += c[1] * c[3];
                    acc[2] += c[2] * c[3];
                    acc[3] += c[3];
                }
            }
            let n = (SS * SS) as f32;
            let a = acc[3] / n;
            let (r, g, b) = if acc[3] > 0.0 {
                (acc[0] / acc[3], acc[1] / acc[3], acc[2] / acc[3])
            } else {
                (0.0, 0.0, 0.0)
            };
            out.extend_from_slice(&[
                (r * 255.0).round() as u8,
                (g * 255.0).round() as u8,
                (b * 255.0).round() as u8,
                (a * 255.0).round() as u8,
            ]);
        }
    }
    out
}

fn rgb(r: u8, g: u8, b: u8) -> [f32; 4] {
    [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0]
}

fn in_ellipse(u: f32, v: f32, cx: f32, cy: f32, rx: f32, ry: f32) -> bool {
    let dx = (u - cx) / rx;
    let dy = (v - cy) / ry;
    dx * dx + dy * dy <= 1.0
}

fn in_rounded_rect(u: f32, v: f32, r: f32) -> bool {
    let cx = u.clamp(r, 1.0 - r);
    let cy = v.clamp(r, 1.0 - r);
    let dx = u - cx;
    let dy = v - cy;
    dx * dx + dy * dy <= r * r
}

/// One point of the icon in unit coordinates (0..1, y down).
fn sample(u: f32, v: f32, variant: Variant) -> [f32; 4] {
    let bg = rgb(16, 21, 29);
    let ice = rgb(120, 188, 224);
    let body = rgb(10, 14, 20);
    let belly = rgb(236, 242, 248);
    let beak = rgb(240, 160, 56);
    let badge = match variant {
        Variant::App => rgb(46, 186, 118),
        Variant::MatchSim => rgb(214, 164, 72),
    };

    if !in_rounded_rect(u, v, 0.2) {
        return [0.0; 4];
    }

    // Badge (bottom-right) with a check mark or a play triangle.
    let (bx, by, br) = (0.76, 0.76, 0.19);
    if in_ellipse(u, v, bx, by, br, br) {
        let inner = in_ellipse(u, v, bx, by, br - 0.035, br - 0.035);
        if !inner {
            return bg;
        }
        let mark = match variant {
            Variant::App => on_check(u - bx, v - by),
            Variant::MatchSim => on_play(u - bx, v - by),
        };
        return if mark { rgb(255, 255, 255) } else { badge };
    }

    // Penguin: outline ring, body, belly, eyes, beak.
    let (pcx, pcy) = (0.45, 0.53);
    if in_ellipse(u, v, pcx, pcy, 0.30, 0.38) {
        if !in_ellipse(u, v, pcx, pcy, 0.27, 0.35) {
            return ice;
        }
        if in_ellipse(u, v, pcx, pcy + 0.08, 0.18, 0.25) {
            return belly;
        }
        // eyes
        for ex in [pcx - 0.08, pcx + 0.08] {
            if in_ellipse(u, v, ex, pcy - 0.17, 0.045, 0.05) {
                return if in_ellipse(u, v, ex + 0.01, pcy - 0.165, 0.02, 0.025) {
                    body
                } else {
                    belly
                };
            }
        }
        // beak: downward triangle under the eyes
        let ty = v - (pcy - 0.11);
        if (0.0..=0.07).contains(&ty) && (u - pcx).abs() <= 0.06 * (1.0 - ty / 0.07) {
            return beak;
        }
        return body;
    }
    bg
}

fn on_check(x: f32, y: f32) -> bool {
    // two thick segments: (-0.08,0.0)->(-0.02,0.06) and (-0.02,0.06)->(0.09,-0.06)
    seg_dist(x, y, -0.08, 0.0, -0.025, 0.055) < 0.025
        || seg_dist(x, y, -0.025, 0.055, 0.085, -0.065) < 0.025
}

fn on_play(x: f32, y: f32) -> bool {
    let x = x + 0.02;
    x >= -0.05 && x <= 0.08 && y.abs() <= (0.08 - x) * 0.75 && y.abs() <= 0.075
}

fn seg_dist(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let (dx, dy) = (bx - ax, by - ay);
    let t = (((px - ax) * dx + (py - ay) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    let (cx, cy) = (ax + t * dx - px, ay + t * dy - py);
    (cx * cx + cy * cy).sqrt()
}

/// Window icon for eframe.
pub fn egui_icon(variant: Variant) -> eframe::egui::IconData {
    let size = 64;
    eframe::egui::IconData {
        rgba: rgba(size, variant),
        width: size,
        height: size,
    }
}

/// A multi-size `.ico` (16, 32, 48, 256) with 32-bit BMP payloads.
pub fn ico_bytes(variant: Variant) -> Vec<u8> {
    let sizes = [16u32, 32, 48, 256];
    let images: Vec<Vec<u8>> = sizes.iter().map(|&s| bmp_payload(s, variant)).collect();
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type: icon
    out.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (size, img) in sizes.iter().zip(&images) {
        let dim = if *size >= 256 { 0u8 } else { *size as u8 };
        out.push(dim);
        out.push(dim);
        out.push(0); // palette
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bpp
        out.extend_from_slice(&(img.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += img.len() as u32;
    }
    for img in images {
        out.extend_from_slice(&img);
    }
    out
}

fn bmp_payload(size: u32, variant: Variant) -> Vec<u8> {
    let px = rgba(size, variant);
    let mask_row = size.div_ceil(32) * 4;
    let mut out = Vec::new();
    out.extend_from_slice(&40u32.to_le_bytes()); // BITMAPINFOHEADER
    out.extend_from_slice(&(size as i32).to_le_bytes());
    out.extend_from_slice(&((size * 2) as i32).to_le_bytes()); // XOR + AND
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&(size * size * 4 + mask_row * size).to_le_bytes());
    out.extend_from_slice(&[0u8; 16]); // resolution + palette counts
    for y in (0..size).rev() {
        for x in 0..size {
            let i = ((y * size + x) * 4) as usize;
            out.extend_from_slice(&[px[i + 2], px[i + 1], px[i], px[i + 3]]);
        }
    }
    out.extend(std::iter::repeat_n(0u8, (mask_row * size) as usize));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ico_has_four_images_and_valid_offsets() {
        let ico = ico_bytes(Variant::App);
        assert_eq!(u16::from_le_bytes([ico[4], ico[5]]), 4);
        let last = 6 + 16 * 3;
        let size = u32::from_le_bytes(ico[last + 8..last + 12].try_into().unwrap());
        let off = u32::from_le_bytes(ico[last + 12..last + 16].try_into().unwrap());
        assert_eq!((off + size) as usize, ico.len());
    }

    #[test]
    fn corners_are_transparent_center_is_opaque() {
        let px = rgba(32, Variant::App);
        assert_eq!(px[3], 0);
        let c = ((16 * 32 + 16) * 4 + 3) as usize;
        assert_eq!(px[c], 255);
    }
}
