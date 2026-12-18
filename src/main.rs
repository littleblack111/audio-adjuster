mod daemon;
mod players;
mod volume;

use std::{process::ExitCode, time::Duration};

use anyhow::{Context, Result};
use clap::Parser;

use crate::{
    daemon::{Config, Daemon},
    players::{MprisClient, PlayerQuery},
    volume::Volume,
};

const DEFAULT_LOWER_VOLUME: Volume = Volume::new(45).unwrap();
const DEFAULT_NORMAL_VOLUME: Volume = Volume::new(80).unwrap();

/// Lowers an MPRIS player's volume while a browser is playing.
///
/// Runs as a daemon unless --lower or --normal is given.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Run as a daemon (the default without --lower/--normal)
    #[arg(short, long, conflicts_with_all = ["lower", "normal"])]
    daemon: bool,

    /// Set the player to the lower volume once and exit
    #[arg(
        short,
        long,
        conflicts_with = "normal"
    )]
    lower: bool,

    /// Set the player to the normal volume once and exit
    #[arg(
        short, long
    )]
    normal: bool,

    /// Volume in percent while the browser is playing
    #[arg(long, default_value_t = DEFAULT_LOWER_VOLUME)]
    lower_volume: Volume,

    /// Volume in percent otherwise
    #[arg(long, default_value_t = DEFAULT_NORMAL_VOLUME)]
    normal_volume: Volume,

    /// Duration of the volume fade, in milliseconds
    #[arg(
        short,
        long,
        default_value_t = 300
    )]
    volume_transition_delay: u64,

    /// How often the daemon checks the browser, in milliseconds
    #[arg(
        long,
        default_value_t = 1000
    )]
    loop_delay: u64,

    /// Player to adjust, by MPRIS identity or bus name
    #[arg(
        short,
        long,
        default_value = "spotify"
    )]
    player: PlayerQuery,

    /// Browser to watch, by MPRIS identity or bus name
    #[arg(
        short,
        long,
        default_value = "firefox"
    )]
    browser: PlayerQuery,
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    let fade = Duration::from_millis(cli.volume_transition_delay);
    if cli.lower {
        return set_volume_once(
            &cli.player,
            cli.lower_volume,
            fade,
        );
    }
    if cli.normal {
        return set_volume_once(
            &cli.player,
            cli.normal_volume,
            fade,
        );
    }

    let daemon = Daemon::new(
        Config {
            player: cli.player,
            browser: cli.browser,
            lower: cli.lower_volume,
            normal: cli.normal_volume,
            fade,
            poll_interval: Duration::from_millis(cli.loop_delay),
        },
    );
    let control = daemon.control();
    ctrlc::set_handler(move || control.stop()).context("failed to install signal handler")?;
    daemon.run();
    Ok(())
}

fn set_volume_once(query: &PlayerQuery, target: Volume, fade: Duration) -> Result<()> {
    let player = MprisClient::default()
        .find(query)
        .context("failed to list MPRIS players")?
        .with_context(|| format!("no MPRIS player matches '{query}'"))?;
    player
        .fade_to(
            target, fade,
        )
        .with_context(|| format!("failed to set volume of {player}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("audio-adjuster").chain(args.iter().copied()))
    }

    #[test]
    fn cli_definition_is_valid() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    #[test]
    fn accepts_each_mode_alone() {
        assert!(parse(&[]).is_ok());
        assert!(parse(&["--daemon"]).is_ok());
        assert!(parse(&["--lower"]).is_ok());
        assert!(parse(&["--normal"]).is_ok());
    }

    #[test]
    fn rejects_conflicting_modes() {
        assert!(parse(&["--lower", "--normal"]).is_err());
        assert!(parse(&["--daemon", "--lower"]).is_err());
        assert!(parse(&["--daemon", "--normal"]).is_err());
    }

    #[test]
    fn rejects_out_of_range_volumes() {
        assert!(parse(&["--lower-volume", "101"]).is_err());
        assert!(parse(&["--normal-volume", "-1"]).is_err());
        assert!(parse(&["--normal-volume", "100"]).is_ok());
    }
}
