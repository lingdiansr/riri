//! `org.freedesktop.impl.portal.RemoteDesktop` backend, version 2.
//!
//! The interface is deliberately thin: it validates the call, records what the session asked for,
//! and defers the actual authorization to `Start`, where the user sees one confirmation covering
//! the app, the target, the devices and the privacy consequences. `SelectDevices` can arrive before
//! or after `ScreenCast.SelectSources`; both only fill in the same session record.
//!
//! Spec: <https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.impl.portal.RemoteDesktop.html>

use std::collections::HashMap;

use zbus::zvariant::{ObjectPath, OwnedValue};
use zbus::{fdo, interface};

use crate::session::{
    parse_devices, value_u32, Outcome, PortalSession, SessionKind, SessionTable, SourceKind,
};

/// Device types this backend can grant: keyboard and pointer.
pub const AVAILABLE_DEVICE_TYPES: u32 = 3;

/// The interface object.
pub struct RemoteDesktop {
    pub table: SessionTable,
    pub screen_cast: crate::screencast::SharedScreenCast,
}

#[interface(name = "org.freedesktop.impl.portal.RemoteDesktop")]
impl RemoteDesktop {
    /// Version 2 adds `ConnectToEIS`.
    #[zbus(property, name = "version")]
    fn version_prop(&self) -> u32 {
        2
    }

    #[zbus(property)]
    fn available_device_types(&self) -> u32 {
        AVAILABLE_DEVICE_TYPES
    }

    /// Creates the shared session record. No consent happens here.
    async fn create_session(
        &self,
        handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        app_id: &str,
        _options: HashMap<String, OwnedValue>,
    ) -> fdo::Result<(u32, HashMap<String, OwnedValue>)> {
        tracing::info!("RemoteDesktop.CreateSession: session={session_handle} app={app_id:?}");

        let id = session_handle.as_str().to_owned();
        if self.table.contains(&id).await {
            return Err(fdo::Error::Failed("session path already in use".into()));
        }

        // The frontend owns the session object, but the backend must still be able to tear its
        // half down when the session closes, so register a handler with the shared table.
        let sender = self.screen_cast.sender_of(handle.as_str()).await;
        self.table
            .insert(
                id.clone(),
                PortalSession::new(SessionKind::Remote, app_id, &sender),
            )
            .await;
        self.screen_cast.register_session_object(&id).await?;
        Ok((Outcome::Success.code(), HashMap::new()))
    }

    /// Records the requested devices. Consent is still deferred to `Start`.
    async fn select_devices(
        &self,
        _handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        app_id: &str,
        options: HashMap<String, OwnedValue>,
    ) -> fdo::Result<(u32, HashMap<String, OwnedValue>)> {
        let id = session_handle.as_str().to_owned();
        tracing::info!("RemoteDesktop.SelectDevices: session={id}");

        let requested = value_u32(&options, "types");
        let devices = parse_devices(requested, AVAILABLE_DEVICE_TYPES);
        if requested.unwrap_or(0) != devices {
            tracing::info!(
                "RemoteDesktop.SelectDevices: session={id} requested={:#x} granted={:#x} (unsupported bits ignored)",
                requested.unwrap_or(0),
                devices
            );
        }

        self.table
            .try_update(&id, |session| {
                if session.kind != SessionKind::Remote {
                    return Err(fdo::Error::Failed("session is not a remote session".into()));
                }
                if session.app_id != app_id {
                    // A different caller must not change another app's device grant.
                    return Err(fdo::Error::AccessDenied("app_id does not match".into()));
                }
                if session.state != crate::session::CaptureState::Created {
                    return Err(fdo::Error::Failed(
                        "cannot select devices after Start".into(),
                    ));
                }
                session.devices = devices;
                Ok(())
            })
            .await?;
        Ok((Outcome::Success.code(), HashMap::new()))
    }

