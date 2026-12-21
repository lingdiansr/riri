//! EIS (Emulated Input Server) side of a remote session.
//!
//! The compositor creates a socketpair and gives exactly one end to the authorized requester; the
//! portal relays that fd unchanged. Everything on this end is host-side bookkeeping: a `reis`
//! request source registered in the calloop loop, one seat with only the capabilities the session
//! was granted, and a teardown path that releases the source's own held keys without touching the
//! keyboard the person at the machine is using.
//!
//! Two rules keep this from becoming a privilege escalation:
//!
//! * the server only ever advertises the devices the lease granted (a pointer-only session cannot
//!   bind a keyboard);
//! * a request from a device that is not in the granted set is rejected, not translated.

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::sync::Arc;

use calloop::LoopHandle;
use reis::calloop::EisRequestSource;
use reis::eis;
use reis::event::DeviceCapability;
use reis::request::EisRequest;
use smithay::backend::input::KeyState;

use super::input::{check_button_code, check_key_code, HeldInput, PressedInput};
use super::{CaptureRegion, DeviceMask, Generation, RemoteOwner};

/// What the EIS server produced for one connection.
#[derive(Debug, Clone, PartialEq)]
pub enum EisEvent {
    /// The handshake finished; the client may use these capabilities.
    Connected {
        capabilities: reis::enumflags2::BitFlags<DeviceCapability>,
    },
    /// A key press/release, by Linux keycode.
    Key {
        code: u32,
        state: KeyState,
        time_us: u64,
    },
    /// Relative pointer motion.
    PointerMotion { dx: f64, dy: f64, time_us: u64 },
    /// Absolute pointer motion in the region the session was given, normalized to [0, 1].
    PointerMotionAbsolute { x: f64, y: f64, time_us: u64 },
    /// A pointer button by Linux button code.
    Button {
        code: u32,
        state: KeyState,
        time_us: u64,
    },
    /// Discrete scroll: v120 units, 120 per notch.
    ScrollDiscrete {
        dx_v120: i32,
        dy_v120: i32,
        time_us: u64,
    },
    /// Continuous scroll.
    ScrollValue { dx: f64, dy: f64, time_us: u64 },
    /// End of a client-side batch; the compositor should flush what it buffered.
    Frame,
    /// The client disconnected or was disconnected.
    Disconnected,
    /// The client asked for something the lease does not allow.
    Rejected(String),
}

/// One EIS connection belonging to a lease.
pub struct EisSource {
    generation: Generation,
    owner: RemoteOwner,
    devices: DeviceMask,
    held: HeldInput,
    /// Set once the session may no longer deliver input (lock, revoke, end).
    revoked: bool,
}

impl EisSource {
    pub fn new(generation: Generation, owner: RemoteOwner, devices: DeviceMask) -> Self {
        Self {
            generation,
            owner,
            devices,
            held: HeldInput::new(),
            revoked: false,
        }
    }

    pub fn generation(&self) -> Generation {
        self.generation
    }

    pub fn owner(&self) -> &RemoteOwner {
        &self.owner
    }

    pub fn held(&self) -> &HeldInput {
        &self.held
    }

    /// Marks the session as no longer allowed to deliver input.
    pub fn revoke(&mut self) {
        self.revoked = true;
    }

    pub fn is_revoked(&self) -> bool {
        self.revoked
    }

    /// Everything that must be released when the connection goes away.
    pub fn take_releases(&mut self) -> Vec<PressedInput> {
        self.revoked = true;
        self.held.drain_releases()
    }

    /// Whether this source may deliver input for the given device class right now.
    pub fn allows(&self, device: DeviceMask) -> Result<(), String> {
        if self.revoked {
            return Err("input is revoked for this session".to_owned());
        }
        if self.devices.0 & device.0 == 0 {
            return Err(format!(
                "session was granted devices {:#x}, not {:#x}",
                self.devices.0, device.0
            ));
        }
        Ok(())
    }
}

