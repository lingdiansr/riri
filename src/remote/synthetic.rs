//! A synthetic `InputBackend` for remote input.
//!
//! Remote clients are not physical devices, but the compositor already has one correct way to turn
//! a key press or a pointer move into seat state, binds, focus changes and client events:
//! [`State::process_input_event`]. Rather than reimplementing that routing for remote input, this
//! module presents remote events as an ordinary backend, so a remote key press is handled by
//! exactly the same code that handles the keyboard on the desk.
//!
//! The backend is deliberately not installed in the compositor's device list: it exists per
//! session, carries the session's generation, and is dropped when the session ends.

use smithay::backend::input::{
    AbsolutePositionEvent, Axis, AxisRelativeDirection, AxisSource, ButtonState, Device,
    DeviceCapability, Event, InputBackend, InputEvent, InputTime, KeyState, KeyboardKeyEvent,
    Keycode, MouseButton, PointerAxisEvent, PointerButtonEvent, PointerMotionAbsoluteEvent,
    PointerMotionEvent, UnusedEvent,
};
use smithay::output::Output;
use smithay::utils::{Logical, Point, Size};

use crate::input::backend_ext::NiriInputDevice;
use crate::remote::{Generation, RemoteOwner};

/// Identity of one remote session's synthetic devices.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RemoteInputDevice {
    pub owner: RemoteOwner,
    pub generation: Generation,
    /// Output absolute coordinates are relative to: the leased virtual screen, or the monitor a
    /// shared session captures.
    pub output: Option<String>,
}

impl RemoteInputDevice {
    /// Builds the synthetic device for a live lease.
    ///
    /// The target output is carried along so absolute events map onto that screen even when a
    /// different output currently has focus.
    pub fn from_lease(lease: &crate::remote::Lease, output: Option<&str>) -> Self {
        Self {
            owner: lease.owner.clone(),
            generation: lease.generation,
            output: output.map(str::to_owned),
        }
    }
}

impl Device for RemoteInputDevice {
    fn id(&self) -> String {
        format!("riri-remote-{}", self.generation.get())
    }

    fn name(&self) -> String {
        format!("riri remote input (generation {})", self.generation.get())
    }

    fn has_capability(&self, capability: DeviceCapability) -> bool {
        matches!(
            capability,
            DeviceCapability::Keyboard | DeviceCapability::Pointer
        )
    }

    fn usb_id(&self) -> Option<(u32, u32)> {
        None
    }

    fn syspath(&self) -> Option<std::path::PathBuf> {
        None
    }
}

impl NiriInputDevice for RemoteInputDevice {
    fn output(&self, state: &crate::niri::State) -> Option<Output> {
        // Absolute positions are expressed in the target output's logical rectangle, so they
        // must be mapped against that output even when a different output has focus.
        let name = self.output.as_deref()?;
        state
            .niri
            .global_space
            .outputs()
            .find(|output| output.name() == name)
            .cloned()
    }
}

/// The backend marker type.
pub struct RemoteInputBackend;

impl InputBackend for RemoteInputBackend {
    type Device = RemoteInputDevice;

    type KeyboardKeyEvent = RemoteKeyboardEvent;
    type PointerMotionEvent = RemoteMotionEvent;
    type PointerMotionAbsoluteEvent = RemoteMotionAbsoluteEvent;
    type PointerButtonEvent = RemoteButtonEvent;
    type PointerAxisEvent = RemoteAxisEvent;

    type GestureSwipeBeginEvent = UnusedEvent;
    type GestureSwipeUpdateEvent = UnusedEvent;
    type GestureSwipeEndEvent = UnusedEvent;
    type GesturePinchBeginEvent = UnusedEvent;
    type GesturePinchUpdateEvent = UnusedEvent;
    type GesturePinchEndEvent = UnusedEvent;
    type GestureHoldBeginEvent = UnusedEvent;
    type GestureHoldEndEvent = UnusedEvent;

    type TouchDownEvent = UnusedEvent;
    type TouchUpEvent = UnusedEvent;
    type TouchMotionEvent = UnusedEvent;
    type TouchCancelEvent = UnusedEvent;
    type TouchFrameEvent = UnusedEvent;
    type TabletToolAxisEvent = UnusedEvent;
    type TabletToolProximityEvent = UnusedEvent;
    type TabletToolTipEvent = UnusedEvent;
    type TabletToolButtonEvent = UnusedEvent;

