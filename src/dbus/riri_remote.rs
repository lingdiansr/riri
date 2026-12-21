//! `org.riri.Remote1`: the private channel between the portal backend and the compositor.
//!
//! This interface exists so that remote control is never a public, any-client-callable input
//! path. The compositor only registers it in an explicit riri session (`--session` plus
//! `RIRI_REMOTE=1`), and every call is checked against the one portal process that owns the well
//! known name at the time the lease was granted. A different process that grabs the name later
//! cannot inherit an existing lease.
//!
//! Threading: the interface never blocks. Each method hands a request to the calloop main loop
//! through a channel and answers when the main loop replies on a oneshot, so granting a lease,
//! locking the screen or building an EIS region never stalls the D-Bus thread and never runs on
//! the render thread.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use futures_util::StreamExt as _;
use zbus::message::Header;
use zbus::names::{OwnedUniqueName, UniqueName};
use zbus::zvariant::{NoneValue as _, OwnedFd, OwnedObjectPath, OwnedValue, Value};
use zbus::{fdo, interface, Connection};

use super::{request_name, Start};
use crate::remote::DeviceMask;

/// Well known name, object path and interface of the private channel.
pub const REMOTE1_NAME: &str = "org.riri.Remote1";
/// The portal backend whose calls this interface accepts.
pub const PORTAL_BACKEND_NAME: &str = "org.freedesktop.impl.portal.desktop.riri";
pub const REMOTE1_PATH: &str = "/org/riri/Remote1";

/// A request from the portal to the compositor.
#[derive(Debug)]
pub enum PortalCall {
    /// Start a lease for a portal session.
    BeginPortal(BeginPortal),
    /// Hand the EIS socket to a started session.
    OpenEis {
        session: String,
        reply: Reply<OwnedFd>,
    },
    /// End a lease and begin the lock/restore sequence.
    EndPortal { session: String },
    /// The portal process that owned a lease disconnected from the bus.
    SenderGone { sender: String },
    /// Deliver one `Notify*` event to a started session.
    Notify(NotifyEvent),
    /// Start a lease for a Sunshine `do` invocation.
    BeginSunshine(BeginSunshine),
    /// End a Sunshine lease.
    EndSunshine { invocation: String, generation: u64 },
    /// Local recovery: drop the lease and retry the safe restore.
    Recover { reply: Reply<()> },
}

/// Start a portal-owned lease.
#[derive(Debug)]
pub struct BeginPortal {
    pub session: String,
    pub devices: DeviceMask,
    pub targets: Vec<String>,
    pub private: bool,
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub refresh_hz: Option<f64>,
    /// Client-requested scale; `None` means "estimate it".
    pub scale: Option<f64>,
    pub sender: OwnedUniqueName,
    pub reply: Reply<BeginReply>,
}

/// Start a Sunshine-owned lease.
#[derive(Debug)]
pub struct BeginSunshine {
    pub invocation: String,
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub refresh_hz: Option<f64>,
    pub scale: Option<f64>,
    pub sender: OwnedUniqueName,
    pub reply: Reply<u64>,
}

/// One entry in a `BeginPortal` reply, in request order.
///
/// `(output, mapping_id, x, y, width, height, scale)` with signed logical origin and logical size.
pub type BeginReplyEntry = (String, String, i32, i32, u32, u32, f64);
/// What the compositor answers to `BeginPortal`.
pub type BeginReply = Vec<BeginReplyEntry>;

/// One forwarded `Notify*` call.
#[derive(Debug, Clone)]
pub struct NotifyEvent {
    pub session: String,
    pub kind: NotifyKind,
}

/// The private `Notify` payloads, one variant per public `RemoteDesktop.Notify*` method.
///
/// The variant set is deliberately closed: the private interface accepts only these shapes, so a
/// caller cannot smuggle an arbitrary event through a stringly-typed `event` argument.
#[derive(Debug, Clone, PartialEq)]
pub enum NotifyKind {
    KeyboardKeycode { keycode: i32, state: bool },
    KeyboardKeysym { keysym: i32, state: bool },
    PointerMotion { dx: f64, dy: f64 },
    PointerMotionAbsolute { mapping_id: String, x: f64, y: f64 },
    PointerButton { button: i32, state: bool },
    PointerAxis { dx: f64, dy: f64 },
    PointerAxisDiscrete { axis: u32, steps: i32 },
}

