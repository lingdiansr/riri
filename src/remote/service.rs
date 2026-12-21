//! The compositor half of a remote session: lease bookkeeping, display protection, input.
//!
//! Everything runs on the calloop main thread. Requests arrive from the D-Bus interface as
//! messages on a channel and are answered on a oneshot, so authorizing a session, hiding a screen
//! or handing out an EIS fd never blocks the bus thread and never races the renderer.
//!
//! One rule shapes the whole module: a lease is identified by `(owner, generation)`. Every entry
//! point checks it before touching anything, and every asynchronous completion carries it, so a
//! late `EndPortal` from a session that already ended cannot restore the display of the session
//! that replaced it.

use smithay::backend::input::KeyState;

use super::display::{resolve_mode, DisplayMode};
use super::display_guard::{self, PrepareOutcome, TeardownStep};
use super::eis::{self, EisEvent, EisRegistry, EisSource};
use super::input::{Micros, PressedInput};
use super::{
    watch, BeginRequest, CaptureRegion, DeviceMask, DisplayPhase, EndOutcome, Generation, Privacy,
    RemoteError, RemoteOwner,
};
use crate::dbus::riri_remote::{BeginReply, NotifyKind, PortalCall};
use crate::niri::State;

/// Live EIS connections, keyed by the lease generation that owns them.
pub struct Sessions {
    pub eis: EisRegistry,
}

impl Default for Sessions {
    fn default() -> Self {
        Self {
            eis: EisRegistry::new(),
        }
    }
}