    type SwitchToggleEvent = UnusedEvent;

    type SpecialEvent = UnusedEvent;
}

macro_rules! remote_event {
    ($name:ident, $($field:ident: $ty:ty),+ $(,)?) => {
        #[derive(Debug, Clone)]
        pub struct $name {
            pub device: RemoteInputDevice,
            pub time: InputTime,
            $(pub $field: $ty,)+
        }

        impl Event<RemoteInputBackend> for $name {
            fn time(&self) -> InputTime {
                self.time
            }

            fn device(&self) -> RemoteInputDevice {
                self.device.clone()
            }
        }
    };
}

remote_event!(RemoteKeyboardEvent, code: Keycode, state: KeyState, count: u32);
remote_event!(RemoteMotionEvent, delta: Point<f64, Logical>);
remote_event!(RemoteMotionAbsoluteEvent, position: Point<f64, Logical>);
remote_event!(
    RemoteButtonEvent,
    button: Option<MouseButton>,
    button_code: u32,
    state: ButtonState,
);
remote_event!(
    RemoteAxisEvent,
    source: AxisSource,
    horizontal: Option<f64>,
    vertical: Option<f64>,
    horizontal_v120: Option<f64>,
    vertical_v120: Option<f64>,
);

impl KeyboardKeyEvent<RemoteInputBackend> for RemoteKeyboardEvent {
    fn key_code(&self) -> Keycode {
        self.code
    }

    fn state(&self) -> KeyState {
        self.state
    }

    fn count(&self) -> u32 {
        self.count
    }
}

impl PointerMotionEvent<RemoteInputBackend> for RemoteMotionEvent {
    fn delta_x(&self) -> f64 {
        self.delta.x
    }

    fn delta_y(&self) -> f64 {
        self.delta.y
    }

    fn delta_x_unaccel(&self) -> f64 {
        self.delta.x
    }

    fn delta_y_unaccel(&self) -> f64 {
        self.delta.y
    }
}

impl AbsolutePositionEvent<RemoteInputBackend> for RemoteMotionAbsoluteEvent {
    fn x(&self) -> f64 {
        self.position.x
    }

    fn y(&self) -> f64 {
        self.position.y
    }

    fn x_transformed(&self, width: i32) -> f64 {
        // The position arrived already mapped onto the target's logical rectangle, so the
        // transform is the identity and only the bounds need clamping.
        self.position
            .x
            .clamp(0.0, f64::from(width.saturating_sub(1)).max(0.0))
    }

    fn y_transformed(&self, height: i32) -> f64 {
        self.position
            .y
            .clamp(0.0, f64::from(height.saturating_sub(1)).max(0.0))
    }
}

impl PointerMotionAbsoluteEvent<RemoteInputBackend> for RemoteMotionAbsoluteEvent {}

impl PointerButtonEvent<RemoteInputBackend> for RemoteButtonEvent {
    fn button(&self) -> Option<MouseButton> {
        self.button
    }

    fn state(&self) -> ButtonState {
        self.state
    }

    fn button_code(&self) -> u32 {
        self.button_code
    }
}

impl PointerAxisEvent<RemoteInputBackend> for RemoteAxisEvent {
    fn amount(&self, axis: Axis) -> Option<f64> {
        match axis {
            Axis::Horizontal => self.horizontal,
            Axis::Vertical => self.vertical,
        }
    }

    fn amount_v120(&self, axis: Axis) -> Option<f64> {
        match axis {
            Axis::Horizontal => self.horizontal_v120,
            Axis::Vertical => self.vertical_v120,
        }
    }

    fn source(&self) -> AxisSource {
        self.source
    }

    fn relative_direction(&self, _axis: Axis) -> AxisRelativeDirection {
        // Remote scroll has no physical direction to report; clients send values already in the
        // compositor's coordinate sense.
        AxisRelativeDirection::Identical
    }
}

/// Builds a keyboard event for the compositor's input pipeline.
pub fn keyboard_event(
    device: RemoteInputDevice,
    code: u32,
    state: KeyState,
    time: InputTime,
) -> InputEvent<RemoteInputBackend> {
    InputEvent::Keyboard {
        event: RemoteKeyboardEvent {
            device,
            time,
            // XKB keycodes carry the +8 offset from evdev codes.
            code: Keycode::new(code + 8),
            state,
            count: 1,
        },
    }
}

