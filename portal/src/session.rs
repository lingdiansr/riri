//! Portal session bookkeeping shared by ScreenCast and RemoteDesktop.
//!
//! Both interfaces are served from one backend process on purpose: a RemoteDesktop session *is* a
//! ScreenCast session that additionally asked for devices. Splitting them across two processes
//! would mean two session tables that cannot agree on which stream belongs to which input grant, so
//! a client could end up with a stream it never got input for, or input aimed at a session that no
//! longer exists.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::Mutex;
use zbus::zvariant::{Array, OwnedValue, Signature, Value};

/// What a session was created for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKind {
    /// ScreenCast only: a stream, no input.
    Cast,
    /// RemoteDesktop: devices, and optionally a stream.
    Remote,
}

/// Where a session's capture is coming from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceKind {
    /// A physical (or already existing) output, by name.
    Monitor(String),
    /// A screen the compositor creates for this session.
    Virtual,
}

impl SourceKind {
    /// The portal `source_type` reported back to the frontend.
    ///
    /// 1 = monitor, 2 = window, 4 = virtual. The virtual bit is only claimed when the compositor
    /// actually granted a private screen.
    pub fn source_type(&self) -> u32 {
        match self {
            Self::Monitor(_) => 1,
            Self::Virtual => 4,
        }
    }

    /// Whether the source is a screen the compositor owns for this session.
    pub fn is_private(&self) -> bool {
        matches!(self, Self::Virtual)
    }
}

/// Where a capture session is in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureState {
    Created,
    Starting,
    Started,
}

/// One live portal session.
#[derive(Debug, Clone)]
pub struct PortalSession {
    pub kind: SessionKind,
    /// The application that asked, as reported by the frontend.
    pub app_id: String,
    /// The frontend's unique bus name, recorded when the session was created.
    pub sender: String,
    /// Devices the session was granted; zero for a plain ScreenCast.
    pub devices: u32,
    /// Source chosen via `SelectSources`, if any.
    pub source: Option<SourceKind>,
    /// Frozen monitor names chosen by `SelectSources`, in capture order.
    pub sources: Vec<String>,
    /// Private-screen requested frame, when the client named one.
    pub requested_size: Option<(u32, u32)>,
    /// Whether multiple monitors were requested and the chosen set may contain several.
    pub multiple: bool,
    /// Cursor mode in niri numbering.
    pub cursor_mode: u32,
    /// Streams produced by a successful start, in capture order.
    pub streams: Arc<[PortalStream]>,
    /// Compositor ScreenCast session path for the live capture group.
    pub niri_session_path: Option<String>,
    /// Session lifecycle state.
    pub state: CaptureState,
    /// Whether `ConnectToEIS` already handed out a connection.
    pub eis_granted: bool,
    /// Notifies waiters when the frontend or compositor closes the session.
    pub closed: tokio::sync::watch::Sender<bool>,
    /// Whether `BeginPortal` returned successfully for this session (a lease may exist).
    pub portal_lease: bool,
    /// Whether `EndPortal` was already sent for this session.
    pub portal_ended: bool,
}

impl PortalSession {
    pub fn new(kind: SessionKind, app_id: &str, sender: &str) -> Self {
        Self {
            kind,
            app_id: app_id.to_owned(),
            sender: sender.to_owned(),
            devices: 0,
            source: None,
            sources: Vec::new(),
            requested_size: None,
            multiple: false,
            cursor_mode: 0,
            streams: Arc::from([]),
            niri_session_path: None,
            state: CaptureState::Created,
            eis_granted: false,
            closed: tokio::sync::watch::channel(false).0,
            portal_lease: false,
            portal_ended: false,
        }
    }

    /// Whether input may be delivered to this session.
    pub fn wants_input(&self) -> bool {
        self.devices != 0
    }

    /// Whether the session may open an EIS connection.
    pub fn can_open_eis(&self) -> bool {
        self.kind == SessionKind::Remote
            && self.state == CaptureState::Started
            && self.wants_input()
            && !self.eis_granted
    }
}

/// The shared table, plus each session's close signal.
#[derive(Clone, Default)]
pub struct SessionTable {
    inner: Arc<Mutex<HashMap<String, PortalSession>>>,
}

