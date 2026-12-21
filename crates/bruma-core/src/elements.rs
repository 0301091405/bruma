//! The parts of applications Windows reports, held against the picture.
//!
//! An element is offered only when the frozen picture shows it: the
//! application may have changed since (a menu closes when the overlay takes
//! the focus). [`verify`] checks that and puts the element on the edges the
//! picture shows; [`fuse`] joins elements with what the pixels found.

use crate::geom::{Point, Rect};
use crate::image::Image;
use crate::snap::{MIN_SIDE, near, px};

/// What sort of thing an element is, as far as snapping cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElementKind {
    /// Something to press or pick: a button, a link, a tab, a list row.
    Control,
    /// A run of text; not offered on its own.
    Text,
    Image,
    /// A group, a pane, a list, a toolbar: anything holding others.
    Container,
    /// The page of a browser, the body of a document.
    Document,
    Window,
}

/// One element, in the picture's coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Element {
    pub rect: Rect,
    pub kind: ElementKind,
}

/// Two rectangles a few pixels apart are the same thing.
pub fn alike(a: &Rect, b: &Rect) -> bool {
    (a.x - b.x).abs() <= 6.0
        && (a.y - b.y).abs() <= 6.0
        && (a.right() - b.right()).abs() <= 6.0
        && (a.bottom() - b.bottom()).abs() <= 6.0
}

/// How far a side may be moved onto the edge the picture shows.
const PULL: i32 = 4;

/// Where a side of an element really is: the boundary within [`PULL`] of
/// `at` with the most colour changes across it (`across(b)` counts them),
/// nearer winning a tie; `None` when even that one changes along less than
/// half of the side. The border of the picture always counts.
fn side(at: i32, limit: i32, span: i32, across: impl Fn(i32) -> i32) -> Option<i32> {
    if at <= 0 || at >= limit {
        return Some(at.clamp(0, limit));
    }
    let mut best = (0, at);
    for offset in 0..=PULL {
        for b in [at - offset, at + offset] {
            if b >= 1 && b < limit {
                let n = across(b);
                if n > best.0 {
                    best = (n, b);
                }
            }
        }
    }
    (best.0 * 2 >= span).then_some(best.1)
}

/// The element moved onto the edges the picture shows, or `None` when the
/// picture does not show it: fewer than three of its sides have a visible
/// change of colour along at least half of their length.
pub fn verify(image: &Image, rect: Rect) -> Option<Rect> {
    let r = rect.round().intersect(&image.bounds());
    if r.w < MIN_SIDE || r.h < MIN_SIDE {
        return None;
    }
    let (w, h) = (image.width as i32, image.height as i32);
    let (x0, y0) = (r.x as i32, r.y as i32);
    let (x1, y1) = (r.right() as i32, r.bottom() as i32);
    let column = |b: i32| {
        (y0..y1)
            .filter(|&y| !near(px(image, b - 1, y), px(image, b, y)))
            .count() as i32
    };
    let row = |b: i32| {
        (x0..x1)
            .filter(|&x| !near(px(image, x, b - 1), px(image, x, b)))
            .count() as i32
    };
    let sides = [
        side(x0, w, y1 - y0, column),
        side(x1, w, y1 - y0, column),
        side(y0, h, x1 - x0, row),
        side(y1, h, x1 - x0, row),
    ];
    if sides.iter().filter(|s| s.is_some()).count() < 3 {
        return None;
    }
    let l = sides[0].unwrap_or(x0);
    let r = sides[1].unwrap_or(x1);
    let t = sides[2].unwrap_or(y0);
    let b = sides[3].unwrap_or(y1);
    (r - l >= MIN_SIDE as i32 && b - t >= MIN_SIDE as i32)
        .then(|| Rect::new(l as f32, t as f32, (r - l) as f32, (b - t) as f32))
}

fn area(r: &Rect) -> f32 {
    r.w * r.h
}

/// `outer` holds `inner`, give or take a pixel or two.
fn holds(outer: &Rect, inner: &Rect) -> bool {
    const SLACK: f32 = 2.0;
    inner.x >= outer.x - SLACK
        && inner.y >= outer.y - SLACK
        && inner.right() <= outer.right() + SLACK
        && inner.bottom() <= outer.bottom() + SLACK
}

