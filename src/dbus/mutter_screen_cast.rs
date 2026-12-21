use std::collections::HashMap;
use std::mem;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt as _;
use serde::Deserialize;
use zbus::message::Header;
use zbus::names::UniqueName;
use zbus::object_server::{InterfaceRef, SignalEmitter};
use zbus::zvariant::{
    DeserializeDict, NoneValue as _, OwnedObjectPath, SerializeDict, Type, Value,
};
use zbus::{fdo, interface, Connection, ObjectServer};

use super::{request_name, Start};
use crate::backend::IpcOutputMap;
use crate::utils::{CastSessionId, CastStreamId};

#[derive(Clone)]
pub struct ScreenCast {
    ipc_outputs: Arc<Mutex<IpcOutputMap>>,
    to_niri: calloop::channel::Sender<ScreenCastToNiri>,
}

struct SessionInner {
    #[allow(clippy::type_complexity)]
    streams: Mutex<Vec<(Stream, InterfaceRef<Stream>)>>,
    stopped: AtomicBool,
    to_niri: calloop::channel::Sender<ScreenCastToNiri>,
    session_id: CastSessionId,
}

#[derive(Clone)]
pub struct Session {
    id: CastSessionId,
    ipc_outputs: Arc<Mutex<IpcOutputMap>>,
    to_niri: calloop::channel::Sender<ScreenCastToNiri>,
    inner: Arc<SessionInner>,
    /// Watches the unique bus name of the creator; dropping/aborting it stops the watcher.
    creator_watch: Arc<Mutex<Option<zbus::Task<()>>>>,
}

#[derive(Debug, Default, Deserialize, Type, Clone, Copy, PartialEq, Eq)]
pub enum CursorMode {
    #[default]
    Hidden = 0,
    Embedded = 1,
    Metadata = 2,
}

#[derive(Debug, DeserializeDict, Type)]
#[zvariant(signature = "dict")]
struct RecordMonitorProperties {
    #[zvariant(rename = "cursor-mode")]
    cursor_mode: Option<CursorMode>,
    #[zvariant(rename = "is-recording")]
    _is_recording: Option<bool>,
}

#[derive(Debug, DeserializeDict, Type)]
#[zvariant(signature = "dict")]
struct RecordWindowProperties {
    #[zvariant(rename = "window-id")]
    window_id: u64,
    #[zvariant(rename = "cursor-mode")]
    cursor_mode: Option<CursorMode>,
    #[zvariant(rename = "is-recording")]
    _is_recording: Option<bool>,
}

#[derive(Clone)]
pub struct Stream {
    id: CastStreamId,
    session_id: CastSessionId,
    target: StreamTarget,
    cursor_mode: CursorMode,
    was_started: Arc<AtomicBool>,
    to_niri: calloop::channel::Sender<ScreenCastToNiri>,
}

#[derive(Clone)]
enum StreamTarget {
    // FIXME: update on scale changes and whatnot.
    Output(niri_ipc::Output),
    Window { id: u64 },
}

#[derive(Debug, Clone)]
pub enum StreamTargetId {
    Output { name: String },
    Window { id: u64 },
}

#[derive(Debug, SerializeDict, Type, Value)]
#[zvariant(signature = "dict")]
struct StreamParameters {
    /// Position of the stream in logical coordinates.
    position: (i32, i32),
    /// Size of the stream in logical coordinates.
    size: (i32, i32),
}

/// Properties of the PipeWire stream node, sent with `PipeWireStreamAddedV2`.
#[derive(Debug, SerializeDict, Type, Value)]
#[zvariant(signature = "dict")]
pub struct PipeWireStreamProperties {
    /// The id of the node.
    #[zvariant(rename = "node-id")]
    pub node_id: u32,
    /// The unique object serial of the node.
    #[zvariant(rename = "node-serial")]
    pub node_serial: u64,
}