/// Creates a socketpair, one end for the client and one for the compositor.
///
/// The client end is handed to the portal as a D-Bus fd; nothing else is shared, and closing
/// either end tears the pair down.
pub fn socketpair() -> std::io::Result<(UnixStream, UnixStream)> {
    let (client, server) = UnixStream::pair()?;
    client.set_nonblocking(true)?;
    server.set_nonblocking(true)?;
    Ok((client, server))
}

/// Registers the compositor end of a connection in the calloop loop.
///
/// The source is non-blocking: it is removed from the loop on any error, on disconnect, and on
/// revocation, so a wedged client cannot keep the compositor spinning on a dead socket.
pub fn register<F>(
    event_loop: &LoopHandle<'static, crate::niri::State>,
    stream: UnixStream,
    source: Arc<std::sync::Mutex<EisSource>>,
    regions: Arc<[CaptureRegion]>,
    mut on_event: F,
) -> Result<(), String>
where
    F: FnMut(EisEvent, &mut crate::niri::State, &Arc<std::sync::Mutex<EisSource>>) + 'static,
{
    let context = eis::Context::new(stream).map_err(|err| format!("EIS context: {err}"))?;
    let eis_source = EisRequestSource::new(context, 1);

    {
        // Fail early when the session is already revoked; the loop must not advertise devices for
        // a session that can no longer deliver input.
        let already_revoked = match source.lock() {
            Ok(source) => source.is_revoked(),
            Err(poisoned) => poisoned.into_inner().is_revoked(),
        };
        if already_revoked {
            return Err("session input is already revoked".to_owned());
        }
    }

    let mut seats: HashMap<String, reis::request::Seat> = HashMap::new();

    event_loop
        .insert_source(
            eis_source,
            move |event, connection, state: &mut crate::niri::State| {
                use calloop::PostAction;

                // Every read is done through the shared handle so the compositor's own revocation
                // (lock, end of session) is visible here immediately.
                let devices = match source.lock() {
                    Ok(source) => source.devices,
                    Err(poisoned) => poisoned.into_inner().devices,
                };

                let event = match event {
                    Ok(event) => event,
                    Err(err) => {
                        on_event(
                            EisEvent::Rejected(format!("EIS protocol error: {err}")),
                            state,
                            &source,
                        );
                        return Ok(PostAction::Remove);
                    }
                };

                match event {
                    reis::calloop::EisRequestSourceEvent::Connected => {
                        // The EIS implementation announces the seat and its capabilities after
                        // the handshake; the client only binds after it receives ei_seat.done.
                        // Announce it here so the client's Bind/RequestDevice can arrive.
                        let granted = granted_capabilities(devices);
                        let seat_name = seat_name_for(devices);
                        let seat = connection.add_seat(Some(&seat_name), granted);
                        seats.insert(seat_name, seat);
                        if let Err(err) = connection.flush() {
                            on_event(
                                EisEvent::Rejected(format!("flush failed: {err}")),
                                state,
                                &source,
                            );
                            return Ok(PostAction::Remove);
                        }
                        on_event(
                            EisEvent::Connected {
                                capabilities: granted,
                            },
                            state,
                            &source,
                        );
                    }
                    reis::calloop::EisRequestSourceEvent::Request(request) => match request {
                        EisRequest::Bind(_bind) => {
                            // The seat was already announced on Connected and reis has validated
                            // the bound masks against its advertised capabilities; devices are
                            // created only when the client asks for them via RequestDevice.
                        }
                        EisRequest::RequestDevice(request) => {
                            let requested = request.capabilities;
                            let granted = granted_capabilities(devices);
                            if !requested.iter().all(|cap| granted.contains(cap)) {
                                on_event(
                                    EisEvent::Rejected(
                                        "device request exceeds the granted devices".to_owned(),
                                    ),
                                    state,
                                    &source,
                                );
                                request.seat.remove();
                                return Ok(PostAction::Continue);
                            }
                            // reis creates the device; the client then emits frames.
                            let device_type = eis::device::DeviceType::Virtual;
                            let pointer_absolute =
                                requested.contains(DeviceCapability::PointerAbsolute);
                            request
                                .seat
                                .add_device(None, device_type, requested, |device| {
                                    if !pointer_absolute {
                                        return;
                                    }
                                    // Region mapping events require ei_device v3; on older
                                    // devices emit only regions and valid opcodes.
                                    let supports_mapping = device.device().version() >= 3;
                                    advertise_regions(&regions, supports_mapping, |event| {
                                        match event {
                                            RegionAdvertisement::MappingId(mapping_id) => {
                                                device.device().region_mapping_id(&mapping_id);
                                            }
                                            RegionAdvertisement::Region {
                                                offset,
                                                size,
                                                scale,
                                            } => {
                                                device.device().region(
                                                    offset.0, offset.1, size.0, size.1, scale,
                                                );
                                            }
                                        }
                                    });
                                });
                            if let Err(err) = connection.flush() {
                                on_event(
                                    EisEvent::Rejected(format!("flush failed: {err}")),
                                    state,
                                    &source,
                                );
                                return Ok(PostAction::Remove);
                            }
                        }
                        EisRequest::Ready(ready) => {
                            // The sender context only emits input after the server resumes;
                            // reis announces the device as paused and waits for this signal.
                            ready.device.resumed();
                            if let Err(err) = connection.flush() {
                                on_event(
                                    EisEvent::Rejected(format!("flush failed: {err}")),
                                    state,
                                    &source,
                                );
                                return Ok(PostAction::Remove);
                            }
                        }
                        request => {
                            let translated = {
                                let mut guard = match source.lock() {
                                    Ok(guard) => guard,
                                    Err(poisoned) => poisoned.into_inner(),
                                };
                                translate(request, &mut guard)
                            };
                            match translated {
                                Ok(Some(event)) => {
                                    on_event(event, state, &source);
                                }
                                Ok(None) => (),
                                Err(reason) => {
                                    on_event(EisEvent::Rejected(reason), state, &source);
                                }
                            }
                        }
                    },
                }

                let revoked = match source.lock() {
                    Ok(source) => source.is_revoked(),
                    Err(poisoned) => poisoned.into_inner().is_revoked(),
                };
                if revoked {
                    on_event(EisEvent::Disconnected, state, &source);
                    return Ok(PostAction::Remove);
                }

                Ok(PostAction::Continue)
            },
        )
        .map_err(|err| format!("registering EIS source: {err}"))?;

    Ok(())
}

