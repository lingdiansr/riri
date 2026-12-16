//! Display protection for a private remote session.
//!
//! A private session does two things to the physical screens, in this order: it proves the
//! virtual output exists and has the requested mode, and only then does it stop scanning out every
//! physical connector. Shielding first and hoping the virtual output works would leave the user
//! with no picture at all.
//!
//! Teardown is deliberately asynchronous and refuses to guess. Physical outputs come back only
//! after the session lock has been *confirmed rendered* ([`Niri::lock_epoch`]), never on the lock
//! program's exit status, a timer, or `LockRenderState` alone. If confirmation does not arrive, the
//! display stays shielded and the local `Recover()` D-Bus call is the way back.
//!
//! This module never creates or removes outputs on its own initiative: it goes through
//! `Backend::create_virtual_output` / `remove_virtual_output` so the TTY and headless backends keep
//! their own bookkeeping.

use std::time::{Duration, Instant};

use smithay::output::Output;

use super::{DisplayMode, DisplayPhase, Lease, Privacy, RemoteError, RemoteManager, SavedOutput};
use crate::backend::Backend;
use crate::niri::State;

/// How long any single shielding or restoring step may take before it counts as failed.
pub const STEP_DEADLINE: Duration = Duration::from_secs(5);

/// How long to wait for the lock screen to confirm before shielding.
pub const LOCK_DEADLINE: Duration = Duration::from_secs(5);

/// What a shielding attempt produced.
#[derive(Debug, Clone, PartialEq)]
pub enum PrepareOutcome {
    /// Virtual output exists with the requested mode, physical connectors are off.
    Active { output: String },
    /// Nothing was changed; the caller must not publish a stream.
    Refused(String),
    /// Physical connectors were already partially disabled and the lock screen must come up.
    PartiallyShielded(String),
}

/// What a restore attempt produced.
#[derive(Debug, Clone, PartialEq)]
pub enum RestoreOutcome {
    /// Physical outputs are theirs again and the virtual output is gone.
    Restored,
    /// Still waiting for the lock screen to confirm.
    WaitingForLock,
    /// Restoring is unsafe; the display stays shielded.
    Shielded(String),
}

/// Captures the physical outputs a session is about to hide.
///
/// This is read *before* anything is disabled, because after the first connector is off the
/// compositor no longer knows where those outputs were.
pub fn capture_saved_outputs(state: &State) -> Vec<SavedOutput> {
    let niri = &state.niri;
    let config = niri.config.borrow();
    let focused = niri.layout.active_output().cloned();

    niri.global_space
        .outputs()
        .filter(|output| !crate::backend::VirtualOutputMarker::is_virtual(output))
        .map(|output| {
            let name = output.name();
            let geometry = niri
                .global_space
                .output_geometry(output)
                .map(|geo| (geo.loc.x, geo.loc.y))
                .unwrap_or((0, 0));
            let was_off = output
                .user_data()
                .get::<niri_config::OutputName>()
                .and_then(|output_name| config.outputs.find(output_name))
                .is_some_and(|config| config.off);
            SavedOutput {
                name,
                was_off,
                x: geometry.0,
                y: geometry.1,
                focused: focused.as_ref() == Some(output),
            }
        })
        .collect()
}

/// Brings the private screen up and hides the physical ones, or leaves everything alone.
///
/// The caller has already validated the mode and scale; this function only commits them.
pub fn prepare(state: &mut State, lease: &Lease) -> PrepareOutcome {
    let Some(mode) = lease.mode else {
        return PrepareOutcome::Refused("no mode was resolved for this session".to_owned());
    };
    let Some(name) = lease.output.clone() else {
        return PrepareOutcome::Refused("no virtual output name for this session".to_owned());
    };
    if lease.privacy != Privacy::Private {
        return PrepareOutcome::Refused("this session did not ask for a private screen".to_owned());
    }

    // 1. Remember what we are about to hide.
    let saved = capture_saved_outputs(state);
    if saved.is_empty() {
        return PrepareOutcome::Refused(
            "there is no physical output to protect; run headless instead of a private session"
                .to_owned(),
        );
    }
    state.remote.set_saved_physical(saved);

    // 2. The virtual output must exist and have the requested mode before anything is hidden.
    if let Err(err) = ensure_virtual_output(state, &name, mode) {
        return PrepareOutcome::Refused(err);
    }

    // 3. Confirm it really exists with that mode; a submitted command is not a rendered output.
    if let Err(err) = verify_virtual_output(state, &name, mode) {
        // Nothing physical has been touched yet, so undo only our own output.
        remove_leased_output(state, &name);
        return PrepareOutcome::Refused(err);
    }

    // 4. Only now stop scanning out physical connectors.
    match hide_physical_outputs(state) {
        Ok(()) => {
            let generation = lease.generation;
            match state.remote.mark_active(generation) {
                Ok(()) => PrepareOutcome::Active { output: name },
                Err(err) => {
                    state.remote.shield(format!("phase update failed: {err}"));
                    PrepareOutcome::PartiallyShielded(err.to_string())
                }
            }
        }
        Err(err) => {
            state
                .remote
                .shield(format!("hiding physical outputs failed: {err}"));
            PrepareOutcome::PartiallyShielded(err)
        }
    }
}

