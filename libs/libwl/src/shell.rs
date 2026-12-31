// Copyright (c) 2026 vivo Mobile Communication Co., Ltd.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//       http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The desktop: wallpaper, window frames, and the three buttons a window needs.
//!
//! Wayland leaves decorations to the compositor, so a window is not a surface
//! here but a surface *plus* what the desktop draws around it: a title bar
//! above the client's pixels and, centred in that bar, one round button each
//! for minimise, maximise and close. The bar sits above the surface rather
//! than over it, so the client's frame is never covered by its own title.
//!
//! Everything a window can be is a [`State`]: normal, maximised to the output,
//! or minimised to nothing. [`Shell::actions`] turns a pointer position into
//! the action that position falls on, which keeps the hit test and the drawing
//! from disagreeing — both read the same geometry.

use crate::comp::Canvas;

/// Height of a window's title bar, in pixels.
pub const TITLE_H: u32 = 26;

/// Radius of a title-bar button, in pixels.
pub const BUTTON_R: u32 = 7;

/// Distance between the centres of two neighbouring buttons.
pub const BUTTON_STEP: i32 = 18;

/// How many windows the desktop keeps at once.
pub const MAX_WINDOWS: usize = 4;

/// Height of the dock along the bottom edge.
pub const DOCK_H: u32 = 46;

/// Radius of one round app icon in the dock.
pub const ICON_R: u32 = 15;

/// Distance between the centres of two neighbouring icons.
pub const ICON_STEP: i32 = 44;

/// Space between the dock's left edge and the first icon's centre.
pub const DOCK_PAD: i32 = 28;

/// The colour behind every window.
pub const WALLPAPER: u32 = 0x0018_1c24;
/// The border around a window.
pub const FRAME: u32 = 0x0048_5a6c;
/// The title bar, which the buttons sit in.
pub const TITLE: u32 = 0x002c_3642;
/// Minimise: amber.
pub const MINIMISE: u32 = 0x00d8_a83c;
/// Maximise: green.
pub const MAXIMISE: u32 = 0x004c_a96a;
/// Close: red.
pub const CLOSE: u32 = 0x00d0_5044;
/// The dock's own strip.
pub const DOCK: u32 = 0x0020_2834;
/// The top edge of the dock, a shade lighter than its fill.
pub const DOCK_EDGE: u32 = 0x0038_4656;
/// An app icon's face.
pub const ICON_FACE: u32 = 0x0078_8ca4;
/// The mark drawn on an app icon.
pub const ICON_MARK: u32 = 0x00f0_f6fc;

/// What a window is doing right now.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    /// At `x`,`y`, framed at its own size.
    Normal,
    /// Framed around the whole output, title bar across the top.
    Maximised,
    /// Not drawn at all; the wallpaper shows where it was.
    Minimised,
}

/// What one of the three buttons asks for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    Minimise,
    Maximise,
    Close,
}

impl Action {
    /// The colour of this button's disc.
    pub fn colour(self) -> u32 {
        match self {
            Action::Minimise => MINIMISE,
            Action::Maximise => MAXIMISE,
            Action::Close => CLOSE,
        }
    }

    /// All three, in the order they are drawn from left to right.
    pub fn all() -> [Action; 3] {
        [Action::Minimise, Action::Maximise, Action::Close]
    }
}

/// An application the dock can start.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum App {
    /// A shell, which is the whole point of a terminal icon.
    Terminal,
    /// The image program: a Wayland client that draws its own window's frame.
    Paint,
    /// The task manager: a client that reads the kernel's own tables and draws
    /// them as bars and rows.
    Sysmon,
}

impl App {
    /// What this app is called in a log line.
    pub fn name(self) -> &'static str {
        match self {
            App::Terminal => "terminal",
            App::Paint => "paint",
            App::Sysmon => "sysmon",
        }
    }

    /// The program the icon starts, as an absolute path in the guest.
    pub fn path(self) -> &'static str {
        match self {
            App::Terminal => "/bin/wl-term",
            App::Paint => "/bin/wl-window",
            App::Sysmon => "/bin/wl-sysmon",
        }
    }

    /// All of them, in the order they are drawn from left to right.
    pub fn all() -> [App; 3] {
        [App::Terminal, App::Paint, App::Sysmon]
    }

    /// Where this app's icon sits in the dock.
    pub fn icon(self, output_height: u32) -> (i32, i32) {
        let index = match self {
            App::Terminal => 0,
            App::Paint => 1,
            App::Sysmon => 2,
        };
        let centre_y = output_height as i32 - DOCK_H as i32 / 2;
        (DOCK_PAD + index * ICON_STEP, centre_y)
    }

    /// Whether a pointer at `x`,`y` is over this app's icon.
    pub fn contains(self, output_height: u32, x: i32, y: i32) -> bool {
        let (cx, cy) = self.icon(output_height);
        let dx = x - cx;
        let dy = y - cy;
        dx * dx + dy * dy <= (ICON_R as i32) * (ICON_R as i32)
    }
}

