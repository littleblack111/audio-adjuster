use std::{
    convert::Infallible,
    fmt,
    str::FromStr,
    sync::mpsc::{SyncSender, TrySendError},
    thread,
    time::Duration,
};

use zbus::{
    MatchRule,
    blocking::{Connection, MessageIterator, Proxy},
    message::Type,
};

use crate::volume::{self, Volume};

const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
const MPRIS_ROOT_INTERFACE: &str = "org.mpris.MediaPlayer2";
const MPRIS_PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";
const DBUS_INTERFACE: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const DBUS_PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";

/// `playerctld` re-exports whichever player was active last under its own bus
/// name and identity, so it would otherwise shadow the real application.
const PLAYERCTLD: &str = "playerctld";

/// Selects MPRIS players by identity (`Spotify`, `Mozilla zen`) or by the
/// player part of their bus name (`spotify`, or `firefox` for
/// `org.mpris.MediaPlayer2.firefox.instance_1_42`), case-insensitively.
#[derive(Clone, Debug)]
pub struct PlayerQuery(String);

impl PlayerQuery {
    pub fn matches(&self, player: &Player) -> bool {
        self.matches_names(
            player.identity(),
            player_name_part(player.bus_name()),
        )
    }

    fn matches_names(&self, identity: &str, bus_player_name: &str) -> bool {
        let query = self.0.as_str();
        if bus_player_name.eq_ignore_ascii_case(PLAYERCTLD)
            && !query.eq_ignore_ascii_case(PLAYERCTLD)
        {
            return false;
        }
        identity.eq_ignore_ascii_case(query) || bus_player_name.eq_ignore_ascii_case(query)
    }
}

impl FromStr for PlayerQuery {
    type Err = Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(s.to_owned()))
    }
}

impl fmt::Display for PlayerQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

fn player_name_part(bus_name: &str) -> &str {
    let name = bus_name.strip_prefix(MPRIS_PREFIX).unwrap_or(bus_name);
    name.split('.').next().unwrap_or(name)
}

/// A reachable MPRIS player, identified by its well-known bus name.
#[derive(Clone, Debug)]
pub struct Player {
    connection: Connection,
    bus_name: String,
    identity: String,
}

impl Player {
    fn new(connection: &Connection, bus_name: String) -> zbus::Result<Self> {
        let identity = Proxy::new(
            connection,
            bus_name.as_str(),
            MPRIS_PATH,
            MPRIS_ROOT_INTERFACE,
        )?
        .get_property::<String>("Identity")?;
        Ok(
            Self {
                connection: connection.clone(),
                bus_name,
                identity,
            },
        )
    }

    pub fn bus_name(&self) -> &str {
        &self.bus_name
    }

    pub fn identity(&self) -> &str {
        &self.identity
    }

    fn player_proxy(&self) -> zbus::Result<Proxy<'_>> {
        Proxy::new(
            &self.connection,
            self.bus_name.as_str(),
            MPRIS_PATH,
            MPRIS_PLAYER_INTERFACE,
        )
    }

    pub fn is_playing(&self) -> bool {
        self.player_proxy()
            .and_then(|proxy| proxy.get_property::<String>("PlaybackStatus"))
            .is_ok_and(|status| status == "Playing")
    }

    pub fn volume(&self) -> zbus::Result<Volume> {
        let volume: f64 = self.player_proxy()?.get_property("Volume")?;
        Ok(Volume::from_mpris(volume))
    }

    pub fn set_volume(&self, volume: Volume) -> zbus::Result<()> {
        self.player_proxy()?
            .set_property(
                "Volume",
                volume.to_mpris(),
            )
            .map_err(Into::into)
    }

    pub fn fade_to(&self, target: Volume, duration: Duration) -> zbus::Result<()> {
        let current = self.volume()?;
        volume::fade(
            current,
            target,
            duration,
            |level| self.set_volume(level),
        )
    }
}

impl fmt::Display for Player {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({})",
            self.identity, self.bus_name
        )
    }
}

/// Lists and controls MPRIS players over a session-bus connection that is
/// replaced whenever it stops working (e.g. after the session bus restarts).
#[derive(Default)]
pub struct MprisClient {
    connection: Option<Connection>,
}

impl MprisClient {
    pub fn players(&mut self) -> zbus::Result<Vec<Player>> {
        self.retry(
            |connection| {
                let names: Vec<String> = Proxy::new(
                    connection,
                    DBUS_INTERFACE,
                    DBUS_PATH,
                    DBUS_INTERFACE,
                )?
                .call(
                    "ListNames",
                    &(),
                )?;
                // A player that fails to answer (e.g. because it is quitting)
                // must not hide the others, so those are skipped.
                Ok(
                    names
                        .into_iter()
                        .filter(|name| name.starts_with(MPRIS_PREFIX))
                        .filter_map(
                            |bus_name| {
                                Player::new(
                                    connection, bus_name,
                                )
                                .ok()
                            },
                        )
                        .collect(),
                )
            },
        )
    }

