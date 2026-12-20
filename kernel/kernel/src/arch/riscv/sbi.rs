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

//! Minimal RISC-V SBI (Supervisor Binary Interface) client for RV64.
//!
//! The current kernel runs in M-mode and talks to timers/IPI through CLINT and
//! to serial through its own drivers. An S-mode kernel or payload cannot touch
//! those M-mode resources directly; it issues `ecall` with the SBI calling
//! convention instead: `a7 = EID`, `a6 = FID`, arguments in `a0..a5`, result
//! `(error, value)` in `a0/a1`. These wrappers are the outbound half needed
//! before bringing up an S-mode payload; they are not on the M-mode boot path
//! yet.
//!
//! Legacy extensions (EIDs 0x00..0x08) are kept alongside the v0.2 TIME/IPI/
//! RFENCE IDs because QEMU virt and most firmware still implement both, and
//! legacy calls are the smallest useful smoke test for a new S-mode payload.

#![allow(dead_code)]

// SBI error codes (returned in a0 as a signed value by v0.2 calls).
pub const SBI_SUCCESS: isize = 0;
pub const SBI_ERR_FAILED: isize = -1;
pub const SBI_ERR_NOT_SUPPORTED: isize = -2;
pub const SBI_ERR_INVALID_PARAM: isize = -3;
pub const SBI_ERR_DENIED: isize = -4;
pub const SBI_ERR_INVALID_ADDRESS: isize = -5;
pub const SBI_ERR_ALREADY_AVAILABLE: isize = -6;

// Legacy extension IDs.
pub const EID_LEGACY_SET_TIMER: usize = 0x00;
pub const EID_LEGACY_CONSOLE_PUTCHAR: usize = 0x01;
pub const EID_LEGACY_CONSOLE_GETCHAR: usize = 0x02;
pub const EID_LEGACY_CLEAR_IPI: usize = 0x03;
pub const EID_LEGACY_SEND_IPI: usize = 0x04;
pub const EID_LEGACY_REMOTE_FENCE_I: usize = 0x05;
pub const EID_LEGACY_REMOTE_SFENCE_VMA: usize = 0x06;
pub const EID_LEGACY_REMOTE_SFENCE_VMA_ASID: usize = 0x07;
pub const EID_LEGACY_SHUTDOWN: usize = 0x08;

// v0.2+ standard extension IDs ("BASE", "TIME", "sIPI", "RFNC", "HSM", "SRST").
pub const EID_BASE: usize = 0x10;
pub const EID_TIME: usize = 0x5449_4D45;
pub const EID_SIPI: usize = 0x0073_4950;
pub const EID_RFENCE: usize = 0x5246_4E43;
pub const EID_HSM: usize = 0x0048_534D;
pub const EID_SRST: usize = 0x5352_5354;

// BASE extension.
pub const FID_BASE_GET_SPEC_VERSION: usize = 0;
pub const FID_BASE_GET_IMPL_ID: usize = 1;
pub const FID_BASE_GET_IMPL_VERSION: usize = 2;
pub const FID_BASE_PROBE_EXTENSION: usize = 3;
pub const FID_BASE_GET_MVENDORID: usize = 4;
pub const FID_BASE_GET_MARCHID: usize = 5;
pub const FID_BASE_GET_MIMPID: usize = 6;
// TIME extension.
pub const FID_TIME_SET_TIMER: usize = 0;
// sIPI extension.
pub const FID_SIPI_SEND_IPI: usize = 0;
// RFENCE extension.
pub const FID_RFENCE_REMOTE_FENCE_I: usize = 0;
pub const FID_RFENCE_REMOTE_SFENCE_VMA: usize = 1;
pub const FID_RFENCE_REMOTE_SFENCE_VMA_ASID: usize = 2;
// HSM extension.
pub const FID_HSM_HART_START: usize = 0;
pub const FID_HSM_HART_STOP: usize = 1;
pub const FID_HSM_HART_GET_STATUS: usize = 2;
// SRST extension.
pub const FID_SRST_SYSTEM_RESET: usize = 0;