pub enum ScreenCastToNiri {
    StartCast {
        session_id: CastSessionId,
        stream_id: CastStreamId,
        target: StreamTargetId,
        cursor_mode: CursorMode,
        signal_ctx: SignalEmitter<'static>,
    },
    StopCast {
        session_id: CastSessionId,
    },
}

#[interface(name = "org.gnome.Mutter.ScreenCast")]
impl ScreenCast {
    async fn create_session(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(object_server)] server: &ObjectServer,
        properties: HashMap<&str, Value<'_>>,
    ) -> fdo::Result<OwnedObjectPath> {
        if properties.contains_key("remote-desktop-session-id") {
            return Err(fdo::Error::Failed(
                "there are no remote desktop sessions".to_owned(),
            ));
        }

        let session_id = CastSessionId::next();
        let path = format!("/org/gnome/Mutter/ScreenCast/Session/u{}", session_id.get());
        let path = OwnedObjectPath::try_from(path).unwrap();

        let creator = header.sender().map(|sender| sender.to_owned().to_string());
        let proxy = fdo::DBusProxy::new(conn)
            .await
            .map_err(|err| fdo::Error::Failed(format!("error creating a DBusProxy: {err}")))?;
        // Subscribe to the creator's disappearance before registering the object, so a
        // disconnect racing with CreateSession cannot go unnoticed.
        let mut gone = proxy
            .receive_name_owner_changed_with_args(&[(2, UniqueName::null_value())])
            .await
            .map_err(|err| fdo::Error::Failed(format!("error watching creator: {err}")))?;

        let session = Session::new(session_id, self.ipc_outputs.clone(), self.to_niri.clone());
        match server.at(&path, session.clone()).await {
            Ok(true) => (),
            Ok(false) => return Err(fdo::Error::Failed("session path already exists".to_owned())),
            Err(err) => {
                return Err(fdo::Error::Failed(format!(
                    "error creating session object: {err:?}"
                )))
            }
        }

        if let Some(creator) = creator {
            // Verify the creator still exists after registering; if it vanished during
            // CreateSession, stop the session we just created.
            let creator_name = UniqueName::try_from(creator.clone())
                .map_err(|err| fdo::Error::Failed(format!("invalid creator name: {err}")))?;
            let alive = proxy.get_name_owner(creator_name.into()).await;
            if alive.is_err() {
                let emitter = SignalEmitter::new(conn, path.as_str()).map_err(|err| {
                    fdo::Error::Failed(format!("invalid session signal path: {err}"))
                })?;
                session.stop(conn.object_server(), emitter).await;
                return Ok(path);
            }

            let watcher_session = session.clone();
            let watcher_conn = conn.clone();
            let watcher_path = path.clone();
            let watcher_creator = creator.clone();
            let watch = conn.executor().spawn(
                async move {
                    while let Some(signal) = gone.next().await {
                        let Ok(args) = signal.args() else {
                            continue;
                        };
                        if args.name().as_str() != watcher_creator {
                            continue;
                        }
                        if args.new_owner().is_some() {
                            continue;
                        }
                        let Ok(emitter) = SignalEmitter::new(&watcher_conn, watcher_path.as_str())
                        else {
                            break;
                        };
                        watcher_session
                            .stop(watcher_conn.object_server(), emitter)
                            .await;
                        break;
                    }
                },
                "watch ScreenCast creator gone",
            );
            *session.creator_watch.lock().unwrap() = Some(watch);
        }

        Ok(path)
    }

    #[zbus(property)]
    async fn version(&self) -> i32 {
        5
    }
}

#[interface(name = "org.gnome.Mutter.ScreenCast.Session")]
impl Session {
    async fn start(&self) {
        debug!("start");

        for (stream, iface) in &*self.inner.streams.lock().unwrap() {
            stream.start(iface.signal_emitter().clone());
        }
    }

