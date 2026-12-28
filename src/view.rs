//! Turning the picture, on the title's camera thread.
//!
//! Each frame the title copies its final camera block (RVA 0x0A02CF40) into a frame of its own and
//! builds the view from that copy:
//!
//! ```text
//! 0xA81B12  call copy(frame, final block)
//! 0xA81B24  call build_view(frame, ..)      <- `turn_view`: turns `frame`, never the block
//! 0xA81BEE  call 0x05DB2BD0(frame)          <- `keep_final_clean`: only on some frames
//! ```
//!
//! 0x05DB2BD0 copies `frame` back into the final block, and only when the title moved the far
//! plane. Hooking that alone would not turn the picture, which is already built by then. Left
//! alone it would put the turned frame in the block, to be turned again the next time the title
//! drew without a new camera. So the hook there puts the title's own basis back first.
//!
//! Nothing here waits, allocates or calls the host.

use pengvin_mod::hooks::Regs;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};

use crate::math::{look, project_aim, Angles, Basis};

/// Where the nine basis floats are in a camera frame. The fourth of each row belongs to the title.
const CELLS: [usize; 9] = [0, 1, 2, 4, 5, 6, 8, 9, 10];

type Bits = [u32; 9];
const NO_AIM_MARKER: u64 = u64::MAX;

pub struct View {
    /// 0 while the head turns nothing: PengVIn then skips `turn_view` without calling it.
    pub gate: AtomicU64,
    /// Yaw and pitch in one word, so they are always of one pose.
    yaw_pitch: AtomicU64,
    roll: AtomicU32,
    /// Positive projection scale while testing a floating aim marker, zero otherwise.
    aim_scale: AtomicU32,
    /// Two packed screen coordinates from the same camera frame.
    aim_marker: AtomicU64,
    /// Held for the stash below; a thread that finds it held leaves the frame alone.
    busy: AtomicBool,
    /// The last basis turned: as the title had it, and as it was left.
    own: [AtomicU32; 9],
    turned: [AtomicU32; 9],
}

impl View {
    pub const fn new() -> Self {
        Self {
            gate: AtomicU64::new(0),
            yaw_pitch: AtomicU64::new(0),
            roll: AtomicU32::new(0),
            aim_scale: AtomicU32::new(0),
            aim_marker: AtomicU64::new(NO_AIM_MARKER),
            busy: AtomicBool::new(false),
            own: [const { AtomicU32::new(0) }; 9],
            turned: [const { AtomicU32::new(0) }; 9],
        }
    }

    /// Turns the picture by `head` from the next frame on.
    pub fn set(&self, head: Angles) {
        self.roll.store(head.roll.to_bits(), Relaxed);
        self.yaw_pitch.store(u64::from(head.yaw.to_bits()) << 32 | u64::from(head.pitch.to_bits()), Relaxed);
        self.gate.store(u64::from(head != Angles::ZERO), Release);
        if head == Angles::ZERO {
            self.aim_marker.store(NO_AIM_MARKER, Release);
        }
    }

    pub fn set_aim_projection(&self, scale: Option<f32>) {
        self.aim_scale.store(scale.unwrap_or(0.0).to_bits(), Release);
        if scale.is_none() {
            self.aim_marker.store(NO_AIM_MARKER, Release);
        }
    }

    pub fn aim_marker(&self) -> Option<[f32; 2]> {
        let packed = self.aim_marker.load(Acquire);
        if packed == NO_AIM_MARKER || self.aim_scale.load(Acquire) == 0 || self.gate.load(Acquire) == 0 {
            return None;
        }
        Some([f32::from_bits((packed >> 32) as u32), f32::from_bits(packed as u32)])
    }

    fn head(&self) -> Angles {
        let both = self.yaw_pitch.load(Relaxed);
        Angles {
            yaw: f32::from_bits((both >> 32) as u32),
            pitch: f32::from_bits(both as u32),
            roll: f32::from_bits(self.roll.load(Relaxed)),
        }
    }

    /// Runs `work` with the stash, unless another thread has it.
    fn with_stash(&self, work: impl FnOnce()) {
        if !self.busy.swap(true, Acquire) {
            work();
            self.busy.store(false, Release);
        }
    }

    fn turn(&self, found: Bits) -> Option<Bits> {
        // Our own work back again: start from what the title had, not from that.
        let own = if found == load(&self.turned) { load(&self.own) } else { found };
        let basis = to_basis(own);
        let turned = look(basis, self.head());
        let scale = f32::from_bits(self.aim_scale.load(Acquire));
        if scale > 0.0 {
            let mark = turned.and_then(|view| project_aim(basis[1], view, scale));
            let packed = mark.map_or(NO_AIM_MARKER, |[x, y]| {
                u64::from(x.to_bits()) << 32 | u64::from(y.to_bits())
            });
            self.aim_marker.store(packed, Release);
        }
        let turned = to_bits(turned?);
        store(&self.own, own);
        store(&self.turned, turned);
        Some(turned)
    }
}

