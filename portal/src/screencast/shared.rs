//! The compositor side of a portal session: what the backend asks riri to do.
//!
//! Every call here is a request to the compositor over the private `org.riri.Remote1` interface.
//! The backend never captures, never creates outputs and never injects input itself; it asks, and
//! the compositor — which owns the outputs, the lock state and the seat — decides.
//!
//! Two failure modes are handled explicitly:
//!
//! * the compositor is gone (`zbus` error): the session fails, it never falls back to capturing
//!   something else;
//! * the compositor refuses (busy lease, shielded display, no grant): the refusal is returned to
//!   the frontend as `Response(2)`, and nothing is captured.

use std::collections::HashMap;
use std::sync::Arc;

use futures_util::StreamExt as _;
use zbus::zvariant::{ObjectPath, OwnedFd, OwnedValue};
use zbus::Connection;

use crate::screencast::request::Request;
use crate::session::{build_streams, PortalSession, PortalStream, SessionTable, SourceKind};

const REMOTE_DEST: &str = "org.riri.Remote1";
const REMOTE_PATH: &str = "/org/riri/Remote1";
const REMOTE_IFACE: &str = "org.riri.Remote1";

/// What ScreenCast needs from the rest of the portal.
#[derive(Clone)]
pub struct SharedScreenCast {
    pub table: SessionTable,
    pub conn: Connection,
}