fn ensure_virtual_output(state: &mut State, name: &str, mode: DisplayMode) -> Result<(), String> {
    // A name that already exists and is not ours must never be adopted.
    if state.niri.global_space.outputs().any(|o| o.name() == name) {
        let ours = state
            .remote
            .lease()
            .is_some_and(|lease| lease.output.as_deref() == Some(name));
        if !ours {
            return Err(format!(
                "virtual output '{name}' already exists and belongs to another session"
            ));
        }
        return apply_mode(state, name, mode);
    }

    let width = mode.width;
    let height = mode.height;
    let refresh = mode.refresh_rounded();
    state
        .backend
        .create_virtual_output(
            &mut state.niri,
            width,
            height,
            refresh,
            Some(name.to_owned()),
        )
        .map(|_| ())
        .map_err(|err| format!("creating virtual output '{name}' failed: {err}"))?;

    // apply_transient_output_config carries both the custom mode and the scale in one commit.
    apply_mode(state, name, mode)
}

fn apply_mode(state: &mut State, name: &str, mode: DisplayMode) -> Result<(), String> {
    state.apply_transient_output_config(
        name,
        niri_ipc::OutputAction::CustomMode {
            mode: niri_ipc::ConfiguredMode {
                width: mode.width,
                height: mode.height,
                refresh: Some(mode.refresh_hz),
            },
        },
    );

    if let Some(scale) = state.remote.lease().and_then(|lease| lease.scale) {
        state.apply_transient_output_config(
            name,
            niri_ipc::OutputAction::Scale {
                scale: niri_ipc::ScaleToSet::Specific(scale),
            },
        );
    }

    Ok(())
}

fn verify_virtual_output(state: &State, name: &str, mode: DisplayMode) -> Result<(), String> {
    let Some(output) = state
        .niri
        .global_space
        .outputs()
        .find(|output| output.name() == name)
    else {
        return Err(format!("virtual output '{name}' did not appear"));
    };

    let Some(current) = output.current_mode() else {
        return Err(format!("virtual output '{name}' has no current mode"));
    };

    if current.size.w != i32::from(mode.width) || current.size.h != i32::from(mode.height) {
        return Err(format!(
            "virtual output '{name}' is {}x{}, not {}x{}",
            current.size.w, current.size.h, mode.width, mode.height
        ));
    }

    let wanted_millihz = (mode.refresh_hz * 1000.0).round() as i32;
    if current.refresh != wanted_millihz {
        return Err(format!(
            "virtual output '{name}' runs at {} mHz, not {wanted_millihz}",
            current.refresh
        ));
    }

    if let Some(scale) = state.remote.lease().and_then(|lease| lease.scale) {
        let actual = output.current_scale().fractional_scale();
        if (actual - scale).abs() > 1e-6 {
            return Err(format!(
                "virtual output '{name}' is at {actual}x, not {scale}x"
            ));
        }
    }

    Ok(())
}

/// Stops every physical connector from scanning out.
///
/// This goes through the backend rather than the config so it works identically for TTY and
/// headless. The virtual output is excluded because it is not scanout.
fn hide_physical_outputs(state: &mut State) -> Result<(), String> {
    match &state.backend {
        Backend::Tty(_) => {
            // `set_monitors_active(false)` clears every DRM surface's framebuffer; isolated
            // outputs are included on purpose, since a private session hides all of them.
            state.backend.set_monitors_active(false, false);
            state.niri.monitors_active = false;
            Ok(())
        }
        Backend::Headless(_) => {
            // Nothing is scanned out; only the compositor's own power flag matters, so that
            // frame callbacks behave as if the screens were off.
            state.niri.monitors_active = false;
            Ok(())
        }
        Backend::Winit(_) => Err("the Winit backend cannot shield physical outputs".to_owned()),
    }
}

