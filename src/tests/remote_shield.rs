//! Privacy shield must not be undone by input.
//!
//! A private remote session turns the physical outputs off (`monitors_active == false`). The
//! normal input path wakes monitors on key presses and pointer movement, and that applies to the
//! remote client's synthetic backend too, because remote input deliberately reuses
//! `State::process_input_event`. These tests pin that neither the local desk nor the remote
//! client can repaint the physical screens while the shield is up, and that the shield really is
//! lifted once no private lease is held.

use smithay::backend::input::{InputEvent, InputTime, KeyState, Keycode};

use crate::remote::{
    synthetic, BeginRequest, DeviceMask, DisplayMode, Generation, Privacy, RemoteOwner,
};
use crate::tests::fixture::Fixture;
use crate::tests::test_input_backend::{TestInputBackend, TestKeyboardKeyEvent};

fn local_key_press(f: &mut Fixture) {
    let state = f.niri_state();
    state.process_input_event(InputEvent::<TestInputBackend>::Keyboard {
        event: TestKeyboardKeyEvent {
            time: InputTime::from_micros(0),
            code: Keycode::new(30 + 8),
            state: KeyState::Pressed,
            count: 1,
        },
    });
}

fn remote_key_press(f: &mut Fixture) {
    let state = f.niri_state();
    let device = synthetic::RemoteInputDevice {
        owner: RemoteOwner::Portal {
            sender: ":1.42".to_owned(),
            session: "s1".to_owned(),
        },
        generation: Generation::for_tests(1),
        output: None,
    };
    let event = synthetic::keyboard_event(device, 30, KeyState::Pressed, InputTime::from_micros(0));
    state.process_input_event::<synthetic::RemoteInputBackend>(event);
}

fn hold_private_lease(f: &mut Fixture) {
    let state = f.niri_state();
    state
        .remote
        .begin(BeginRequest {
            owner: RemoteOwner::Portal {
                sender: ":1.42".to_owned(),
                session: "s1".to_owned(),
            },
            privacy: Privacy::Private,
            devices: DeviceMask(DeviceMask::KEYBOARD | DeviceMask::POINTER),
            mode: Some(DisplayMode {
                width: 1920,
                height: 1080,
                refresh_hz: 60.0,
            }),
            scale: None,
        })
        .unwrap();
    // What `hide_physical_outputs` does once the private screen is ready.
    state.niri.monitors_active = false;
}

#[test]
fn local_input_does_not_wake_monitors_during_a_private_shield() {
    let mut f = Fixture::new();
    hold_private_lease(&mut f);

    local_key_press(&mut f);

    let state = f.niri_state();
    assert!(
        !state.niri.monitors_active,
        "a local key press woke the shielded outputs"
    );
}

#[test]
fn remote_input_does_not_wake_monitors_during_a_private_shield() {
    let mut f = Fixture::new();
    hold_private_lease(&mut f);

    remote_key_press(&mut f);

    let state = f.niri_state();
    assert!(
        !state.niri.monitors_active,
        "remote input woke the shielded outputs"
    );
}

#[test]
fn power_on_action_does_not_lift_a_private_shield() {
    let mut f = Fixture::new();
    hold_private_lease(&mut f);

    f.niri_state().do_action(
        niri_config::Action::PowerOnMonitors,
        false,
        InputTime::from_micros(0),
    );

    let state = f.niri_state();
    assert!(
        !state.niri.monitors_active,
        "PowerOnMonitors lifted the privacy shield"
    );
}

#[test]
fn input_still_wakes_monitors_without_a_private_lease() {
    let mut f = Fixture::new();
    f.niri_state().niri.monitors_active = false;

    local_key_press(&mut f);

    assert!(
        f.niri_state().niri.monitors_active,
        "ordinary power-off must still wake on input"
    );
}

#[test]
fn a_shared_input_only_lease_does_not_block_waking() {
    let mut f = Fixture::new();
    f.niri_state()
        .remote
        .begin(BeginRequest {
            owner: RemoteOwner::Portal {
                sender: ":1.42".to_owned(),
                session: "s1".to_owned(),
            },
            privacy: Privacy::Shared,
            devices: DeviceMask(DeviceMask::KEYBOARD | DeviceMask::POINTER),
            mode: None,
            scale: None,
        })
        .unwrap();
    f.niri_state().niri.monitors_active = false;

    local_key_press(&mut f);

    assert!(
        f.niri_state().niri.monitors_active,
        "a shared input-only lease leaves the physical screens alone"
    );
}
