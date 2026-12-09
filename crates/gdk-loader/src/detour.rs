//! x86-64 function detours and replacements verified by prologue bytes.
//!
//! Used by data-driven runtime hooks before title threads start. Every site
//! verifies the expected prologue bytes in full before modifying memory, places
//! trampolines in a page allocated within 32-bit `rel32` reach of the image,
//! restores original page protections, and flushes the instruction cache.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, VirtualProtect,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// `jmp [rip+0]` followed by 64-bit absolute target.
const JUMP: [u8; 6] = [0xFF, 0x25, 0, 0, 0, 0];
const JUMP_LEN: usize = JUMP.len() + 8;
const MAX_DISPLACED: usize = 19;
const SLOT: usize = (JUMP_LEN + MAX_DISPLACED + JUMP_LEN).next_multiple_of(16);
const PAGE: usize = 0x1000;
const REACH: usize = 0x6000_0000;

static PAGES: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

#[derive(Debug, thiserror::Error)]
pub enum DetourError {
    #[error("displaced prologue length must be in 5..={MAX_DISPLACED}, got {0}")]
    Length(usize),
    #[error("RIP-relative displacement offset {0} lies outside displaced bytes")]
    Displacement(usize),
    #[error("prologue bytes at {0:#x} do not match expected signature")]
    Mismatch(usize),
    #[error("no free trampoline page near {0:#x}")]
    NoRoom(usize),
    #[error("address {0:#x} is outside 32-bit relative branch reach")]
    Reach(usize),
    #[error("VirtualProtect failed at {0:#x}")]
    Protect(usize),
}

fn alloc_slot(
    pages: &mut Vec<(usize, usize)>,
    image_base: usize,
    image_size: usize,
    target: usize,
) -> Result<(usize, usize, usize), DetourError> {
    let serves = |&(page, used): &(usize, usize)| {
        page.abs_diff(target) <= REACH && used + SLOT <= PAGE
    };
    let idx = match pages.iter().position(serves) {
        Some(i) => i,
        None => {
            let p = crate::tls::near_image(image_base, image_size.min((1 << 30) - 1), PAGE)
                .or_else(|_| crate::tls::near_image(target, 0, PAGE))
                .map_err(|_| DetourError::NoRoom(target))?;
            pages.push((p as usize, 0));
            pages.len() - 1
        }
    };
    let (page, used) = pages[idx];
    Ok((idx, page, used))
}

/// Detours function at `target` whose prologue matches `displaced` to `hook`,
/// storing the callable original-function trampoline address in `original`.
///
/// # Safety
/// `target` must point to mapped executable code at a function boundary whose
/// first `displaced.len()` bytes are whole instructions without internal branch
/// targets or unadjusted relative branches. `hook` must match the target's ABI,
/// and no title thread may be executing `target` concurrently.
pub unsafe fn detour(
    image_base: usize,
    image_size: usize,
    target: usize,
    displaced: &[u8],
    rip_relative: &[usize],
    hook: usize,
    original: &AtomicUsize,
) -> Result<(), DetourError> {
    let len = displaced.len();
    if !(5..=MAX_DISPLACED).contains(&len) {
        return Err(DetourError::Length(len));
    }
    if let Some(&at) = rip_relative.iter().find(|&&at| at + 4 > len) {
        return Err(DetourError::Displacement(at));
    }
    // SAFETY: `target` is mapped readable code of at least `len` bytes by caller contract.
    if unsafe { std::slice::from_raw_parts(target as *const u8, len) } != displaced {
        return Err(DetourError::Mismatch(target));
    }
    let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
    let (idx, page, used) = alloc_slot(&mut pages, image_base, image_size, target)?;
    let relay = page + used;
    let copy = relay + JUMP_LEN;

    let mut code = Vec::with_capacity(SLOT);
    code.extend_from_slice(&JUMP);
    code.extend_from_slice(&(hook as u64).to_le_bytes());
    code.extend_from_slice(displaced);
    for &at in rip_relative {
        let field = JUMP_LEN + at;
        let old = i32::from_le_bytes(code[field..field + 4].try_into().expect("4-byte disp"));
        let aimed = (target + at + 4).wrapping_add_signed(old as isize);
        let new = i32::try_from(aimed as i64 - (copy + at + 4) as i64)
            .map_err(|_| DetourError::Reach(aimed))?;
        code[field..field + 4].copy_from_slice(&new.to_le_bytes());
    }
    code.extend_from_slice(&JUMP);
    code.extend_from_slice(&((target + len) as u64).to_le_bytes());
    let jump = i32::try_from(relay as i64 - (target + 5) as i64)
        .map_err(|_| DetourError::Reach(relay))?;

    // SAFETY: `page` is our private trampoline page and `target` was verified above
    // while no title threads run. Protections are restored and I-cache flushed.
    unsafe {
        let mut target_old = 0u32;
        if VirtualProtect(target as *const _, len, PAGE_EXECUTE_READWRITE, &mut target_old) == 0 {
            return Err(DetourError::Protect(target));
        }
        let mut page_old = 0u32;
        if VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READWRITE, &mut page_old) == 0 {
            VirtualProtect(target as *const _, len, target_old, &mut target_old);
            return Err(DetourError::Protect(page));
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), relay as *mut u8, code.len());
        VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READ, &mut page_old);
        FlushInstructionCache(GetCurrentProcess(), relay as *const _, code.len());

        pages[idx].1 = used + SLOT;
        original.store(copy, Ordering::Release);

        let entry = std::slice::from_raw_parts_mut(target as *mut u8, len);
        entry[0] = 0xE9;
        entry[1..5].copy_from_slice(&jump.to_le_bytes());
        entry[5..].fill(0xCC);
        VirtualProtect(target as *const _, len, target_old, &mut target_old);
        FlushInstructionCache(GetCurrentProcess(), target as *const _, len);
    }
    Ok(())
}