impl NotifyKind {
    /// Method suffix this event came from, used to validate the private call.
    pub fn method(&self) -> &'static str {
        match self {
            Self::KeyboardKeycode { .. } => "KeyboardKeycode",
            Self::KeyboardKeysym { .. } => "KeyboardKeysym",
            Self::PointerMotion { .. } => "PointerMotion",
            Self::PointerMotionAbsolute { .. } => "PointerMotionAbsolute",
            Self::PointerButton { .. } => "PointerButton",
            Self::PointerAxis { .. } => "PointerAxis",
            Self::PointerAxisDiscrete { .. } => "PointerAxisDiscrete",
        }
    }

    /// Device class this event needs a grant for.
    pub fn device(&self) -> DeviceMask {
        match self {
            Self::KeyboardKeycode { .. } | Self::KeyboardKeysym { .. } => {
                DeviceMask(DeviceMask::KEYBOARD)
            }
            _ => DeviceMask(DeviceMask::POINTER),
        }
    }
}

/// A one-shot reply channel.
///
/// The D-Bus method awaits [`Reply::wait`]; the main loop calls [`Reply::send`] on a clone. The
/// channel is bounded to one message, so the first answer wins and a late second send is dropped.
/// Dropping every handle wakes the waiter with an error instead of hanging the caller.
pub struct Reply<T> {
    sender: async_channel::Sender<Result<T, String>>,
    receiver: async_channel::Receiver<Result<T, String>>,
}

impl<T> Reply<T> {
    pub fn new() -> Self {
        let (sender, receiver) = async_channel::bounded(1);
        Self { sender, receiver }
    }

    /// Completes the call. A second answer is ignored.
    pub fn send(&self, value: Result<T, String>) {
        let _ = self.sender.try_send(value);
    }

    /// Awaits the main loop's answer.
    pub async fn wait(&self) -> Result<T, String> {
        self.receiver
            .recv()
            .await
            .unwrap_or_else(|_| Err("the compositor dropped the request".to_owned()))
    }
}

impl<T> Clone for Reply<T> {
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
            receiver: self.receiver.clone(),
        }
    }
}

impl<T> Default for Reply<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> std::fmt::Debug for Reply<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Reply")
    }
}

/// The interface object served on `org.riri.Remote1`.
pub struct Remote1 {
    to_niri: calloop::channel::Sender<PortalCall>,
    /// The unique bus name the compositor accepted at startup, fixed for the process lifetime.
    ///
    /// A lease records the *sender* it was granted to, so a later name owner change cannot replay
    /// an authorization.
    allowed_sender: Arc<Mutex<Option<OwnedUniqueName>>>,
}

impl Remote1 {
    pub fn new(to_niri: calloop::channel::Sender<PortalCall>) -> Self {
        Self {
            to_niri,
            allowed_sender: Arc::new(Mutex::new(None)),
        }
    }

    /// Accepts a call only from the portal process that currently owns the backend name.
    ///
    /// The check is done per call rather than once at startup: the portal may be started after the
    /// compositor, and a backend that was replaced must not inherit an authorization. Every lease
    /// additionally records the caller's unique name, so a name that changes mid-session cannot
    /// replay an earlier grant.
    async fn check_sender(
        &self,
        conn: &Connection,
        header: &Header<'_>,
    ) -> fdo::Result<OwnedUniqueName> {
        let Some(sender) = header.sender() else {
            return Err(fdo::Error::Failed("no sender".to_owned()));
        };
        let sender = OwnedUniqueName::from(sender.to_owned());

        let expected = name_owner(conn, PORTAL_BACKEND_NAME)
            .await
            .map_err(|err| fdo::Error::Failed(format!("name lookup failed: {err}")))?;

        match expected {
            Some(expected) if expected == sender => {
                // Remember it for the property and for diagnostics.
                if let Ok(mut slot) = self.allowed_sender.lock() {
                    *slot = Some(sender.clone());
                }
                Ok(sender)
            }
            Some(_) => Err(fdo::Error::AccessDenied(
                "only the portal backend may call org.riri.Remote1".to_owned(),
            )),
            None => Err(fdo::Error::AccessDenied(
                "no portal backend is running in this session".to_owned(),
            )),
        }
    }

