//! Normalization of remote input before it reaches the seat.
//!
//! Remote clients speak in their own coordinates: absolute pointers in normalized
//! [0, 1] of the captured stream, relative pointers in raw device deltas. This module turns that
//! into compositor space and keeps track of exactly which keys and buttons a given remote source
//! is holding, so a disconnect releases *only* that source's input and never the keys the person
//! at the machine is still pressing.
//!
//! Nothing here dispatches to clients by itself: the adapters feed the existing
//! `State::on_keyboard` / `on_pointer_*` paths, so remote input takes the same route through
//! binds, focus and seat state as a physical device.

use smithay::utils::{Logical, Point, Rectangle};

use super::{Generation, RemoteOwner};

/// Time stamp carried by a remote event, in microseconds.
///
/// The EIS and portal protocols both use microseconds; keeping the unit in the type stops the
/// conversion from being scattered across callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Micros(pub u64);

impl Micros {
    /// The compositor's own clock, for events a protocol does not stamp.
    pub fn now() -> Self {
        Self(smithay::backend::input::InputTime::now().micros())
    }

    pub fn into_input_time(self) -> smithay::backend::input::InputTime {
        // `InputTime` stores microseconds directly. Remote events are stamped by the client, and
        // the compositor only needs their order within a frame.
        smithay::backend::input::InputTime::from_micros(self.0)
    }
}

/// Where an absolute remote pointer position lands.
///
/// `rect` is the *logical* rectangle of the captured output as the compositor lays it out, in
/// global logical coordinates. It is not the stream's pixel size: the client's normalized position
/// is scaled onto the logical rectangle, so a 2x-scale output or an output at a non-zero origin
/// still receives the pointer where the user pointed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AbsoluteRegion {
    pub rect: Rectangle<f64, Logical>,
}

impl AbsoluteRegion {
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            rect: Rectangle::new(Point::from((x, y)), (width, height).into()),
        }
    }

    pub fn is_usable(&self) -> bool {
        self.rect.size.w > 0.0 && self.rect.size.h > 0.0
    }

    /// Maps a normalized [0, 1] position onto the region.
    ///
    /// Out-of-range values are clamped rather than dropped: a client that sends 1.0001 because of
    /// rounding would otherwise lose the pointer at the screen edge. A degenerate region has no
    /// meaningful position, so it maps to its origin.
    pub fn map(&self, normalized: (f64, f64)) -> Point<f64, Logical> {
        let (nx, ny) = (normalized.0.clamp(0.0, 1.0), normalized.1.clamp(0.0, 1.0));
        let origin = self.rect.loc;
        if !self.is_usable() {
            return origin;
        }
        // Stay strictly inside the region: the far edge belongs to whatever is next to it.
        let width = (self.rect.size.w - 1.0).max(0.0);
        let height = (self.rect.size.h - 1.0).max(0.0);
        Point::from((origin.x + nx * width, origin.y + ny * height))
    }

    /// Maps a normalized [0, 1] position onto the region's own coordinates, relative to its
    /// origin.
    ///
    /// Synthetic absolute events are handed to the compositor's input path, which adds the target
    /// output's global origin once. Passing global coordinates here would offset the pointer twice
    /// on any output placed away from the workspace origin.
    pub fn local_point(&self, normalized: (f64, f64)) -> Point<f64, Logical> {
        let (nx, ny) = (normalized.0.clamp(0.0, 1.0), normalized.1.clamp(0.0, 1.0));
        if !self.is_usable() {
            return Point::from((0.0, 0.0));
        }
        let width = (self.rect.size.w - 1.0).max(0.0);
        let height = (self.rect.size.h - 1.0).max(0.0);
        Point::from((nx * width, ny * height))
    }

    /// Maps a normalized position to the region's four corners, for tests and diagnostics.
    pub fn corners(&self) -> [Point<f64, Logical>; 4] {
        [
            self.map((0.0, 0.0)),
            self.map((1.0, 0.0)),
            self.map((0.0, 1.0)),
            self.map((1.0, 1.0)),
        ]
    }
}