impl SessionTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn insert(&self, id: String, session: PortalSession) {
        self.inner.lock().await.insert(id, session);
    }

    pub async fn get(&self, id: &str) -> Option<PortalSession> {
        self.inner.lock().await.get(id).cloned()
    }

    pub async fn remove(&self, id: &str) -> Option<PortalSession> {
        self.inner.lock().await.remove(id)
    }

    pub async fn contains(&self, id: &str) -> bool {
        self.inner.lock().await.contains_key(id)
    }

    /// Atomically elects the single EndPortal sender for the still-live record that owns
    /// `closed`. A late closer from a replaced session path cannot end a newer session's lease.
    pub async fn mark_ended_for(
        &self,
        id: &str,
        closed: &tokio::sync::watch::Sender<bool>,
    ) -> bool {
        let mut guard = self.inner.lock().await;
        let Some(session) = guard.get_mut(id) else {
            return false;
        };
        if !session.closed.same_channel(closed) {
            return false;
        }
        if !session.portal_lease || session.portal_ended {
            return false;
        }
        session.portal_ended = true;
        true
    }

    /// Removes a session and elects whether its closer must send EndPortal.
    pub async fn remove_for_close(&self, id: &str) -> Option<(PortalSession, bool)> {
        let mut guard = self.inner.lock().await;
        let mut session = guard.remove(id)?;
        let should_end = session.portal_lease && !session.portal_ended;
        session.portal_ended = true;
        Some((session, should_end))
    }

    /// Atomically validates and updates one session under the table lock.
    pub async fn try_update<T>(
        &self,
        id: &str,
        f: impl FnOnce(&mut PortalSession) -> zbus::fdo::Result<T>,
    ) -> zbus::fdo::Result<T> {
        let mut guard = self.inner.lock().await;
        let session = guard
            .get_mut(id)
            .ok_or_else(|| zbus::fdo::Error::Failed(format!("session {id} not found")))?;
        f(session)
    }
}

/// How a remote request resolved, so callers can pick the right `Response` code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// `Response(0, ...)`: the user agreed.
    Success,
    /// `Response(1, ...)`: the user cancelled.
    Cancelled,
    /// `Response(2, ...)`: the request could not be satisfied.
    Failed,
}

impl Outcome {
    pub fn code(self) -> u32 {
        match self {
            Self::Success => 0,
            Self::Cancelled => 1,
            Self::Failed => 2,
        }
    }
}

/// Parses a remote-desktop `devices` bitmask against what this backend can grant.
///
/// Only keyboard (1) and pointer (2) are defined by the spec, and this backend supports only those
/// (`available`). Clients such as RustDesk also request touchscreen (4); unsupported bits are
/// masked off rather than rejecting the whole request, so the session is granted exactly what it
/// can actually deliver and never records a device bit it cannot honour.
pub fn parse_devices(value: Option<u32>, available: u32) -> u32 {
    value.unwrap_or(0) & available
}

/// Reads an `a{sv}` entry as `u32`.
pub fn value_u32(map: &HashMap<String, OwnedValue>, key: &str) -> Option<u32> {
    map.get(key).and_then(|value| match &**value {
        zbus::zvariant::Value::U32(v) => Some(*v),
        _ => None,
    })
}

/// One stream entry handed to the frontend in a `Start` reply.
///
/// `position` and `size` are the logical geometry of the captured screen, so a client can place
/// multiple streams without guessing. `mapping_id` ties the stream to its EIS region when the
/// session also granted input.
#[derive(Debug, Clone, PartialEq)]
pub struct PortalStream {
    pub node_id: u32,
    pub source_type: u32,
    pub position: Option<(i32, i32)>,
    pub size: Option<(u32, u32)>,
    pub mapping_id: Option<String>,
}

