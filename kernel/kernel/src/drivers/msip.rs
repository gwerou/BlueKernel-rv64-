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

// Used to write msip register on RV.

/// Where the machine's software-interrupt registers live.
///
/// `Fixed` is a board literal; `Dynamic` is for a board that only learns the
/// address once firmware description has been parsed, and it is resolved on
/// every access instead of being frozen into the type.
pub enum MsipBase {
    Fixed(usize),
    Dynamic(fn() -> usize),
}

impl MsipBase {
    #[inline]
    fn get(&self) -> usize {
        match self {
            Self::Fixed(base) => *base,
            Self::Dynamic(base) => base(),
        }
    }
}

pub struct Msip {
    base: MsipBase,
}

impl Msip {
    pub const fn new(base: usize) -> Self {
        Self {
            base: MsipBase::Fixed(base),
        }
    }

    pub const fn dynamic(base: fn() -> usize) -> Self {
        Self {
            base: MsipBase::Dynamic(base),
        }
    }

    pub fn send_ipi(&self, hart: usize) {
        self.write(hart, 1);
    }

    pub fn clear_ipi(&self, hart: usize) {
        self.write(hart, 0);
    }

    #[inline]
    fn write(&self, hart: usize, value: u32) {
        let addr = self.base.get() + 4 * hart;
        // SAFETY: `new`/`dynamic` received the address of the MSIP block, and
        // each hart's register sits one word further.
        unsafe { (addr as *mut u32).write_volatile(value) };
    }
}