/// Resolves a `NotifyKeyboardKeysym` request to an evdev keycode on the active layout.
///
/// A keysym only means something if the current keymap can produce it; anything the layout cannot
/// type is refused rather than guessed, so a client cannot ask for a key the user's keyboard does
/// not have. The returned code is raw evdev; callers add the XKB offset.
pub fn keysym_to_keycode(
    state: &crate::niri::State,
    keysym: i32,
    pressed: bool,
) -> Option<(u32, bool)> {
    use smithay::input::keyboard::Keysym;

    if keysym <= 0 {
        return None;
    }
    let wanted = Keysym::from(keysym as u32);
    if wanted == Keysym::NoSymbol {
        return None;
    }

    let keyboard = state.niri.seat.get_keyboard()?;
    // Smithay resolves this against the live keymap across all layouts and levels.
    let keycode = keyboard.keycode_for_keysym(wanted)?;
    Some((keycode.raw().saturating_sub(8), pressed))
}

/// A button or key that a remote source is currently holding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PressedInput {
    Key(u32),
    Button(u32),
}

/// Tracks held input per remote source, never globally.
///
/// Two sources can legitimately hold the same key (the person at the keyboard types `a` while the
/// remote client also presses `a`); the compositor's own `clear_input_state` cannot express that,
/// so releases are computed here.
#[derive(Debug, Default)]
pub struct HeldInput {
    keys: std::collections::BTreeSet<u32>,
    buttons: std::collections::BTreeSet<u32>,
}

impl HeldInput {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a press. Returns true when this is a new press of that input.
    pub fn press(&mut self, input: PressedInput) -> bool {
        match input {
            PressedInput::Key(code) => self.keys.insert(code),
            PressedInput::Button(code) => self.buttons.insert(code),
        }
    }

    /// Records a release. Returns true when the source actually held it.
    pub fn release(&mut self, input: PressedInput) -> bool {
        match input {
            PressedInput::Key(code) => self.keys.remove(&code),
            PressedInput::Button(code) => self.buttons.remove(&code),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }

    pub fn keys(&self) -> impl Iterator<Item = u32> + '_ {
        self.keys.iter().copied()
    }

    pub fn buttons(&self) -> impl Iterator<Item = u32> + '_ {
        self.buttons.iter().copied()
    }

    /// Everything a disconnect must release, keys first so modifiers go before buttons.
    pub fn drain_releases(&mut self) -> Vec<PressedInput> {
        let mut out = Vec::with_capacity(self.keys.len() + self.buttons.len());
        out.extend(self.keys.iter().copied().map(PressedInput::Key));
        out.extend(self.buttons.iter().copied().map(PressedInput::Button));
        self.keys.clear();
        self.buttons.clear();
        out
    }
}

/// A normalized remote input event, already tied to the session that may deliver it.
///
/// The generation is checked by the caller against the live lease before anything is dispatched,
/// so an event that was queued behind a session that has since ended is discarded instead of
/// landing in the new one.
#[derive(Debug, Clone, PartialEq)]
pub enum RemoteEvent {
    /// A key press/release, by Linux keycode (evdev, so XKB already applies the +8 offset).
    Key {
        code: u32,
        pressed: bool,
        time: Micros,
    },
    /// Relative pointer motion in device units.
    Motion { dx: f64, dy: f64, time: Micros },
    /// Absolute pointer position, normalized within one authorized capture region.
    MotionAbsolute {
        /// Index into the current lease's `regions`.
        region_index: usize,
        normalized: (f64, f64),
        time: Micros,
    },
    /// A pointer button, by Linux button code.
    Button {
        code: u32,
        pressed: bool,
        time: Micros,
    },
    /// Scroll by discrete steps (v120 units: 120 per notch).
    AxisDiscrete {
        horizontal: i32,
        vertical: i32,
        time: Micros,
    },
    /// Continuous scroll, in the same units libinput reports.
    AxisValue {
        horizontal: f64,
        vertical: f64,
        time: Micros,
    },
    /// End of one client-side event batch.
    Frame,
}

/// Where a source's events should be aimed.
#[derive(Debug, Clone, PartialEq)]
pub struct InputTarget {
    pub owner: RemoteOwner,
    pub generation: Generation,
    /// Logical region for absolute positions.
    pub region: AbsoluteRegion,
}

