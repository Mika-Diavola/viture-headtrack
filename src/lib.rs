//! Turns the title's camera with the wearer's head: poses from a VITURE bridge ([`link`]), followed
//! and scaled on the script thread ([`math`]), applied where the title builds its view ([`view`]).

mod feedback;
mod link;
mod math;
mod view;

use pengvin_mod::actions::{ActionId, KeyChord};
use pengvin_mod::input::MOD_CTRL;
use pengvin_mod::config::ConfigId;
use pengvin_mod::overlay::Overlay;
use pengvin_mod::{declare_mod, Host, LogLevel, NativeMod};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use link::{
    probe_viture_usb, udev_install_command, xr_driver_viture_active, BridgeConfig, BridgeEvent,
    BridgeSnapshot, Link, RelayRetry, UsbStatus, Watchdog, WatchdogAction, PORT,
    XR_DRIVER_STATE_PATH,
};
use math::{Angles, Settings, Tracker};
use view::{keep_final_clean, turn_view, View};

const VK_F9: u8 = 0x78;
const XR_POLL_INTERVAL: Duration = Duration::from_millis(500);
const USB_POLL_INTERVAL: Duration = Duration::from_secs(5);
const DIAG_DELAY: Duration = Duration::from_secs(8);
const NO_POSE_DELAY: Duration = Duration::from_secs(10);

// Camera queries in PengVIn's native catalog for build 1.0.2.1.
const IS_AIM_CAM_ACTIVE: u64 = 0x46F6_1F88_9670_BA90;
const IS_FIRST_PERSON_AIM_CAM_ACTIVE: u64 = 0xB491_3DED_09CE_CB3A;
const GET_FINAL_RENDERED_CAM_FOV: u64 = 0xE1AF_7095_FB50_8868;

/// The title's build 1.0.2.1, the only one these addresses are known in.
const TIMESTAMP: u32 = 0x6af7_83d4;
/// Where the title calls its view builder on the camera frame, and the code around the call.
const VIEW_SITE: usize = 0x00A8_1B17;
const VIEW_SITE_CODE: [u8; 18] = [
    0x48, 0x8b, 0x15, 0x62, 0xfa, 0xe3, 0x08, // mov rdx, [rip + ..]
    0x48, 0x89, 0xf9, // mov rcx, rdi (the camera frame)
    0x49, 0x89, 0xf0, // mov r8, rsi
    0xe8, 0xb7, 0x2c, 0xfa, 0x03, // call VIEW_BUILDER
];
const VIEW_CALL: usize = 0x00A8_1B24;
const VIEW_BUILDER: usize = 0x04A2_47E0;
/// Where the title copies the frame back into its final camera block, and the code around the call.
const FINAL_SITE: usize = 0x00A8_1BE9;
const FINAL_SITE_CODE: [u8; 10] = [
    0x48, 0x8d, 0x4c, 0x24, 0x30, // lea rcx, [rsp+0x30] (the camera frame)
    0xe8, 0xdd, 0x0f, 0x33, 0x05, // call FINAL_SET
];
const FINAL_CALL: usize = 0x00A8_1BEE;
const FINAL_SET: usize = 0x05DB_2BD0;

/// Outlives the mod: the hooks stay in the title's code until it ends.
static VIEW: View = View::new();
static RECENTER: AtomicBool = AtomicBool::new(false);

// Map the title's hitmarker outcomes to ring colors.
fn hit_color(kind: u8) -> [f32; 4] {
    match kind {
        2 | 3 | 6 => [1.0, 0.18, 0.12, 1.0],
        4 => [1.0, 0.84, 0.1, 1.0],
        _ => [1.0; 4],
    }
}

unsafe extern "C" fn on_recenter(_user: usize, _id: ActionId) {
    let _ = std::panic::catch_unwind(|| {
        RECENTER.store(true, Release);
    });
}

struct Options {
    sensitivity: Option<ConfigId>,
    deadzone: Option<ConfigId>,
    invert_yaw: Option<ConfigId>,
    invert_pitch: Option<ConfigId>,
    use_roll: Option<ConfigId>,
    invert_roll: Option<ConfigId>,
    auto_bridge: Option<ConfigId>,
    floating_aim_marker: Option<ConfigId>,
}

