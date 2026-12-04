//! The Penguin Quality logo, drawn in code so there is no binary asset to keep in sync.
//! Used for the window icon and written as a `.ico` for the Desktop shortcut.

/// Which app the icon is for. The Match Simulator gets an orange tile and a play mark.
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

/// Team 6238 yellow.
pub const YELLOW: [u8; 3] = [255, 239, 0];

/// One point of the icon in unit coordinates (0..1, y down): a penguin on a yellow tile whose
/// white belly carries a check mark (the app) or a play triangle (the Match Simulator).
fn sample(u: f32, v: f32, variant: Variant) -> [f32; 4] {
    let tile = match variant {
        Variant::App => rgb(YELLOW[0], YELLOW[1], YELLOW[2]),
        Variant::MatchSim => rgb(255, 159, 67),
    };
    let ink = rgb(17, 19, 23);
    let white = rgb(255, 255, 255);

    if !in_rounded_rect(u, v, 0.233) {
        return [0.0; 4];
    }
    // Feet.
    if seg_dist(u, v, 0.367, 0.867, 0.467, 0.867) < 0.025
        || seg_dist(u, v, 0.533, 0.867, 0.633, 0.867) < 0.025
    {
        return ink;
    }
    let body = in_ellipse(u, v, 0.5, 0.43, 0.225, 0.28)
        || ((0.275..=0.725).contains(&u) && (0.43..=0.65).contains(&v))
        || in_ellipse(u, v, 0.5, 0.65, 0.225, 0.217);
    if !body {
        return tile;
    }
    let belly = in_ellipse(u, v, 0.5, 0.52, 0.133, 0.17)
        || ((0.367..=0.633).contains(&u) && (0.52..=0.67).contains(&v))
        || in_ellipse(u, v, 0.5, 0.67, 0.133, 0.125);
    if belly {
        let mark = match variant {
            Variant::App => on_check(u - 0.5, v - 0.575),
            Variant::MatchSim => on_play(u - 0.5, v - 0.6),
        };
        return if mark { ink } else { white };
    }
    for ex in [0.433, 0.567] {
        if in_ellipse(u, v, ex, 0.267, 0.027, 0.027) {
            return white;
        }
    }
    // Beak: downward triangle under the eyes.
    let ty = v - 0.308;
    if (0.0..=0.06).contains(&ty) && (u - 0.5).abs() <= 0.042 * (1.0 - ty / 0.06) {
        return tile;
    }
    ink
}

fn on_check(x: f32, y: f32) -> bool {
    // (50,69) -> (57,77) -> (71,59) on the 120-unit drawing, relative to the belly center.
    seg_dist(x, y, -0.083, 0.0, -0.025, 0.067) < 0.03
        || seg_dist(x, y, -0.025, 0.067, 0.092, -0.083) < 0.03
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