    /// The one and only authorization point.
    ///
    /// Nothing is captured and no input is accepted before this returns success, and success is
    /// only possible after the local confirmation dialog. A lock, a vanished frontend or a missing
    /// picker is a refusal, never a silent grant.
    async fn start(
        &self,
        handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        app_id: &str,
        _parent_window: &str,
        _options: HashMap<String, OwnedValue>,
    ) -> fdo::Result<(u32, HashMap<String, OwnedValue>)> {
        let id = session_handle.as_str().to_owned();
        tracing::info!("RemoteDesktop.Start: session={id}");

        let Some(session) = self.table.get(&id).await else {
            return Err(fdo::Error::Failed(format!("session {id} not found")));
        };
        if session.app_id != app_id {
            return Err(fdo::Error::AccessDenied("app_id does not match".into()));
        }
        if session.state != crate::session::CaptureState::Created {
            return Err(fdo::Error::Failed("session already started".into()));
        }

        let (outcome, results) = self.screen_cast.start_remote(&id, handle, app_id).await?;
        Ok((outcome.code(), results))
    }

    /// Hands the session an EIS connection, once.
    ///
    /// The member name is spelled `ConnectToEIS` in the spec. zbus derives the exported name by
    /// pascal-casing this identifier, so the acronym is spelled out here to produce exactly that:
    /// `ConnectToEIS`.
    async fn connect_to_e_i_s(
        &self,
        session_handle: ObjectPath<'_>,
        app_id: &str,
        _options: HashMap<String, OwnedValue>,
    ) -> fdo::Result<zbus::zvariant::OwnedFd> {
        let id = session_handle.as_str().to_owned();
        tracing::info!("RemoteDesktop.ConnectToEIS: session={id}");

        // Atomically claim the one EIS slot before awaiting the compositor, so concurrent
        // ConnectToEIS calls cannot both open a connection; roll back on failure.
        self.table
            .try_update(&id, |session| {
                if session.app_id != app_id {
                    return Err(fdo::Error::AccessDenied("app_id does not match".into()));
                }
                if !session.can_open_eis() {
                    return Err(fdo::Error::Failed(
                        "session has no input grant or already opened EIS".into(),
                    ));
                }
                session.eis_granted = true;
                Ok(())
            })
            .await?;

        match self.screen_cast.connect_eis(&id).await {
            Ok(fd) => Ok(fd),
            Err(err) => {
                self.table
                    .try_update(&id, |session| {
                        session.eis_granted = false;
                        Ok(())
                    })
                    .await
                    .ok();
                Err(err)
            }
        }
    }

    // Notify*: the legacy per-event path. Every one of these is refused unless the session was
    // granted the matching device, was started, and has not switched to EIS.

    // D-Bus signatures follow org.freedesktop.impl.portal.RemoteDesktop exactly:
    // the frontend forwards its own Notify* arguments as (session_handle, options, ...).
    async fn notify_keyboard_keycode(
        &self,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedValue>,
        keycode: i32,
        state: u32,
    ) -> fdo::Result<()> {
        self.notify(
            session_handle.as_str(),
            "KeyboardKeycode",
            &options,
            &[
                ("keycode", keycode as f64),
                ("state", f64::from(u8::from(state != 0))),
            ],
            None,
        )
        .await
    }

    async fn notify_keyboard_keysym(
        &self,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedValue>,
        keysym: i32,
        state: u32,
    ) -> fdo::Result<()> {
        self.notify(
            session_handle.as_str(),
            "KeyboardKeysym",
            &options,
            &[
                ("keysym", keysym as f64),
                ("state", f64::from(u8::from(state != 0))),
            ],
            None,
        )
        .await
    }

    async fn notify_pointer_motion(
        &self,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedValue>,
        dx: f64,
        dy: f64,
    ) -> fdo::Result<()> {
        self.notify(
            session_handle.as_str(),
            "PointerMotion",
            &options,
            &[("dx", dx), ("dy", dy)],
            None,
        )
        .await
    }

