use pengvin_mod::hooks::Natives;
use std::time::{Duration, Instant};

// Build 1.0.2.1. Entity references occupy two VM cells, including native results.
type Entity = [u64; 2];
fn health_hit(previous: &mut i32, current: i32, player_last_damage: bool) -> bool {
    let hit = current < *previous && player_last_damage;
    *previous = current;
    hit
}
const PLAYER_PED: u64 = 0x6471F11FF69D8A77;
const PLAYER_INDEX: u64 = 0x26A8372BB81C7A4F;
const AIM_TARGET: u64 = 0xF47CF152597E83EE;
const SHOOTING: u64 = 0x32F80E5ECB9E97D7;
const EXISTS: u64 = 0xD1F0E9882BD42914;
const IS_PED: u64 = 0xD225B15A307E896E;
const IS_PLAYER: u64 = 0x73934974EDACB3CB;
const HEALTH: u64 = 0x158C3F087DC97878;
const DEAD: u64 = 0x18AFB44582A4E077;
const LAST_DAMAGED_BY: u64 = 0x00536222C13D725E;
const SOURCE_OF_DEATH: u64 = 0x147B8D736C3749B2;

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Flash {
    #[default]
    Idle,
    Shot,
    Hit,
    Kill,
}

#[derive(Default)]
pub struct Feedback {
    player: Entity,
    target: Option<(Entity, i32, bool)>,
    pending: Vec<(Entity, Instant, i32)>,
    last_shot: Option<Instant>,
    confirmation: Option<(Flash, Instant)>,
}

impl Feedback {
    fn watch(&mut self, entity: Entity, now: Instant, health: i32) {
        if let Some((_, since, _)) = self.pending.iter_mut().find(|(e, _, _)| *e == entity) {
            *since = now;
            return;
        }
        if self.pending.len() == 4 {
            let oldest = self
                .pending
                .iter()
                .enumerate()
                .min_by_key(|(_, (_, t, _))| *t)
                .unwrap()
                .0;
            self.pending.swap_remove(oldest);
        }
        self.pending.push((entity, now, health));
    }

    fn check_deaths(&mut self, now: Instant, mut check: impl FnMut(Entity) -> Death) {
        let mut killed = false;
        self.pending.retain(|&(entity, since, _)| {
            if now - since >= Duration::from_secs(2) {
                return false;
            }
            match check(entity) {
                Death::Pending => true,
                Death::Player => {
                    killed = true;
                    false
                }
                Death::OtherOrGone => false,
            }
        });
        if killed {
            self.confirmation = Some((Flash::Kill, now));
        }
    }

    // Called only on the script thread. All queries are read-only; never clear damage history.
    pub fn sample(&mut self, api: &Natives, now: Instant) -> Flash {
        // SAFETY: hashes and cell signatures follow the build's native catalog and ViceHook
        // headers. The aim target output lives across the synchronous native invocation.
        unsafe {
            let player = api.call::<2>(PLAYER_PED, &[]).unwrap_or_default();
            if player != self.player || player == [0; 2] {
                *self = Self {
                    player,
                    ..Self::default()
                };
            }
            if player == [0; 2] {
                return Flash::Idle;
            }
            let flag =
                |hash, args: &[u64]| api.call::<1>(hash, args).is_some_and(|[v]| v as u32 != 0);
            let shooting = flag(SHOOTING, &player);
            if shooting {
                self.last_shot = Some(now);
                if let Some((e, hp, false)) = self.target {
                    self.watch(e, now, hp);
                }
            }
            let recent = self
                .last_shot
                .is_some_and(|t| now - t < Duration::from_millis(300));
            let mut aimed = [0u64; 2];
            let acquired = api
                .call::<1>(PLAYER_INDEX, &[])
                .is_some_and(|[index]| flag(AIM_TARGET, &[index, aimed.as_mut_ptr() as u64]));
            // Keep the previous target briefly if aim drops on the fatal shot.
            let target = if acquired && aimed != [0; 2] {
                Some(aimed)
            } else {
                self.target.filter(|_| recent).map(|(e, _, _)| e)
            };
            let previous = self.target.take();
            if let Some(e) = target.filter(|e| {
                *e != player && flag(EXISTS, e) && flag(IS_PED, e) && !flag(IS_PLAYER, e)
            }) {
                if let Some([hp]) = api.call::<1>(HEALTH, &e) {
                    let hp = hp as i32;
                    let dead = flag(DEAD, &e);
                    if shooting && !dead {
                        self.watch(e, now, hp);
                    }
                    if let Some((_, before, false)) =
                        previous.filter(|(old, _, _)| *old == e && recent)
                    {
                        if !dead
                            && hp < before
                            && flag(LAST_DAMAGED_BY, &[e[0], e[1], player[0], player[1], 0, 0])
                        {
                            self.watch(e, now, before);
                            if self.display(now) != Flash::Kill {
                                self.confirmation = Some((Flash::Hit, now));
                            }
                        }
                    }
                    self.target = Some((e, hp, dead));
                }
            }
            let mut hit = false;
            for (entity, _, previous_health) in &mut self.pending {
                if flag(EXISTS, entity) && !flag(DEAD, entity) {
                    if let Some([hp]) = api.call::<1>(HEALTH, entity) {
                        let hp = hp as i32;
                        let credited = hp < *previous_health
                            && flag(
                                LAST_DAMAGED_BY,
                                &[entity[0], entity[1], player[0], player[1], 0, 0],
                            );
                        if health_hit(previous_health, hp, credited) {
                            hit = true;
                        }
                    }
                }
            }
            if hit && self.display(now) != Flash::Kill {
                self.confirmation = Some((Flash::Hit, now));
            }
            self.check_deaths(now, |e| {
                if !flag(EXISTS, &e) {
                    return Death::OtherOrGone;
                }
                if flag(DEAD, &e) {
                    match api.call::<2>(SOURCE_OF_DEATH, &e) {
                        Some(killer) if killer == player => return Death::Player,
                        Some(killer) if killer != [0; 2] => return Death::OtherOrGone,
                        _ => {}
                    }
                }
                Death::Pending
            });
        }
        self.display(now)
    }

