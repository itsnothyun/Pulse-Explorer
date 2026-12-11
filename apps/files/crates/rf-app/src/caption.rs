//! The title bar of our own windows and its caption buttons (minimize, maximize / restore, close), drawn the Windows 11 way.
//!
//! Why not `gpui_kit::component::TitleBar`: its buttons are 34 px squares coloured from the component library's theme (not this
//! app's palette), switch colour in one frame, and look the same whether the window is active or not. Windows 11 draws them
//! 46 px wide over the whole height of the bar, fades the fill in and out, turns close red with a white glyph, and greys the
//! glyphs of a window in the background.
//!
//! The buttons tell the platform layer which caption button they are (`window_control_area`): it answers `WM_NCHITTEST` with
//! `HTMINBUTTON`, `HTMAXBUTTON` or `HTCLOSE`, so Windows acts on the click and shows Snap Layouts while the pointer rests on
//! maximize. The rest of the bar answers `HTCAPTION`: Windows moves the window, and a double click maximizes or restores it.

use std::time::{Duration, Instant};

use gpui_kit::component::h_flex;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::theme::Palette;

/// Width of a caption button (Windows 11's own).
pub const BUTTON_W: Pixels = px(46.);
/// The fill fades in this fast as the pointer arrives...
const FADE_IN: Duration = Duration::from_millis(100);
/// ...and out this fast as it leaves (Windows lets go a little slower than it lights up).
const FADE_OUT: Duration = Duration::from_millis(150);
/// The red of a hovered close button (Windows 11's caption close, the same in light and dark).
const CLOSE_RED: u32 = 0xC42B1C;

/// A title bar: its children on the left over a drag area, the caption buttons on the right.
#[derive(IntoElement)]
pub struct TitleBar {
    style: StyleRefinement,
    children: Vec<AnyElement>,
    palette: Palette,
    /// The bar lies over dark content whatever the theme (the media viewers' overlay bar): white glyphs.
    on_dark: bool,
}

impl TitleBar {
    pub fn new(palette: Palette) -> Self {
        Self { style: StyleRefinement::default(), children: Vec::new(), palette, on_dark: false }
    }

    /// The window options a window with this bar opens with (no system title bar; the app draws it).
    pub fn window_options() -> WindowOptions {
        gpui_kit::component::TitleBar::window_options()
    }

    pub fn on_dark(mut self, on_dark: bool) -> Self {
        self.on_dark = on_dark;
        self
    }
}

impl Styled for TitleBar {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl ParentElement for TitleBar {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for TitleBar {
    fn render(self, window: &mut Window, _: &mut App) -> impl IntoElement {
        let fullscreen = window.is_fullscreen();
        let mut bar = div()
            .id("title-bar")
            .flex()
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .pl(px(12.));
        // the caller's height, colours and padding over the base
        bar.style().refine(&self.style);
        bar.child(
            h_flex()
                .id("title-bar-drag")
                .h_full()
                .flex_1()
                .min_w_0()
                .justify_between()
                .window_control_area(WindowControlArea::Drag)
                .when(fullscreen, |d| d.pl_3())
                .children(self.children),
        )
        .when(!fullscreen, |b| b.child(CaptionButtons { palette: self.palette, on_dark: self.on_dark }))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Minimize,
    Maximize,
    Restore,
    Close,
}

impl Kind {
    fn id(self) -> &'static str {
        match self {
            Kind::Minimize => "caption-minimize",
            // one id for both faces of the middle button, so its hover survives the window being maximized under the pointer
            Kind::Maximize | Kind::Restore => "caption-maximize",
            Kind::Close => "caption-close",
        }
    }

    /// Segoe Fluent Icons / Segoe MDL2 Assets code point (the glyphs Windows' own caption buttons use).
    fn glyph(self) -> &'static str {
        match self {
            Kind::Minimize => "\u{E921}",
            Kind::Maximize => "\u{E922}",
            Kind::Restore => "\u{E923}",
            Kind::Close => "\u{E8BB}",
        }
    }

    fn area(self) -> WindowControlArea {
        match self {
            Kind::Minimize => WindowControlArea::Min,
            Kind::Maximize | Kind::Restore => WindowControlArea::Max,
            Kind::Close => WindowControlArea::Close,
        }
    }
}

/// The icon font: Segoe Fluent Icons from Windows 11 on, Segoe MDL2 Assets (same code points) before.
fn icon_font() -> &'static str {
    let build = rf_win::osver::build();
    if build == 0 || build >= 22000 { "Segoe Fluent Icons" } else { "Segoe MDL2 Assets" }
}

