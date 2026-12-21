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

//! Small `no_std` drawing toolkit shared by the kernel's boot dashboard and
//! the `/bin/fb-paint` user test console.
//!
//! Both sides map a 32-bit BGRX scanout as `0xAARRGGBB` words, so the same
//! pixel primitives, bitmap font and card layout work in either address
//! space. Keeping one implementation means the boot screen and the live
//! console really do look and report the same way.

#![no_std]

/// Deep navy page background used by both screens.
pub const BG: u32 = 0xff0b_1020;
pub const HEADER: u32 = 0xff0d_1830;
pub const PANEL: u32 = 0xff11_1b30;
pub const PANEL_ALT: u32 = 0xff15_2238;
pub const PAD: u32 = 0xff0a_1020;
pub const SECTION: u32 = 0xff05_0912;
pub const BORDER: u32 = 0xff35_507a;
pub const WHITE: u32 = 0xffff_ffff;
pub const CYAN: u32 = 0xff00_ffff;
pub const YELLOW: u32 = 0xffff_ff00;
pub const GREEN: u32 = 0xff00_ff00;
pub const RED: u32 = 0xffff_3030;
pub const ORANGE: u32 = 0xffff_8c42;
pub const PURPLE: u32 = 0xffb0_60ff;
pub const PINK: u32 = 0xffff_5fa2;
pub const BLUE: u32 = 0xff4d_a3ff;
pub const SOFT: u32 = 0xffc8_d6ee;
pub const MUTED: u32 = 0xff8e_a4c8;
pub const DIM: u32 = 0xff5a_6f90;

pub const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    0xff00_0000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

/// Classic 5x7 column-major bitmap font. Bit 0 of a column byte is the top
/// row; lower-case input maps to upper-case.
pub const fn glyph(ch: u8) -> [u8; 5] {
    let c = if ch >= b'a' && ch <= b'z' {
        ch - (b'a' - b'A')
    } else {
        ch
    };
    match c {
        b'0' => [0x3e, 0x51, 0x49, 0x45, 0x3e],
        b'1' => [0x00, 0x42, 0x7f, 0x40, 0x00],
        b'2' => [0x42, 0x61, 0x51, 0x49, 0x46],
        b'3' => [0x21, 0x41, 0x45, 0x4b, 0x31],
        b'4' => [0x18, 0x14, 0x12, 0x7f, 0x10],
        b'5' => [0x27, 0x45, 0x45, 0x45, 0x39],
        b'6' => [0x3c, 0x4a, 0x49, 0x49, 0x30],
        b'7' => [0x01, 0x71, 0x09, 0x05, 0x03],
        b'8' => [0x36, 0x49, 0x49, 0x49, 0x36],
        b'9' => [0x06, 0x49, 0x49, 0x29, 0x1e],
        b'A' => [0x7e, 0x11, 0x11, 0x11, 0x7e],
        b'B' => [0x7f, 0x49, 0x49, 0x49, 0x36],
        b'C' => [0x3e, 0x41, 0x41, 0x41, 0x22],
        b'D' => [0x7f, 0x41, 0x41, 0x22, 0x1c],
        b'E' => [0x7f, 0x49, 0x49, 0x49, 0x41],
        b'F' => [0x7f, 0x09, 0x09, 0x09, 0x01],
        b'G' => [0x3e, 0x41, 0x49, 0x49, 0x7a],
        b'H' => [0x7f, 0x08, 0x08, 0x08, 0x7f],
        b'I' => [0x00, 0x41, 0x7f, 0x41, 0x00],
        b'J' => [0x20, 0x40, 0x41, 0x3f, 0x01],
        b'K' => [0x7f, 0x08, 0x14, 0x22, 0x41],
        b'L' => [0x7f, 0x40, 0x40, 0x40, 0x40],
        b'M' => [0x7f, 0x02, 0x0c, 0x02, 0x7f],
        b'N' => [0x7f, 0x04, 0x08, 0x10, 0x7f],
        b'O' => [0x3e, 0x41, 0x41, 0x41, 0x3e],
        b'P' => [0x7f, 0x09, 0x09, 0x09, 0x06],
        b'Q' => [0x3e, 0x41, 0x51, 0x21, 0x5e],
        b'R' => [0x7f, 0x09, 0x19, 0x29, 0x46],
        b'S' => [0x46, 0x49, 0x49, 0x49, 0x31],
        b'T' => [0x01, 0x01, 0x7f, 0x01, 0x01],
        b'U' => [0x3f, 0x40, 0x40, 0x40, 0x3f],
        b'V' => [0x1f, 0x20, 0x40, 0x20, 0x1f],
        b'W' => [0x3f, 0x40, 0x38, 0x40, 0x3f],
        b'X' => [0x63, 0x14, 0x08, 0x14, 0x63],
        b'Y' => [0x07, 0x08, 0x70, 0x08, 0x07],
        b'Z' => [0x61, 0x51, 0x49, 0x45, 0x43],
        b':' => [0x00, 0x36, 0x36, 0x00, 0x00],
        b'.' => [0x00, 0x00, 0x60, 0x00, 0x00],
        b',' => [0x00, 0x00, 0x50, 0x30, 0x00],
        b'-' => [0x08, 0x08, 0x08, 0x08, 0x08],
        b'_' => [0x40, 0x40, 0x40, 0x40, 0x40],
        b'/' => [0x20, 0x10, 0x08, 0x04, 0x02],
        b'%' => [0x23, 0x13, 0x08, 0x64, 0x62],
        b'(' => [0x00, 0x1c, 0x22, 0x41, 0x00],
        b')' => [0x00, 0x41, 0x22, 0x1c, 0x00],
        b'[' => [0x00, 0x7f, 0x41, 0x41, 0x00],
        b']' => [0x00, 0x41, 0x41, 0x7f, 0x00],
        b'<' => [0x08, 0x14, 0x22, 0x41, 0x00],
        b'>' => [0x00, 0x41, 0x22, 0x14, 0x08],
        b'=' => [0x14, 0x14, 0x14, 0x14, 0x14],
        b'+' => [0x08, 0x08, 0x3e, 0x08, 0x08],
        b'!' => [0x00, 0x00, 0x5f, 0x00, 0x00],
        b'?' => [0x02, 0x01, 0x51, 0x09, 0x06],
        b'#' => [0x14, 0x7f, 0x14, 0x7f, 0x14],
        b'*' => [0x14, 0x08, 0x3e, 0x08, 0x14],
        b'|' => [0x00, 0x00, 0x7f, 0x00, 0x00],
        b'@' => [0x3e, 0x41, 0x5d, 0x55, 0x3e],
        b'&' => [0x36, 0x49, 0x55, 0x22, 0x50],
        _ => [0x00, 0x00, 0x00, 0x00, 0x00],
    }
}