/// Re-enables only the physical outputs that were on when the session started.
///
/// An output the user had turned off stays off: coming back from a remote session must not switch
/// on a screen the user deliberately disabled, and it must not resurrect one that was unplugged.
fn enable_physical_outputs(state: &mut State) {
    let saved = state.remote.take_saved_physical();
    if saved.is_empty() {
        return;
    }

    state.backend.set_monitors_active(true, false);
    state.niri.monitors_active = true;
    state.niri.queue_redraw_all();

    for saved in saved {
        let Some(_output) = state
            .niri
            .global_space
            .outputs()
            .find(|output| output.name() == saved.name)
            .cloned()
        else {
            // Disconnected while the session ran; leave it alone.
            continue;
        };

        if saved.was_off {
            // The user had this one off before the session; keep it off.
            state.modify_output_config(&saved.name, |config| {
                config.off = true;
            });
            state.reload_output_config();
            continue;
        }

        state.modify_output_config(&saved.name, |config| {
            config.off = false;
            config.position = Some(niri_config::Position {
                x: saved.x,
                y: saved.y,
            });
        });
    }

    state.reload_output_config();

    if let Some(focused) = saved_focus(&state.remote) {
        if let Some(output) = state
            .niri
            .global_space
            .outputs()
            .find(|output| output.name() == focused)
            .cloned()
        {
            state.niri.layout.focus_output(&output);
        }
    }

    state.remote.note_restore_enabled();
}

fn saved_focus(remote: &RemoteManager) -> Option<String> {
    remote
        .saved_physical()
        .iter()
        .find(|saved| saved.focused)
        .map(|saved| saved.name.clone())
}

/// Asks the session lock to come up.
///
/// Returns immediately: the lock is confirmed asynchronously through `Niri::lock_epoch`, and the
/// caller must keep the shield up until then.
pub fn request_lock(state: &mut State, reason: &str) {
    let epoch = state.niri.lock_epoch;
    state.remote.begin_lock_attempt(reason, epoch);

    let program = lock_program();
    let spawner = &mut state.spawner;
    spawner.spawn_sh(program.clone(), None);
    debug!("requested session lock via {program:?}");
}

fn lock_program() -> String {
    // `dms` is the lock/session tool this machine uses; `loginctl` is the portable fallback when
    // dms is not installed.
    "if command -v dms >/dev/null 2>&1; then dms ipc call lock lock; else loginctl lock-session; fi"
        .to_owned()
}

/// Removes the leased virtual output, if it is still ours.
fn remove_leased_output(state: &mut State, name: &str) {
    let ours = state
        .remote
        .lease()
        .is_some_and(|lease| lease.output.as_deref() == Some(name));
    if !ours {
        return;
    }

    if let Err(err) = state.backend.remove_virtual_output(&mut state.niri, name) {
        warn!("could not remove leased virtual output '{name}': {err}");
    }
}

/// Drives one teardown step.
///
/// The caller invokes this once per main-loop iteration while a session is ending; it is a state
/// machine, not a blocking wait, so the compositor keeps drawing the lock screen.
pub fn poll_teardown(state: &mut State, now: Instant) -> TeardownStep {
    let Some(lease) = state.remote.lease().cloned() else {
        return TeardownStep::Nothing;
    };

    match state.remote.phase() {
        DisplayPhase::LockPending => {
            let epoch = state.niri.lock_epoch;
            if state.remote.lock_is_confirmed(epoch) {
                debug!("lock confirmed, restoring physical outputs");
                state.remote.mark_restoring(lease.generation).ok();
                TeardownStep::LockConfirmed
            } else if state.remote.lock_deadline_passed(now, LOCK_DEADLINE) {
                state
                    .remote
                    .shield("the session lock did not confirm in time");
                TeardownStep::Shielded
            } else {
                TeardownStep::Waiting
            }
        }
        DisplayPhase::Restoring => {
            enable_physical_outputs(state);
            remove_leased_output(state, lease.output.as_deref().unwrap_or_default());
            state.remote.finish(lease.generation).ok();
            TeardownStep::Restored
        }
        DisplayPhase::Shielded => TeardownStep::Shielded,
        _ => TeardownStep::Nothing,
    }
}

