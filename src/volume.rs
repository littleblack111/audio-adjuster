use std::{
    fmt,
    num::ParseIntError,
    str::FromStr,
    thread::sleep,
    time::{Duration, Instant},
};

/// A volume level in whole percent, guaranteed to be within `0..=100`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Volume(u8);

impl Volume {
    const MAX_PERCENT: u8 = 100;

    pub const fn new(percent: u8) -> Option<Self> {
        if percent <= Self::MAX_PERCENT { Some(Self(percent)) } else { None }
    }

    /// Converts a linear MPRIS volume (`1.0` = 100%), rounding and clamping
    /// values outside `0.0..=1.0`. Non-finite values are treated as silence.
    pub fn from_mpris(volume: f64) -> Self {
        if !volume.is_finite() {
            return Self(0);
        }
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the value is clamped to 0.0..=100.0 before the cast"
        )]
        let percent = (volume.clamp(
            0.0, 1.0,
        ) * 100.0)
            .round() as u8;
        Self(percent)
    }

    pub fn to_mpris(self) -> f64 {
        f64::from(self.0) / 100.0
    }

    /// Number of 1% steps between `self` and `target`.
    fn distance(self, target: Self) -> u8 {
        self.0.abs_diff(target.0)
    }

    /// The 1% levels between `self` (exclusive) and `target` (inclusive).
    fn steps_to(self, target: Self) -> impl Iterator<Item = Self> {
        let (from, to) = (
            self.0, target.0,
        );
        (1..=self.distance(target))
            .map(move |step| Self(if from > to { from - step } else { from + step }))
    }
}

impl fmt::Display for Volume {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ParseVolumeError {
    #[error(transparent)]
    NotANumber(#[from] ParseIntError),
    #[error("{0} is out of range, expected 0-100")]
    OutOfRange(u8),
}

impl FromStr for Volume {
    type Err = ParseVolumeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let percent = s.parse()?;
        Self::new(percent).ok_or(ParseVolumeError::OutOfRange(percent))
    }
}

/// Fades from `current` to `target` in 1% steps spread evenly over `duration`.
/// Steps are scheduled against a fixed start time, so slow D-Bus calls don't
/// stretch the total fade.
pub fn fade<E>(
    current: Volume,
    target: Volume,
    duration: Duration,
    mut set_volume: impl FnMut(Volume) -> Result<(), E>,
) -> Result<(), E> {
    let count = u32::from(current.distance(target));
    if count == 0 {
        return Ok(());
    }

    let interval = duration / count;
    let start = Instant::now();
    for (index, level) in (1..).zip(current.steps_to(target)) {
        set_volume(level)?;
        if index < count
            && let Some(remaining) =
                (start + interval * index).checked_duration_since(Instant::now())
        {
            sleep(remaining);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(percent: u8) -> Volume {
        Volume::new(percent).unwrap()
    }

    #[test]
    fn new_rejects_above_100() {
        assert_eq!(
            Volume::new(100),
            Some(Volume(100))
        );
        assert_eq!(
            Volume::new(101),
            None
        );
    }

    #[test]
    fn from_mpris_rounds_and_clamps() {
        assert_eq!(
            Volume::from_mpris(0.586_114),
            v(59)
        );
        assert_eq!(
            Volume::from_mpris(0.57),
            v(57)
        );
        assert_eq!(
            Volume::from_mpris(-0.5),
            v(0)
        );
        assert_eq!(
            Volume::from_mpris(1.5),
            v(100)
        );
        assert_eq!(
            Volume::from_mpris(f64::NAN),
            v(0)
        );
        assert_eq!(
            Volume::from_mpris(f64::INFINITY),
            v(0)
        );
    }

    #[test]
    fn mpris_round_trip_is_lossless() {
        for percent in 0..=100 {
            assert_eq!(
                Volume::from_mpris(v(percent).to_mpris()),
                v(percent)
            );
        }
    }

    #[test]
    fn steps_exclude_start_and_include_target() {
        assert_eq!(
            v(50).steps_to(v(47)).collect::<Vec<_>>(),
            [v(49), v(48), v(47)]
        );
        assert_eq!(
            v(47).steps_to(v(50)).collect::<Vec<_>>(),
            [v(48), v(49), v(50)]
        );
        assert_eq!(
            v(45).steps_to(v(45)).count(),
            0
        );
        assert_eq!(
            v(0).steps_to(v(100)).count(),
            100
        );
    }

    #[test]
    fn parses_percent_strings() {
        assert_eq!(
            "45".parse::<Volume>().unwrap(),
            v(45)
        );
        assert!(
            matches!(
                "101".parse::<Volume>(),
                Err(ParseVolumeError::OutOfRange(101))
            )
        );
        assert!(
            matches!(
                "-1".parse::<Volume>(),
                Err(ParseVolumeError::NotANumber(_))
            )
        );
    }

    #[test]
    fn fade_applies_every_step_in_order() {
        let mut levels = Vec::new();
        fade(
            v(50),
            v(47),
            Duration::ZERO,
            |level| {
                levels.push(level);
                Ok::<(), ()>(())
            },
        )
        .unwrap();
        assert_eq!(
            levels,
            [v(49), v(48), v(47)]
        );
    }

    #[test]
    fn fade_is_a_noop_at_the_same_volume() {
        let mut called = false;
        fade(
            v(45),
            v(45),
            Duration::ZERO,
            |_| {
                called = true;
                Ok::<(), ()>(())
            },
        )
        .unwrap();
        assert!(!called);
    }

    #[test]
    fn fade_stops_on_error() {
        let mut levels = Vec::new();
        let result = fade(
            v(50),
            v(47),
            Duration::ZERO,
            |level| {
                levels.push(level);
                if levels.len() == 2 { Err("boom") } else { Ok(()) }
            },
        );
        assert_eq!(
            result,
            Err("boom")
        );
        assert_eq!(
            levels,
            [v(49), v(48)]
        );
    }
}