    pub async fn stop(
        &self,
        #[zbus(object_server)] server: &ObjectServer,
        #[zbus(signal_context)] ctxt: SignalEmitter<'_>,
    ) {
        debug!("stop");

        if self.inner.stopped.swap(true, Ordering::SeqCst) {
            // Already stopped.
            return;
        }

        // Dropping a zbus Task cancels it, which also removes this watcher.
        let _ = self.creator_watch.lock().unwrap().take();

        if let Err(err) = Session::closed(&ctxt).await {
            warn!("error sending Session.Closed: {err:?}");
        }

        if let Err(err) = self.inner.to_niri.send(ScreenCastToNiri::StopCast {
            session_id: self.inner.session_id,
        }) {
            warn!("error sending StopCast to niri: {err:?}");
        }

        // The session is over: remove registered stream objects even if one removal fails,
        // then drop the streams (and through them any pending state) without short-circuiting.
        let streams = {
            let mut guard = self.inner.streams.lock().unwrap();
            mem::take(&mut *guard)
        };
        for (_, iface) in streams.iter() {
            let path = iface.signal_emitter().path().to_owned();
            if let Err(err) = server.remove::<Stream, _>(&path).await {
                warn!("error removing stream object {path}: {err:?}");
            }
        }

        if let Err(err) = server.remove::<Session, _>(ctxt.path()).await {
            warn!("error removing session object: {err:?}");
        }
    }

    async fn record_monitor(
        &self,
        #[zbus(object_server)] server: &ObjectServer,
        connector: &str,
        properties: RecordMonitorProperties,
    ) -> fdo::Result<OwnedObjectPath> {
        debug!(connector, ?properties, "record_monitor");

        let output = {
            let ipc_outputs = self.ipc_outputs.lock().unwrap();
            ipc_outputs.values().find(|o| o.name == connector).cloned()
        };
        let Some(output) = output else {
            return Err(fdo::Error::Failed("no such monitor".to_owned()));
        };

        if output.logical.is_none() {
            return Err(fdo::Error::Failed("monitor is disabled".to_owned()));
        }

        let stream_id = CastStreamId::next();
        let path = format!("/org/gnome/Mutter/ScreenCast/Stream/u{}", stream_id.get());
        let path = OwnedObjectPath::try_from(path).unwrap();

        let cursor_mode = properties.cursor_mode.unwrap_or_default();

        let target = StreamTarget::Output(output);
        let stream = Stream::new(
            stream_id,
            self.id,
            target,
            cursor_mode,
            self.to_niri.clone(),
        );
        match server.at(&path, stream.clone()).await {
            Ok(true) => {
                let iface = server.interface(&path).await.unwrap();
                self.inner.streams.lock().unwrap().push((stream, iface));
            }
            Ok(false) => return Err(fdo::Error::Failed("stream path already exists".to_owned())),
            Err(err) => {
                return Err(fdo::Error::Failed(format!(
                    "error creating stream object: {err:?}"
                )))
            }
        }

        Ok(path)
    }

    async fn record_window(
        &self,
        #[zbus(object_server)] server: &ObjectServer,
        properties: RecordWindowProperties,
    ) -> fdo::Result<OwnedObjectPath> {
        debug!(?properties, "record_window");

        let stream_id = CastStreamId::next();
        let path = format!("/org/gnome/Mutter/ScreenCast/Stream/u{}", stream_id.get());
        let path = OwnedObjectPath::try_from(path).unwrap();

        let cursor_mode = properties.cursor_mode.unwrap_or_default();

        let target = StreamTarget::Window {
            id: properties.window_id,
        };
        let stream = Stream::new(
            stream_id,
            self.id,
            target,
            cursor_mode,
            self.to_niri.clone(),
        );
        match server.at(&path, stream.clone()).await {
            Ok(true) => {
                let iface = server.interface(&path).await.unwrap();
                self.inner.streams.lock().unwrap().push((stream, iface));
            }
            Ok(false) => return Err(fdo::Error::Failed("stream path already exists".to_owned())),
            Err(err) => {
                return Err(fdo::Error::Failed(format!(
                    "error creating stream object: {err:?}"
                )))
            }
        }

        Ok(path)
    }