/// A client's window: which surface, where, and how big.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Window {
    pub surface: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub state: State,
}

impl Window {
    /// The title bar: above a normal window, across the output when maximised.
    pub fn bar(&self, output_width: u32) -> (i32, i32, u32, u32) {
        match self.state {
            State::Maximised => (0, 0, output_width, TITLE_H),
            _ => (self.x, self.y - TITLE_H as i32, self.width, TITLE_H),
        }
    }

    /// Where this window's close/maximise/minimise button sits.
    pub fn button(&self, output_width: u32, action: Action) -> (i32, i32) {
        let (bx, by, bw, _) = self.bar(output_width);
        let index = match action {
            Action::Minimise => 0,
            Action::Maximise => 1,
            Action::Close => 2,
        } - 1;
        let centre = bx + bw as i32 / 2 + index * BUTTON_STEP;
        (centre, by + TITLE_H as i32 / 2)
    }

    /// The frame: the window's own rectangle, or the whole output.
    pub fn frame(&self, output_width: u32, output_height: u32) -> (i32, i32, u32, u32) {
        match self.state {
            State::Maximised => (0, 0, output_width, output_height),
            _ => (self.x, self.y, self.width, self.height),
        }
    }
}

/// The windows the desktop is showing.
pub struct Shell {
    windows: [Option<Window>; MAX_WINDOWS],
}

impl Default for Shell {
    fn default() -> Self {
        Self::new()
    }
}

impl Shell {
    pub fn new() -> Self {
        Self {
            windows: [None; MAX_WINDOWS],
        }
    }

    /// Add a window in the first free slot, or say there was none.
    pub fn add(&mut self, window: Window) -> bool {
        for slot in self.windows.iter_mut() {
            if slot.is_none() {
                *slot = Some(window);
                return true;
            }
        }
        false
    }