impl Options {
    fn register(host: Host) -> Self {
        let c = host.config();
        let flag = |key, label, about, default| c.register_bool(key, label, about, default, None, 0);
        Self {
            sensitivity: c.register_float("sensitivity", "Sensitivity", "Camera degrees per degree of head turn", 1.0, 0.1, 3.0, 0.1, None, 0),
            deadzone: c.register_float("deadzone", "Deadzone", "Degrees of head movement ignored around the centre", 1.5, 0.0, 10.0, 0.5, None, 0),
            invert_yaw: flag("invert_yaw", "Invert yaw", "Turn on if looking left turns the camera right", false),
            invert_pitch: flag("invert_pitch", "Invert pitch", "Turn on if looking up turns the camera down", false),
            use_roll: flag("use_roll", "Follow head tilt", "Lean the camera when you tilt your head", false),
            invert_roll: flag("invert_roll", "Invert tilt", "Turn on if tilting right leans the camera left", false),
            auto_bridge: flag(
                "auto_bridge",
                "Auto-start bridge",
                "Launch and automatically reconnect viture_udp_bridge when the glasses are unplugged",
                true,
            ),
            floating_aim_marker: flag(
                "floating_aim_marker",
                "Experimental floating aim marker",
                "Keep limited head tracking during third-person aim; the floating marker follows stock hit feedback",
                false,
            ),
        }
    }

    fn read(&self, host: Host) -> Settings {
        let c = host.config();
        let flag = |id: Option<ConfigId>| id.is_some_and(|id| c.get_bool(id));
        let number = |id: Option<ConfigId>, otherwise: f32, low: f32, high: f32| {
            id.map(|id| c.get_float(id) as f32).filter(|v| v.is_finite()).unwrap_or(otherwise).clamp(low, high)
        };
        Settings {
            sensitivity: number(self.sensitivity, 1.0, 0.1, 3.0),
            deadzone: number(self.deadzone, 1.5, 0.0, 10.0),
            invert_yaw: flag(self.invert_yaw),
            invert_pitch: flag(self.invert_pitch),
            use_roll: flag(self.use_roll),
            invert_roll: flag(self.invert_roll),
        }
    }

    fn auto_bridge(&self, host: Host) -> bool {
        let c = host.config();
        self.auto_bridge.is_none_or(|id| c.get_bool(id))
    }
}

struct State {
    feedback_hooks: [Option<u64>; 2],
    last_shot: Option<Instant>,
    link: Option<Link>,
    options: Option<Options>,
    bridge_config: BridgeConfig,
    watchdog: Watchdog,
    relay_retry: RelayRetry,
    last_relay_error: Option<String>,
    xr_active: bool,
    last_xr_poll: Option<Instant>,
    xr_notice_shown: bool,
    last_usb_poll: Option<Instant>,
    last_usb_status: Option<UsbStatus>,
    no_pose_since: Instant,
    tracker: Tracker,
    heard: bool,
    connected: bool,
}

pub struct VitureHeadtrack {
    firing: AtomicBool,
    host: Host,
    state: Mutex<State>,
}

impl VitureHeadtrack {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn log(&self, level: LogLevel, message: &str) {
        self.host.log(level, message);
    }

    /// Called from `tick` on the script thread, on the supported title build.
    fn camera_flag(&self, hash: u64) -> bool {
        // SAFETY: callers use one of the two aim-camera queries, which take no arguments
        // and return a 32-bit BOOL.
        unsafe { self.host.natives().call::<1>(hash, &[]) }.is_some_and(|[result]| result as u32 != 0)
    }

    /// Normal third-person aim only. Keep narrow zooms and unknown FOVs on the normal aim path.
    fn aim_projection_scale(&self) -> Option<f32> {
        // SAFETY: the script-thread native takes no arguments and returns a float in degrees.
        let [bits] = unsafe { self.host.natives().call::<1>(GET_FINAL_RENDERED_CAM_FOV, &[]) }?;
        let fov = f32::from_bits(bits as u32);
        (30.0..=120.0).contains(&fov).then(|| (0.5 * fov.to_radians()).tan().recip())
    }