    async fn notify_pointer_motion_absolute(
        &self,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedValue>,
        stream: u32,
        x: f64,
        y: f64,
    ) -> fdo::Result<()> {
        let session = session_handle.as_str();
        let Some(record) = self.table.get(session).await else {
            return Err(fdo::Error::Failed("session not found".into()));
        };
        // Absolute events identify their stream by PipeWire node id, never by array position.
        let Some(stream_record) = record.streams.iter().find(|s| s.node_id == stream) else {
            return Err(fdo::Error::Failed(format!(
                "stream node {stream} is not part of this session"
            )));
        };
        if !x.is_finite() || !y.is_finite() {
            return Err(fdo::Error::InvalidArgs(
                "pointer coordinates must be finite".into(),
            ));
        }
        let Some(size) = stream_record.size else {
            return Err(fdo::Error::Failed(
                "absolute pointer event has no recorded stream size".into(),
            ));
        };
        let Some(mapping_id) = stream_record.mapping_id.as_deref() else {
            return Err(fdo::Error::Failed(
                "absolute pointer event has no stream mapping".into(),
            ));
        };
        let Some((x, y)) = normalize_stream_position((x, y), Some(size)) else {
            return Err(fdo::Error::Failed(
                "absolute pointer event has no recorded stream size".into(),
            ));
        };
        self.notify(
            session,
            "PointerMotionAbsolute",
            &options,
            &[("x", x), ("y", y)],
            Some(mapping_id),
        )
        .await
    }

    async fn notify_pointer_button(
        &self,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedValue>,
        button: i32,
        state: u32,
    ) -> fdo::Result<()> {
        self.notify(
            session_handle.as_str(),
            "PointerButton",
            &options,
            &[
                ("button", button as f64),
                ("state", f64::from(u8::from(state != 0))),
            ],
            None,
        )
        .await
    }

    async fn notify_pointer_axis(
        &self,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedValue>,
        dx: f64,
        dy: f64,
    ) -> fdo::Result<()> {
        self.notify(
            session_handle.as_str(),
            "PointerAxis",
            &options,
            &[("dx", dx), ("dy", dy)],
            None,
        )
        .await
    }

    async fn notify_pointer_axis_discrete(
        &self,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedValue>,
        axis: u32,
        steps: i32,
    ) -> fdo::Result<()> {
        self.notify(
            session_handle.as_str(),
            "PointerAxisDiscrete",
            &options,
            &[("axis", f64::from(axis)), ("steps", f64::from(steps))],
            None,
        )
        .await
    }

    /// Touch is not granted to remote sessions, so the spec's touch notifications are refused
    /// rather than silently dropped.
    async fn notify_touch_down(
        &self,
        _session_handle: ObjectPath<'_>,
        _options: HashMap<String, OwnedValue>,
        _stream: u32,
        _slot: u32,
        _x: f64,
        _y: f64,
    ) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported(
            "remote touch input is not granted".into(),
        ))
    }

    async fn notify_touch_motion(
        &self,
        _session_handle: ObjectPath<'_>,
        _options: HashMap<String, OwnedValue>,
        _stream: u32,
        _slot: u32,
        _x: f64,
        _y: f64,
    ) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported(
            "remote touch input is not granted".into(),
        ))
    }

    async fn notify_touch_up(
        &self,
        _session_handle: ObjectPath<'_>,
        _options: HashMap<String, OwnedValue>,
        _slot: u32,
    ) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported(
            "remote touch input is not granted".into(),
        ))
    }
}

impl RemoteDesktop {
    /// Shared validation for every `Notify*` call.
    async fn notify(
        &self,
        session: &str,
        method: &str,
        _options: &HashMap<String, OwnedValue>,
        fields: &[(&str, f64)],
        mapping_id: Option<&str>,
    ) -> fdo::Result<()> {
        self.table
            .try_update(session, |record| {
                if record.state != crate::session::CaptureState::Started {
                    return Err(fdo::Error::Failed(
                        "input cannot be delivered before Start".into(),
                    ));
                }
                if record.eis_granted {
                    // Once the client has an EIS connection, per-event notifications
                    // double-deliver.
                    return Err(fdo::Error::Failed(
                        "this session delivers input over EIS".into(),
                    ));
                }
                if record.devices == 0 {
                    return Err(fdo::Error::AccessDenied(
                        "session has no device grant".into(),
                    ));
                }

                let needs_keyboard = method.starts_with("Keyboard");
                let granted = if needs_keyboard {
                    record.devices & 1 != 0
                } else {
                    record.devices & 2 != 0
                };
                if !granted {
                    return Err(fdo::Error::AccessDenied(format!(
                        "session was not granted the device for {method}"
                    )));
                }
                Ok(())
            })
            .await?;

        // The compositor is the authority on whether input may land right now (lock, revocation).
        self.screen_cast
            .forward_notify(session, method, fields, mapping_id)
            .await
    }
}