impl Sessions {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Result of handling one portal call.
pub type CallResult = Result<(), String>;

/// Handles one message from the D-Bus interface.
pub fn on_portal_call(state: &mut State, call: PortalCall) {
    match call {
        PortalCall::BeginPortal(request) => on_begin_portal(state, request),
        PortalCall::OpenEis { session, reply } => on_open_eis(state, &session, reply),
        PortalCall::EndPortal { session } => on_end_portal(state, &session),
        PortalCall::SenderGone { sender } => on_sender_gone(state, &sender),
        PortalCall::Notify(event) => on_notify(state, &event.session, event.kind),
        PortalCall::BeginSunshine(request) => {
            let width = request.width;
            let height = request.height;
            let refresh = request.refresh_hz;
            let scale = request.scale;
            let owner = RemoteOwner::Sunshine {
                invocation: request.invocation,
            };

            let reply = request.reply.clone();
            let result = (|| -> Result<u64, RemoteError> {
                let mode = resolve_mode(width, height, refresh)?;
                let grant = state.remote.begin(BeginRequest {
                    owner,
                    privacy: Privacy::Private,
                    devices: DeviceMask(DeviceMask::KEYBOARD | DeviceMask::POINTER),
                    mode: Some(mode),
                    scale,
                })?;

                let Some(lease) = state.remote.lease().cloned() else {
                    return Err(RemoteError::NoLease);
                };
                match display_guard::prepare(state, &lease) {
                    PrepareOutcome::Active { output } => {
                        // From here the session's life is decided by its captures: Sunshine has no
                        // disconnect event, so the cast list is the only honest signal.
                        let pid = current_process_pid();
                        watch_sunshine(state, grant.generation, output, pid);
                        Ok(grant.generation.get())
                    }
                    PrepareOutcome::Refused(reason) => {
                        state.remote.finish(grant.generation).ok();
                        Err(RemoteError::Unsupported(reason))
                    }
                    PrepareOutcome::PartiallyShielded(reason) => {
                        display_guard::request_lock(state, "sunshine prepare failed");
                        Err(RemoteError::Unsupported(reason))
                    }
                }
            })();

            reply.send(result.map_err(|err| err.to_string()));
        }
        PortalCall::EndSunshine {
            invocation,
            generation,
        } => {
            let owner = RemoteOwner::Sunshine { invocation };
            on_end_owned(state, &owner, Generation::for_tests(generation));
        }
        PortalCall::Recover { reply } => {
            let result = display_guard::recover(state).map_err(|err| err.to_string());
            reply.send(result);
        }
    }
}

fn on_begin_portal(state: &mut State, request: crate::dbus::riri_remote::BeginPortal) {
    let reply = request.reply.clone();
    let owner = RemoteOwner::Portal {
        sender: request.sender.to_string(),
        session: request.session.clone(),
    };

    // Only one portal backend owns the well-known name at a time, so a lease held by a different
    // unique bus name belongs to a backend that has since been replaced or restarted without
    // ending its session. Release it instead of refusing every new remote session as busy.
    release_stale_portal_lease(state, &request.sender.to_string());

    let result = (|| -> Result<BeginReply, RemoteError> {
        let privacy = if request.private {
            Privacy::Private
        } else {
            Privacy::Shared
        };

        if privacy == Privacy::Private {
            if !request.targets.is_empty() {
                return Err(RemoteError::Unsupported(
                    "a private session cannot capture physical monitors".to_owned(),
                ));
            }
        } else {
            if request.targets.is_empty() {
                return Err(RemoteError::Unsupported(
                    "a shared session needs at least one monitor to capture".to_owned(),
                ));
            }
            let mut seen = std::collections::HashSet::new();
            for target in &request.targets {
                if target.is_empty() {
                    return Err(RemoteError::Unsupported(
                        "a shared session cannot target an unnamed output".to_owned(),
                    ));
                }
                if target.starts_with("window:") {
                    return Err(RemoteError::Unsupported(
                        "remote control cannot target a single window".to_owned(),
                    ));
                }
                if !seen.insert(target.as_str()) {
                    return Err(RemoteError::Unsupported(format!(
                        "duplicate capture target {target}"
                    )));
                }
            }
        }

        // Shared sessions validate every requested output and its geometry before taking a lease.
        let shared_regions = if privacy == Privacy::Shared {
            let mut regions = Vec::with_capacity(request.targets.len());
            for target in &request.targets {
                let output = state
                    .niri
                    .global_space
                    .outputs()
                    .find(|output| output.name() == target.as_str())
                    .ok_or_else(|| {
                        RemoteError::Unsupported(format!(
                            "requested output '{target}' does not exist"
                        ))
                    })?;
                let geometry =
                    state
                        .niri
                        .global_space
                        .output_geometry(output)
                        .ok_or_else(|| {
                            RemoteError::Unsupported(format!(
                                "requested output '{target}' has no logical geometry"
                            ))
                        })?;
                let scale = output.current_scale().fractional_scale();
                let Ok(width) = u32::try_from(geometry.size.w) else {
                    return Err(RemoteError::Unsupported(format!(
                        "output '{target}' has an invalid width"
                    )));
                };
                let Ok(height) = u32::try_from(geometry.size.h) else {
                    return Err(RemoteError::Unsupported(format!(
                        "output '{target}' has an invalid height"
                    )));
                };
                if width == 0 || height == 0 || !scale.is_finite() || scale <= 0.0 {
                    return Err(RemoteError::Unsupported(format!(
                        "output '{target}' has invalid geometry"
                    )));
                }
                // mapping ids are assigned after the lease generation is known.
                regions.push(CaptureRegion {
                    output: target.clone(),
                    mapping_id: String::new(),
                    position: (geometry.loc.x, geometry.loc.y),
                    size: (width, height),
                    scale,
                    ei_offset: (0, 0),
                });
            }
            Some(regions)
        } else {
            None
        };

        let mode = match privacy {
            Privacy::Private => Some(resolve_mode(
                request.width,
                request.height,
                request.refresh_hz,
            )?),
            Privacy::Shared => None,
        };

        let grant = state.remote.begin(BeginRequest {
            owner,
            privacy,
            devices: request.devices,
            mode,
            scale: request.scale,
        })?;

        let mut regions = shared_regions;
        let mut reply_entries = Vec::new();

        if privacy == Privacy::Private {
            let Some(lease) = state.remote.lease().cloned() else {
                return Err(RemoteError::NoLease);
            };
            match display_guard::prepare(state, &lease) {
                PrepareOutcome::Active { output } => {
                    let Some(mode) = lease.mode else {
                        return Err(RemoteError::NoLease);
                    };
                    let Some(region) = display_guard::logical_region(state, &output) else {
                        display_guard::request_lock(state, "private output geometry missing");
                        return Err(RemoteError::Unsupported(
                            "the leased virtual output has no logical geometry".to_owned(),
                        ));
                    };
                    let width = region.rect.size.w.max(0.0).round() as u32;
                    let height = region.rect.size.h.max(0.0).round() as u32;
                    if width == 0 || height == 0 {
                        display_guard::request_lock(state, "private output rectangle empty");
                        return Err(RemoteError::Unsupported(
                            "the leased virtual output has an empty logical rectangle".to_owned(),
                        ));
                    }
                    let scale = state
                        .remote
                        .lease()
                        .and_then(|lease| lease.scale)
                        .unwrap_or_else(|| {
                            state
                                .niri
                                .global_space
                                .outputs()
                                .find(|o| o.name() == output)
                                .map(|o| o.current_scale().fractional_scale())
                                .unwrap_or(1.0)
                        });
                    let capture = CaptureRegion {
                        output: output.clone(),
                        mapping_id: grant.mapping_id.clone(),
                        position: (region.rect.loc.x as i32, region.rect.loc.y as i32),
                        size: (width, height),
                        scale,
                        ei_offset: (0, 0),
                    };
                    reply_entries.push((
                        output,
                        grant.mapping_id.clone(),
                        capture.position.0,
                        capture.position.1,
                        capture.size.0,
                        capture.size.1,
                        capture.scale,
                    ));
                    regions = Some(vec![capture]);
                    let _ = mode;
                }
                PrepareOutcome::Refused(reason) => {
                    state.remote.finish(grant.generation).ok();
                    return Err(RemoteError::Unsupported(reason));
                }
                PrepareOutcome::PartiallyShielded(reason) => {
                    display_guard::request_lock(state, "portal prepare failed");
                    return Err(RemoteError::Unsupported(reason));
                }
            }
        } else {
            let Some(mut regions) = regions.take() else {
                return Err(RemoteError::NoLease);
            };
            for (index, region) in regions.iter_mut().enumerate() {
                region.mapping_id = if index == 0 {
                    grant.mapping_id.clone()
                } else {
                    format!("{}-{index}", grant.mapping_id)
                };
                reply_entries.push((
                    region.output.clone(),
                    region.mapping_id.clone(),
                    region.position.0,
                    region.position.1,
                    region.size.0,
                    region.size.1,
                    region.scale,
                ));
            }
            // Store the complete verified set before replying; any failure finishes the lease.
            state
                .remote
                .set_capture_regions(grant.generation, regions)
                .map_err(|err| {
                    state.remote.finish(grant.generation).ok();
                    err
                })?;
        }

        if privacy == Privacy::Private {
            let Some(regions) = regions else {
                return Err(RemoteError::NoLease);
            };
            state
                .remote
                .set_capture_regions(grant.generation, regions)
                .map_err(|err| {
                    // Physical outputs are already shielded: keep them hidden and lock.
                    display_guard::request_lock(state, "private region setup failed");
                    err
                })?;
        }

        Ok(reply_entries)
    })();

    reply.send(result.map_err(|err| err.to_string()));
}

fn on_open_eis(
    state: &mut State,
    session: &str,
    reply: crate::dbus::riri_remote::Reply<zbus::zvariant::OwnedFd>,
) {
    let result = (|| -> Result<zbus::zvariant::OwnedFd, String> {
        let lease = state
            .remote
            .lease()
            .cloned()
            .ok_or_else(|| "no remote lease is active".to_owned())?;

        if lease.owner.session_id() != Some(session) {
            return Err("this session does not own the remote lease".to_owned());
        }
        if state.remote.phase() != DisplayPhase::Active {
            return Err(format!(
                "session is {}, not active",
                state.remote.phase().as_str()
            ));
        }
        if !lease.devices.any() {
            return Err("this session was granted no input devices".to_owned());
        }
        if state.sessions.eis.contains(lease.generation) {
            return Err("this session already opened EIS".to_owned());
        }

        let (client_end, server_end) = eis::socketpair().map_err(|err| err.to_string())?;

        let generation = lease.generation;
        state
            .sessions
            .eis
            .insert(
                generation,
                EisSource::new(generation, lease.owner.clone(), lease.devices),
            )
            .map_err(|err| err.to_string())?;
        let shared = state
            .sessions
            .eis
            .get(generation)
            .ok_or_else(|| "EIS source registration vanished".to_owned())?;
        let regions = lease.regions.clone();

        if let Err(err) = eis::register(
            &state.niri.event_loop.clone(),
            server_end,
            shared,
            regions,
            move |event, state, _| deliver_eis_event(state, generation, event),
        ) {
            state.sessions.eis.remove(generation);
            return Err(err.to_string());
        }

        Ok(zbus::zvariant::OwnedFd::from(std::os::fd::OwnedFd::from(
            client_end,
        )))
    })();

    reply.send(result);
}

/// Ends a portal lease whose backend disconnected without calling `EndPortal`.
fn on_sender_gone(state: &mut State, sender: &str) {
    let Some(lease) = state.remote.lease().cloned() else {
        return;
    };
    match &lease.owner {
        RemoteOwner::Portal {
            sender: owner_sender,
            ..
        } if owner_sender == sender => {
            debug!(
                "portal sender {sender} disconnected; ending {}",
                lease.owner.describe()
            );
            on_end_owned(state, &lease.owner, lease.generation);
        }
        _ => (),
    }
}

/// Releases a lease left behind by a previous portal connection.
///
/// Only called when the owning portal connection is known to be gone: its unique bus name was
/// lost, or a different connection now owns the portal backend name. The old owner cannot call
/// `EndPortal` anymore, so the lease is torn down directly instead of waiting for a lock that the
/// dead session will never confirm.
pub fn release_stale_portal_lease(state: &mut State, current_sender: &str) {
    let Some(lease) = state.remote.lease().cloned() else {
        return;
    };
    if let RemoteOwner::Portal { sender, .. } = &lease.owner {
        if sender != current_sender {
            debug!(
                "releasing stale lease from portal sender {sender}; current sender is {current_sender}"
            );
            on_end_owned(state, &lease.owner, lease.generation);
        }
    }
}

fn on_end_portal(state: &mut State, session: &str) {
    let Some(lease) = state.remote.lease().cloned() else {
        return;
    };
    if lease.owner.session_id() != Some(session) {
        // Not our session; a stale handle from an old one must not end the current lease.
        debug!(
            "ignoring EndPortal for {session}: lease belongs to {}",
            lease.owner.describe()
        );
        return;
    }
    on_end_owned(state, &lease.owner, lease.generation);
}

fn on_end_owned(state: &mut State, owner: &RemoteOwner, generation: Generation) {
    match state.remote.begin_locking(owner, generation) {
        Ok(EndOutcome::NeedsLock) => {
            // Revoke input immediately, then ask for the lock. The display stays hidden until the
            // lock confirms.
            revoke_input(state, generation);
            display_guard::request_lock(state, "remote session ended");
        }
        Ok(EndOutcome::AlreadyEnded | EndOutcome::Stale | EndOutcome::Shielded) => (),
        Ok(EndOutcome::Finished) => {
            revoke_input(state, generation);
        }
        Err(err) => warn!("could not end remote lease: {err}"),
    }
}

/// Revokes one generation's input: closes the EIS connection and releases what it held.
pub fn revoke_input(state: &mut State, generation: Generation) {
    if let Some(source) = state.sessions.eis.remove(generation) {
        let releases = match source.lock() {
            Ok(mut source) => source.take_releases(),
            Err(err) => err.into_inner().take_releases(),
        };
        release_held(state, generation, releases);
    }
}

/// Advances the Sunshine cast watcher, if one is running.
fn poll_sunshine_watch(state: &mut State) {
    if state.remote.phase() != DisplayPhase::Active {
        return;
    }
    let Some(watcher) = state.remote.watch.as_ref() else {
        return;
    };

    let generation = watcher.generation();
    let pid = watcher.pid();
    let casts = live_casts(state);
    let alive = pid.is_none_or(process_alive);
    let now = std::time::Instant::now();

    let outcome = state
        .remote
        .watch
        .as_mut()
        .expect("checked above")
        .observe(&casts, alive, now);

    match outcome {
        watch::WatchOutcome::Streaming | watch::WatchOutcome::Idle => (),
        watch::WatchOutcome::Disconnected => {
            info!("sunshine session stopped streaming; ending it");
            state.remote.watch = None;
            let Some(lease) = state.remote.lease().cloned() else {
                return;
            };
            on_end_owned(state, &lease.owner, lease.generation);
        }
        watch::WatchOutcome::ProcessGone => {
            info!("sunshine process exited; ending its session");
            state.remote.watch = None;
            let Some(lease) = state.remote.lease().cloned() else {
                return;
            };
            on_end_owned(state, &lease.owner, lease.generation);
        }
        watch::WatchOutcome::NeverStarted => {
            warn!("sunshine never produced a stream; locking the session");
            state.remote.watch = None;
            // The displays are already hidden, so the safe action is to bring up the lock and
            // leave the shield in place until the user recovers locally.
            display_guard::request_lock(state, "sunshine never started streaming");
            state
                .remote
                .shield("sunshine session never started streaming");
            let _ = generation;
        }
    }
}

fn release_held(state: &mut State, generation: Generation, releases: Vec<PressedInput>) {
    if releases.is_empty() {
        return;
    }
    for input in releases {
        let event = match input {
            PressedInput::Key(code) => super::input::RemoteEvent::Key {
                code,
                pressed: false,
                time: Micros::now(),
            },
            PressedInput::Button(code) => super::input::RemoteEvent::Button {
                code,
                pressed: false,
                time: Micros::now(),
            },
        };
        deliver(state, generation, event);
    }
}

/// Delivers one normalized EIS event to the seat.
fn deliver_eis_event(state: &mut State, generation: Generation, event: EisEvent) {
    let event = match event {
        EisEvent::Connected { .. } | EisEvent::Frame => return,
        EisEvent::Disconnected => {
            revoke_input(state, generation);
            return;
        }
        EisEvent::Rejected(reason) => {
            warn!("remote input rejected: {reason}");
            revoke_input(state, generation);
            return;
        }
        EisEvent::Key {
            code,
            state: key_state,
            time_us,
        } => super::input::RemoteEvent::Key {
            code,
            pressed: key_state == KeyState::Pressed,
            time: Micros(time_us),
        },
        EisEvent::PointerMotion { dx, dy, time_us } => super::input::RemoteEvent::Motion {
            dx,
            dy,
            time: Micros(time_us),
        },
        EisEvent::PointerMotionAbsolute { x, y, time_us } => {
            // EI coordinates are logical pixels in the combined layout, whose origin is the
            // lease's minimum region origin. Find the unique authorized region containing them.
            let Some(lease) = state.remote.lease() else {
                return;
            };
            let Some((region_index, normalized)) = super::input::ei_region_at(&lease.regions, x, y)
            else {
                return;
            };
            super::input::RemoteEvent::MotionAbsolute {
                region_index,
                normalized,
                time: Micros(time_us),
            }
        }
        EisEvent::Button {
            code,
            state: button_state,
            time_us,
        } => super::input::RemoteEvent::Button {
            code,
            pressed: button_state == KeyState::Pressed,
            time: Micros(time_us),
        },
        EisEvent::ScrollDiscrete {
            dx_v120,
            dy_v120,
            time_us,
        } => super::input::RemoteEvent::AxisDiscrete {
            horizontal: dx_v120,
            vertical: dy_v120,
            time: Micros(time_us),
        },
        EisEvent::ScrollValue { dx, dy, time_us } => super::input::RemoteEvent::AxisValue {
            horizontal: dx,
            vertical: dy,
            time: Micros(time_us),
        },
    };

    deliver(state, generation, event);
}

/// One forwarded `Notify*` event from the portal.
fn on_notify(state: &mut State, session: &str, kind: NotifyKind) {
    let Some(lease) = state.remote.lease() else {
        return;
    };
    let generation = lease.generation;
    let Some(lease_session) = lease.owner.session_id() else {
        return;
    };
    if lease_session != session {
        debug!("ignoring Notify for {session}: lease belongs to {lease_session}");
        return;
    }
    if state.remote.phase() != DisplayPhase::Active {
        return;
    }
    // Once EIS is connected it owns input for this session; the older Notify path is closed so a
    // client cannot deliver the same press twice.
    if state.sessions.eis.contains(generation) {
        debug!("ignoring Notify: session {generation} uses EIS");
        return;
    }
    if lease.devices.0 & kind.device().0 == 0 {
        warn!("Notify {} without the matching device grant", kind.method());
        return;
    }

    let event = match kind {
        NotifyKind::KeyboardKeycode {
            keycode,
            state: pressed,
        } => super::input::RemoteEvent::Key {
            code: keycode as u32,
            pressed,
            time: Micros::now(),
        },
        NotifyKind::KeyboardKeysym {
            keysym,
            state: pressed,
        } => {
            // A keysym is resolved through the active XKB keymap before it becomes a keycode; one
            // the layout cannot type is dropped rather than guessed.
            match super::input::keysym_to_keycode(state, keysym, pressed) {
                Some((code, pressed)) => super::input::RemoteEvent::Key {
                    code,
                    pressed,
                    time: Micros::now(),
                },
                None => {
                    warn!("ignoring keysym the current layout cannot type");
                    return;
                }
            }
        }
        NotifyKind::PointerMotion { dx, dy } => super::input::RemoteEvent::Motion {
            dx,
            dy,
            time: Micros::now(),
        },
        NotifyKind::PointerMotionAbsolute { mapping_id, x, y } => {
            // Unknown mapping ids are dropped by the compositor rather than guessed.
            let Some((region_index, _)) = lease.region(&mapping_id) else {
                debug!("ignoring absolute pointer for unknown mapping {mapping_id}");
                return;
            };
            super::input::RemoteEvent::MotionAbsolute {
                region_index,
                normalized: (x, y),
                time: Micros::now(),
            }
        }
        NotifyKind::PointerButton {
            button,
            state: pressed,
        } => super::input::RemoteEvent::Button {
            code: button as u32,
            pressed,
            time: Micros::now(),
        },
        NotifyKind::PointerAxis { dx, dy } => super::input::RemoteEvent::AxisValue {
            horizontal: dx,
            vertical: dy,
            time: Micros::now(),
        },
        NotifyKind::PointerAxisDiscrete { axis, steps } => {
            let v120 = steps.saturating_mul(120);
            super::input::RemoteEvent::AxisDiscrete {
                horizontal: if axis == 0 { v120 } else { 0 },
                vertical: if axis == 1 { v120 } else { 0 },
                time: Micros::now(),
            }
        }
    };

    deliver(state, generation, event);
}

/// Delivers one event, after checking the generation is still the live lease.
fn deliver(state: &mut State, generation: Generation, event: super::input::RemoteEvent) {
    if !state.remote.is_current_generation(generation) {
        return;
    }
    if state.remote.phase() != DisplayPhase::Active {
        return;
    }
    // A locked session takes no remote input: unlocking is a local decision.
    if state.niri.is_locked() {
        return;
    }
    super::input::dispatch(state, generation, event);
}

/// Resizes the private screen of a live lease.
///
/// The mode and the scale are committed in one `reload_output_config()` pass, and the previous
/// values are kept if the new ones do not take effect: a rejected resize must leave the session
/// with a working screen, not a black one.
pub fn resize(state: &mut State, mode: DisplayMode, scale: Option<f64>) -> Result<(), RemoteError> {
    let Some(lease) = state.remote.lease().cloned() else {
        return Err(RemoteError::NoLease);
    };
    let (mode, scale) = state
        .remote
        .update_display(&lease.owner, lease.generation, mode, scale)?;

    let Some(name) = lease.output.as_deref() else {
        return Err(RemoteError::Unsupported(
            "this session has no private screen to resize".to_owned(),
        ));
    };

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
    state.apply_transient_output_config(
        name,
        niri_ipc::OutputAction::Scale {
            scale: niri_ipc::ScaleToSet::Specific(scale),
        },
    );

    // Confirm the change actually took effect before recording it.
    let applied = state
        .niri
        .global_space
        .outputs()
        .find(|output| output.name() == name)
        .and_then(|output| output.current_mode())
        .is_some_and(|current| {
            current.size.w == i32::from(mode.width) && current.size.h == i32::from(mode.height)
        });

    if !applied {
        return Err(RemoteError::Unsupported(format!(
            "the new mode for '{name}' did not take effect"
        )));
    }

    state
        .remote
        .commit_display(&lease.owner, lease.generation, mode, scale)
}

/// Live casts as `(stream_id, target output name, pid)`.
///
/// Only PipeWire and wlr-screencopy casts are listed: image-copy sessions are per-client and cannot
/// be attributed to a lease by output name, and they never carry Sunshine's capture.
fn live_casts(state: &State) -> Vec<watch::CastEntry> {
    let mut out = Vec::new();

    #[cfg(feature = "remote")]
    {
        for cast in &state.niri.casting.casts {
            if let crate::niri::CastTarget::Output { name, .. } = &cast.target {
                out.push((cast.stream_id.get(), name.clone(), None));
            }
        }
    }

    for queue in state.niri.screencopy_state.queues() {
        if let Some(info) = queue.cast() {
            let pid = queue
                .credentials()
                .and_then(|creds| u32::try_from(creds.pid).ok());
            out.push((info.stream_id.get(), info.output_name.clone(), pid));
        }
    }

    out
}

/// PID of the process that called us, when the compositor can see it.
///
/// The helper is a short-lived child of the Sunshine unit, so its own PID is useless for detecting
/// a disconnect; the watcher accepts `None` and matches on the output name instead.
fn current_process_pid() -> Option<u32> {
    None
}

/// Whether a process is still alive, for the "Sunshine died" check.
fn process_alive(pid: u32) -> bool {
    // Signal 0 performs the permission and existence checks without delivering anything.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

/// Starts watching a Sunshine session's captures.
pub fn watch_sunshine(state: &mut State, generation: Generation, output: String, pid: Option<u32>) {
    let Some(lease) = state.remote.lease().cloned() else {
        return;
    };
    state.remote.watch = Some(watch::CastWatcher::new(
        generation,
        lease.owner,
        output,
        pid,
        std::time::Instant::now(),
    ));
}

/// Drives teardown; call once per main-loop iteration.
pub fn poll(state: &mut State) {
    // Sunshine has no disconnect event, so its session is ended by watching the cast list.
    poll_sunshine_watch(state);

    if matches!(
        state.remote.phase(),
        DisplayPhase::LockPending | DisplayPhase::Restoring
    ) {
        let now = std::time::Instant::now();
        match display_guard::poll_teardown(state, now) {
            TeardownStep::Restored => {
                state.sessions.eis.clear();
                debug!("remote session restored the physical displays");
            }
            TeardownStep::Shielded => {
                warn!(
                    "remote session shielded: {}",
                    state.remote.shield_reason().unwrap_or("unknown reason")
                );
            }
            _ => (),
        }
    }
}