    pub fn windows(&self) -> impl Iterator<Item = Window> + '_ {
        self.windows.iter().flatten().copied()
    }

    pub fn count(&self) -> usize {
        self.windows.iter().flatten().count()
    }

    pub fn get(&self, surface: u32) -> Option<Window> {
        self.windows().find(|window| window.surface == surface)
    }

    /// Change a window's state, saying whether the surface was known.
    pub fn set_state(&mut self, surface: u32, state: State) -> Option<Window> {
        for slot in self.windows.iter_mut() {
            if let Some(window) = slot {
                if window.surface == surface {
                    window.state = state;
                    return Some(*window);
                }
            }
        }
        None
    }

    /// Drop a window, which is what its close button asks for.
    pub fn remove(&mut self, surface: u32) -> bool {
        for slot in self.windows.iter_mut() {
            if let Some(window) = slot {
                if window.surface == surface {
                    *slot = None;
                    return true;
                }
            }
        }
        false
    }

    /// The buttons the pointer at `x`,`y` is over, if any.
    ///
    /// A minimised window has no bar to hit, so it is never answered here;
    /// restoring one is the desktop's task list rather than a title bar.
    pub fn hit(&self, output_width: u32, x: i32, y: i32) -> Option<(u32, Action)> {
        for window in self.windows() {
            if window.state == State::Minimised {
                continue;
            }
            for action in Action::all() {
                let (cx, cy) = window.button(output_width, action);
                let dx = x - cx;
                let dy = y - cy;
                if dx * dx + dy * dy <= (BUTTON_R as i32) * (BUTTON_R as i32) {
                    return Some((window.surface, action));
                }
            }
        }
        None
    }

    /// The app whose dock icon the pointer at `x`,`y` is over, if any.
    ///
    /// The dock is below the windows, so a click that lands on an icon is a
    /// launch rather than a window action.
    pub fn dock_hit(&self, output_height: u32, x: i32, y: i32) -> Option<App> {
        App::all()
            .iter()
            .copied()
            .find(|app| app.contains(output_height, x, y))
    }

    /// Paint the dock: the strip along the bottom edge and one icon per app.
    pub fn dock<C: Canvas>(&self, canvas: &mut C) {
        let width = canvas.width();
        let height = canvas.height();
        // An output shorter than the dock has no room for one; drawing it would
        // cover the whole screen, so it is simply left off.
        if height < DOCK_H {
            return;
        }
        let top = height - DOCK_H;
        fill(canvas, 0, top as i32, width, DOCK_H, DOCK);
        fill(canvas, 0, top as i32, width, 1, DOCK_EDGE);
        for app in App::all() {
            let (cx, cy) = app.icon(height);
            disc(canvas, cx, cy, ICON_R as i32, ICON_FACE);
            match app {
                App::Terminal => {
                    // A prompt: a chevron and the bar a cursor sits on.
                    line(canvas, cx - 5, cy - 7, cx, cy, ICON_MARK);
                    line(canvas, cx, cy, cx - 5, cy + 7, ICON_MARK);
                    fill(canvas, cx - 2, cy + 8, 9, 2, ICON_MARK);
                }
                App::Paint => {
                    // Three brushes, one per primary.
                    fill(canvas, cx - 8, cy - 7, 4, 15, 0x00d0_5044);
                    fill(canvas, cx - 2, cy - 7, 4, 15, 0x004c_a96a);
                    fill(canvas, cx + 4, cy - 7, 4, 15, 0x0048_8ad0);
                }
                App::Sysmon => {
                    // A gauge: three bars of different heights, the tallest
                    // the one a task manager's memory strip would reach.
                    fill(canvas, cx - 7, cy, 4, 8, ICON_MARK);
                    fill(canvas, cx - 1, cy - 4, 4, 12, ICON_MARK);
                    fill(canvas, cx + 5, cy - 7, 4, 15, ICON_MARK);
                }
            }
        }
    }

    /// Paint the wallpaper, over everything: the layer a client's frame sits on.
    pub fn wallpaper<C: Canvas>(&self, canvas: &mut C) {
        let width = canvas.width();
        let height = canvas.height();
        fill(canvas, 0, 0, width, height, WALLPAPER);
    }

    /// Paint every visible window's decorations.
    ///
    /// The client's pixels are already on the canvas; what this adds is the
    /// frame, the bar above it, and the three buttons — never over the client's
    /// rectangle when the window is normal, because the bar is above it.
    pub fn decorate<C: Canvas>(&self, canvas: &mut C) {
        let width = canvas.width();
        let height = canvas.height();
        for window in self.windows() {
            if window.state == State::Minimised {
                continue;
            }
            let (fx, fy, fw, fh) = window.frame(width, height);
            outline(canvas, fx - 2, fy - 2, fw + 4, fh + 4, FRAME);
            let (bx, by, bw, bh) = window.bar(width);
            fill(canvas, bx, by, bw, bh, TITLE);
            for action in Action::all() {
                let (cx, cy) = window.button(width, action);
                disc(canvas, cx, cy, BUTTON_R as i32, action.colour());
            }
        }
    }

    /// The wallpaper first, the decorations after: the order a desktop draws in.
    pub fn paint<C: Canvas>(&self, canvas: &mut C) {
        self.wallpaper(canvas);
        self.decorate(canvas);
        self.dock(canvas);
    }
}

/// Fill a rectangle, clipped to the canvas.
pub fn fill<C: Canvas>(canvas: &mut C, x: i32, y: i32, width: u32, height: u32, pixel: u32) {
    canvas.fill_rect(x, y, width, height, pixel);
}

/// Draw a one-pixel border around a rectangle.
pub fn outline<C: Canvas>(canvas: &mut C, x: i32, y: i32, width: u32, height: u32, pixel: u32) {
    fill(canvas, x, y, width, 1, pixel);
    fill(canvas, x, y + height as i32 - 1, width, 1, pixel);
    fill(canvas, x, y, 1, height, pixel);
    fill(canvas, x + width as i32 - 1, y, 1, height, pixel);
}

/// Blend `over` onto `under`, both XRGB, with `alpha` 0..=255.
pub fn blend(under: u32, over: u32, alpha: u32) -> u32 {
    let a = alpha.min(255);
    if a == 0 {
        return under;
    }
    if a == 255 {
        return over;
    }
    let mix = |bottom: u32, top: u32| {
        (((bottom & 0xff) * (255 - a) + (top & 0xff) * a + 127) / 255) & 0xff
    };
    let red = mix(under >> 16, over >> 16);
    let green = mix(under >> 8, over >> 8);
    let blue = mix(under, over);
    (red << 16) | (green << 8) | blue
}

