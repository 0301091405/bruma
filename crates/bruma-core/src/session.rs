//! One capture, from frozen screen to output.
//!
//! [`Session`] is a pure state machine: feed it [`Input`], apply the
//! [`Effect`]s it returns. It never touches a window or the OS.

use std::rc::Rc;
use std::sync::Arc;

use crate::diff;
use crate::doc::{Annotation, Doc, Shape};
use crate::elements::{self, Element, ElementKind, alike};
use crate::export::flatten_scaled;
use crate::geom::{Point, Rect, constrain_45, constrain_square};
use crate::image::Image;
use crate::links::{Kind, Link};
use crate::redact::{self, Word};
use crate::snap;
use crate::strip::{self, StripItem, StripLayout};
use crate::text::{Face, Fonts};
use crate::theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tool {
    Select,
    Arrow,
    Line,
    Rect,
    Ellipse,
    Pen,
    Marker,
    Text,
    Step,
    Blur,
    Focus,
    Measure,
}

impl Tool {
    pub const ALL: [Tool; 12] = [
        Tool::Select,
        Tool::Arrow,
        Tool::Line,
        Tool::Rect,
        Tool::Ellipse,
        Tool::Pen,
        Tool::Marker,
        Tool::Text,
        Tool::Step,
        Tool::Blur,
        Tool::Focus,
        Tool::Measure,
    ];

    /// The single key that activates this tool.
    pub fn key(self) -> char {
        match self {
            Tool::Select => 'v',
            Tool::Arrow => 'a',
            Tool::Line => 'l',
            Tool::Rect => 'r',
            Tool::Ellipse => 'e',
            Tool::Pen => 'd',
            Tool::Marker => 'h',
            Tool::Text => 't',
            Tool::Step => 'n',
            Tool::Blur => 'b',
            Tool::Focus => 'o',
            Tool::Measure => 'q',
        }
    }

    pub fn from_key(c: char) -> Option<Tool> {
        Tool::ALL.into_iter().find(|t| t.key() == c)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Escape,
    Enter,
    Delete,
    Backspace,
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    /// Before choosing: the next larger area around the pointer (with Shift,
    /// the next smaller).
    Tab,
    /// F1: show or hide the list of keys.
    Help,
    /// A character key, lower-cased, independent of modifiers.
    Char(char),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Input {
    PointerMove(Point),
    PointerDown(Point),
    PointerUp(Point),
    /// Right mouse button; behaves like `Esc`.
    SecondaryDown,
    /// Wheel steps; positive thickens the stroke.
    Wheel(f32),
    Key(Key, Mods),
    /// Characters typed, for the text tool.
    Text(String),
    Mods(Mods),
    /// Words recognised in the image sent with [`Effect::FindWords`], in
    /// screen coordinates.
    Words(Vec<Word>),
    /// The elements the system reports at point `at`, asked for with
    /// [`Effect::FindElements`]: the deepest first, then what holds it.
    Elements {
        at: Point,
        chain: Vec<Element>,
    },
    /// Links and QR codes found in frame `frame` (see [`Session::links`]).
    Links {
        frame: usize,
        links: Vec<Link>,
    },
    /// A double click: edits the text under it, or copies the selection.
    /// Answers with nothing when it means nothing here.
    DoubleClick(Point),
    /// Time has passed, in milliseconds: a GIF being made plays on.
    Tick(u32),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    Redraw,
    Copy(Image),
    Save(Image),
    /// The image and where on the screen it was taken from.
    Pin(Image, Rect),
    CopyText(String),
    /// Recognise the text in this image and copy it.
    ExtractText(Image),
    /// Recognise the words in this image, whose top-left corner is at the
    /// given screen position, and answer with [`Input::Words`].
    FindWords(Image, Point),
    /// Ask the system what element is at this point of the newest frame,
    /// and answer with [`Input::Elements`].
    FindElements(Point),
    /// Make a GIF of this area of the screen: the application fetches the
    /// recording and answers with [`Session::enter_clip`], or with
    /// [`Session::say`] when there is none.
    StartClip(Rect),
    /// Write the GIF: the part of the recording from `from` to `to`
    /// (milliseconds into it) of `area`, with `items` drawn on every frame
    /// (in the area's own coordinates). Copied, or with `save` only saved.
    MakeGif {
        area: Rect,
        from: u64,
        to: u64,
        items: Vec<Annotation>,
        save: bool,
    },
    /// The capture about to be saved has this many numbered steps.
    Guide(u32),
    /// The capture about to be saved, before anything was drawn on it, and
    /// the drawings: what it takes to edit it again.
    Source {
        original: Image,
        items: Vec<Annotation>,
    },
    /// Scroll this area of the screen and capture all of it.
    Scroll(Rect),
    Close,
}

/// The screen at one moment.
#[derive(Clone, Debug)]
pub struct Frame {
    pub image: Arc<Image>,
    /// How long before the capture this was on screen; 0 for "now".
    pub age_ms: u32,
}

impl Frame {
    /// The present moment.
    pub fn now(image: Image) -> Self {
        Self {
            image: Arc::new(image),
            age_ms: 0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// UI scale factor (1.0 = 96 DPI).
    pub scale: f32,
    /// Initial ink, an index into the palette; 6 is the custom ink.
    pub color: u8,
    /// The custom ink.
    pub custom: [u8; 3],
    /// Boxes and ellipses drawn filled.
    pub filled: bool,
    /// Initial stroke width in logical pixels.
    pub stroke: f32,
    /// Whether selections snap to what is on screen.
    pub snap: bool,
    /// Whether captures are set in a frame.
    pub framed: bool,
    /// The region selected last time, for selecting it again.
    pub last: Option<Rect>,
    /// Copy the moment an area is chosen, without stopping to draw.
    pub quick: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            scale: 1.0,
            color: 0,
            custom: theme::PALETTE[5],
            filled: false,
            stroke: 3.0,
            snap: true,
            framed: false,
            last: None,
            quick: false,
        }
    }
}

/// What was asked for before an area was chosen, to happen once it is.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Pending {
    None,
    /// Stay open to draw, with this tool.
    Edit(Option<Tool>),
    /// Make a GIF of it.
    Clip,
}

/// A GIF in the making: the recording of the selection, playing, and the
/// part of it that will be kept.
#[derive(Clone, Debug, PartialEq)]
pub struct ClipView {
    /// How long the recording is, in milliseconds.
    pub length: u64,
    /// The part kept, in milliseconds into the recording.
    pub from: u64,
    pub to: u64,
    /// The moment shown.
    pub at: u64,
    pub playing: bool,
    /// Pictures a second, at most.
    pub rate: u32,
}

/// The shortest GIF that can be cut, in milliseconds.
const SHORTEST_CLIP: u64 = 200;

#[derive(Clone, Copy, Debug, PartialEq)]
enum ClipGrab {
    From,
    To,
    At,
}

/// Where the bar of a GIF in the making is, and its parts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClipBar {
    pub rect: Rect,
    /// The play and pause button.
    pub play: Rect,
    /// The line the recording is laid out along.
    pub track: Rect,
    length: u64,
}

impl ClipBar {
    /// Where on the track a moment is.
    pub fn x_of(&self, t: u64) -> f32 {
        let k = if self.length == 0 {
            0.0
        } else {
            t as f32 / self.length as f32
        };
        self.track.x + self.track.w * k.clamp(0.0, 1.0)
    }

    /// The moment at a place on the track.
    pub fn t_of(&self, x: f32) -> u64 {
        let k = ((x - self.track.x) / self.track.w.max(1.0)).clamp(0.0, 1.0);
        (k * self.length as f32).round() as u64
    }
}

/// What a person set during a capture and would expect to find again.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Prefs {
    pub color: u8,
    pub custom: [u8; 3],
    pub filled: bool,
    pub stroke: f32,
    pub snap: bool,
    pub framed: bool,
    pub last: Option<Rect>,
}

/// What the pointer is over, remembered so it is not worked out on every
/// mouse move.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Hover {
    Unknown,
    /// Background of this colour: nothing to select.
    Miss([u8; 4]),
    /// A flat area of this colour.
    Flat(Rect, [u8; 4]),
    /// A box around busy content.
    Busy(Rect),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Handle {
    N,
    S,
    E,
    W,
    NE,
    NW,
    SE,
    SW,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Drag {
    None,
    /// Rubber-banding a new selection; `active` once the pointer has moved far enough.
    Select {
        anchor: Point,
        active: bool,
    },
    MoveSelection {
        grab: Point,
        orig: Rect,
    },
    Resize {
        handle: Handle,
        grab: Point,
        orig: Rect,
    },
    Draw {
        anchor: Point,
    },
    MoveItem {
        index: usize,
        last: Point,
    },
}

/// Text being typed with the text tool.
#[derive(Clone, Debug, PartialEq)]
pub struct TextEdit {
    pub at: Point,
    pub text: String,
}

enum Output {
    Copy,
    Save,
    Pin,
}

/// A drag shorter than this many pixels is a click.
const CLICK_SLOP: f32 = 4.0;

/// What the button beside a link says.
pub fn link_label(kind: &Kind) -> &'static str {
    match kind {
        Kind::Web => "Copy link",
        Kind::Text => "Copy text",
    }
}

pub struct Session {
    frames: Vec<Frame>,
    frame: usize,
    fonts: Rc<Fonts>,
    windows: Vec<Rect>,
    monitors: Vec<Rect>,
    scale: f32,
    selection: Option<Rect>,
    tool: Tool,
    color: u8,
    /// The custom ink (`color` 6).
    custom: [u8; 3],
    /// Boxes and ellipses drawn filled.
    filled: bool,
    /// The colour panel is open.
    panel_open: bool,
    /// A hex code being typed into the panel.
    hex: Option<String>,
    /// The next press on the picture takes its colour.
    picking: bool,
    stroke: f32,
    doc: Doc,
    drag: Drag,
    draft: Option<Annotation>,
    text: Option<TextEdit>,
    selected: Option<usize>,
    pointer: Point,
    mods: Mods,
    /// A short message for the person, shown until their next action.
    notice: Option<String>,
    /// Links found on the screen, and the frame they were found in.
    links: Vec<Link>,
    links_frame: usize,
    /// A press went to a link's button: its release is the button's too.
    link_pressed: bool,
    /// The link button last drawn, to redraw when it comes or goes.
    link_shown: Option<Rect>,
    snap: bool,
    hover: Hover,
    /// The list of keys is showing.
    help: bool,
    /// The strip item under the pointer, for its tooltip.
    strip_hover: Option<StripItem>,
    framed: bool,
    last: Option<Rect>,
    /// Copy as soon as an area is chosen; off once anything else is asked for.
    quick: bool,
    pending: Pending,
    clip: Option<ClipView>,
    clip_frame: Option<Arc<Image>>,
    clip_grab: Option<ClipGrab>,
    /// Parts of windows that the system knows about (a browser's page, an
    /// editor's text, a panel), each with the window it belongs to.
    panes: Vec<(Rect, Rect)>,
    /// How many steps larger than the smallest area under the pointer the
    /// one offered is, and the smallest area it is counted from.
    level: usize,
    level_base: Option<Rect>,
    /// What the pixels show around the pointer, smallest first, and the
    /// frame they were found in.
    pixels: Vec<Rect>,
    pixels_frame: usize,
    /// Whether the areas enclosing the first pixel find were looked for.
    pixels_enclosed: bool,
    /// The elements of the last answer the newest frame shows, where it
    /// shows them; the deepest one asked about, as reported; and every
    /// element shown so far, for edges to snap to while dragging.
    elements: Vec<Element>,
    deepest: Option<(Rect, Option<Rect>)>,
    known: Vec<Rect>,
    /// Where the system was last asked.
    asked_at: Option<Point>,
    /// Windows the system is not asked about and whose pixels decide: an
    /// open menu, a tooltip, a pinned capture.
    covers: Vec<Rect>,
    /// Windows that answered with nothing (a program that is not asked, or
    /// one that does not answer): not asked again in this capture.
    silent: Vec<Option<Rect>>,
}

impl Session {
    /// `frames` are the screen at successive moments, oldest first; the last
    /// one is "now" and must exist. `windows` are top-level window rectangles,
    /// front-most first; `monitors` are monitor rectangles. Both are in
    /// screen-image coordinates.
    pub fn new(
        mut frames: Vec<Frame>,
        fonts: Rc<Fonts>,
        windows: Vec<Rect>,
        monitors: Vec<Rect>,
        options: Options,
    ) -> Self {
        let newest = frames.last().expect("a session needs at least one frame");
        let (width, height) = (newest.image.width, newest.image.height);
        // A resolution change makes older frames useless.
        frames.retain(|f| f.image.width == width && f.image.height == height);
        let bounds = Rect::new(0.0, 0.0, width as f32, height as f32);
        let clip = |rects: Vec<Rect>| -> Vec<Rect> {
            rects
                .into_iter()
                .map(|r| r.round().intersect(&bounds))
                .filter(|r| !r.is_empty())
                .collect()
        };
        Self {
            windows: clip(windows),
            monitors: clip(monitors),
            frame: frames.len() - 1,
            frames,
            fonts,
            scale: options.scale.max(0.5),
            selection: None,
            tool: Tool::Select,
            color: options.color % (theme::PALETTE.len() as u8 + 1),
            custom: options.custom,
            filled: options.filled,
            panel_open: false,
            hex: None,
            picking: false,
            stroke: options.stroke.clamp(theme::STROKE_MIN, theme::STROKE_MAX),
            doc: Doc::new(),
            drag: Drag::None,
            draft: None,
            text: None,
            selected: None,
            pointer: Point::new(bounds.w / 2.0, bounds.h / 2.0),
            mods: Mods::default(),
            notice: None,
            links: Vec::new(),
            links_frame: 0,
            link_pressed: false,
            link_shown: None,
            snap: options.snap,
            hover: Hover::Unknown,
            help: false,
            strip_hover: None,
            framed: options.framed,
            last: options.last,
            quick: options.quick,
            pending: Pending::None,
            clip: None,
            clip_frame: None,
            clip_grab: None,
            panes: Vec::new(),
            level: 0,
            level_base: None,
            pixels: Vec::new(),
            pixels_frame: usize::MAX,
            pixels_enclosed: false,
            elements: Vec::new(),
            deepest: None,
            known: Vec::new(),
            asked_at: None,
            covers: Vec::new(),
            silent: Vec::new(),
        }
    }

    /// The parts of windows the system knows about, each with its window, in
    /// screen-image coordinates.
    pub fn set_panes(&mut self, panes: Vec<(Rect, Rect)>) {
        let bounds = self.screen().bounds();
        self.panes = panes
            .into_iter()
            .map(|(owner, pane)| {
                (
                    owner.round().intersect(&bounds),
                    pane.round().intersect(&bounds),
                )
            })
            .filter(|(owner, pane)| !owner.is_empty() && pane.w >= 40.0 && pane.h >= 40.0)
            .collect();
    }

    /// Menus, tooltips and other small windows in front, in screen-image
    /// coordinates: over them the pixels decide and nothing is asked.
    pub fn set_covers(&mut self, covers: Vec<Rect>) {
        let bounds = self.screen().bounds();
        self.covers = covers
            .into_iter()
            .map(|r| r.round().intersect(&bounds))
            .filter(|r| !r.is_empty())
            .collect();
    }

    fn in_cover(&self, p: Point) -> bool {
        self.covers.iter().any(|r| r.contains(p))
    }

    /// The top-level window under the pointer, front-most first.
    fn window_under(&self, p: Point) -> Option<Rect> {
        self.windows.iter().copied().find(|w| w.contains(p))
    }

    /// Everything a click could select while nothing is selected yet, from
    /// the smallest to the window: the box under the pointer, the parts of
    /// the window around it, the window.
    fn targets(&self) -> Vec<Rect> {
        if self.selection.is_some() {
            return Vec::new();
        }
        let p = self.pointer;
        let window = self.window_under(p);
        let panes: Vec<Rect> = window
            .map(|w| {
                self.panes
                    .iter()
                    .filter(|(owner, pane)| alike(owner, &w) && pane.contains(p))
                    .map(|(_, pane)| *pane)
                    .collect()
            })
            .unwrap_or_default();
        let pixels: &[Rect] = match self.hover {
            Hover::Flat(..) | Hover::Busy(_) => &self.pixels,
            _ => &[],
        };
        // What the system reports is about "now", not an earlier frame, and
        // about the window it was asked about, not one in front of it or a
        // menu over it.
        let usable = self.frame == self.newest()
            && !self.in_cover(p)
            && self.deepest.is_some_and(|(_, asked_in)| asked_in == window);
        let elements: &[Element] = if usable { &self.elements } else { &[] };
        // The answer leads only where its deepest element is: elsewhere (the
        // next button along, before its own answer) the pixels may be nearer.
        let lead = self.deepest.is_some_and(|(deepest, _)| deepest.contains(p));
        elements::fuse(p, elements, pixels, &panes, window, lead)
    }

    /// The index of the newest frame, "now".
    fn newest(&self) -> usize {
        self.frames.len() - 1
    }

    /// Whether to ask the system what is at `p`: snapping, on the newest
    /// frame, nothing chosen or being dragged, and not still inside the
    /// deepest element of the last answer in the same window. An answer
    /// about as large as its window says little yet (a browser may still be
    /// making its details ready): then it is asked again further on.
    fn wants_elements(&self, p: Point) -> bool {
        if !(self.snapping()
            && !self.in_cover(p)
            && self.clip.is_none()
            && self.frame == self.newest()
            && self.selection.is_none()
            && self.drag == Drag::None)
        {
            return false;
        }
        let window = self.window_under(p);
        if self.silent.contains(&window) {
            return false;
        }
        let Some((deepest, asked_in)) = self.deepest else {
            return true;
        };
        if !deepest.contains(p) || asked_in != window {
            return true;
        }
        let whole = window.unwrap_or_else(|| self.screen().bounds());
        let broad = deepest.w * deepest.h >= 0.9 * whole.w * whole.h;
        broad && self.asked_at.is_none_or(|a| a.distance(p) >= 32.0)
    }

    /// The nearest edge of an element shown so far within `reach` of `at`,
    /// along a side that overlaps `lo..hi`: vertical edges when `vertical`.
    fn known_edge(&self, at: f32, lo: f32, hi: f32, reach: f32, vertical: bool) -> Option<f32> {
        if self.frame != self.newest() {
            return None;
        }
        let (lo, hi) = (lo.min(hi), lo.max(hi));
        self.known
            .iter()
            .flat_map(|r| {
                let (a, b, s0, s1) = if vertical {
                    (r.x, r.right(), r.y, r.bottom())
                } else {
                    (r.y, r.bottom(), r.x, r.right())
                };
                let overlaps = s0 < hi && s1 > lo;
                [a, b].into_iter().filter(move |_| overlaps)
            })
            .filter(|e| (e - at).abs() <= reach)
            .min_by(|a, b| (a - at).abs().total_cmp(&(b - at).abs()))
    }

    #[cfg(test)]
    pub(crate) fn pointer_for_test(&self) -> Point {
        self.pointer
    }

    #[cfg(test)]
    pub(crate) fn pixel_steps_for_test(&self) -> usize {
        self.pixels.len()
    }