pub fn motion_event(
    device: RemoteInputDevice,
    delta: Point<f64, Logical>,
    time: InputTime,
) -> InputEvent<RemoteInputBackend> {
    InputEvent::PointerMotion {
        event: RemoteMotionEvent {
            device,
            time,
            delta,
        },
    }
}

pub fn motion_absolute_event(
    device: RemoteInputDevice,
    position: Point<f64, Logical>,
    time: InputTime,
) -> InputEvent<RemoteInputBackend> {
    InputEvent::PointerMotionAbsolute {
        event: RemoteMotionAbsoluteEvent {
            device,
            time,
            position,
        },
    }
}

pub fn button_event(
    device: RemoteInputDevice,
    code: u32,
    state: ButtonState,
    time: InputTime,
) -> InputEvent<RemoteInputBackend> {
    InputEvent::PointerButton {
        event: RemoteButtonEvent {
            device,
            time,
            button: mouse_button_from_code(code),
            button_code: code,
            state,
        },
    }
}

/// Maps a Linux button code to the named pointer button, when it is a standard one.
///
/// Smithay's own `PointerButtonEvent::button` default does exactly this mapping, so remote events
/// go through the same codes and binds on `MouseLeft` behave identically.
fn mouse_button_from_code(code: u32) -> Option<MouseButton> {
    const BTN_LEFT: u32 = 0x110;
    const BTN_RIGHT: u32 = 0x111;
    const BTN_MIDDLE: u32 = 0x112;
    const BTN_FORWARD: u32 = 0x115;
    const BTN_BACK: u32 = 0x116;

    match code {
        // Smithay names only these five; side/extra buttons still deliver their raw code.
        BTN_LEFT => Some(MouseButton::Left),
        BTN_RIGHT => Some(MouseButton::Right),
        BTN_MIDDLE => Some(MouseButton::Middle),
        BTN_FORWARD => Some(MouseButton::Forward),
        BTN_BACK => Some(MouseButton::Back),
        _ => None,
    }
}

/// Continuous scroll, in the units the trackpad path expects.
pub fn axis_value_event(
    device: RemoteInputDevice,
    horizontal: f64,
    vertical: f64,
    time: InputTime,
) -> InputEvent<RemoteInputBackend> {
    InputEvent::PointerAxis {
        event: RemoteAxisEvent {
            device,
            time,
            source: AxisSource::Continuous,
            horizontal: Some(horizontal),
            vertical: Some(vertical),
            horizontal_v120: None,
            vertical_v120: None,
        },
    }
}

/// Discrete scroll, in v120 units (120 per notch).
pub fn axis_discrete_event(
    device: RemoteInputDevice,
    horizontal_v120: i32,
    vertical_v120: i32,
    time: InputTime,
) -> InputEvent<RemoteInputBackend> {
    InputEvent::PointerAxis {
        event: RemoteAxisEvent {
            device,
            time,
            source: AxisSource::Wheel,
            horizontal: None,
            vertical: None,
            horizontal_v120: (horizontal_v120 != 0).then_some(f64::from(horizontal_v120)),
            vertical_v120: (vertical_v120 != 0).then_some(f64::from(vertical_v120)),
        },
    }
}

