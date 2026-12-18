use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, sleep},
    time::{Duration, Instant},
};

use clap::Parser;
use zbus::{
    MatchRule,
    blocking::{Connection, MessageIterator, Proxy},
    message::Type,
    zvariant::OwnedValue,
};

const DEFAULT_PLAYER_IDENTITY: &str = "spotify";
const DEFAULT_BROWSER_IDENTITY: &str = "firefox";
const DEFAULT_LOWER_VOLUME: u8 = 45;
const DEFAULT_NORMAL_VOLUME: u8 = 80;
const DEFAULT_VOLUME_TRANSITION: u64 = 300;
const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
const MPRIS_ROOT_INTERFACE: &str = "org.mpris.MediaPlayer2";
const MPRIS_PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";
const DBUS_INTERFACE: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const DBUS_PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";

#[derive(Parser)]
struct Args {
    #[arg(
        short, long
    )]
    daemon: bool,

    #[arg(
        short, long
    )]
    lower: bool,

    #[arg(
        short, long
    )]
    normal: bool,

    #[arg(long, default_value_t = DEFAULT_LOWER_VOLUME)]
    lower_volume: u8,

    #[arg(long, default_value_t = DEFAULT_NORMAL_VOLUME)]
    normal_volume: u8,

    #[arg(short, long, default_value_t = DEFAULT_VOLUME_TRANSITION)]
    volume_transition_delay: u64,

    #[arg(
        short,
        long,
        default_value_t = DEFAULT_PLAYER_IDENTITY.to_string()
    )]
    player: String,

    #[arg(
        short,
        long,
        default_value_t = DEFAULT_BROWSER_IDENTITY.to_string()
    )]
    browser: String,
}

#[derive(Clone, Debug)]
struct Player {
    connection: Connection,
    name: String,
}

#[derive(Debug)]
enum Event {
    NameOwnerChanged {
        name: String,
        new_owner: String,
    },
    PropertiesChanged {
        sender: Option<String>,
        interface: String,
        playback_status: Option<String>,
        volume: Option<f64>,
    },
}

fn player_proxy(player: &Player) -> zbus::Result<Proxy<'_>> {
    Proxy::new(
        &player.connection,
        player.name.as_str(),
        MPRIS_PATH,
        MPRIS_PLAYER_INTERFACE,
    )
}

fn normalize_volume(volume: f64) -> u8 {
    (volume.clamp(
        0.0, 1.0,
    ) * 100.0)
        .round() as u8
}

fn denormal_volume(volume: u8) -> f64 {
    volume as f64 / 100.0
}

fn get_property<T>(connection: &Connection, name: &str, property: &str) -> zbus::Result<T>
where
    T: TryFrom<OwnedValue>,
    T::Error: Into<zbus::Error>,
{
    Proxy::new(
        connection,
        name,
        MPRIS_PATH,
        MPRIS_PLAYER_INTERFACE,
    )?
    .get_property(property)
}

fn get_identity(connection: &Connection, name: &str) -> zbus::Result<String> {
    Proxy::new(
        connection,
        name,
        MPRIS_PATH,
        MPRIS_ROOT_INTERFACE,
    )?
    .get_property("Identity")
}

fn get_names(connection: &Connection) -> zbus::Result<Vec<String>> {
    Proxy::new(
        connection,
        DBUS_INTERFACE,
        DBUS_PATH,
        DBUS_INTERFACE,
    )?
    .call(
        "ListNames",
        &(),
    )
}

fn get_owner(connection: &Connection, name: &str) -> zbus::Result<String> {
    Proxy::new(
        connection,
        DBUS_INTERFACE,
        DBUS_PATH,
        DBUS_INTERFACE,
    )?
    .call(
        "GetNameOwner",
        &(name,),
    )
}

fn find_player(connection: &Connection, identity: &str) -> Option<Player> {
    let identity = identity.to_lowercase();
    get_names(connection)
        .ok()?
        .into_iter()
        .filter(|name| name.starts_with(MPRIS_PREFIX))
        .find(
            |name| {
                get_identity(
                    connection, name,
                )
                .is_ok_and(|name_identity| name_identity.to_lowercase().contains(&identity))
            },
        )
        .map(
            |name| Player {
                connection: connection.clone(),
                name,
            },
        )
}