pub fn text_width(text: &str, scale: i32) -> i32 {
    let len = text.len() as i32;
    if len == 0 {
        0
    } else {
        (len * 6 - 1) * scale
    }
}

/// One rectangle of pixels changed during a damage-tracked frame. The user
/// console hands these rectangles to the framebuffer driver so a virtio-gpu
/// update transfers only what changed instead of a whole 1080p frame.
#[derive(Clone, Copy, Default)]
pub struct DamageRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// Maximum coalesced damage rectangles kept per frame. A cursor move, a
/// status line and a dashboard strip usually collapse into two or three boxes;
/// once the list fills, the smallest-union pair is merged instead of falling
/// back to a full-screen transfer.
const MAX_DAMAGE_RECTS: usize = 12;

#[derive(Clone, Copy)]
struct DamageTracker {
    rects: [DamageRect; MAX_DAMAGE_RECTS],
    len: usize,
    enabled: bool,
}

impl DamageTracker {
    const fn new() -> Self {
        Self {
            rects: [DamageRect {
                x: 0,
                y: 0,
                w: 0,
                h: 0,
            }; MAX_DAMAGE_RECTS],
            len: 0,
            enabled: false,
        }
    }

    fn add(&mut self, x: i32, y: i32, w: i32, h: i32) {
        if !self.enabled || w <= 0 || h <= 0 {
            return;
        }
        let mut nx = x;
        let mut ny = y;
        let mut nw = w;
        let mut nh = h;
        // Pick the single best merge candidate (least extra area in the
        // existing rectangle) instead of the first passing one. Text glyphs
        // must fold into the strip/header that already covers them rather
        // than growing an unrelated nearby animation box.
        let mut best: Option<usize> = None;
        let mut best_overflow = i64::MAX;
        let mut best_union = i64::MAX;
        let mut best_bounds = (nx, ny, nw, nh);
        for (index, r) in self.rects[..self.len].iter().enumerate() {
            let ux0 = r.x.min(nx);
            let uy0 = r.y.min(ny);
            let ux1 = (r.x + r.w).max(nx + nw);
            let uy1 = (r.y + r.h).max(ny + nh);
            let union = (ux1 - ux0) as i64 * (uy1 - uy0) as i64;
            let r_area = r.w as i64 * r.h as i64;
            let sum = r_area + (nw as i64 * nh as i64);
            if union <= sum.saturating_mul(2) + 512 {
                let overflow = union.saturating_sub(r_area);
                if best.is_none()
                    || overflow < best_overflow
                    || (overflow == best_overflow && union < best_union)
                {
                    best = Some(index);
                    best_overflow = overflow;
                    best_union = union;
                    best_bounds = (ux0, uy0, ux1 - ux0, uy1 - uy0);
                }
            }
        }
        if let Some(index) = best {
            nx = best_bounds.0;
            ny = best_bounds.1;
            nw = best_bounds.2;
            nh = best_bounds.3;
            self.len -= 1;
            self.rects[index] = self.rects[self.len];
        }
        let next = DamageRect {
            x: nx,
            y: ny,
            w: nw,
            h: nh,
        };
        if self.len < MAX_DAMAGE_RECTS {
            self.rects[self.len] = next;
            self.len += 1;
            return;
        }
        let mut best = 0usize;
        let mut best_union = i64::MAX;
        let mut best_rect = next;
        for (index, r) in self.rects.iter().enumerate() {
            let ux0 = r.x.min(nx);
            let uy0 = r.y.min(ny);
            let ux1 = (r.x + r.w).max(nx + nw);
            let uy1 = (r.y + r.h).max(ny + nh);
            let union = (ux1 - ux0) as i64 * (uy1 - uy0) as i64;
            if union < best_union {
                best_union = union;
                best = index;
                best_rect = DamageRect {
                    x: ux0,
                    y: uy0,
                    w: ux1 - ux0,
                    h: uy1 - uy0,
                };
            }
        }
        self.rects[best] = best_rect;
    }
}