    #[cfg(test)]
    pub(crate) fn screen_mut_for_test(&mut self) -> &mut Image {
        let n = self.newest();
        self.hover = Hover::Unknown;
        self.pixels_frame = usize::MAX;
        Arc::make_mut(&mut self.frames[n].image)
    }

    /// Forgets the chosen size when the smallest area under the pointer is
    /// another one.
    fn settle_level(&mut self) {
        let base = self.targets().first().copied();
        if base != self.level_base {
            self.level_base = base;
            self.level = 0;
        }
    }

    // ---- read access for the renderer -------------------------------------

    /// The frame being looked at: "now", or an earlier moment after a rewind.
    pub fn screen(&self) -> &Image {
        &self.frames[self.frame].image
    }
    pub fn frame_index(&self) -> usize {
        self.frame
    }
    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }
    /// How long before the capture the current frame was on screen.
    pub fn frame_age_ms(&self) -> u32 {
        self.frames[self.frame].age_ms
    }
    pub fn fonts(&self) -> &Fonts {
        &self.fonts
    }
    pub fn scale(&self) -> f32 {
        self.scale
    }
    pub fn selection(&self) -> Option<Rect> {
        self.selection
    }
    pub fn tool(&self) -> Tool {
        self.tool
    }
    pub fn color(&self) -> u8 {
        self.color
    }

    /// Whether boxes and ellipses are drawn filled.
    pub fn filled(&self) -> bool {
        self.filled
    }

    /// The custom ink.
    pub fn custom(&self) -> [u8; 3] {
        self.custom
    }

    /// The colour panel, when it is open.
    pub fn panel(&self) -> Option<crate::colours::PanelLayout> {
        if !self.panel_open {
            return None;
        }
        let strip = self.strip()?;
        let monitor = self.monitor_of(strip.rect.center());
        Some(crate::colours::layout(strip.rect, monitor, self.scale))
    }

    /// The hex code being typed, without its `#`.
    pub fn hex_typed(&self) -> Option<&str> {
        self.hex.as_deref()
    }

    /// Whether the next press on the picture takes its colour.
    pub fn picking(&self) -> bool {
        self.picking
    }

    fn close_panel(&mut self) {
        self.panel_open = false;
        self.hex = None;
    }

    /// A press while the panel is open: on one of its parts, that part; on
    /// the ink dot or anywhere else, the panel closes. The press goes no
    /// further either way.
    fn press_panel(&mut self, p: Point) -> bool {
        let Some(panel) = self.panel() else {
            return false;
        };
        if let Some(i) = panel.swatches.iter().position(|r| r.contains(p)) {
            self.color = i as u8;
            self.hex = None;
        } else if panel.eyedropper.contains(p) {
            self.close_panel();
            self.picking = true;
        } else if panel.hex.contains(p) {
            self.hex = Some(String::new());
        } else if panel.outline.contains(p) {
            self.filled = false;
        } else if panel.filled.contains(p) {
            self.filled = true;
        } else if !panel.rect.contains(p) {
            self.close_panel();
        }
        true
    }

    /// The ink drawings are made with: a palette ink, or the custom one.
    pub fn ink(&self) -> [u8; 3] {
        if self.color as usize >= theme::PALETTE.len() {
            self.custom
        } else {
            theme::ink(self.color)
        }
    }

    /// Makes `rgb` the ink: its palette ink when it is one, else the
    /// custom ink.
    fn set_ink(&mut self, rgb: [u8; 3]) {
        match theme::PALETTE.iter().position(|p| *p == rgb) {
            Some(i) => self.color = i as u8,
            None => {
                self.custom = rgb;
                self.color = theme::PALETTE.len() as u8;
            }
        }
    }
    /// Stroke width in logical pixels.
    pub fn stroke(&self) -> f32 {
        self.stroke
    }
    pub fn doc(&self) -> &Doc {
        &self.doc
    }
    pub fn draft(&self) -> Option<&Annotation> {
        self.draft.as_ref()
    }
    pub fn text_edit(&self) -> Option<&TextEdit> {
        self.text.as_ref()
    }
    pub fn selected(&self) -> Option<usize> {
        self.selected
    }
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }
    /// The frame being looked at, to keep.
    pub fn current(&self) -> Arc<Image> {
        self.frames[self.frame].image.clone()
    }
    /// Every frame, oldest first.
    pub fn frames(&self) -> &[Frame] {
        &self.frames
    }
    pub fn windows(&self) -> &[Rect] {
        &self.windows
    }
    pub fn monitors(&self) -> &[Rect] {
        &self.monitors
    }
    /// Whether choosing an area copies it straight away.
    pub fn quick(&self) -> bool {
        self.quick
    }
    /// The GIF in the making, if one is.
    pub fn clip(&self) -> Option<&ClipView> {
        self.clip.as_ref()
    }
    /// The picture of the selection at the moment the GIF shows.
    pub fn clip_frame(&self) -> Option<&Image> {
        self.clip_frame.as_deref()
    }
    /// The bar under a GIF in the making: where to play, pause and trim it.
    pub fn clip_bar(&self) -> Option<ClipBar> {
        let view = self.clip.as_ref()?;
        let sel = self.selection?;
        let monitor = self.monitor_of(sel.center());
        let px = |v: f32| (v * self.scale).round();
        let w = px(540.0).min(monitor.w - px(32.0));
        let h = px(44.0);
        let rect = Rect::new(
            (monitor.x + (monitor.w - w) / 2.0).round(),
            monitor.bottom() - h - px(24.0),
            w,
            h,
        );
        let play = Rect::new(rect.x + px(8.0), rect.y + px(6.0), px(32.0), px(32.0));
        let track = Rect::new(
            play.right() + px(14.0),
            rect.y + px(12.0),
            rect.right() - px(118.0) - (play.right() + px(14.0)),
            px(20.0),
        );
        Some(ClipBar {
            rect,
            play,
            track,
            length: view.length,
        })
    }

    /// The newest frame: the screen as it is now.
    pub fn present(&self) -> Arc<Image> {
        self.frames[self.frames.len() - 1].image.clone()
    }
    pub fn pointer(&self) -> Point {
        self.pointer
    }

    /// True while there is no settled selection: the crosshair and loupe show.
    pub fn selecting(&self) -> bool {
        self.selection.is_none() || matches!(self.drag, Drag::Select { active: true, .. })
    }

    /// What a click would select while nothing is selected yet: the box,
    /// button, picture or circle under the pointer, or failing that the window.
    pub fn hover_target(&self) -> Option<Rect> {
        let targets = self.targets();
        targets
            .get(self.level.min(targets.len().saturating_sub(1)))
            .copied()
    }

    /// A short message for the person, shown until their next action.
    /// Links to underline now: none while another frame than the one they
    /// were found in is shown; with a selection, only those inside it.
    pub fn links(&self) -> Vec<&Link> {
        if self.frame_index() != self.links_frame || self.clip.is_some() {
            return Vec::new();
        }
        self.links
            .iter()
            .filter(|l| {
                let middle = Point::new(l.rect.x + l.rect.w / 2.0, l.rect.y + l.rect.h / 2.0);
                self.selection.is_none_or(|sel| sel.contains(middle))
            })
            .collect()
    }

    /// Where the button for `link` goes: just under it, or above it when
    /// there is no room below, and always on the link's monitor.
    fn link_button_for(&self, link: &Link) -> Rect {
        let scale = self.scale;
        let px = (12.0 * scale).round();
        let (tw, _) = self.fonts.measure(Face::Mono, link_label(&link.kind), px);
        let pad = (12.0 * scale).round();
        let (w, h) = ((tw + 2.0 * pad).round(), (28.0 * scale).round());
        let gap = (6.0 * scale).round();
        let r = link.rect;
        let monitor = self.monitor_of(Point::new(r.x + r.w / 2.0, r.y + r.h / 2.0));
        let x = r.x.min(monitor.right() - w).max(monitor.x);
        let below = r.bottom() + gap;
        let y = if below + h <= monitor.bottom() {
            below
        } else {
            (r.y - gap - h).max(monitor.y)
        };
        Rect::new(x.round(), y.round(), w, h)
    }

    /// The "Copy link" button for the link the pointer is over (or is on
    /// the button of): where the button is, and its link.
    pub fn link_button(&self) -> Option<(Rect, &Link)> {
        let p = self.pointer;
        let slack = 4.0 * self.scale;
        let links = self.links();
        // The link the pointer is on comes first: another link's button may
        // lie over its text.
        let on = links.iter().find(|link| {
            let r = link.rect;
            Rect::new(
                r.x - slack,
                r.y - slack,
                r.w + 2.0 * slack,
                r.h + 2.0 * slack,
            )
            .contains(p)
        });
        if let Some(link) = on {
            return Some((self.link_button_for(link), link));
        }
        // Otherwise only a button already showing keeps going, while the
        // pointer is anywhere between its link and it (the gap, a slanting
        // path to its far end): nothing pops up where no link is.
        let shown = self.link_shown?;
        links.into_iter().find_map(|link| {
            let button = self.link_button_for(link);
            let r = link.rect;
            let x = r.x.min(button.x) - slack;
            let y = r.y.min(button.y) - slack;
            let way = Rect::new(
                x,
                y,
                r.right().max(button.right()) + slack - x,
                r.bottom().max(button.bottom()) + slack - y,
            );
            (button == shown && way.contains(p)).then_some((button, link))
        })
    }

    /// A press on a link's button copies the link; `true` when it did.
    fn press_link_button(&mut self, p: Point, fx: &mut Vec<Effect>) -> bool {
        let copy = self
            .link_button()
            .filter(|(button, _)| button.contains(p))
            .map(|(_, link)| (link.url.clone(), link.kind));
        let Some((url, kind)) = copy else {
            return false;
        };
        fx.push(Effect::CopyText(url));
        self.notice = Some(
            match kind {
                Kind::Web => "Link copied",
                Kind::Text => "Text copied",
            }
            .into(),
        );
        self.link_pressed = true;
        true
    }

    pub fn say(&mut self, text: &str) {
        self.notice = Some(text.to_string());
    }

    /// Chooses `area`, as if it had been dragged, and stays open to draw: a
    /// capture opened again to be edited.
    pub fn select(&mut self, area: Rect) {
        let area = area.round().intersect(&self.screen().bounds());
        if !area.is_empty() {
            self.selection = Some(area);
            self.drag = Drag::None;
            self.quick = false;
            self.pending = Pending::None;
        }
    }

    /// Starts making a GIF of the selection from a recording `length`
    /// milliseconds long with at most `rate` pictures a second.
    pub fn enter_clip(&mut self, length: u64, rate: u32) {
        self.quick = false;
        self.clip = Some(ClipView {
            length,
            from: 0,
            to: length,
            at: 0,
            playing: true,
            rate,
        });
        self.clip_frame = None;
        self.clip_grab = None;
    }

    /// The moment of the recording to show now, while a GIF is being made.
    pub fn clip_time(&self) -> Option<u64> {
        self.clip.as_ref().map(|c| c.at)
    }

    /// The picture of the selection at [`Session::clip_time`].
    pub fn show_clip_frame(&mut self, picture: Arc<Image>) {
        if self.clip.is_some() {
            self.clip_frame = Some(picture);
        }
    }

    /// Says where the pointer is without working out what is under it yet.
    /// Opening must not wait for that; the first real move does it.
    pub fn place_pointer(&mut self, p: Point) {
        self.pointer = p;
    }

    /// Whether selections snap to what is on screen.
    pub fn snap(&self) -> bool {
        self.snap
    }
    /// Whether the list of keys is showing.
    pub fn help(&self) -> bool {
        self.help
    }
    pub fn strip_hover(&self) -> Option<StripItem> {
        self.strip_hover
    }
    pub fn prefs(&self) -> Prefs {
        Prefs {
            color: self.color,
            custom: self.custom,
            filled: self.filled,
            stroke: self.stroke,
            snap: self.snap,
            framed: self.framed,
            last: self.selection.or(self.last),
        }
    }

    /// Whether captures are set in a frame.
    pub fn framed(&self) -> bool {
        self.framed
    }

    /// Starts from a capture made earlier: `selection` is where the picture
    /// lies on the screen image and `items` are its drawings.
    pub fn load(&mut self, selection: Rect, items: Vec<Annotation>) {
        self.selection = Some(selection);
        self.doc = Doc::new();
        self.doc.edit(|v| v.extend(items));
        self.hover = Hover::Unknown;
    }

    /// Works out what the pointer is over, reusing the last answer while the
    /// pointer stays on the same thing.
    fn update_hover(&mut self) {
        if !self.snap || self.selection.is_some() {
            self.hover = Hover::Unknown;
            return;
        }
        let p = self.pointer;
        let colour = self.screen().pixel(p.x as i32, p.y as i32);
        let same = |c: [u8; 4]| (0..3).all(|i| (c[i] as i32 - colour[i] as i32).abs() <= 10);
        let keep = match self.hover {
            Hover::Miss(c) => same(c),
            Hover::Flat(rect, c) => rect.contains(p) && same(c),
            Hover::Busy(_) | Hover::Unknown => false,
        };
        if keep {
            return;
        }
        let window = self.window_under(p);
        self.hover = match snap::flat_region(self.screen(), p, window) {
            Some(rect) => Hover::Flat(rect, colour),
            None => match self.hover {
                // Still inside the same picture: no need to box it again.
                Hover::Busy(rect) if rect.contains(p) => Hover::Busy(rect),
                _ => match snap::busy_box(self.screen(), p) {
                    Some(rect) => Hover::Busy(rect),
                    None => Hover::Miss(colour),
                },
            },
        };
        let first = match self.hover {
            Hover::Flat(rect, _) | Hover::Busy(rect) => Some(rect),
            _ => None,
        };
        if self.pixels.first().copied() != first || self.pixels_frame != self.frame {
            // Only the thing itself: what encloses it is found when `Tab`
            // asks (see `enclose_pixels`), as filling a large window takes
            // far longer than a pointer move may.
            self.pixels = first.into_iter().collect();
            self.pixels_enclosed = false;
            self.pixels_frame = self.frame;
        }
    }

    /// Adds the areas enclosing the pixel find, once, for stepping out.
    fn enclose_pixels(&mut self) {
        if self.pixels_enclosed {
            return;
        }
        self.pixels_enclosed = true;
        if let Some(&first) = self.pixels.first() {
            let window = self.window_under(self.pointer);
            let more = snap::enclosing(self.screen(), first, window);
            self.pixels.extend(more);
        }
    }

    /// Snapping is on, and `Alt` is not held to suspend it.
    fn snapping(&self) -> bool {
        self.snap && !self.mods.alt
    }

    /// The strip layout, when it is visible.
    pub fn strip(&self) -> Option<StripLayout> {
        if self.selecting() {
            return None;
        }
        let sel = self.selection?;
        Some(strip::layout(
            sel,
            self.monitor_of(sel.center()),
            self.scale,
        ))
    }

    /// Font size used by the text tool, in physical pixels.
    pub fn text_size(&self) -> f32 {
        ((self.stroke * 6.0).max(14.0) * self.scale).round()
    }

    /// The monitor under `p`, or the whole screen when `p` is on none.
    pub fn monitor_of(&self, p: Point) -> Rect {
        self.monitors
            .iter()
            .copied()
            .find(|m| m.contains(p))
            .unwrap_or_else(|| self.screen().bounds())
    }

    fn physical_stroke(&self) -> f32 {
        self.stroke * self.scale
    }

    fn hit_tolerance(&self) -> f32 {
        6.0 * self.scale
    }

    // ---- input ------------------------------------------------------------

    pub fn handle(&mut self, input: Input) -> Vec<Effect> {
        let mut fx = Vec::new();
        // A notice lasts until the next deliberate action.
        if matches!(
            input,
            Input::PointerDown(_) | Input::Key(..) | Input::Wheel(_) | Input::SecondaryDown
        ) {
            self.notice = None;
        }
        // While the list of keys is up, the next click or key only closes it.
        if self.help
            && matches!(
                input,
                Input::PointerDown(_) | Input::Key(..) | Input::SecondaryDown
            )
        {
            self.help = false;
            return vec![Effect::Redraw];
        }
        match input {
            Input::Mods(mods) => {
                self.mods = mods;
                if self.drag != Drag::None {
                    self.pointer_move(self.pointer, &mut fx);
                }
            }
            Input::PointerMove(p) => {
                self.pointer_move(p, &mut fx);
                if self.wants_elements(p) {
                    self.asked_at = Some(p);
                    fx.push(Effect::FindElements(p));
                }
                let shown = self.link_button().map(|(button, _)| button);
                if shown != self.link_shown {
                    self.link_shown = shown;
                    fx.push(Effect::Redraw);
                }
            }
            Input::PointerDown(p) => self.pointer_down(p, &mut fx),
            Input::PointerUp(p) => self.pointer_up(p, &mut fx),
            Input::SecondaryDown => {
                if self.panel_open || self.hex.is_some() || self.picking {
                    self.close_panel();
                    self.picking = false;
                    fx.push(Effect::Redraw);
                } else {
                    self.escape(&mut fx);
                }
            }
            Input::Wheel(steps) => {
                if steps != 0.0 {
                    if self.selecting() && self.drag == Drag::None {
                        // Before anything is selected the wheel moves through
                        // time: up is earlier.
                        self.rewind(if steps > 0.0 { -1 } else { 1 });
                    } else {
                        self.set_stroke(self.stroke + steps.signum());
                    }
                    fx.push(Effect::Redraw);
                }
            }
            Input::Key(key, mods) => {
                self.mods = mods;
                self.key(key, mods, &mut fx);
            }
            Input::DoubleClick(p) => {
                if self.text.is_some() || self.panel_open || self.picking {
                    return fx;
                }
                let hit = self.doc.hit(p, self.hit_tolerance());
                let text = hit.and_then(|i| match &self.doc.items()[i].shape {
                    Shape::Text { at, text, .. } => {
                        Some((i, *at, text.clone(), self.doc.items()[i].color))
                    }
                    _ => None,
                });
                if let Some((index, at, text, color)) = text {
                    // Take the text back out of the picture and into the editor.
                    self.doc.edit(|v| {
                        v.remove(index);
                    });
                    self.selected = None;
                    self.drag = Drag::None;
                    self.tool = Tool::Text;
                    self.set_ink(color);
                    self.text = Some(TextEdit { at, text });
                    fx.push(Effect::Redraw);
                } else if self.tool == Tool::Select
                    && !self.selecting()
                    && self.selection.is_some_and(|s| s.contains(p))
                    && !self.strip().is_some_and(|l| l.rect.contains(p))
                {
                    self.drag = Drag::None;
                    self.finish(Output::Copy, &mut fx);
                }
            }
            Input::Elements { at, chain } => {
                if self.frame == self.newest() {
                    let before = self.hover_target();
                    let asked_in = self.window_under(at);
                    if chain.is_empty() && !self.silent.contains(&asked_in) {
                        self.silent.push(asked_in);
                    }
                    self.deepest = chain.first().map(|e| (e.rect, asked_in));
                    let screen = self.frames[self.newest()].image.clone();
                    self.elements = chain
                        .iter()
                        .filter_map(|e| {
                            elements::verify(&screen, e.rect)
                                .map(|rect| Element { rect, kind: e.kind })
                        })
                        .collect();
                    for e in &self.elements {
                        let new = e.kind != ElementKind::Text
                            && !self.known.iter().any(|k| alike(k, &e.rect));
                        if new && self.known.len() < 512 {
                            self.known.push(e.rect);
                        }
                    }
                    self.settle_level();
                    if self.hover_target() != before {
                        fx.push(Effect::Redraw);
                    }
                }
            }
            Input::Links { frame, links } => {
                if frame == self.frame_index() {
                    self.links = links;
                    self.links_frame = frame;
                    fx.push(Effect::Redraw);
                }
            }
            Input::Words(words) => {
                let found = redact::sensitive(&words);
                if found.is_empty() {
                    self.notice = Some("nothing to mask".into());
                } else {
                    let pad = 2.0 * self.scale;
                    let count = found.len();
                    let masks: Vec<Annotation> = found
                        .into_iter()
                        .map(|rect| {
                            self.annotation(Shape::Blur {
                                rect: rect.inflate(pad),
                            })
                        })
                        .collect();
                    self.doc.edit(|v| v.extend(masks));
                    self.notice = Some(format!("{count} masked"));
                }
                fx.push(Effect::Redraw);
            }
            Input::Text(typed) => {
                if let Some(code) = &mut self.hex {
                    for c in typed.chars().filter(char::is_ascii_hexdigit) {
                        if code.len() < 6 {
                            code.push(c.to_ascii_lowercase());
                        }
                    }
                    fx.push(Effect::Redraw);
                } else if typed.contains('#') && self.text.is_none() && self.selection.is_some() {
                    self.panel_open = true;
                    self.hex = Some(String::new());
                    fx.push(Effect::Redraw);
                } else if let Some(edit) = &mut self.text {
                    edit.text.extend(typed.chars().filter(|c| !c.is_control()));
                    fx.push(Effect::Redraw);
                }
            }
            Input::Tick(ms) => {
                if let Some(view) = &mut self.clip {
                    if view.playing && self.clip_grab.is_none() {
                        let span = view.to.saturating_sub(view.from).max(1);
                        view.at =
                            view.from + (view.at.saturating_sub(view.from) + ms as u64) % span;
                        fx.push(Effect::Redraw);
                    }
                }
            }
        }
        fx
    }

    /// An area has just been chosen: copy it, or do what was asked before.
    fn chosen(&mut self, fx: &mut Vec<Effect>) {
        let Some(sel) = self.selection.filter(|s| !s.is_empty()) else {
            return;
        };
        match std::mem::replace(&mut self.pending, Pending::None) {
            Pending::Clip => {
                self.quick = false;
                self.notice = None;
                fx.push(Effect::StartClip(
                    sel.round().intersect(&self.screen().bounds()),
                ));
            }
            Pending::Edit(tool) => {
                self.quick = false;
                self.notice = None;
                if let Some(tool) = tool {
                    self.set_tool(tool);
                }
            }
            Pending::None if self.quick && !self.mods.shift => self.finish(Output::Copy, fx),
            Pending::None => self.quick = false,
        }
    }

    /// A press on the bar of a GIF in the making. `true` if it was on it.
    fn clip_press(&mut self, p: Point) -> bool {
        let (Some(bar), Some(view)) = (self.clip_bar(), self.clip.as_mut()) else {
            return false;
        };
        if !bar.rect.contains(p) {
            return false;
        }
        if bar.play.inflate(4.0 * self.scale).contains(p) {
            view.playing = !view.playing;
            return true;
        }
        let near = 10.0 * self.scale;
        let (from_x, to_x) = (bar.x_of(view.from), bar.x_of(view.to));
        self.clip_grab = Some(if (p.x - to_x).abs() <= near {
            ClipGrab::To
        } else if (p.x - from_x).abs() <= near {
            ClipGrab::From
        } else {
            ClipGrab::At
        });
        self.clip_drag(p);
        true
    }

    /// Moves what is held on the bar to the pointer.
    fn clip_drag(&mut self, p: Point) {
        let (Some(bar), Some(grab)) = (self.clip_bar(), self.clip_grab) else {
            return;
        };
        let Some(view) = self.clip.as_mut() else {
            return;
        };
        let t = bar.t_of(p.x);
        let shortest = SHORTEST_CLIP.min(view.length);
        match grab {
            ClipGrab::From => {
                view.from = t.min(view.to.saturating_sub(shortest));
                view.at = view.from;
            }
            ClipGrab::To => {
                view.to = t.max(view.from + shortest).min(view.length);
                view.at = view.to;
            }
            ClipGrab::At => {
                view.at = t.clamp(view.from, view.to);
                view.playing = false;
            }
        }
    }

    /// The GIF as it stands, written.
    fn make_gif(&mut self, save: bool, fx: &mut Vec<Effect>) {
        self.commit_text();
        let (Some(view), Some(sel)) = (self.clip.as_ref(), self.selection) else {
            return;
        };
        let area = sel.round().intersect(&self.screen().bounds());
        if area.is_empty() {
            return;
        }
        let items = self
            .doc
            .items()
            .iter()
            .cloned()
            .map(|mut item| {
                item.translate(-area.x, -area.y);
                item
            })
            .collect();
        fx.push(Effect::MakeGif {
            area,
            from: view.from,
            to: view.to,
            items,
            save,
        });
        fx.push(Effect::Close);
    }

    fn pointer_down(&mut self, p: Point, fx: &mut Vec<Effect>) {
        self.pointer = p;
        fx.push(Effect::Redraw);
        self.commit_text();
        if self.clip_press(p) {
            return;
        }
        if self.picking {
            // The colour under the press, in the frame shown.
            self.picking = false;
            let c = self.screen().pixel(p.x as i32, p.y as i32);
            self.custom = [c[0], c[1], c[2]];
            self.color = theme::PALETTE.len() as u8;
            return;
        }
        if self.press_panel(p) {
            return;
        }
        let Some(sel) = self.selection else {
            // The button beside a link copies it; the press goes no further.
            if self.press_link_button(p, fx) {
                return;
            }
            self.drag = Drag::Select {
                anchor: p,
                active: false,
            };
            return;
        };
        if let Some(layout) = self.strip() {
            if let Some(item) = layout.hit(p) {
                self.strip_click(item, fx);
                return;
            }
            if layout.rect.contains(p) {
                return;
            }
        }
        // After the tool strip: a button that falls on it never hides a tool.
        if self.press_link_button(p, fx) {
            return;
        }
        match self.tool {
            // While a GIF is being made the area stays where it is: only the
            // drawings move.
            Tool::Select if self.clip.is_some() => {
                if let Some(index) = self.doc.hit(p, self.hit_tolerance()) {
                    self.selected = Some(index);
                    self.doc.begin_gesture();
                    self.drag = Drag::MoveItem { index, last: p };
                } else {
                    self.selected = None;
                }
            }
            Tool::Select => {
                if let Some(handle) = self.handle_at(p, sel) {
                    self.selected = None;
                    self.drag = Drag::Resize {
                        handle,
                        grab: p,
                        orig: sel,
                    };
                } else if let Some(index) = self.doc.hit(p, self.hit_tolerance()) {
                    self.selected = Some(index);
                    self.doc.begin_gesture();
                    self.drag = Drag::MoveItem { index, last: p };
                } else if sel.contains(p) {
                    self.selected = None;
                    self.drag = Drag::MoveSelection { grab: p, orig: sel };
                } else {
                    self.selected = None;
                    self.drag = Drag::Select {
                        anchor: p,
                        active: false,
                    };
                }
            }
            Tool::Text => {
                self.text = Some(TextEdit {
                    at: p,
                    text: String::new(),
                });
            }
            Tool::Step => {
                let n = self.doc.next_step();
                let item = self.annotation(Shape::Step { at: p, n });
                self.doc.edit(|v| v.push(item));
            }
            tool => {
                let shape = match tool {
                    Tool::Arrow => Shape::Arrow { from: p, to: p },
                    Tool::Line => Shape::Line { from: p, to: p },
                    Tool::Rect => Shape::Rect {
                        rect: Rect::from_points(p, p),
                        filled: self.filled,
                    },
                    Tool::Ellipse => Shape::Ellipse {
                        rect: Rect::from_points(p, p),
                        filled: self.filled,
                    },
                    Tool::Blur => Shape::Blur {
                        rect: Rect::from_points(p, p),
                    },
                    Tool::Focus => Shape::Focus {
                        rect: Rect::from_points(p, p),
                    },
                    Tool::Measure => Shape::Measure { from: p, to: p },
                    Tool::Pen => Shape::Pen { points: vec![p] },
                    _ => Shape::Marker { points: vec![p] },
                };
                self.draft = Some(self.annotation(shape));
                self.drag = Drag::Draw { anchor: p };
            }
        }
    }

    fn pointer_move(&mut self, p: Point, fx: &mut Vec<Effect>) {
        self.pointer = p;
        if self.clip_grab.is_some() {
            self.clip_drag(p);
            fx.push(Effect::Redraw);
            return;
        }
        let bounds = self.screen().bounds();
        match self.drag {
            Drag::None => {
                if self.selecting() {
                    self.update_hover();
                    self.settle_level();
                    fx.push(Effect::Redraw);
                } else {
                    // Over the strip: remember which item, for its tooltip.
                    let over = self.strip().and_then(|layout| layout.hit(p));
                    if over != self.strip_hover {
                        self.strip_hover = over;
                        fx.push(Effect::Redraw);
                    }
                }
                return;
            }
            Drag::Select { anchor, active } => {
                if !active {
                    self.update_hover();
                }
                if active || anchor.distance(p) >= CLICK_SLOP {
                    self.drag = Drag::Select {
                        anchor,
                        active: true,
                    };
                    let (mut from, mut to) = (anchor, p);
                    if self.snapping() {
                        // Both corners look for a real edge nearby.
                        let (screen, reach) = (self.screen(), 8.0 * self.scale);
                        // Edges of elements shown so far come first.
                        to.x = self
                            .known_edge(p.x, anchor.y, p.y, reach, true)
                            .unwrap_or_else(|| snap::snap_x(screen, p.x, anchor.y, p.y, reach));
                        to.y = self
                            .known_edge(p.y, anchor.x, to.x, reach, false)
                            .unwrap_or_else(|| snap::snap_y(screen, p.y, anchor.x, to.x, reach));
                        from.x = self
                            .known_edge(anchor.x, anchor.y, to.y, reach, true)
                            .unwrap_or_else(|| {
                                snap::snap_x(screen, anchor.x, anchor.y, to.y, reach)
                            });
                        from.y = self
                            .known_edge(anchor.y, from.x, to.x, reach, false)
                            .unwrap_or_else(|| snap::snap_y(screen, anchor.y, from.x, to.x, reach));
                    }
                    let rect = Rect::from_points(from, to).round().intersect(&bounds);
                    self.selection = Some(rect);
                }
            }
            Drag::MoveSelection { grab, orig } => {
                let moved = orig.translate(p.x - grab.x, p.y - grab.y).round();
                self.selection = Some(moved.clamp_inside(&bounds));
            }
            Drag::Resize { handle, grab, orig } => {
                let (dx, dy) = (p.x - grab.x, p.y - grab.y);
                let (mut l, mut t, mut r, mut b) = (orig.x, orig.y, orig.right(), orig.bottom());
                if matches!(handle, Handle::W | Handle::NW | Handle::SW) {
                    l += dx;
                }
                if matches!(handle, Handle::E | Handle::NE | Handle::SE) {
                    r += dx;
                }
                if matches!(handle, Handle::N | Handle::NW | Handle::NE) {
                    t += dy;
                }
                if matches!(handle, Handle::S | Handle::SW | Handle::SE) {
                    b += dy;
                }
                if self.snapping() {
                    // The edges being dragged look for a real edge nearby.
                    let (screen, reach) = (self.screen(), 8.0 * self.scale);
                    if matches!(handle, Handle::W | Handle::NW | Handle::SW) {
                        l = self
                            .known_edge(l, t, b, reach, true)
                            .unwrap_or_else(|| snap::snap_x(screen, l, t, b, reach));
                    }
                    if matches!(handle, Handle::E | Handle::NE | Handle::SE) {
                        r = self
                            .known_edge(r, t, b, reach, true)
                            .unwrap_or_else(|| snap::snap_x(screen, r, t, b, reach));
                    }
                    if matches!(handle, Handle::N | Handle::NW | Handle::NE) {
                        t = self
                            .known_edge(t, l, r, reach, false)
                            .unwrap_or_else(|| snap::snap_y(screen, t, l, r, reach));
                    }
                    if matches!(handle, Handle::S | Handle::SW | Handle::SE) {
                        b = self
                            .known_edge(b, l, r, reach, false)
                            .unwrap_or_else(|| snap::snap_y(screen, b, l, r, reach));
                    }
                }
                let rect = Rect::from_points(Point::new(l, t), Point::new(r, b))
                    .round()
                    .intersect(&bounds);
                if rect.w >= 1.0 && rect.h >= 1.0 {
                    self.selection = Some(rect);
                }
            }
            Drag::Draw { anchor } => {
                let shift = self.mods.shift;
                if let Some(draft) = &mut self.draft {
                    match &mut draft.shape {
                        Shape::Arrow { to, .. }
                        | Shape::Line { to, .. }
                        | Shape::Measure { to, .. } => {
                            *to = if shift { constrain_45(anchor, p) } else { p };
                        }
                        Shape::Rect { rect, .. }
                        | Shape::Ellipse { rect, .. }
                        | Shape::Blur { rect }
                        | Shape::Focus { rect } => {
                            let corner = if shift {
                                constrain_square(anchor, p)
                            } else {
                                p
                            };
                            *rect = Rect::from_points(anchor, corner);
                        }
                        Shape::Pen { points } | Shape::Marker { points } => {
                            if points.last().is_none_or(|last| last.distance(p) >= 1.5) {
                                points.push(p);
                            }
                        }
                        Shape::Text { .. } | Shape::Step { .. } => {}
                    }
                }
            }
            Drag::MoveItem { index, last } => {
                if let Some(item) = self.doc.items_mut().get_mut(index) {
                    item.translate(p.x - last.x, p.y - last.y);
                }
                self.drag = Drag::MoveItem { index, last: p };
            }
        }
        fx.push(Effect::Redraw);
    }

    fn pointer_up(&mut self, p: Point, fx: &mut Vec<Effect>) {
        if std::mem::take(&mut self.link_pressed) {
            return;
        }
        if let Some(grab) = self.clip_grab.take() {
            if let Some(view) = &mut self.clip {
                if grab != ClipGrab::At {
                    // Trimmed: play the part that is left from its start.
                    view.at = view.from;
                    view.playing = true;
                }
            }
            fx.push(Effect::Redraw);
            return;
        }
        if self.drag == Drag::None {
            return;
        }
        self.pointer_move(p, fx);
        match std::mem::replace(&mut self.drag, Drag::None) {
            Drag::Select { active: false, .. } => {
                if self.selection.is_none() {
                    self.selection = self.hover_target();
                    self.chosen(fx);
                }
            }
            Drag::Select { active: true, .. } => {
                if self.selection.is_some_and(|s| s.w < 1.0 || s.h < 1.0) {
                    self.selection = None;
                } else {
                    self.chosen(fx);
                }
            }
            Drag::Draw { anchor } => {
                if let Some(draft) = self.draft.take() {
                    let keep = match &draft.shape {
                        Shape::Pen { points } | Shape::Marker { points } => points.len() >= 2,
                        _ => anchor.distance(p) >= CLICK_SLOP,
                    };
                    if keep {
                        self.doc.edit(|v| v.push(draft));
                    }
                }
            }
            Drag::MoveItem { .. } => self.doc.end_gesture(),
            Drag::MoveSelection { .. } | Drag::Resize { .. } | Drag::None => {}
        }
        if !fx.contains(&Effect::Redraw) {
            fx.push(Effect::Redraw);
        }
    }

    fn key(&mut self, key: Key, mods: Mods, fx: &mut Vec<Effect>) {
        if let Some(typed) = &mut self.hex {
            match key {
                Key::Escape => self.close_panel(),
                Key::Enter => {
                    if let Some(rgb) = crate::colours::parse_hex(typed) {
                        self.custom = rgb;
                        self.color = theme::PALETTE.len() as u8;
                        self.close_panel();
                    }
                }
                Key::Backspace => {
                    typed.pop();
                }
                // Letters and digits are the code, not tools.
                _ => {}
            }
            fx.push(Effect::Redraw);
            return;
        }
        if key == Key::Escape && (self.panel_open || self.picking) {
            self.close_panel();
            self.picking = false;
            fx.push(Effect::Redraw);
            return;
        }
        if self.text.is_some() {
            match key {
                Key::Escape => self.commit_text(),
                Key::Enter if mods.shift => {
                    if let Some(edit) = &mut self.text {
                        edit.text.push('\n');
                    }
                }
                Key::Enter => self.commit_text(),
                Key::Backspace => {
                    if let Some(edit) = &mut self.text {
                        edit.text.pop();
                    }
                }
                _ => return,
            }
            fx.push(Effect::Redraw);
            return;
        }

        // A GIF in the making: the area stays, and space plays or pauses.
        if self.clip.is_some() {
            match key {
                Key::Char(' ') => {
                    if let Some(view) = &mut self.clip {
                        view.playing = !view.playing;
                    }
                    fx.push(Effect::Redraw);
                    return;
                }
                Key::Char(
                    'f' | 's' | 'z' | 'w' | 'k' | 'j' | 'p' | 'y' | 'x' | 'm' | 'u' | ',' | '.',
                ) if !mods.ctrl => {
                    return;
                }
                Key::Left | Key::Right | Key::Up | Key::Down if self.selected.is_none() => return,
                Key::PageUp | Key::PageDown => return,
                _ => {}
            }
        }
        match key {
            Key::Tab if self.selecting() && self.drag == Drag::None => {
                self.settle_level();
                self.enclose_pixels();
                let count = self.targets().len();
                self.level = if mods.shift {
                    self.level.saturating_sub(1)
                } else {
                    (self.level + 1).min(count.saturating_sub(1))
                };
            }
            Key::Tab => return,
            Key::Escape => return self.escape(fx),
            Key::Enter => return self.finish(Output::Copy, fx),
            Key::Delete | Key::Backspace => {
                if let Some(index) = self.selected.take() {
                    self.doc.edit(|v| {
                        if index < v.len() {
                            v.remove(index);
                        }
                    });
                }
            }
            Key::Help => self.help = true,
            Key::PageUp => {
                self.rewind(-1);
            }
            Key::PageDown => {
                self.rewind(1);
            }
            Key::Left => self.nudge(-1.0, 0.0, mods),
            Key::Right => self.nudge(1.0, 0.0, mods),
            Key::Up => self.nudge(0.0, -1.0, mods),
            Key::Down => self.nudge(0.0, 1.0, mods),
            Key::Char(c) if mods.ctrl => match c {
                'c' => return self.finish(Output::Copy, fx),
                's' => return self.finish(Output::Save, fx),
                'z' if mods.shift => self.redo(),
                'z' => self.undo(),
                'y' => self.redo(),
                _ => return,
            },
            Key::Char(c) => match c {
                'p' => return self.finish(Output::Pin, fx),
                'f' => {
                    let fresh = self.selection.is_none();
                    self.selection = Some(self.monitor_of(self.pointer));
                    self.drag = Drag::None;
                    if fresh {
                        self.chosen(fx);
                        if fx.contains(&Effect::Close) {
                            return;
                        }
                    }
                }
                's' => {
                    if let Some(sel) = self.selection {
                        self.selection = Some(self.screen().tighten(sel));
                    }
                }
                'c' if self.selection.is_none() => {
                    let px = self
                        .screen()
                        .pixel(self.pointer.x as i32, self.pointer.y as i32);
                    // Hex by default; Shift gives rgb(), Alt gives hsl().
                    let code = match (mods.shift, mods.alt) {
                        (true, _) => theme::rgb(px),
                        (_, true) => theme::hsl(px),
                        _ => theme::hex(px),
                    };
                    fx.push(Effect::CopyText(code));
                    fx.push(Effect::Close);
                    return;
                }
                // With a modifier the digit is another character (`#` is
                // Shift+3, or AltGr+3).
                '1'..='7' if mods.shift || mods.ctrl || mods.alt => return,
                'i' => {
                    self.close_panel();
                    self.picking = true;
                }
                '1'..='7' => {
                    self.color = c as u8 - b'1';
                    let ink = self.ink();
                    if let Some(i) = self.selected {
                        self.doc.edit(|v| {
                            if let Some(item) = v.get_mut(i) {
                                item.color = ink;
                            }
                        });
                    }
                }
                ',' => {
                    self.rewind(-1);
                }
                '.' => {
                    self.rewind(1);
                }
                'w' => {
                    let fresh = self.selection.is_none();
                    if !self.select_change() {
                        self.notice = Some("nothing changed".into());
                    } else if fresh {
                        self.chosen(fx);
                        if fx.contains(&Effect::Close) {
                            return;
                        }
                    }
                }
                'x' => {
                    self.copy_text(fx);
                    return;
                }
                'm' => {
                    let Some(area) = self.selected_screen() else {
                        return;
                    };
                    let image = self.censored(self.screen(), area);
                    {
                        self.notice = Some("reading".into());
                        fx.push(Effect::Redraw);
                        fx.push(Effect::FindWords(image, Point::new(area.x, area.y)));
                    }
                    return;
                }
                '?' => self.help = true,
                'u' => {
                    self.framed = !self.framed;
                    self.notice = Some(if self.framed { "frame on" } else { "frame off" }.into());
                }
                'z' if self.selection.is_none() => {
                    let bounds = self.screen().bounds();
                    match self
                        .last
                        .map(|r| r.intersect(&bounds))
                        .filter(|r| !r.is_empty())
                    {
                        Some(rect) => {
                            self.selection = Some(rect);
                            self.drag = Drag::None;
                            self.chosen(fx);
                            if fx.contains(&Effect::Close) {
                                return;
                            }
                        }
                        None => self.notice = Some("no earlier region".into()),
                    }
                }
                'k' => match self.selection.filter(|s| !s.is_empty()) {
                    Some(sel) => {
                        self.commit_text();
                        fx.push(Effect::StartClip(
                            sel.round().intersect(&self.screen().bounds()),
                        ));
                    }
                    None => {
                        self.pending = Pending::Clip;
                        self.notice = Some("Choose the area for the GIF".into());
                    }
                },
                'j' => return self.before_after(fx),
                'y' => {
                    let Some(sel) = self.selection.filter(|s| !s.is_empty()) else {
                        return;
                    };
                    fx.push(Effect::Scroll(sel));
                    fx.push(Effect::Close);
                    return;
                }
                'g' => {
                    self.snap = !self.snap;
                    self.update_hover();
                    self.notice = Some(if self.snap { "snap on" } else { "snap off" }.into());
                }
                '[' => self.set_stroke(self.stroke - 1.0),
                ']' => self.set_stroke(self.stroke + 1.0),
                _ => match Tool::from_key(c) {
                    // The box or ellipse again: outline or filled.
                    Some(tool @ (Tool::Rect | Tool::Ellipse))
                        if self.selection.is_some() && tool == self.tool =>
                    {
                        self.filled = !self.filled;
                        self.notice = Some(if self.filled { "filled" } else { "outline" }.into());
                    }
                    Some(tool) if self.selection.is_some() => self.set_tool(tool),
                    // A tool picked before choosing an area: stay open to
                    // draw once it is chosen.
                    Some(tool) if self.quick => {
                        self.pending = Pending::Edit(Some(tool));
                        self.notice = Some("Choose the area to draw on".to_string());
                    }
                    _ => return,
                },
            },
        }
        fx.push(Effect::Redraw);
    }

    /// One step back: finish text, cancel a drag, drop the item selection,
    /// return to the select tool, and finally close.
    fn escape(&mut self, fx: &mut Vec<Effect>) {
        if self.text.is_some() {
            self.commit_text();
        } else if self.drag != Drag::None {
            if matches!(self.drag, Drag::MoveItem { .. }) {
                self.doc.end_gesture();
            }
            if matches!(self.drag, Drag::Select { active: true, .. }) {
                self.selection = None;
            }
            self.drag = Drag::None;
            self.draft = None;
        } else if self.selected.is_some() {
            self.selected = None;
        } else if self.tool != Tool::Select {
            self.tool = Tool::Select;
        } else if self.clip.is_some() {
            self.clip = None;
            self.clip_frame = None;
            self.clip_grab = None;
        } else if self.pending != Pending::None {
            self.pending = Pending::None;
            self.notice = None;
        } else {
            fx.push(Effect::Close);
            return;
        }
        fx.push(Effect::Redraw);
    }

    fn finish(&mut self, output: Output, fx: &mut Vec<Effect>) {
        if self.clip.is_some() {
            match output {
                Output::Copy => self.make_gif(false, fx),
                Output::Save => self.make_gif(true, fx),
                Output::Pin => {}
            }
            return;
        }
        self.commit_text();
        let Some(sel) = self.selection.filter(|s| !s.is_empty()) else {
            return;
        };
        let image = flatten_scaled(
            self.screen(),
            self.doc.items(),
            sel,
            &self.fonts,
            self.scale,
        );
        if image.width == 0 || image.height == 0 {
            return;
        }
        if matches!(output, Output::Save) {
            // A saved file can be opened and edited again, and a capture
            // with numbered steps gets a guide to go with it.
            let area = sel.round().intersect(&self.screen().bounds());
            let items: Vec<Annotation> = self
                .doc
                .items()
                .iter()
                .cloned()
                .map(|mut item| {
                    item.translate(-area.x, -area.y);
                    item
                })
                .collect();
            // What a blur or a filled shape hides is gone from the kept
            // original too; those drawings stay in it, not in the list.
            let (original, items) = crate::export::burn_censors(
                &self.screen().crop(area),
                &items,
                &self.fonts,
                self.scale,
            );
            fx.push(Effect::Source { original, items });
            let steps = self
                .doc
                .items()
                .iter()
                .filter(|a| matches!(a.shape, Shape::Step { .. }))
                .count();
            if steps >= 2 {
                fx.push(Effect::Guide(steps as u32));
            }
        }
        let image = if self.framed {
            crate::export::frame(&image, self.scale)
        } else {
            image
        };
        fx.push(match output {
            Output::Copy => Effect::Copy(image),
            Output::Save => Effect::Save(image),
            Output::Pin => Effect::Pin(image, sel),
        });
        fx.push(Effect::Close);
    }

    fn strip_click(&mut self, item: StripItem, fx: &mut Vec<Effect>) {
        match item {
            StripItem::Tool(tool) => self.set_tool(tool),
            StripItem::Color => self.panel_open = !self.panel_open,
            StripItem::Undo => self.undo(),
            StripItem::Redo => self.redo(),
            StripItem::Copy => self.finish(Output::Copy, fx),
            StripItem::CopyText => self.copy_text(fx),
            StripItem::Save => self.finish(Output::Save, fx),
            StripItem::Pin => self.finish(Output::Pin, fx),
        }
    }

    /// The selection on the screen, in whole pixels, when there is one.
    fn selected_screen(&self) -> Option<Rect> {
        let bounds = self.screen().bounds();
        self.selection
            .map(|s| s.round().intersect(&bounds))
            .filter(|s| !s.is_empty())
    }

    /// Reads the text in the selection onto the clipboard, and closes.
    fn copy_text(&mut self, fx: &mut Vec<Effect>) {
        if let Some(area) = self.selected_screen() {
            fx.push(Effect::ExtractText(self.censored(self.screen(), area)));
            fx.push(Effect::Close);
        }
    }

    /// `area` of `image` with the drawings up to the last censor burned in:
    /// what a censor hides is not read, copied or compared.
    fn censored(&self, image: &Image, area: Rect) -> Image {
        let items: Vec<Annotation> = self
            .doc
            .items()
            .iter()
            .cloned()
            .map(|mut item| {
                item.translate(-area.x, -area.y);
                item
            })
            .collect();
        crate::export::burn_censors(&image.crop(area), &items, &self.fonts, self.scale).0
    }

    /// Two moments side by side with the change outlined, copied like a capture.
    fn before_after(&mut self, fx: &mut Vec<Effect>) {
        let last = self.frames.len() - 1;
        if last == 0 {
            self.notice = Some("nothing recorded to compare with".into());
            fx.push(Effect::Redraw);
            return;
        }
        let other = if self.frame == last { 0 } else { last };
        let (older, newer) = (self.frame.min(other), self.frame.max(other));
        let (before, after) = (&self.frames[older], &self.frames[newer]);
        let marks = diff::changed_regions(&after.image, &before.image);
        // Without a selection, show the changes with some room around them.
        let area = match (self.selection.filter(|s| !s.is_empty()), marks.first()) {
            (Some(sel), _) => sel,
            (None, Some(first)) => marks
                .iter()
                .fold(*first, |all, r| all.union(r))
                .inflate(40.0 * self.scale),
            (None, None) => self.monitor_of(self.pointer),
        }
        .round()
        .intersect(&self.screen().bounds());
        let label = |ms: u32| match ms {
            0 => "now".to_string(),
            ms => format!("{:.1} s ago", ms as f32 / 1000.0),
        };
        let captions = (
            format!("before  {}", label(before.age_ms)),
            format!("after  {}", label(after.age_ms)),
        );
        // Censors cover both moments, as they cover the capture.
        let bounds = before.image.bounds();
        let (before_image, after_image) = (
            self.censored(&before.image, bounds),
            self.censored(&after.image, bounds),
        );
        let image = crate::compare::side_by_side(
            &before_image,
            &after_image,
            area,
            &marks,
            (&captions.0, &captions.1),
            &self.fonts,
            self.scale,
        );
        if image.width == 0 {
            return;
        }
        fx.push(Effect::Copy(image));
        fx.push(Effect::Close);
    }

    /// Steps through the captured frames; negative is back in time.
    fn rewind(&mut self, steps: i32) -> bool {
        let last = self.frames.len() as i32 - 1;
        let next = (self.frame as i32 + steps).clamp(0, last) as usize;
        let moved = next != self.frame;
        self.frame = next;
        if moved {
            // Another moment, another picture: what is under the pointer changed.
            self.hover = Hover::Unknown;
            self.update_hover();
        }
        moved
    }

    /// Selects what changed on screen: the difference between the frame in
    /// view and the other end of the recording, nearest the pointer.
    fn select_change(&mut self) -> bool {
        let last = self.frames.len() - 1;
        if last == 0 {
            return false;
        }
        let reference = if self.frame == last { 0 } else { last };
        let regions = diff::changed_regions(self.screen(), &self.frames[reference].image);
        let p = self.pointer;
        let distance = |r: &Rect| {
            let dx = (r.x - p.x).max(p.x - r.right()).max(0.0);
            let dy = (r.y - p.y).max(p.y - r.bottom()).max(0.0);
            dx.hypot(dy)
        };
        let Some(best) = regions.into_iter().min_by(|a, b| {
            distance(a)
                .total_cmp(&distance(b))
                .then((b.w * b.h).total_cmp(&(a.w * a.h)))
        }) else {
            return false;
        };
        self.selection = Some(best);
        self.selected = None;
        self.drag = Drag::None;
        true
    }

    fn set_tool(&mut self, tool: Tool) {
        self.tool = tool;
        self.selected = None;
    }

    fn set_stroke(&mut self, stroke: f32) {
        self.stroke = stroke.clamp(theme::STROKE_MIN, theme::STROKE_MAX);
    }

    fn undo(&mut self) {
        self.selected = None;
        self.doc.undo();
    }

    fn redo(&mut self) {
        self.selected = None;
        self.doc.redo();
    }

    fn annotation(&self, shape: Shape) -> Annotation {
        Annotation {
            shape,
            color: self.ink(),
            stroke: self.physical_stroke(),
        }
    }

    fn commit_text(&mut self) {
        let Some(edit) = self.text.take() else {
            return;
        };
        if edit.text.trim().is_empty() {
            return;
        }
        let size = self.text_size();
        let extent = self.fonts.measure(Face::Ui, &edit.text, size);
        let item = self.annotation(Shape::Text {
            at: edit.at,
            text: edit.text,
            size,
            extent,
        });
        self.doc.edit(|v| v.push(item));
    }

    fn nudge(&mut self, dx: f32, dy: f32, mods: Mods) {
        let step = if mods.shift { 10.0 } else { 1.0 };
        let (dx, dy) = (dx * step, dy * step);
        if let Some(index) = self.selected {
            self.doc.edit(|v| {
                if let Some(item) = v.get_mut(index) {
                    item.translate(dx, dy);
                }
            });
            return;
        }
        let Some(sel) = self.selection else {
            // Nothing to nudge yet: left and right move through time instead.
            if dx != 0.0 {
                self.rewind(dx.signum() as i32);
            }
            return;
        };
        let bounds = self.screen().bounds();
        self.selection = Some(if mods.ctrl {
            let grown = Rect::new(sel.x, sel.y, (sel.w + dx).max(1.0), (sel.h + dy).max(1.0));
            grown.intersect(&bounds)
        } else {
            sel.translate(dx, dy).clamp_inside(&bounds)
        });
    }

    fn handle_at(&self, p: Point, sel: Rect) -> Option<Handle> {
        let tol = self.hit_tolerance();
        let near_x = |x: f32| (p.x - x).abs() <= tol;
        let near_y = |y: f32| (p.y - y).abs() <= tol;
        let (l, r, t, b) = (
            near_x(sel.x),
            near_x(sel.right()),
            near_y(sel.y),
            near_y(sel.bottom()),
        );
        let in_x = p.x >= sel.x - tol && p.x <= sel.right() + tol;
        let in_y = p.y >= sel.y - tol && p.y <= sel.bottom() + tol;
        match (l, r, t, b) {
            (true, _, true, _) => Some(Handle::NW),
            (_, true, true, _) => Some(Handle::NE),
            (true, _, _, true) => Some(Handle::SW),
            (_, true, _, true) => Some(Handle::SE),
            (true, ..) if in_y => Some(Handle::W),
            (_, true, ..) if in_y => Some(Handle::E),
            (_, _, true, _) if in_x => Some(Handle::N),
            (_, _, _, true) if in_x => Some(Handle::S),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Mods = Mods {
        shift: false,
        ctrl: false,
        alt: false,
    };
    const CTRL: Mods = Mods {
        shift: false,
        ctrl: true,
        alt: false,
    };
    const SHIFT: Mods = Mods {
        shift: true,
        ctrl: false,
        alt: false,
    };

    fn pt(x: f32, y: f32) -> Point {
        Point::new(x, y)
    }

    /// An 800×600 white screen with one window and one monitor.
    fn session() -> Session {
        let screen = Image::filled(800, 600, [255, 255, 255, 255]);
        Session::new(
            vec![Frame::now(screen)],
            Rc::new(Fonts::empty()),
            vec![Rect::new(100.0, 100.0, 300.0, 200.0)],
            vec![Rect::new(0.0, 0.0, 800.0, 600.0)],
            Options::default(),
        )
    }

    fn drag(s: &mut Session, from: Point, to: Point) -> Vec<Effect> {
        let mut fx = s.handle(Input::PointerDown(from));
        fx.extend(s.handle(Input::PointerMove(to)));
        fx.extend(s.handle(Input::PointerUp(to)));
        fx
    }

    fn key(s: &mut Session, c: char) -> Vec<Effect> {
        s.handle(Input::Key(Key::Char(c), NONE))
    }

    /// A session with a 400×300 selection at (200, 150).
    fn selected() -> Session {
        let mut s = session();
        drag(&mut s, pt(200.0, 150.0), pt(600.0, 450.0));
        s
    }

    #[test]
    fn drag_creates_selection() {
        let s = selected();
        assert_eq!(s.selection(), Some(Rect::new(200.0, 150.0, 400.0, 300.0)));
        assert!(!s.selecting());
        assert!(s.strip().is_some());
    }

    #[test]
    fn tiny_drag_outside_windows_selects_nothing() {
        let mut s = session();
        drag(&mut s, pt(600.0, 500.0), pt(602.0, 501.0));
        assert_eq!(s.selection(), None);
    }

    #[test]
    fn click_selects_hovered_window() {
        let mut s = session();
        s.handle(Input::PointerMove(pt(150.0, 150.0)));
        assert_eq!(
            s.hover_target(),
            Some(Rect::new(100.0, 100.0, 300.0, 200.0))
        );
        drag(&mut s, pt(150.0, 150.0), pt(150.0, 150.0));
        assert_eq!(s.selection(), Some(Rect::new(100.0, 100.0, 300.0, 200.0)));
    }

    #[test]
    fn selection_is_clipped_to_screen() {
        let mut s = session();
        drag(&mut s, pt(700.0, 500.0), pt(900.0, 700.0));
        assert_eq!(s.selection(), Some(Rect::new(700.0, 500.0, 100.0, 100.0)));
    }

    #[test]
    fn f_selects_monitor_under_pointer() {
        let mut s = session();
        key(&mut s, 'f');
        assert_eq!(s.selection(), Some(Rect::new(0.0, 0.0, 800.0, 600.0)));
    }

    #[test]
    fn arrows_nudge_and_clamp() {
        let mut s = selected();
        s.handle(Input::Key(Key::Left, NONE));
        assert_eq!(s.selection().unwrap().x, 199.0);
        s.handle(Input::Key(Key::Down, SHIFT));
        assert_eq!(s.selection().unwrap().y, 160.0);
        for _ in 0..100 {
            s.handle(Input::Key(Key::Right, SHIFT));
        }
        assert_eq!(
            s.selection().unwrap(),
            Rect::new(400.0, 160.0, 400.0, 300.0)
        );
    }

    #[test]
    fn ctrl_arrows_resize() {
        let mut s = selected();
        s.handle(Input::Key(Key::Right, CTRL));
        s.handle(Input::Key(Key::Up, CTRL));
        assert_eq!(s.selection(), Some(Rect::new(200.0, 150.0, 401.0, 299.0)));
    }

    #[test]
    fn dragging_inside_moves_selection() {
        let mut s = selected();
        drag(&mut s, pt(400.0, 300.0), pt(350.0, 280.0));
        assert_eq!(s.selection(), Some(Rect::new(150.0, 130.0, 400.0, 300.0)));
    }

    #[test]
    fn dragging_a_corner_resizes() {
        let mut s = selected();
        drag(&mut s, pt(600.0, 450.0), pt(650.0, 500.0));
        assert_eq!(s.selection(), Some(Rect::new(200.0, 150.0, 450.0, 350.0)));
    }

    #[test]
    fn tool_keys_switch_only_with_a_selection() {
        let mut s = session();
        key(&mut s, 'a');
        assert_eq!(s.tool(), Tool::Select);
        let mut s = selected();
        key(&mut s, 'a');
        assert_eq!(s.tool(), Tool::Arrow);
    }

    #[test]
    fn drawing_adds_one_annotation_and_undo_removes_it() {
        let mut s = selected();
        key(&mut s, 'a');
        drag(&mut s, pt(250.0, 200.0), pt(350.0, 260.0));
        assert_eq!(s.doc().items().len(), 1);
        assert!(matches!(s.doc().items()[0].shape, Shape::Arrow { .. }));
        s.handle(Input::Key(Key::Char('z'), CTRL));
        assert!(s.doc().items().is_empty());
        s.handle(Input::Key(Key::Char('y'), CTRL));
        assert_eq!(s.doc().items().len(), 1);
    }

    #[test]
    fn click_with_a_draw_tool_creates_nothing() {
        let mut s = selected();
        for tool in ['a', 'l', 'r', 'e', 'd', 'h', 'b'] {
            key(&mut s, tool);
            drag(&mut s, pt(300.0, 300.0), pt(301.0, 301.0));
        }
        assert!(s.doc().items().is_empty());
        assert!(s.draft().is_none());
    }

    #[test]
    fn shift_constrains_shapes() {
        let mut s = selected();
        key(&mut s, 'r');
        s.handle(Input::Mods(SHIFT));
        drag(&mut s, pt(300.0, 200.0), pt(400.0, 240.0));
        let Shape::Rect { rect, .. } = s.doc().items()[0].shape else {
            panic!()
        };
        assert_eq!((rect.w, rect.h), (100.0, 100.0));
    }

    #[test]
    fn enter_copies_then_closes() {
        let mut s = selected();
        let fx = s.handle(Input::Key(Key::Enter, NONE));
        assert!(
            matches!(&fx[..], [Effect::Copy(img), Effect::Close] if (img.width, img.height) == (400, 300))
        );
    }

    #[test]
    fn save_and_pin_outputs() {
        let mut s = selected();
        let fx = s.handle(Input::Key(Key::Char('s'), CTRL));
        assert!(matches!(
            &fx[..],
            [Effect::Source { .. }, Effect::Save(_), Effect::Close]
        ));
        let fx = key(&mut s, 'p');
        assert!(
            matches!(&fx[..], [Effect::Pin(_, r), Effect::Close] if *r == Rect::new(200.0, 150.0, 400.0, 300.0))
        );
    }

    #[test]
    fn outputs_need_a_selection() {
        let mut s = session();
        assert!(s.handle(Input::Key(Key::Enter, NONE)).is_empty());
        assert!(key(&mut s, 'p').is_empty());
    }

    #[test]
    fn escape_steps_back_in_order() {
        let mut s = selected();
        key(&mut s, 'l');
        drag(&mut s, pt(250.0, 200.0), pt(350.0, 200.0));
        key(&mut s, 't');
        s.handle(Input::PointerDown(pt(300.0, 300.0)));
        s.handle(Input::PointerUp(pt(300.0, 300.0)));
        s.handle(Input::Text("hi".into()));
        // 1: finishes the text
        assert_eq!(
            s.handle(Input::Key(Key::Escape, NONE)),
            vec![Effect::Redraw]
        );
        assert!(s.text_edit().is_none());
        assert_eq!(s.doc().items().len(), 2);
        // 2: back to the select tool
        s.handle(Input::Key(Key::Escape, NONE));
        assert_eq!(s.tool(), Tool::Select);
        // select the line, then 3: drop the item selection
        drag(&mut s, pt(300.0, 200.0), pt(300.0, 200.0));
        assert_eq!(s.selected(), Some(0));
        s.handle(Input::Key(Key::Escape, NONE));
        assert_eq!(s.selected(), None);
        // 4: close
        assert_eq!(s.handle(Input::Key(Key::Escape, NONE)), vec![Effect::Close]);
    }

    #[test]
    fn right_click_acts_like_escape() {
        let mut s = session();
        assert_eq!(s.handle(Input::SecondaryDown), vec![Effect::Close]);
    }

    #[test]
    fn typing_in_text_tool_does_not_switch_tools() {
        let mut s = selected();
        key(&mut s, 't');
        s.handle(Input::PointerDown(pt(300.0, 300.0)));
        s.handle(Input::PointerUp(pt(300.0, 300.0)));
        key(&mut s, 'a');
        s.handle(Input::Text("a".into()));
        key(&mut s, 'p');
        s.handle(Input::Text("p".into()));
        assert_eq!(s.tool(), Tool::Text);
        assert_eq!(s.text_edit().unwrap().text, "ap");
        s.handle(Input::Key(Key::Backspace, NONE));
        s.handle(Input::Key(Key::Backspace, NONE));
        s.handle(Input::Key(Key::Backspace, NONE));
        assert_eq!(s.text_edit().unwrap().text, "");
    }

    #[test]
    fn empty_text_commits_nothing() {
        let mut s = selected();
        key(&mut s, 't');
        drag(&mut s, pt(300.0, 300.0), pt(300.0, 300.0));
        s.handle(Input::Text("   ".into()));
        s.handle(Input::Key(Key::Enter, NONE));
        assert!(s.doc().items().is_empty());
        assert!(s.text_edit().is_none());
    }

    #[test]
    fn shift_enter_adds_a_line_and_enter_commits() {
        let mut s = selected();
        key(&mut s, 't');
        drag(&mut s, pt(300.0, 300.0), pt(300.0, 300.0));
        s.handle(Input::Text("a".into()));
        s.handle(Input::Key(Key::Enter, SHIFT));
        s.handle(Input::Text("b".into()));
        assert!(
            s.handle(Input::Key(Key::Enter, NONE))
                .iter()
                .all(|e| *e == Effect::Redraw)
        );
        let Shape::Text { text, .. } = &s.doc().items()[0].shape else {
            panic!()
        };
        assert_eq!(text, "a\nb");
    }

    #[test]
    fn steps_count_up() {
        let mut s = selected();
        key(&mut s, 'n');
        for x in [250.0, 300.0, 350.0] {
            drag(&mut s, pt(x, 200.0), pt(x, 200.0));
        }
        let numbers: Vec<u32> = s
            .doc()
            .items()
            .iter()
            .map(|a| match a.shape {
                Shape::Step { n, .. } => n,
                _ => 0,
            })
            .collect();
        assert_eq!(numbers, [1, 2, 3]);
    }

    #[test]
    fn c_without_selection_copies_pixel_colour() {
        let mut s = session();
        s.handle(Input::PointerMove(pt(10.0, 10.0)));
        assert_eq!(
            key(&mut s, 'c'),
            vec![Effect::CopyText("#FFFFFF".into()), Effect::Close]
        );
    }

    #[test]
    fn s_tightens_selection_to_content() {
        let mut screen = Image::filled(800, 600, [255, 255, 255, 255]);
        screen.fill_rect(Rect::new(300.0, 250.0, 50.0, 40.0), [0, 0, 0, 255]);
        let mut s = Session::new(
            vec![Frame::now(screen)],
            Rc::new(Fonts::empty()),
            vec![],
            vec![],
            Options::default(),
        );
        drag(&mut s, pt(200.0, 150.0), pt(600.0, 450.0));
        key(&mut s, 's');
        assert_eq!(s.selection(), Some(Rect::new(300.0, 250.0, 50.0, 40.0)));
    }

    #[test]
    fn moving_an_item_is_one_undo_step() {
        let mut s = selected();
        key(&mut s, 'l');
        drag(&mut s, pt(250.0, 200.0), pt(350.0, 200.0));
        key(&mut s, 'v');
        s.handle(Input::PointerDown(pt(300.0, 200.0)));
        s.handle(Input::PointerMove(pt(300.0, 220.0)));
        s.handle(Input::PointerMove(pt(300.0, 240.0)));
        s.handle(Input::PointerUp(pt(300.0, 240.0)));
        let Shape::Line { from, .. } = s.doc().items()[0].shape else {
            panic!()
        };
        assert_eq!(from, pt(250.0, 240.0));
        s.handle(Input::Key(Key::Char('z'), CTRL));
        let Shape::Line { from, .. } = s.doc().items()[0].shape else {
            panic!()
        };
        assert_eq!(from, pt(250.0, 200.0));
    }

    #[test]
    fn delete_removes_selected_item_and_is_a_noop_otherwise() {
        let mut s = selected();
        s.handle(Input::Key(Key::Delete, NONE));
        assert!(
            s.selection().is_some(),
            "delete never removes the selection"
        );
        key(&mut s, 'l');
        drag(&mut s, pt(250.0, 200.0), pt(350.0, 200.0));
        key(&mut s, 'v');
        drag(&mut s, pt(300.0, 200.0), pt(300.0, 200.0));
        s.handle(Input::Key(Key::Delete, NONE));
        assert!(s.doc().items().is_empty());
    }

    #[test]
    fn colour_and_stroke_keys() {
        let mut s = selected();
        key(&mut s, '4');
        assert_eq!(s.color(), 3);
        key(&mut s, ']');
        assert_eq!(s.stroke(), 4.0);
        for _ in 0..40 {
            s.handle(Input::Wheel(-1.0));
        }
        assert_eq!(s.stroke(), theme::STROKE_MIN);
    }

    #[test]
    fn strip_click_switches_tool_without_drawing() {
        let mut s = selected();
        let layout = s.strip().unwrap();
        let (_, cell) = layout
            .cells
            .iter()
            .find(|(i, _)| *i == StripItem::Tool(Tool::Rect))
            .unwrap();
        drag(&mut s, cell.center(), cell.center());
        assert_eq!(s.tool(), Tool::Rect);
        assert!(s.doc().items().is_empty());
    }

    #[test]
    fn the_copy_text_button_copies_the_text_of_the_selection() {
        let mut s = selected();
        let layout = s.strip().unwrap();
        let (_, cell) = layout
            .cells
            .iter()
            .find(|(i, _)| *i == StripItem::CopyText)
            .unwrap();
        let fx = drag(&mut s, cell.center(), cell.center());
        let fx: Vec<&Effect> = fx.iter().filter(|e| **e != Effect::Redraw).collect();
        assert!(
            matches!(&fx[..], [Effect::ExtractText(img), Effect::Close] if (img.width, img.height) == (400, 300)),
            "{:?}",
            fx.len()
        );
    }

    #[test]
    fn undo_with_empty_history_is_harmless() {
        let mut s = selected();
        s.handle(Input::Key(Key::Char('z'), CTRL));
        s.handle(Input::Key(Key::Char('y'), CTRL));
        assert!(s.doc().items().is_empty());
        assert!(s.selection().is_some());
    }
    /// Three moments: blank, a box appears at (300, 200), the box is gone again.
    fn recorded() -> Session {
        let blank = Image::filled(800, 600, [255, 255, 255, 255]);
        let mut boxed = blank.clone();
        boxed.fill_rect(Rect::new(300.0, 200.0, 120.0, 60.0), [20, 20, 20, 255]);
        let frame = |image: &Image, age_ms| Frame {
            image: Arc::new(image.clone()),
            age_ms,
        };
        Session::new(
            vec![frame(&blank, 2000), frame(&boxed, 1000), frame(&blank, 0)],
            Rc::new(Fonts::empty()),
            vec![],
            vec![],
            Options::default(),
        )
    }

    #[test]
    fn a_session_opens_on_the_present() {
        let s = recorded();
        assert_eq!(
            (s.frame_index(), s.frame_count(), s.frame_age_ms()),
            (2, 3, 0)
        );
    }

    #[test]
    fn comma_and_dot_move_through_time_and_stop_at_the_ends() {
        let mut s = recorded();
        key(&mut s, ',');
        assert_eq!((s.frame_index(), s.frame_age_ms()), (1, 1000));
        assert_eq!(s.screen().pixel(310, 210), [20, 20, 20, 255]);
        key(&mut s, ',');
        key(&mut s, ',');
        assert_eq!(s.frame_index(), 0);
        for _ in 0..5 {
            key(&mut s, '.');
        }
        assert_eq!(s.frame_index(), 2);
    }

    #[test]
    fn arrows_and_page_keys_rewind_on_any_keyboard_layout() {
        let mut s = recorded();
        s.handle(Input::Key(Key::Left, NONE));
        assert_eq!(
            s.frame_index(),
            1,
            "left goes back before anything is selected"
        );
        s.handle(Input::Key(Key::Right, NONE));
        assert_eq!(s.frame_index(), 2);
        s.handle(Input::Key(Key::Up, NONE));
        assert_eq!(s.frame_index(), 2, "up and down do not rewind");
        drag(&mut s, pt(100.0, 100.0), pt(300.0, 300.0));
        s.handle(Input::Key(Key::Left, NONE));
        assert_eq!(s.frame_index(), 2, "with a selection, arrows nudge it");
        assert_eq!(s.selection().unwrap().x, 99.0);
        s.handle(Input::Key(Key::PageUp, NONE));
        assert_eq!(s.frame_index(), 1, "page keys rewind at any time");
        s.handle(Input::Key(Key::PageDown, NONE));
        assert_eq!(s.frame_index(), 2);
    }

    #[test]
    fn wheel_rewinds_before_selecting_and_sets_stroke_after() {
        let mut s = recorded();
        s.handle(Input::Wheel(1.0));
        assert_eq!(s.frame_index(), 1, "wheel up goes back in time");
        s.handle(Input::Wheel(-1.0));
        assert_eq!(s.frame_index(), 2);
        drag(&mut s, pt(100.0, 100.0), pt(300.0, 300.0));
        s.handle(Input::Wheel(1.0));
        assert_eq!(s.frame_index(), 2);
        assert_eq!(s.stroke(), 4.0);
    }

    #[test]
    fn output_comes_from_the_frame_in_view() {
        let mut s = recorded();
        key(&mut s, ',');
        drag(&mut s, pt(300.0, 200.0), pt(420.0, 260.0));
        let fx = s.handle(Input::Key(Key::Enter, NONE));
        let [Effect::Copy(image), Effect::Close] = &fx[..] else {
            panic!("{fx:?}")
        };
        assert_eq!(
            image.pixel(10, 10),
            [20, 20, 20, 255],
            "the box from one second ago"
        );
    }

    #[test]
    fn w_selects_what_vanished_when_rewound() {
        let mut s = recorded();
        key(&mut s, ',');
        key(&mut s, 'w');
        assert_eq!(s.selection(), Some(Rect::new(300.0, 200.0, 120.0, 60.0)));
        assert!(!s.selecting());
    }

    #[test]
    fn w_selects_what_appeared_and_prefers_the_change_near_the_pointer() {
        let blank = Image::filled(800, 600, [255, 255, 255, 255]);
        let mut now = blank.clone();
        now.fill_rect(Rect::new(50.0, 50.0, 200.0, 150.0), [0, 0, 0, 255]);
        now.fill_rect(Rect::new(600.0, 400.0, 80.0, 40.0), [0, 0, 0, 255]);
        let mut s = Session::new(
            vec![
                Frame {
                    image: Arc::new(blank),
                    age_ms: 1500,
                },
                Frame::now(now),
            ],
            Rc::new(Fonts::empty()),
            vec![],
            vec![],
            Options::default(),
        );
        s.handle(Input::PointerMove(pt(620.0, 380.0)));
        key(&mut s, 'w');
        assert_eq!(s.selection(), Some(Rect::new(600.0, 400.0, 80.0, 40.0)));
    }

    #[test]
    fn w_does_nothing_without_a_recording_or_a_change() {
        let mut s = session();
        key(&mut s, 'w');
        assert_eq!(s.selection(), None);
        assert_eq!(s.notice(), Some("nothing changed"));
        s.handle(Input::PointerMove(pt(5.0, 5.0)));
        assert!(s.notice().is_some(), "moving the mouse keeps the notice");
        s.handle(Input::Key(Key::Up, NONE));
        assert_eq!(s.notice(), None, "the next action clears it");
        let blank = Image::filled(100, 100, [9, 9, 9, 255]);
        let mut s = Session::new(
            vec![
                Frame {
                    image: Arc::new(blank.clone()),
                    age_ms: 900,
                },
                Frame::now(blank),
            ],
            Rc::new(Fonts::empty()),
            vec![],
            vec![],
            Options::default(),
        );
        key(&mut s, 'w');
        assert_eq!(s.selection(), None);
    }

    #[test]
    fn frames_of_another_resolution_are_dropped() {
        let old = Frame {
            image: Arc::new(Image::filled(10, 10, [0, 0, 0, 255])),
            age_ms: 500,
        };
        let s = Session::new(
            vec![old, Frame::now(Image::filled(20, 20, [0, 0, 0, 255]))],
            Rc::new(Fonts::empty()),
            vec![],
            vec![],
            Options::default(),
        );
        assert_eq!(s.frame_count(), 1);
    }
    fn word(text: &str, x: f32, y: f32, line: u32) -> Word {
        Word {
            text: text.into(),
            rect: Rect::new(x, y, text.len() as f32 * 8.0, 14.0),
            line,
        }
    }

    #[test]
    fn x_asks_for_the_text_of_the_selection_and_closes() {
        let mut s = selected();
        let fx = key(&mut s, 'x');
        assert!(
            matches!(&fx[..], [Effect::ExtractText(img), Effect::Close] if (img.width, img.height) == (400, 300))
        );
        assert!(key(&mut session(), 'x').is_empty(), "needs a selection");
    }

    #[test]
    fn m_asks_for_words_then_masks_the_sensitive_ones_as_one_undo_step() {
        let mut s = selected();
        let fx = key(&mut s, 'm');
        let Some(Effect::FindWords(image, origin)) = fx.last() else {
            panic!("{fx:?}")
        };
        assert_eq!(
            (image.width, image.height, *origin),
            (400, 300, pt(200.0, 150.0))
        );
        let fx = s.handle(Input::Words(vec![
            word("Mail:", 220.0, 200.0, 0),
            word("jane@example.com", 270.0, 200.0, 0),
            word("call", 220.0, 240.0, 1),
            word("+90-532-123-4567", 260.0, 240.0, 1),
        ]));
        assert_eq!(fx, vec![Effect::Redraw]);
        assert_eq!(s.doc().items().len(), 2);
        assert!(
            s.doc()
                .items()
                .iter()
                .all(|a| matches!(a.shape, Shape::Blur { .. }))
        );
        assert_eq!(s.notice(), Some("2 masked"));
        s.handle(Input::Key(Key::Char('z'), CTRL));
        assert!(s.doc().items().is_empty(), "one undo removes every mask");
    }

    #[test]
    fn m_with_nothing_sensitive_says_so_and_changes_nothing() {
        let mut s = selected();
        key(&mut s, 'm');
        s.handle(Input::Words(vec![word("hello", 220.0, 200.0, 0)]));
        assert!(s.doc().items().is_empty());
        assert_eq!(s.notice(), Some("nothing to mask"));
        s.handle(Input::Words(vec![]));
        assert_eq!(s.notice(), Some("nothing to mask"));
    }

    #[test]
    fn focus_tool_adds_a_focus_area_and_the_output_is_misted_around_it() {
        let mut screen = Image::filled(800, 600, [255, 255, 255, 255]);
        for x in (0..800).step_by(2) {
            screen.fill_rect(Rect::new(x as f32, 0.0, 1.0, 600.0), [0, 0, 0, 255]);
        }
        let mut s = Session::new(
            vec![Frame::now(screen)],
            Rc::new(Fonts::empty()),
            vec![],
            vec![],
            Options::default(),
        );
        drag(&mut s, pt(200.0, 150.0), pt(600.0, 450.0));
        key(&mut s, 'o');
        assert_eq!(s.tool(), Tool::Focus);
        drag(&mut s, pt(300.0, 200.0), pt(400.0, 300.0));
        assert!(matches!(s.doc().items()[0].shape, Shape::Focus { .. }));
        let fx = s.handle(Input::Key(Key::Enter, NONE));
        let [Effect::Copy(image), Effect::Close] = &fx[..] else {
            panic!("{fx:?}")
        };
        assert_eq!(
            image.pixel(150, 100),
            [0, 0, 0, 255],
            "inside the focus area stays sharp"
        );
        assert_ne!(
            image.pixel(20, 20),
            image.pixel(21, 20).map(|v| 255 - v),
            "outside the stripes are blurred away"
        );
        assert_eq!(image.pixel(20, 20), image.pixel(21, 20));
    }
    /// A white screen with a dark box at (300, 200) inside a large window.
    fn boxed() -> Session {
        let mut screen = Image::filled(800, 600, [255, 255, 255, 255]);
        screen.fill_rect(Rect::new(300.0, 200.0, 120.0, 60.0), [20, 20, 20, 255]);
        Session::new(
            vec![Frame::now(screen)],
            Rc::new(Fonts::empty()),
            vec![Rect::new(50.0, 50.0, 700.0, 500.0)],
            vec![Rect::new(0.0, 0.0, 800.0, 600.0)],
            Options::default(),
        )
    }

    const BOX: Rect = Rect::new(300.0, 200.0, 120.0, 60.0);

    #[test]
    fn pointing_at_a_box_targets_the_box_and_a_click_selects_it() {
        let mut s = boxed();
        s.handle(Input::PointerMove(pt(340.0, 230.0)));
        assert_eq!(s.hover_target(), Some(BOX));
        drag(&mut s, pt(340.0, 230.0), pt(340.0, 230.0));
        assert_eq!(s.selection(), Some(BOX));
    }

    #[test]
    fn pointing_at_plain_background_targets_the_window() {
        let mut s = boxed();
        s.handle(Input::PointerMove(pt(100.0, 100.0)));
        assert_eq!(s.hover_target(), Some(Rect::new(50.0, 50.0, 700.0, 500.0)));
        s.handle(Input::PointerMove(pt(20.0, 20.0)));
        assert_eq!(
            s.hover_target(),
            None,
            "outside every window, on background"
        );
    }

    #[test]
    fn g_switches_snapping_off_and_on() {
        let mut s = boxed();
        assert!(s.snap());
        key(&mut s, 'g');
        assert!(!s.snap());
        assert_eq!(s.notice(), Some("snap off"));
        s.handle(Input::PointerMove(pt(340.0, 230.0)));
        assert_eq!(
            s.hover_target(),
            Some(Rect::new(50.0, 50.0, 700.0, 500.0)),
            "boxes are ignored"
        );
        key(&mut s, 'g');
        assert_eq!(s.notice(), Some("snap on"));
        assert_eq!(s.hover_target(), Some(BOX));
    }

    #[test]
    fn a_rough_drag_around_a_box_snaps_to_it_exactly() {
        let mut s = boxed();
        drag(&mut s, pt(295.0, 196.0), pt(425.0, 264.0));
        assert_eq!(s.selection(), Some(BOX));
    }

    #[test]
    fn alt_or_snap_off_keeps_the_drag_exactly_where_it_was_drawn() {
        let rough = Rect::new(295.0, 196.0, 130.0, 68.0);
        let mut s = boxed();
        s.handle(Input::Mods(Mods { alt: true, ..NONE }));
        drag(&mut s, pt(295.0, 196.0), pt(425.0, 264.0));
        assert_eq!(s.selection(), Some(rough));

        let mut s = boxed();
        key(&mut s, 'g');
        drag(&mut s, pt(295.0, 196.0), pt(425.0, 264.0));
        assert_eq!(s.selection(), Some(rough));
    }

    #[test]
    fn resizing_snaps_the_edge_being_dragged() {
        let mut s = boxed();
        drag(&mut s, pt(250.0, 190.0), pt(500.0, 270.0));
        assert_eq!(s.selection(), Some(Rect::new(250.0, 190.0, 250.0, 80.0)));
        // Drag the right edge to just short of the box's right side (x = 420).
        drag(&mut s, pt(500.0, 230.0), pt(417.0, 230.0));
        assert_eq!(s.selection(), Some(Rect::new(250.0, 190.0, 170.0, 80.0)));
        // And the bottom edge to near the box's bottom (y = 260).
        drag(&mut s, pt(330.0, 270.0), pt(330.0, 263.0));
        assert_eq!(s.selection(), Some(Rect::new(250.0, 190.0, 170.0, 70.0)));
    }

    #[test]
    fn a_short_edge_does_not_pull_a_long_selection_side() {
        let mut s = boxed();
        drag(&mut s, pt(250.0, 100.0), pt(500.0, 500.0));
        // The box's 60 px side is only a fraction of this 400 px selection side.
        drag(&mut s, pt(500.0, 300.0), pt(417.0, 300.0));
        assert_eq!(s.selection().unwrap().right(), 417.0);
    }

    #[test]
    fn f1_shows_the_keys_and_the_next_key_only_closes_them() {
        let mut s = selected();
        s.handle(Input::Key(Key::Help, NONE));
        assert!(s.help());
        let fx = key(&mut s, 'a');
        assert_eq!(fx, vec![Effect::Redraw]);
        assert!(!s.help());
        assert_eq!(
            s.tool(),
            Tool::Select,
            "the key that closed the list did nothing else"
        );
        key(&mut s, '?');
        assert!(s.help());
        s.handle(Input::PointerDown(pt(400.0, 300.0)));
        assert!(!s.help());
    }

    #[test]
    fn strip_has_undo_and_redo_for_the_mouse() {
        let mut s = selected();
        key(&mut s, 'l');
        drag(&mut s, pt(250.0, 200.0), pt(350.0, 200.0));
        let cell = |s: &Session, item| {
            let layout = s.strip().unwrap();
            layout
                .cells
                .iter()
                .find(|(i, _)| *i == item)
                .unwrap()
                .1
                .center()
        };
        let undo = cell(&s, StripItem::Undo);
        drag(&mut s, undo, undo);
        assert!(s.doc().items().is_empty());
        let redo = cell(&s, StripItem::Redo);
        drag(&mut s, redo, redo);
        assert_eq!(s.doc().items().len(), 1);
    }

    #[test]
    fn hovering_the_strip_reports_the_item_for_its_tooltip() {
        let mut s = selected();
        let layout = s.strip().unwrap();
        let (item, cell) = layout.cells[1];
        assert_eq!(
            s.handle(Input::PointerMove(cell.center())),
            vec![Effect::Redraw]
        );
        assert_eq!(s.strip_hover(), Some(item));
        assert!(
            s.handle(Input::PointerMove(cell.center())).is_empty(),
            "no redraw while it stays"
        );
        s.handle(Input::PointerMove(pt(10.0, 10.0)));
        assert_eq!(s.strip_hover(), None);
    }

    #[test]
    fn prefs_report_what_was_set() {
        let mut s = selected();
        key(&mut s, '3');
        key(&mut s, ']');
        key(&mut s, 'g');
        assert_eq!(
            s.prefs(),
            Prefs {
                color: 2,
                custom: theme::PALETTE[5],
                filled: false,
                stroke: 4.0,
                snap: false,
                framed: false,
                last: Some(Rect::new(200.0, 150.0, 400.0, 300.0)),
            }
        );
    }

    #[test]
    fn measure_tool_draws_a_ruler() {
        let mut s = selected();
        key(&mut s, 'q');
        assert_eq!(s.tool(), Tool::Measure);
        drag(&mut s, pt(250.0, 200.0), pt(370.0, 200.0));
        assert_eq!(
            s.doc().items()[0].shape,
            Shape::Measure {
                from: pt(250.0, 200.0),
                to: pt(370.0, 200.0)
            }
        );
    }

    #[test]
    fn double_click_on_text_puts_it_back_in_the_editor() {
        let mut s = selected();
        key(&mut s, 't');
        drag(&mut s, pt(300.0, 300.0), pt(300.0, 300.0));
        s.handle(Input::Text("first".into()));
        s.handle(Input::Key(Key::Enter, NONE));
        key(&mut s, 'v');
        let Shape::Text { at, extent, .. } = s.doc().items()[0].shape.clone() else {
            panic!()
        };
        let inside = pt(at.x + extent.0 / 2.0, at.y + extent.1 / 2.0);
        assert_eq!(s.handle(Input::DoubleClick(inside)), vec![Effect::Redraw]);
        assert!(s.doc().items().is_empty());
        assert_eq!(s.text_edit().unwrap().text, "first");
        assert_eq!(s.tool(), Tool::Text);
        s.handle(Input::Text(" second".into()));
        s.handle(Input::Key(Key::Enter, NONE));
        let Shape::Text { text, .. } = &s.doc().items()[0].shape else {
            panic!()
        };
        assert_eq!(text, "first second");
    }

    #[test]
    fn double_click_inside_the_selection_copies_and_elsewhere_does_nothing() {
        let mut s = selected();
        let fx = s.handle(Input::DoubleClick(pt(400.0, 300.0)));
        assert!(matches!(&fx[..], [Effect::Copy(_), Effect::Close]));
        let mut s = selected();
        assert!(
            s.handle(Input::DoubleClick(pt(50.0, 50.0))).is_empty(),
            "outside the selection"
        );
        key(&mut s, 'a');
        assert!(
            s.handle(Input::DoubleClick(pt(400.0, 300.0))).is_empty(),
            "not while a drawing tool is active"
        );
        assert!(
            session()
                .handle(Input::DoubleClick(pt(400.0, 300.0)))
                .is_empty(),
            "nothing selected"
        );
    }

    #[test]
    fn c_copies_the_colour_as_hex_rgb_or_hsl() {
        let code = |mods: Mods| match &session().handle(Input::Key(Key::Char('c'), mods))[..] {
            [Effect::CopyText(text), Effect::Close] => text.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(code(NONE), "#FFFFFF");
        assert_eq!(code(SHIFT), "rgb(255, 255, 255)");
        assert_eq!(code(Mods { alt: true, ..NONE }), "hsl(0, 0%, 100%)");
    }

    #[test]
    fn z_selects_the_region_used_last_time() {
        let last = Rect::new(120.0, 80.0, 300.0, 200.0);
        let options = Options {
            last: Some(last),
            ..Options::default()
        };
        let screen = Image::filled(800, 600, [255, 255, 255, 255]);
        let mut s = Session::new(
            vec![Frame::now(screen)],
            Rc::new(Fonts::empty()),
            vec![],
            vec![],
            options,
        );
        key(&mut s, 'z');
        assert_eq!(s.selection(), Some(last));
        assert_eq!(s.prefs().last, Some(last));
        let mut fresh = session();
        key(&mut fresh, 'z');
        assert_eq!(fresh.selection(), None);
        assert_eq!(fresh.notice(), Some("no earlier region"));
    }

    #[test]
    fn u_sets_the_capture_in_a_frame() {
        let mut s = selected();
        key(&mut s, 'u');
        assert!(s.framed());
        assert_eq!(s.notice(), Some("frame on"));
        let fx = s.handle(Input::Key(Key::Enter, NONE));
        let [Effect::Copy(image), Effect::Close] = &fx[..] else {
            panic!("{fx:?}")
        };
        assert_eq!((image.width, image.height), (400 + 56, 300 + 56));
        assert!(s.prefs().framed);
    }

    #[test]
    fn k_asks_for_a_gif_of_the_selection_and_plays_it_once_given() {
        let mut s = selected();
        let fx = key(&mut s, 'k');
        assert_eq!(
            fx,
            [
                Effect::StartClip(Rect::new(200.0, 150.0, 400.0, 300.0)),
                Effect::Redraw
            ]
        );
        s.enter_clip(4000, 30);
        assert_eq!(s.clip_time(), Some(0));
        s.handle(Input::Tick(1500));
        assert_eq!(s.clip_time(), Some(1500));
        s.handle(Input::Tick(3000));
        assert_eq!(s.clip_time(), Some(500), "it loops");
        // Space pauses.
        key(&mut s, ' ');
        s.handle(Input::Tick(100));
        assert_eq!(s.clip_time(), Some(500));
    }

    #[test]
    fn the_bar_trims_the_gif_and_enter_writes_it_with_the_drawings() {
        let mut s = selected();
        key(&mut s, 'k');
        s.enter_clip(10_000, 30);
        let bar = s.clip_bar().unwrap();
        let y = bar.track.center().y;
        // Pull the start to 2 s and the end to 6 s.
        s.handle(Input::PointerDown(pt(bar.x_of(0), y)));
        s.handle(Input::PointerMove(pt(bar.x_of(2000), y)));
        s.handle(Input::PointerUp(pt(bar.x_of(2000), y)));
        s.handle(Input::PointerDown(pt(bar.x_of(10_000), y)));
        s.handle(Input::PointerMove(pt(bar.x_of(6000), y)));
        s.handle(Input::PointerUp(pt(bar.x_of(6000), y)));
        let view = s.clip().unwrap().clone();
        assert!((1950..=2050).contains(&view.from), "{view:?}");
        assert!((5950..=6050).contains(&view.to), "{view:?}");
        assert_eq!(view.at, view.from, "it plays the part left from its start");
        // An arrow, drawn over the GIF.
        key(&mut s, 'a');
        drag(&mut s, pt(250.0, 200.0), pt(350.0, 260.0));
        let fx = s.handle(Input::Key(Key::Enter, NONE));
        let [
            Effect::MakeGif {
                area,
                from,
                to,
                items,
                save: false,
            },
            Effect::Close,
        ] = &fx[..]
        else {
            panic!("{fx:?}")
        };
        assert_eq!(*area, Rect::new(200.0, 150.0, 400.0, 300.0));
        assert_eq!((*from, *to), (view.from, view.to));
        assert_eq!(items.len(), 1);
        assert!(items[0].bounds().x < 100.0, "in the area's own coordinates");
    }

    #[test]
    fn escape_leaves_the_gif_for_the_still_picture() {
        let mut s = selected();
        key(&mut s, 'k');
        s.enter_clip(3000, 30);
        s.handle(Input::Key(Key::Escape, NONE));
        assert!(s.clip().is_none());
        assert!(s.selection().is_some());
    }

    #[test]
    fn while_a_gif_is_made_the_area_stays_put() {
        let mut s = selected();
        key(&mut s, 'k');
        s.enter_clip(3000, 30);
        drag(&mut s, pt(300.0, 300.0), pt(500.0, 500.0));
        key(&mut s, 'f');
        assert_eq!(s.selection(), Some(Rect::new(200.0, 150.0, 400.0, 300.0)));
    }

    fn link(url: &str, x: f32, y: f32, w: f32, h: f32) -> Link {
        Link {
            url: url.into(),
            rect: Rect::new(x, y, w, h),
            kind: Kind::Web,
            qr: false,
        }
    }

    fn plain(w: u32, h: u32) -> Session {
        let screen = Image::filled(w, h, [255, 255, 255, 255]);
        Session::new(
            vec![Frame::now(screen)],
            Rc::new(Fonts::empty()),
            Vec::new(),
            vec![Rect::new(0.0, 0.0, w as f32, h as f32)],
            Options::default(),
        )
    }

    #[test]
    fn links_for_another_frame_are_ignored() {
        let mut s = plain(800, 600);
        s.handle(Input::Links {
            frame: s.frame_index() + 1,
            links: vec![link("https://example.com", 100.0, 100.0, 200.0, 20.0)],
        });
        assert!(s.links().is_empty());
    }

    #[test]
    fn pointing_at_a_link_offers_the_button_and_a_click_on_it_copies() {
        let mut s = plain(800, 600);
        let frame = s.frame_index();
        s.handle(Input::Links {
            frame,
            links: vec![link("https://example.com", 100.0, 100.0, 200.0, 20.0)],
        });
        assert_eq!(s.links().len(), 1);
        s.handle(Input::PointerMove(pt(150.0, 110.0)));
        let (button, offered) = s.link_button().expect("a button");
        assert_eq!(offered.url, "https://example.com");
        assert!(button.y >= 120.0, "{button:?}");
        let at = pt(button.x + button.w / 2.0, button.y + button.h / 2.0);
        s.handle(Input::PointerMove(at));
        let mut fx = s.handle(Input::PointerDown(at));
        fx.extend(s.handle(Input::PointerUp(at)));
        assert!(
            fx.contains(&Effect::CopyText("https://example.com".into())),
            "{fx:?}"
        );
        assert_eq!(s.notice(), Some("Link copied"));
        assert_eq!(s.selection(), None);
    }

    #[test]
    fn a_click_on_the_link_text_still_selects() {
        let mut screen = Image::filled(800, 600, [255, 255, 255, 255]);
        screen.fill_rect(Rect::new(80.0, 90.0, 260.0, 40.0), [90, 160, 230, 255]);
        let mut s = Session::new(
            vec![Frame::now(screen)],
            Rc::new(Fonts::empty()),
            Vec::new(),
            vec![Rect::new(0.0, 0.0, 800.0, 600.0)],
            Options::default(),
        );
        let frame = s.frame_index();
        s.handle(Input::Links {
            frame,
            links: vec![link("https://example.com", 100.0, 100.0, 200.0, 20.0)],
        });
        s.handle(Input::PointerMove(pt(150.0, 110.0)));
        let fx = drag(&mut s, pt(150.0, 110.0), pt(150.0, 110.0));
        assert!(s.selection().is_some());
        assert!(
            !fx.iter().any(|e| matches!(e, Effect::CopyText(_))),
            "{fx:?}"
        );
    }

    #[test]
    fn the_button_of_the_link_pointed_at_wins() {
        // Two addresses on lines next to each other: the first one's button
        // would lie over the second one's text.
        let mut s = plain(800, 600);
        let frame = s.frame_index();
        s.handle(Input::Links {
            frame,
            links: vec![
                link("https://first.com", 100.0, 100.0, 200.0, 16.0),
                link("https://second.com", 100.0, 124.0, 200.0, 16.0),
            ],
        });
        s.handle(Input::PointerMove(pt(150.0, 132.0)));
        let (_, offered) = s.link_button().expect("a button");
        assert_eq!(offered.url, "https://second.com");
    }

    #[test]
    fn the_button_does_not_come_up_from_below() {
        // Coming from below into the place a button would be, without
        // pointing at the link first: no button, and a press is a press.
        let mut s = plain(800, 600);
        let frame = s.frame_index();
        s.handle(Input::Links {
            frame,
            links: vec![link("https://example.com", 100.0, 100.0, 200.0, 16.0)],
        });
        s.handle(Input::PointerMove(pt(110.0, 300.0)));
        s.handle(Input::PointerMove(pt(110.0, 132.0)));
        assert!(s.link_button().is_none());
        let fx = drag(&mut s, pt(110.0, 132.0), pt(300.0, 250.0));
        assert!(
            !fx.iter().any(|e| matches!(e, Effect::CopyText(_))),
            "{fx:?}"
        );
        assert!(s.selection().is_some());
    }

    #[test]
    fn the_button_stays_while_the_pointer_goes_from_the_link_to_it() {
        // Straight down, through the gap between the link and its button.
        let mut s = plain(800, 600);
        let frame = s.frame_index();
        s.handle(Input::Links {
            frame,
            links: vec![link("https://example.com", 100.0, 100.0, 200.0, 16.0)],
        });
        s.handle(Input::PointerMove(pt(150.0, 108.0)));
        let (button, _) = s.link_button().expect("a button on the link");
        let mut y = 108.0;
        while y < button.y + button.h / 2.0 {
            y += 1.0;
            s.handle(Input::PointerMove(pt(150.0, y)));
            assert!(s.link_button().is_some(), "lost at y = {y}");
        }
        let fx = s.handle(Input::PointerDown(pt(150.0, y)));
        assert!(
            fx.iter()
                .any(|e| matches!(e, Effect::CopyText(u) if u == "https://example.com")),
            "{fx:?}"
        );

        // A link shorter than its button, and a slanting path to the far
        // end of the button.
        let mut s = plain(800, 600);
        s.handle(Input::Links {
            frame,
            links: vec![link("https://x.io", 100.0, 100.0, 30.0, 16.0)],
        });
        s.handle(Input::PointerMove(pt(110.0, 108.0)));
        let (button, _) = s.link_button().expect("a button on the link");
        assert!(button.right() > 140.0, "{button:?}");
        let end = pt(button.right() - 4.0, button.y + button.h / 2.0);
        for i in 1..=20 {
            let t = i as f32 / 20.0;
            let p = pt(110.0 + (end.x - 110.0) * t, 108.0 + (end.y - 108.0) * t);
            s.handle(Input::PointerMove(p));
            assert!(s.link_button().is_some(), "lost at {p:?}");
        }
    }

    #[test]
    fn the_button_stays_on_the_monitor() {
        let mut s = plain(1920, 1080);
        let frame = s.frame_index();
        s.handle(Input::Links {
            frame,
            links: vec![link("https://example.com", 1880.0, 1060.0, 40.0, 16.0)],
        });
        s.handle(Input::PointerMove(pt(1900.0, 1068.0)));
        let (button, _) = s.link_button().expect("a button");
        let monitor = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        assert!(
            button.x >= 0.0
                && button.y >= 0.0
                && button.right() <= monitor.right()
                && button.bottom() <= monitor.bottom(),
            "{button:?}"
        );
    }

    #[test]
    fn with_a_selection_only_links_inside_are_shown() {
        let mut s = plain(800, 600);
        let frame = s.frame_index();
        s.handle(Input::Links {
            frame,
            links: vec![
                link("https://in.com", 100.0, 100.0, 100.0, 20.0),
                link("https://out.com", 600.0, 500.0, 100.0, 20.0),
            ],
        });
        s.select(Rect::new(50.0, 50.0, 300.0, 200.0));
        let shown = s.links();
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].url, "https://in.com");
    }

    #[test]
    fn tab_steps_out_from_the_box_to_the_parts_of_the_window_and_the_window() {
        // A window with a box in it and a part the system knows about (the
        // page) around it.
        let mut screen = Image::filled(800, 600, [255, 255, 255, 255]);
        screen.fill_rect(Rect::new(100.0, 100.0, 600.0, 450.0), [40, 40, 40, 255]);
        screen.fill_rect(Rect::new(200.0, 250.0, 120.0, 60.0), [90, 160, 230, 255]);
        let window = Rect::new(80.0, 60.0, 640.0, 520.0);
        let page = Rect::new(100.0, 100.0, 600.0, 470.0);
        let mut s = Session::new(
            vec![Frame::now(screen)],
            Rc::new(Fonts::empty()),
            vec![window],
            vec![Rect::new(0.0, 0.0, 800.0, 600.0)],
            Options::default(),
        );
        s.set_panes(vec![(window, page)]);
        s.handle(Input::PointerMove(pt(250.0, 280.0)));
        let button = Rect::new(200.0, 250.0, 120.0, 60.0);
        assert_eq!(s.hover_target(), Some(button));
        // The dark area around the box, as the pixels show it.
        let dark = Rect::new(100.0, 100.0, 600.0, 450.0);
        s.handle(Input::Key(Key::Tab, NONE));
        assert_eq!(s.hover_target(), Some(dark));
        s.handle(Input::Key(Key::Tab, NONE));
        assert_eq!(s.hover_target(), Some(page));
        s.handle(Input::Key(Key::Tab, NONE));
        assert_eq!(s.hover_target(), Some(window));
        s.handle(Input::Key(Key::Tab, NONE));
        assert_eq!(s.hover_target(), Some(window), "it stops at the window");
        s.handle(Input::Key(Key::Tab, SHIFT));
        assert_eq!(s.hover_target(), Some(page));
        // Moving to another box starts again from the smallest.
        s.handle(Input::PointerMove(pt(600.0, 520.0)));
        s.handle(Input::PointerMove(pt(260.0, 270.0)));
        assert_eq!(s.hover_target(), Some(button));
        // A click selects what is offered.
        s.handle(Input::Key(Key::Tab, NONE));
        s.handle(Input::Key(Key::Tab, NONE));
        drag(&mut s, pt(260.0, 270.0), pt(260.0, 270.0));
        assert_eq!(s.selection(), Some(page));
    }

    #[test]
    fn the_page_of_a_full_screen_browser_is_offered_before_the_window() {
        // A maximised browser: the page is most of the window but not all of
        // it, and a layer the size of the whole window is not a part.
        let screen = Image::filled(800, 600, [32, 32, 32, 255]);
        let window = Rect::new(0.0, 0.0, 800.0, 560.0);
        let page = Rect::new(20.0, 40.0, 780.0, 520.0);
        let mut s = Session::new(
            vec![Frame::now(screen)],
            Rc::new(Fonts::empty()),
            vec![window],
            vec![Rect::new(0.0, 0.0, 800.0, 600.0)],
            Options::default(),
        );
        s.set_panes(vec![(window, page), (window, window)]);
        s.handle(Input::PointerMove(pt(400.0, 300.0)));
        assert_eq!(s.hover_target(), Some(page));
        s.handle(Input::Key(Key::Tab, NONE));
        assert_eq!(s.hover_target(), Some(window));
    }

    #[test]
    fn parts_of_other_windows_are_not_offered() {
        let screen = Image::filled(800, 600, [255, 255, 255, 255]);
        let front = Rect::new(0.0, 0.0, 400.0, 300.0);
        let back = Rect::new(0.0, 0.0, 800.0, 600.0);
        let mut s = Session::new(
            vec![Frame::now(screen)],
            Rc::new(Fonts::empty()),
            vec![front, back],
            vec![back],
            Options::default(),
        );
        s.set_panes(vec![(back, Rect::new(50.0, 50.0, 200.0, 150.0))]);
        s.handle(Input::PointerMove(pt(100.0, 100.0)));
        s.handle(Input::Key(Key::Tab, NONE));
        assert_eq!(s.hover_target(), Some(front));
    }

    fn quick() -> Session {
        let screen = Image::filled(800, 600, [255, 255, 255, 255]);
        Session::new(
            vec![Frame::now(screen)],
            Rc::new(Fonts::empty()),
            vec![Rect::new(100.0, 100.0, 300.0, 200.0)],
            vec![Rect::new(0.0, 0.0, 800.0, 600.0)],
            Options {
                quick: true,
                ..Options::default()
            },
        )
    }

    #[test]
    fn quickly_an_area_is_copied_the_moment_it_is_chosen() {
        let mut s = quick();
        let fx = drag(&mut s, pt(200.0, 150.0), pt(600.0, 450.0));
        assert!(
            matches!(&fx[..], [.., Effect::Copy(img), Effect::Close, _] | [.., Effect::Copy(img), Effect::Close] if img.width == 400),
            "{fx:?}"
        );
        // A click on a window copies the window.
        let mut s = quick();
        s.handle(Input::PointerMove(pt(150.0, 150.0)));
        let fx = drag(&mut s, pt(150.0, 150.0), pt(150.0, 150.0));
        assert!(fx.contains(&Effect::Close), "{fx:?}");
        // So does the whole monitor.
        let mut s = quick();
        assert!(key(&mut s, 'f').contains(&Effect::Close));
    }

    #[test]
    fn quickly_shift_or_a_tool_first_keeps_it_open_to_draw() {
        let mut s = quick();
        s.handle(Input::Mods(SHIFT));
        let fx = drag(&mut s, pt(200.0, 150.0), pt(600.0, 450.0));
        assert!(!fx.contains(&Effect::Close));
        assert!(s.selection().is_some());

        let mut s = quick();
        key(&mut s, 'a');
        assert!(s.notice().is_some(), "it says what to do next");
        let fx = drag(&mut s, pt(200.0, 150.0), pt(600.0, 450.0));
        assert!(!fx.contains(&Effect::Close));
        assert_eq!(s.tool(), Tool::Arrow);
        // Once open, choosing again does not copy.
        assert!(!s.quick());
    }

    #[test]
    fn quickly_k_first_makes_a_gif_of_the_area_chosen() {
        let mut s = quick();
        key(&mut s, 'k');
        let fx = drag(&mut s, pt(200.0, 150.0), pt(600.0, 450.0));
        assert!(
            fx.contains(&Effect::StartClip(Rect::new(200.0, 150.0, 400.0, 300.0))),
            "{fx:?}"
        );
        assert!(!fx.contains(&Effect::Close));
        // Escape before choosing forgets the request.
        let mut s = quick();
        key(&mut s, 'k');
        s.handle(Input::Key(Key::Escape, NONE));
        let fx = drag(&mut s, pt(200.0, 150.0), pt(600.0, 450.0));
        assert!(fx.contains(&Effect::Close), "copied as usual");
    }

    #[test]
    fn j_copies_before_and_after_side_by_side() {
        let mut s = recorded();
        key(&mut s, ',');
        let fx = key(&mut s, 'j');
        let [Effect::Copy(image), Effect::Close] = &fx[..] else {
            panic!("{fx:?}")
        };
        // The change is 120 x 60; with 40 px of room on every side, twice, plus the gap and the caption bar.
        assert_eq!((image.width, image.height), (2 * 200 + 12, 140 + 30));
        assert_eq!(
            key(&mut session(), 'j'),
            vec![Effect::Redraw],
            "nothing recorded"
        );
    }

    #[test]
    fn y_asks_for_a_scrolling_capture_of_the_selection() {
        let mut s = selected();
        assert_eq!(
            key(&mut s, 'y'),
            vec![
                Effect::Scroll(Rect::new(200.0, 150.0, 400.0, 300.0)),
                Effect::Close
            ]
        );
        assert!(key(&mut session(), 'y').is_empty());
    }

    #[test]
    fn saving_sends_what_is_needed_to_edit_again_and_a_guide_for_steps() {
        let mut s = selected();
        key(&mut s, 'n');
        drag(&mut s, pt(250.0, 200.0), pt(250.0, 200.0));
        drag(&mut s, pt(300.0, 200.0), pt(300.0, 200.0));
        let fx = s.handle(Input::Key(Key::Char('s'), CTRL));
        let [
            Effect::Source { original, items },
            Effect::Guide(2),
            Effect::Save(_),
            Effect::Close,
        ] = &fx[..]
        else {
            panic!("{fx:?}")
        };
        assert_eq!((original.width, original.height), (400, 300));
        assert_eq!(
            items[0].shape,
            Shape::Step {
                at: pt(50.0, 50.0),
                n: 1
            },
            "relative to the capture"
        );
        let mut plain = selected();
        let fx = plain.handle(Input::Key(Key::Char('s'), CTRL));
        assert!(
            matches!(
                &fx[..],
                [Effect::Source { .. }, Effect::Save(_), Effect::Close]
            ),
            "no guide without steps"
        );
        assert!(matches!(
            &plain.handle(Input::Key(Key::Enter, NONE))[..],
            [Effect::Copy(_), Effect::Close]
        ));
    }

    #[test]
    fn load_starts_from_an_earlier_capture() {
        let mut s = session();
        let item = Annotation {
            shape: Shape::Step {
                at: pt(10.0, 10.0),
                n: 1,
            },
            color: crate::theme::PALETTE[0],
            stroke: 3.0,
        };
        s.load(Rect::new(100.0, 100.0, 200.0, 100.0), vec![item.clone()]);
        assert_eq!(s.selection(), Some(Rect::new(100.0, 100.0, 200.0, 100.0)));
        assert_eq!(s.doc().items(), [item]);
        assert!(!s.selecting());
    }

    fn el(x: f32, y: f32, w: f32, h: f32, kind: ElementKind) -> Element {
        Element {
            rect: Rect::new(x, y, w, h),
            kind,
        }
    }

    fn plain_with(options: Options) -> Session {
        Session::new(
            vec![Frame::now(Image::filled(800, 600, [255, 255, 255, 255]))],
            Rc::new(Fonts::empty()),
            Vec::new(),
            vec![Rect::new(0.0, 0.0, 800.0, 600.0)],
            options,
        )
    }

    /// Oldest first, 1000 ms apart, the last one "now".
    fn session_of(images: Vec<Image>) -> Session {
        let n = images.len() as u32;
        let frames = images
            .into_iter()
            .enumerate()
            .map(|(i, image)| Frame {
                image: Arc::new(image),
                age_ms: (n - 1 - i as u32) * 1000,
            })
            .collect();
        Session::new(
            frames,
            Rc::new(Fonts::empty()),
            Vec::new(),
            vec![Rect::new(0.0, 0.0, 800.0, 600.0)],
            Options::default(),
        )
    }

    fn asks(fx: &[Effect]) -> bool {
        fx.iter().any(|e| matches!(e, Effect::FindElements(_)))
    }

    #[test]
    fn pointing_asks_for_elements_once_per_element() {
        let mut s = plain(800, 600);
        s.handle(Input::PointerMove(pt(10.0, 10.0)));
        let fx = s.handle(Input::PointerMove(pt(150.0, 120.0)));
        assert!(
            fx.contains(&Effect::FindElements(pt(150.0, 120.0))),
            "{fx:?}"
        );
        s.handle(Input::Elements {
            at: s.pointer_for_test(),
            chain: vec![el(100.0, 100.0, 120.0, 40.0, ElementKind::Control)],
        });
        let fx = s.handle(Input::PointerMove(pt(160.0, 125.0)));
        assert!(!asks(&fx), "inside the same element");
        let fx = s.handle(Input::PointerMove(pt(400.0, 300.0)));
        assert!(fx.contains(&Effect::FindElements(pt(400.0, 300.0))));
    }

    #[test]
    fn nothing_is_asked_with_snap_off_alt_held_a_selection_or_while_dragging() {
        let mut off = plain_with(Options {
            snap: false,
            ..Options::default()
        });
        assert!(!asks(&off.handle(Input::PointerMove(pt(150.0, 120.0)))));
        let mut alt = plain(800, 600);
        alt.handle(Input::Mods(Mods {
            alt: true,
            ..Mods::default()
        }));
        assert!(!asks(&alt.handle(Input::PointerMove(pt(150.0, 120.0)))));
        let mut chosen = plain(800, 600);
        drag(&mut chosen, pt(100.0, 100.0), pt(300.0, 300.0));
        assert!(!asks(&chosen.handle(Input::PointerMove(pt(500.0, 400.0)))));
        let mut dragging = plain(800, 600);
        dragging.handle(Input::PointerDown(pt(100.0, 100.0)));
        assert!(!asks(
            &dragging.handle(Input::PointerMove(pt(200.0, 200.0)))
        ));
    }

    #[test]
    fn a_shown_element_is_outlined_and_tab_steps_out() {
        let mut s = plain(800, 600); // white screen, no windows
        s.screen_mut_for_test()
            .fill_rect(Rect::new(80.0, 80.0, 300.0, 200.0), [235, 235, 235, 255]);
        s.screen_mut_for_test()
            .fill_rect(Rect::new(100.0, 100.0, 120.0, 40.0), [40, 90, 200, 255]);
        s.handle(Input::PointerMove(pt(150.0, 120.0)));
        s.handle(Input::Elements {
            at: s.pointer_for_test(),
            chain: vec![
                el(100.0, 100.0, 120.0, 40.0, ElementKind::Control),
                el(80.0, 80.0, 300.0, 200.0, ElementKind::Container),
            ],
        });
        assert_eq!(s.hover_target(), Some(Rect::new(100.0, 100.0, 120.0, 40.0)));
        s.handle(Input::Key(Key::Tab, NONE));
        assert_eq!(s.hover_target(), Some(Rect::new(80.0, 80.0, 300.0, 200.0)));
    }

    #[test]
    fn an_element_the_picture_does_not_show_is_ignored() {
        let mut s = plain(800, 600);
        s.screen_mut_for_test()
            .fill_rect(Rect::new(100.0, 100.0, 120.0, 40.0), [40, 90, 200, 255]);
        s.handle(Input::PointerMove(pt(150.0, 120.0)));
        // A closed menu: the live window says there is a list here, the
        // picture shows the button.
        s.handle(Input::Elements {
            at: s.pointer_for_test(),
            chain: vec![el(130.0, 90.0, 200.0, 300.0, ElementKind::Container)],
        });
        assert_eq!(s.hover_target(), Some(Rect::new(100.0, 100.0, 120.0, 40.0)));
    }

    #[test]
    fn elements_serve_only_the_newest_frame() {
        // Older frame: a box. Newest: the same box inside a larger panel.
        // The answer names the panel.
        let mut older = Image::filled(800, 600, [255, 255, 255, 255]);
        older.fill_rect(Rect::new(300.0, 200.0, 120.0, 60.0), [20, 20, 20, 255]);
        let mut newest = older.clone();
        newest.fill_rect(Rect::new(250.0, 150.0, 300.0, 200.0), [230, 230, 230, 255]);
        newest.fill_rect(Rect::new(300.0, 200.0, 120.0, 60.0), [20, 20, 20, 255]);
        let mut s = session_of(vec![older, newest]);
        let panel = Rect::new(250.0, 150.0, 300.0, 200.0);
        s.handle(Input::PointerMove(pt(500.0, 330.0))); // on the panel, off the box
        s.handle(Input::Elements {
            at: s.pointer_for_test(),
            chain: vec![el(250.0, 150.0, 300.0, 200.0, ElementKind::Container)],
        });
        assert_eq!(s.hover_target(), Some(panel));
        s.handle(Input::Wheel(1.0)); // back in time: the panel is not there
        assert_ne!(s.hover_target(), Some(panel));
        let fx = s.handle(Input::PointerMove(pt(510.0, 330.0)));
        assert!(!asks(&fx), "nothing asked while rewound");
        s.handle(Input::Wheel(-1.0));
        assert_eq!(s.hover_target(), Some(panel));
    }

    #[test]
    fn an_answer_for_a_point_left_behind_outlines_only_what_holds_the_pointer() {
        let mut s = plain(800, 600);
        s.screen_mut_for_test()
            .fill_rect(Rect::new(100.0, 100.0, 120.0, 40.0), [40, 90, 200, 255]);
        s.screen_mut_for_test()
            .fill_rect(Rect::new(400.0, 300.0, 100.0, 50.0), [200, 60, 60, 255]);
        s.handle(Input::PointerMove(pt(150.0, 120.0)));
        s.handle(Input::PointerMove(pt(450.0, 320.0)));
        s.handle(Input::Elements {
            at: s.pointer_for_test(),
            chain: vec![el(100.0, 100.0, 120.0, 40.0, ElementKind::Control)],
        });
        assert_eq!(s.hover_target(), Some(Rect::new(400.0, 300.0, 100.0, 50.0)));
    }

    #[test]
    fn dragging_prefers_the_edges_of_known_elements() {
        let mut s = plain(800, 600);
        // A light box (visible, so it is verified) and a darker, longer line
        // 6 px right of it: the edge search alone would take the line.
        s.screen_mut_for_test()
            .fill_rect(Rect::new(100.0, 100.0, 200.0, 100.0), [200, 200, 200, 255]);
        s.screen_mut_for_test()
            .fill_rect(Rect::new(306.0, 60.0, 2.0, 200.0), [20, 20, 20, 255]);
        s.handle(Input::PointerMove(pt(150.0, 150.0)));
        s.handle(Input::Elements {
            at: s.pointer_for_test(),
            chain: vec![el(100.0, 100.0, 200.0, 100.0, ElementKind::Container)],
        });
        drag(&mut s, pt(92.0, 92.0), pt(303.0, 205.0));
        let sel = s.selection().unwrap();
        assert_eq!(sel.right(), 300.0, "{sel:?}");
    }

    fn with_windows(windows: Vec<Rect>) -> Session {
        Session::new(
            vec![Frame::now(Image::filled(800, 600, [255, 255, 255, 255]))],
            Rc::new(Fonts::empty()),
            windows,
            vec![Rect::new(0.0, 0.0, 800.0, 600.0)],
            Options::default(),
        )
    }

    #[test]
    fn another_window_under_the_pointer_is_asked_about() {
        let front = Rect::new(100.0, 100.0, 300.0, 200.0);
        let back = Rect::new(0.0, 0.0, 800.0, 600.0);
        let mut s = with_windows(vec![front, back]);
        s.handle(Input::PointerMove(pt(50.0, 50.0)));
        // The window behind answers with something covering the front one.
        s.handle(Input::Elements {
            at: s.pointer_for_test(),
            chain: vec![el(0.0, 40.0, 800.0, 400.0, ElementKind::Container)],
        });
        let fx = s.handle(Input::PointerMove(pt(150.0, 150.0)));
        assert!(
            fx.contains(&Effect::FindElements(pt(150.0, 150.0))),
            "{fx:?}"
        );
    }

    #[test]
    fn an_answer_as_large_as_its_window_is_asked_again_further_on() {
        let window = Rect::new(0.0, 0.0, 800.0, 600.0);
        let mut s = with_windows(vec![window]);
        s.handle(Input::PointerMove(pt(100.0, 100.0)));
        s.handle(Input::Elements {
            at: s.pointer_for_test(),
            chain: vec![el(0.0, 0.0, 800.0, 600.0, ElementKind::Container)],
        });
        assert!(
            !asks(&s.handle(Input::PointerMove(pt(110.0, 100.0)))),
            "a few pixels on"
        );
        assert!(
            asks(&s.handle(Input::PointerMove(pt(160.0, 100.0)))),
            "further on"
        );
    }

    #[test]
    fn moving_onto_a_thing_works_out_only_the_thing_itself() {
        // What encloses it is found only when Tab asks for it: on a large
        // screen that search takes far longer than a pointer move may.
        let mut s = plain(800, 600);
        let panel = Rect::new(50.0, 50.0, 500.0, 300.0);
        let button = Rect::new(100.0, 100.0, 120.0, 40.0);
        s.screen_mut_for_test()
            .fill_rect(panel, [230, 230, 230, 255]);
        s.screen_mut_for_test()
            .fill_rect(button, [40, 90, 200, 255]);
        s.handle(Input::PointerMove(pt(150.0, 120.0)));
        assert_eq!(s.pixel_steps_for_test(), 1);
        assert_eq!(s.hover_target(), Some(button));
        s.handle(Input::Key(Key::Tab, NONE));
        assert_eq!(s.hover_target(), Some(panel));
    }

    #[test]
    fn over_an_open_menu_the_pixels_decide_and_nothing_is_asked() {
        // A menu open when the screen froze: not a window Windows can be
        // asked about, and the page behind it must not be outlined.
        let mut s = plain(800, 600);
        let menu = Rect::new(300.0, 200.0, 200.0, 150.0);
        let item = Rect::new(310.0, 210.0, 180.0, 24.0);
        s.screen_mut_for_test()
            .fill_rect(menu, [235, 235, 235, 255]);
        s.screen_mut_for_test().fill_rect(item, [40, 90, 200, 255]);
        s.set_covers(vec![menu]);
        s.handle(Input::PointerMove(pt(100.0, 100.0)));
        s.handle(Input::Elements {
            at: pt(100.0, 100.0),
            chain: vec![el(0.0, 0.0, 800.0, 600.0, ElementKind::Document)],
        });
        let fx = s.handle(Input::PointerMove(pt(320.0, 220.0)));
        assert!(!asks(&fx), "{fx:?}");
        assert_eq!(s.hover_target(), Some(item));
    }

    #[test]
    fn an_answer_from_the_window_behind_is_not_used_over_the_one_in_front() {
        let front = Rect::new(100.0, 100.0, 300.0, 200.0);
        let back = Rect::new(0.0, 0.0, 800.0, 600.0);
        let mut s = with_windows(vec![front, back]);
        let page = Rect::new(0.0, 40.0, 800.0, 400.0);
        let button = Rect::new(150.0, 150.0, 100.0, 40.0);
        s.screen_mut_for_test()
            .fill_rect(page, [235, 235, 235, 255]);
        s.screen_mut_for_test()
            .fill_rect(front, [255, 255, 255, 255]);
        s.screen_mut_for_test()
            .fill_rect(button, [40, 90, 200, 255]);
        s.handle(Input::PointerMove(pt(50.0, 50.0)));
        s.handle(Input::PointerMove(pt(180.0, 170.0)));
        // The answer about the window behind arrives late.
        s.handle(Input::Elements {
            at: pt(50.0, 50.0),
            chain: vec![el(0.0, 40.0, 800.0, 400.0, ElementKind::Document)],
        });
        assert_eq!(s.hover_target(), Some(button));
    }

    #[test]
    fn moving_to_a_sibling_outlines_it_not_the_parent() {
        let mut s = plain(800, 600);
        let toolbar = Rect::new(90.0, 90.0, 400.0, 50.0);
        let a = Rect::new(100.0, 100.0, 80.0, 30.0);
        let b = Rect::new(200.0, 100.0, 80.0, 30.0);
        s.screen_mut_for_test()
            .fill_rect(toolbar, [235, 235, 235, 255]);
        s.screen_mut_for_test().fill_rect(a, [40, 90, 200, 255]);
        s.screen_mut_for_test().fill_rect(b, [40, 90, 200, 255]);
        s.handle(Input::PointerMove(pt(120.0, 110.0)));
        s.handle(Input::Elements {
            at: pt(120.0, 110.0),
            chain: vec![
                el(100.0, 100.0, 80.0, 30.0, ElementKind::Control),
                el(90.0, 90.0, 400.0, 50.0, ElementKind::Container),
            ],
        });
        assert_eq!(s.hover_target(), Some(a));
        // On to the next button, before its own answer comes.
        s.handle(Input::PointerMove(pt(220.0, 110.0)));
        assert_eq!(s.hover_target(), Some(b));
    }

    #[test]
    fn a_window_that_answers_nothing_is_not_asked_again() {
        let window = Rect::new(0.0, 0.0, 800.0, 600.0);
        let mut s = with_windows(vec![window]);
        s.handle(Input::PointerMove(pt(100.0, 100.0)));
        s.handle(Input::Elements {
            at: pt(100.0, 100.0),
            chain: Vec::new(),
        });
        assert!(!asks(&s.handle(Input::PointerMove(pt(400.0, 300.0)))));
    }

    #[test]
    fn seven_picks_the_custom_ink() {
        let mut s = plain_with(Options {
            custom: [10, 20, 30],
            ..Options::default()
        });
        key(&mut s, '7');
        assert_eq!((s.color(), s.ink()), (6, [10, 20, 30]));
        key(&mut s, '2');
        assert_eq!(s.ink(), theme::PALETTE[1]);
    }

    #[test]
    fn prefs_keep_the_custom_ink() {
        let s = plain_with(Options {
            custom: [10, 20, 30],
            ..Options::default()
        });
        assert_eq!(s.prefs().custom, [10, 20, 30]);
    }

    #[test]
    fn r_again_switches_the_box_to_filled_and_back() {
        let mut s = selected();
        key(&mut s, 'r');
        assert!(!s.filled());
        key(&mut s, 'r');
        assert!(s.filled());
        drag(&mut s, pt(250.0, 200.0), pt(350.0, 260.0));
        assert!(matches!(
            s.doc().items()[0].shape,
            Shape::Rect { filled: true, .. }
        ));
        key(&mut s, 'r');
        assert!(!s.filled());
    }

    #[test]
    fn prefs_keep_the_filled_switch() {
        let mut s = selected();
        key(&mut s, 'r');
        key(&mut s, 'r');
        assert!(s.prefs().filled);
        let again = plain_with(Options {
            filled: true,
            ..Options::default()
        });
        assert!(again.filled());
    }

    fn ink_cell(s: &Session) -> Rect {
        let layout = s.strip().unwrap();
        layout
            .cells
            .iter()
            .find(|(i, _)| *i == StripItem::Color)
            .map(|(_, r)| *r)
            .unwrap()
    }

    #[test]
    fn the_ink_dot_opens_the_panel_and_a_swatch_sets_the_ink() {
        let mut s = selected();
        let dot = ink_cell(&s);
        drag(&mut s, dot.center(), dot.center());
        let panel = s.panel().expect("the panel is open");
        drag(
            &mut s,
            panel.swatches[3].center(),
            panel.swatches[3].center(),
        );
        assert_eq!(s.color(), 3);
        assert!(s.panel().is_some(), "it stays open to try another");
        drag(&mut s, panel.filled.center(), panel.filled.center());
        assert!(s.filled());
        s.handle(Input::Key(Key::Escape, NONE));
        assert!(s.panel().is_none());
        assert!(s.selection().is_some(), "Esc closes the panel only");
        assert!(
            s.doc().items().is_empty(),
            "clicks on the panel draw nothing"
        );
    }

    #[test]
    fn the_eyedropper_takes_the_colour_under_the_click_and_draws_nothing() {
        let mut s = selected();
        s.screen_mut_for_test()
            .fill_rect(Rect::new(300.0, 200.0, 40.0, 40.0), [12, 200, 99, 255]);
        key(&mut s, 'i');
        assert!(s.picking());
        drag(&mut s, pt(320.0, 220.0), pt(320.0, 220.0));
        assert_eq!((s.color(), s.ink()), (6, [12, 200, 99]));
        assert!(s.doc().items().is_empty() && !s.picking());
    }

    #[test]
    fn the_eyedropper_reads_the_frame_shown() {
        let mut s = recorded();
        s.handle(Input::Wheel(1.0)); // the frame with the dark box
        key(&mut s, 'i');
        drag(&mut s, pt(350.0, 220.0), pt(350.0, 220.0));
        assert_eq!(s.ink(), [20, 20, 20]);
    }

    #[test]
    fn typing_a_hex_code_sets_the_ink() {
        let mut s = selected();
        s.handle(Input::Text("#".into()));
        assert_eq!(s.hex_typed(), Some(""));
        s.handle(Input::Text("00ff00".into()));
        s.handle(Input::Key(Key::Enter, NONE));
        assert_eq!((s.color(), s.ink()), (6, [0, 255, 0]));
        assert!(s.panel().is_none());
        assert!(
            s.selection().is_some(),
            "Enter set the colour, it did not copy"
        );
    }

    #[test]
    fn an_unfinished_hex_code_changes_nothing() {
        let mut s = selected();
        let before = s.ink();
        s.handle(Input::Text("#".into()));
        s.handle(Input::Text("00f".into()));
        s.handle(Input::Key(Key::Escape, NONE));
        assert_eq!(s.ink(), before);
        assert!(s.panel().is_none() && s.selection().is_some());
    }

    #[test]
    fn letters_of_a_hex_code_do_not_switch_tools() {
        let mut s = selected();
        s.handle(Input::Text("#".into()));
        let fx = s.handle(Input::Key(Key::Char('f'), NONE));
        assert!(!fx.contains(&Effect::Close));
        assert_eq!(s.tool(), Tool::Select);
        assert_eq!(s.selection(), Some(Rect::new(200.0, 150.0, 400.0, 300.0)));
    }

    #[test]
    fn a_digit_with_shift_is_not_an_ink() {
        // `#` is Shift+3 (or AltGr+3): the 3 must not pick the third ink.
        let mut s = selected();
        s.handle(Input::Key(Key::Char('3'), SHIFT));
        assert_eq!(s.color(), 0);
    }

    fn saved(fx: &[Effect]) -> (Image, Vec<Annotation>, Image) {
        let (original, items) = fx
            .iter()
            .find_map(|e| match e {
                Effect::Source { original, items } => Some((original.clone(), items.clone())),
                _ => None,
            })
            .expect("a source for the saved file");
        let image = fx
            .iter()
            .find_map(|e| match e {
                Effect::Save(image) => Some(image.clone()),
                _ => None,
            })
            .expect("a saved picture");
        (original, items, image)
    }

    #[test]
    fn a_saved_capture_keeps_no_trace_of_what_was_censored() {
        let mut s = selected(); // 400x300 at (200,150)
        s.screen_mut_for_test()
            .fill_rect(Rect::new(250.0, 200.0, 100.0, 40.0), [200, 30, 30, 255]); // the secret
        key(&mut s, 'r');
        key(&mut s, 'r'); // filled
        drag(&mut s, pt(240.0, 190.0), pt(360.0, 250.0));
        key(&mut s, 'a');
        drag(&mut s, pt(450.0, 400.0), pt(500.0, 420.0)); // kept editable
        let fx = s.handle(Input::Key(Key::Char('s'), CTRL));
        let (original, items, _) = saved(&fx);
        for y in 50..90 {
            for x in 50..150 {
                assert_ne!(&original.pixel(x, y)[..3], &[200, 30, 30], "{x},{y}");
            }
        }
        assert_eq!(items.len(), 1);
        assert!(matches!(items[0].shape, Shape::Arrow { .. }));
    }

    #[test]
    fn a_saved_capture_keeps_a_blur_as_blurred_as_the_picture() {
        let mut s = selected();
        for x in (250..350).step_by(4) {
            s.screen_mut_for_test()
                .fill_rect(Rect::new(x as f32, 200.0, 2.0, 40.0), [20, 20, 20, 255]);
        }
        key(&mut s, 'b');
        drag(&mut s, pt(240.0, 190.0), pt(360.0, 250.0));
        let fx = s.handle(Input::Key(Key::Char('s'), CTRL));
        let (original, items, picture) = saved(&fx);
        assert!(items.is_empty(), "{items:?}");
        for y in 40..100 {
            for x in 40..160 {
                assert_eq!(original.pixel(x, y), picture.pixel(x, y), "{x},{y}");
            }
        }
    }

    fn filled_box_over(s: &mut Session, from: Point, to: Point) {
        key(s, 'r');
        key(s, 'r');
        drag(s, from, to);
    }

    // I3
    #[test]
    fn a_double_click_on_the_panel_does_nothing_more() {
        let mut s = selected();
        let dot = ink_cell(&s);
        drag(&mut s, dot.center(), dot.center());
        let panel = s.panel().unwrap();
        let fx = s.handle(Input::DoubleClick(panel.swatches[2].center()));
        assert!(fx.is_empty(), "{fx:?}");
        key(&mut s, 'i');
        let fx = s.handle(Input::DoubleClick(pt(300.0, 300.0)));
        assert!(fx.is_empty(), "{fx:?}");
    }

    // I4
    #[test]
    fn a_right_click_closes_the_panel_and_the_eyedropper_first() {
        let mut s = selected();
        let dot = ink_cell(&s);
        drag(&mut s, dot.center(), dot.center());
        let fx = s.handle(Input::SecondaryDown);
        assert!(!fx.contains(&Effect::Close));
        assert!(s.panel().is_none() && s.selection().is_some());
        s.handle(Input::Text("#".into()));
        s.handle(Input::SecondaryDown);
        assert!(s.hex_typed().is_none() && s.selection().is_some());
        key(&mut s, 'i');
        s.handle(Input::SecondaryDown);
        assert!(!s.picking() && s.selection().is_some());
    }

    // I5
    #[test]
    fn copied_text_is_read_from_the_picture_as_it_is_censored() {
        let mut s = selected(); // 400x300 at (200,150)
        s.screen_mut_for_test()
            .fill_rect(Rect::new(250.0, 200.0, 100.0, 40.0), [20, 20, 20, 255]);
        filled_box_over(&mut s, pt(240.0, 190.0), pt(360.0, 250.0));
        let fx = key(&mut s, 'x');
        let Some(Effect::ExtractText(image)) = fx.first() else {
            panic!("{fx:?}");
        };
        // The box is the ink (red by default), the dark secret is gone.
        assert_eq!(&image.pixel(100, 70)[..3], &theme::PALETTE[0]);
    }

    // I6
    #[test]
    fn the_before_after_picture_keeps_censors() {
        let blank = Image::filled(800, 600, [255, 255, 255, 255]);
        let mut secret = blank.clone();
        secret.fill_rect(Rect::new(300.0, 200.0, 120.0, 60.0), [20, 20, 20, 255]);
        let mut s = session_of(vec![blank, secret]);
        drag(&mut s, pt(250.0, 150.0), pt(500.0, 320.0));
        filled_box_over(&mut s, pt(290.0, 190.0), pt(430.0, 270.0));
        let fx = key(&mut s, 'j');
        let Some(Effect::Copy(image)) = fx.first() else {
            panic!("{fx:?}");
        };
        let dark = image
            .rgba
            .chunks_exact(4)
            .filter(|p| p[..3] == [20, 20, 20])
            .count();
        assert_eq!(dark, 0, "the secret shows in the before/after picture");
    }

    // I7
    #[test]
    fn drawings_beneath_a_censor_do_not_stay_in_the_saved_file() {
        let mut s = selected();
        key(&mut s, 'a');
        drag(&mut s, pt(250.0, 200.0), pt(350.0, 230.0)); // under the box
        filled_box_over(&mut s, pt(240.0, 190.0), pt(360.0, 250.0));
        key(&mut s, 'a');
        drag(&mut s, pt(450.0, 400.0), pt(500.0, 420.0)); // after it
        let fx = s.handle(Input::Key(Key::Char('s'), CTRL));
        let (original, items, _) = saved(&fx);
        assert_eq!(items.len(), 1, "{items:?}");
        assert!(matches!(items[0].shape, Shape::Arrow { from, .. } if from.x > 200.0));
        // The box is burned in, covering the first arrow.
        assert_eq!(&original.pixel(100, 60)[..3], &theme::PALETTE[0]);
    }
}