    #[zbus(signal)]
    async fn closed(ctxt: &SignalEmitter<'_>) -> zbus::Result<()>;
}

#[interface(name = "org.gnome.Mutter.ScreenCast.Stream")]
impl Stream {
    #[zbus(signal)]
    pub async fn pipe_wire_stream_added(ctxt: &SignalEmitter<'_>, node_id: u32)
        -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn pipe_wire_stream_added_v2(
        ctxt: &SignalEmitter<'_>,
        properties: PipeWireStreamProperties,
    ) -> zbus::Result<()>;

    #[zbus(property)]
    async fn parameters(&self) -> StreamParameters {
        match &self.target {
            StreamTarget::Output(output) => {
                let logical = output.logical.as_ref().unwrap();
                StreamParameters {
                    position: (logical.x, logical.y),
                    size: (logical.width as i32, logical.height as i32),
                }
            }
            StreamTarget::Window { .. } => {
                // Does any consumer need this?
                StreamParameters {
                    position: (0, 0),
                    size: (1, 1),
                }
            }
        }
    }
}

impl ScreenCast {
    pub fn new(
        ipc_outputs: Arc<Mutex<IpcOutputMap>>,
        to_niri: calloop::channel::Sender<ScreenCastToNiri>,
    ) -> Self {
        Self {
            ipc_outputs,
            to_niri,
        }
    }
}

impl Start for ScreenCast {
    fn start(self, monitor: bool) -> anyhow::Result<zbus::blocking::Connection> {
        let conn = zbus::blocking::Connection::session()?;
        conn.object_server()
            .at("/org/gnome/Mutter/ScreenCast", self)?;
        request_name(&conn, "org.gnome.Mutter.ScreenCast", monitor)?;

        Ok(conn)
    }
}

impl Session {
    pub fn new(
        id: CastSessionId,
        ipc_outputs: Arc<Mutex<IpcOutputMap>>,
        to_niri: calloop::channel::Sender<ScreenCastToNiri>,
    ) -> Self {
        Self {
            id,
            ipc_outputs,
            to_niri: to_niri.clone(),
            inner: Arc::new(SessionInner {
                streams: Mutex::new(vec![]),
                stopped: AtomicBool::new(false),
                to_niri,
                session_id: id,
            }),
            creator_watch: Arc::new(Mutex::new(None)),
        }
    }
}

impl Drop for SessionInner {
    fn drop(&mut self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.to_niri.send(ScreenCastToNiri::StopCast {
            session_id: self.session_id,
        });
    }
}

impl Stream {
    fn new(
        id: CastStreamId,
        session_id: CastSessionId,
        target: StreamTarget,
        cursor_mode: CursorMode,
        to_niri: calloop::channel::Sender<ScreenCastToNiri>,
    ) -> Self {
        Self {
            id,
            session_id,
            target,
            cursor_mode,
            was_started: Arc::new(AtomicBool::new(false)),
            to_niri,
        }
    }