impl SharedScreenCast {
        Self { table, conn }
    }

    /// Resolves the unique owner of the frontend that is calling us.
    ///
    /// A session is created once and its sender never changes, so recording it at creation means a
    /// later call from a different connection is refused even if it guesses the session path.
    pub async fn sender_of(&self, _handle: &str) -> String {
        self.frontend_owner().await.unwrap_or_default()
    }

    /// The current unique name of `org.freedesktop.portal.Desktop`.
    ///
    /// Only the frontend may drive sessions; the backend never accepts a session call from an
    /// arbitrary client that happens to know a path.
    pub async fn frontend_owner(&self) -> Option<String> {
        let proxy = zbus::fdo::DBusProxy::new(&self.conn).await.ok()?;
        let name = zbus::names::WellKnownName::try_from("org.freedesktop.portal.Desktop").ok()?;
        proxy
            .get_name_owner(name.into())
            .await
            .ok()
            .map(|owner| owner.to_string())
    }

    /// Whether the compositor can create a private screen for a session.
    ///
    /// This is what gates advertising the virtual source type: claiming a bit we cannot serve would
    /// leave clients asking for a source that never appears.
    pub fn can_create_virtual(&self) -> bool {
        // Headless and tty compositors both support virtual outputs; the marker is the private
        // channel being present, which is only true in an explicit riri session.
        std::env::var("RIRI_REMOTE").is_ok_and(|value| value == "1")
    }

    /// Sender recorded for a session, defaulting to the current frontend.
    pub async fn sender_for_session(&self, session: &str) -> String {
        if let Some(record) = self.table.get(session).await {
            if !record.sender.is_empty() {
                return record.sender;
            }
        }
        self.sender_of(session).await
    }

    /// Starts a remote session: authorize the exact frozen screen set, capture all approved
    /// outputs in one compositor session, and hand back one stream per screen.
    pub async fn start_remote(
        &self,
        session: &str,
        request_handle: &str,
        request_handle: ObjectPath<'_>,
        app_id: &str,
    ) -> Result<(crate::session::Outcome, HashMap<String, OwnedValue>), zbus::fdo::Error> {
        let request = Request::export(&self.conn, request_handle).await?;
        let starting_channel = self.table.get(session).await.map(|record| record.closed);
        let outcome = self.start_remote_inner(session, &request, app_id).await;
        if request.finish().await {
            // Close won the race. Only touch the record this Start was actually working on: a
            // session path can be closed and recreated while the old Start is unwinding.
            if let Some(closed) = starting_channel {
                let current = self
                    .table
                    .get(session)
                    .await
                    .filter(|record| record.closed.same_channel(&closed));
                if let Some(record) = current {
                    if record.state != crate::session::CaptureState::Created {
                        self.close_remote(session, false).await;
                    } else {
                        self.abort_remote_start(session, &closed).await;
                    }
                }
            }
            return Ok((crate::session::Outcome::Cancelled, HashMap::new()));
        }
        outcome
    }

    pub(crate) async fn start_remote_inner(
        &self,
        session: &str,
        request: &Request,
        app_id: &str,
    ) -> Result<(crate::session::Outcome, HashMap<String, OwnedValue>), zbus::fdo::Error> {
        let Some(record) = self.table.get(session).await else {
            return Err(zbus::fdo::Error::Failed("session not found".into()));
        };
        if record.kind != crate::session::SessionKind::Remote {
            return Err(zbus::fdo::Error::Failed(
                "session is not a remote session".into(),
            ));
        }
        if record.app_id != app_id {
            return Err(zbus::fdo::Error::AccessDenied(
                "app_id does not match".into(),
            ));
        }

        let source = record
            .source
            .clone()
            .ok_or_else(|| zbus::fdo::Error::Failed("no source selected".into()))?;
        let targets = record.sources.clone();
        if source.is_private() {
            if !targets.is_empty() {
                return Err(zbus::fdo::Error::Failed(
                    "a private session cannot combine physical monitors".into(),
                ));
            }
        } else if targets.is_empty() || targets.iter().any(|name| name.is_empty()) {
            return Err(zbus::fdo::Error::Failed(
                "a shared session needs at least one named monitor".into(),
            ));
        }
        if record.wants_input() && !crate::remote_desktop::remote_source_allowed(&source) {
            return Err(zbus::fdo::Error::Failed(
                "remote control requires a monitor or a private screen".into(),
            ));
        }

        // The one authorization point. Nothing is captured before the user sees the full scope.
        if !self.confirm(&record, &source).await {
            tracing::info!("remote session refused or cancelled by the user");
            return Ok((crate::session::Outcome::Cancelled, HashMap::new()));
        }

        let authorize = self.authorize(&record, session, &source, &targets);
        tokio::pin!(authorize);
        let cancelled = tokio::select! {
            biased;
            _ = request.cancelled() => Some(false),
            _ = wait_for_closed(&mut session_closed) => Some(false),
            result = &mut authorize => match result {
                Ok(resolved) => {
                    return self
                        .continue_remote_after_authorize(
                            request,
                            session,
                            &record,
                            &source,
                            &targets,
                            &mut session_closed,
                            resolved,
                            answer.remember
                                && !source.is_private()
                                && !record.multiple
                                && targets.len() == 1,
                        )
                        .await;
                }
                Err(Authorize::Refused(reason)) => {
                    self.fail_starting(session, &record.closed).await;
                    tracing::warn!("remote session refused: {reason}");
                    return Ok((crate::session::Outcome::Failed, HashMap::new()));
                }
            },
        };
        let _ = cancelled;
        // The select chose a cancellation branch; let BeginPortal finish and release any lease.
        let late = authorize.await;
        match late {
            Ok(_) => {
                self.end_if_needed(session, &record.closed).await;
            }
            Err(Authorize::Refused(reason)) => {
                // A failed BeginPortal reply must not leave a lease behind if the compositor
                // created one before refusing.
                self.end_if_needed(session, &record.closed).await;
                tracing::warn!("remote session authorization failed while cancelled: {reason}");
            }
        }
        self.fail_starting(session, &record.closed).await;
        return Ok((crate::session::Outcome::Cancelled, HashMap::new()));
    }

        // Capture the granted screen through the same path a plain ScreenCast uses, so the stream
        // really exists before we report success. A failure here is a failed Start, not a silent
        // "authorized but blank" session.
        let capture =
            crate::screencast::start_recording(&resolved.output, request_handle, record.devices)
                .await
                .map_err(|err| zbus::fdo::Error::Failed(format!("capture failed: {err}")))?;

        self.table
            .update(session, |session| {
                session.started = true;
                session.mapping_id = Some(resolved.mapping_id.clone());
                session.size = Some((u32::from(resolved.width), u32::from(resolved.height)));
                session.stream_name = Some(resolved.output.clone());
                session.node_id = Some(capture.node_id);
            })
            .await
            .is_ok();
        if !committed {
            // The session was closed; reject the new lease and stop the freshly started capture.
            self.end_if_needed(session, &record.closed).await;
            drop(closed);
            self.stop_niri_session(&niri_session).await;
            return Ok((crate::session::Outcome::Cancelled, HashMap::new()));
        }

        if remember {
            if let Err(err) = self.consent.remember(&record.app_id, record.devices) {
                tracing::warn!("could not remember remote consent: {err}");
            }
        }

        // Compositor-side Closed ends the whole group exactly once.
        let shared = self.clone();
        let session_id = session.to_owned();
        let mut signal = closed;
        tokio::spawn(async move {
            if signal.next().await.is_some() {
                shared.close_remote(&session_id, true).await;
            }
        });

        let mut results = HashMap::new();
        results.insert("devices".to_owned(), OwnedValue::from(record.devices));
        results.insert("clipboard_enabled".to_owned(), OwnedValue::from(false));
        if record.source.is_some() {
                    capture.size,
            results.insert("streams".to_owned(), build_streams(&streams));
        }
        Ok((crate::session::Outcome::Success, results))
    }

    async fn fail_starting(&self, session: &str, closed: &tokio::sync::watch::Sender<bool>) {
        let _ = self
            .table
            .try_update(session, |session| {
                if !session.closed.same_channel(closed) {
                    return Err(zbus::fdo::Error::Failed(
                        "session was replaced while starting".into(),
                    ));
                }
                if session.state == crate::session::CaptureState::Starting {
                    session.state = crate::session::CaptureState::Created;
                }
                Ok(())
            })
            .await;
    }

    async fn end_if_needed(&self, session: &str, closed: &tokio::sync::watch::Sender<bool>) {
        if self.table.mark_ended_for(session, closed).await {
            self.end_session(session).await;
        }
    }

    async fn abort_remote_start(&self, session: &str, closed: &tokio::sync::watch::Sender<bool>) {
        self.fail_starting(session, closed).await;
    }

    async fn stop_niri_session(&self, path: &str) {
        crate::screencast::stop_niri_session_pub(&self.conn, path).await;
    }

    /// Terminates a remote session exactly once regardless of which side closes first.
    ///
    /// `compositor_closed` skips a duplicate Stop when Mutter already closed the session. The
    /// shared table removal is what elects the single closer.
    pub async fn close_remote(&self, session: &str, compositor_closed: bool) {
        let Some((record, should_end)) = self.table.remove_for_close(session).await else {
            return;
        };
        record.closed.send_replace(true);

        if !compositor_closed {
            if let Some(path) = record.niri_session_path.as_deref() {
                self.stop_niri_session(path).await;
            }
        }
        if should_end {
            self.end_session(session).await;
        }
        #[cfg(feature = "picker")]
        crate::screencast::cancel_picker(session);
        // A compositor-initiated close notifies the frontend while the Session object is still
        // exported; emitting after removal would lose the signal path.
        if compositor_closed {
            if let Ok(emitter) = zbus::object_server::SignalEmitter::new(&self.conn, session) {
                if let Err(err) = crate::screencast::SessionObject::closed_emitter(&emitter).await {
                    tracing::warn!("failed to emit Session.Closed: {err}");
                }
            }
        }
        if let Err(err) = self
            .conn
            .object_server()
            .remove::<crate::screencast::SessionObject, _>(session)
            .await
        {
            tracing::debug!("failed to unregister remote session {session}: {err}");
        }
    }

    /// Shows the local confirmation and returns whether the user approved.
    ///
    /// A refusal is the default in every degraded case: picker disabled, dialog failed to start,
    /// compositor locked, frontend gone. There is no environment variable, no persisted answer and
    /// no restore token that can skip this dialog.
    async fn confirm(&self, record: &PortalSession, source: &SourceKind) -> bool {
        #[cfg(not(feature = "picker"))]
        {
            let _ = (session, record, source, outputs);
            tracing::warn!("remote control refused: built without the confirmation dialog");
            false
        }

        #[cfg(feature = "picker")]
        {
            if std::env::var("NIRI_SCREENSHARE_NO_PICKER").is_ok() {
                tracing::warn!("remote control refused: picker is disabled in this build");
                return false;
            }
            match self.frontend_owner().await {
                Some(owner) if !owner.is_empty() => (),
                _ => {
                    tracing::warn!("remote control refused: the frontend is gone");
                    return false;
                }
                return false;
            }

            let devices = match record.devices {
                3 => "keyboard and pointer",
                1 => "keyboard",
                2 => "pointer",
                _ => "no devices",
            };

            let (width, height) = match source {
                SourceKind::Virtual => record.requested_size.unwrap_or((1920, 1080)),
                _ => (0, 0),
            };

            let confirm = crate::screencast::pick::RemoteConfirm {
                app_id: record.app_id.clone(),
                target: if source.is_private() {
                    String::new()
                } else {
                    outputs.join(", ")
                },
                devices: devices.to_owned(),
                private_screen: source.is_private(),
                width: (width != 0).then_some(u16::try_from(width).unwrap_or(u16::MAX)),
                height: (height != 0).then_some(u16::try_from(height).unwrap_or(u16::MAX)),
                auto_scale: true,
            };

            // The dialog needs the GTK main loop, which this async runtime is using for nothing
            // else. Run it in a child process of the same binary, exactly like the source picker,
            // so a crash or a hang in GTK cannot take the portal down with it.
            tokio::task::spawn_blocking(move || {
                crate::screencast::pick::show_remote_confirm(confirm)
            })
            .await
            .unwrap_or(false)
        }
    }

    /// Exports a `Session` object for a session created through RemoteDesktop.
    ///
    /// ScreenCast exports its own session objects; a RemoteDesktop session has none unless we add
    /// one, and without it `Session.Close` would never reach the cleanup path.
    pub async fn register_session_object(&self, session: &str) -> zbus::fdo::Result<()> {
        self.conn
            .object_server()
            .at(
                session,
                crate::screencast::SessionObject::new(session.to_owned(), self.clone()),
            )
            .await
            .map_err(|err| zbus::fdo::Error::Failed(format!("register session: {err}")))?;
        Ok(())
    }

    /// Asks the compositor for a private screen and records what it granted.
    async fn authorize(
        &self,
        record: &PortalSession,
        session: &str,
        source: &SourceKind,
        targets: &[String],
    ) -> Result<Vec<ResolvedEntry>, Authorize> {
        let private = source.is_private();
        let self_closed = record.closed.clone();
        let (width, height) = if private {
            record.requested_size.unwrap_or((0, 0))
        } else {
            (0, 0)
        };

            // An empty monitor name means "whatever is focused", which the compositor resolves.
        let reply = self
            .call(
                "BeginPortal",
                &(
                    zbus::zvariant::ObjectPath::try_from(session)
                        .map_err(|err| Authorize::Refused(format!("bad session path: {err}")))?,
                    record.devices,
                    targets.to_vec(),
                    private,
                    u32::from(width),
                    u32::from(height),
                    0.0_f64,
                ),
            )
            .await
            .map_err(Authorize::Refused)?;
        // The compositor may have granted a lease as soon as BeginPortal returned; record that
        // so every failure path below (including a malformed reply) can release it exactly once.
        if let Err(err) = self
            .table
            .try_update(session, |record| {
                if !record.closed.same_channel(&self_closed) {
                    return Err(zbus::fdo::Error::Failed(
                        "session was replaced while starting".into(),
                    ));
                }
                if record.state != crate::session::CaptureState::Starting
                    || record.source.as_ref() != Some(source)
                {
                    return Err(zbus::fdo::Error::Failed(
                        "session changed while starting".into(),
                    ));
                }
                record.portal_lease = true;
                Ok(())
            })
            .await
        {
            // The session was removed/replaced while BeginPortal was in flight, so no closer will
            // send EndPortal for the old lease; release it here before reporting the failure.
            self.end_session(session).await;
            return Err(Authorize::Refused(format!("session disappeared: {err}")));
        }

        let resolved: Vec<ResolvedEntry> = match reply.body().deserialize() {
            Ok(resolved) => resolved,
            Err(err) => {
                self.end_if_needed(session, &self_closed).await;
                return Err(Authorize::Refused(format!("bad BeginPortal reply: {err}")));
            }
        };
        Ok(resolved)
    }

    /// Hands the session its EIS fd.
    pub async fn connect_eis(&self, session: &str) -> Result<OwnedFd, zbus::fdo::Error> {
        let path = zbus::zvariant::ObjectPath::try_from(session)
            .map_err(|err| zbus::fdo::Error::Failed(format!("bad session path: {err}")))?;

        let reply = self
            .conn
            .call_method(
                Some(REMOTE_DEST),
                REMOTE_PATH,
                Some(REMOTE_IFACE),
                "OpenEis",
                &(path,),
            )
            .await
            .map_err(|err| zbus::fdo::Error::Failed(format!("OpenEis failed: {err}")))?;

        reply
            .body()
            .deserialize::<OwnedFd>()
            .map_err(|err| zbus::fdo::Error::Failed(format!("bad OpenEis reply: {err}")))
    }

    /// Forwards one legacy `Notify*` event.
    pub async fn forward_notify(
        &self,
        session: &str,
        method: &str,
        fields: &[(&str, f64)],
        mapping_id: Option<&str>,
    ) -> zbus::fdo::Result<()> {
        let path = zbus::zvariant::ObjectPath::try_from(session)
            .map_err(|err| zbus::fdo::Error::Failed(format!("bad session path: {err}")))?;

        let mut map: HashMap<String, OwnedValue> = HashMap::new();
        for (key, value) in fields {
            // The private interface is typed; these four shapes cover every Notify argument.
            let value = if *key == "state" {
                OwnedValue::from(*value != 0.0)
            } else if matches!(*key, "keycode" | "keysym" | "button" | "steps" | "axis") {
                OwnedValue::from(*value as i32)
            } else {
                OwnedValue::from(*value)
            };
            map.insert((*key).to_owned(), value);
        }
        if let Some(mapping_id) = mapping_id {
            map.insert(
                "mapping_id".to_owned(),
                zbus::zvariant::Value::from(mapping_id)
                    .try_to_owned()
                    .unwrap(),
            );
        }

        self.call("Notify", &(path, method.to_owned(), map))
            .await
            .map_err(|err| zbus::fdo::Error::Failed(format!("Notify failed: {err}")))?;
        Ok(())
    }

    /// Ends a session's lease. Idempotent on the compositor side.
    pub async fn end_session(&self, session: &str) {
        let Ok(path) = zbus::zvariant::ObjectPath::try_from(session) else {
            return;
        };
        if let Err(err) = self.call("EndPortal", &(path,)).await {
            tracing::debug!("EndPortal for {session} failed: {err}");
        }
    }

    async fn call<B>(&self, method: &str, body: &B) -> Result<zbus::Message, String>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        self.conn
            .call_method(
                Some(REMOTE_DEST),
                REMOTE_PATH,
                Some(REMOTE_IFACE),
                method,
                body,
            )
            .await
            .map_err(|err| err.to_string())
    }
}