fn is_browser_name(name: &str, browser: &str) -> bool {
    name.starts_with(&format!("{MPRIS_PREFIX}{browser}"))
}

fn is_playing(connection: &Connection, name: &str) -> bool {
    get_property::<String>(
        connection,
        name,
        "PlaybackStatus",
    )
    .is_ok_and(|status| status == "Playing")
}

fn spawn_name_owner_listener(connection: &Connection, sender: Sender<Event>) -> zbus::Result<()> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(DBUS_INTERFACE)?
        .interface(DBUS_INTERFACE)?
        .member("NameOwnerChanged")?
        .build();
    let mut messages = MessageIterator::for_match_rule(
        rule,
        connection,
        Some(32),
    )?;

    thread::spawn(
        move || {
            for message in &mut messages {
                let message = match message {
                    Ok(message) => message,
                    Err(error) => {
                        eprintln!("Failed to receive NameOwnerChanged: {error}");
                        break;
                    }
                };
                match message.body().deserialize::<(
                    String,
                    String,
                    String,
                )>() {
                    Ok((name, _, new_owner)) => {
                        if sender
                            .send(
                                Event::NameOwnerChanged {
                                    name,
                                    new_owner,
                                },
                            )
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(error) => eprintln!("Failed to decode NameOwnerChanged: {error}"),
                }
            }
        },
    );
    Ok(())
}

fn spawn_properties_listener(connection: &Connection, sender: Sender<Event>) -> zbus::Result<()> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(DBUS_PROPERTIES_INTERFACE)?
        .member("PropertiesChanged")?
        .add_arg(MPRIS_PLAYER_INTERFACE)?
        .build();
    let mut messages = MessageIterator::for_match_rule(
        rule,
        connection,
        Some(64),
    )?;

    thread::spawn(
        move || {
            for message in &mut messages {
                let message = match message {
                    Ok(message) => message,
                    Err(error) => {
                        eprintln!("Failed to receive PropertiesChanged: {error}");
                        break;
                    }
                };
                let sender_name = message.header().sender().map(|name| name.to_string());
                let changed = message.body().deserialize::<(
                    String,
                    HashMap<String, OwnedValue>,
                    Vec<String>,
                )>();
                match changed {
                    Ok((interface, properties, _)) => {
                        let playback_status = properties
                            .get("PlaybackStatus")
                            .and_then(|value| String::try_from(value.clone()).ok());
                        let volume = properties
                            .get("Volume")
                            .and_then(|value| f64::try_from(value.clone()).ok());
                        if sender
                            .send(
                                Event::PropertiesChanged {
                                    sender: sender_name,
                                    interface,
                                    playback_status,
                                    volume,
                                },
                            )
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(error) => eprintln!("Failed to decode PropertiesChanged: {error}"),
                }
            }
        },
    );
    Ok(())
}

fn add_expected_volume(expected: &Mutex<HashMap<u8, usize>>, volume: u8) {
    *expected.lock().unwrap().entry(volume).or_default() += 1;
}

fn remove_expected_volume(expected: &Mutex<HashMap<u8, usize>>, volume: u8) {
    let mut expected = expected.lock().unwrap();
    if let Some(count) = expected.get_mut(&volume) {
        *count -= 1;
        if *count == 0 {
            expected.remove(&volume);
        }
    }
}

fn consume_expected_volume(expected: &Mutex<HashMap<u8, usize>>, volume: u8) -> bool {
    let mut expected = expected.lock().unwrap();
    let Some(count) = expected.get_mut(&volume) else {
        return false;
    };
    *count -= 1;
    if *count == 0 {
        expected.remove(&volume);
    }
    true
}

fn set_volume(player: &Player, volume: u8, expected: &Mutex<HashMap<u8, usize>>) {
    add_expected_volume(
        expected, volume,
    );
    let result = player_proxy(player).and_then(
        |proxy| {
            proxy
                .set_property(
                    "Volume",
                    denormal_volume(volume),
                )
                .map_err(Into::into)
        },
    );
    if let Err(error) = result {
        remove_expected_volume(
            expected, volume,
        );
        eprintln!(
            "Failed to set volume: {error} for player {}",
            player.name
        );
    }
}