/// Pixel drawing surface. `line` is the row pitch in pixels (not bytes).
#[derive(Clone, Copy)]
pub struct Gfx {
    pub base: *mut u32,
    pub line: usize,
    pub width: i32,
    pub height: i32,
    damage: DamageTracker,
}

impl Gfx {
    pub const fn new(base: *mut u32, line: usize, width: i32, height: i32) -> Self {
        Self {
            base,
            line,
            width,
            height,
            damage: DamageTracker::new(),
        }
    }

    /// Start recording changed rectangles for an incremental frame.
    pub fn begin_damage(&mut self) {
        self.damage = DamageTracker {
            rects: [DamageRect {
                x: 0,
                y: 0,
                w: 0,
                h: 0,
            }; MAX_DAMAGE_RECTS],
            len: 0,
            enabled: true,
        };
    }

    /// Record a rectangle changed by a path that writes pixels directly
    /// (the saved cursor background patch, for example).
    pub fn add_damage(&mut self, x: i32, y: i32, w: i32, h: i32) {
        self.damage.add(x, y, w, h);
    }

    /// Coalesced damage rectangles collected since [`Self::begin_damage`].
    pub fn damage_rects(&self) -> &[DamageRect] {
        if self.damage.enabled {
            &self.damage.rects[..self.damage.len]
        } else {
            &[]
        }
    }

    pub fn clear(&mut self, color: u32) {
        self.fill_rect(0, 0, self.width, self.height, color);
    }

    pub fn put(&mut self, x: i32, y: i32, color: u32) {
        if x < 0 || y < 0 || x >= self.width || y >= self.height {
            return;
        }
        if self.damage.enabled {
            self.damage.add(x, y, 1, 1);
        }
        unsafe {
            let row = self.base.add(y as usize * self.line);
            core::ptr::write_volatile(row.add(x as usize), color);
        }
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32) {
        if w <= 0 || h <= 0 {
            return;
        }
        let x0 = x.max(0) as usize;
        let y0 = y.max(0) as usize;
        let x1 = (x.saturating_add(w)).min(self.width).max(0) as usize;
        let y1 = (y.saturating_add(h)).min(self.height).max(0) as usize;
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        if self.damage.enabled {
            self.damage
                .add(x0 as i32, y0 as i32, (x1 - x0) as i32, (y1 - y0) as i32);
        }
        let count = x1 - x0;
        // Store two 32-bit pixels per 64-bit write when the row is aligned;
        // clearing a 1920x1080 surface drops from 2M stores to 1M.
        let packed = (color as u64) | ((color as u64) << 32);
        for yy in y0..y1 {
            // SAFETY: x0..x1 and y0..y1 were clamped to the surface bounds by
            // the caller above, and `line` is the pitch in pixels.
            unsafe {
                let row = self.base.add(yy * self.line + x0);
                let mut index = 0usize;
                if (row as usize) & 4 != 0 {
                    core::ptr::write_volatile(row, color);
                    index = 1;
                }
                let pairs = (count - index) / 2;
                if pairs > 0 {
                    let words =
                        core::ptr::slice_from_raw_parts_mut(row.add(index).cast::<u64>(), pairs);
                    (*words).fill(packed);
                    index += pairs * 2;
                }
                while index < count {
                    core::ptr::write_volatile(row.add(index), color);
                    index += 1;
                }
            }
        }
        // Keep the framebuffer stores observable to the compiler even though
        // the mapped memory is only consumed by the display device later.
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    }