    /// Stages both hooks, or says why the mod cannot run. Nothing stays staged after an error.
    fn hook(host: Host) -> Result<(), String> {
        let base = host.title_base();
        if base == 0 || host.title_timestamp() != TIMESTAMP || host.title_image_size() != 0x0B06D000 {
            return Err(format!("this needs build 1.0.2.1 of the title; found build {:#x}", host.title_timestamp()));
        }
        let holds = |rva: usize, code: &[u8]| {
            let mut found = [0u8; 32];
            let found = &mut found[..code.len()];
            host.memory().read(base + rva, found) && found == code
        };
        if !holds(VIEW_SITE, &VIEW_SITE_CODE) {
            return Err("the title's camera code is not what this mod knows; another mod may have changed it".into());
        }
        if !holds(FINAL_SITE, &FINAL_SITE_CODE) {
            return Err("the title's final-camera call site is not what this mod knows; another mod may have changed it".into());
        }
        let user = std::ptr::from_ref(&VIEW) as usize;
        let hooks = host.hooks();
        // SAFETY: two direct call sites, both just checked; the callbacks, `VIEW` and
        // its gate last as long as the process, since PengVIn never unloads a mod's library.
        // Hook the call site FINAL_CALL (0x00A8_1BEE) rather than FINAL_SET's entry (0x05DB_2BD0)
        // so FINAL_SET's bytes stay untouched (avoiding Villain Wear's check), and leave it
        // ungated so keep_final_clean still runs even if VIEW.gate closes mid-frame.
        let staged = unsafe {
            hooks.stage_call(
                base + VIEW_CALL,
                base + VIEW_BUILDER,
                Some(turn_view),
                None,
                user,
                Some(&VIEW.gate),
                false,
            ) && hooks.stage_call(
                base + FINAL_CALL,
                base + FINAL_SET,
                Some(keep_final_clean),
                None,
                user,
                None,
                false,
            )
        };
        staged.then_some(()).ok_or_else(|| "PengVIn refused the camera hooks; another mod may hold them".into())
    }

    fn connect(&self) -> Option<Link> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        let path = link::socket_path(runtime, Path::new(self.host.data_dir()));
        let mut link = match Link::open(path.clone()) {
            Ok(link) => link,
            Err(why) => {
                self.log(LogLevel::Error, &format!("no head tracking: cannot listen on {}: {why}", path.display()));
                return None;
            }
        };
        if let Err(why) = self.try_start_relay(&mut link, None) {
            self.log(
                LogLevel::Warn,
                &format!("UDP {PORT} could not start yet ({why}); will retry in the background (poses can still be sent to {})", link.path().display()),
            );
        } else {
            self.log(LogLevel::Info, &format!("listening on UDP 127.0.0.1:{PORT} and {}", link.path().display()));
        }
        Some(link)
    }

    fn try_start_relay(&self, link: &mut Link, retry: Option<(&mut RelayRetry, Instant)>) -> Result<(), String> {
        let res = link.start_relay(PORT, |argv, input| {
            self.host.programs().start(argv, Some(input), 0, true).map(|started| started.errors)
        });
        match res {
            Ok(()) => Ok(()),
            Err(why) => {
                if let Some((retry, now)) = retry {
                    retry.on_failed(now);
                }
                Err(why.to_string())
            }
        }
    }

    fn start_bridge(&self, link: &mut Link, config: &BridgeConfig, took_over_external: bool) {
        let result = link.start_bridge(config, |argv, input| {
            self.host.programs().start(argv, Some(input), 0, true).map(|started| started.errors)
        });
        match result {
            Ok(()) if took_over_external => self.log(
                LogLevel::Warn,
                &format!("external bridge stopped sending; auto-starting {}", config.binary),
            ),
            Ok(()) => self.log(
                LogLevel::Info,
                &format!("auto-starting {} (libs: {})", config.binary, config.sdk_libs),
            ),
            Err(why) => self.log(
                LogLevel::Warn,
                &format!("could not auto-start {} ({why}); retrying shortly", config.binary),
            ),
        }
    }
}

impl NativeMod for VitureHeadtrack {
    const HAS_OVERLAY: bool = true;

