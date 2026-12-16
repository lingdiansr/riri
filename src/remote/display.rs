//! Display parameters for a remote session.
//!
//! Everything here is pure: it turns what a capturing client asked for into a validated
//! mode/scale pair. Nothing in this module touches the compositor, so a rejected request never
//! changes an output.

use std::fmt;

/// Smallest accepted edge length, in physical pixels.
pub const MIN_EDGE: u16 = 320;
/// Largest accepted edge length, in physical pixels.
pub const MAX_EDGE: u16 = 8192;
/// Largest accepted frame, 5K (5120x6480 is rejected; this bounds 6016x5520 etc.).
pub const MAX_PIXELS: u64 = 33_177_600;
/// Smallest accepted refresh rate, in Hz.
pub const MIN_REFRESH: f64 = 1.0;
/// Largest accepted refresh rate, in Hz.
pub const MAX_REFRESH: f64 = 240.0;
/// Scale guessed for a frame whose client reports nothing.
pub const DEFAULT_WIDTH: u16 = 1920;
pub const DEFAULT_HEIGHT: u16 = 1080;
pub const DEFAULT_REFRESH: f64 = 60.0;
/// Logical target the automatic scale is fitted to.
const LOGICAL_LONG_EDGE: f64 = 1920.0;
const LOGICAL_SHORT_EDGE: f64 = 1080.0;
pub const MIN_SCALE: f64 = 1.0;
pub const MAX_SCALE: f64 = 4.0;

/// A validated capture mode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayMode {
    pub width: u16,
    pub height: u16,
    pub refresh_hz: f64,
}

impl DisplayMode {
    /// Refresh rate rounded to the integer parameter the virtual output backend takes.
    ///
    /// Non-integer rates round rather than truncate, so 59.94 stays 60 instead of degrading to
    /// 59.
    pub fn refresh_rounded(&self) -> u32 {
        self.refresh_hz.round().clamp(1.0, MAX_REFRESH) as u32
    }

    /// Total pixels; always within [`MAX_PIXELS`] once validated.
    pub fn pixels(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    /// True when the frame is taller than it is wide.
    pub fn is_portrait(&self) -> bool {
        self.height > self.width
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum DisplayError {
    /// Width and height must both be present or both be absent.
    IncompleteSize {
        width: Option<u16>,
        height: Option<u16>,
    },
    /// An edge fell outside [`MIN_EDGE`]..=[`MAX_EDGE`].
    EdgeOutOfRange { width: u16, height: u16 },
    /// The frame has more pixels than [`MAX_PIXELS`].
    TooManyPixels {
        width: u16,
        height: u16,
        pixels: u64,
    },
    /// The refresh rate was not a finite number in range.
    RefreshOutOfRange(f64),
    /// A scale was given but is not a usable number.
    InvalidScale(f64),
    /// A scale was given outside [`MIN_SCALE`]..=[`MAX_SCALE`].
    ScaleOutOfRange(f64),
}

impl fmt::Display for DisplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IncompleteSize { width, height } => write!(
                f,
                "width and height must be given together (got width={width:?} height={height:?})"
            ),
            Self::EdgeOutOfRange { width, height } => write!(
                f,
                "frame {width}x{height} is outside the supported {MIN_EDGE}..={MAX_EDGE} px edge range"
            ),
            Self::TooManyPixels {
                width,
                height,
                pixels,
            } => write!(
                f,
                "frame {width}x{height} has {pixels} pixels, over the {MAX_PIXELS} limit"
            ),
            Self::RefreshOutOfRange(hz) => write!(
                f,
                "refresh rate {hz} is outside the supported {MIN_REFRESH}..={MAX_REFRESH} Hz range"
            ),
            Self::InvalidScale(scale) => write!(f, "scale {scale} is not a usable number"),
            Self::ScaleOutOfRange(scale) => write!(
                f,
                "scale {scale} is outside the supported {MIN_SCALE}..={MAX_SCALE} range"
            ),
        }
    }
}

impl std::error::Error for DisplayError {}

/// Validates a requested frame, filling defaults for whatever the client left out.
///
/// A missing size means "whatever the client default is" (1920x1080) and a missing refresh means
/// 60 Hz. A *partially* given size is rejected: guessing the missing half would silently change
/// the aspect ratio the client is about to encode.
pub fn resolve_mode(
    width: Option<u16>,
    height: Option<u16>,
    refresh_hz: Option<f64>,
) -> Result<DisplayMode, DisplayError> {
    let (width, height) = match (width, height) {
        (Some(width), Some(height)) => (width, height),
        (None, None) => (DEFAULT_WIDTH, DEFAULT_HEIGHT),
        (width, height) => return Err(DisplayError::IncompleteSize { width, height }),
    };

    if !(MIN_EDGE..=MAX_EDGE).contains(&width) || !(MIN_EDGE..=MAX_EDGE).contains(&height) {
        return Err(DisplayError::EdgeOutOfRange { width, height });
    }

    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_PIXELS {
        return Err(DisplayError::TooManyPixels {
            width,
            height,
            pixels,
        });
    }

    let refresh_hz = refresh_hz.unwrap_or(DEFAULT_REFRESH);
    if !refresh_hz.is_finite() || !(MIN_REFRESH..=MAX_REFRESH).contains(&refresh_hz) {
        return Err(DisplayError::RefreshOutOfRange(refresh_hz));
    }

    Ok(DisplayMode {
        width,
        height,
        refresh_hz,
    })
}

