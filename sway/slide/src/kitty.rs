//! Puts back the transparency of kitty windows.
//!
//! sway captures windows over solid black, which loses their alpha. kitty only
//! applies background_opacity to cells in its default background colour, so
//! those pixels have a known colour and their alpha can be worked out again.
use std::path::PathBuf;

pub struct Kitty {
    opacity: f32,
    /// Background as captured (already multiplied by the opacity), r g b.
    back: [i32; 3],
}

impl Kitty {
    /// None if kitty is opaque, or not configured in a way we understand.
    pub fn load() -> Option<Self> {
        let path = PathBuf::from(std::env::var_os("HOME")?).join(".config/kitty/kitty.conf");
        let text = std::fs::read_to_string(path).ok()?;
        let get = |key: &str| {
            text.lines().rev().find_map(|l| {
                let mut w = l.split_whitespace();
                (w.next() == Some(key)).then(|| w.next()).flatten()
            })
        };
        let opacity: f32 = get("background_opacity")?.parse().ok()?;
        let rgb = u32::from_str_radix(get("background").unwrap_or("#000000").strip_prefix('#')?, 16).ok()?;
        let c = |shift: u32| ((rgb >> shift & 0xff) as f32 * opacity).round() as i32;
        (opacity < 1.0).then_some(Kitty { opacity, back: [c(16), c(8), c(0)] })
    }

    pub fn owns(pid: i64) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim() == "kitty")
    }

    /// Fills in the alpha byte. `bgr` tells the byte order: b g r a or r g b a.
    pub fn restore(&self, pixels: &mut [u8], bgr: bool) {
        let mut back = self.back;
        if bgr {
            back.reverse();
        }
        // Fully opaque from this colour distance on; text edges lie in between.
        const REACH: i32 = 48;
        let alpha: [u8; REACH as usize + 1] = std::array::from_fn(|d| {
            let k = d as f32 / REACH as f32;
            ((self.opacity + (1.0 - self.opacity) * k) * 255.0).round() as u8
        });
        for p in pixels.chunks_exact_mut(4) {
            let d = (0..3).map(|i| (p[i] as i32 - back[i]).abs()).max().unwrap();
            p[3] = alpha[d.min(REACH) as usize];
        }
    }
}
