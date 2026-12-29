use pengvin_mod::detours::{DetourDesc, HOOK_OK};
use pengvin_mod::Host;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::OnceLock;
use std::time::Instant;

const RESOLVER: usize = 0x027F3800;
const SYNC: usize = 0x01F69F10;
// Whole push/sub instructions, covering the host's five-byte jump. The
// guide's longer identification signatures both end inside the next mov.
const RESOLVER_BYTES: [u8; 8] = [0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x28];
const SYNC_BYTES: [u8; 6] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x28];
static UI_FALLBACK: AtomicBool = AtomicBool::new(false);
static RESOLVER_NEXT: AtomicUsize = AtomicUsize::new(0);
static SYNC_NEXT: AtomicUsize = AtomicUsize::new(0);
static CLOCK: OnceLock<Instant> = OnceLock::new();
const INACTIVE: u64 = u64::MAX;
static PULSE: AtomicU64 = AtomicU64::new(INACTIVE);

fn millis() -> u64 {
    CLOCK.get_or_init(Instant::now).elapsed().as_millis() as u64
}

pub fn enable(active: bool) {
    if active {
        let _ = PULSE.compare_exchange(INACTIVE, 0, Relaxed, Relaxed);
    } else {
        PULSE.store(INACTIVE, Relaxed);
    }
}

fn publish(slot: &AtomicU64, kind: u32, ms: u64) {
    if matches!(kind, 1..=4 | 6) {
        let _ = slot.try_update(Relaxed, Relaxed, |old| {
            (old != INACTIVE).then_some((ms << 8) | u64::from(kind))
        });
    }
}

fn active_kind(pulse: u64, ms: u64) -> u8 {
    if pulse != INACTIVE && ms.saturating_sub(pulse >> 8) < 400 {
        pulse as u8
    } else {
        0
    }
}

pub fn kind() -> u8 {
    active_kind(PULSE.load(Relaxed), millis())
}

unsafe extern "win64" fn resolve(mgr: *const u8) -> u32 {
    // The host initializes out_original before enabling the link.
    let next: unsafe extern "win64" fn(*const u8) -> u32 =
        std::mem::transmute(RESOLVER_NEXT.load(Acquire));
    let result = next(mgr);
    let _ = std::panic::catch_unwind(|| {
        if result != 0 {
            publish(&PULSE, result, millis());
        }
    });
    result
}

unsafe extern "win64" fn sync(elem: *mut u8, handle: usize) {
    let _ = std::panic::catch_unwind(|| {
        if !elem.is_null() && UI_FALLBACK.load(Relaxed) {
            // Sample under the view lock before the original consumes the dirty mask.
            let word = |offset| elem.add(offset).cast::<u32>().read_unaligned();
            let marker = word(0x184);
            if word(0x14c) & (1 << 18) != 0 && marker != 0 {
                publish(&PULSE, marker, millis());
            }
        }
    });
    let next: unsafe extern "win64" fn(*mut u8, usize) =
        std::mem::transmute(SYNC_NEXT.load(Acquire));
    next(elem, handle);
}

pub fn install(host: Host) -> [Option<u64>; 2] {
    let api = host.raw().detours;
    let link = |rva, bytes: &[u8], callback, next: &AtomicUsize| {
        let desc = DetourDesc {
            size: DetourDesc::SIZE_V1_6,
            flags: 0,
            target: host.title_base() + rva,
            expected: bytes.as_ptr(),
            expected_len: bytes.len(),
            detour: callback,
            out_original: next.as_ptr(),
        };
        let mut handle = 0;
        let status = unsafe { (api.install)(api.ctx, &desc, &mut handle) };
        if status == HOOK_OK {
            Some(handle)
        } else {
            host.log(
                pengvin_mod::LogLevel::Warn,
                &format!("reticle hook {rva:#x} refused (status {status})"),
            );
            None
        }
    };
    let resolver = link(
        RESOLVER,
        &RESOLVER_BYTES,
        resolve as *const () as usize,
        &RESOLVER_NEXT,
    );
    UI_FALLBACK.store(resolver.is_none(), Relaxed);
    let ui = link(SYNC, &SYNC_BYTES, sync as *const () as usize, &SYNC_NEXT);
    let mode = match (resolver.is_some(), ui.is_some()) {
        (true, true) => "resolver with UI fallback",
        (true, false) => "resolver only",
        (false, true) => "UI only (consecutive identical pulses may merge)",
        (false, false) => "unavailable (white firing ring only)",
    };
    host.log(
        pengvin_mod::LogLevel::Info,
        &format!("stock reticle feedback: {mode}"),
    );
    [resolver, ui]
}

#[test]
fn consecutive_pulses_refresh_and_inactive_events_do_not_replay() {
    let slot = AtomicU64::new(0);
    let read = |ms| active_kind(slot.load(Relaxed), ms);
    publish(&slot, 1, 100);
    publish(&slot, 1, 116);
    publish(&slot, 0, 132);
    assert_eq!(read(515), 1);
    assert_eq!(read(516), 0);
    for kind in [2, 3, 4, 6] {
        publish(&slot, kind, 520);
        assert_eq!(read(520), kind as u8);
    }
    slot.store(INACTIVE, Relaxed);
    publish(&slot, 4, 521);
    assert_eq!(read(521), 0);
}

#[cfg(test)]
#[test]
fn observers_forward_arguments_and_preserve_chain_results() {
    unsafe extern "win64" fn next_resolve(mgr: *const u8) -> u32 {
        u32::from(mgr.read())
    }
    unsafe extern "win64" fn next_sync(elem: *mut u8, handle: usize) {
        // Stand-in for the downstream UI consuming the dirty fields.
        elem.add(0x14c).cast::<u32>().write_unaligned(handle as u32);
    }
    RESOLVER_NEXT.store(next_resolve as *const () as usize, Release);
    SYNC_NEXT.store(next_sync as *const () as usize, Release);
    let marker = 6u8;
    let mut elem = [0u8; 0x198];
    elem[0x184] = marker;
    elem[0x14e] = 4;
    unsafe {
        assert_eq!(resolve(&marker), 6);
        assert_eq!(resolve(&marker), 6);
        sync(elem.as_mut_ptr(), 0x42);
    }
    assert_eq!(elem[0x14c..0x150], [0x42, 0, 0, 0]);
    enable(true);
    elem[0x14e] = 4;
    unsafe { sync(elem.as_mut_ptr(), 0) };
    assert_eq!(kind(), 0); // No double publication when the resolver is available.
    UI_FALLBACK.store(true, Relaxed);
    unsafe { sync(elem.as_mut_ptr(), 0) };
    assert_eq!(kind(), 0); // No dirty marker.
    elem[0x14e] = 4;
    unsafe { sync(elem.as_mut_ptr(), 0) };
    assert_eq!(PULSE.load(Relaxed) as u8, 6);
    UI_FALLBACK.store(false, Relaxed);
    enable(false);
}