/// Builds the `streams` array (`a(ua{sv})`) for a `Start` reply.
pub fn build_streams(streams: &[PortalStream]) -> OwnedValue {
    let mut array = Array::new(&Signature::from_bytes(b"(ua{sv})").unwrap());
    for stream in streams {
        let mut properties: HashMap<String, Value<'static>> = HashMap::new();
        properties.insert("source_type".into(), Value::from(stream.source_type));
        if let Some(position) = stream.position {
            properties.insert("position".into(), Value::from(position));
        }
        if let Some((width, height)) = stream.size {
            properties.insert(
                "size".into(),
                Value::from((
                    i32::try_from(width).unwrap_or(0),
                    i32::try_from(height).unwrap_or(0),
                )),
            );
        }
        if let Some(mapping_id) = stream.mapping_id.as_deref() {
            properties.insert("mapping_id".into(), Value::from(mapping_id.to_owned()));
        }
        let entry: Value<'static> = (stream.node_id, properties).into();
        array.append(entry).unwrap();
    }
    Value::Array(array).try_to_owned().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_types_match_the_portal_flags() {
        assert_eq!(SourceKind::Monitor("DP-1".into()).source_type(), 1);
        assert_eq!(SourceKind::Virtual.source_type(), 4);
        assert!(SourceKind::Virtual.is_private());
        assert!(!SourceKind::Monitor("DP-1".into()).is_private());
    }

    #[test]
    fn device_bits_are_masked_to_available() {
        let available = 3;
        assert_eq!(parse_devices(None, available), 0);
        assert_eq!(parse_devices(Some(0), available), 0);
        assert_eq!(parse_devices(Some(1), available), 1);
        assert_eq!(parse_devices(Some(2), available), 2);
        assert_eq!(parse_devices(Some(3), available), 3);
        assert_eq!(parse_devices(Some(4), available), 0);
        assert_eq!(parse_devices(Some(5), available), 1);
        assert_eq!(parse_devices(Some(7), available), 3);
        assert_eq!(parse_devices(Some(0xffff_ffff), available), 3);
    }

    #[test]
    fn a_cast_session_never_opens_eis() {
        let mut session = PortalSession::new(SessionKind::Cast, "app", ":1.2");
        session.state = CaptureState::Started;
        session.devices = 3;
        assert!(!session.can_open_eis());

        let mut remote = PortalSession::new(SessionKind::Remote, "app", ":1.2");
        remote.state = CaptureState::Started;
        remote.devices = 3;
        assert!(remote.can_open_eis());
        remote.eis_granted = true;
        assert!(!remote.can_open_eis());
    }

    #[test]
    fn a_remote_session_without_devices_has_no_input() {
        let mut session = PortalSession::new(SessionKind::Remote, "app", ":1.2");
        session.state = CaptureState::Started;
        assert!(!session.wants_input());
        assert!(!session.can_open_eis());
    }

    #[tokio::test]
    async fn table_tracks_and_forgets_sessions() {
        let table = SessionTable::new();
        table
            .insert(
                "a".into(),
                PortalSession::new(SessionKind::Cast, "app", ":1.5"),
            )
            .await;
        table
            .insert(
                "b".into(),
                PortalSession::new(SessionKind::Remote, "app", ":1.5"),
            )
            .await;
        table
            .insert(
                "c".into(),
                PortalSession::new(SessionKind::Cast, "other", ":1.9"),
            )
            .await;

        // `get` is the observable contract; three entries were inserted above.
        assert!(table.contains("a").await);
        assert!(table.contains("b").await);
        assert!(table.contains("c").await);

        table
            .try_update("a", |session| {
                session.state = CaptureState::Started;
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(table.get("a").await.unwrap().state, CaptureState::Started);

        table.remove("a").await;
        assert!(!table.contains("a").await);
        // Removing twice is not an error.
        assert!(table.remove("a").await.is_none());
    }

    #[tokio::test]
    async fn try_update_reports_missing_session_and_returns_result() {
        let table = SessionTable::new();
        table
            .insert(
                "s".into(),
                PortalSession::new(SessionKind::Remote, "app", ":1.2"),
            )
            .await;
        let value = table
            .try_update("s", |session| {
                if session.state != CaptureState::Created {
                    return Err(zbus::fdo::Error::Failed("not created".into()));
                }
                session.devices = 3;
                Ok(7)
            })
            .await
            .unwrap();
        assert_eq!(value, 7);
        assert!(table.try_update("missing", |_| Ok(())).await.is_err());

        let err = table
            .try_update("s", |session| {
                if session.devices == 3 {
                    return Err(zbus::fdo::Error::Failed("already selected".into()));
                }
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("already selected"));
    }

    #[test]
    fn streams_array_encodes_multiple_screens_in_order() {
        let owned = build_streams(&[
            PortalStream {
                node_id: 10,
                source_type: 1,
                position: Some((-1920, 0)),
                size: Some((1920, 1080)),
                mapping_id: None,
            },
            PortalStream {
                node_id: 11,
                source_type: 1,
                position: Some((0, 120)),
                size: Some((2048, 1152)),
                mapping_id: Some("m-1".into()),
            },
        ]);
        let streams: Vec<(u32, HashMap<String, OwnedValue>)> = owned.try_into().expect("a(ua{sv})");
        assert_eq!(streams.len(), 2);
        assert_eq!(streams[0].0, 10);
        assert_eq!(streams[1].0, 11);
        assert!(streams[0].1.contains_key("position"));
        assert!(!streams[0].1.contains_key("mapping_id"));
        assert!(streams[1].1.contains_key("mapping_id"));
    }

    #[test]
    fn outcome_codes_match_the_portal_convention() {
        assert_eq!(Outcome::Success.code(), 0);
        assert_eq!(Outcome::Cancelled.code(), 1);
        assert_eq!(Outcome::Failed.code(), 2);
    }
}