/// One region advertisement sent when a pointer-absolute device is created.
#[derive(Debug, Clone, PartialEq)]
enum RegionAdvertisement {
    MappingId(String),
    Region {
        offset: (u32, u32),
        size: (u32, u32),
        scale: f32,
    },
}

/// Emits each authorized region in order, preceded by its mapping id when the device speaks
/// `ei_device` v3+. Older devices only understand the `region` event.
fn advertise_regions(
    regions: &[CaptureRegion],
    supports_mapping: bool,
    mut emit: impl FnMut(RegionAdvertisement),
) {
    for region in regions {
        if supports_mapping {
            emit(RegionAdvertisement::MappingId(region.mapping_id.clone()));
        }
        emit(RegionAdvertisement::Region {
            offset: region.ei_offset,
            size: region.size,
            scale: region.scale as f32,
        });
    }
}

/// Capabilities to advertise for a granted device mask.
fn granted_capabilities(devices: DeviceMask) -> reis::enumflags2::BitFlags<DeviceCapability> {
    use reis::enumflags2::BitFlags;
    use reis::event::DeviceCapability as Cap;

    let mut caps = BitFlags::empty();
    if devices.pointer() {
        caps |= Cap::Pointer | Cap::PointerAbsolute | Cap::Button | Cap::Scroll;
    }
    if devices.keyboard() {
        caps |= Cap::Keyboard;
    }
    caps
}

