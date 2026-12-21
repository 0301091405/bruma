//! Colours by hand: hex codes, and where the colour panel goes.

use crate::geom::Rect;

/// `#rrggbb` or `rrggbb`, in any case, as red, green and blue.
pub fn parse_hex(text: &str) -> Option<[u8; 3]> {
    let digits = text.strip_prefix('#').unwrap_or(text);
    if digits.len() != 6 || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&digits[i..i + 2], 16).ok();
    Some([byte(0)?, byte(2)?, byte(4)?])
}

/// `#RRGGBB`.
pub fn hex(rgb: [u8; 3]) -> String {
    crate::theme::hex([rgb[0], rgb[1], rgb[2], 255])
}

/// Where the parts of the colour panel are.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PanelLayout {
    pub rect: Rect,
    /// The six inks, then the custom one.
    pub swatches: [Rect; 7],
    pub eyedropper: Rect,
    pub hex: Rect,
    pub outline: Rect,
    pub filled: Rect,
}

/// The panel for the strip at `strip`: above it, or below it when there is
/// no room above, always on `monitor`. Two rows: the swatches and the
/// eyedropper; the hex field and the outline / filled switch.
pub fn layout(strip: Rect, monitor: Rect, scale: f32) -> PanelLayout {
    let u = |v: f32| (v * scale).round();
    let (pad, cell, gap, field_h) = (u(10.0), u(22.0), u(6.0), u(26.0));
    let (hex_w, switch_w) = (u(104.0), u(60.0));
    let first = 8.0 * cell + 7.0 * gap;
    let second = hex_w + gap + 2.0 * switch_w;
    let (w, h) = (
        2.0 * pad + first.max(second),
        2.0 * pad + cell + gap + field_h,
    );
    let above = strip.y - u(8.0) - h;
    let y = if above >= monitor.y {
        above
    } else {
        strip.bottom() + u(8.0)
    };
    let x = strip.right() - w;
    let rect = Rect::new(x, y, w, h).clamp_inside(&monitor).round();
    let (x0, y0) = (rect.x + pad, rect.y + pad);
    let at = |i: usize| Rect::new(x0 + i as f32 * (cell + gap), y0, cell, cell);
    let y1 = y0 + cell + gap;
    PanelLayout {
        rect,
        swatches: std::array::from_fn(at),
        eyedropper: at(7),
        hex: Rect::new(x0, y1, hex_w, field_h),
        outline: Rect::new(x0 + hex_w + gap, y1, switch_w, field_h),
        filled: Rect::new(x0 + hex_w + gap + switch_w, y1, switch_w, field_h),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_codes_read_and_write() {
        assert_eq!(parse_hex("#1e1E1e"), Some([0x1e, 0x1e, 0x1e]));
        assert_eq!(parse_hex("FF8800"), Some([0xff, 0x88, 0x00]));
        assert_eq!(parse_hex("#12345"), None);
        assert_eq!(parse_hex("#12345g"), None);
        assert_eq!(hex([0xff, 0x88, 0x00]), "#FF8800");
    }

    #[test]
    fn the_panel_stays_on_the_monitor() {
        let monitor = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        for strip in [
            Rect::new(800.0, 1030.0, 560.0, 44.0),
            Rect::new(800.0, 2.0, 560.0, 44.0),
            Rect::new(1700.0, 500.0, 560.0, 44.0),
        ] {
            for scale in [1.0f32, 2.0] {
                let p = layout(strip, monitor, scale);
                assert!(
                    p.rect.x >= 0.0
                        && p.rect.y >= 0.0
                        && p.rect.right() <= 1920.0
                        && p.rect.bottom() <= 1080.0,
                    "{p:?}"
                );
                for part in p
                    .swatches
                    .iter()
                    .chain([&p.eyedropper, &p.hex, &p.outline, &p.filled])
                {
                    assert!(
                        part.x >= p.rect.x && part.right() <= p.rect.right(),
                        "{part:?} in {p:?}"
                    );
                }
            }
        }
    }
}