fn transition_volume(
    player: &Player,
    volume: u8,
    transition: &Duration,
    expected: &Mutex<HashMap<u8, usize>>,
) {
    let current_volume =
        match player_proxy(player).and_then(|proxy| proxy.get_property::<f64>("Volume")) {
            Ok(volume) => normalize_volume(volume),
            Err(error) => {
                eprintln!(
                    "Failed to get volume: {error} for player {}",
                    player.name
                );
                return;
            }
        };

    if volume == current_volume {
        return;
    }

    let interval = *transition / u32::from(current_volume.abs_diff(volume));
    let range: Box<dyn Iterator<Item = u8>> = if current_volume > volume {
        Box::new((volume..current_volume).rev())
    } else {
        Box::new(current_volume + 1..=volume)
    };
    let steps = current_volume.abs_diff(volume) as usize;

    for (index, value) in range.enumerate() {
        let started = Instant::now();
        set_volume(
            player, value, expected,
        );
        let remaining = interval.saturating_sub(started.elapsed());
        if index < steps && !remaining.is_zero() {
            sleep(remaining);
        }
    }
}

fn apply_browser_state(
    player: &Player,
    browser_playing: bool,
    manual_override: bool,
    normal: u8,
    lower: u8,
    transition: &Duration,
    expected: &Mutex<HashMap<u8, usize>>,
) {
    if !manual_override {
        transition_volume(
            player,
            if browser_playing { lower } else { normal },
            transition,
            expected,
        );
    }
}

struct DaemonArgs {
    browser: String,
    player: Player,
    player_owner: String,
    normal: u8,
    lower: u8,
    transition: Duration,
    connection: Connection,
    receiver: Receiver<Event>,
    browser_owners: HashMap<String, String>,
    browser_states: HashMap<String, bool>,
}

fn daemon(args: DaemonArgs) -> ! {
    let DaemonArgs {
        browser,
        player,
        mut player_owner,
        normal,
        lower,
        transition,
        connection,
        receiver,
        mut browser_owners,
        mut browser_states,
    } = args;
    let connection = &connection;
    let expected = Arc::new(Mutex::new(HashMap::new()));
    let original_volume =
        player_proxy(&player).and_then(|proxy| proxy.get_property::<f64>("Volume")).ok();
    if let Some(original_volume) = original_volume {
        let player = player.clone();
        let expected = Arc::clone(&expected);
        _ = ctrlc::set_handler(
            move || {
                transition_volume(
                    &player,
                    normalize_volume(original_volume),
                    &transition,
                    &expected,
                );
            },
        )
        .map_err(|error| eprintln!("Failed to register signal handler: {error}"));
    }

    let mut browser_playing = browser_states.values().any(|playing| *playing);
    let mut had_browser = browser_playing;
    let mut manual_override = false;
    if browser_playing {
        apply_browser_state(
            &player,
            true,
            false,
            normal,
            lower,
            &transition,
            &expected,
        );
    }

    loop {
        let event = receiver.recv().expect("D-Bus signal listeners stopped");
        match event {
            Event::NameOwnerChanged {
                name,
                new_owner,
            } => {
                if name == player.name {
                    player_owner = new_owner.clone();
                }
                if is_browser_name(
                    &name, &browser,
                ) {
                    if new_owner.is_empty() {
                        browser_owners.remove(&name);
                        browser_states.remove(&name);
                    } else {
                        browser_owners.insert(
                            name.clone(),
                            new_owner,
                        );
                        browser_states.insert(
                            name.clone(),
                            is_playing(
                                connection, &name,
                            ),
                        );
                    }
                    browser_playing = browser_states.values().any(|playing| *playing);
                    if browser_playing != had_browser {
                        had_browser = browser_playing;
                        apply_browser_state(
                            &player,
                            browser_playing,
                            manual_override,
                            normal,
                            lower,
                            &transition,
                            &expected,
                        );
                    }
                }
            }
            Event::PropertiesChanged {
                sender,
                interface,
                playback_status,
                volume,
            } => {
                if interface != MPRIS_PLAYER_INTERFACE {
                    continue;
                }
                let Some(sender) = sender else {
                    continue;
                };

                if sender == player_owner
                    && let Some(volume) = volume
                {
                    let volume = normalize_volume(volume);
                    if !consume_expected_volume(
                        &expected, volume,
                    ) {
                        if volume == 0 && manual_override {
                            manual_override = false;
                            apply_browser_state(
                                &player,
                                browser_playing,
                                false,
                                normal,
                                lower,
                                &transition,
                                &expected,
                            );
                            had_browser = browser_playing;
                        } else if volume > 0 {
                            manual_override = true;
                        }
                    }
                }

                let browser_name = browser_owners
                    .iter()
                    .find(|(_, owner)| **owner == sender)
                    .map(|(name, _)| name.clone());
                if let Some(name) = browser_name {
                    let playing = playback_status
                        .as_deref()
                        .map(|status| status == "Playing")
                        .unwrap_or_else(
                            || {
                                is_playing(
                                    connection, &name,
                                )
                            },
                        );
                    browser_states.insert(
                        name, playing,
                    );
                    browser_playing = browser_states.values().any(|playing| *playing);
                    if browser_playing != had_browser {
                        had_browser = browser_playing;
                        apply_browser_state(
                            &player,
                            browser_playing,
                            manual_override,
                            normal,
                            lower,
                            &transition,
                            &expected,
                        );
                    }
                }
            }
        }
    }
}