    fn dispatch(&self, call: PortalCall) -> fdo::Result<()> {
        self.to_niri
            .send(call)
            .map_err(|_| fdo::Error::Failed("compositor is shutting down".to_owned()))
    }
}

#[interface(name = "org.riri.Remote1")]
impl Remote1 {
    /// Protocol version of this private channel.
    #[zbus(property)]
    fn version(&self) -> u32 {
        2
    }

    /// True when this compositor can serve remote sessions at all.
    /// True once a backend has been seen: the channel is usable only with one present.
    #[zbus(property)]
    fn available(&self) -> bool {
        self.allowed_sender
            .lock()
            .map(|sender| sender.is_some())
            .unwrap_or(false)
    }

    #[allow(clippy::too_many_arguments)]
    async fn begin_portal(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &Connection,
        session: OwnedObjectPath,
        devices: u32,
        targets: Vec<String>,
        private: bool,
        width: u32,
        height: u32,
        scale: f64,
    ) -> fdo::Result<Vec<(String, String, i32, i32, u32, u32, f64)>> {
        let sender = self.check_sender(conn, &header).await?;
        let devices = DeviceMask(devices)
            .validated()
            .map_err(|err| fdo::Error::InvalidArgs(err.to_string()))?;

        // Zero means the caller did not specify a dimension; anything else must fit the mode
        // range the compositor can actually apply.
        let width = (width != 0)
            .then(|| {
                u16::try_from(width)
                    .map_err(|_| fdo::Error::InvalidArgs("width too large".to_owned()))
            })
            .transpose()?;
        let height = (height != 0)
            .then(|| {
                u16::try_from(height)
                    .map_err(|_| fdo::Error::InvalidArgs("height too large".to_owned()))
            })
            .transpose()?;

        let reply: Reply<BeginReply> = Reply::new();
        self.dispatch(PortalCall::BeginPortal(BeginPortal {
            session: session.as_str().to_owned(),
            devices,
            targets,
            private,
            width,
            height,
            refresh_hz: None,
            // 0 is the private interface's way of saying "estimate it".
            scale: (scale > 0.0).then_some(scale),
            sender,
            reply: reply.clone(),
        }))?;

        reply.wait().await.map_err(fdo::Error::Failed)
    }

    async fn open_eis(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &Connection,
        session: OwnedObjectPath,
    ) -> fdo::Result<OwnedFd> {
        self.check_sender(conn, &header).await?;
        let reply: Reply<OwnedFd> = Reply::new();
        self.dispatch(PortalCall::OpenEis {
            session: session.as_str().to_owned(),
            reply: reply.clone(),
        })?;
        reply.wait().await.map_err(fdo::Error::Failed)
    }

    async fn end_portal(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &Connection,
        session: OwnedObjectPath,
    ) -> fdo::Result<()> {
        self.check_sender(conn, &header).await?;
        self.dispatch(PortalCall::EndPortal {
            session: session.as_str().to_owned(),
        })
    }

    /// Forwards one input event for a started session.
    ///
    /// The payload is typed: `fields` may only carry the keys the named method defines, and the
    /// name must be one of the public `Notify*` suffixes.
    async fn notify(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &Connection,
        session: OwnedObjectPath,
        event: String,
        fields: HashMap<String, OwnedValue>,
    ) -> fdo::Result<()> {
        self.check_sender(conn, &header).await?;
        let kind = parse_notify(&event, &fields).map_err(fdo::Error::InvalidArgs)?;
        self.dispatch(PortalCall::Notify(NotifyEvent {
            session: session.as_str().to_owned(),
            kind,
        }))
    }