    /// Paint one 5x7 glyph, merging vertically adjacent lit pixels into a
    /// single rectangle. Text is mostly on the cursor/status hot path, so
    /// fewer `fill_rect` calls matter more than the tiny extra bookkeeping.
    fn draw_glyph(&mut self, x: i32, y: i32, scale: i32, columns: [u8; 5], color: u32) {
        for (col, &bits) in columns.iter().enumerate() {
            if bits == 0 {
                continue;
            }
            let mut row = 0usize;
            while row < 7 {
                if bits & (1u8 << row) != 0 {
                    let start = row;
                    while row < 7 && bits & (1u8 << row) != 0 {
                        row += 1;
                    }
                    self.fill_rect(
                        x + col as i32 * scale,
                        y + start as i32 * scale,
                        scale,
                        (row - start) as i32 * scale,
                        color,
                    );
                } else {
                    row += 1;
                }
            }
        }
    }

    pub fn frame_rect(&mut self, x: i32, y: i32, w: i32, h: i32, thickness: i32, color: u32) {
        if w <= 0 || h <= 0 || thickness <= 0 {
            return;
        }
        let t = thickness.min(w).min(h);
        self.fill_rect(x, y, w, t, color);
        self.fill_rect(x, y + h - t, w, t, color);
        self.fill_rect(x, y + t, t, h - 2 * t, color);
        self.fill_rect(x + w - t, y + t, t, h - 2 * t, color);
    }

    pub fn line(&mut self, mut x0: i32, mut y0: i32, x1: i32, y1: i32, color: u32) {
        let dx = (x1 - x0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let dy = -(y1 - y0).abs();
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        loop {
            self.put(x0, y0, color);
            if x0 == x1 && y0 == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x0 += sx;
            }
            if e2 <= dx {
                err += dx;
                y0 += sy;
            }
        }
    }

    pub fn circle_ring(&mut self, cx: i32, cy: i32, radius: i32, thickness: i32, color: u32) {
        if radius <= 0 || thickness <= 0 {
            return;
        }
        let outer = radius + thickness;
        let outer2 = outer * outer;
        let inner = (radius - thickness).max(0);
        let inner2 = inner * inner;
        for dy in -outer..=outer {
            for dx in -outer..=outer {
                let d2 = dx * dx + dy * dy;
                if d2 <= outer2 && d2 >= inner2 {
                    self.put(cx + dx, cy + dy, color);
                }
            }
        }
    }

    pub fn filled_circle(&mut self, cx: i32, cy: i32, radius: i32, color: u32) {
        if radius <= 0 {
            return;
        }
        let r2 = radius * radius;
        for dy in -radius..=radius {
            for dx in -radius..=radius {
                if dx * dx + dy * dy <= r2 {
                    self.put(cx + dx, cy + dy, color);
                }
            }
        }
    }

    pub fn text(&mut self, x: i32, y: i32, scale: i32, color: u32, text: &str) {
        if scale <= 0 {
            return;
        }
        let mut cursor_x = x;
        let max_x = x.saturating_add(text_width(text, scale));
        if y >= self.height || y + 7 * scale <= 0 || max_x <= 0 || x >= self.width {
            return;
        }
        for &byte in text.as_bytes() {
            self.draw_glyph(cursor_x, y, scale, glyph(byte), color);
            cursor_x += 6 * scale;
            if cursor_x >= self.width {
                break;
            }
        }
    }

    /// Draw as much of `text` as fits in `max_w` pixels.
    pub fn text_fit(&mut self, x: i32, y: i32, scale: i32, max_w: i32, color: u32, text: &str) {
        if scale <= 0 || max_w < 5 * scale {
            return;
        }
        let mut cursor_x = x;
        let max_x = x.saturating_add(max_w);
        for &byte in text.as_bytes() {
            if cursor_x + 5 * scale > max_x {
                break;
            }
            self.draw_glyph(cursor_x, y, scale, glyph(byte), color);
            cursor_x += 6 * scale;
        }
    }

    pub fn arrow_cursor(&mut self, x: i32, y: i32, scale: i32, fill: u32, outline: u32) {
        if scale <= 0 {
            return;
        }
        const ARROW: [(u16, u8); 19] = [
            (0b1000_0000_0000, 1),
            (0b1100_0000_0000, 2),
            (0b1110_0000_0000, 3),
            (0b1111_0000_0000, 4),
            (0b1111_1000_0000, 5),
            (0b1111_1100_0000, 6),
            (0b1111_1110_0000, 7),
            (0b1111_1111_0000, 8),
            (0b1111_1111_1000, 9),
            (0b1111_1111_1100, 10),
            (0b1111_1111_1110, 11),
            (0b1111_1111_0000, 8),
            (0b1111_0111_0000, 7),
            (0b1110_0011_1000, 7),
            (0b1100_0011_1000, 7),
            (0b1000_0001_1100, 6),
            (0b0000_0001_1100, 6),
            (0b0000_0000_1100, 4),
            (0b0000_0000_0100, 3),
        ];
        for &(dx, dy) in &[
            (-1, 0),
            (1, 0),
            (0, -1),
            (0, 1),
            (-1, -1),
            (1, 1),
            (-1, 1),
            (1, -1),
        ] {
            for (row, &(bits, width)) in ARROW.iter().enumerate() {
                for col in 0..width as i32 {
                    if bits & (1 << (11 - col)) != 0 {
                        self.fill_rect(
                            x + dx * scale + col * scale,
                            y + dy * scale + row as i32 * scale,
                            scale,
                            scale,
                            outline,
                        );
                    }
                }
            }
        }
        for (row, &(bits, width)) in ARROW.iter().enumerate() {
            for col in 0..width as i32 {
                if bits & (1 << (11 - col)) != 0 {
                    self.fill_rect(x + col * scale, y + row as i32 * scale, scale, scale, fill);
                }
            }
        }
    }
}