/// Picks the output scale for a validated mode.
///
/// Precedence is: an explicit user override, then a scale the client actually reported, then the
/// automatic guess. The automatic guess is fitted to a 1920x1080 logical workspace (long and short
/// edges are compared, so a portrait client is not scaled as if it were landscape) and rounded to
/// the nearest quarter step, midpoints up, clamped to 1..=4.
///
/// This is an *estimate of the logical workspace the client wants*; it is not a DPI measurement.
pub fn resolve_scale(width: u16, height: u16, override_scale: Option<f64>) -> anyhow::Result<f64> {
    resolve_scale_with_reported(width, height, override_scale, None)
}

/// [`resolve_scale`], with the scale the client explicitly reported as the middle tier.
pub fn resolve_scale_with_reported(
    width: u16,
    height: u16,
    override_scale: Option<f64>,
    reported_scale: Option<f64>,
) -> anyhow::Result<f64> {
    if let Some(scale) = override_scale {
        return check_scale(scale);
    }

    if let Some(scale) = reported_scale {
        return check_scale(scale);
    }

    Ok(automatic_scale(width, height))
}

fn check_scale(scale: f64) -> anyhow::Result<f64> {
    if !scale.is_finite() {
        return Err(DisplayError::InvalidScale(scale).into());
    }
    if !(MIN_SCALE..=MAX_SCALE).contains(&scale) {
        return Err(DisplayError::ScaleOutOfRange(scale).into());
    }
    Ok(scale)
}

/// The automatic guess: no validation, callers pass a validated mode.
pub fn automatic_scale(width: u16, height: u16) -> f64 {
    let width = f64::from(width);
    let height = f64::from(height);
    let long = width.max(height);
    let short = width.min(height);

    // Guard against a degenerate frame; validated modes are never zero.
    if long <= 0.0 || short <= 0.0 {
        return MIN_SCALE;
    }

    let guess = (long / LOGICAL_LONG_EDGE).min(short / LOGICAL_SHORT_EDGE);
    let steps = (guess / 0.25 + 0.5).floor();
    (steps * 0.25).clamp(MIN_SCALE, MAX_SCALE)
}