    fn init(host: Host) -> Result<Self, String> {
        let bridge_config = BridgeConfig::resolve(Path::new(host.data_dir()));
        let now = Instant::now();
        let state = State {
            feedback_hooks: [None; 2],
            last_shot: None,
            link: None,
            options: None,
            bridge_config,
            watchdog: Watchdog::new(now),
            relay_retry: RelayRetry::default(),
            last_relay_error: None,
            xr_active: false,
            last_xr_poll: None,
            xr_notice_shown: false,
            last_usb_poll: None,
            last_usb_status: None,
            no_pose_since: now,
            tracker: Tracker::default(),
            heard: false,
            connected: false,
        };
        Ok(Self { host, state: Mutex::new(state), firing: AtomicBool::new(false) })
    }

    fn register(&self, host: Host) -> Result<(), String> {
        Self::hook(host)?;
        let feedback_hooks = feedback::install(host);
        let recenter = host
            .actions()
            .action("viture.recenter", "Recenter head tracking")
            .description("Make where you are looking now straight ahead")
            .default_key(KeyChord::new(VK_F9, MOD_CTRL))
            .consume(true)
            .on_trigger(on_recenter, 0);
        if recenter.is_none() {
            self.log(LogLevel::Warn, "the recenter hotkey could not be registered");
        }
        let options = Options::register(host);
        let link = self.connect();
        let now = Instant::now();
        let mut state = self.state();
        state.options = Some(options);
        state.feedback_hooks = feedback_hooks;
        if link.as_ref().is_some_and(|l| !l.relay_running()) {
            state.relay_retry.on_failed(now);
        }
        state.link = link;
        state.watchdog = Watchdog::new(now);
        state.no_pose_since = now;
        Ok(())
    }

