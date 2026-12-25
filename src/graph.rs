//! Draws the small history graphs straight into pixels, which costs far less than a vector path.
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

pub const POINTS: usize = 60;
pub type Ink = (f32, f32, f32);
pub const ACCENT: Ink = (139.0, 92.0, 246.0);
pub const SENDING: Ink = (103.0, 232.0, 249.0);

/// Several lines over each other, the last one on top. Values run oldest to newest and are drawn
/// against the right edge, scaled so `max` is the top.
pub fn lines(all: &[(&[f32], Ink)], max: f32, w: u32, h: u32) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    let (wf, hf, half) = (w as f32, h as f32, (0.55 + h as f32 / 90.0).min(1.3));
    let px = buf.make_mut_slice();
    px.fill(Rgba8Pixel::default());
    for (values, ink) in all.iter().filter(|a| !a.0.is_empty()) {
        let skip = POINTS.saturating_sub(values.len()) as f32;
        let at = |x: f32| -> Option<f32> {
            let i = x / (wf - 1.0) * (POINTS - 1) as f32 - skip;
            if i < 0.0 {
                return None;
            }
            let a = (i as usize).min(values.len() - 1);
            let b = (a + 1).min(values.len() - 1);
            let v = values[a] + (values[b] - values[a]) * i.fract();
            Some((hf - half - 0.5) - (v / max.max(1e-6)).clamp(0.0, 1.0) * (hf - 2.0 * half - 1.0))
        };
        for x in 0..w {
            let c = x as f32;
            let (Some(a), Some(b)) = (at((c - 0.5).max(0.0)).or_else(|| at(c)), at((c + 0.5).min(wf - 1.0))) else { continue };
            let (top, bottom) = (a.min(b) - half, a.max(b) + half);
            for y in 0..h {
                let (y0, y1) = (y as f32, y as f32 + 1.0);
                let on = (bottom.min(y1) - top.max(y0)).clamp(0.0, 1.0);
                let fill = if y0 >= bottom { 0.14 } else { 0.0 };
                let al = on.max(fill);
                if al > 0.0 {
                    px[(y * w + x) as usize] = mix(px[(y * w + x) as usize], *ink, al);
                }
            }
        }
    }
    Image::from_rgba8_premultiplied(buf)
}

/// Lays `ink` at strength `al` over a pixel. Colors are stored multiplied by their alpha.
fn mix(under: Rgba8Pixel, ink: Ink, al: f32) -> Rgba8Pixel {
    let c = |u: u8, i: f32| (i * al + u as f32 * (1.0 - al)) as u8;
    Rgba8Pixel { r: c(under.r, ink.0), g: c(under.g, ink.1), b: c(under.b, ink.2), a: c(under.a, 255.0) }
}