    fn display(&self, now: Instant) -> Flash {
        if let Some((event, t)) = self.confirmation {
            let duration = if event == Flash::Kill { 350 } else { 240 };
            if now - t < Duration::from_millis(duration) {
                return event;
            }
        }
        if self
            .last_shot
            .is_some_and(|t| now - t < Duration::from_millis(90))
        {
            Flash::Shot
        } else {
            Flash::Idle
        }
    }
}

enum Death {
    Pending,
    Player,
    OtherOrGone,
}

#[test]
fn health_changes_are_reported_once_and_require_attribution() {
    let mut hp = 100;
    assert!(health_hit(&mut hp, 75, true));
    assert!(!health_hit(&mut hp, 75, true));
    assert!(!health_hit(&mut hp, 50, false));
    assert!(!health_hit(&mut hp, 75, true));
    assert!(health_hit(&mut hp, 50, true));
}

#[test]
fn confirmation_outlasts_shot_without_sticking() {
    let now = Instant::now();
    let mut state = Feedback {
        last_shot: Some(now),
        ..Feedback::default()
    };
    assert_eq!(state.display(now), Flash::Shot);
    state.confirmation = Some((Flash::Kill, now));
    assert_eq!(state.display(now + Duration::from_millis(100)), Flash::Kill);
    assert_eq!(state.display(now + Duration::from_millis(350)), Flash::Idle);
}

#[test]
fn delayed_attribution_survives_switch_and_confirms_only_once() {
    let now = Instant::now();
    let mut feedback = Feedback::default();
    feedback.watch([1, 0], now, 100);
    feedback.watch([2, 0], now, 100);
    feedback.check_deaths(now, |_| Death::Pending);
    let later = now + Duration::from_millis(650);
    feedback.check_deaths(later, |e| {
        if e == [1, 0] {
            Death::Player
        } else {
            Death::OtherOrGone
        }
    });
    assert_eq!(feedback.display(later), Flash::Kill);
    feedback.check_deaths(later, |_| panic!("resolved targets must not retrigger"));
    assert_eq!(
        feedback.display(later + Duration::from_secs(1)),
        Flash::Idle
    );
}

#[test]
fn uncredited_and_expired_targets_do_not_flash() {
    let now = Instant::now();
    let mut feedback = Feedback::default();
    feedback.watch([1, 0], now, 100);
    feedback.check_deaths(now, |_| Death::OtherOrGone);
    feedback.watch([2, 0], now, 100);
    let later = now + Duration::from_secs(2);
    feedback.check_deaths(later, |_| panic!("expired target was queried"));
    assert_eq!(feedback.display(later), Flash::Idle);
}