    fn tick(&self, _frame: u32, dt: f64, player_ready: bool) {
        let recenter = RECENTER.swap(false, AcqRel);
        let mut state = self.state();
        let now = Instant::now();
        let State {
            feedback_hooks,
            last_shot,
            link,
            options,
            bridge_config,
            watchdog,
            relay_retry,
            last_relay_error,
            xr_active,
            last_xr_poll,
            xr_notice_shown,
            last_usb_poll,
            last_usb_status,
            no_pose_since,
            tracker,
            heard,
            connected,
        } = &mut *state;
        let (Some(link), Some(options)) = (link, options) else { return };

        if link.poll_relay_ended() {
            let wait = relay_retry.on_failed(now);
            let why = link.trouble().unwrap_or_else(|| "exited unexpectedly".into());
            if last_relay_error.as_deref() != Some(why.as_str()) {
                self.log(
                    LogLevel::Warn,
                    &format!(
                        "the UDP {PORT} relay ended: {why}; retrying in {}s (direct socket still works at {})",
                        wait.as_secs(),
                        link.path().display()
                    ),
                );
                *last_relay_error = Some(why);
            }
        }
        // The relay can report ready and then exit between ticks; an exit must keep its retry.
        let recovered = link.take_relay_recovered();
        if link.relay_ready() {
            relay_retry.on_ready();
            if recovered {
                *last_relay_error = None;
                self.log(LogLevel::Info, &format!("listening on UDP 127.0.0.1:{PORT} (relay recovered)"));
            }
        }
        if !link.relay_running() && relay_retry.is_due(now) {
            match self.try_start_relay(link, Some((relay_retry, now))) {
                Ok(()) => {}
                Err(why) if last_relay_error.as_deref() != Some(why.as_str()) => {
                    self.log(LogLevel::Warn, &format!("UDP {PORT} retry failed ({why}); will keep retrying"));
                    *last_relay_error = Some(why);
                }
                Err(_) => {}
            }
        }

        for event in link.drain_bridge_events() {
            match event {
                BridgeEvent::Info(msg) => self.log(LogLevel::Info, &msg),
                BridgeEvent::Warn(msg) => self.log(LogLevel::Warn, &msg),
                BridgeEvent::Error(msg) => self.log(LogLevel::Error, &msg),
            }
        }
        let pose = link.pose();
        if pose.is_some() {
            // Confirm the first pose, and clear up any warning shown during a longer outage.
            if !*heard || (!*connected && (last_usb_status.is_some() || *xr_notice_shown)) {
                self.host.toast("VITURE tracking data received.", 4000);
            }
            if !*heard {
                *heard = true;
                self.log(LogLevel::Info, "head poses are arriving");
            } else if !*connected {
                tracker.recenter();
                self.log(LogLevel::Info, "headset reconnected; recentered and head poses are arriving");
            }
            *connected = true;
            *no_pose_since = now;
            *last_usb_status = None;
            *xr_notice_shown = false;
        } else {
            *connected = false;
        }

        if last_xr_poll.is_none_or(|at| now.saturating_duration_since(at) >= XR_POLL_INTERVAL) {
            *last_xr_poll = Some(now);
            *xr_active = xr_driver_viture_active(std::path::Path::new(XR_DRIVER_STATE_PATH));
        }

        if pose.is_none() {
            let silent_for = now.saturating_duration_since(*no_pose_since);
            if *xr_active && silent_for >= DIAG_DELAY && !*xr_notice_shown {
                *xr_notice_shown = true;
                self.log(
                    LogLevel::Info,
                    "XRLinuxDriver has a VITURE device connected; waiting for OpenTrack UDP poses (run: xr_driver_cli --opentrack-app)",
                );
                self.host.toast("XRLinuxDriver detected; waiting for OpenTrack poses.", 6000);
            } else if !*xr_active
                && silent_for >= DIAG_DELAY
                && last_usb_poll.is_none_or(|at| now.saturating_duration_since(at) >= USB_POLL_INTERVAL)
            {
                *last_usb_poll = Some(now);
                let status = probe_viture_usb();
                let should_report = match status {
                    UsbStatus::NotFound | UsbStatus::PermissionDenied => *last_usb_status != Some(status),
                    UsbStatus::Accessible => silent_for >= NO_POSE_DELAY && *last_usb_status != Some(status),
                };
                if should_report {
                    *last_usb_status = Some(status);
                    match status {
                        UsbStatus::NotFound => {
                            self.log(LogLevel::Info, "no USB vendor 35ca device found in /sys; check the USB-C data cable and port");
                            self.host.toast("VITURE glasses not detected. Check the cable and port.", 5000);
                        }
                        UsbStatus::PermissionDenied => {
                            let cmd = udev_install_command(self.host.mod_dir());
                            self.log(
                                LogLevel::Warn,
                                &format!(
                                    "USB access to VITURE glasses is blocked. Run once (on SteamOS, set a password with 'passwd' first if sudo is unset): {cmd} (unplug and replug if still blocked)"
                                ),
                            );
                            self.host.toast("VITURE USB access is blocked. Run the udev command in the mod log.", 8000);
                        }
                        UsbStatus::Accessible => {
                            self.log(LogLevel::Info, "VITURE USB device is accessible, but no tracking poses have arrived yet");
                            self.host.toast("VITURE glasses connected, but no tracking data yet.", 5000);
                        }
                    }
                }
            }
        }

        let bridge_ended = link.poll_bridge_ended();
        let action = watchdog.update(
            now,
            BridgeSnapshot {
                auto_bridge: options.auto_bridge(self.host),
                pose_present: pose.is_some(),
                xr_driver_active: *xr_active,
                bridge_running: link.bridge_running(),
                bridge_alive: link.bridge_alive(),
                bridge_fatal: link.bridge_fatal(),
                bridge_spawned: link.take_bridge_spawned(),
                bridge_ended,
            },
        );
        match action {
            WatchdogAction::None => {}
            WatchdogAction::Start { took_over_external } => {
                *bridge_config = BridgeConfig::resolve(Path::new(self.host.data_dir()));
                self.start_bridge(link, bridge_config, took_over_external);
            }
            WatchdogAction::Restart { first_in_outage } => {
                if first_in_outage {
                    self.log(LogLevel::Warn, "headset disconnected; restarting viture_udp_bridge to reconnect");
                }
                if !link.restart_bridge() {
                    self.start_bridge(link, bridge_config, false);
                }
            }
            WatchdogAction::Stop => {
                let was_running = link.bridge_running();
                link.stop_bridge();
                if was_running {
                    self.log(LogLevel::Info, "auto-start bridge disabled; stopped managed viture_udp_bridge");
                } else {
                    self.log(LogLevel::Info, "auto-start bridge disabled; cleared bridge error state");
                }
            }
            WatchdogAction::YieldToXrDriver => {
                link.stop_bridge();
                self.log(LogLevel::Info, "XRLinuxDriver detected; stopping the managed VITURE bridge and leaving OpenTrack active");
            }
        }

        if recenter {
            tracker.recenter();
        }
        let first_person_aim = player_ready && self.camera_flag(IS_FIRST_PERSON_AIM_CAM_ACTIVE);
        let aiming = player_ready && (first_person_aim || self.camera_flag(IS_AIM_CAM_ACTIVE));
        let floating_aim = aiming && !first_person_aim
            && options.floating_aim_marker.is_some_and(|id| self.host.config().get_bool(id));
        let aim_scale = floating_aim.then(|| self.aim_projection_scale()).flatten();
        let active = aim_scale.is_some() && pose.is_some();
        feedback::enable(active && feedback_hooks.iter().any(Option::is_some));
        if active {
            // Build 1.0.2.1: PLAYER_PED_ID returns a two-cell entity reference.
            let api = self.host.natives();
            let shooting = unsafe {
                api.call::<2>(0x6471F11FF69D8A77, &[]).filter(|p| *p != [0; 2])
                    .and_then(|p| api.call::<1>(0x32F80E5ECB9E97D7, &p))
            };
            if shooting.is_some_and(|[v]| v as u32 != 0) {
                *last_shot = Some(now);
            }
        } else {
            *last_shot = None;
        }
        self.firing.store(last_shot.is_some_and(|t| now - t < Duration::from_millis(90)), Release);
        VIEW.set_aim_projection(aim_scale);
        if !player_ready || (aiming && aim_scale.is_none()) {
            tracker.rest();
            VIEW.set(Angles::ZERO);
        } else {
            let settings = options.read(self.host);
            // Keep the original aim direction comfortably on screen during the experiment.
            let head = if aim_scale.is_some() {
                let mut head = tracker.step_aim(pose, dt, &settings);
                head.yaw = head.yaw.clamp(-12.0, 12.0);
                head.pitch = head.pitch.clamp(-8.0, 8.0);
                head
            } else {
                tracker.step(pose, dt, &settings)
            };
            VIEW.set(head);
        }
    }