fn load(cells: &[AtomicU32; 9]) -> Bits {
    cells.each_ref().map(|c| c.load(Relaxed))
}

fn store(cells: &[AtomicU32; 9], bits: Bits) {
    cells.iter().zip(bits).for_each(|(c, b)| c.store(b, Relaxed));
}

fn to_basis(b: Bits) -> Basis {
    let [a, b, c, d, e, f, g, h, i] = b.map(f32::from_bits);
    [[a, b, c], [d, e, f], [g, h, i]]
}

fn to_bits([[a, b, c], [d, e, f], [g, h, i]]: Basis) -> Bits {
    [a, b, c, d, e, f, g, h, i].map(f32::to_bits)
}

/// The camera frame a hooked routine was given as its first argument.
///
/// # Safety
/// `regs` is the live register frame of a routine whose first argument is a camera frame.
unsafe fn frame(regs: *mut Regs) -> Option<*mut u32> {
    let frame = unsafe { regs.as_ref() }?.rcx as *mut u32;
    // The title copies frames with aligned 16-byte moves.
    let addr = frame as usize;
    (addr >= 0x1_0000 && addr.is_multiple_of(16)).then_some(frame)
}

/// # Safety
/// `frame` is a camera frame no other thread is using.
unsafe fn read(frame: *const u32) -> Bits {
    CELLS.map(|i| unsafe { frame.add(i).read() })
}

/// # Safety
/// As for [`read`].
unsafe fn write(frame: *mut u32, bits: Bits) {
    CELLS.iter().zip(bits).for_each(|(&i, b)| unsafe { frame.add(i).write(b) });
}

/// Before the title builds its view from the frame in `rcx`: turns that frame by the head.
///
/// # Safety
/// `user` is the address of a `'static` [`View`]; `regs` as for [`frame`].
pub unsafe extern "C" fn turn_view(user: usize, regs: *mut Regs) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (Some(view), Some(frame)) = (unsafe { (user as *const View).as_ref() }, unsafe { frame(regs) }) else {
            return;
        };
        view.with_stash(|| {
            if let Some(turned) = view.turn(unsafe { read(frame) }) {
                unsafe { write(frame, turned) };
            }
        });
    }));
}

