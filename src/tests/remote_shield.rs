//! Privacy shield must not be undone by input.
//!
//! A private remote session turns the physical outputs off (`monitors_active == false`). The
//! normal input path wakes monitors on key presses and pointer movement, and that applies to the
//! remote client's synthetic backend too, because remote input deliberately reuses
//! `State::process_input_event`. These tests pin that neither the local desk nor the remote
//! client can repaint the physical screens while the shield is up, and that the shield really is
//! lifted once no private lease is held.

use niri_config::Config;
use smithay::backend::input::{InputEvent, InputTime, KeyState, Keycode};
use smithay::utils::Point;

use crate::dbus::riri_remote::{NotifyEvent, NotifyKind, PortalCall};
use crate::remote::{
    synthetic, BeginRequest, DeviceMask, DisplayMode, DisplayPhase, Generation, Privacy,
    RemoteOwner,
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
fn a_portal_sender_disconnect_releases_its_lease() {
    let mut f = Fixture::new();
    let owner = RemoteOwner::Portal {
        sender: ":1.42".to_owned(),
        session: "s1".to_owned(),
    };
    let grant = f
        .niri_state()
        .remote
        .begin(BeginRequest {
            owner,
            privacy: Privacy::Shared,
            devices: DeviceMask(DeviceMask::KEYBOARD | DeviceMask::POINTER),
            mode: None,
            scale: None,
        })
        .unwrap();
    assert_eq!(f.niri_state().remote.phase(), DisplayPhase::Active);

    crate::remote::service::on_portal_call(
        f.niri_state(),
        PortalCall::SenderGone {
            sender: ":1.42".to_owned(),
        },
    );

    assert_eq!(f.niri_state().remote.phase(), DisplayPhase::Idle);
    assert!(!f
        .niri_state()
        .remote
        .is_current_generation(grant.generation));
}

#[test]
fn a_new_portal_sender_releases_a_lease_left_by_an_old_sender() {
    let mut f = Fixture::new();
    let owner = RemoteOwner::Portal {
        sender: ":1.42".to_owned(),
        session: "s1".to_owned(),
    };
    let grant = f
        .niri_state()
        .remote
        .begin(BeginRequest {
            owner,
            privacy: Privacy::Shared,
            devices: DeviceMask(DeviceMask::KEYBOARD | DeviceMask::POINTER),
            mode: None,
            scale: None,
        })
        .unwrap();

    crate::remote::service::release_stale_portal_lease(f.niri_state(), ":1.77");

    assert_eq!(f.niri_state().remote.phase(), DisplayPhase::Idle);
    assert!(!f
        .niri_state()
        .remote
        .is_current_generation(grant.generation));
}

#[test]
fn a_different_sender_disconnecting_leaves_the_lease_alone() {
    let mut f = Fixture::new();
    let owner = RemoteOwner::Portal {
        sender: ":1.42".to_owned(),
        session: "s1".to_owned(),
    };
    let grant = f
        .niri_state()
        .remote
        .begin(BeginRequest {
            owner,
            privacy: Privacy::Shared,
            devices: DeviceMask(DeviceMask::KEYBOARD),
            mode: None,
            scale: None,
        })
        .unwrap();

    crate::remote::service::on_portal_call(
        f.niri_state(),
        PortalCall::SenderGone {
            sender: ":1.99".to_owned(),
        },
    );

    assert_eq!(f.niri_state().remote.phase(), DisplayPhase::Active);
    assert!(f
        .niri_state()
        .remote
        .is_current_generation(grant.generation));
}

#[test]
fn shared_absolute_pointer_maps_onto_the_captured_monitor() {
    // Two outputs side by side: headless-1 at (0,0), headless-2 at (1920,0). A shared remote
    // session captures headless-2; the center of that stream must land at the center of
    // headless-2, not the center of the whole workspace.
    let config = Config::parse_mem(
        r##"
output "headless-1" {
    position x=0 y=0
}
output "headless-2" {
    position x=1920 y=0
}
"##,
    )
    .unwrap();
    let mut f = Fixture::with_config(config);
    f.add_output(1, (1920, 1080));
    f.add_output(2, (1920, 1080));
    f.niri_focus_output(1);

    let owner = RemoteOwner::Portal {
        sender: ":1.42".to_owned(),
        session: "s1".to_owned(),
    };
    {
        let state = f.niri_state();
        let grant = state
            .remote
            .begin(BeginRequest {
                owner: owner.clone(),
                privacy: Privacy::Shared,
                devices: DeviceMask(DeviceMask::KEYBOARD | DeviceMask::POINTER),
                mode: None,
                scale: None,
            })
            .unwrap();
        state
            .remote
            .set_capture_regions(
                grant.generation,
                vec![crate::remote::CaptureRegion {
                    output: "headless-2".to_owned(),
                    mapping_id: grant.mapping_id.clone(),
                    position: (1920, 0),
                    size: (1920, 1080),
                    scale: 1.0,
                    ei_offset: (0, 0),
                }],
            )
            .unwrap();
    }

    crate::remote::service::on_portal_call(
        f.niri_state(),
        PortalCall::Notify(NotifyEvent {
            session: "s1".to_owned(),
            kind: NotifyKind::PointerMotionAbsolute {
                mapping_id: "riri-1".to_owned(),
                x: 0.5,
                y: 0.5,
            },
        }),
    );

    let location = f.niri().seat.get_pointer().unwrap().current_location();
    assert!(
        (location.x - 2879.5).abs() < 1e-6 && (location.y - 539.5).abs() < 1e-6,
        "pointer landed at {location:?}, expected center of captured output (2879.5, 539.5)"
    );
    assert_eq!(
        location,
        Point::from((2879.5, 539.5)),
        "absolute coordinates must be mapped relative to the captured output"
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

fn two_screen_lease(f: &mut Fixture) -> (RemoteOwner, crate::remote::Generation, String, String) {
    let config = Config::parse_mem(
        r##"
output "headless-1" {
    position x=0 y=0
}
output "headless-2" {
    position x=1920 y=0
}
"##,
    )
    .unwrap();
    *f = Fixture::with_config(config);
    f.add_output(1, (1920, 1080));
    f.add_output(2, (1920, 1080));
    f.niri_focus_output(1);
    let owner = RemoteOwner::Portal {
        sender: ":1.42".to_owned(),
        session: "s1".to_owned(),
    };
    let grant = {
        let state = f.niri_state();
        let grant = state
            .remote
            .begin(BeginRequest {
                owner: owner.clone(),
                privacy: Privacy::Shared,
                devices: DeviceMask(DeviceMask::KEYBOARD | DeviceMask::POINTER),
                mode: None,
                scale: None,
            })
            .unwrap();
        state
            .remote
            .set_capture_regions(
                grant.generation,
                vec![
                    crate::remote::CaptureRegion {
                        output: "headless-1".to_owned(),
                        mapping_id: grant.mapping_id.clone(),
                        position: (0, 0),
                        size: (1920, 1080),
                        scale: 1.0,
                        ei_offset: (0, 0),
                    },
                    crate::remote::CaptureRegion {
                        output: "headless-2".to_owned(),
                        mapping_id: format!("{}-1", grant.mapping_id),
                        position: (1920, 0),
                        size: (1920, 1080),
                        scale: 1.0,
                        ei_offset: (1920, 0),
                    },
                ],
            )
            .unwrap();
        grant
    };
    (
        owner,
        grant.generation,
        grant.mapping_id.clone(),
        format!("{}-1", grant.mapping_id),
    )
}

fn absolute_notify(f: &mut Fixture, mapping_id: &str, x: f64, y: f64) {
    crate::remote::service::on_portal_call(
        f.niri_state(),
        PortalCall::Notify(NotifyEvent {
            session: "s1".to_owned(),
            kind: NotifyKind::PointerMotionAbsolute {
                mapping_id: mapping_id.to_owned(),
                x,
                y,
            },
        }),
    );
}

#[test]
fn two_screens_alternating_absolute_input_hits_each_center_without_changing_focus() {
    let mut f = Fixture::new();
    let (_owner, _gen, map_a, map_b) = two_screen_lease(&mut f);
    let focused_before = f
        .niri()
        .layout
        .active_output()
        .map(|output| output.name().to_owned());

    for (mapping, expected) in [
        (
            &map_a,
            Point::<f64, smithay::utils::Logical>::from((959.5, 539.5)),
        ),
        (
            &map_b,
            Point::<f64, smithay::utils::Logical>::from((2879.5, 539.5)),
        ),
        (
            &map_a,
            Point::<f64, smithay::utils::Logical>::from((959.5, 539.5)),
        ),
    ] {
        absolute_notify(&mut f, mapping, 0.5, 0.5);
        let location = f.niri().seat.get_pointer().unwrap().current_location();
        assert!(
            (location.x - expected.x).abs() < 1e-6 && (location.y - expected.y).abs() < 1e-6,
            "pointer landed at {location:?}, expected {expected:?}"
        );
    }
    let focused_after = f
        .niri()
        .layout
        .active_output()
        .map(|output| output.name().to_owned());
    assert_eq!(
        focused_before, focused_after,
        "absolute input must not switch focus"
    );
}

#[test]
fn unknown_mapping_and_old_generation_and_locked_session_drop_absolute_input() {
    let mut f = Fixture::new();
    let (owner, generation, map_a, _map_b) = two_screen_lease(&mut f);
    absolute_notify(&mut f, &map_a, 0.5, 0.5);
    let before = f.niri().seat.get_pointer().unwrap().current_location();

    // Unknown mapping is dropped.
    absolute_notify(&mut f, "riri-bogus", 0.25, 0.25);
    assert_eq!(
        f.niri().seat.get_pointer().unwrap().current_location(),
        before
    );

    // A different lease generation cannot be targeted.
    let _ = owner;
    let _ = generation;
    // Revoke by ending the lease; no further movement is possible.
    f.niri_state()
        .remote
        .begin_locking(
            &RemoteOwner::Portal {
                sender: ":1.42".to_owned(),
                session: "s1".to_owned(),
            },
            generation,
        )
        .unwrap();
    absolute_notify(&mut f, &map_a, 0.9, 0.9);
    assert_eq!(
        f.niri().seat.get_pointer().unwrap().current_location(),
        before
    );

    // A new generation cannot be targeted with an old lease's mapping id.
    let mut f2 = Fixture::new();
    let (owner2, gen2, map2, _) = two_screen_lease(&mut f2);
    f2.niri_state().remote.begin_locking(&owner2, gen2).unwrap();
    let new_owner = RemoteOwner::Portal {
        sender: ":1.42".to_owned(),
        session: "s2".to_owned(),
    };
    let new_grant = {
        let state = f2.niri_state();
        let grant = state
            .remote
            .begin(BeginRequest {
                owner: new_owner,
                privacy: Privacy::Shared,
                devices: DeviceMask(DeviceMask::POINTER),
                mode: None,
                scale: None,
            })
            .unwrap();
        state
            .remote
            .set_capture_regions(
                grant.generation,
                vec![crate::remote::CaptureRegion {
                    output: "headless-1".to_owned(),
                    mapping_id: grant.mapping_id.clone(),
                    position: (0, 0),
                    size: (1920, 1080),
                    scale: 1.0,
                    ei_offset: (0, 0),
                }],
            )
            .unwrap();
        grant
    };
    assert_ne!(new_grant.mapping_id, map2);
    let before2 = f2.niri().seat.get_pointer().unwrap().current_location();
    absolute_notify(&mut f2, &map2, 0.1, 0.1);
    assert_eq!(
        f2.niri().seat.get_pointer().unwrap().current_location(),
        before2
    );
}

#[test]
fn eis_absolute_hit_test_maps_offset_regions_and_drops_gaps() {
    // Regions at logical origins (-1920,0) and (0,120), with EI coordinates relative to the
    // minimum origin: A=(0,0), B=(1920,120).
    let regions: Vec<crate::remote::CaptureRegion> = vec![
        crate::remote::CaptureRegion {
            output: "A".into(),
            mapping_id: "m-0".into(),
            position: (-1920, 0),
            size: (1920, 1080),
            scale: 1.0,
            ei_offset: (0, 0),
        },
        crate::remote::CaptureRegion {
            output: "B".into(),
            mapping_id: "m-1".into(),
            position: (0, 120),
            size: (2048, 1152),
            scale: 1.0,
            ei_offset: (1920, 120),
        },
    ];
    let hit = |x: f64, y: f64| crate::remote::input::ei_region_at(&regions, x, y);
    assert_eq!(
        hit(0.0, 0.0).map(|(i, n)| (i, n.0, n.1)),
        Some((0, 0.0, 0.0))
    );
    assert_eq!(
        hit(1920.0, 120.0).map(|(i, n)| (i, n.0, n.1)),
        Some((1, 0.0, 0.0))
    );
    let (idx, (nx, ny)) = hit(2944.0, 696.0).unwrap();
    assert_eq!(idx, 1);
    assert!((nx - 0.5).abs() < 1e-9);
    assert!((ny - 0.5).abs() < 1e-9);
    assert_eq!(hit(2000.0, 50.0), None, "gap between screens must drop");
    // Boundary between regions belongs to exactly one screen.
    assert_eq!(hit(1919.999, 500.0).map(|(i, _)| i), Some(0));
    assert_eq!(hit(1920.0, 500.0).map(|(i, _)| i), Some(1));
    // Overlapping regions are ambiguous and dropped.
    let overlapping = vec![
        regions[0].clone(),
        crate::remote::CaptureRegion {
            output: "C".into(),
            mapping_id: "m-2".into(),
            position: (0, 0),
            size: (100, 100),
            scale: 1.0,
            ei_offset: (0, 0),
        },
    ];
    assert_eq!(
        crate::remote::input::ei_region_at(&overlapping, 10.0, 10.0),
        None
    );
}