/// One iteration's result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeardownStep {
    Nothing,
    Waiting,
    LockConfirmed,
    Restored,
    Shielded,
}

/// Local recovery: drop the lease and bring the physical screens back.
///
/// This is reached only from `org.riri.Remote1.Recover`, which is restricted to the same UID on
/// the local machine. It never unlocks anything and never turns on an output the user had off.
pub fn recover(state: &mut State) -> Result<(), RemoteError> {
    let Some(lease) = state.remote.take_for_recovery() else {
        return Err(RemoteError::Unsupported(
            "no remote session needs recovery".to_owned(),
        ));
    };

    warn!(
        "local recovery requested; releasing {} lease",
        lease.owner.describe()
    );

    enable_physical_outputs(state);
    if let Some(name) = lease.output.as_deref() {
        if let Err(err) = state.backend.remove_virtual_output(&mut state.niri, name) {
            warn!("recovery could not remove '{name}': {err}");
        }
    }
    state.remote.finish(lease.generation).ok();
    Ok(())
}

/// Output geometry in logical coordinates, for mapping remote absolute input.
pub fn logical_region(state: &State, output_name: &str) -> Option<super::input::AbsoluteRegion> {
    let output = state
        .niri
        .global_space
        .outputs()
        .find(|output| output.name() == output_name)?;
    let geometry = state.niri.global_space.output_geometry(output)?;
    Some(super::input::AbsoluteRegion::new(
        geometry.loc.x as f64,
        geometry.loc.y as f64,
        geometry.size.w as f64,
        geometry.size.h as f64,
    ))
}

/// Logical bounding box of every output, for pure-input sessions with no private screen.
pub fn workspace_region(state: &State) -> super::input::AbsoluteRegion {
    let bounds = state.niri.global_space.outputs().fold(
        None,
        |acc: Option<smithay::utils::Rectangle<i32, smithay::utils::Logical>>, output| {
            state
                .niri
                .global_space
                .output_geometry(output)
                .map(|geo| acc.map(|acc| acc.merge(geo)).unwrap_or(geo))
        },
    );

    match bounds {
        Some(rect) => super::input::AbsoluteRegion::new(
            f64::from(rect.loc.x),
            f64::from(rect.loc.y),
            f64::from(rect.size.w),
            f64::from(rect.size.h),
        ),
        None => super::input::AbsoluteRegion::workspace(0.0, 0.0),
    }
}

/// Leased output as an `Output`, for screencast pairing.
pub fn leased_output(state: &State, name: &str) -> Option<Output> {
    state
        .niri
        .global_space
        .outputs()
        .find(|output| output.name() == name)
        .cloned()
}

/// Whether a physical output is currently shielded by a live private session.
///
/// A `Privacy::Shared` lease never disables the physical outputs (it only grants input), so it
/// does not count even though it is `Active`. While a private lease is in `Preparing`, `Active`,
/// `LockPending`, `Restoring` or `Shielded`, the physical screens are off and input must not wake
/// them: not the local desk and not the remote client.
pub fn is_shielded(state: &State) -> bool {
    let Some(lease) = state.remote.lease() else {
        return false;
    };
    lease.privacy == Privacy::Private
        && matches!(
            state.remote.phase(),
            DisplayPhase::Preparing
                | DisplayPhase::Active
                | DisplayPhase::LockPending
                | DisplayPhase::Restoring
                | DisplayPhase::Shielded
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadlines_are_short_enough_to_bound_a_stuck_session() {
        // Both are budgeted per session step; the plan caps them at five seconds.
        assert_eq!(STEP_DEADLINE, Duration::from_secs(5));
        assert_eq!(LOCK_DEADLINE, Duration::from_secs(5));
    }

    #[test]
    fn lock_program_prefers_dms_and_falls_back() {
        let program = lock_program();
        assert!(program.contains("dms ipc call lock lock"));
        assert!(program.contains("loginctl lock-session"));
        // Never an unlock, and never a way to force a screen on.
        assert!(!program.contains("unlock"));
    }
}