/// One pixel blended over what is already there.
pub fn blend_pixel<C: Canvas>(canvas: &mut C, x: i32, y: i32, pixel: u32, alpha: u32) {
    let (width, height) = (canvas.width() as i32, canvas.height() as i32);
    if x < 0 || y < 0 || x >= width || y >= height {
        return;
    }
    let under = canvas.get(x as u32, y as u32);
    canvas.put(x as u32, y as u32, blend(under, pixel, alpha));
}

/// Samples per axis when a curve becomes covered pixels: four by four is
/// sixteen levels of grey, which is what a 7-pixel button needs to stop
/// looking scalloped.
const SAMPLES: i32 = 4;

/// How much of one pixel a quarter circle covers, in 0..=16.
///
/// `dx`,`dy` are the pixel's offset inside the corner's `radius` square, and
/// each sample sits on an eighth-pixel grid, so the whole test is integer and
/// the kernel needs no floating point for it.
fn circle_cover(dx: i32, dy: i32, radius: i32) -> u32 {
    let mut covered = 0;
    let edge = radius * 8;
    for sy in 0..SAMPLES {
        for sx in 0..SAMPLES {
            let x = 8 * dx + 2 * sx + 1 - edge;
            let y = 8 * dy + 2 * sy + 1 - edge;
            if x * x + y * y <= edge * edge {
                covered += 1;
            }
        }
    }
    covered
}

/// A filled disc whose edge is antialiased: the title bar's buttons and the
/// dock's icons are small enough that a hard circle reads as a gear.
pub fn disc<C: Canvas>(canvas: &mut C, cx: i32, cy: i32, radius: i32, pixel: u32) {
    if radius <= 0 {
        return;
    }
    for dy in -radius..=radius {
        for dx in -radius..=radius {
            let covered = circle_cover(dx + radius, dy + radius, radius);
            if covered > 0 {
                blend_pixel(canvas, cx + dx, cy + dy, pixel, covered * 255 / 16);
            }
        }
    }
}

/// Corners of a rounded rectangle that are actually round.
pub const CORNER_TOP_LEFT: u8 = 1;
pub const CORNER_TOP_RIGHT: u8 = 2;
pub const CORNER_BOTTOM_LEFT: u8 = 4;
pub const CORNER_BOTTOM_RIGHT: u8 = 8;
pub const CORNERS_TOP: u8 = CORNER_TOP_LEFT | CORNER_TOP_RIGHT;
pub const CORNERS_ALL: u8 = CORNERS_TOP | CORNER_BOTTOM_LEFT | CORNER_BOTTOM_RIGHT;

/// A rectangle whose chosen corners are quarter circles, blended with `alpha`
/// and antialiased on the curve alone: square corners read as a 1995 dialog.
pub fn round_blend<C: Canvas>(
    canvas: &mut C,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    radius: i32,
    corners: u8,
    pixel: u32,
    alpha: u32,
) {
    let (w, h) = (width as i32, height as i32);
    if w <= 0 || h <= 0 || alpha == 0 {
        return;
    }
    let r = radius.max(0).min(w.min(h) / 2);
    if r == 0 {
        canvas.blend_rect(x, y, width, height, pixel, alpha);
        return;
    }
    // Rows that do not touch a round corner are one flat span; only the corner
    // squares need per-pixel coverage. This keeps a shadow or a rounded window
    // frame to a handful of rectangle fills instead of tens of thousands of
    // per-pixel get/put calls.
    for dy in 0..h {
        let top = corners & CORNERS_TOP != 0 && dy < r;
        let bottom = corners & (CORNER_BOTTOM_LEFT | CORNER_BOTTOM_RIGHT) != 0 && dy >= h - r;
        if !top && !bottom {
            canvas.blend_rect(x, y + dy, width, 1, pixel, alpha);
            continue;
        }
        let has_left = if top {
            corners & CORNER_TOP_LEFT != 0
        } else {
            corners & CORNER_BOTTOM_LEFT != 0
        };
        let has_right = if top {
            corners & CORNER_TOP_RIGHT != 0
        } else {
            corners & CORNER_BOTTOM_RIGHT != 0
        };
        let left = if has_left { r } else { 0 };
        let right = if has_right { w - r } else { w };
        if left > 0 {
            for dx in 0..left.min(w) {
                let cy = if top { dy } else { h - dy - 1 };
                let covered = circle_cover(dx, cy, r);
                if covered > 0 {
                    blend_pixel(canvas, x + dx, y + dy, pixel, covered * alpha / 16);
                }
            }
        }
        if right > left {
            canvas.blend_rect(x + left, y + dy, (right - left) as u32, 1, pixel, alpha);
        }
        if has_right && right < w {
            for dx in right.max(0)..w {
                let lx = w - dx - 1;
                let cy = if top { dy } else { h - dy - 1 };
                let covered = circle_cover(lx, cy, r);
                if covered > 0 {
                    blend_pixel(canvas, x + dx, y + dy, pixel, covered * alpha / 16);
                }
            }
        }
    }
}