    pub fn find(&mut self, query: &PlayerQuery) -> zbus::Result<Option<Player>> {
        Ok(self.players()?.into_iter().find(|player| query.matches(player)))
    }

    fn connection(&mut self) -> zbus::Result<Connection> {
        if let Some(connection) = &self.connection
            && !connection.is_closed()
        {
            return Ok(connection.clone());
        }
        let connection = Connection::session()?;
        self.connection = Some(connection.clone());
        Ok(connection)
    }

    fn retry<T>(
        &mut self,
        mut operation: impl FnMut(&Connection) -> zbus::Result<T>,
    ) -> zbus::Result<T> {
        let first = self.connection().and_then(|connection| operation(&connection));
        if let Ok(value) = first {
            Ok(value)
        } else {
            self.connection = None;
            let connection = Connection::session()?;
            self.connection = Some(connection.clone());
            operation(&connection)
        }
    }
}

/// Listens for MPRIS-related D-Bus signals and coalesces them into a single
/// pending wake-up. Callers still poll, so missed signals or a closed signal
/// connection only delay detection.
pub struct SignalWatcher {
    connection: Connection,
}

impl SignalWatcher {
    pub fn start(wake: SyncSender<()>) -> zbus::Result<Self> {
        let connection = Connection::session()?;
        let name_owner_changed = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(DBUS_INTERFACE)?
            .interface(DBUS_INTERFACE)?
            .member("NameOwnerChanged")?
            .build();
        let properties_changed = MatchRule::builder()
            .msg_type(Type::Signal)
            .interface(DBUS_PROPERTIES_INTERFACE)?
            .member("PropertiesChanged")?
            .add_arg(MPRIS_PLAYER_INTERFACE)?
            .build();
        let name_messages = MessageIterator::for_match_rule(
            name_owner_changed,
            &connection,
            Some(16),
        )?;
        let properties_messages = MessageIterator::for_match_rule(
            properties_changed,
            &connection,
            Some(16),
        )?;
        spawn_listener(
            "NameOwnerChanged",
            name_messages,
            wake.clone(),
        );
        spawn_listener(
            "PropertiesChanged",
            properties_messages,
            wake,
        );
        Ok(
            Self {
                connection,
            },
        )
    }

    pub fn is_closed(&self) -> bool {
        self.connection.is_closed()
    }
}

fn spawn_listener(label: &'static str, mut messages: MessageIterator, wake: SyncSender<()>) {
    thread::spawn(
        move || {
            for message in &mut messages {
                if let Err(error) = message {
                    eprintln!("failed to receive {label}: {error}");
                    break;
                }
                match wake.try_send(()) {
                    Ok(()) | Err(TrySendError::Full(())) => {}
                    Err(TrySendError::Disconnected(())) => break,
                }
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(s: &str) -> PlayerQuery {
        s.parse().unwrap()
    }

    #[test]
    fn extracts_player_part_of_bus_name() {
        assert_eq!(
            player_name_part("org.mpris.MediaPlayer2.firefox.instance_1_42"),
            "firefox"
        );
        assert_eq!(
            player_name_part("org.mpris.MediaPlayer2.spotify"),
            "spotify"
        );
        assert_eq!(
            player_name_part("other"),
            "other"
        );
    }

    #[test]
    fn matches_identity_or_bus_name_case_insensitively() {
        assert!(
            query("spotify").matches_names(
                "Spotify", "spotify"
            )
        );
        assert!(
            query("SPOTIFY").matches_names(
                "Spotify", "spotify"
            )
        );
        assert!(
            query("firefox").matches_names(
                "Mozilla zen",
                "firefox"
            )
        );
        assert!(
            query("mozilla zen").matches_names(
                "Mozilla zen",
                "firefox"
            )
        );
        assert!(
            !query("chromium").matches_names(
                "Mozilla zen",
                "firefox"
            )
        );
    }

    #[test]
    fn ignores_playerctld_unless_requested() {
        assert!(
            !query("spotify").matches_names(
                "Spotify",
                "playerctld"
            )
        );
        assert!(
            !query("Mozilla zen").matches_names(
                "Mozilla zen",
                "playerctld"
            )
        );
        assert!(
            query("playerctld").matches_names(
                "Spotify",
                "playerctld"
            )
        );
    }
}