async fn wait_for_closed(receiver: &mut tokio::sync::watch::Receiver<bool>) {
    let _ = receiver.wait_for(|closed| *closed).await;
}

fn request_is_cancelled(request: &Request) -> bool {
    request.is_cancelled()
}

/// One `BeginPortal` reply entry: output, mapping_id, x, y, width, height, scale.
pub type ResolvedEntry = (String, String, i32, i32, u32, u32, f64);

enum Authorize {
    Refused(String),
}


}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_encode_each_entry_geometry_and_mapping() {
        let owned = build_streams(&[
            PortalStream {
                node_id: 7,
                source_type: 1,
                position: Some((-1920, 0)),
                size: Some((1920, 1080)),
                mapping_id: None,
            },
            PortalStream {
                node_id: 8,
                source_type: 1,
                position: Some((0, 120)),
                size: Some((2048, 1152)),
                mapping_id: Some("riri-2".into()),
            },
        ]);
        let decoded: Vec<(u32, HashMap<String, OwnedValue>)> =
            owned.try_into().expect("streams must decode as a(ua{sv})");
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].0, 7);
        assert_eq!(decoded[1].0, 8);

        let source_type = |props: &HashMap<String, OwnedValue>| -> u32 {
            props["source_type"]
                .try_clone()
                .unwrap()
                .try_into()
                .unwrap()
        };
        let pair = |props: &HashMap<String, OwnedValue>, key: &str| -> (i32, i32) {
            props[key].try_clone().unwrap().try_into().unwrap()
        };
        assert_eq!(source_type(&decoded[0].1), 1);
        assert_eq!(pair(&decoded[0].1, "position"), (-1920, 0));
        assert_eq!(pair(&decoded[0].1, "size"), (1920, 1080));
        assert_eq!(decoded[0].1.len(), 3);
        assert!(!decoded[0].1.contains_key("mapping_id"));

        assert_eq!(pair(&decoded[1].1, "position"), (0, 120));
        assert_eq!(pair(&decoded[1].1, "size"), (2048, 1152));
        assert_eq!(decoded[1].1.len(), 4);
        let mapping: String = decoded[1].1["mapping_id"]
            .try_clone()
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(mapping, "riri-2");
    }

    #[test]
    fn source_types_are_reported_per_source() {
        assert_eq!(SourceKind::Monitor("DP-1".into()).source_type(), 1);
        assert_eq!(SourceKind::Virtual.source_type(), 4);
    }
}
