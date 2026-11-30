//! Tray icon, drawn at runtime (no image files to ship): a VCI dongle seen
//! from the front, with the J1962 (OBD-II) trapezoid face and its pins at
//! the top and a status LED below. A slash is added when no adapter is
//! connected. On macOS it's a template image (black + alpha, the menu bar
//! tints it). On Windows it's coloured: green when connected, grey when idle,
//! amber when the manager isn't running.
//!
//! scripts/make_icons.py draws the same shape for the app icon; keep the two
//! in sync.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Connected,
    Idle,
    ManagerDown,
}

pub fn rgba(state: State, size: u32, template: bool, small: bool) -> Vec<u8> {
    let (r, g, b) = if template {
        (0, 0, 0)
    } else {
        match state {
            State::Connected => (0x22, 0xc5, 0x5e),
            State::Idle => (0x9a, 0xa4, 0xb5),
            State::ManagerDown => (0xf5, 0x9e, 0x0b),
        }
    };
    let alpha_scale = match (state, template) {
        (State::ManagerDown, true) => 0.5,
        _ => 1.0,
    };
    let slashed = state != State::Connected;
    let px = 1.0 / size as f32;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let p = ((x as f32 + 0.5) * px, (y as f32 + 0.5) * px);
            let mut d = glyph_sdf(p, small);
            if slashed {
                let s = seg_sdf(p, (0.12, 0.10), (0.88, 0.94));
                d = d.max(-(s - 0.085)); // cut a gap around the slash
                d = d.min(s - 0.045); // the slash itself
            }
            let cov = (0.5 - d / px).clamp(0.0, 1.0) * alpha_scale;
            out.extend_from_slice(&[r, g, b, (cov * 255.0).round() as u8]);
        }
    }
    out
}

fn rounded_box(p: (f32, f32), c: (f32, f32), half: (f32, f32), r: f32) -> f32 {
    let qx = (p.0 - c.0).abs() - half.0 + r;
    let qy = (p.1 - c.1).abs() - half.1 + r;
    (qx.max(0.0).hypot(qy.max(0.0))) + qx.max(qy).min(0.0) - r
}

/// Convex quad (top edge x0t..x1t at yt, bottom x0b..x1b at yb), rounded.
fn trapezoid(p: (f32, f32), top: (f32, f32), bottom: (f32, f32), yt: f32, yb: f32, r: f32) -> f32 {
    let hp = |a: (f32, f32), b: (f32, f32)| {
        let (nx, ny) = (b.1 - a.1, -(b.0 - a.0));
        let l = nx.hypot(ny);
        ((p.0 - a.0) * nx + (p.1 - a.1) * ny) / l
    };
    let (tl, tr, br, bl) = ((top.0, yt), (top.1, yt), (bottom.1, yb), (bottom.0, yb));
    hp(tl, tr).max(hp(tr, br)).max(hp(br, bl)).max(hp(bl, tl)) - r
}

/// Signed distance (unit square, y down) to the dongle. `small`: pin slots
/// instead of pin dots, for icons shown at 16-24 px.
fn glyph_sdf(p: (f32, f32), small: bool) -> f32 {
    let body = rounded_box(p, (0.5, 0.52), (0.31, 0.42), 0.12);
    let face = trapezoid(p, (0.26, 0.74), (0.33, 0.67), 0.20, 0.50, 0.03);
    let mut d = body.max(-face);
    let pins = if small {
        rounded_box(p, (0.5, 0.295), (0.165, 0.035), 0.03).min(rounded_box(p, (0.5, 0.405), (0.12, 0.035), 0.03))
    } else {
        let dot = |x: f32, y: f32| (p.0 - x).hypot(p.1 - y) - 0.03;
        let top = (0..4).map(|i| dot(0.356 + i as f32 * 0.096, 0.29)).fold(f32::MAX, f32::min);
        let bottom = (0..3).map(|i| dot(0.404 + i as f32 * 0.096, 0.40)).fold(f32::MAX, f32::min);
        top.min(bottom)
    };
    d = d.min(pins);
    let led = (p.0 - 0.5).hypot(p.1 - 0.74) - 0.055;
    d.max(-led)
}

fn seg_sdf(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (pax, pay) = (p.0 - a.0, p.1 - a.1);
    let (bax, bay) = (b.0 - a.0, b.1 - a.1);
    let h = ((pax * bax + pay * bay) / (bax * bax + bay * bay)).clamp(0.0, 1.0);
    let (qx, qy) = (pax - bax * h, pay - bay * h);
    (qx * qx + qy * qy).sqrt()
}

pub fn tray_icon(state: State) -> tray_icon::Icon {
    // macOS menu bars are retina: pin dots stay legible. Windows shows tray
    // icons at 16-24 px: pin slots.
    let template = cfg!(target_os = "macos");
    let size = if template { 44 } else { 32 };
    tray_icon::Icon::from_rgba(rgba(state, size, template, !template), size, size).expect("icon")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha(img: &[u8], size: u32, u: f32, v: f32) -> u8 {
        let (x, y) = ((u * size as f32) as u32, (v * size as f32) as u32);
        img[((y * size + x) * 4 + 3) as usize]
    }

    #[test]
    fn dongle_shape() {
        for small in [false, true] {
            let img = rgba(State::Connected, 64, true, small);
            assert_eq!(alpha(&img, 64, 0.25, 0.85), 255, "body is solid");
            assert_eq!(alpha(&img, 64, 0.5, 0.74), 0, "LED is a hole");
            assert_eq!(alpha(&img, 64, 0.5, 0.47), 0, "face below the pins is a hole");
            assert_eq!(alpha(&img, 64, 0.452, 0.29), 255, "a top-row pin is solid");
            assert_eq!(alpha(&img, 64, 0.04, 0.5), 0, "outside the body is clear");
        }
        // Not connected: the slash crosses the top-left corner area.
        let img = rgba(State::Idle, 64, true, false);
        assert_eq!(alpha(&img, 64, 0.16, 0.15), 255);
    }
}
