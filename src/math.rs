//! Head angles and the camera basis they turn.
//!
//! The title's basis is three unit rows, Right, Forward, Up, with Right x Forward = Up; the world
//! is +Z up. Angles are degrees, right-handed for a wearer facing forward: positive yaw turns
//! left, positive pitch looks down, positive roll leans right.

pub const MAX_YAW: f32 = 45.0;
pub const MAX_PITCH: f32 = 30.0;
pub const MAX_ROLL: f32 = 30.0;
/// The steepest the camera is pitched by the head, short of straight up or down.
const STEEPEST: f32 = 89.0;
/// How far from orthonormal the rows may be: what the title's own frame copy accepts.
const TOLERANCE: f32 = 0.01;
/// How fast the camera follows the head, per second.
const FOLLOW: f32 = 18.0;

type Vec3 = [f32; 3];
pub type Basis = [Vec3; 3];

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Angles {
    pub yaw: f32,
    pub pitch: f32,
    pub roll: f32,
}

impl Angles {
    pub const ZERO: Self = Self { yaw: 0.0, pitch: 0.0, roll: 0.0 };

    fn zip(self, other: Self, f: impl Fn(f32, f32) -> f32) -> Self {
        Self {
            yaw: f(self.yaw, other.yaw),
            pitch: f(self.pitch, other.pitch),
            roll: f(self.roll, other.roll),
        }
    }

    pub fn is_finite(self) -> bool {
        self.yaw.is_finite() && self.pitch.is_finite() && self.roll.is_finite()
    }

    /// Too small to see.
    pub fn is_still(self) -> bool {
        [self.yaw, self.pitch, self.roll].iter().all(|a| a.abs() < 0.01)
    }
}

/// Parses `yaw,pitch,roll` text in degrees, or an OpenTrack UDP packet (6 little-endian `f64`
/// values: `x, y, z, yaw, pitch, roll`, optionally followed by a `u32` frame number).
pub fn parse(packet: &[u8]) -> Option<Angles> {
    parse_text(packet).or_else(|| parse_opentrack(packet))
}

fn parse_text(packet: &[u8]) -> Option<Angles> {
    let mut fields = std::str::from_utf8(packet).ok()?.trim().split(',');
    let mut next = || fields.next()?.trim().parse::<f32>().ok();
    let angles = Angles { yaw: next()?, pitch: next()?, roll: next()? };
    angles.is_finite().then_some(angles)
}

fn parse_opentrack(packet: &[u8]) -> Option<Angles> {
    if !matches!(packet.len(), 48 | 52) {
        return None;
    }
    // Reject printable ASCII payloads so malformed long text cannot decode as floats.
    if packet.iter().all(|&b| matches!(b, b'\t' | b'\n' | b'\r' | 0x20..=0x7e)) {
        return None;
    }
    let at = |i: usize| {
        let bytes: [u8; 8] = packet[i * 8..i * 8 + 8].try_into().ok()?;
        let val = f64::from_le_bytes(bytes);
        val.is_finite().then_some(val)
    };
    let (_x, _y, _z) = (at(0)?, at(1)?, at(2)?);
    let (yaw, pitch, roll) = (at(3)?, at(4)?, at(5)?);
    if yaw.abs() > 720.0 || pitch.abs() > 720.0 || roll.abs() > 720.0 {
        return None;
    }
    let angles = Angles { yaw: yaw as f32, pitch: pitch as f32, roll: roll as f32 };
    angles.is_finite().then_some(angles)
}

/// `to - from` the short way round, in -180..=180.
fn turn(to: f32, from: f32) -> f32 {
    (to - from + 180.0).rem_euclid(360.0) - 180.0
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub sensitivity: f32,
    pub deadzone: f32,
    pub invert_yaw: bool,
    pub invert_pitch: bool,
    pub use_roll: bool,
    pub invert_roll: bool,
}

/// Follows the head: from raw poses to the smoothed angles the camera is turned by.
#[derive(Debug, Default)]
pub struct Tracker {
    centre: Option<Angles>,
    offset: Angles,
}

impl Tracker {
    /// The head's next pose becomes straight ahead.
    pub fn recenter(&mut self) {
        *self = Self::default();
    }

    /// Back to the title's own view at once; the centre stays.
    pub fn rest(&mut self) {
        self.offset = Angles::ZERO;
    }