fn main() {
    let args = Args::parse();
    let transition = Duration::from_millis(args.volume_transition_delay);
    let connection = Connection::session().expect("Failed to connect to the session bus");
    let (sender, receiver) = mpsc::channel();

    spawn_name_owner_listener(
        &connection,
        sender.clone(),
    )
    .expect("Failed to subscribe to NameOwnerChanged");
    spawn_properties_listener(
        &connection,
        sender,
    )
    .expect("Failed to subscribe to PropertiesChanged");

    let player = loop {
        if let Some(player) = find_player(
            &connection,
            &args.player,
        ) {
            break Some(player);
        }
        if !args.daemon {
            break None;
        }
        if receiver.recv().is_err() {
            break None;
        }
    };
    let Some(player) = player else {
        eprintln!(
            "Could not find MPRIS player matching '{}'.",
            args.player
        );
        return;
    };

    if args.lower {
        let expected = Mutex::new(HashMap::new());
        transition_volume(
            &player,
            args.lower_volume,
            &transition,
            &expected,
        );
        return;
    }

    if args.normal {
        let expected = Mutex::new(HashMap::new());
        transition_volume(
            &player,
            args.normal_volume,
            &transition,
            &expected,
        );
        return;
    }

    let player_owner = get_owner(
        &connection,
        &player.name,
    )
    .expect("Failed to get the player bus name owner");
    let mut browser_owners = HashMap::new();
    let mut browser_states = HashMap::new();
    for name in
        get_names(&connection).expect("Failed to list session bus names").into_iter().filter(
            |name| {
                is_browser_name(
                    name,
                    &args.browser,
                )
            },
        )
    {
        if let Ok(owner) = get_owner(
            &connection,
            &name,
        ) {
            browser_states.insert(
                name.clone(),
                is_playing(
                    &connection,
                    &name,
                ),
            );
            browser_owners.insert(
                name, owner,
            );
        }
    }

    daemon(
        DaemonArgs {
            browser: args.browser,
            player,
            player_owner,
            normal: args.normal_volume,
            lower: args.lower_volume,
            transition,
            connection,
            receiver,
            browser_owners,
            browser_states,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::{add_expected_volume, consume_expected_volume, is_browser_name};
    use std::{collections::HashMap, sync::Mutex};

    #[test]
    fn browser_name_uses_prefix_matching() {
        assert!(
            is_browser_name(
                "org.mpris.MediaPlayer2.firefox.instance123",
                "firefox"
            )
        );
        assert!(
            !is_browser_name(
                "org.mpris.MediaPlayer2.chromium.instance123",
                "firefox"
            )
        );
    }

    #[test]
    fn expected_volume_changes_are_consumed_once() {
        let expected = Mutex::new(HashMap::new());
        add_expected_volume(
            &expected, 45,
        );
        assert!(
            consume_expected_volume(
                &expected, 45
            )
        );
        assert!(
            !consume_expected_volume(
                &expected, 45
            )
        );
    }
}