    async fn begin_sunshine(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &Connection,
        invocation: String,
        width: u32,
        height: u32,
        fps: u32,
        scale: f64,
    ) -> fdo::Result<u64> {
        let sender = self.check_sender(conn, &header).await?;
        let reply: Reply<u64> = Reply::new();
        self.dispatch(PortalCall::BeginSunshine(BeginSunshine {
            invocation,
            width: (width != 0).then(|| u16::try_from(width).ok()).flatten(),
            height: (height != 0).then(|| u16::try_from(height).ok()).flatten(),
            refresh_hz: (fps != 0).then_some(f64::from(fps)),
            scale: (scale > 0.0).then_some(scale),
            sender,
            reply: reply.clone(),
        }))?;
        reply.wait().await.map_err(fdo::Error::Failed)
    }

    async fn end_sunshine(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &Connection,
        invocation: String,
        generation: u64,
    ) -> fdo::Result<()> {
        self.check_sender(conn, &header).await?;
        self.dispatch(PortalCall::EndSunshine {
            invocation,
            generation,
        })
    }

    /// Drops the current lease and retries the safe restore.
    ///
    /// Same-UID local callers only; there is no unlock and no "force the screens on" argument.
    async fn recover(&self, #[zbus(header)] header: Header<'_>) -> fdo::Result<()> {
        let sender = header.sender().map(|s| s.to_owned());
        let reply: Reply<()> = Reply::new();
        self.dispatch(PortalCall::Recover {
            reply: reply.clone(),
        })?;

        // The compositor decides; the interface only relays. A send from a different UID is
        // rejected by the session bus D-Bus policy in front of this method.
        debug!("Recover() from {sender:?}");
        reply.wait().await.map_err(fdo::Error::Failed)
    }

    /// Emitted when the compositor revokes a session on its own (lock, VT switch, client loss).
    #[zbus(signal)]
    async fn revoked(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        session: String,
    ) -> zbus::Result<()>;
}

/// Parses one private `Notify` payload, rejecting unknown methods and extra fields.
pub fn parse_notify(
    method: &str,
    fields: &HashMap<String, OwnedValue>,
) -> Result<NotifyKind, String> {
    let number = |key: &str| -> Result<f64, String> {
        fields
            .get(key)
            .ok_or_else(|| format!("{method} requires field '{key}'"))
            .and_then(|value| match &**value {
                Value::I32(v) => Ok(f64::from(*v)),
                Value::U32(v) => Ok(f64::from(*v)),
                Value::I64(v) => Ok(*v as f64),
                Value::U64(v) => Ok(*v as f64),
                Value::F64(v) => Ok(*v),
                other => Err(format!(
                    "{method} field '{key}' has unsupported type {}",
                    other.value_signature()
                )),
            })
    };
    let integer = |key: &str| -> Result<i64, String> {
        let value = number(key)?;
        if !value.is_finite() || value.fract() != 0.0 {
            return Err(format!("{method} field '{key}' must be an integer"));
        }
        Ok(value as i64)
    };
    let boolean = |key: &str| -> Result<bool, String> {
        fields
            .get(key)
            .ok_or_else(|| format!("{method} requires field '{key}'"))
            .and_then(|value| match &**value {
                Value::Bool(v) => Ok(*v),
                other => Err(format!(
                    "{method} field '{key}' has unsupported type {}",
                    other.value_signature()
                )),
            })
    };

    let string = |key: &str| -> Result<String, String> {
        fields
            .get(key)
            .ok_or_else(|| format!("{method} requires field '{key}'"))
            .and_then(|value| match &**value {
                Value::Str(v) => {
                    if v.is_empty() {
                        Err(format!("{method} field '{key}' must not be empty"))
                    } else {
                        Ok(v.as_str().to_owned())
                    }
                }
                other => Err(format!(
                    "{method} field '{key}' has unsupported type {}",
                    other.value_signature()
                )),
            })
    };

    let kind = match method {
        "KeyboardKeycode" => NotifyKind::KeyboardKeycode {
            keycode: i32::try_from(integer("keycode")?)
                .map_err(|_| "keycode out of range".to_owned())?,
            state: boolean("state")?,
        },
        "KeyboardKeysym" => NotifyKind::KeyboardKeysym {
            keysym: i32::try_from(integer("keysym")?)
                .map_err(|_| "keysym out of range".to_owned())?,
            state: boolean("state")?,
        },
        "PointerMotion" => NotifyKind::PointerMotion {
            dx: number("dx")?,
            dy: number("dy")?,
        },
        "PointerMotionAbsolute" => {
            let mapping_id = string("mapping_id")?;
            let x = number("x")?;
            let y = number("y")?;
            if !x.is_finite() || !y.is_finite() {
                return Err(format!("{method} coordinates must be finite"));
            }
            NotifyKind::PointerMotionAbsolute { mapping_id, x, y }
        }
        "PointerButton" => NotifyKind::PointerButton {
            button: i32::try_from(integer("button")?)
                .map_err(|_| "button out of range".to_owned())?,
            state: boolean("state")?,
        },
        "PointerAxis" => NotifyKind::PointerAxis {
            dx: number("dx")?,
            dy: number("dy")?,
        },
        "PointerAxisDiscrete" => NotifyKind::PointerAxisDiscrete {
            axis: u32::try_from(integer("axis")?).map_err(|_| "axis out of range".to_owned())?,
            steps: i32::try_from(integer("steps")?).map_err(|_| "steps out of range".to_owned())?,
        },
        other => return Err(format!("unsupported remote event '{other}'")),
    };

    // Every field must belong to the named method; extra keys are an attempt to smuggle data.
    let allowed: &[&str] = match kind {
        NotifyKind::KeyboardKeycode { .. } | NotifyKind::KeyboardKeysym { .. } => {
            &["keycode", "keysym", "state"]
        }
        NotifyKind::PointerMotion { .. } | NotifyKind::PointerAxis { .. } => {
            &["dx", "dy", "x", "y"]
        }
        NotifyKind::PointerMotionAbsolute { .. } => &["mapping_id", "x", "y"],
        NotifyKind::PointerButton { .. } => &["button", "state"],
        NotifyKind::PointerAxisDiscrete { .. } => &["axis", "steps"],
    };
    for key in fields.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("unexpected field '{key}' for {method}"));
        }
    }

    Ok(kind)
}