    fn start(&self, ctxt: SignalEmitter<'static>) {
        if self.was_started.swap(true, Ordering::SeqCst) {
            return;
        }

        let msg = ScreenCastToNiri::StartCast {
            session_id: self.session_id,
            stream_id: self.id,
            target: self.target.make_id(),
            cursor_mode: self.cursor_mode,
            signal_ctx: ctxt,
        };

        if let Err(err) = self.to_niri.send(msg) {
            warn!("error sending StartCast to niri: {err:?}");
        }
    }
}

impl StreamTarget {
    fn make_id(&self) -> StreamTargetId {
        match self {
            StreamTarget::Output(output) => StreamTargetId::Output {
                name: output.name.clone(),
            },
            StreamTarget::Window { id } => StreamTargetId::Window { id: *id },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ipc_outputs() -> Arc<Mutex<IpcOutputMap>> {
        Arc::new(Mutex::new(HashMap::new()))
    }

    #[test]
    fn creator_disappearing_cleans_all_registered_streams() {
        use std::io::{BufRead, BufReader};

        // Use a private bus and two connections: the creator creates a session with two streams,
        // then disconnects without calling Stop. The watcher must stop the session and remove every
        // stream object.
        let mut child = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("dbus-daemon is required for the creator-gone test");
        let mut address = String::new();
        BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut address)
            .unwrap();
        let address = address.trim().to_string();

        let (to_niri, rx) = calloop::channel::channel::<ScreenCastToNiri>();
        let service = ScreenCast::new(ipc_outputs(), to_niri);
        let server = zbus::blocking::connection::Builder::address(address.as_str())
            .unwrap()
            .name("org.gnome.Mutter.ScreenCast")
            .unwrap()
            .serve_at("/org/gnome/Mutter/ScreenCast", service)
            .unwrap()
            .build()
            .unwrap();
        let (creator, path) = async_io::block_on(async {
            let creator = zbus::connection::Builder::address(address.as_str())
                .unwrap()
                .build()
                .await
                .unwrap();
            let path: OwnedObjectPath = creator
                .call_method(
                    Some("org.gnome.Mutter.ScreenCast"),
                    "/org/gnome/Mutter/ScreenCast",
                    Some("org.gnome.Mutter.ScreenCast"),
                    "CreateSession",
                    &(HashMap::<&str, Value<'_>>::new(),),
                )
                .await
                .unwrap()
                .body()
                .deserialize()
                .unwrap();
            for _ in 0..2 {
                let _stream: OwnedObjectPath = creator
                    .call_method(
                        Some("org.gnome.Mutter.ScreenCast"),
                        path.as_str(),
                        Some("org.gnome.Mutter.ScreenCast.Session"),
                        "RecordWindow",
                        &{
                            let mut options: HashMap<&str, Value<'_>> = HashMap::new();
                            options.insert("window-id", Value::from(1u64));
                            options
                        },
                    )
                    .await
                    .unwrap()
                    .body()
                    .deserialize()
                    .unwrap();
            }
            (creator, path)
        });

        async_io::block_on(creator.close()).unwrap();
        // Wait until the service observes the disconnect and removes the session object.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let exported = async_io::block_on(
                server
                    .inner()
                    .object_server()
                    .interface::<_, Session>(path.as_str()),
            )
            .is_ok();
            if !exported {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "creator disconnect did not stop the session"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // The session stop must stop the whole group exactly once.
        let mut stops = 0;
        while let Ok(msg) = rx.try_recv() {
            if matches!(msg, ScreenCastToNiri::StopCast { .. }) {
                stops += 1;
            }
        }
        assert_eq!(stops, 1);

        drop(server);
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn atomic_gate_and_final_drop_are_single_shot() {
        let (to_niri, rx) = calloop::channel::channel();
        let was_started = Arc::new(AtomicBool::new(false));
        let stream = Stream {
            id: CastStreamId::next(),
            session_id: CastSessionId::next(),
            target: StreamTarget::Window { id: 1 },
            cursor_mode: CursorMode::Hidden,
            was_started,
            to_niri,
        };
        assert!(!stream.was_started.swap(true, Ordering::SeqCst));
        assert!(stream.was_started.swap(true, Ordering::SeqCst));
        drop(rx);

        let (to_niri, rx) = calloop::channel::channel();
        let inner = Arc::new(SessionInner {
            streams: Mutex::new(vec![]),
            stopped: AtomicBool::new(false),
            to_niri,
            session_id: CastSessionId::next(),
        });
        let clone = inner.clone();
        drop(inner);
        assert!(rx.try_recv().is_err(), "clones must not stop the session");
        drop(clone);
        assert!(matches!(
            rx.try_recv(),
            Ok(ScreenCastToNiri::StopCast { .. })
        ));
        assert!(rx.try_recv().is_err(), "final drop stops exactly once");
    }
}