/// Raw SBI `ecall`: returns `(error, value)` from `a0`/`a1`.
///
/// Legacy extensions do not follow the error/value convention for all calls
/// (for example legacy console getchar returns the character in `a0`); callers
/// of legacy wrappers below interpret the first word appropriately.
///
/// # Safety
/// Must only be executed from S-mode (or a mode allowed to make SBI calls)
/// with a valid SBI implementation behind `ecall`. The inline asm does not
/// declare memory clobbering beyond the default, since M-mode firmware may
/// touch memory on the caller's behalf.
#[inline]
pub unsafe fn sbi_call(eid: usize, fid: usize, args: [usize; 6]) -> (isize, usize) {
    let [a0, a1, a2, a3, a4, a5] = args;
    let error_raw: usize;
    let value: usize;
    unsafe {
        core::arch::asm!(
            "ecall",
            inlateout("a0") a0 => error_raw,
            inlateout("a1") a1 => value,
            in("a2") a2,
            in("a3") a3,
            in("a4") a4,
            in("a5") a5,
            in("a6") fid,
            in("a7") eid,
            options(nostack),
        );
    }
    (error_raw as isize, value)
}

/// Extended-function call helper using the v0.2+ conventions.
pub unsafe fn sbi_ext(eid: usize, fid: usize, args: [usize; 6]) -> Result<usize, isize> {
    let (error, value) = unsafe { sbi_call(eid, fid, args) };
    if error == SBI_SUCCESS {
        Ok(value)
    } else {
        Err(error)
    }
}

/// SBI implementation IDs returned by BASE get_impl_id.
pub const IMPL_BBL: usize = 0;
pub const IMPL_OPEN_SBI: usize = 1;
pub const IMPL_XSCALE: usize = 2;
pub const IMPL_RUSTSBI: usize = 3;
pub const IMPL_KVM: usize = 4;

/// HSM hart states returned by HART_GET_STATUS.
pub const HSM_STATE_STARTED: usize = 0;
pub const HSM_STATE_STOPPED: usize = 1;
pub const HSM_STATE_STARTING: usize = 2;
pub const HSM_STATE_RETENTIVE: usize = 3;

/// SRST reset types.
pub const SRST_RESET_SHUTDOWN: usize = 0;
pub const SRST_RESET_COLD: usize = 1;
pub const SRST_RESET_WARM: usize = 2;

/// SRST reset reasons.
pub const SRST_REASON_NONE: usize = 0;
pub const SRST_REASON_SYSTEM_FAILURE: usize = 1;

/// Probe whether extension `eid` is implemented.
pub unsafe fn probe_extension(eid: usize) -> Result<usize, isize> {
    unsafe { sbi_ext(EID_BASE, FID_BASE_PROBE_EXTENSION, [eid, 0, 0, 0, 0, 0]) }
}

/// Return `(major, minor)` of the SBI specification implemented by firmware.
pub unsafe fn spec_version() -> Result<(usize, usize), isize> {
    let value = unsafe { sbi_ext(EID_BASE, FID_BASE_GET_SPEC_VERSION, [0; 6])? };
    Ok((value >> 24, value & 0x00ff_ffff))
}

/// Return the SBI implementation ID (see `IMPL_*`).
pub unsafe fn impl_id() -> Result<usize, isize> {
    unsafe { sbi_ext(EID_BASE, FID_BASE_GET_IMPL_ID, [0; 6]) }
}

/// Return the SBI implementation-specific version.
pub unsafe fn impl_version() -> Result<usize, isize> {
    unsafe { sbi_ext(EID_BASE, FID_BASE_GET_IMPL_VERSION, [0; 6]) }
}