    /// One frame. Without a `pose` the view eases back to the title's.
    pub fn step(&mut self, pose: Option<Angles>, dt: f64, s: &Settings) -> Angles {
        self.step_inner(pose, dt, s, false)
    }

    /// In floating aim mode, restore the original view as soon as the player returns
    /// to the yaw/pitch deadzone, so the stock reticle is aligned as the ring disappears.
    pub fn step_aim(&mut self, pose: Option<Angles>, dt: f64, s: &Settings) -> Angles {
        let s = Settings { use_roll: false, ..*s };
        self.step_inner(pose, dt, &s, true)
    }

    fn step_inner(&mut self, pose: Option<Angles>, dt: f64, s: &Settings, snap_to_center: bool) -> Angles {
        let pose = pose.filter(|p| p.is_finite());
        let target = pose.map_or(Angles::ZERO, |pose| {
            let centre = *self.centre.get_or_insert(pose);
            let axis = |delta: f32, invert: bool, most: f32| {
                // Growing from 0 at the edge, so leaving the deadzone does not jump.
                let past = (delta.abs() - s.deadzone).max(0.0).copysign(delta);
                (past * if invert { -s.sensitivity } else { s.sensitivity }).clamp(-most, most)
            };
            let head = pose.zip(centre, turn);
            Angles {
                yaw: axis(head.yaw, s.invert_yaw, MAX_YAW),
                pitch: axis(head.pitch, s.invert_pitch, MAX_PITCH),
                roll: if s.use_roll { axis(head.roll, s.invert_roll, MAX_ROLL) } else { 0.0 },
            }
        });
        if snap_to_center && pose.is_some() && target == Angles::ZERO {
            self.rest();
            return self.offset;
        }
        let dt = if dt.is_finite() { dt.clamp(0.0, 0.1) as f32 } else { 0.0 };
        let share = 1.0 - (-FOLLOW * dt).exp();
        self.offset = self.offset.zip(target, |from, to| from + (to - from) * share);
        if target == Angles::ZERO && self.offset.is_still() {
            self.offset = Angles::ZERO;
        }
        self.offset
    }
}

fn dot(a: Vec3, b: Vec3) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// Projects the original camera's centre ray into the turned view, in half-screen-height units.
pub fn project_aim(forward: Vec3, [right, turned_forward, up]: Basis, scale: f32) -> Option<[f32; 2]> {
    let depth = dot(forward, turned_forward);
    (depth > 0.0).then(|| {
        let factor = scale / depth;
        [dot(forward, right) * factor, dot(forward, up) * factor]
    })
}