/// Small stack-formatted ASCII line builder: no allocator, no `fmt`.
pub struct LineBuf {
    // Only `bytes[..len]` is ever read. Keeping the backing storage
    // uninitialised avoids a 128-byte memset in every formatter call, which
    // is noticeable when QEMU is emulating the guest CPU on a phone.
    bytes: [core::mem::MaybeUninit<u8>; 128],
    len: usize,
}

impl Default for LineBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl LineBuf {
    pub const fn new() -> Self {
        Self {
            bytes: [const { core::mem::MaybeUninit::uninit() }; 128],
            len: 0,
        }
    }

    pub fn clear(&mut self) {
        self.len = 0;
    }

    pub fn push_byte(&mut self, byte: u8) {
        if self.len < self.bytes.len() {
            self.bytes[self.len].write(byte);
            self.len += 1;
        }
    }

    pub fn push_str(&mut self, s: &str) {
        for &byte in s.as_bytes() {
            self.push_byte(byte);
        }
    }

    pub fn push_usize(&mut self, mut value: usize) {
        let mut digits = [0u8; 20];
        let mut count = 0usize;
        if value == 0 {
            self.push_byte(b'0');
            return;
        }
        while value > 0 {
            digits[count] = b'0' + (value % 10) as u8;
            count += 1;
            value /= 10;
        }
        while count > 0 {
            count -= 1;
            self.push_byte(digits[count]);
        }
    }

    pub fn push_u64(&mut self, mut value: u64) {
        let mut digits = [0u8; 20];
        let mut count = 0usize;
        if value == 0 {
            self.push_byte(b'0');
            return;
        }
        while value > 0 {
            digits[count] = b'0' + (value % 10) as u8;
            count += 1;
            value /= 10;
        }
        while count > 0 {
            count -= 1;
            self.push_byte(digits[count]);
        }
    }

    pub fn push_hex_u64(&mut self, value: u64) {
        if value == 0 {
            self.push_byte(b'0');
            return;
        }
        let mut started = false;
        let mut shift = 60u32;
        loop {
            let nibble = ((value >> shift) & 0xf) as u8;
            if nibble != 0 || started {
                started = true;
                self.push_byte(if nibble < 10 {
                    b'0' + nibble
                } else {
                    b'A' + (nibble - 10)
                });
            }
            if shift == 0 {
                break;
            }
            shift -= 4;
        }
    }

    pub fn as_str(&self) -> &str {
        // SAFETY: every index below `len` was initialized by `push_byte`
        // before `len` was advanced past it.
        let bytes =
            unsafe { core::slice::from_raw_parts(self.bytes.as_ptr().cast::<u8>(), self.len) };
        core::str::from_utf8(bytes).unwrap_or("")
    }
}

/// Real values captured while the kernel brings up virtio-gpu.
#[derive(Clone, Copy)]
pub struct BootDisplayInfo<'a> {
    pub width: u32,
    pub height: u32,
    pub bpp: u32,
    pub line_length: u32,
    pub smem_len: u64,
    pub yres_virtual: u32,
    pub frames: u32,
    pub phys: u64,
    pub cpu_count: u32,
    pub dram_bytes: u64,
    pub heap_total: u64,
    pub heap_used: u64,
    pub timebase_hz: u64,
    pub kernel_version: &'a str,
    pub arch: &'a str,
    pub build_kind: &'a str,
    pub bootargs: &'a str,
}

fn bytes_to_mb(bytes: u64) -> u64 {
    bytes / (1024 * 1024)
}

fn fill_card(g: &mut Gfx, x: i32, y: i32, w: i32, h: i32, accent: u32) {
    g.fill_rect(x, y, w, h, PANEL);
    g.frame_rect(x, y, w, h, 2, BORDER);
    g.fill_rect(x + 2, y + 2, 4, h - 4, accent);
}