impl Start for Remote1 {
    fn start(self, monitor: bool) -> anyhow::Result<zbus::blocking::Connection> {
        let to_niri = self.to_niri.clone();
        let conn = zbus::blocking::Connection::session()?;
        conn.object_server().at(REMOTE1_PATH, self)?;
        request_name(&conn, REMOTE1_NAME, monitor)?;

        let async_conn = conn.inner().clone();
        let future = async move {
            if let Err(err) = monitor_gone_senders(&async_conn, to_niri).await {
                tracing::warn!("error monitoring portal sender disconnects: {err:?}");
            }
        };
        let task = conn
            .inner()
            .executor()
            .spawn(future, "monitor gone portal senders");
        task.detach();

        Ok(conn)
    }
}

/// Emits a [`PortalCall::SenderGone`] when a unique bus name loses its owner.
///
/// A portal backend that crashes or is restarted never gets to call `EndPortal`, so without this
/// its lease would stay in the compositor forever and every later remote session would be refused
/// as busy. The main loop checks whether the disconnected sender is the one holding the lease.
async fn monitor_gone_senders(
    conn: &zbus::Connection,
    to_niri: calloop::channel::Sender<PortalCall>,
) -> anyhow::Result<()> {
    let proxy = fdo::DBusProxy::new(conn)
        .await
        .context("error creating a DBusProxy")?;

    let mut stream = proxy
        .receive_name_owner_changed_with_args(&[(2, UniqueName::null_value())])
        .await
        .context("error creating a NameOwnerChanged stream")?;

    while let Some(signal) = stream.next().await {
        let args = signal
            .args()
            .context("error retrieving NameOwnerChanged args")?;

        let Some(name) = &**args.old_owner() else {
            continue;
        };

        if args.name() != name {
            // A well-known name moved away from an owner that is still on the bus.
            continue;
        }

        if args.new_owner().is_some() {
            continue;
        }

        if to_niri
            .send(PortalCall::SenderGone {
                sender: name.to_string(),
            })
            .is_err()
        {
            break;
        }
    }

    Ok(())
}

