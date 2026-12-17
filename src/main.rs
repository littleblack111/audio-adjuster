use std::{
    cell::RefCell,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::sleep,
    time::{Duration, Instant},
};

use clap::Parser;
use mpris::{DBusError, FindingError, PlaybackStatus, Player, PlayerFinder};

// Defaults
const DEFAULT_PLAYER_IDENTITY: &str = "spotify";
const DEFAULT_BROWSER_IDENTITY: &str = "firefox";

// percentages
const DEFAULT_LOWER_VOLUME: u8 = 45;
const DEFAULT_NORMAL_VOLUME: u8 = 80;
const DEFAULT_VOLUME_TRANSITION: u64 = 300;

const DEFAULT_LOOP_DELAY: u64 = 1000;

thread_local! {
    static PLAYERFINDER: RefCell<Option<PlayerFinder>> = const { RefCell::new(None) };
}

#[derive(Parser)]
struct Args {
    #[arg(
        short, long
    )]
    daemon: bool,

    #[arg(long, default_value_t = DEFAULT_LOOP_DELAY)]
    /// For --daemon
    /// in ms
    loop_delay: u64,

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
    /// in ms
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

fn find_player(name: &str) -> Result<Option<Player>, DBusError> {
    PLAYERFINDER.with(
        |cell| {
            let mut retried = false;

            loop {
                let mut finder = cell.borrow_mut();
                if finder.is_none() {
                    *finder = Some(PlayerFinder::new()?);
                }

                match finder.as_ref().unwrap().find_by_name(name) {
                    Ok(player) => return Ok(Some(player)),
                    Err(FindingError::NoPlayerFound) => return Ok(None),
                    Err(FindingError::DBusError(e)) => {
                        *finder = None;

                        if retried {
                            return Err(e);
                        }
                        retried = true;
                    }
                }
            }
        },
    )
}

fn normalize_volume(volume: f64) -> u8 {
    (volume * 100.0) as u8
}

fn denormal_volume(volume: u8) -> f64 {
    volume as f64 / 100.0
}

fn _set_volume(player: &Player, volume: u8, transition: &Duration) -> Result<(), DBusError> {
    let current_volume = normalize_volume(player.get_volume()?);

    if volume == current_volume {
        return Ok(());
    }

    let mut intervel = *transition / current_volume.abs_diff(volume).into();

    let range: Box<dyn Iterator<Item = u8>> = if current_volume > volume {
        Box::new((volume..=current_volume).rev())
    } else {
        Box::new(current_volume..=volume)
    };

    for v in range {
        let t = Instant::now();
        player.set_volume(denormal_volume(v))?;
        intervel = intervel.saturating_sub(t.elapsed());
        if !intervel.is_zero() {
            sleep(intervel);
        }
    }

    Ok(())
}

fn is_playing(player: &Player) -> bool {
    player.get_playback_status().map(|s| s == PlaybackStatus::Playing).unwrap_or(false)
}

fn daemon(
    player_name: &str,
    browser: &str,
    normal: u8,
    lower: u8,
    transition: &Duration,
    loop_delay: &Duration,
    interrupted: &AtomicBool,
) -> ! {
    let mut had_browser = false;
    let mut original_volume = None;

    loop {
        if interrupted.load(Ordering::Relaxed) {
            if let Some(volume) = original_volume {
                if let Ok(Some(player)) = find_player(player_name) {
                    set_volume(
                        &player, volume, transition,
                    );
                }
            }
            std::process::exit(0);
        }

        let player = match find_player(player_name) {
            Ok(Some(player)) => Some(player),
            Ok(None) => None,
            Err(e) => {
                eprintln!("Failed to find player '{player_name}': {e}");
                None
            }
        };

        if let Some(player) = player {
            if original_volume.is_none() {
                original_volume = player.get_volume().ok().map(normalize_volume);
            }

            let browser_playing = match find_player(browser) {
                Ok(Some(browser)) => is_playing(&browser),
                Ok(None) => false,
                Err(e) => {
                    eprintln!("Failed to find browser '{browser}': {e}");
                    false
                }
            };

            if !had_browser && browser_playing {
                if set_volume(
                    &player, lower, transition,
                ) {
                    had_browser = true;
                }
            } else if had_browser && !browser_playing {
                if set_volume(
                    &player, normal, transition,
                ) {
                    had_browser = false;
                }
            }
        }

        sleep(*loop_delay);
    }
}

fn set_volume(player: &Player, volume: u8, transition: &Duration) -> bool {
    match _set_volume(
        player, volume, transition,
    ) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("Failed to set volume: {e} for player {player:#?}");
            false
        }
    }
}

fn main() {
    let args = Args::parse();

    let transition_delay = Duration::from_millis(args.volume_transition_delay);

    if !args.daemon && (args.lower || args.normal) {
        let player = match find_player(&args.player) {
            Ok(Some(player)) => player,
            Ok(None) => {
                eprintln!(
                    "Player '{}' not found",
                    args.player
                );
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!(
                    "Failed to find player '{}': {e}",
                    args.player
                );
                std::process::exit(1);
            }
        };

        let volume = if args.lower { args.lower_volume } else { args.normal_volume };
        set_volume(
            &player,
            volume,
            &transition_delay,
        );
        return;
    }

    let interrupted = Arc::new(AtomicBool::new(false));
    let handler_interrupted = Arc::clone(&interrupted);
    if let Err(e) = ctrlc::set_handler(
        move || {
            handler_interrupted.store(
                true,
                Ordering::Relaxed,
            );
        },
    ) {
        eprintln!("Failed to register signal handler: {e}");
    }

    daemon(
        &args.player,
        &args.browser,
        args.normal_volume,
        args.lower_volume,
        &transition_delay,
        &Duration::from_millis(args.loop_delay),
        &interrupted,
    )
}