fn cross(a: Vec3, b: Vec3) -> Vec3 {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

/// `a * x + b * y`.
fn mix(a: Vec3, x: f32, b: Vec3, y: f32) -> Vec3 {
    [a[0] * x + b[0] * y, a[1] * x + b[1] * y, a[2] * x + b[2] * y]
}

fn unit(a: Vec3) -> Vec3 {
    let length = dot(a, a).sqrt();
    a.map(|v| v / length)
}

/// Whether the rows are a camera: finite, unit, square to each other and right-handed. NaN fails.
fn is_camera([right, forward, up]: Basis) -> bool {
    let near = |v: f32, want: f32| (v - want).abs() <= TOLERANCE;
    [right, forward, up].iter().all(|r| near(dot(*r, *r), 1.0))
        && near(dot(right, forward), 0.0)
        && near(dot(right, up), 0.0)
        && near(dot(forward, up), 0.0)
        && dot(cross(right, forward), up) > 0.0
}

/// The camera `basis` turned by the head, orthonormal; `None` when `basis` is not a camera's or
/// the angles are not finite.
///
/// Yaw turns about the world's up, so looking sideways while the title's camera is pitched keeps
/// the horizon level. Pitch then turns about the camera's right and roll about its forward.
pub fn look(basis: Basis, head: Angles) -> Option<Basis> {
    if !is_camera(basis) || !head.is_finite() {
        return None;
    }
    let (sin, cos) = head.yaw.clamp(-MAX_YAW, MAX_YAW).to_radians().sin_cos();
    let [right, forward, up] = basis.map(|r| [r[0] * cos - r[1] * sin, r[0] * sin + r[1] * cos, r[2]]);

    let mut rise = -head.pitch.clamp(-MAX_PITCH, MAX_PITCH);
    // Not for a camera that is itself upside down; one looking straight up or down is not.
    if up[2] > -1e-3 {
        // In f64: the f32 one binds to glibc 2.43 when built there, and would not load on older ones.
        let now = f64::from(forward[2].clamp(-1.0, 1.0)).asin().to_degrees() as f32;
        rise = (now + rise).clamp(now.min(-STEEPEST), now.max(STEEPEST)) - now;
    }
    let (sin, cos) = rise.to_radians().sin_cos();
    let (forward, up) = (mix(forward, cos, up, sin), mix(up, cos, forward, -sin));

    let (sin, cos) = head.roll.clamp(-MAX_ROLL, MAX_ROLL).to_radians().sin_cos();
    let right = mix(right, cos, up, -sin);

    let forward = unit(forward);
    let right = unit(mix(right, 1.0, forward, -dot(right, forward)));
    Some([right, forward, cross(right, forward)])
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEVEL: Basis = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    const PLAIN: Settings = Settings {
        sensitivity: 1.0,
        deadzone: 0.0,
        invert_yaw: false,
        invert_pitch: false,
        use_roll: true,
        invert_roll: false,
    };

    fn angles(yaw: f32, pitch: f32, roll: f32) -> Angles {
        Angles { yaw, pitch, roll }
    }

    fn camera(heading: f32, pitch: f32) -> Basis {
        let ((sh, ch), (sp, cp)) = (heading.to_radians().sin_cos(), pitch.to_radians().sin_cos());
        let forward = [-sh * cp, ch * cp, sp];
        let right = [ch, sh, 0.0];
        [right, forward, cross(right, forward)]
    }

    fn close(a: Basis, b: Basis) -> bool {
        a.iter().flatten().zip(b.iter().flatten()).all(|(a, b)| (a - b).abs() < 1e-5)
    }

    #[test]
    fn each_axis_turns_its_own_way_from_a_level_camera() {
        let h = 0.5f32.sqrt();
        let (s, c) = 30f32.to_radians().sin_cos();
        let cases = [
            ("left", angles(45.0, 0.0, 0.0), [[h, h, 0.0], [-h, h, 0.0], [0.0, 0.0, 1.0]]),
            ("right", angles(-45.0, 0.0, 0.0), [[h, -h, 0.0], [h, h, 0.0], [0.0, 0.0, 1.0]]),
            ("down", angles(0.0, 30.0, 0.0), [[1.0, 0.0, 0.0], [0.0, c, -s], [0.0, s, c]]),
            ("up", angles(0.0, -30.0, 0.0), [[1.0, 0.0, 0.0], [0.0, c, s], [0.0, -s, c]]),
            ("lean right", angles(0.0, 0.0, 30.0), [[c, 0.0, -s], [0.0, 1.0, 0.0], [s, 0.0, c]]),
        ];
        for (name, head, want) in cases {
            let got = look(LEVEL, head).unwrap();
            assert!(close(got, want), "{name}: {got:?}");
        }
    }

    #[test]
    fn yaw_and_pitch_add_to_the_cameras_own_and_keep_the_horizon_level() {
        for heading in [0.0, 37.0, 123.0, -170.0] {
            for pitch in [-60.0, -20.0, 0.0, 45.0] {
                let got = look(camera(heading, pitch), angles(25.0, 10.0, 0.0)).unwrap();
                assert!(close(got, camera(heading + 25.0, pitch - 10.0)), "{heading} {pitch}: {got:?}");
                assert!(got[0][2].abs() < 1e-5, "level");
            }
        }
    }

    #[test]
    fn every_result_is_an_orthonormal_right_handed_camera() {
        for heading in (-180..180).step_by(45) {
            for pitch in [-90, -89, -70, -30, 0, 30, 70, 89, 90] {
                for (y, p, r) in [(45., 30., 30.), (-45., -30., -30.), (45., -30., 0.), (1., 2., 3.)] {
                    let [right, forward, up] = look(camera(heading as f32, pitch as f32), angles(y, p, r)).unwrap();
                    for (what, got, want) in [
                        ("rr", dot(right, right), 1.0),
                        ("ff", dot(forward, forward), 1.0),
                        ("uu", dot(up, up), 1.0),
                        ("rf", dot(right, forward), 0.0),
                        ("ru", dot(right, up), 0.0),
                        ("fu", dot(forward, up), 0.0),
                        ("handed", dot(cross(right, forward), up), 1.0),
                    ] {
                        assert!((got - want).abs() < 1e-5, "{heading} {pitch} {y} {p} {r}: {what} {got}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_head_never_pitches_the_camera_over_the_top() {
        for (own, head, want) in [(80.0, -30.0, 89.0), (-80.0, 30.0, -89.0), (90.0, -30.0, 90.0), (80.0, 30.0, 50.0)] {
            let got = look(camera(10.0, own), angles(0.0, head, 0.0)).unwrap();
            assert!((got[1][2].asin().to_degrees() - want).abs() < 0.1, "{own} {head}: {got:?}");
            assert!(got[2][2] > -1e-5, "{own} {head}: upside down");
        }
    }

    #[test]
    fn what_is_not_a_camera_is_left_alone() {
        let mut nan = LEVEL;
        nan[1][1] = f32::NAN;
        let left_handed = [LEVEL[0], LEVEL[2], LEVEL[1]];
        for (name, basis) in [
            ("nan", nan),
            ("zero", [[0.0; 3]; 3]),
            ("scaled", LEVEL.map(|r| r.map(|v| v * 2.0))),
            ("skewed", [LEVEL[0], [0.5f32.sqrt(), 0.5f32.sqrt(), 0.0], LEVEL[2]]),
            ("rows Right, Up, Forward", left_handed),
        ] {
            assert_eq!(look(basis, angles(10.0, 0.0, 0.0)), None, "{name}");
        }
        assert_eq!(look(LEVEL, angles(f32::NAN, 0.0, 0.0)), None);
        assert_eq!(look(LEVEL, angles(0.0, f32::INFINITY, 0.0)), None);
    }

    #[test]
    fn packets_are_three_finite_numbers() {
        let cases: &[(&[u8], Option<Angles>)] = &[
            (b"1.5,-2,3", Some(angles(1.5, -2.0, 3.0))),
            (b" 1.5 , -2 , 3 \r\n", Some(angles(1.5, -2.0, 3.0))),
            (b"1,2,3,99,x", Some(angles(1.0, 2.0, 3.0))),
            (b"1,2", None),
            (b"", None),
            (b"1,,3", None),
            (b"a,b,c", None),
            (b"nan,0,0", None),
            (b"0,inf,0", None),
            (b"0,0,-inf", None),
            (b"1e39,0,0", None),
            (b"\xff\xfe,1,2", None),
        ];
        for (packet, want) in cases {
            assert_eq!(parse(packet), *want, "{:?}", String::from_utf8_lossy(packet));
        }
    }

    #[test]
    fn turns_go_the_short_way_and_huge_values_end() {
        for (to, from, want) in [(-179.0, 179.0, 2.0), (179.0, -179.0, -2.0), (725.0, 0.0, 5.0), (10.0, 4.0, 6.0)] {
            assert!((turn(to, from) - want).abs() < 1e-3, "{to} {from}");
        }
        assert!(turn(1e30, 0.0).abs() <= 180.0);
        assert!(turn(f32::MAX, f32::MIN).is_nan(), "left to `step`, not looped on");
    }

    /// Where the tracker settles on `pose`, after `centre` was straight ahead.
    fn settled(centre: Angles, pose: Angles, s: &Settings) -> Angles {
        let mut t = Tracker::default();
        t.step(Some(centre), 0.016, s);
        (0..300).fold(Angles::ZERO, |_, _| t.step(Some(pose), 0.016, s))
    }

    #[test]
    fn the_first_pose_is_the_centre_and_offsets_are_scaled_inverted_and_clamped() {
        let near = |a: Angles, b: Angles| a.zip(b, |a, b| (a - b).abs()).is_still();
        let centre = angles(170.0, 5.0, 0.0);
        let to = angles(-170.0, 15.0, 8.0);
        let inverted = Settings { invert_yaw: true, invert_pitch: true, invert_roll: true, sensitivity: 0.5, ..PLAIN };
        for (name, settings, pose, want) in [
            ("plain", PLAIN, to, angles(20.0, 10.0, 8.0)),
            ("inverted, half", inverted, to, angles(-10.0, -5.0, -4.0)),
            ("no roll", Settings { use_roll: false, ..PLAIN }, to, angles(20.0, 10.0, 0.0)),
            ("clamped", PLAIN, angles(80.0, -80.0, 90.0), angles(-45.0, -30.0, 30.0)),
            ("deadzone", Settings { deadzone: 1.5, ..PLAIN }, angles(171.0, 7.0, 0.0), angles(0.0, 0.5, 0.0)),
        ] {
            let got = settled(centre, pose, &settings);
            assert!(near(got, want), "{name}: {got:?}");
        }
    }

    #[test]
    fn floating_aim_returns_to_center_inside_the_deadzone() {
        let settings = Settings { deadzone: 1.5, use_roll: true, ..PLAIN };
        let mut tracker = Tracker::default();
        assert_eq!(tracker.step_aim(Some(Angles::ZERO), 0.1, &settings), Angles::ZERO);
        let turned = tracker.step_aim(Some(angles(12.0, 0.0, 15.0)), 0.1, &settings);
        assert!(turned.yaw > 0.0);
        assert_eq!(turned.roll, 0.0);
        // Missing data still eases back; a fresh pose inside the deadzone snaps to centre.
        let stale = tracker.step_aim(None, 0.01, &settings);
        assert!(stale.yaw > 0.0 && stale.yaw < turned.yaw);
        assert_eq!(tracker.step_aim(Some(angles(1.0, -1.5, 15.0)), 0.01, &settings), Angles::ZERO);
    }

    #[test]
    fn recentring_makes_the_next_pose_straight_ahead() {
        let mut t = Tracker::default();
        t.step(Some(Angles::ZERO), 0.016, &PLAIN);
        for _ in 0..100 {
            t.step(Some(angles(20.0, 0.0, 0.0)), 0.016, &PLAIN);
        }
        t.recenter();
        assert_eq!(t.step(Some(angles(20.0, 0.0, 0.0)), 0.016, &PLAIN), Angles::ZERO);
        // Lost poses do not move the centre, and the view eases home and rests there.
        for _ in 0..100 {
            t.step(Some(angles(30.0, 0.0, 0.0)), 0.016, &PLAIN);
        }
        let first = t.step(None, 0.016, &PLAIN).yaw;
        assert!(first > 5.0 && first < 10.0, "{first}");
        let home = (0..300).fold(angles(1.0, 1.0, 1.0), |_, _| t.step(None, 0.016, &PLAIN));
        assert_eq!(home, Angles::ZERO);
    }

    #[test]
    fn nothing_that_is_not_a_number_reaches_the_offset() {
        let mut t = Tracker::default();
        t.step(Some(Angles::ZERO), 0.016, &PLAIN);
        for (pose, dt) in [
            (angles(f32::NAN, 0.0, 0.0), 0.016),
            (angles(0.0, f32::INFINITY, 0.0), 0.016),
            (angles(10.0, 10.0, 10.0), f64::NAN),
            (angles(10.0, 10.0, 10.0), f64::INFINITY),
            (angles(10.0, 10.0, 10.0), -1.0),
        ] {
            assert!(t.step(Some(pose), dt, &PLAIN).is_finite(), "{pose:?} {dt}");
        }
        // Finite angles whose difference is not.
        let mut t = Tracker::default();
        t.step(Some(angles(f32::MIN, 0.0, 0.0)), 0.016, &PLAIN);
        assert!(t.step(Some(angles(f32::MAX, 0.0, 0.0)), 0.016, &PLAIN).is_finite());
    }

    #[test]
    fn opentrack_packets_are_parsed_and_bad_ones_rejected() {
        let pack6 = |vals: [f64; 6]| -> Vec<u8> {
            let mut buf = Vec::with_capacity(52);
            for v in vals {
                buf.extend_from_slice(&v.to_le_bytes());
            }
            buf
        };

        let p48 = pack6([1.25, -2.5, 3.0, -12.5, 4.25, 1.5]);
        assert_eq!(super::parse(&p48), Some(angles(-12.5, 4.25, 1.5)));

        let mut p52 = pack6([0.0, 0.0, 0.0, 30.0, -15.0, 2.0]);
        p52.extend_from_slice(&42u32.to_le_bytes());
        assert_eq!(super::parse(&p52), Some(angles(30.0, -15.0, 2.0)));

        let nan = pack6([0.0, 0.0, 0.0, f64::NAN, 0.0, 0.0]);
        assert_eq!(super::parse(&nan), None);

        let huge = pack6([0.0, 0.0, 0.0, 1000.0, 0.0, 0.0]);
        assert_eq!(super::parse(&huge), None);

        assert_eq!(super::parse(&[b' '; 48]), None);
        assert_eq!(super::parse(&[b'x'; 48]), None);
        assert_eq!(super::parse(&p48[..47]), None);
    }
}