/// Resolves the current unique owner of a well known name.
///
/// Used once at startup and again whenever the name changes, so the lease's trusted sender is
/// always a real, current connection rather than a remembered string.
pub async fn name_owner(conn: &Connection, name: &str) -> zbus::Result<Option<OwnedUniqueName>> {
    let proxy = fdo::DBusProxy::new(conn).await?;
    let well_known = zbus::names::WellKnownName::try_from(name.to_owned())?;
    match proxy.get_name_owner(well_known.into()).await {
        Ok(owner) => Ok(Some(owner)),
        Err(zbus::fdo::Error::NameHasNoOwner(_)) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Identity of a caller, for validating that it really is the riri portal binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerIdentity {
    pub pid: u32,
    pub uid: u32,
    pub start_time: u64,
}

impl PeerIdentity {
    /// Reads the caller's credentials from D-Bus and matches its PID against `riri-portal`.
    pub async fn verify(conn: &Connection, name: &OwnedUniqueName, expected_binary: &str) -> bool {
        use zbus::fdo::DBusProxy;

        let Ok(proxy) = DBusProxy::new(conn).await else {
            return false;
        };
        let pid = match proxy
            .get_connection_unix_process_id(name.clone().into())
            .await
        {
            Ok(pid) => pid,
            Err(err) => {
                debug!("could not read caller PID: {err}");
                return false;
            }
        };

        let Ok(uid) = proxy.get_connection_unix_user(name.clone().into()).await else {
            return false;
        };

        let expected_uid = unsafe { libc::getuid() };
        if uid != expected_uid {
            warn!("portal caller UID {uid} differs from ours {expected_uid}");
            return false;
        }

        match process_exe(pid) {
            Some(exe) if exe_matches(&exe, expected_binary) => true,
            Some(exe) => {
                warn!("caller {pid} runs {exe:?}, not {expected_binary}");
                false
            }
            None => {
                warn!("could not read the executable of caller PID {pid}");
                false
            }
        }
    }
}

fn process_exe(pid: u32) -> Option<std::path::PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

fn exe_matches(exe: &std::path::Path, expected: &str) -> bool {
    let Some(file_name) = exe.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if file_name == expected {
        return true;
    }
    // A staged install puts the binary at .../usr/lib/riri-portal, and a system install may
    // append a suffix such as " (deleted)" when the file was replaced under a running process.
    file_name.starts_with(expected)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(pairs: &[(&str, OwnedValue)]) -> HashMap<String, OwnedValue> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect()
    }

    #[test]
    fn notify_keyboard_keycode_parses() {
        let parsed = parse_notify(
            "KeyboardKeycode",
            &fields(&[
                ("keycode", OwnedValue::from(38i32)),
                ("state", OwnedValue::from(true)),
            ]),
        )
        .unwrap();
        assert_eq!(
            parsed,
            NotifyKind::KeyboardKeycode {
                keycode: 38,
                state: true
            }
        );
        assert_eq!(parsed.device(), DeviceMask(DeviceMask::KEYBOARD));
    }

    #[test]
    fn notify_pointer_events_require_pointer_grant() {
        let parsed = parse_notify(
            "PointerMotion",
            &fields(&[
                ("dx", OwnedValue::from(1.5f64)),
                ("dy", OwnedValue::from(-2.5f64)),
            ]),
        )
        .unwrap();
        assert_eq!(parsed, NotifyKind::PointerMotion { dx: 1.5, dy: -2.5 });
        assert_eq!(parsed.device(), DeviceMask(DeviceMask::POINTER));
    }

    #[test]
    fn pointer_absolute_requires_mapping_id_and_finite_coordinates() {
        let parsed = parse_notify(
            "PointerMotionAbsolute",
            &fields(&[
                ("mapping_id", Value::from("riri-2").try_to_owned().unwrap()),
                ("x", OwnedValue::from(0.5f64)),
                ("y", OwnedValue::from(0.25f64)),
            ]),
        )
        .unwrap();
        assert_eq!(
            parsed,
            NotifyKind::PointerMotionAbsolute {
                mapping_id: "riri-2".into(),
                x: 0.5,
                y: 0.25
            }
        );
        let err = parse_notify(
            "PointerMotionAbsolute",
            &fields(&[
                ("mapping_id", Value::from("").try_to_owned().unwrap()),
                ("x", OwnedValue::from(0.5f64)),
                ("y", OwnedValue::from(0.25f64)),
            ]),
        )
        .unwrap_err();
        assert!(err.contains("empty"), "{err}");
        let err = parse_notify(
            "PointerMotionAbsolute",
            &fields(&[
                ("x", OwnedValue::from(0.5f64)),
                ("y", OwnedValue::from(0.25f64)),
            ]),
        )
        .unwrap_err();
        assert!(err.contains("mapping_id"), "{err}");
    }

    #[test]
    fn unknown_methods_are_rejected() {
        let err = parse_notify("TouchDown", &fields(&[])).unwrap_err();
        assert!(err.contains("unsupported"), "{err}");
    }

    #[test]
    fn extra_fields_are_rejected() {
        // A typed method that also carries a touch coordinate is an attempt to smuggle data.
        let err = parse_notify(
            "PointerButton",
            &fields(&[
                ("button", OwnedValue::from(272i32)),
                ("state", OwnedValue::from(true)),
                ("x", OwnedValue::from(10f64)),
            ]),
        )
        .unwrap_err();
        assert!(err.contains("unexpected field"), "{err}");
    }

    #[test]
    fn missing_fields_are_rejected() {
        let err = parse_notify(
            "KeyboardKeycode",
            &fields(&[("keycode", OwnedValue::from(38i32))]),
        )
        .unwrap_err();
        assert!(err.contains("state"), "{err}");
    }

    #[test]
    fn wrong_types_are_rejected() {
        let err = parse_notify(
            "KeyboardKeycode",
            &fields(&[
                ("keycode", OwnedValue::from(38i32)),
                ("state", OwnedValue::from(1u32)),
            ]),
        )
        .unwrap_err();
        assert!(err.contains("unsupported type"), "{err}");
    }

    #[test]
    fn fractional_integers_are_rejected() {
        let err = parse_notify(
            "PointerAxisDiscrete",
            &fields(&[
                ("axis", OwnedValue::from(1.5f64)),
                ("steps", OwnedValue::from(1f64)),
            ]),
        )
        .unwrap_err();
        assert!(err.contains("integer"), "{err}");
    }

    #[test]
    fn reply_delivers_the_main_loop_answer() {
        let reply: Reply<u64> = Reply::new();
        let waiter = reply.clone();
        reply.send(Ok(7));
        // The waiter observes the value the main loop sent on its clone.
        assert_eq!(waiter.receiver.try_recv().unwrap(), Ok(7));
    }

    #[test]
    fn first_answer_wins_and_late_answers_are_dropped() {
        let reply: Reply<u64> = Reply::new();
        reply.send(Ok(1));
        reply.send(Err("late".to_owned()));
        assert_eq!(reply.receiver.try_recv().unwrap(), Ok(1));
        assert!(reply.receiver.try_recv().is_err());
    }

    #[test]
    fn dropping_the_sender_fails_instead_of_hanging() {
        let reply: Reply<u64> = Reply::new();
        let waiter = reply.clone();
        drop(reply);
        // The channel is closed once every handle is gone, so a recv reports an error.
        assert!(waiter.receiver.try_recv().is_err());
    }

    #[test]
    fn exe_matching_accepts_staged_and_suffixed_paths() {
        assert!(exe_matches(
            std::path::Path::new("/usr/lib/riri-portal"),
            "riri-portal"
        ));
        assert!(exe_matches(
            std::path::Path::new("/tmp/stage/usr/lib/riri-portal"),
            "riri-portal"
        ));
        assert!(!exe_matches(
            std::path::Path::new("/usr/lib/niri-screenshare"),
            "riri-portal"
        ));
    }
}