/// Everything a click at `p` could select, smallest first, the window last.
///
/// `elements` are the ones the picture shows (see [`verify`]). When some of
/// them hold `p` and `lead` is set they lead: what the pixels found inside
/// the smallest of them is not offered, and a pixel find joins only between
/// two element steps. Without `lead` (the answer was about another point)
/// elements and pixel finds stand side by side. Without elements, the pixel
/// finds and the panes make the chain.
/// Rectangles a few pixels apart are one step, the element's when one of
/// them is an element.
pub fn fuse(
    p: Point,
    elements: &[Element],
    pixels: &[Rect],
    panes: &[Rect],
    window: Option<Rect>,
    lead: bool,
) -> Vec<Rect> {
    let mut steps: Vec<Rect> = elements
        .iter()
        .filter(|e| e.kind != ElementKind::Text && e.rect.contains(p))
        .map(|e| e.rect)
        .collect();
    steps.sort_by(|a, b| area(a).total_cmp(&area(b)));

    let mut found: Vec<(Rect, bool)> = steps.iter().map(|r| (*r, true)).collect();
    for pixel in pixels.iter().filter(|r| r.contains(p)) {
        let keep = match steps.first() {
            _ if !lead => true,
            None => true,
            Some(base) if area(pixel) < area(base) => false,
            // Between the largest step it holds and the next one.
            Some(_) => steps
                .iter()
                .rposition(|s| holds(pixel, s))
                .is_some_and(|i| steps.get(i + 1).is_none_or(|next| holds(next, pixel))),
        };
        if keep {
            found.push((*pixel, false));
        }
    }
    found.extend(panes.iter().filter(|r| r.contains(p)).map(|r| (*r, false)));
    found.sort_by(|a, b| area(&a.0).total_cmp(&area(&b.0)));

    let mut out: Vec<(Rect, bool)> = Vec::new();
    for (rect, element) in found {
        if window.is_some_and(|w| alike(&rect, &w)) {
            continue;
        }
        match out.iter_mut().find(|(r, _)| alike(r, &rect)) {
            Some(same) => {
                if element && !same.1 {
                    *same = (rect, true);
                }
            }
            None => out.push((rect, element)),
        }
    }
    let mut chain: Vec<Rect> = out.into_iter().map(|(r, _)| r).collect();
    chain.extend(window);
    chain
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element(x: f32, y: f32, w: f32, h: f32, kind: ElementKind) -> Element {
        Element {
            rect: Rect::new(x, y, w, h),
            kind,
        }
    }

    #[test]
    fn a_drawn_box_is_confirmed_and_pulled_onto_its_edges() {
        let mut img = Image::filled(600, 400, [255, 255, 255, 255]);
        img.fill_rect(Rect::new(100.0, 80.0, 200.0, 120.0), [40, 90, 200, 255]);
        let exact = Rect::new(100.0, 80.0, 200.0, 120.0);
        assert_eq!(verify(&img, exact), Some(exact));
        assert_eq!(
            verify(&img, Rect::new(97.0, 77.0, 206.0, 126.0)),
            Some(exact)
        );
    }

    #[test]
    fn what_the_picture_does_not_show_is_refused() {
        let mut img = Image::filled(600, 400, [255, 255, 255, 255]);
        img.fill_rect(Rect::new(100.0, 80.0, 200.0, 120.0), [40, 90, 200, 255]);
        // Nothing there at all.
        assert_eq!(verify(&img, Rect::new(350.0, 220.0, 150.0, 100.0)), None);
        // A margin around the box: its sides lie on flat page.
        assert_eq!(verify(&img, Rect::new(90.0, 70.0, 220.0, 140.0)), None);
    }

    #[test]
    fn a_borderless_button_on_a_tinted_bar_and_the_whole_picture_are_confirmed() {
        let mut img = Image::filled(600, 400, [255, 255, 255, 255]);
        img.fill_rect(Rect::new(0.0, 0.0, 600.0, 48.0), [235, 238, 242, 255]);
        img.fill_rect(Rect::new(20.0, 8.0, 90.0, 32.0), [215, 220, 228, 255]);
        let button = Rect::new(20.0, 8.0, 90.0, 32.0);
        assert_eq!(verify(&img, button), Some(button));
        assert_eq!(verify(&img, img.bounds()), Some(img.bounds()));
    }

    #[test]
    fn elements_lead_and_smaller_pixel_finds_are_dropped() {
        let p = Point::new(115.0, 110.0);
        let elements = [
            element(100.0, 100.0, 80.0, 30.0, ElementKind::Control),
            element(80.0, 80.0, 300.0, 200.0, ElementKind::Container),
            element(0.0, 40.0, 800.0, 560.0, ElementKind::Document),
            element(105.0, 104.0, 60.0, 14.0, ElementKind::Text),
        ];
        let pixels = [
            Rect::new(110.0, 105.0, 16.0, 16.0),
            Rect::new(84.0, 84.0, 294.0, 194.0),
        ];
        let window = Rect::new(0.0, 0.0, 800.0, 600.0);
        assert_eq!(
            fuse(p, &elements, &pixels, &[], Some(window), true),
            vec![
                Rect::new(100.0, 100.0, 80.0, 30.0),
                Rect::new(80.0, 80.0, 300.0, 200.0),
                Rect::new(0.0, 40.0, 800.0, 560.0),
                window,
            ]
        );
    }

    #[test]
    fn a_pixel_find_between_two_element_steps_joins_the_chain() {
        let p = Point::new(115.0, 110.0);
        let elements = [
            element(100.0, 100.0, 80.0, 30.0, ElementKind::Control),
            element(0.0, 40.0, 800.0, 560.0, ElementKind::Document),
            element(500.0, 500.0, 50.0, 50.0, ElementKind::Control), // not under p
        ];
        let pixels = [Rect::new(60.0, 60.0, 400.0, 300.0)];
        let window = Rect::new(0.0, 0.0, 800.0, 600.0);
        assert_eq!(
            fuse(p, &elements, &pixels, &[], Some(window), true),
            vec![
                Rect::new(100.0, 100.0, 80.0, 30.0),
                Rect::new(60.0, 60.0, 400.0, 300.0),
                Rect::new(0.0, 40.0, 800.0, 560.0),
                window,
            ]
        );
    }

    #[test]
    fn without_elements_pixels_panes_and_the_window_make_the_chain() {
        let p = Point::new(110.0, 110.0);
        let pixels = [
            Rect::new(100.0, 100.0, 120.0, 40.0),
            Rect::new(50.0, 50.0, 500.0, 300.0),
        ];
        let panes = [Rect::new(0.0, 40.0, 800.0, 560.0)];
        let window = Rect::new(0.0, 0.0, 800.0, 600.0);
        assert_eq!(
            fuse(p, &[], &pixels, &panes, Some(window), true),
            vec![pixels[0], pixels[1], panes[0], window]
        );
        // An element the size of the window is the window, once.
        let whole = [element(1.0, 0.0, 799.0, 600.0, ElementKind::Window)];
        assert_eq!(fuse(p, &whole, &[], &[], Some(window), true), vec![window]);
    }
}