/// The colours of one button in each of its states.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Look {
    pub glyph: Hsla,
    pub hover_bg: Hsla,
    pub hover_glyph: Hsla,
    pub pressed_bg: Hsla,
    pub pressed_glyph: Hsla,
}

/// What a button looks like. `active`: the window is in front (a window behind others greys its glyphs, as Windows does).
pub fn look(kind: Kind, p: &Palette, on_dark: bool, active: bool) -> Look {
    let dark = p.dark || on_dark;
    let base = if on_dark { hsla(0., 0., 1., 1.) } else { p.text };
    let glyph = if active { base } else { base.opacity(if dark { 0.45 } else { 0.40 }) };
    if kind == Kind::Close {
        let red: Hsla = rgb(CLOSE_RED).into();
        let white = hsla(0., 0., 1., 1.);
        return Look { glyph, hover_bg: red, hover_glyph: white, pressed_bg: red.opacity(0.9), pressed_glyph: white.opacity(0.7) };
    }
    // the app's own subtle fills (the tabs and buttons beside them use the same); over dark content a white wash whatever the theme
    let (hover_bg, pressed_bg) = if on_dark { (hsla(0., 0., 1., 0.10), hsla(0., 0., 1., 0.16)) } else { (p.hover, p.pressed) };
    // the glyph of a hovered button is full strength even in a window in the background, as on Windows
    Look { glyph, hover_bg, hover_glyph: base, pressed_bg, pressed_glyph: base.opacity(0.8) }
}

/// The hover fade of one button: how far its fill is lit, 0 to 1, at any moment.
#[derive(Clone, Copy, Debug, Default)]
pub struct Fade {
    hovered: bool,
    /// The level when `hovered` last changed, and when.
    from: f32,
    since: Option<Instant>,
}

impl Fade {
    fn duration(&self) -> Duration {
        if self.hovered { FADE_IN } else { FADE_OUT }
    }

    /// The level at `now`: eased from where it was when the pointer came or went towards 1 or 0. Without motion it jumps.
    pub fn level(&self, now: Instant, motion: bool) -> f32 {
        let to = if self.hovered { 1. } else { 0. };
        let Some(since) = self.since.filter(|_| motion) else { return to };
        let t = (now.saturating_duration_since(since).as_secs_f32() / self.duration().as_secs_f32()).clamp(0., 1.);
        // ease out: quick to answer, soft to settle
        let e = 1. - (1. - t) * (1. - t);
        self.from + (to - self.from) * e
    }

    /// Still moving at `now`.
    pub fn moving(&self, now: Instant, motion: bool) -> bool {
        motion && self.since.is_some_and(|s| now.saturating_duration_since(s) < self.duration())
    }

    /// The pointer came (`true`) or went: the fade turns round from wherever it is.
    pub fn set(&mut self, hovered: bool, now: Instant, motion: bool) {
        if hovered == self.hovered {
            return;
        }
        self.from = self.level(now, motion);
        self.hovered = hovered;
        self.since = Some(now);
    }
}

/// The hover of the three buttons, worked out from where the pointer is rather than from GPUI's per-element hover.
///
/// WHY: the buttons are non-client areas (`WM_NCHITTEST` answers `HTMINBUTTON` / `HTMAXBUTTON` / `HTCLOSE`), and GPUI's hover
/// of an element there goes wrong in two ways. Coming from the window's content onto a button, Windows sends the client area's
/// `WM_MOUSELEAVE` only after the first move over the button, GPUI takes it for leaving the window and the fill went out under a
/// pointer that had stopped on the button. And a press on a button followed by a release elsewhere left the element "hovered"
/// for good: close stayed red, and the next button the pointer rested on did not light up. Here every move says which button
/// is under the pointer, a leave of the window asks Windows where the pointer really is, and while one is lit a light check
/// every [`POLL`] puts it out once the pointer has gone (no move is sent to a window the pointer has left).
#[derive(Default)]
pub struct Strip {
    fades: [Fade; 3],
    /// Where each button was last painted, in window coordinates.
    bounds: [Option<Bounds<Pixels>>; 3],
    polling: bool,
}

const POLL: Duration = Duration::from_millis(100);

impl Strip {
    /// The pointer is at `at` (None: not over this window): each button lights or goes out. Whether anything changed.
    pub fn point(&mut self, at: Option<Point<Pixels>>, now: Instant, motion: bool) -> bool {
        let mut changed = false;
        for (fade, bounds) in self.fades.iter_mut().zip(self.bounds) {
            let over = at.zip(bounds).is_some_and(|(p, b)| b.contains(&p));
            if over != fade.hovered {
                fade.set(over, now, motion);
                changed = true;
            }
        }
        changed
    }