/// Why an event was refused.
#[derive(Debug, Clone, PartialEq)]
pub enum InputRejection {
    /// The session that produced the event is gone.
    StaleGeneration {
        event: Generation,
        current: Generation,
    },
    /// The session is live but the caller is not its owner.
    NotOwner(String),
    /// The event carried no devices or a device the session was not granted.
    DeviceNotGranted,
    /// A keycode or button code outside the range the compositor can interpret.
    InvalidCode(u32),
    /// Absolute positioning is impossible: the region is degenerate.
    NoRegion,
    /// A lock or revocation has already been requested.
    Revoked,
}

impl std::fmt::Display for InputRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StaleGeneration { event, current } => {
                write!(
                    f,
                    "event from stale generation {event}, current is {current}"
                )
            }
            Self::NotOwner(owner) => write!(f, "session is not owned by {owner}"),
            Self::DeviceNotGranted => write!(f, "event uses a device the session was not granted"),
            Self::InvalidCode(code) => write!(f, "code {code} is not a usable key or button"),
            Self::NoRegion => write!(f, "no logical region to map an absolute position onto"),
            Self::Revoked => write!(f, "input is revoked for this session"),
        }
    }
}

impl std::error::Error for InputRejection {}

/// Highest keycode the kernel and XKB agree on (evdev keycodes run 1..=0x2ff).
pub const MAX_KEY_CODE: u32 = 0x2ff;
/// Highest button code we accept: `BTN_TRIGGER_HAPPY40` is 0x2bf, so allow the full input.h range.
pub const MAX_BUTTON_CODE: u32 = 0x2ff;

/// Validates a keycode from a remote client.
pub fn check_key_code(code: u32) -> Result<u32, InputRejection> {
    if code == 0 || code > MAX_KEY_CODE {
        return Err(InputRejection::InvalidCode(code));
    }
    Ok(code)
}

/// Validates a button code from a remote client.
pub fn check_button_code(code: u32) -> Result<u32, InputRejection> {
    if code == 0 || code > MAX_BUTTON_CODE {
        return Err(InputRejection::InvalidCode(code));
    }
    Ok(code)
}

/// Finds the unique authorized region containing an EI absolute position.
///
/// EI coordinates live in the lease's combined logical layout, whose origin is the minimum
/// region origin; `ei_offset` is each region's offset from that origin. A position in a gap or
/// covered by more than one region is dropped rather than guessed.
pub(crate) fn ei_region_at(
    regions: &[super::CaptureRegion],
    x: f64,
    y: f64,
) -> Option<(usize, (f64, f64))> {
    if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
        return None;
    }
    let mut hit = None;
    for (index, region) in regions.iter().enumerate() {
        let ox = f64::from(region.ei_offset.0);
        let oy = f64::from(region.ei_offset.1);
        let width = f64::from(region.size.0);
        let height = f64::from(region.size.1);
        if width <= 0.0 || height <= 0.0 {
            continue;
        }
        if x >= ox && x < ox + width && y >= oy && y < oy + height {
            if hit.is_some() {
                return None;
            }
            hit = Some((index, ((x - ox) / width, (y - oy) / height)));
        }
    }
    hit
}