/// Size of the logical space an absolute event is expressed in.
pub fn logical_size(size: (i32, i32)) -> Size<i32, Logical> {
    Size::from(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device() -> RemoteInputDevice {
        RemoteInputDevice {
            owner: RemoteOwner::Portal {
                sender: ":1.5".to_owned(),
                session: "/org/freedesktop/portal/desktop/session/1_5/a".to_owned(),
            },
            generation: Generation::for_tests(3),
            output: None,
        }
    }

    #[test]
    fn lease_device_targets_the_region_output_not_the_private_screen_name() {
        let lease = crate::remote::Lease {
            owner: RemoteOwner::Portal {
                sender: ":1.5".to_owned(),
                session: "/org/freedesktop/portal/desktop/session/1_5/a".to_owned(),
            },
            generation: Generation::for_tests(9),
            privacy: crate::remote::Privacy::Shared,
            devices: crate::remote::DeviceMask(crate::remote::DeviceMask::POINTER),
            output: Some("riri-remote-9".to_owned()),
            mapping_id: "riri-9".to_owned(),
            mode: None,
            scale: None,
            regions: std::sync::Arc::from([]),
        };
        let targeted = RemoteInputDevice::from_lease(&lease, Some("headless-2"));
        assert_eq!(targeted.output.as_deref(), Some("headless-2"));
        assert_ne!(targeted.output.as_deref(), lease.output.as_deref());
        assert_eq!(targeted.generation, lease.generation);

        let relative = RemoteInputDevice::from_lease(&lease, None);
        assert_eq!(relative.output, None);
    }

    #[test]
    fn keyboard_codes_carry_the_xkb_offset() {
        let event = keyboard_event(
            device(),
            30,
            KeyState::Pressed,
            InputTime::from_micros(1_000),
        );
        let InputEvent::Keyboard { event } = event else {
            panic!("wrong event kind");
        };
        // evdev KEY_A (30) is XKB keycode 38.
        assert_eq!(event.key_code().raw(), 38);
        assert_eq!(event.state(), KeyState::Pressed);
        assert_eq!(event.device().id(), "riri-remote-3");
    }

    #[test]
    fn absolute_positions_are_clamped_to_the_target() {
        let event = RemoteMotionAbsoluteEvent {
            device: device(),
            time: InputTime::from_micros(0),
            position: Point::from((5000.0, -20.0)),
        };
        assert_eq!(event.x_transformed(1920), 1919.0);
        assert_eq!(event.y_transformed(1080), 0.0);
    }

    #[test]
    fn absolute_positions_pass_through_inside_the_target() {
        let event = RemoteMotionAbsoluteEvent {
            device: device(),
            time: InputTime::from_micros(0),
            position: Point::from((100.0, 200.0)),
        };
        assert_eq!(event.x_transformed(1920), 100.0);
        assert_eq!(event.y_transformed(1080), 200.0);
    }

    #[test]
    fn discrete_scroll_only_fills_v120() {
        let InputEvent::PointerAxis { event } =
            axis_discrete_event(device(), 0, 240, InputTime::from_micros(0))
        else {
            panic!("wrong event kind");
        };
        assert_eq!(event.source(), AxisSource::Wheel);
        assert_eq!(event.amount(Axis::Vertical), None);
        assert_eq!(event.amount_v120(Axis::Vertical), Some(240.0));
        assert_eq!(event.amount_v120(Axis::Horizontal), None);
    }

    #[test]
    fn continuous_scroll_only_fills_amount() {
        let InputEvent::PointerAxis { event } =
            axis_value_event(device(), 1.5, -3.5, InputTime::from_micros(0))
        else {
            panic!("wrong event kind");
        };
        assert_eq!(event.source(), AxisSource::Continuous);
        assert_eq!(event.amount(Axis::Vertical), Some(-3.5));
        assert_eq!(event.amount(Axis::Horizontal), Some(1.5));
        assert_eq!(event.amount_v120(Axis::Vertical), None);
    }

    #[test]
    fn buttons_keep_both_the_named_and_numeric_code() {
        let InputEvent::PointerButton { event } = button_event(
            device(),
            272,
            ButtonState::Pressed,
            InputTime::from_micros(0),
        ) else {
            panic!("wrong event kind");
        };
        assert_eq!(event.button(), Some(MouseButton::Left));
        assert_eq!(event.button_code(), 272);
        assert_eq!(event.state(), ButtonState::Pressed);
    }

    #[test]
    fn a_non_standard_button_still_reports_its_code() {
        // BTN_TRIGGER_HAPPY1 is not a pointer button smithay names.
        let InputEvent::PointerButton { event } = button_event(
            device(),
            0x2c0,
            ButtonState::Pressed,
            InputTime::from_micros(0),
        ) else {
            panic!("wrong event kind");
        };
        assert_eq!(event.button(), None);
        assert_eq!(event.button_code(), 0x2c0);
    }

    #[test]
    fn relative_motion_reports_the_same_delta_accel_and_unaccel() {
        let InputEvent::PointerMotion { event } = motion_event(
            device(),
            Point::from((7.0, -4.0)),
            InputTime::from_micros(0),
        ) else {
            panic!("wrong event kind");
        };
        assert_eq!(event.delta(), Point::from((7.0, -4.0)));
        assert_eq!(event.delta_unaccel(), Point::from((7.0, -4.0)));
    }

    #[test]
    fn devices_expose_keyboard_and_pointer_only() {
        let device = device();
        assert!(device.has_capability(DeviceCapability::Keyboard));
        assert!(device.has_capability(DeviceCapability::Pointer));
        assert!(!device.has_capability(DeviceCapability::Touch));
        assert!(!device.has_capability(DeviceCapability::TabletTool));
    }
}