    fn any_hovered(&self) -> bool {
        self.fades.iter().any(|f| f.hovered)
    }
}

/// Where the pointer is right now in the window's coordinates, asked of Windows (None: not known).
fn real_pointer(window: &Window) -> Option<Point<Pixels>> {
    let hwnd = crate::look::window::hwnd_of(window);
    let s = window.scale_factor();
    rf_win::window::cursor_in_client(hwnd).map(|(x, y)| point(px(x as f32 / s), px(y as f32 / s)))
}

fn track(strip: &Entity<Strip>, at: Option<Point<Pixels>>, window: &mut Window, cx: &mut App) {
    let motion = crate::settings::animations();
    let (changed, lit) = strip.update(cx, |st, _| (st.point(at, Instant::now(), motion), st.any_hovered()));
    if changed {
        strip.update(cx, |_, cx| cx.notify());
    }
    if lit && !strip.read(cx).polling {
        strip.update(cx, |st, _| st.polling = true);
        let strip = strip.clone();
        window
            .spawn(cx, async move |cx| {
                loop {
                    cx.background_executor().timer(POLL).await;
                    let done = cx.update(|window, cx| {
                        let at = real_pointer(window);
                        let motion = crate::settings::animations();
                        let (changed, lit) = strip.update(cx, |st, _| (st.point(at, Instant::now(), motion), st.any_hovered()));
                        if changed {
                            strip.update(cx, |_, cx| cx.notify());
                        }
                        if !lit {
                            strip.update(cx, |st, _| st.polling = false);
                        }
                        !lit
                    });
                    if done.unwrap_or(true) {
                        break;
                    }
                }
            })
            .detach();
    }
}

fn mix(a: Hsla, b: Hsla, t: f32) -> Hsla {
    let (a, b) = (a.to_rgb(), b.to_rgb());
    let l = |x: f32, y: f32| x + (y - x) * t;
    Rgba { r: l(a.r, b.r), g: l(a.g, b.g), b: l(a.b, b.b), a: l(a.a, b.a) }.into()
}

#[derive(IntoElement)]
struct CaptionButtons {
    palette: Palette,
    on_dark: bool,
}

impl RenderOnce for CaptionButtons {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let supported = window.window_controls();
        let middle = if window.is_maximized() { Kind::Restore } else { Kind::Maximize };
        // (a slot per place: minimize, the middle button, close)
        let kinds = [supported.minimize.then_some((0, Kind::Minimize)), supported.maximize.then_some((1, middle)), Some((2, Kind::Close))];
        let active = window.is_window_active();
        let motion = crate::settings::animations();
        let now = Instant::now();
        let font = icon_font();
        let strip = window.use_keyed_state("caption-strip", cx, |_, _| Strip::default());
        if strip.read(cx).fades.iter().any(|f| f.moving(now, motion)) {
            window.request_animation_frame();
        }
        let listen = strip.clone();
        h_flex()
            .id("caption-buttons")
            .relative()
            .h_full()
            .flex_shrink_0()
            .items_stretch()
            // the window-wide listeners, registered while painting
            .child(
                canvas(
                    |_, _, _| (),
                    move |_, _, window, _| {
                        let s = listen.clone();
                        window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                            if phase == DispatchPhase::Bubble {
                                track(&s, Some(ev.position), window, cx);
                            }
                        });
                        let s = listen.clone();
                        window.on_mouse_event(move |_: &MouseExitEvent, phase, window, cx| {
                            if phase == DispatchPhase::Bubble {
                                let at = real_pointer(window);
                                track(&s, at, window, cx);
                            }
                        });
                    },
                )
                .absolute()
                .size_full(),
            )
            .children(kinds.into_iter().flatten().map(|(slot, kind)| {
                let f = strip.read(cx).fades[slot];
                let lit = f.level(now, motion);
                let lk = look(kind, &self.palette, self.on_dark, active);
                let clear = lk.hover_bg.opacity(0.);
                let measure = strip.clone();
                div()
                    .id(kind.id())
                    .relative()
                    .w(BUTTON_W)
                    .h_full()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(mix(clear, lk.hover_bg, lit))
                    .text_color(mix(lk.glyph, lk.hover_glyph, lit))
                    .active(|s| s.bg(lk.pressed_bg).text_color(lk.pressed_glyph))
                    .window_control_area(kind.area())
                    .child(canvas(move |b, _, cx| measure.update(cx, |st, _| st.bounds[slot] = Some(b)), |_, _, _, _| {}).absolute().size_full())
                    .child(div().font_family(font).text_size(px(10.)).line_height(px(10.)).child(kind.glyph()))
            }))
    }
}