/// Seat name for a granted device mask.
fn seat_name_for(devices: DeviceMask) -> String {
    match (devices.keyboard(), devices.pointer()) {
        (true, true) => "riri-remote-seat".to_owned(),
        (true, false) => "riri-remote-keyboard".to_owned(),
        (false, true) => "riri-remote-pointer".to_owned(),
        (false, false) => "riri-remote-empty".to_owned(),
    }
}

/// Turns one high-level EIS request into a compositor event.
///
/// Returns `Ok(None)` for requests that carry no input (frame markers are handled by the caller).
fn translate(request: EisRequest, source: &mut EisSource) -> Result<Option<EisEvent>, String> {
    use reis::eis::button::ButtonState as EisButton;
    use reis::eis::keyboard::KeyState as EisKey;

    let event = match request {
        EisRequest::KeyboardKey(key) => {
            source.allows(DeviceMask(DeviceMask::KEYBOARD))?;
            let code = check_key_code(key.key).map_err(|err| err.to_string())?;
            let state = match key.state {
                EisKey::Released => {
                    source.held.release(PressedInput::Key(code));
                    KeyState::Released
                }
                EisKey::Press => {
                    source.held.press(PressedInput::Key(code));
                    KeyState::Pressed
                }
            };
            EisEvent::Key {
                code,
                state,
                time_us: key.time,
            }
        }
        EisRequest::PointerMotion(motion) => {
            source.allows(DeviceMask(DeviceMask::POINTER))?;
            ensure_finite(motion.dx)?;
            ensure_finite(motion.dy)?;
            EisEvent::PointerMotion {
                dx: f64::from(motion.dx),
                dy: f64::from(motion.dy),
                time_us: motion.time,
            }
        }
        EisRequest::PointerMotionAbsolute(motion) => {
            source.allows(DeviceMask(DeviceMask::POINTER))?;
            ensure_finite(motion.dx_absolute)?;
            ensure_finite(motion.dy_absolute)?;
            EisEvent::PointerMotionAbsolute {
                x: f64::from(motion.dx_absolute),
                y: f64::from(motion.dy_absolute),
                time_us: motion.time,
            }
        }
        EisRequest::Button(button) => {
            source.allows(DeviceMask(DeviceMask::POINTER))?;
            let code = check_button_code(button.button).map_err(|err| err.to_string())?;
            let state = match button.state {
                EisButton::Released => {
                    source.held.release(PressedInput::Button(code));
                    KeyState::Released
                }
                EisButton::Press => {
                    source.held.press(PressedInput::Button(code));
                    KeyState::Pressed
                }
            };
            EisEvent::Button {
                code,
                state,
                time_us: button.time,
            }
        }
        EisRequest::ScrollDiscrete(scroll) => {
            source.allows(DeviceMask(DeviceMask::POINTER))?;
            EisEvent::ScrollDiscrete {
                dx_v120: scroll.discrete_dx,
                dy_v120: scroll.discrete_dy,
                time_us: scroll.time,
            }
        }
        EisRequest::ScrollDelta(scroll) => {
            source.allows(DeviceMask(DeviceMask::POINTER))?;
            ensure_finite(scroll.dx)?;
            ensure_finite(scroll.dy)?;
            EisEvent::ScrollValue {
                dx: f64::from(scroll.dx),
                dy: f64::from(scroll.dy),
                time_us: scroll.time,
            }
        }
        EisRequest::Frame(_) => EisEvent::Frame,
        // A stopped or cancelled scroll gesture ends the batch the client was building; the
        // compositor flushes then, so a client that releases mid-gesture does not leave motion
        // stranded in a buffer.
        EisRequest::ScrollStop(_) | EisRequest::ScrollCancel(_) => EisEvent::Frame,
        EisRequest::Disconnect => {
            source.revoke();
            EisEvent::Disconnected
        }
        // Touch, text and any device-steering request is outside what riri grants, so it is
        // refused instead of being silently translated.
        EisRequest::TouchDown(_)
        | EisRequest::TouchMotion(_)
        | EisRequest::TouchUp(_)
        | EisRequest::TouchCancel(_)
        | EisRequest::TextKeysym(_)
        | EisRequest::TextUtf8(_) => {
            return Err("touch and text input are not granted to remote sessions".to_owned())
        }
        EisRequest::DeviceStartEmulating(_)
        | EisRequest::DeviceStopEmulating(_)
        | EisRequest::DeviceClosed(_)
        | EisRequest::Ready(_)
        | EisRequest::Bind(_)
        | EisRequest::RequestDevice(_) => return Ok(None),
    };

    Ok(Some(event))
}