/// Delivers one normalized event to the compositor's existing input paths.
///
/// Absolute positions are mapped onto `region` — the captured output's logical rectangle, or the
/// whole workspace for a pure-input session — before they reach the seat, so the pointer lands
/// where the remote user pointed regardless of output origin, scale or transform.
///
/// Events are fed through [`State::process_input_event`] via the synthetic backend, which means a
/// remote key press runs the same bind matching, focus handling and seat accounting as a physical
/// one. Nothing here bypasses the lock check, so a locked session drops remote input.
pub fn dispatch(state: &mut crate::niri::State, generation: Generation, event: RemoteEvent) {
    use smithay::backend::input::{ButtonState, KeyState};

    use crate::remote::display_guard;
    use crate::remote::synthetic::{self, RemoteInputBackend, RemoteInputDevice};

    let Some(lease) = state.remote.lease().cloned() else {
        return;
    };
    if lease.generation != generation {
        return;
    }
    let devices = lease.devices;

    let time = match &event {
        RemoteEvent::Key { time, .. }
        | RemoteEvent::Motion { time, .. }
        | RemoteEvent::MotionAbsolute { time, .. }
        | RemoteEvent::Button { time, .. }
        | RemoteEvent::AxisDiscrete { time, .. }
        | RemoteEvent::AxisValue { time, .. } => *time,
        RemoteEvent::Frame => return,
    }
    .into_input_time();

    // Only absolute events are tied to a target output; relative and keyboard input has none.
    let target_output = match &event {
        RemoteEvent::MotionAbsolute { region_index, .. } => {
            let Some(region) = lease.regions.get(*region_index) else {
                return;
            };
            if !devices.pointer() {
                return;
            }
            Some(region.output.as_str())
        }
        _ => None,
    };
    let device = RemoteInputDevice::from_lease(&lease, target_output);

    let input = match event {
        RemoteEvent::Key {
            code,
            pressed,
            time: _,
        } => {
            if !devices.keyboard() {
                return;
            }
            let Ok(code) = check_key_code(code) else {
                return;
            };
            let key_state = if pressed {
                KeyState::Pressed
            } else {
                KeyState::Released
            };
            if let Some(held) = state.remote.held_mut(generation) {
                if pressed {
                    held.press(PressedInput::Key(code));
                } else {
                    held.release(PressedInput::Key(code));
                }
            }
            synthetic::keyboard_event(device, code, key_state, time)
        }
        RemoteEvent::Motion { dx, dy, time: _ } => {
            if !devices.pointer() {
                return;
            }
            if !dx.is_finite() || !dy.is_finite() {
                return;
            }
            synthetic::motion_event(device, (dx, dy).into(), time)
        }
        RemoteEvent::MotionAbsolute {
            region_index,
            normalized,
            time: _,
        } => {
            if !devices.pointer() {
                return;
            }
            let Some(region) = lease.regions.get(region_index) else {
                return;
            };
            let Some(logical) = display_guard::logical_region(state, &region.output) else {
                return;
            };
            if !logical.is_usable() {
                return;
            }
            let position = logical.local_point(normalized);
            synthetic::motion_absolute_event(device, position, time)
        }
        RemoteEvent::Button {
            code,
            pressed,
            time: _,
        } => {
            if !devices.pointer() {
                return;
            }
            let Ok(code) = check_button_code(code) else {
                return;
            };
            let button_state = if pressed {
                ButtonState::Pressed
            } else {
                ButtonState::Released
            };
            if let Some(held) = state.remote.held_mut(generation) {
                if pressed {
                    held.press(PressedInput::Button(code));
                } else {
                    held.release(PressedInput::Button(code));
                }
            }
            synthetic::button_event(device, code, button_state, time)
        }
        RemoteEvent::AxisDiscrete {
            horizontal,
            vertical,
            time: _,
        } => {
            if !devices.pointer() {
                return;
            }
            synthetic::axis_discrete_event(device, horizontal, vertical, time)
        }
        RemoteEvent::AxisValue {
            horizontal,
            vertical,
            time: _,
        } => {
            if !devices.pointer() {
                return;
            }
            if !horizontal.is_finite() || !vertical.is_finite() {
                return;
            }
            synthetic::axis_value_event(device, horizontal, vertical, time)
        }
        RemoteEvent::Frame => return,
    };

    state.process_input_event::<RemoteInputBackend>(input);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::{DeviceMask, DisplayMode, Privacy, RemoteManager};

    #[test]
    fn absolute_mapping_hits_all_four_corners_of_an_offset_high_dpi_output() {
        // A 1.25x output at 2560x1440 occupies 2048x1152 logical pixels, placed at (1920, 0).
        let region = AbsoluteRegion::new(1920.0, 0.0, 2048.0, 1152.0);
        let corners = region.corners();

        let expected = [
            (1920.0, 0.0),
            (1920.0 + 2047.0, 0.0),
            (1920.0, 1151.0),
            (1920.0 + 2047.0, 1151.0),
        ];
        for (got, (x, y)) in corners.iter().zip(expected) {
            assert!((got.x - x).abs() < 1e-9, "corner x: got {got:?} want {x}");
            assert!((got.y - y).abs() < 1e-9, "corner y: got {got:?} want {y}");
        }
    }

    #[test]
    fn absolute_mapping_centre_and_clamping() {
        let region = AbsoluteRegion::new(0.0, 0.0, 100.0, 50.0);
        let centre = region.map((0.5, 0.5));
        assert!((centre.x - 49.5).abs() < 1e-9);
        assert!((centre.y - 24.5).abs() < 1e-9);

        // Out of range is clamped, not dropped.
        assert_eq!(region.map((-3.0, 5.0)), region.map((0.0, 1.0)));
        assert_eq!(region.map((2.0, -1.0)), region.map((1.0, 0.0)));
    }

    #[test]
    fn degenerate_region_maps_to_origin() {
        let region = AbsoluteRegion::new(10.0, 20.0, 0.0, 0.0);
        assert!(!region.is_usable());
        assert_eq!(region.map((0.5, 0.5)), Point::from((10.0, 20.0)));
        assert_eq!(region.map((1.0, 1.0)), Point::from((10.0, 20.0)));
    }

    #[test]
    fn held_input_tracks_keys_and_buttons_separately() {
        let mut held = HeldInput::new();
        assert!(held.is_empty());

        assert!(held.press(PressedInput::Key(38)));
        assert!(
            !held.press(PressedInput::Key(38)),
            "double press is not new"
        );
        assert!(held.press(PressedInput::Button(272)));
        assert!(!held.is_empty());

        assert!(held.release(PressedInput::Key(38)));
        assert!(!held.release(PressedInput::Key(38)), "already released");
        assert!(held.press(PressedInput::Key(38)));

        let releases = held.drain_releases();
        // Keys first, then buttons.
        assert_eq!(
            releases,
            vec![PressedInput::Key(38), PressedInput::Button(272)]
        );
        assert!(held.is_empty());
        assert!(held.drain_releases().is_empty());
    }

    #[test]
    fn a_key_held_by_the_local_user_is_not_released_by_the_remote_source() {
        // The remote source holds only what it pressed; the local user's own tracking lives in
        // the seat, which we never clear wholesale.
        let mut remote = HeldInput::new();
        remote.press(PressedInput::Key(30));

        let mut local = HeldInput::new();
        local.press(PressedInput::Key(30));

        // The remote source disconnects and releases only its own view.
        assert_eq!(remote.drain_releases(), vec![PressedInput::Key(30)]);
        // The local tracker is untouched, so the user's `a` is still held.
        assert!(local.release(PressedInput::Key(30)));
    }

    #[test]
    fn key_and_button_codes_are_range_checked() {
        assert_eq!(check_key_code(38), Ok(38));
        assert_eq!(check_key_code(1), Ok(1));
        assert_eq!(check_key_code(0), Err(InputRejection::InvalidCode(0)));
        assert_eq!(
            check_key_code(0x300),
            Err(InputRejection::InvalidCode(0x300))
        );

        assert_eq!(check_button_code(272), Ok(272));
        assert_eq!(check_button_code(0), Err(InputRejection::InvalidCode(0)));
        assert_eq!(
            check_button_code(0x400),
            Err(InputRejection::InvalidCode(0x400))
        );
    }

    #[test]
    fn micros_to_input_time_is_monotonic() {
        let a = Micros(1_000).into_input_time();
        let b = Micros(2_000).into_input_time();
        assert!(a.micros() < b.micros());
        // Portal and EIS both stamp microseconds, and `InputTime` stores microseconds directly, so
        // the value passes through without rescaling.
        assert_eq!(Micros(1_500).into_input_time().micros(), 1_500);
        assert_eq!(Micros(1_500).into_input_time().millis(), 1);
    }

    #[test]
    fn an_event_targeted_at_an_ended_session_is_rejected_by_generation() {
        let mut manager = RemoteManager::new();
        let owner = crate::remote::RemoteOwner::Portal {
            sender: ":1.7".to_owned(),
            session: "/org/freedesktop/portal/desktop/session/1_7/a".to_owned(),
        };
        let grant = manager
            .begin(crate::remote::BeginRequest {
                owner: owner.clone(),
                privacy: Privacy::Private,
                devices: DeviceMask(DeviceMask::POINTER),
                mode: Some(DisplayMode {
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60.0,
                }),
                scale: None,
            })
            .unwrap();

        let target = InputTarget {
            owner: owner.clone(),
            generation: grant.generation,
            region: AbsoluteRegion::new(0.0, 0.0, 1920.0, 1080.0),
        };
        assert!(manager.is_current(&target.owner, target.generation));

        manager.mark_active(grant.generation).unwrap();
        manager.begin_locking(&owner, grant.generation).unwrap();
        manager.finish(grant.generation).unwrap();

        // The same event, arriving after the session ended, no longer matches the manager.
        assert!(!manager.is_current(&target.owner, target.generation));
    }
}
