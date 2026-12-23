//! The decisions made between starting Battle.net and seeing the game: when to send the launch
//! command, what to tell the player, and when to give up. No I/O and no clock of its own, so the
//! tests can play through a whole launch in no time.

use std::time::Duration;

/// Battle.net signs in by itself when it remembers the account, showing its login window briefly.
/// Only a login window that stays up this long means the player has to do something.
const LOGIN_NEEDS_PLAYER: Duration = Duration::from_secs(8);
/// While the game is updating, a launch command only matters once the update is done.
const RETRY_WHILE_UPDATING: Duration = Duration::from_secs(60);
/// How long to wait for a sign-in or an update in which nothing changes any more.
const STUCK: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// Send the launch command after this long even if Battle.net was never seen.
    pub bnet_max_wait: Duration,
    /// Pause between Battle.net's main window appearing and the first launch command.
    pub settle: Duration,
    /// The same, counted from Battle.net's process, when its windows can't be seen.
    pub settle_blind: Duration,
    pub retry_after: Duration,
    pub startup_wait: Duration,
}

/// Battle.net's windows, as far as they can be seen.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Windows {
    /// Whether windows can be looked up at all.
    pub known: bool,
    pub main: bool,
    pub login: bool,
}

/// An update of the game that's under way, from Battle.net's own records.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Update {
    /// 0 to 1.
    pub progress: Option<f64>,
    pub remaining: u64,
}

