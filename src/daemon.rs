use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel},
    },
    time::Duration,
};

use crate::{
    players::{MprisClient, Player, PlayerQuery, SignalWatcher},
    volume::{self, Volume},
};

pub struct Config {
    pub player: PlayerQuery,
    pub browser: PlayerQuery,
    pub lower: Volume,
    pub normal: Volume,
    pub fade: Duration,
    pub poll_interval: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Idle,
    /// The player was lowered by us; `restore_to` is its volume from before.
    Ducked {
        restore_to: Volume,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Duck,
    Unduck,
}

impl State {
    fn action(self, browser_playing: bool) -> Option<Action> {
        match (
            self,
            browser_playing,
        ) {
            (Self::Idle, true) => Some(Action::Duck),
            (
                Self::Ducked {
                    ..
                },
                false,
            ) => Some(Action::Unduck),
            _ => None,
        }
    }
}

/// Stops a running daemon and wakes it immediately to restore the volume.
pub struct Control {
    stopped: Arc<AtomicBool>,
    wake: SyncSender<()>,
}

impl Control {
    pub fn stop(&self) {
        self.stopped.store(
            true,
            Ordering::Release,
        );
        _ = self.wake.try_send(());
    }
}

/// Lowers the player while a browser is playing and raises it back to the
/// normal volume once the browser stops.
pub struct Daemon {
    config: Config,
    client: MprisClient,
    state: State,
    stopped: Arc<AtomicBool>,
    wake: SyncSender<()>,
    wake_rx: Receiver<()>,
    watcher: Option<SignalWatcher>,
}

impl Daemon {
    pub fn new(config: Config) -> Self {
        let (wake, wake_rx) = sync_channel(1);
        Self {
            config,
            client: MprisClient::default(),
            state: State::Idle,
            stopped: Arc::new(AtomicBool::new(false)),
            wake,
            wake_rx,
            watcher: None,
        }
    }

    pub fn control(&self) -> Control {
        Control {
            stopped: Arc::clone(&self.stopped),
            wake: self.wake.clone(),
        }
    }

    /// Polls and reacts to D-Bus wake-ups until stopped, then gives the player
    /// back the volume it had before we lowered it.
    pub fn run(mut self) {
        loop {
            if self.stopped.load(Ordering::Acquire) {
                break;
            }
            self.ensure_watcher();
            self.tick();
            if self.stopped.load(Ordering::Acquire) {
                break;
            }
            match self.wake_rx.recv_timeout(self.config.poll_interval) {
                Ok(()) => while self.wake_rx.try_recv().is_ok() {},
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        self.restore();
    }

    fn ensure_watcher(&mut self) {
        if self.watcher.as_ref().is_some_and(|watcher| !watcher.is_closed()) {
            return;
        }
        self.watcher = None;
        match SignalWatcher::start(self.wake.clone()) {
            Ok(watcher) => self.watcher = Some(watcher),
            Err(error) => eprintln!("failed to watch D-Bus signals: {error}"),
        }
    }

    fn tick(&mut self) {
        let players = match self.client.players() {
            Ok(players) => players,
            Err(error) => {
                eprintln!("failed to list MPRIS players: {error}");
                return;
            }
        };
        let Some(player) = players.iter().find(|player| self.config.player.matches(player)) else {
            self.state = State::Idle;
            return;
        };
        let browser_playing =
            players.iter().any(|player| self.config.browser.matches(player) && player.is_playing());

        match self.state.action(browser_playing) {
            Some(Action::Duck) => self.duck(player),
            Some(Action::Unduck) => self.unduck(player),
            None => {}
        }
    }

    fn duck(&mut self, player: &Player) {
        let restore_to = match player.volume() {
            Ok(volume) => volume,
            Err(error) => {
                eprintln!("failed to read volume of {player}: {error}");
                return;
            }
        };
        // Committed before fading so that a fade failing part-way still leaves
        // the original volume available to restore.
        self.state = State::Ducked {
            restore_to,
        };
        if let Err(error) = volume::fade(
            restore_to,
            self.config.lower,
            self.config.fade,
            |level| player.set_volume(level),
        ) {
            eprintln!("failed to lower {player}: {error}");
        }
    }

    fn unduck(&mut self, player: &Player) {
        match player.fade_to(
            self.config.normal,
            self.config.fade,
        ) {
            Ok(()) => self.state = State::Idle,
            Err(error) => eprintln!("failed to raise {player} (retrying next poll): {error}"),
        }
    }

    fn restore(&mut self) {
        let State::Ducked {
            restore_to,
        } = self.state
        else {
            return;
        };
        match self.client.find(&self.config.player) {
            Ok(Some(player)) => {
                if let Err(error) = player.fade_to(
                    restore_to,
                    self.config.fade,
                ) {
                    eprintln!("failed to restore volume of {player}: {error}");
                }
            }
            Ok(None) => {}
            Err(error) => eprintln!(
                "failed to find player '{}' to restore: {error}",
                self.config.player
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ducks_only_when_idle_and_unducks_only_when_ducked() {
        let ducked = State::Ducked {
            restore_to: Volume::new(60).unwrap(),
        };
        assert_eq!(
            State::Idle.action(true),
            Some(Action::Duck)
        );
        assert_eq!(
            State::Idle.action(false),
            None
        );
        assert_eq!(
            ducked.action(true),
            None
        );
        assert_eq!(
            ducked.action(false),
            Some(Action::Unduck)
        );
    }
}