/// Before the title copies the frame in `rcx` into its final camera block: puts back the basis the
/// title had, if the frame is one we turned. Never gated, as the gate may close in between.
///
/// # Safety
/// As for [`turn_view`].
pub unsafe extern "C" fn keep_final_clean(user: usize, regs: *mut Regs) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (Some(view), Some(frame)) = (unsafe { (user as *const View).as_ref() }, unsafe { frame(regs) }) else {
            return;
        };
        view.with_stash(|| {
            if unsafe { read(frame) } == load(&view.turned) {
                unsafe { write(frame, load(&view.own)) };
            }
        });
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A camera frame as the title lays it out, each cell that is not basis holding its own mark.
    #[repr(C, align(16))]
    #[derive(Clone, Copy, PartialEq, Debug)]
    struct Frame([u32; 0x2c]);

    impl Frame {
        fn level() -> Self {
            let mut f = Self(std::array::from_fn(|i| 0x7000_0000 + i as u32));
            for (cell, v) in CELLS.into_iter().zip([1f32, 0., 0., 0., 1., 0., 0., 0., 1.]) {
                f.0[cell] = v.to_bits();
            }
            f
        }

        fn yaw(&self) -> f32 {
            let at = |i: usize| f32::from_bits(self.0[i]);
            (-at(4)).atan2(at(5)).to_degrees()
        }
    }

    type Hook = unsafe extern "C" fn(usize, *mut Regs);

    fn call(hook: Hook, view: &View, frame: &mut Frame) {
        let mut regs = Regs { rcx: std::ptr::from_mut(frame) as u64, ..Regs::default() };
        let before = Regs { ..regs };
        unsafe { hook(std::ptr::from_ref(view) as usize, &mut regs) };
        assert!(regs == before, "registers are left alone");
    }

    fn head(yaw: f32) -> Angles {
        Angles { yaw, ..Angles::ZERO }
    }

    #[test]
    fn only_the_nine_basis_floats_change() {
        let view = View::new();
        view.set(Angles { yaw: 20.0, pitch: 10.0, roll: 5.0 });
        let mut frame = Frame::level();
        call(turn_view, &view, &mut frame);
        let title = Frame::level();
        for i in 0..frame.0.len() {
            assert!(CELLS.contains(&i) || frame.0[i] == title.0[i], "cell {i}");
        }
        assert!((frame.yaw() - 20.0).abs() < 0.01, "{}", frame.yaw());
    }

    #[test]
    fn marker_follows_original_aim_in_the_turned_view() {
        let view = View::new();
        view.set_aim_projection(Some(2.0));
        view.set(head(10.0));
        let mut frame = Frame::level();
        call(turn_view, &view, &mut frame);
        let [x, y] = view.aim_marker().unwrap();
        // A leftward turn puts the original aim to the right of screen centre.
        assert!((x - 2.0 * 10.0_f32.to_radians().tan()).abs() < 0.001);
        assert!(y.abs() < 0.001);
        call(keep_final_clean, &view, &mut frame);
        assert_eq!(frame, Frame::level());
        view.set_aim_projection(None);
        assert_eq!(view.aim_marker(), None);
    }

    #[test]
    fn the_final_block_never_keeps_a_turn_and_turns_never_add_up() {
        let view = View::new();
        let mut last = Frame::level();
        for n in 0..50 {
            // The title draws on without a new camera, writing its frame back every time.
            view.set(head(10.0 + n as f32 * 0.1));
            let mut frame = last;
            call(turn_view, &view, &mut frame);
            assert!((frame.yaw() - 10.0 - n as f32 * 0.1).abs() < 0.01, "{n}: {}", frame.yaw());
            if n % 7 == 0 {
                // The gate closing in between changes nothing.
                view.set(Angles::ZERO);
            }
            call(keep_final_clean, &view, &mut frame);
            last = frame;
            assert_eq!(last, Frame::level(), "{n}");
        }
    }

    #[test]
    fn a_turned_frame_handed_in_again_is_not_turned_twice() {
        let view = View::new();
        let mut frame = Frame::level();
        for yaw in [10.0, 10.0, 25.0, -40.0] {
            view.set(head(yaw));
            call(turn_view, &view, &mut frame);
            assert!((frame.yaw() - yaw).abs() < 0.01, "{yaw}: {}", frame.yaw());
        }
    }

    #[test]
    fn frames_that_are_not_cameras_or_not_ours_are_left_alone() {
        let view = View::new();
        view.set(head(20.0));
        let mut bad = Frame::level();
        bad.0[5] = f32::NAN.to_bits();
        let was = bad;
        call(turn_view, &view, &mut bad);
        assert_eq!(bad, was);

        let mut other = Frame::level();
        call(keep_final_clean, &view, &mut other);
        assert_eq!(other, Frame::level());

        // Held elsewhere: the title's picture for one frame, never a wait.
        view.busy.store(true, Relaxed);
        call(turn_view, &view, &mut other);
        assert_eq!(other, Frame::level());

        let user = std::ptr::from_ref(&view) as usize;
        let mut null = Regs::default();
        let mut odd = Regs { rcx: std::ptr::from_mut(&mut other) as u64 + 4, ..Regs::default() };
        for hook in [turn_view as Hook, keep_final_clean] {
            unsafe {
                hook(user, std::ptr::null_mut());
                hook(0, &mut null);
                hook(user, &mut null);
                hook(user, &mut odd);
            }
        }
        assert_eq!(other, Frame::level());
    }

    #[test]
    fn the_gate_is_open_only_while_the_head_turns_something() {
        let view = View::new();
        for (head, open) in [(head(3.0), 1), (Angles::ZERO, 0), (Angles { roll: 1.0, ..Angles::ZERO }, 1)] {
            view.set(head);
            assert_eq!(view.gate.load(Relaxed), open);
            assert_eq!(view.head(), head);
        }
    }

    #[test]
    fn clobbered_rcx_values_are_safely_ignored() {
        let view = View::new();
        view.set(head(15.0));
        let mut frame = Frame::level();
        call(turn_view, &view, &mut frame);
        let turned = frame;

        // Volatile/clobbered rcx values (flag byte, rejected-frame counts incl. 0x10,
        // and unaligned pointers) must never be dereferenced or disturb the saved basis.
        let user = std::ptr::from_ref(&view) as usize;
        for bad in [0u64, 1, 0x10, 0x20, 0x100, std::ptr::from_mut(&mut frame) as u64 + 4] {
            let mut regs = Regs { rcx: bad, ..Regs::default() };
            let before = Regs { ..regs };
            unsafe { keep_final_clean(user, &mut regs) };
            assert!(regs == before, "registers are left alone for rcx={bad:#x}");
        }
        assert_eq!(frame, turned);

        // Valid frame pointer in rcx still restores the title's clean basis.
        call(keep_final_clean, &view, &mut frame);
        assert_eq!(frame, Frame::level());
    }
}