/// A fully opaque rounded rectangle.
pub fn round<C: Canvas>(
    canvas: &mut C,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    radius: i32,
    corners: u8,
    pixel: u32,
) {
    round_blend(canvas, x, y, width, height, radius, corners, pixel, 255);
}

/// A vertical gradient: `top` at the first row, `bottom` at the last.
pub fn shade<C: Canvas>(
    canvas: &mut C,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    top: u32,
    bottom: u32,
) {
    let rows = height.max(1);
    for row in 0..rows {
        let step = if rows <= 1 {
            0
        } else {
            (row * 255) / (rows - 1)
        };
        fill(
            canvas,
            x,
            y + row as i32,
            width,
            1,
            blend(top, bottom, step),
        );
    }
}

/// A soft drop shadow behind a rounded rectangle: rings further out and
/// fainter, drawn largest first, so the window looks lifted off the wallpaper.
pub fn shadow<C: Canvas>(
    canvas: &mut C,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    radius: i32,
    layers: i32,
    alpha: u32,
) {
    for layer in (1..=layers).rev() {
        let grown = layer as u32;
        round_blend(
            canvas,
            x - layer,
            y - layer,
            width + 2 * grown,
            height + 2 * grown,
            radius + layer,
            CORNERS_ALL,
            0x0000_0000,
            alpha / (layer as u32 + 1),
        );
    }
}

