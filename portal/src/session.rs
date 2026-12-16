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
use zbus::zvariant::OwnedValue;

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
    /// Whether `Start`/`RemoteDesktop.Start` already ran.
    pub started: bool,
    /// Stream node id, once started.
    pub node_id: Option<u32>,
    /// Compositor-side stream name, used to stop the right one.
    pub stream_name: Option<String>,
    /// Stable id shared by the stream and its EIS region.
    pub mapping_id: Option<String>,
    /// Logical size of the captured source at start time.
    pub size: Option<(u32, u32)>,
    /// Whether `ConnectToEIS` already handed out a connection.
    pub eis_granted: bool,
}

impl PortalSession {
    pub fn new(kind: SessionKind, app_id: &str, sender: &str) -> Self {
        Self {
            kind,
            app_id: app_id.to_owned(),
            sender: sender.to_owned(),
            devices: 0,
            source: None,
            started: false,
            node_id: None,
            stream_name: None,
            mapping_id: None,
            size: None,
            eis_granted: false,
        }
    }

    /// Whether input may be delivered to this session.
    pub fn wants_input(&self) -> bool {
        self.devices != 0
    }

    /// Whether the session may open an EIS connection.
    pub fn can_open_eis(&self) -> bool {
        self.kind == SessionKind::Remote && self.started && self.wants_input() && !self.eis_granted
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

    pub async fn update<F>(&self, id: &str, fun: F)
    where
        F: FnOnce(&mut PortalSession),
    {
        if let Some(session) = self.inner.lock().await.get_mut(id) {
            fun(session);
        }
    }

    pub async fn contains(&self, id: &str) -> bool {
        self.inner.lock().await.contains_key(id)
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

/// Parses a remote-desktop `devices` bitmask.
///
/// Only keyboard (1) and pointer (2) are defined by the spec; any other bit is rejected rather than
/// masked off, so a client asking for a device we cannot grant learns about it.
pub fn parse_devices(value: Option<u32>) -> Result<u32, String> {
    let value = value.unwrap_or(0);
    if value & !3 != 0 {
        return Err(format!("unsupported remote device bits {value:#x}"));
    }
    Ok(value)
}

/// Reads an `a{sv}` entry as `u32`.
pub fn value_u32(map: &HashMap<String, OwnedValue>, key: &str) -> Option<u32> {
    map.get(key).and_then(|value| match &**value {
        zbus::zvariant::Value::U32(v) => Some(*v),
        _ => None,
    })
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
    fn device_bits_are_validated_not_masked() {
        assert_eq!(parse_devices(None), Ok(0));
        assert_eq!(parse_devices(Some(0)), Ok(0));
        assert_eq!(parse_devices(Some(1)), Ok(1));
        assert_eq!(parse_devices(Some(3)), Ok(3));
        assert!(parse_devices(Some(4)).is_err());
        assert!(parse_devices(Some(0xffff_ffff)).is_err());
    }

    #[test]
    fn a_cast_session_never_opens_eis() {
        let mut session = PortalSession::new(SessionKind::Cast, "app", ":1.2");
        session.started = true;
        session.devices = 3;
        assert!(!session.can_open_eis());

        let mut remote = PortalSession::new(SessionKind::Remote, "app", ":1.2");
        remote.started = true;
        remote.devices = 3;
        assert!(remote.can_open_eis());
        remote.eis_granted = true;
        assert!(!remote.can_open_eis());
    }

    #[test]
    fn a_remote_session_without_devices_has_no_input() {
        let mut session = PortalSession::new(SessionKind::Remote, "app", ":1.2");
        session.started = true;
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

        table.update("a", |session| session.started = true).await;
        assert!(table.get("a").await.unwrap().started);

        table.remove("a").await;
        assert!(!table.contains("a").await);
        // Removing twice is not an error.
        assert!(table.remove("a").await.is_none());
    }

    #[test]
    fn outcome_codes_match_the_portal_convention() {
        assert_eq!(Outcome::Success.code(), 0);
        assert_eq!(Outcome::Cancelled.code(), 1);
        assert_eq!(Outcome::Failed.code(), 2);
    }
}