/// Send an IPI to one hart using the v0.2 sIPI extension.
pub unsafe fn send_ipi_v02(hartid: usize) -> Result<(), isize> {
    // A one-bit mask based at `hartid` addresses exactly that hart; this avoids
    // shifting by `hartid` (which could exceed the register width).
    match unsafe { sbi_ext(EID_SIPI, FID_SIPI_SEND_IPI, [1, hartid, 0, 0, 0, 0]) } {
        Ok(_) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Request an I-cache fence on a hart mask using the v0.2 RFENCE extension.
pub unsafe fn remote_fence_i_v02(hart_mask: usize) -> Result<(), isize> {
    match unsafe {
        sbi_ext(
            EID_RFENCE,
            FID_RFENCE_REMOTE_FENCE_I,
            [hart_mask, 0, 0, 0, 0, 0],
        )
    } {
        Ok(_) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Request a TLB flush on a hart mask through the v0.2 RFENCE extension.
pub unsafe fn remote_sfence_vma_v02(
    hart_mask: usize,
    start_addr: usize,
    size: usize,
) -> Result<(), isize> {
    match unsafe {
        sbi_ext(
            EID_RFENCE,
            FID_RFENCE_REMOTE_SFENCE_VMA,
            [hart_mask, start_addr, size, 0, 0, 0],
        )
    } {
        Ok(_) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Request a TLB flush for one ASID on a hart mask through v0.2 RFENCE.
pub unsafe fn remote_sfence_vma_asid_v02(
    hart_mask: usize,
    start_addr: usize,
    size: usize,
    asid: usize,
) -> Result<(), isize> {
    match unsafe {
        sbi_ext(
            EID_RFENCE,
            FID_RFENCE_REMOTE_SFENCE_VMA_ASID,
            [hart_mask, start_addr, size, asid, 0, 0],
        )
    } {
        Ok(_) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Start a hart at `start_addr` with `opaque`, using the HSM extension.
pub unsafe fn hart_start(hartid: usize, start_addr: usize, opaque: usize) -> Result<(), isize> {
    match unsafe {
        sbi_ext(
            EID_HSM,
            FID_HSM_HART_START,
            [hartid, start_addr, opaque, 0, 0, 0],
        )
    } {
        Ok(_) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Stop the calling hart through the HSM extension.
pub unsafe fn hart_stop() -> Result<(), isize> {
    match unsafe { sbi_ext(EID_HSM, FID_HSM_HART_STOP, [0; 6]) } {
        Ok(_) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Query a hart's HSM state (see `HSM_STATE_*`).
pub unsafe fn hart_get_status(hartid: usize) -> Result<usize, isize> {
    unsafe { sbi_ext(EID_HSM, FID_HSM_HART_GET_STATUS, [hartid, 0, 0, 0, 0, 0]) }
}

/// Reset or shut down the system through the SRST extension.
pub unsafe fn system_reset(reset_type: usize, reset_reason: usize) -> Result<(), isize> {
    match unsafe {
        sbi_ext(
            EID_SRST,
            FID_SRST_SYSTEM_RESET,
            [reset_type, reset_reason, 0, 0, 0, 0],
        )
    } {
        Ok(_) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Program the S-mode timer through SBI TIME, falling back to legacy set_timer.
pub unsafe fn set_timer(stime_value: usize) -> Result<(), isize> {
    match unsafe { sbi_ext(EID_TIME, FID_TIME_SET_TIMER, [stime_value, 0, 0, 0, 0, 0]) } {
        Ok(_) => Ok(()),
        Err(SBI_ERR_NOT_SUPPORTED) => {
            // Legacy EID 0 takes the absolute time in a0 and reports no error.
            let _ = unsafe { sbi_call(EID_LEGACY_SET_TIMER, 0, [stime_value, 0, 0, 0, 0, 0]) };
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Write one byte to the SBI console (legacy extension, no error word).
pub unsafe fn console_putchar(byte: u8) {
    let _ = unsafe {
        sbi_call(
            EID_LEGACY_CONSOLE_PUTCHAR,
            0,
            [byte as usize, 0, 0, 0, 0, 0],
        )
    };
}

/// Read one byte from the SBI console, if one is available.
///
/// Legacy EID 2 returns `-1` in `a0` when the FIFO is empty and the byte value
/// otherwise, so the raw first word is returned as an `isize`.
pub unsafe fn console_getchar() -> isize {
    let (value, _) = unsafe { sbi_call(EID_LEGACY_CONSOLE_GETCHAR, 0, [0; 6]) };
    value
}

/// Clear the calling hart's pending software interrupt (legacy EID 3).
pub unsafe fn clear_ipi() {
    let _ = unsafe { sbi_call(EID_LEGACY_CLEAR_IPI, 0, [0; 6]) };
}

/// Send an IPI to the harts in `hart_mask` (legacy EID 4).
pub unsafe fn send_ipi(hart_mask: usize) {
    let _ = unsafe { sbi_call(EID_LEGACY_SEND_IPI, 0, [hart_mask, 0, 0, 0, 0, 0]) };
}

/// Request an instruction-cache fence on the harts in `hart_mask` (legacy EID 5).
pub unsafe fn remote_fence_i(hart_mask: usize) {
    let _ = unsafe { sbi_call(EID_LEGACY_REMOTE_FENCE_I, 0, [hart_mask, 0, 0, 0, 0, 0]) };
}

/// Request a TLB flush on the harts in `hart_mask` (legacy EID 6).
pub unsafe fn remote_sfence_vma(hart_mask: usize, start_addr: usize, size: usize) {
    let _ = unsafe {
        sbi_call(
            EID_LEGACY_REMOTE_SFENCE_VMA,
            0,
            [hart_mask, start_addr, size, 0, 0, 0],
        )
    };
}

/// Request a TLB flush for one ASID on the harts in `hart_mask` (legacy EID 7).
pub unsafe fn remote_sfence_vma_asid(
    hart_mask: usize,
    start_addr: usize,
    size: usize,
    asid: usize,
) {
    let _ = unsafe {
        sbi_call(
            EID_LEGACY_REMOTE_SFENCE_VMA_ASID,
            0,
            [hart_mask, start_addr, size, asid, 0, 0],
        )
    };
}

/// Ask SBI firmware to shut the machine down, spinning in `wfi` if the call
/// unexpectedly returns.
pub unsafe fn shutdown() -> ! {
    let _ = unsafe { sbi_call(EID_LEGACY_SHUTDOWN, 0, [0; 6]) };
    loop {
        unsafe { core::arch::asm!("wfi", options(nomem, nostack)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blueos_test_macro::test;

    #[test]
    fn standard_extension_ids_match_the_sbi_strings() {
        assert_eq!(EID_TIME, 0x5449_4D45); // "TIME"
        assert_eq!(EID_SIPI, 0x0073_4950); // "sIPI"
        assert_eq!(EID_RFENCE, 0x5246_4E43); // "RFNC"
        assert_eq!(EID_SRST, 0x5352_5354); // "SRST"
    }

    #[test]
    fn error_codes_are_the_documented_negative_values() {
        assert_eq!(SBI_SUCCESS, 0);
        assert_eq!(SBI_ERR_FAILED, -1);
        assert_eq!(SBI_ERR_NOT_SUPPORTED, -2);
        assert_eq!(SBI_ERR_INVALID_PARAM, -3);
        assert_eq!(SBI_ERR_DENIED, -4);
        assert_eq!(SBI_ERR_INVALID_ADDRESS, -5);
    }

    #[test]
    fn base_extension_ids_and_fids_match_the_specification() {
        assert_eq!(EID_BASE, 0x10);
        assert_eq!(FID_BASE_GET_SPEC_VERSION, 0);
        assert_eq!(FID_BASE_GET_IMPL_ID, 1);
        assert_eq!(FID_BASE_GET_IMPL_VERSION, 2);
        assert_eq!(FID_BASE_PROBE_EXTENSION, 3);
        assert_eq!(FID_HSM_HART_START, 0);
        assert_eq!(FID_HSM_HART_STOP, 1);
        assert_eq!(FID_HSM_HART_GET_STATUS, 2);
        assert_eq!(FID_SRST_SYSTEM_RESET, 0);
    }
}