/// Draw a one-pixel line from `x0`,`y0` to `x1`,`y1`, clipped to the canvas.
pub fn line<C: Canvas>(canvas: &mut C, x0: i32, y0: i32, x1: i32, y1: i32, pixel: u32) {
    let (dx, dy) = ((x1 - x0).abs(), (y1 - y0).abs());
    let steps = dx.max(dy);
    if steps == 0 {
        fill(canvas, x0, y0, 1, 1, pixel);
        return;
    }
    for step in 0..=steps {
        let x = x0 + (x1 - x0) * step / steps;
        let y = y0 + (y1 - y0) * step / steps;
        fill(canvas, x, y, 1, 1, pixel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A canvas that remembers what was written to it.
    struct Board<const N: usize> {
        width: u32,
        height: u32,
        pixels: [u32; N],
    }

    impl<const N: usize> Canvas for Board<N> {
        fn width(&self) -> u32 {
            self.width
        }
        fn height(&self) -> u32 {
            self.height
        }
        fn put(&mut self, x: u32, y: u32, pixel: u32) {
            if x < self.width && y < self.height {
                self.pixels[(y * self.width + x) as usize] = pixel;
            }
        }
        fn get(&self, x: u32, y: u32) -> u32 {
            self.pixels[(y * self.width + x) as usize]
        }
    }

    fn board() -> Board<256> {
        Board {
            width: 16,
            height: 16,
            pixels: [0; 256],
        }
    }

    /// A board tall enough to hold the dock: 128 by 64.
    fn tall_board() -> Board<8192> {
        Board {
            width: 128,
            height: 64,
            pixels: [0; 8192],
        }
    }

    fn window() -> Window {
        Window {
            surface: 5,
            x: 2,
            y: 4,
            width: 10,
            height: 8,
            state: State::Normal,
        }
    }

    #[test]
    fn the_bar_sits_above_the_client() {
        let (x, y, width, height) = window().bar(16);
        assert_eq!((x, y), (2, 4 - TITLE_H as i32));
        assert_eq!((width, height), (10, TITLE_H));
    }

    #[test]
    fn the_three_buttons_are_centred_in_the_bar() {
        let window = window();
        let (bar_x, _, bar_width, _) = window.bar(16);
        let (minimise, _) = window.button(16, Action::Minimise);
        let (maximise, _) = window.button(16, Action::Maximise);
        let (close, _) = window.button(16, Action::Close);
        assert_eq!(minimise, bar_x + bar_width as i32 / 2 - BUTTON_STEP);
        assert_eq!(maximise, bar_x + bar_width as i32 / 2);
        assert_eq!(close, bar_x + bar_width as i32 / 2 + BUTTON_STEP);
    }

    #[test]
    fn a_click_on_a_button_finds_that_button() {
        let mut shell = Shell::new();
        assert!(shell.add(window()));
        for action in Action::all() {
            let (cx, cy) = window().button(16, action);
            assert_eq!(shell.hit(16, cx, cy), Some((5, action)));
        }
    }

    #[test]
    fn a_click_outside_the_discs_is_nothing() {
        let mut shell = Shell::new();
        assert!(shell.add(window()));
        let (cx, cy) = window().button(16, Action::Maximise);
        assert_eq!(shell.hit(16, cx + 2 * BUTTON_R as i32 + 1, cy), None);
    }

    #[test]
    fn a_minimised_window_is_not_hit() {
        let mut shell = Shell::new();
        assert!(shell.add(window()));
        assert!(shell.set_state(5, State::Minimised).is_some());
        let (cx, cy) = window().button(16, Action::Close);
        assert_eq!(shell.hit(16, cx, cy), None);
    }

    #[test]
    fn painting_leaves_the_client_rectangle_alone() {
        let mut shell = Shell::new();
        assert!(shell.add(window()));
        let mut canvas = board();
        // Pretend the client drew a frame; decorations must not eat it.
        fill(&mut canvas, 2, 4, 10, 8, 0x00ff_ffff);
        shell.paint(&mut canvas);
        assert_eq!(canvas.get(3, 5), 0x00ff_ffff);
    }

    #[test]
    fn the_dock_spans_the_bottom_edge() {
        let mut shell = Shell::new();
        let mut canvas = tall_board();
        shell.paint(&mut canvas);
        let top = 64 - DOCK_H;
        assert_eq!(canvas.get(0, top), DOCK_EDGE);
        assert_eq!(canvas.get(0, top + 4), DOCK);
        assert_eq!(canvas.get(127, 63), DOCK);
        // Above the dock the wallpaper still shows.
        assert_eq!(canvas.get(0, top - 1), WALLPAPER);
    }

    #[test]
    fn the_icons_are_laid_out_left_to_right() {
        let (terminal_x, terminal_y) = App::Terminal.icon(64);
        let (paint_x, paint_y) = App::Paint.icon(64);
        assert_eq!(terminal_x, DOCK_PAD);
        assert_eq!(paint_x, DOCK_PAD + ICON_STEP);
        assert_eq!(terminal_y, paint_y);
        assert_eq!(terminal_y, 64 - DOCK_H as i32 / 2);
    }

    #[test]
    fn a_click_on_an_icon_finds_that_app() {
        let shell = Shell::new();
        for app in App::all() {
            let (cx, cy) = app.icon(64);
            assert_eq!(shell.dock_hit(64, cx, cy), Some(app));
        }
    }

    #[test]
    fn a_click_between_icons_or_above_the_dock_is_nothing() {
        let shell = Shell::new();
        let (cx, cy) = App::Terminal.icon(64);
        assert_eq!(shell.dock_hit(64, cx + ICON_STEP / 2, cy), None);
        assert_eq!(shell.dock_hit(64, cx, cy - DOCK_H as i32), None);
        // The dock is round icons on a strip: the corner of the strip's cell is
        // not part of an icon.
        assert_eq!(
            shell.dock_hit(64, cx + ICON_R as i32, cy + ICON_R as i32),
            None
        );
    }

    #[test]
    fn the_dock_is_painted_over_the_wallpaper() {
        let mut shell = Shell::new();
        let mut canvas = tall_board();
        shell.paint(&mut canvas);
        let (cx, cy) = App::Paint.icon(64);
        assert_ne!(canvas.get(cx as u32, cy as u32), WALLPAPER);
    }

    #[test]
    fn the_buttons_are_round() {
        let mut shell = Shell::new();
        assert!(shell.add(window()));
        let mut canvas = board();
        shell.paint(&mut canvas);
        let (cx, cy) = window().button(16, Action::Close);
        // A corner of the bounding square stays title-bar grey, the centre is red.
        assert_eq!(
            canvas.get((cx + BUTTON_R as i32) as u32, (cy + BUTTON_R as i32) as u32),
            TITLE
        );
        assert_eq!(canvas.get(cx as u32, cy as u32), CLOSE);
    }
}