/// Permanently replaces function at `target` whose prologue matches `entry`
/// with `hook` (no original-function trampoline is retained).
///
/// # Safety
/// `target` must point to mapped executable code at a function boundary whose
/// first `entry.len()` bytes match `entry`. `hook` must match the target's ABI,
/// and no title thread may be executing `target` concurrently.
pub unsafe fn replace(
    image_base: usize,
    image_size: usize,
    target: usize,
    entry: &[u8],
    hook: usize,
) -> Result<(), DetourError> {
    let len = entry.len();
    if !(5..=MAX_DISPLACED).contains(&len) {
        return Err(DetourError::Length(len));
    }
    // SAFETY: `target` is mapped readable code of at least `len` bytes by caller contract.
    if unsafe { std::slice::from_raw_parts(target as *const u8, len) } != entry {
        return Err(DetourError::Mismatch(target));
    }
    let jump = if let Ok(direct) = i32::try_from(hook as i64 - (target + 5) as i64) {
        direct
    } else {
        let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
        let (idx, page, used) = alloc_slot(&mut pages, image_base, image_size, target)?;
        let relay = page + used;
        let rel = i32::try_from(relay as i64 - (target + 5) as i64)
            .map_err(|_| DetourError::Reach(relay))?;
        let mut code = Vec::with_capacity(JUMP_LEN);
        code.extend_from_slice(&JUMP);
        code.extend_from_slice(&(hook as u64).to_le_bytes());
        // SAFETY: `page` is our private trampoline page.
        unsafe {
            let mut page_old = 0u32;
            if VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READWRITE, &mut page_old) == 0 {
                return Err(DetourError::Protect(page));
            }
            std::ptr::copy_nonoverlapping(code.as_ptr(), relay as *mut u8, code.len());
            VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READ, &mut page_old);
            FlushInstructionCache(GetCurrentProcess(), relay as *const _, code.len());
        }
        pages[idx].1 = used + SLOT;
        rel
    };

    // SAFETY: `target` was verified above while no title threads run.
    unsafe {
        let mut target_old = 0u32;
        if VirtualProtect(target as *const _, len, PAGE_EXECUTE_READWRITE, &mut target_old) == 0 {
            return Err(DetourError::Protect(target));
        }
        let bytes = std::slice::from_raw_parts_mut(target as *mut u8, len);
        bytes[0] = 0xE9;
        bytes[1..5].copy_from_slice(&jump.to_le_bytes());
        bytes[5..].fill(0xCC);
        VirtualProtect(target as *const _, len, target_old, &mut target_old);
        FlushInstructionCache(GetCurrentProcess(), target as *const _, len);
    }
    Ok(())
}
