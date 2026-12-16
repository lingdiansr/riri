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

use zbus::zvariant::{OwnedFd, OwnedValue, Value};
use zbus::Connection;

use crate::session::{PortalSession, SessionTable, SourceKind};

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
    pub fn new(table: SessionTable, conn: Connection) -> Self {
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

    /// Starts a remote session: authorize, build the private screen if asked, and capture.
    ///
    /// Returns `Response` code plus the `Start` results.
    pub async fn start_remote(
        &self,
        session: &str,
        request_handle: &str,
    ) -> Result<(crate::session::Outcome, HashMap<String, OwnedValue>), zbus::fdo::Error> {
        let Some(record) = self.table.get(session).await else {
            return Err(zbus::fdo::Error::Failed("session not found".into()));
        };

        if record.started {
            return Err(zbus::fdo::Error::Failed("session already started".into()));
        }

        let source = record
            .source
            .clone()
            .ok_or_else(|| zbus::fdo::Error::Failed("no source selected".into()))?;

        // A remote session may not quietly turn a window share into desktop-wide input.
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

        let resolved = match self.authorize(&record, session, &source).await {
            Ok(resolved) => resolved,
            Err(Authorize::Refused(reason)) => {
                tracing::warn!("remote session refused: {reason}");
                return Ok((crate::session::Outcome::Failed, HashMap::new()));
            }
        };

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
            .await;

        let mut results = HashMap::new();
        results.insert("devices".to_owned(), OwnedValue::from(record.devices));
        results.insert("clipboard_enabled".to_owned(), OwnedValue::from(false));

        // A stream is only advertised when the session also asked to select sources.
        if record.source.is_some() {
            results.insert(
                "streams".to_owned(),
                build_streams(
                    capture.node_id,
                    &resolved.mapping_id,
                    source.source_type(),
                    capture.size,
                ),
            );
        }

        Ok((crate::session::Outcome::Success, results))
    }

    /// Shows the local confirmation and returns whether the user approved.
    ///
    /// A refusal is the default in every degraded case: picker disabled, dialog failed to start,
    /// compositor locked, frontend gone. There is no environment variable, no persisted answer and
    /// no restore token that can skip this dialog.
    async fn confirm(&self, record: &PortalSession, source: &SourceKind) -> bool {
        #[cfg(not(feature = "picker"))]
        {
            // Without the picker there is no way to ask, so there is no way to approve.
            let _ = (record, source);
            tracing::warn!("remote control refused: built without the confirmation dialog");
            false
        }

        #[cfg(feature = "picker")]
        {
            if std::env::var("NIRI_SCREENSHARE_NO_PICKER").is_ok() {
                tracing::warn!("remote control refused: picker is disabled in this build");
                return false;
            }

            // A locked compositor or a vanished frontend cannot host a meaningful confirmation.
            if let Some(owner) = self.frontend_owner().await {
                if owner.is_empty() {
                    return false;
                }
            } else {
                tracing::warn!("remote control refused: the frontend is gone");
                return false;
            }

            let devices = match record.devices {
                3 => "keyboard and pointer",
                1 => "keyboard",
                2 => "pointer",
                _ => "no devices",
            };

            let (width, height) = match source {
                SourceKind::Virtual => record.size.unwrap_or((1920, 1080)),
                _ => (0, 0),
            };

            let confirm = crate::screencast::pick::RemoteConfirm {
                app_id: record.app_id.clone(),
                target: match source {
                    SourceKind::Monitor(name) => name.clone(),
                    SourceKind::Virtual => String::new(),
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
    ) -> Result<Resolved, Authorize> {
        let private = source.is_private();
        let (width, height) = if private {
            // The client's requested frame, when it named one; otherwise the compositor picks.
            record.size.unwrap_or((0, 0))
        } else {
            (0, 0)
        };

        let target = match source {
            // An empty monitor name means "whatever is focused", which the compositor resolves.
            SourceKind::Monitor(name) => name.clone(),
            SourceKind::Virtual => String::new(),
        };

        let reply = self
            .call(
                "BeginPortal",
                &(
                    zbus::zvariant::ObjectPath::try_from(session)
                        .map_err(|err| Authorize::Refused(format!("bad session path: {err}")))?,
                    record.devices,
                    target,
                    private,
                    u32::from(width),
                    u32::from(height),
                    0.0_f64,
                ),
            )
            .await
            .map_err(Authorize::Refused)?;

        let (output, mapping_id, width, height, _scale, _refresh): (
            String,
            String,
            u32,
            u32,
            f64,
            f64,
        ) = reply
            .body()
            .deserialize()
            .map_err(|err| Authorize::Refused(format!("bad BeginPortal reply: {err}")))?;

        Ok(Resolved {
            output,
            mapping_id,
            width: u16::try_from(width).unwrap_or(u16::MAX),
            height: u16::try_from(height).unwrap_or(u16::MAX),
        })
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

/// A live stream handed back to the session.
pub struct Capture {
    pub node_id: u32,
    pub size: Option<(u32, u32)>,
}

struct Resolved {
    output: String,
    mapping_id: String,
    width: u16,
    height: u16,
}

enum Authorize {
    Refused(String),
}

/// Builds the `streams` array for a `Start` reply.
///
/// `mapping_id` is the ScreenCast v5 field that ties this stream to the EIS region; the portal and
/// the compositor both use the same value so input cannot be aimed at a different surface.
fn build_streams(
    node_id: u32,
    mapping_id: &str,
    source_type: u32,
    size: Option<(u32, u32)>,
) -> OwnedValue {
    use zbus::zvariant::{Array, Signature};

    let mut properties: HashMap<String, Value<'static>> = HashMap::new();
    properties.insert("source_type".to_owned(), Value::from(source_type));
    properties.insert("mapping_id".to_owned(), Value::from(mapping_id.to_owned()));
    // The stream is identified by the output it captures, so a client cannot assume index 0.
    properties.insert("position".to_owned(), Value::from((0i32, 0i32)));

    if let Some((width, height)) = size {
        properties.insert(
            "size".to_owned(),
            Value::from((
                i32::try_from(width).unwrap_or(0),
                i32::try_from(height).unwrap_or(0),
            )),
        );
    }

    let stream: Value<'static> = (node_id, properties).into();
    let mut streams = Array::new(&Signature::from_bytes(b"(ua{sv})").unwrap());
    streams.append(stream).unwrap();

    tracing::debug!("advertising node {node_id} with mapping {mapping_id}");
    Value::Array(streams).try_to_owned().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_carry_the_mapping_id_and_source_type() {
        use zbus::zvariant::OwnedValue;

        let owned: OwnedValue = build_streams(7, "riri-2", 4, Some((2560, 1440)));
        let value: &Value<'_> = &owned;
        let Value::Array(array) = value else {
            panic!("streams must be an array");
        };
        assert_eq!(array.len(), 1);

        let Value::Structure(entry) = &array[0] else {
            panic!("each stream is a (ua{{sv}}) entry");
        };
        let fields = entry.fields();
        assert_eq!(u32::try_from(fields[0].clone()).unwrap(), 7);

        let Value::Dict(dict) = &fields[1] else {
            panic!("stream properties are a dict");
        };
        // Every property must be present; the frontend reads mapping_id from here.
        let keys: Vec<String> = dict
            .iter()
            .map(|(key, _)| String::try_from(key.clone()).unwrap())
            .collect();
        assert!(keys.contains(&"mapping_id".to_owned()));
        assert!(keys.contains(&"source_type".to_owned()));
        assert_eq!(keys.len(), 4);
    }

    #[test]
    fn source_types_are_reported_per_source() {
        assert_eq!(SourceKind::Monitor("DP-1".into()).source_type(), 1);
        assert_eq!(SourceKind::Virtual.source_type(), 4);
    }
}