#[cfg(test)]
mod tests {
    // (not `super::*`: the glob of gpui_kit brings GPUI's own `test` attribute, which would replace the standard one)
    use super::{CLOSE_RED, FADE_IN, FADE_OUT, Fade, Kind, Strip, look};
    use crate::theme::Palette;
    use gpui_kit::{Bounds, Hsla, hsla, point, px, rgb, size};
    use std::time::Instant;

    #[test]
    fn the_fade_rises_then_settles_and_turns_round_from_where_it_is() {
        let t0 = Instant::now();
        let mut f = Fade::default();
        assert_eq!(f.level(t0, true), 0.);
        f.set(true, t0, true);
        let mid = f.level(t0 + FADE_IN / 2, true);
        assert!(mid > 0.5 && mid < 1., "eased out, past halfway at half time: {mid}");
        assert!(f.moving(t0 + FADE_IN / 2, true));
        assert_eq!(f.level(t0 + FADE_IN, true), 1.);
        assert!(!f.moving(t0 + FADE_IN, true));
        // the pointer leaves halfway through the fade in: the fade out starts from the level reached, not from 1
        let mut g = Fade::default();
        g.set(true, t0, true);
        let at = t0 + FADE_IN / 2;
        let reached = g.level(at, true);
        g.set(false, at, true);
        assert!((g.level(at, true) - reached).abs() < 1e-6);
        assert_eq!(g.level(at + FADE_OUT, true), 0.);
    }

    #[test]
    fn without_motion_the_fill_switches_at_once() {
        let t0 = Instant::now();
        let mut f = Fade::default();
        f.set(true, t0, false);
        assert_eq!(f.level(t0, false), 1.);
        assert!(!f.moving(t0, false));
        f.set(false, t0, false);
        assert_eq!(f.level(t0, false), 0.);
    }

    #[test]
    fn the_strip_lights_only_the_button_under_the_pointer_and_puts_it_out_when_it_leaves() {
        let t0 = Instant::now();
        let mut st = Strip::default();
        for i in 0..3 {
            st.bounds[i] = Some(Bounds::new(point(px(100. + 46. * i as f32), px(0.)), size(px(46.), px(40.))));
        }
        assert!(st.point(Some(point(px(210.), px(10.))), t0, true));
        assert_eq!(st.fades.map(|f| f.hovered), [false, false, true]);
        // a move over the same button changes nothing
        assert!(!st.point(Some(point(px(225.), px(20.))), t0, true));
        // over to minimize: close goes out, minimize lights
        assert!(st.point(Some(point(px(110.), px(10.))), t0, true));
        assert_eq!(st.fades.map(|f| f.hovered), [true, false, false]);
        // the pointer is somewhere else entirely (another window, or below the bar)
        assert!(st.point(None, t0, true));
        assert!(!st.any_hovered());
        assert!(!st.point(Some(point(px(110.), px(60.))), t0, true));
    }

    #[test]
    fn close_turns_red_with_a_white_glyph_in_both_themes() {
        for p in [Palette::light(), Palette::dark()] {
            let l = look(Kind::Close, &p, false, true);
            assert_eq!(l.hover_bg, Hsla::from(rgb(CLOSE_RED)));
            assert_eq!(l.hover_glyph, hsla(0., 0., 1., 1.));
        }
    }

    #[test]
    fn a_window_behind_others_greys_its_glyphs_but_not_a_hovered_one() {
        let p = Palette::dark();
        let on = look(Kind::Minimize, &p, false, true);
        let off = look(Kind::Minimize, &p, false, false);
        assert!(off.glyph.a < on.glyph.a);
        assert_eq!(off.hover_glyph, on.hover_glyph);
        assert_eq!(on.hover_bg, p.hover);
        assert_eq!(on.pressed_bg, p.pressed);
    }

    #[test]
    fn the_middle_button_keeps_one_id_whether_maximized_or_not() {
        assert_eq!(Kind::Maximize.id(), Kind::Restore.id());
        assert_eq!(Kind::Maximize.area(), Kind::Restore.area());
        assert_ne!(Kind::Maximize.glyph(), Kind::Restore.glyph());
    }
}