fn draw_meter(g: &mut Gfx, x: i32, y: i32, w: i32, h: i32, percent: u64, color: u32) {
    if w <= 0 || h <= 0 {
        return;
    }
    g.fill_rect(x, y, w, h, SECTION);
    g.frame_rect(x, y, w, h, 1, BORDER);
    let pct = percent.min(100);
    let fill_w = ((w - 4) as u64 * pct / 100) as i32;
    if fill_w > 0 {
        g.fill_rect(x + 2, y + 2, fill_w, h - 4, color);
    }
}

/// Paint the real boot-time dashboard that replaces the old colour test card.
///
/// Every number comes from the live boot: scanout geometry from virtio-gpu,
/// active harts from the device tree, DRAM from the parsed memory windows, and
/// heap usage from the kernel allocator. The screen is a snapshot, not a live
/// process; the `/bin/fb-paint` console refreshes the same values continuously.
pub fn draw_boot_dashboard(g: &mut Gfx, info: &BootDisplayInfo<'_>) {
    if g.width <= 0 || g.height <= 0 {
        return;
    }
    let compact = g.width < 900 || g.height < 600;
    let large = g.width >= 1200 || g.height >= 900;
    let xlarge = g.height >= 900;
    let margin = if compact {
        16
    } else if xlarge {
        28
    } else {
        24
    };
    let header_h = if xlarge {
        84
    } else if compact {
        56
    } else {
        68
    };
    let hint_h = if compact {
        38
    } else if xlarge {
        54
    } else {
        44
    };
    let gap = if compact { 10 } else { 16 };

    g.clear(BG);
    g.fill_rect(0, 0, g.width, header_h, HEADER);
    g.fill_rect(0, header_h - 4, g.width, 4, CYAN);
    g.fill_rect(0, header_h - 7, g.width, 2, PURPLE);

    let title_scale = if large { 3 } else { 2 };
    let title_y = if header_h >= 68 { 18 } else { 14 };
    g.text(margin, title_y, title_scale, WHITE, "BLUEKERNEL RV64");
    let tag = "BOOT DASHBOARD / REAL PARAMETERS";
    let tag_scale = if g.width >= 1100 { 2 } else { 1 };
    let tag_w = text_width(tag, tag_scale);
    let tag_x = (g.width - margin - tag_w).max(margin);
    let tag_y = title_y + (7 * title_scale - 7 * tag_scale) / 2;
    g.text_fit(tag_x, tag_y, tag_scale, g.width - margin - tag_x, CYAN, tag);

    // Small live status pill in the header.
    let pill = "BOOT DISPLAY ONLINE";
    let pill_scale = 1;
    let pill_w = text_width(pill, pill_scale) + 18;
    let pill_x = margin;
    let pill_y = title_y + 7 * title_scale + 8;
    if pill_y + 16 < header_h - 8 && g.width >= 1000 {
        g.fill_rect(pill_x, pill_y, pill_w, 16, 0xff12_3a2c);
        g.frame_rect(pill_x, pill_y, pill_w, 16, 1, GREEN);
        g.filled_circle(pill_x + 8, pill_y + 8, 3, GREEN);
        g.text(pill_x + 15, pill_y + 5, 1, GREEN, pill);
    }

    let top = header_h + gap.max(12);
    let bottom = g.height - margin;
    let hint_y = bottom - hint_h;
    let grid_bottom = hint_y - gap;
    let grid_h = (grid_bottom - top).max(4);
    let grid_w = g.width - 2 * margin;
    let card_w = (grid_w - gap) / 2;
    let card_h = (grid_h - gap) / 2;

    let cards = [
        (margin, top, card_w, card_h, CYAN),
        (margin + card_w + gap, top, card_w, card_h, GREEN),
        (margin, top + card_h + gap, card_w, card_h, PURPLE),
        (
            margin + card_w + gap,
            top + card_h + gap,
            card_w,
            card_h,
            YELLOW,
        ),
    ];
    for &(x, y, w, h, accent) in &cards {
        fill_card(g, x, y, w, h, accent);
    }

    let pad = if compact { 10 } else { 16 };
    let title_s = if large { 2 } else { 1 };
    let big_s = if xlarge && card_w >= 560 {
        4
    } else if large {
        3
    } else {
        2
    };
    let line_s = if large { 2 } else { 1 };
    let step = if xlarge {
        34
    } else if large {
        26
    } else if compact {
        13
    } else {
        20
    };
    let title_h = 7 * title_s;
    let big_h = 7 * big_s;

    // ---- Card 1: display / framebuffer ----
    {
        let (cx, cy, cw, ch, _) = cards[0];
        let x = cx + pad + 6;
        let max_w = cw - 2 * pad - 6;
        let mut y = cy + pad;
        g.text(x, y, title_s, CYAN, "DISPLAY / FRAMEBUFFER");
        y += title_h + if compact { 4 } else { 8 };
        let mut line = LineBuf::new();
        line.push_usize(info.width as usize);
        line.push_str(" X ");
        line.push_usize(info.height as usize);
        line.push_str(" / ");
        line.push_usize(info.bpp as usize);
        line.push_str(" BPP");
        g.text_fit(x, y, big_s, max_w, WHITE, line.as_str());
        y += big_h + if compact { 4 } else { 10 };

        line = LineBuf::new();
        line.push_str("STRIDE ");
        line.push_usize(info.line_length as usize);
        line.push_str(" B / ");
        let stride_px = if info.bpp == 0 {
            0
        } else {
            info.line_length as usize * 8 / info.bpp as usize
        };
        line.push_usize(stride_px);
        line.push_str(" PX");
        g.text_fit(x, y, line_s, max_w, SOFT, line.as_str());
        y += step;

        line = LineBuf::new();
        line.push_str("SMEM ");
        line.push_u64(bytes_to_mb(info.smem_len));
        line.push_str(" MB / YVIRT ");
        line.push_usize(info.yres_virtual as usize);
        g.text_fit(x, y, line_s, max_w, SOFT, line.as_str());
        y += step;

        line = LineBuf::new();
        if info.frames >= 2 {
            line.push_str("BUFFER DOUBLE 2X / ");
        } else {
            line.push_str("BUFFER SINGLE / ");
        }
        line.push_usize(info.frames as usize);
        line.push_str(" FRAME");
        if info.frames != 1 {
            line.push_byte(b'S');
        }
        g.text_fit(
            x,
            y,
            line_s,
            max_w,
            if info.frames >= 2 { GREEN } else { YELLOW },
            line.as_str(),
        );
        y += step;

        line = LineBuf::new();
        line.push_str("SCANOUT PHYS 0X");
        line.push_hex_u64(info.phys);
        g.text_fit(x, y, line_s, max_w, MUTED, line.as_str());
        y += step;

        // A compact eight-colour proof strip, not a full-screen test card.
        let swatch_h = if compact {
            16
        } else if xlarge {
            42
        } else {
            26
        };
        if y + swatch_h + 14 < cy + ch {
            let swatches = [WHITE, YELLOW, CYAN, GREEN, PINK, RED, BLUE, 0xff00_0000];
            let sw = max_w / swatches.len() as i32;
            for (index, &color) in swatches.iter().enumerate() {
                let w = if index + 1 == swatches.len() {
                    max_w - sw * index as i32
                } else {
                    sw
                };
                g.fill_rect(x + index as i32 * sw, y, w, swatch_h, color);
            }
            g.frame_rect(x - 1, y - 1, max_w + 2, swatch_h + 2, 1, BORDER);
            y += swatch_h + 4;
            g.text_fit(x, y, 1, max_w, MUTED, "BGRX8888 / 8 COLOUR PROOF");
        }
        let foot = "FB0 / VIRTIO-GPU / MMAP SHARED";
        let foot_y = cy + ch - pad - 7;
        g.text_fit(x, foot_y, 1, max_w, DIM, foot);
    }

    // ---- Card 2: CPU / memory ----
    {
        let (cx, cy, cw, ch, _) = cards[1];
        let x = cx + pad + 6;
        let max_w = cw - 2 * pad - 6;
        let mut y = cy + pad;
        g.text(x, y, title_s, GREEN, "CPU / MEMORY / ALLOCATOR");
        y += title_h + if compact { 4 } else { 8 };
        let mut line = LineBuf::new();
        line.push_usize(info.cpu_count as usize);
        line.push_str(" HARTS ONLINE");
        g.text_fit(x, y, big_s, max_w, WHITE, line.as_str());
        y += big_h + if compact { 4 } else { 10 };

        line = LineBuf::new();
        line.push_str("DRAM ");
        line.push_u64(bytes_to_mb(info.dram_bytes));
        line.push_str(" MB / HEAP ");
        line.push_u64(bytes_to_mb(info.heap_total));
        line.push_str(" MB");
        g.text_fit(x, y, line_s, max_w, SOFT, line.as_str());
        y += step;

        let heap_used_mb = bytes_to_mb(info.heap_used);
        let percent = info
            .heap_used
            .saturating_mul(100)
            .checked_div(info.heap_total)
            .unwrap_or(0)
            .min(100);
        line = LineBuf::new();
        line.push_str("HEAP USED ");
        line.push_u64(heap_used_mb);
        line.push_str(" MB / ");
        line.push_usize(percent as usize);
        line.push_str("%");
        g.text_fit(x, y, line_s, max_w, YELLOW, line.as_str());
        y += step;

        let bar_h = if compact {
            12
        } else if xlarge {
            28
        } else {
            18
        };
        if y + bar_h + step < cy + ch {
            draw_meter(g, x, y, max_w, bar_h, percent, GREEN);
            y += bar_h + if compact { 5 } else { 10 };
        }

        line = LineBuf::new();
        line.push_str("TIMEBASE ");
        line.push_u64(info.timebase_hz / 1000);
        line.push_str(" KHZ / PAGE 4 KB");
        g.text_fit(x, y, line_s, max_w, MUTED, line.as_str());
        y += step;

        line = LineBuf::new();
        line.push_str("DRAM TOTAL ");
        line.push_u64(bytes_to_mb(info.dram_bytes));
        line.push_str(" MB FROM DTB");
        g.text_fit(x, y, line_s, max_w, MUTED, line.as_str());

        let foot = "DT DISCOVERY / RUNTIME CPU COUNT";
        let foot_y = cy + ch - pad - 7;
        g.text_fit(x, foot_y, 1, max_w, DIM, foot);
    }

    // ---- Card 3: kernel / boot ----
    {
        let (cx, cy, cw, ch, _) = cards[2];
        let x = cx + pad + 6;
        let max_w = cw - 2 * pad - 6;
        let mut y = cy + pad;
        g.text(x, y, title_s, PURPLE, "KERNEL / REAL BOOT INFO");
        y += title_h + if compact { 4 } else { 8 };
        g.text_fit(x, y, big_s, max_w, WHITE, info.kernel_version);
        y += big_h + if compact { 4 } else { 10 };

        let mut line = LineBuf::new();
        line.push_str("ARCH ");
        line.push_str(info.arch);
        line.push_str(" / ");
        line.push_str(info.build_kind);
        line.push_str(" BUILD");
        g.text_fit(x, y, line_s, max_w, SOFT, line.as_str());
        y += step;

        line = LineBuf::new();
        line.push_str("CMDLINE ");
        if info.bootargs.is_empty() {
            line.push_str("(EMPTY)");
        } else {
            line.push_str(info.bootargs);
        }
        g.text_fit(x, y, line_s, max_w, SOFT, line.as_str());
        y += step;

        g.text_fit(x, y, line_s, max_w, MUTED, "ROOT TMPFS / INITRAMFS READY");
        y += step;

        if compact {
            g.text_fit(x, y, 1, max_w, MUTED, "SHELL /INIT + /BIN/FB-PAINT");
        } else {
            g.text_fit(x, y, line_s, max_w, MUTED, "SHELL /INIT + /BIN/FB-PAINT");
        }

        let foot = "SNAPSHOT TAKEN AT DISPLAY INIT";
        let foot_y = cy + ch - pad - 7;
        g.text_fit(x, foot_y, 1, max_w, DIM, foot);
    }

    // ---- Card 4: interactive console ----
    {
        let (cx, cy, cw, ch, _) = cards[3];
        let x = cx + pad + 6;
        let max_w = cw - 2 * pad - 6;
        let mut y = cy + pad;
        g.text(x, y, title_s, YELLOW, "INTERACTIVE / TEST CONSOLE");
        y += title_h + if compact { 4 } else { 8 };
        g.text_fit(x, y, big_s, max_w, WHITE, "RUN /BIN/FB-PAINT");
        y += big_h + if compact { 4 } else { 10 };

        g.text_fit(x, y, line_s, max_w, SOFT, "POINTER MOVE + CLICK + DRAG");
        y += step;
        g.text_fit(
            x,
            y,
            line_s,
            max_w,
            SOFT,
            "KEYS 1-4 TABS / ENTER CLICK / Q QUIT",
        );
        y += step;
        g.text_fit(
            x,
            y,
            line_s,
            max_w,
            MUTED,
            "PAGES DASHBOARD DISPLAY INPUT MOTION",
        );
        y += step;
        g.text_fit(x, y, line_s, max_w, MUTED, "SMOKE /BIN/FB-PAINT --SMOKE");

        if !compact && y + step + 12 < cy + ch - pad - 12 {
            y += step;
            g.fill_rect(x, y, max_w, 1, BORDER);
            y += 6;
            g.text_fit(
                x,
                y,
                1,
                max_w,
                GREEN,
                "LIVE VALUES REFRESH FROM /PROC AND IOCTL",
            );
        }

        let foot = "BOOT SCREEN STATIC / APP IS LIVE";
        let foot_y = cy + ch - pad - 7;
        g.text_fit(x, foot_y, 1, max_w, DIM, foot);
    }

    // ---- Footer hint ----
    g.fill_rect(margin, hint_y, grid_w, hint_h, PANEL_ALT);
    g.frame_rect(margin, hint_y, grid_w, hint_h, 2, BORDER);
    let hint = "SYSTEM READY - START /BIN/FB-PAINT FOR LIVE PARAMETERS AND MOUSE CONTROL";
    let hint_scale = if large { 2 } else { 1 };
    let hint_w = text_width(hint, hint_scale);
    let hint_x = margin + ((grid_w - hint_w) / 2).max(8);
    let hint_text_y = hint_y + (hint_h - 7 * hint_scale) / 2;
    g.text_fit(hint_x, hint_text_y, hint_scale, grid_w - 16, CYAN, hint);
}
