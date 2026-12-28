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
    }
}

/// Fill a rectangle, clipped to the canvas.
pub fn fill<C: Canvas>(canvas: &mut C, x: i32, y: i32, width: u32, height: u32, pixel: u32) {
    let (cw, ch) = (canvas.width() as i32, canvas.height() as i32);
    for row in y..y + height as i32 {
        if row < 0 || row >= ch {
            continue;
        }
        for column in x..x + width as i32 {
            if column < 0 || column >= cw {
                continue;
            }
            canvas.put(column as u32, row as u32, pixel);
        }
    }
}

/// Draw a one-pixel border around a rectangle.
pub fn outline<C: Canvas>(canvas: &mut C, x: i32, y: i32, width: u32, height: u32, pixel: u32) {
    fill(canvas, x, y, width, 1, pixel);
    fill(canvas, x, y + height as i32 - 1, width, 1, pixel);
    fill(canvas, x, y, 1, height, pixel);
    fill(canvas, x + width as i32 - 1, y, 1, height, pixel);
}

/// Draw a filled disc: the round buttons, where a square would be wrong.
pub fn disc<C: Canvas>(canvas: &mut C, cx: i32, cy: i32, radius: i32, pixel: u32) {
    let limit = radius * radius;
    for dy in -radius..=radius {
        for dx in -radius..=radius {
            if dx * dx + dy * dy <= limit {
                fill(canvas, cx + dx, cy + dy, 1, 1, pixel);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A canvas that remembers what was written to it.
    struct Board {
        width: u32,
        height: u32,
        pixels: [u32; 256],
    }

    impl Canvas for Board {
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

    fn board() -> Board {
        Board {
            width: 16,
            height: 16,
            pixels: [0; 256],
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