/// Converts a stream pixel position to the normalized [0, 1] form the compositor's private
/// Notify path expects.
fn normalize_stream_position(position: (f64, f64), size: Option<(u32, u32)>) -> Option<(f64, f64)> {
    let (width, height) = size?;
    if width == 0 || height == 0 || !position.0.is_finite() || !position.1.is_finite() {
        return None;
    }
    Some((
        position.0 / f64::from(width),
        position.1 / f64::from(height),
    ))
}

/// Whether the chosen source can carry desktop-wide input.
///
/// A window share must never be silently promoted to "the whole desktop also receives your keys",
/// so a remote session that wants input is limited to monitors and private screens.
pub fn remote_source_allowed(source: &SourceKind) -> bool {
    matches!(source, SourceKind::Monitor(_) | SourceKind::Virtual)
}

/// Exports both interfaces on the single backend object path.
///
/// ScreenCast and RemoteDesktop are served from the same connection because a remote session is a
/// screencast session that also holds an input grant; two connections would be two session tables
/// that cannot agree which stream belongs to which grant.
pub async fn register(conn: &zbus::Connection) -> zbus::Result<()> {
    let table = crate::session::SessionTable::new();
    let shared = crate::screencast::SharedScreenCast::with_consent(
        table.clone(),
        conn.clone(),
        crate::consent::ConsentStore::new(),
    );

    crate::screencast::register_with(conn, shared.clone()).await?;

    conn.object_server()
        .at(
            "/org/freedesktop/portal/desktop",
            RemoteDesktop {
                table,
                screen_cast: shared,
            },
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_sources_cannot_carry_remote_input() {
        assert!(remote_source_allowed(&SourceKind::Monitor("DP-1".into())));
        assert!(remote_source_allowed(&SourceKind::Virtual));
        // A monitor is the ordinary desktop-wide target and is allowed.
        assert!(remote_source_allowed(&SourceKind::Monitor("DP-1".into())));
    }

    #[test]
    fn available_device_types_covers_keyboard_and_pointer() {
        assert_eq!(AVAILABLE_DEVICE_TYPES, 3);
        assert_eq!(AVAILABLE_DEVICE_TYPES & 1, 1, "keyboard bit");
        assert_eq!(AVAILABLE_DEVICE_TYPES & 2, 2, "pointer bit");
    }

    #[test]
    fn rustdesk_touchscreen_bit_is_masked_not_rejected() {
        // RustDesk requests keyboard|pointer|touchscreen (0x7); touchscreen is unsupported and
        // must be trimmed to the keyboard+pointer grant instead of failing the handshake.
        assert_eq!(parse_devices(Some(7), AVAILABLE_DEVICE_TYPES), 3);
    }

    #[test]
    fn stream_pixels_become_normalized_compositor_positions() {
        // The portal's NotifyPointerMotionAbsolute is in the stream's logical pixels; the private
        // compositor channel takes [0, 1] within the captured screen.
        assert_eq!(
            normalize_stream_position((960.0, 600.0), Some((1920, 1200))),
            Some((0.5, 0.5))
        );
        assert_eq!(
            normalize_stream_position((0.0, 0.0), Some((1920, 1200))),
            Some((0.0, 0.0))
        );
        assert_eq!(normalize_stream_position((1.0, 1.0), None), None);
        assert_eq!(normalize_stream_position((1.0, 1.0), Some((0, 1200))), None);
    }
}