    fn overlay(&self, surface: &Overlay) {
        let Some([x, y]) = VIEW.aim_marker() else { return };
        let half_height = surface.height * 0.5;
        let x = surface.width * 0.5 + x * half_height;
        let y = half_height - y * half_height;
        let kind = feedback::kind();
        let radius = if kind == 4 || self.firing.load(Acquire) { 7.0 }
            else if kind != 0 { 6.0 }
            else { 5.0 };
        let color = hit_color(kind);
        let margin = radius + 1.5;
        if (margin..=surface.width - margin).contains(&x) && (margin..=surface.height - margin).contains(&y) {
            surface.circle(x, y, radius, [0.0, 0.0, 0.0, 0.9], 3.0);
            surface.circle(x, y, radius, color, 1.5);
        }
    }

    fn shutdown(&self) {
        VIEW.set_aim_projection(None);
        VIEW.set(Angles::ZERO);
        feedback::enable(false);
        let mut state = self.state();
        let api = self.host.raw().detours;
        for handle in std::mem::take(&mut state.feedback_hooks).into_iter().flatten() {
            unsafe { (api.remove)(api.ctx, handle) };
        }
        let link = state.link.take();
        drop(link);
    }
}

declare_mod!(VitureHeadtrack);

#[test]
fn observed_feedback_colors_remain_distinct() {
    assert_eq!(hit_color(1), [1.0; 4]);
    assert_eq!(hit_color(2), [1.0, 0.18, 0.12, 1.0]);
    assert_eq!(hit_color(6), [1.0, 0.18, 0.12, 1.0]);
    assert_eq!(hit_color(3), [1.0, 0.18, 0.12, 1.0]);
    assert_eq!(hit_color(4), [1.0, 0.84, 0.1, 1.0]);
    for unknown in [0, 5] {
        assert_eq!(hit_color(unknown), [1.0; 4]);
    }
}