/// What can be seen at one moment.
#[derive(Clone, Copy, Debug, Default)]
pub struct Seen {
    pub bnet: bool,
    pub windows: Windows,
    pub update: Option<Update>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Phase {
    StartingBnet,
    SignIn,
    /// The fraction done, once it has been seen to move: a number that never changes says nothing.
    Updating(Option<f64>),
    StartingGame,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GaveUp {
    NoBattleNet,
    NotSignedIn,
    UpdateStuck,
    NoGame,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Step {
    pub phase: Phase,
    /// Send the launch command now.
    pub send: bool,
    pub gave_up: Option<GaveUp>,
}

pub struct Flow {
    timing: Timing,
    last_tick: Duration,
    bnet_since: Option<Duration>,
    main_since: Option<Duration>,
    login_since: Option<Duration>,
    last_sent: Option<Duration>,
    /// Time spent waiting for the game itself. Signing in and updating don't count.
    waited: Duration,
    waiting_on: Option<(bool, Option<Update>)>,
    changed_at: Duration,
    first_progress: Option<f64>,
    progress_moves: bool,
}

impl Flow {
    pub fn new(timing: Timing) -> Self {
        Flow {
            timing,
            last_tick: Duration::ZERO,
            bnet_since: None,
            main_since: None,
            login_since: None,
            last_sent: None,
            waited: Duration::ZERO,
            waiting_on: None,
            changed_at: Duration::ZERO,
            first_progress: None,
            progress_moves: false,
        }
    }

    /// `now` is the time since Battle.net was started.
    pub fn tick(&mut self, now: Duration, seen: &Seen) -> Step {
        let elapsed = now.saturating_sub(self.last_tick);
        self.last_tick = now;

        let since = |was: Option<Duration>, is: bool| is.then(|| was.unwrap_or(now));
        if seen.bnet {
            self.bnet_since.get_or_insert(now);
        }
        let login = seen.windows.login && !seen.windows.main;
        self.login_since = since(self.login_since, login);
        self.main_since = since(self.main_since, seen.windows.main);

        let sign_in = self
            .login_since
            .is_some_and(|t| now >= t + LOGIN_NEEDS_PLAYER);
        let update = seen.update.filter(|_| !sign_in);
        if let Some(p) = update.and_then(|u| u.progress) {
            let first = *self.first_progress.get_or_insert(p);
            self.progress_moves |= p > first;
        }

        // Waiting on the player or on a download isn't the game failing to start.
        let was_updating = matches!(self.waiting_on, Some((false, _)));
        let waiting_on = (sign_in || update.is_some()).then_some((sign_in, update));
        if waiting_on != self.waiting_on {
            self.waiting_on = waiting_on;
            self.changed_at = now;
        }
        if waiting_on.is_none() && self.last_sent.is_some() {
            self.waited += elapsed;
        }

        let gave_up = match waiting_on {
            Some((sign_in, _)) if now >= self.changed_at + STUCK => Some(if sign_in {
                GaveUp::NotSignedIn
            } else {
                GaveUp::UpdateStuck
            }),
            None if self.waited >= self.timing.startup_wait => Some(if self.bnet_since.is_some() {
                GaveUp::NoGame
            } else {
                GaveUp::NoBattleNet
            }),
            _ => None,
        };

        let update_finished = was_updating && waiting_on.is_none();
        let send = gave_up.is_none() && !login && self.should_send(now, seen, update_finished);
        if send {
            self.last_sent = Some(now);
        }

        let phase = if sign_in {
            Phase::SignIn
        } else if let Some(u) = update {
            Phase::Updating(u.progress.filter(|_| self.progress_moves))
        } else if self.last_sent.is_some() && self.bnet_since.is_some() {
            Phase::StartingGame
        } else {
            Phase::StartingBnet
        };
        Step {
            phase,
            send,
            gave_up,
        }
    }

    fn should_send(&self, now: Duration, seen: &Seen, update_finished: bool) -> bool {
        let t = &self.timing;
        let settled = |since: Option<Duration>, d: Duration| since.is_some_and(|s| now >= s + d);
        let Some(last) = self.last_sent else {
            return settled(self.main_since, t.settle)
                || (!seen.windows.known && settled(self.bnet_since, t.settle_blind))
                || (self.main_since.is_none() && now >= t.bnet_max_wait);
        };
        // A command sent before Battle.net's main window was up was probably ignored.
        if self.main_since.is_some_and(|m| m > last) {
            return settled(self.main_since, t.settle);
        }
        let retry = if self.waiting_on.is_some() {
            RETRY_WHILE_UPDATING.max(t.retry_after)
        } else {
            t.retry_after
        };
        update_finished || now >= last + retry
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: Windows = Windows {
        known: true,
        main: true,
        login: false,
    };
    const LOGIN: Windows = Windows {
        known: true,
        main: false,
        login: true,
    };
    const NONE: Windows = Windows {
        known: true,
        main: false,
        login: false,
    };

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    fn flow() -> Flow {
        Flow::new(Timing {
            bnet_max_wait: secs(30),
            settle: secs(3),
            settle_blind: secs(8),
            retry_after: secs(10),
            startup_wait: secs(120),
        })
    }

    /// Plays `seen(second)` until `end`, returning when commands were sent, each new phase, and
    /// when and why it gave up.
    #[allow(clippy::type_complexity)]
    fn play(
        end: u64,
        seen: impl Fn(u64) -> Seen,
    ) -> (Vec<u64>, Vec<(u64, Phase)>, Option<(u64, GaveUp)>) {
        let mut f = flow();
        let (mut sent, mut phases) = (Vec::new(), Vec::new());
        for s in 0..=end {
            let step = f.tick(secs(s), &seen(s));
            if step.send {
                sent.push(s);
            }
            if phases.last().is_none_or(|&(_, p)| p != step.phase) {
                phases.push((s, step.phase));
            }
            if let Some(g) = step.gave_up {
                return (sent, phases, Some((s, g)));
            }
        }
        (sent, phases, None)
    }

    fn up(windows: Windows) -> Seen {
        Seen {
            bnet: true,
            windows,
            update: None,
        }
    }

    #[test]
    fn sends_once_the_main_window_settles_then_retries() {
        let (sent, phases, _) = play(25, |s| up(if s < 5 { NONE } else { MAIN }));
        assert_eq!(sent, [8, 18]);
        assert_eq!(phases, [(0, Phase::StartingBnet), (8, Phase::StartingGame)]);
    }

    #[test]
    fn without_window_lookup_it_waits_a_fixed_time() {
        let (sent, ..) = play(12, |s| Seen {
            bnet: s >= 2,
            ..Default::default()
        });
        assert_eq!(sent, [10]);
    }

    #[test]
    fn a_window_that_appears_late_gets_its_own_command() {
        let (sent, ..) = play(40, |s| up(if s < 32 { NONE } else { MAIN }));
        assert_eq!(sent, [30, 35]);
    }

    #[test]
    fn gives_up_after_the_startup_wait() {
        assert_eq!(
            play(1000, |_| up(MAIN)).2,
            Some((123, GaveUp::NoGame)),
            "120 s after the first command"
        );
        assert_eq!(
            play(1000, |_| Seen::default()).2,
            Some((150, GaveUp::NoBattleNet))
        );
    }

    #[test]
    fn automatic_sign_in_isnt_mentioned() {
        let (_, phases, _) = play(20, |s| up(if s < 6 { LOGIN } else { MAIN }));
        assert!(!phases.iter().any(|(_, p)| *p == Phase::SignIn));
    }

    #[test]
    fn signing_in_can_take_as_long_as_it_takes() {
        // Ten minutes of typing a password and finding the phone, far past the startup wait.
        let (sent, phases, gave_up) = play(620, |s| up(if s < 600 { LOGIN } else { MAIN }));
        assert_eq!(gave_up, None);
        assert_eq!(phases[1], (8, Phase::SignIn));
        assert_eq!(sent, [603, 613], "nothing sent at the login window");
        let abandoned = play(4000, |_| up(LOGIN));
        assert_eq!(abandoned.2, Some((8 + 1800, GaveUp::NotSignedIn)));
    }

    #[test]
    fn updates_dont_time_out_while_they_move() {
        let (sent, phases, gave_up) = play(7300, |s| Seen {
            update: (10..7200).contains(&s).then(|| Update {
                progress: Some(s as f64 / 7200.0),
                remaining: 7200 - s,
            }),
            ..up(MAIN)
        });
        assert_eq!(gave_up, None);
        assert!(sent.contains(&7200), "launched as soon as it's done");
        // The first reading alone isn't shown; the next, which has moved, is.
        assert_eq!(phases[2], (10, Phase::Updating(None)));
        assert!(matches!(phases[3], (11, Phase::Updating(Some(_)))));
    }

    #[test]
    fn a_stuck_update_gives_up_and_never_shows_a_percentage() {
        let (_, phases, gave_up) = play(4000, |_| Seen {
            update: Some(Update {
                progress: Some(0.4),
                remaining: 5,
            }),
            ..up(MAIN)
        });
        assert_eq!(gave_up, Some((1800, GaveUp::UpdateStuck)));
        assert_eq!(phases, [(0, Phase::Updating(None))]);
    }
}
