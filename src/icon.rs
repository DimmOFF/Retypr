//! App icon, drawn in code: a squircle with a diagonal gradient and a white "R".
//!  Blue  - auto-switching is on
//!  Gray  - auto-switching is off (or Retypr is disabled for the focused app)
//!  Split - auto-switching is on, but paused for the focused app: blue upper-left half, gray lower-right half
pub const SIZE: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IconKind {
    Blue,
    Gray,
    Split,
}

// diagonal gradient endpoints: top-left -> bottom-right
const BLUE_A: (u8, u8, u8) = (0x5A, 0xA2, 0xFF);
const BLUE_B: (u8, u8, u8) = (0x18, 0x54, 0xD0);
const GRAY_A: (u8, u8, u8) = (0xA8, 0xA8, 0xA8);
const GRAY_B: (u8, u8, u8) = (0x5F, 0x5F, 0x5F);

pub fn rgba(kind: IconKind) -> Vec<u8> {
    const GLYPH: [&str; 7] = ["1111.", "1...1", "1...1", "1111.", "1.1..", "1..1.", "1...1"];
    let mut px = vec![0u8; SIZE * SIZE * 4];
    let mut put = |x: usize, y: usize, c: (u8, u8, u8)| {
        let i = (y * SIZE + x) * 4;
        px[i..i + 4].copy_from_slice(&[c.0, c.1, c.2, 255]);
    };
    // squircle: rounded square, half-size 15.5 px, corner radius 7 px
    for y in 0..SIZE {
        for x in 0..SIZE {
            let ax = (x as f32 + 0.5 - 16.0).abs() - 8.5;
            let ay = (y as f32 + 0.5 - 16.0).abs() - 8.5;
            let qx = ax.max(0.0);
            let qy = ay.max(0.0);
            if qx * qx + qy * qy <= 49.0 {
                let t = ((x + y) as f32 / 62.0).clamp(0.0, 1.0);
                let (a, b) = match kind {
                    IconKind::Blue => (BLUE_A, BLUE_B),
                    IconKind::Gray => (GRAY_A, GRAY_B),
                    // diagonal from the top-right to the bottom-left corner
                    IconKind::Split => {
                        if (x + y) < SIZE { (BLUE_A, BLUE_B) } else { (GRAY_A, GRAY_B) }
                    }
                };
                let c = (
                    (a.0 as f32 + (b.0 as f32 - a.0 as f32) * t) as u8,
                    (a.1 as f32 + (b.1 as f32 - a.1 as f32) * t) as u8,
                    (a.2 as f32 + (b.2 as f32 - a.2 as f32) * t) as u8,
                );
                put(x, y, c);
            }
        }
    }
    for (ry, row) in GLYPH.iter().enumerate() {
        for (rx, ch) in row.chars().enumerate() {
            if ch == '1' {
                for sy in 0..3 {
                    for sx in 0..3 {
                        put(8 + rx * 3 + sx, 5 + ry * 3 + sy, (255, 255, 255));
                    }
                }
            }
        }
    }
    px
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn squircle_gradient_and_glyph() {
        let px = rgba(IconKind::Blue);
        // corners are transparent
        assert_eq!(px[0], 0);
        assert_eq!(px[(SIZE * SIZE - 1) * 4 + 3], 0);
        // (28, 16): inside the squircle, right of the glyph -> blue gradient
        let i = (16 * SIZE + 28) * 4;
        assert_eq!(px[i + 3], 255);
        assert!(px[i] < 100 && px[i + 2] > 150, "expected blue, got {:?}", &px[i..i + 3]);
        // glyph pixel (8, 5) is the top-left of the R -> white
        let j = (5 * SIZE + 8) * 4;
        assert_eq!(&px[j..j + 4], &[255, 255, 255, 255]);
        // gray kind differs, split keeps blue upper-left / gray lower-right
        let g = rgba(IconKind::Gray);
        assert!(g[i] != px[i]);
        let s = rgba(IconKind::Split);
        // (4, 20): x+y < 32 -> blue side of the split
        let m = (20 * SIZE + 4) * 4;
        assert_eq!(&s[m..m + 3], &px[m..m + 3]);
        // (28, 28): x+y >= 32 -> gray side
        let k = (28 * SIZE + 28) * 4;
        assert_eq!(&s[k..k + 3], &g[k..k + 3]);
    }
}