fn ensure_finite(value: f32) -> Result<(), String> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(format!("non-finite input value {value}"))
    }
}

/// Shared table of live EIS connections, one per lease at most.
#[derive(Default)]
pub struct EisRegistry {
    sources: HashMap<Generation, Arc<std::sync::Mutex<EisSource>>>,
}

impl EisRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers the one connection a session may have.
    pub fn insert(&mut self, generation: Generation, source: EisSource) -> Result<(), String> {
        if self.sources.contains_key(&generation) {
            return Err(format!(
                "session {generation} already has an EIS connection"
            ));
        }
        self.sources
            .insert(generation, Arc::new(std::sync::Mutex::new(source)));
        Ok(())
    }

    pub fn get(&self, generation: Generation) -> Option<Arc<std::sync::Mutex<EisSource>>> {
        self.sources.get(&generation).cloned()
    }

    pub fn remove(&mut self, generation: Generation) -> Option<Arc<std::sync::Mutex<EisSource>>> {
        self.sources.remove(&generation)
    }

    pub fn contains(&self, generation: Generation) -> bool {
        self.sources.contains_key(&generation)
    }

    pub fn clear(&mut self) {
        self.sources.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(devices: DeviceMask) -> EisSource {
        EisSource::new(
            Generation::for_tests(1),
            RemoteOwner::Portal {
                sender: ":1.5".to_owned(),
                session: "/org/freedesktop/portal/desktop/session/1_5/a".to_owned(),
            },
            devices,
        )
    }

    #[test]
    fn granted_capabilities_follow_the_device_mask() {
        let keyboard_only = granted_capabilities(DeviceMask(DeviceMask::KEYBOARD));
        assert!(keyboard_only.contains(DeviceCapability::Keyboard));
        assert!(!keyboard_only.contains(DeviceCapability::Pointer));

        let pointer_only = granted_capabilities(DeviceMask(DeviceMask::POINTER));
        assert!(!pointer_only.contains(DeviceCapability::Keyboard));
        assert!(pointer_only.contains(DeviceCapability::Pointer));
        assert!(pointer_only.contains(DeviceCapability::PointerAbsolute));
        assert!(pointer_only.contains(DeviceCapability::Button));
        assert!(pointer_only.contains(DeviceCapability::Scroll));

        let both = granted_capabilities(DeviceMask(DeviceMask::KEYBOARD | DeviceMask::POINTER));
        assert!(both.contains(DeviceCapability::Keyboard));
        assert!(both.contains(DeviceCapability::Pointer));
    }

    #[test]
    fn a_pointer_only_session_cannot_deliver_keys() {
        let source = source(DeviceMask(DeviceMask::POINTER));
        assert!(source.allows(DeviceMask(DeviceMask::POINTER)).is_ok());
        let err = source.allows(DeviceMask(DeviceMask::KEYBOARD)).unwrap_err();
        assert!(err.contains("was granted"), "{err}");
    }

    #[test]
    fn a_keyboard_only_session_cannot_move_the_pointer() {
        let source = source(DeviceMask(DeviceMask::KEYBOARD));
        assert!(source.allows(DeviceMask(DeviceMask::KEYBOARD)).is_ok());
        assert!(source.allows(DeviceMask(DeviceMask::POINTER)).is_err());
    }

    #[test]
    fn revocation_blocks_every_device() {
        let mut source = source(DeviceMask(DeviceMask::KEYBOARD | DeviceMask::POINTER));
        source.revoke();
        assert!(source.is_revoked());
        assert!(source.allows(DeviceMask(DeviceMask::POINTER)).is_err());
        assert!(source.allows(DeviceMask(DeviceMask::KEYBOARD)).is_err());
    }

    #[test]
    fn take_releases_drains_and_revokes() {
        let mut source = source(DeviceMask(DeviceMask::KEYBOARD | DeviceMask::POINTER));
        source.held.press(PressedInput::Key(30));
        source.held.press(PressedInput::Button(272));

        let releases = source.take_releases();
        assert_eq!(
            releases,
            vec![PressedInput::Key(30), PressedInput::Button(272)]
        );
        assert!(source.is_revoked());
        assert!(source.take_releases().is_empty());
    }

    #[test]
    fn registry_allows_only_one_connection_per_session() {
        let mut registry = EisRegistry::new();
        let generation = Generation::for_tests(1);
        registry
            .insert(generation, source(DeviceMask(DeviceMask::POINTER)))
            .unwrap();
        assert!(registry.contains(generation));

        let err = registry
            .insert(generation, source(DeviceMask(DeviceMask::POINTER)))
            .unwrap_err();
        assert!(err.contains("already has an EIS connection"), "{err}");

        let removed = registry.remove(generation).unwrap();
        assert!(removed.lock().unwrap().is_revoked() == false);
        assert!(registry.remove(generation).is_none());
    }

    #[test]
    fn registry_separates_generations() {
        let mut registry = EisRegistry::new();
        registry
            .insert(
                Generation::for_tests(1),
                source(DeviceMask(DeviceMask::POINTER)),
            )
            .unwrap();
        registry
            .insert(
                Generation::for_tests(2),
                source(DeviceMask(DeviceMask::KEYBOARD)),
            )
            .unwrap();
        assert!(registry.contains(Generation::for_tests(1)));
        assert!(registry.contains(Generation::for_tests(2)));
        registry.remove(Generation::for_tests(1));
        assert!(!registry.contains(Generation::for_tests(1)));
        assert!(registry.contains(Generation::for_tests(2)));
    }

    #[test]
    fn regions_emit_mapping_id_and_layout_offsets_per_device_version() {
        let regions = vec![
            CaptureRegion {
                output: "A".into(),
                mapping_id: "riri-1".into(),
                position: (-1920, 0),
                size: (1920, 1080),
                scale: 1.0,
                ei_offset: (0, 0),
            },
            CaptureRegion {
                output: "B".into(),
                mapping_id: "riri-1-1".into(),
                position: (0, 120),
                size: (2048, 1152),
                scale: 1.25,
                ei_offset: (1920, 120),
            },
        ];

        let mut v3 = Vec::new();
        advertise_regions(&regions, true, |event| v3.push(event));
        assert_eq!(
            v3,
            vec![
                RegionAdvertisement::MappingId("riri-1".into()),
                RegionAdvertisement::Region {
                    offset: (0, 0),
                    size: (1920, 1080),
                    scale: 1.0,
                },
                RegionAdvertisement::MappingId("riri-1-1".into()),
                RegionAdvertisement::Region {
                    offset: (1920, 120),
                    size: (2048, 1152),
                    scale: 1.25,
                },
            ]
        );

        let mut v2 = Vec::new();
        advertise_regions(&regions, false, |event| v2.push(event));
        assert_eq!(v2.len(), 2);
        assert!(v2
            .iter()
            .all(|event| matches!(event, RegionAdvertisement::Region { .. })));
        assert_eq!(
            v2[1],
            RegionAdvertisement::Region {
                offset: (1920, 120),
                size: (2048, 1152),
                scale: 1.25,
            }
        );
    }

    #[test]
    fn non_finite_values_are_rejected() {
        assert!(ensure_finite(1.0).is_ok());
        assert!(ensure_finite(f32::NAN).is_err());
        assert!(ensure_finite(f32::INFINITY).is_err());
        assert!(ensure_finite(f32::NEG_INFINITY).is_err());
    }
}
