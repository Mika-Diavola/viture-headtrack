//! Turns the title's camera with the wearer's head: poses from a VITURE bridge ([`link`]), followed
//! and scaled on the script thread ([`math`]), applied where the title builds its view ([`view`]).

mod link;
mod math;
mod view;

use pengvin_mod::actions::{ActionId, KeyChord};
use pengvin_mod::input::MOD_CTRL;
use pengvin_mod::config::ConfigId;
use pengvin_mod::{declare_mod, Host, LogLevel, NativeMod};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use link::{BridgeConfig, BridgeEvent, BridgeSnapshot, Link, Watchdog, WatchdogAction, PORT};
use math::{Angles, Settings, Tracker};
use view::{keep_final_clean, turn_view, View};

const VK_F9: u8 = 0x78;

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
    link: Option<Link>,
    options: Option<Options>,
    bridge_config: BridgeConfig,
    watchdog: Watchdog,
    tracker: Tracker,
    heard: bool,
    connected: bool,
}

pub struct VitureHeadtrack {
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

    /// Stages both hooks, or says why the mod cannot run. Nothing stays staged after an error.
    fn hook(host: Host) -> Result<(), String> {
        let base = host.title_base();
        if base == 0 || host.title_timestamp() != TIMESTAMP {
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
        // SAFETY: a direct call and a routine's entry, both just checked; the callbacks, `VIEW` and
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
        let relay = link.start_relay(PORT, |argv, input| {
            self.host.programs().start(argv, Some(input), 0, true).map(|started| started.errors)
        });
        match relay {
            Ok(()) => self.log(LogLevel::Info, &format!("listening on UDP 127.0.0.1:{PORT} and {}", link.path().display())),
            Err(why) => self.log(
                LogLevel::Warn,
                &format!("UDP {PORT} is off, python3 could not be started with the network ({why}); poses can still be sent to {}", link.path().display()),
            ),
        }
        Some(link)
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
    fn init(host: Host) -> Result<Self, String> {
        let bridge_config = BridgeConfig::resolve(Path::new(host.data_dir()));
        let state = State {
            link: None,
            options: None,
            bridge_config,
            watchdog: Watchdog::new(Instant::now()),
            tracker: Tracker::default(),
            heard: false,
            connected: false,
        };
        Ok(Self { host, state: Mutex::new(state) })
    }

    fn register(&self, host: Host) -> Result<(), String> {
        Self::hook(host)?;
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
        let mut state = self.state();
        state.options = Some(options);
        state.link = link;
        state.watchdog = Watchdog::new(Instant::now());
        Ok(())
    }

    fn tick(&self, _frame: u32, dt: f64, player_ready: bool) {
        let recenter = RECENTER.swap(false, AcqRel);
        let mut state = self.state();
        let State { link, options, bridge_config, watchdog, tracker, heard, connected } = &mut *state;
        let (Some(link), Some(options)) = (link, options) else { return };
        if let Some(why) = link.trouble() {
            self.log(LogLevel::Warn, &format!("the UDP relay ended: {why}; poses can still be sent to {}", link.path().display()));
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
            if !*heard {
                *heard = true;
                self.log(LogLevel::Info, "head poses are arriving");
            } else if !*connected {
                tracker.recenter();
                self.log(LogLevel::Info, "headset reconnected; recentered and head poses are arriving");
            }
            *connected = true;
        } else {
            *connected = false;
        }

        let bridge_ended = link.poll_bridge_ended();
        let action = watchdog.update(
            Instant::now(),
            BridgeSnapshot {
                auto_bridge: options.auto_bridge(self.host),
                pose_present: pose.is_some(),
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
        }

        if recenter {
            tracker.recenter();
        }
        if player_ready {
            VIEW.set(tracker.step(pose, dt, &options.read(self.host)));
        } else {
            tracker.rest();
            VIEW.set(Angles::ZERO);
        }
    }

    fn shutdown(&self) {
        VIEW.set(Angles::ZERO);
        let link = self.state().link.take();
        drop(link);
    }
}

declare_mod!(VitureHeadtrack);