/// Rounds an arbitrary scale to the nearest quarter step, for reporting.
pub fn round_scale(scale: f64) -> f64 {
    ((scale / 0.25 + 0.5).floor() * 0.25).clamp(MIN_SCALE, MAX_SCALE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documented_automatic_scales() {
        // The examples the plan commits to.
        assert_eq!(resolve_scale(2560, 1440, None).unwrap(), 1.25);
        assert_eq!(resolve_scale(3840, 2160, None).unwrap(), 2.0);
        assert_eq!(resolve_scale(1080, 1920, None).unwrap(), 1.0);
    }

    #[test]
    fn automatic_scale_rounds_to_quarter_steps_midpoint_up() {
        // 1920x1080 is exactly 1x.
        assert_eq!(automatic_scale(1920, 1080), 1.0);
        // 2400x1350 guesses 1.25: exactly on a step.
        assert_eq!(automatic_scale(2400, 1350), 1.25);
        // 2016x1134 guesses 1.05, above the 1.125 midpoint? No: below it, so it stays at 1.
        assert_eq!(automatic_scale(2016, 1134), 1.0);
        // 2208x1242 guesses 1.15, which is past the 1.125 midpoint, so it rounds up.
        assert_eq!(automatic_scale(2208, 1242), 1.25);
        // 1920x1200 guesses min(1.0, 1.111) = 1.0: the long edge caps it.
        assert_eq!(automatic_scale(1920, 1200), 1.0);
        // 4K-wide frames clamp at 4.
        assert_eq!(automatic_scale(8192, 4608), 4.0);
        // Tiny frames clamp at 1.
        assert_eq!(automatic_scale(320, 240), 1.0);
    }

    #[test]
    fn portrait_swaps_long_and_short_edge() {
        // Both orientations of the same frame must resolve identically.
        for (width, height) in [(2560, 1440), (1440, 2560), (3840, 2160), (2160, 3840)] {
            assert_eq!(
                automatic_scale(width, height),
                automatic_scale(height, width),
                "{width}x{height} must match its transpose"
            );
        }

        // 2400x1080 is limited by its short edge (1080/1080 = 1.0), not by the 1.25 long edge.
        assert_eq!(automatic_scale(2400, 1080), 1.0);
        assert_eq!(automatic_scale(1080, 2400), 1.0);
        // 2160x3840 has a 3840 long edge for 2x and a 2160 short edge for exactly 2x.
        assert_eq!(automatic_scale(2160, 3840), 2.0);
        assert_eq!(automatic_scale(3840, 2160), 2.0);
        // A portrait frame whose short edge is generous still scales up.
        assert_eq!(automatic_scale(1440, 2560), 1.25);
    }

    #[test]
    fn override_wins_and_is_validated() {
        assert_eq!(resolve_scale(3840, 2160, Some(1.5)).unwrap(), 1.5);
        // Out of range.
        assert!(resolve_scale(3840, 2160, Some(0.5)).is_err());
        assert!(resolve_scale(3840, 2160, Some(4.5)).is_err());
        // Not a number.
        assert!(resolve_scale(3840, 2160, Some(f64::NAN)).is_err());
        assert!(resolve_scale(3840, 2160, Some(f64::INFINITY)).is_err());
        assert!(resolve_scale(3840, 2160, Some(f64::NEG_INFINITY)).is_err());
    }

    #[test]
    fn reported_scale_sits_between_override_and_automatic() {
        // Override beats a reported value.
        assert_eq!(
            resolve_scale_with_reported(3840, 2160, Some(1.25), Some(2.0)).unwrap(),
            1.25
        );
        // A reported value beats the automatic guess.
        assert_eq!(
            resolve_scale_with_reported(3840, 2160, None, Some(1.5)).unwrap(),
            1.5
        );
        // Nothing reported: automatic.
        assert_eq!(
            resolve_scale_with_reported(3840, 2160, None, None).unwrap(),
            2.0
        );
        // A bogus reported value is an error, not a silent fallback.
        assert!(resolve_scale_with_reported(3840, 2160, None, Some(0.0)).is_err());
    }

    #[test]
    fn mode_defaults_fill_absent_fields() {
        let mode = resolve_mode(None, None, None).unwrap();
        assert_eq!(mode.width, 1920);
        assert_eq!(mode.height, 1080);
        assert_eq!(mode.refresh_hz, 60.0);

        // Only the refresh missing.
        let mode = resolve_mode(Some(2560), Some(1440), None).unwrap();
        assert_eq!(mode.refresh_hz, 60.0);
    }

    #[test]
    fn incomplete_size_is_rejected() {
        assert!(matches!(
            resolve_mode(Some(1920), None, None),
            Err(DisplayError::IncompleteSize {
                width: Some(1920),
                height: None
            })
        ));
        assert!(matches!(
            resolve_mode(None, Some(1080), None),
            Err(DisplayError::IncompleteSize { .. })
        ));
    }

    #[test]
    fn edge_and_pixel_limits() {
        assert!(resolve_mode(Some(319), Some(320), None).is_err());
        assert!(resolve_mode(Some(320), Some(319), None).is_err());
        assert!(resolve_mode(Some(320), Some(320), None).is_ok());
        // 8192x4050 is exactly the largest frame the pixel cap allows at the 8192 edge limit.
        assert!(resolve_mode(Some(8192), Some(4050), None).is_ok());
        // 8192x4320 is under the edge limit but over the pixel cap.
        assert!(matches!(
            resolve_mode(Some(8192), Some(4320), None),
            Err(DisplayError::TooManyPixels { .. })
        ));
        assert!(resolve_mode(Some(8193), Some(4050), None).is_err());
        // 8192x8192 is within the edge limit but far over the pixel limit.
        assert!(matches!(
            resolve_mode(Some(8192), Some(8192), None),
            Err(DisplayError::TooManyPixels { .. })
        ));
        // Exactly at the pixel limit is accepted.
        let pixels = MAX_PIXELS as f64;
        let height = (pixels / 8192.0).floor() as u16;
        assert!(resolve_mode(Some(8192), Some(height), None).is_ok());
    }

    #[test]
    fn refresh_limits_and_rounding() {
        assert!(resolve_mode(Some(1920), Some(1080), Some(0.5)).is_err());
        assert!(resolve_mode(Some(1920), Some(1080), Some(240.5)).is_err());
        assert!(resolve_mode(Some(1920), Some(1080), Some(f64::NAN)).is_err());

        let mode = resolve_mode(Some(1920), Some(1080), Some(59.94)).unwrap();
        assert_eq!(mode.refresh_rounded(), 60);
        let mode = resolve_mode(Some(1920), Some(1080), Some(60.0)).unwrap();
        assert_eq!(mode.refresh_rounded(), 60);
        let mode = resolve_mode(Some(1920), Some(1080), Some(143.4)).unwrap();
        assert_eq!(mode.refresh_rounded(), 143);
    }

    #[test]
    fn portrait_detection() {
        assert!(resolve_mode(Some(1080), Some(1920), None)
            .unwrap()
            .is_portrait());
        assert!(!resolve_mode(Some(1920), Some(1080), None)
            .unwrap()
            .is_portrait());
        assert!(!resolve_mode(Some(1080), Some(1080), None)
            .unwrap()
            .is_portrait());
    }
}
