mod dispatch;
#[cfg(feature = "picker")]
mod pick;
mod request;
mod shared;

pub use shared::SharedScreenCast;

#[cfg(test)]
mod lifecycle_tests;

use std::collections::HashMap;
use std::sync::Arc;

use futures_util::StreamExt;
#[cfg(feature = "picker")]
pub use pick::{run_picker_process, run_remote_confirm_process, PickerChoice as DebugPickerChoice};
use request::Request;
use tokio::sync::{watch, Mutex};
use zbus::zvariant::{Array, ObjectPath, OwnedValue, Signature, Value};
use zbus::{fdo, interface, Connection};

use crate::niri_ipc;

const MUTTER_SCREENCAST_DEST: &str = "org.gnome.Mutter.ScreenCast";
const MUTTER_SCREENCAST_PATH: &str = "/org/gnome/Mutter/ScreenCast";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureState {
    Created,
    Starting,
    Started,
}

struct ScreenCastInterface {
    dynamic_cast: bool,
    auto_select_monitor: bool,
    state: Arc<Mutex<HashMap<String, CaptureSession>>>,
    conn: Connection,
    operations: Mutex<()>,
    /// Sessions shared with the RemoteDesktop interface.
    shared: SharedScreenCast,
    #[cfg(feature = "picker")]
    picker: Arc<PickerCoordinator>,
}

struct CaptureSession {
    state: CaptureState,
    closed: watch::Sender<bool>,
    niri_session_path: Option<String>,
    niri_stream_path: Option<String>,
    cursor_mode: u32,
    target: Option<CaptureTarget>,
    node_id: u32,
}

#[derive(Clone)]
struct SessionHandler {
    state: Arc<Mutex<HashMap<String, CaptureSession>>>,
    session_id: String,
    conn: Connection,
    /// Shared with RemoteDesktop so closing a session tears down both halves.
    shared: SharedScreenCast,
    #[cfg(feature = "picker")]
    picker: Arc<PickerCoordinator>,
}

/// Tracks picker child processes by portal session so unrelated capture requests
/// cannot reuse, replace, or cancel one another's consent UI.
#[cfg(feature = "picker")]
struct PickerCoordinator {
    children: std::sync::Mutex<HashMap<String, pick::PickerChildSlot>>,
}

#[cfg(feature = "picker")]
impl PickerCoordinator {
    fn new() -> Self {
        Self {
            children: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn begin(&self, session_id: &str) -> pick::PickerChildSlot {
        let slot = Arc::new(std::sync::Mutex::new(pick::PickerChild::default()));
        let old = self
            .children
            .lock()
            .ok()
            .and_then(|mut children| children.insert(session_id.to_string(), slot.clone()));
        if let Some(old) = old {
            pick::kill_slotted_picker(&old);
        }
        slot
    }

    fn finish(&self, session_id: &str, slot: &pick::PickerChildSlot) {
        if let Ok(mut children) = self.children.lock() {
            let is_current = children
                .get(session_id)
                .is_some_and(|current| Arc::ptr_eq(current, slot));
            if is_current {
                children.remove(session_id);
            }
        }
    }

    fn cancel(&self, session_id: &str) {
        let slot = self
            .children
            .lock()
            .ok()
            .and_then(|mut children| children.remove(session_id));
        if let Some(slot) = slot {
            pick::kill_slotted_picker(&slot);
        }
    }
}

/// Exports ScreenCast alone, with its own session table.
///
/// Used by the standalone tests; the real service registers both interfaces through
/// [`register_with`] so they share one table.
pub async fn register(conn: &Connection) -> zbus::Result<()> {
    let shared = SharedScreenCast::new(crate::session::SessionTable::new(), conn.clone());
    register_with(conn, shared).await
}

/// Exports ScreenCast sharing the table and compositor bridge the caller already owns.
pub async fn register_with(conn: &Connection, shared: SharedScreenCast) -> zbus::Result<()> {
    conn.object_server()
        .at(
            "/org/freedesktop/portal/desktop",
            dispatch::OrderedScreenCast::new(ScreenCastInterface::new(conn.clone(), shared)),
        )
        .await?;
    Ok(())
}

impl ScreenCastInterface {
    fn new(conn: Connection, shared: SharedScreenCast) -> Self {
        Self {
            dynamic_cast: std::env::var("NIRI_SCREENSHARE_DYNAMIC_CAST").is_ok_and(|v| v == "1"),
            auto_select_monitor: std::env::var("NIRI_SCREENSHARE_DYNAMIC_CAST_AUTO_SELECT_MONITOR")
                .is_ok_and(|v| v == "1"),
            state: Arc::new(Mutex::new(HashMap::new())),
            conn,
            operations: Mutex::new(()),
            shared,
            #[cfg(feature = "picker")]
            picker: Arc::new(PickerCoordinator::new()),
        }
    }

    fn session_handler(&self, session_id: &str) -> SessionHandler {
        SessionHandler {
            state: self.state.clone(),
            session_id: session_id.to_string(),
            conn: self.conn.clone(),
            shared: self.shared.clone(),
            #[cfg(feature = "picker")]
            picker: self.picker.clone(),
        }
    }
}

impl SessionHandler {
    async fn terminate(&self, compositor_closed: bool) {
        // Removing the state elects a single closer, including when the client
        // and compositor end the session concurrently.
        let Some(session) = self.state.lock().await.remove(&self.session_id) else {
            return;
        };
        session.closed.send_replace(true);

        // Removing the shared record is the single point that elects a closer across both
        // interfaces: whichever path removes it here also ends the compositor-side lease, so a
        // remote session cannot outlive its portal session and a cast cannot leave a lease behind.
        if self.shared.table.remove(&self.session_id).await.is_some() {
            self.shared.end_session(&self.session_id).await;
        }
        #[cfg(feature = "picker")]
        self.picker.cancel(&self.session_id);

        if compositor_closed {
            match zbus::object_server::SignalEmitter::new(&self.conn, self.session_id.as_str()) {
                Ok(emitter) => {
                    if let Err(e) = Self::closed(&emitter).await {
                        tracing::warn!("failed to emit Session.Closed: {e}");
                    }
                }
                Err(e) => tracing::warn!("invalid session signal path: {e}"),
            }
        } else if let Some(path) = session.niri_session_path.as_deref() {
            stop_niri_session(&self.conn, path).await;
        }

        if let Err(e) = self
            .conn
            .object_server()
            .remove::<SessionHandler, _>(self.session_id.as_str())
            .await
        {
            tracing::debug!("failed to unregister session {}: {e}", self.session_id);
        }
    }
}

/// A `Session` object owned by the shared table rather than by one interface.
///
/// Used for sessions created through RemoteDesktop, whose lifecycle is shared with ScreenCast.
pub struct SessionObject {
    session_id: String,
    shared: SharedScreenCast,
}

impl SessionObject {
    pub fn new(session_id: String, shared: SharedScreenCast) -> Self {
        Self { session_id, shared }
    }
}

#[interface(name = "org.freedesktop.impl.portal.Session")]
impl SessionObject {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }

    async fn close(&self) {
        tracing::info!("Session.Close: session={}", self.session_id);
        if self.shared.table.remove(&self.session_id).await.is_some() {
            self.shared.end_session(&self.session_id).await;
        }
        if let Err(err) = self
            .shared
            .conn
            .object_server()
            .remove::<SessionObject, _>(self.session_id.as_str())
            .await
        {
            tracing::debug!("failed to unregister session {}: {err}", self.session_id);
        }
    }

    #[zbus(signal)]
    async fn closed(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;
}

#[interface(name = "org.freedesktop.impl.portal.Session")]
impl SessionHandler {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }

    async fn close(&self) -> fdo::Result<()> {
        tracing::info!("Session.Close: session={}", self.session_id);
        self.terminate(false).await;
        Ok(())
    }

    #[zbus(signal)]
    async fn closed(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;
}

#[interface(name = "org.freedesktop.impl.portal.ScreenCast")]
impl ScreenCastInterface {
    // Version 5 adds `mapping_id` on streams, which riri needs to pair a stream with its EIS
    // region. Versions 4's persistence options are accepted and ignored: every request
    // re-authorizes, and we always answer with `persist_mode = 0` and no restore token, so a
    // client cannot silently resume a session the user has since revoked.
    #[zbus(property, name = "version")]
    fn version_prop(&self) -> u32 {
        5
    }

    #[zbus(property)]
    fn available_source_types(&self) -> u32 {
        // 1 = monitor, 2 = window, 4 = virtual. The virtual bit is only advertised when riri can
        // actually create a private screen for this session (a tty or headless compositor with the
        // remote channel present), never as a promise we cannot keep.
        let mut types = if self.dynamic_cast { 2 } else { 3 };
        if self.shared.can_create_virtual() {
            types |= 4;
        }
        types
    }

    #[zbus(property)]
    fn available_cursor_modes(&self) -> u32 {
        1 | 2 | 4
    }

    async fn create_session(
        &self,
        handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        _app_id: &str,
        _options: HashMap<String, OwnedValue>,
    ) -> fdo::Result<(u32, HashMap<String, OwnedValue>)> {
        tracing::info!("CreateSession: session={}", session_handle);
        let request = Request::pending(&self.conn, handle).await?;
        let _operation = self.operations.lock().await;
        let handler = self.session_handler(session_handle.as_str());
        let sender = self
            .shared
            .sender_for_session(session_handle.as_str())
            .await;
        let result = async {
            let mut sessions = self.state.lock().await;
            if !self
                .conn
                .object_server()
                .at(session_handle.clone(), handler.clone())
                .await
                .map_err(|e| fdo::Error::Failed(format!("register session: {e}")))?
            {
                return Err(fdo::Error::Failed("session path already registered".into()));
            }
            sessions.insert(
                session_handle.to_string(),
                CaptureSession {
                    state: CaptureState::Created,
                    closed: watch::channel(false).0,
                    niri_session_path: None,
                    niri_stream_path: None,
                    // XDG ScreenCast defaults cursor_mode to Hidden.
                    cursor_mode: 0,
                    target: None,
                    node_id: 0,
                },
            );
            // Mirror into the shared table so RemoteDesktop can find this session and so a
            // RemoteDesktop-created session can be selected here. Both interfaces operate on the
            // same entry.
            if !self.shared.table.contains(session_handle.as_str()).await {
                self.shared
                    .table
                    .insert(
                        session_handle.to_string(),
                        crate::session::PortalSession::new(
                            crate::session::SessionKind::Cast,
                            _app_id,
                            &sender,
                        ),
                    )
                    .await;
            }
            Ok((0, HashMap::new()))
        }
        .await;
        if request.finish().await {
            if result.is_ok() {
                handler.terminate(false).await;
            }
            return Ok((1, HashMap::new()));
        }
        result
    }

    async fn select_sources(
        &self,
        request_handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        _app_id: &str,
        options: HashMap<String, OwnedValue>,
    ) -> fdo::Result<(u32, HashMap<String, OwnedValue>)> {
        tracing::info!("SelectSources: session={}", session_handle);
        let request = Request::pending(&self.conn, request_handle).await?;
        let _operation = self.operations.lock().await;
        let result = async {
            // The remote desktop specification uses the same `types` key for the virtual source
            // bit, so accept 4 here as well instead of rejecting the request outright.
            let requested_types = normalize_source_types_wide(
                options.get("types").and_then(value_u32),
            )
            .ok_or_else(|| fdo::Error::InvalidArgs("no supported source type requested".into()))?;
            let cursor_niri = portal_cursor_to_niri(options.get("cursor_mode").and_then(value_u32));
            let wants_virtual = requested_types & 4 != 0;

            #[cfg(feature = "picker")]
            let mut session_closed;
            {
                let mut state = self.state.lock().await;
                let session = state.get_mut(session_handle.as_str()).ok_or_else(|| {
                    fdo::Error::Failed(format!("session {} not found", session_handle))
                })?;
                if session.state != CaptureState::Created {
                    return Err(fdo::Error::Failed(
                        "cannot select sources after Start".into(),
                    ));
                }
                session.cursor_mode = cursor_niri;
                session.target = None;
                if self.dynamic_cast {
                    if requested_types & 2 == 0 {
                        return Ok((2, HashMap::new()));
                    }
                    session.target = Some(CaptureTarget::Dynamic);
                    return Ok((0, select_sources_results(self.available_source_types())));
                }

                // A remote-control session only caches what it wants; the single authorization
                // happens in RemoteDesktop.Start, where the user sees the whole scope at once.
                let is_remote = self
                    .shared
                    .table
                    .get(session_handle.as_str())
                    .await
                    .is_some_and(|record| record.kind == crate::session::SessionKind::Remote);
                if is_remote {
                    if wants_virtual && !self.shared.can_create_virtual() {
                        return Err(fdo::Error::Failed(
                            "this compositor cannot create a private screen".into(),
                        ));
                    }
                    self.shared
                        .table
                        .update(session_handle.as_str(), |record| {
                            record.source = Some(if wants_virtual {
                                crate::session::SourceKind::Virtual
                            } else {
                                // Monitor names are resolved at Start; the picker runs once,
                                // together with the device authorization.
                                crate::session::SourceKind::Monitor(String::new())
                            });
                        })
                        .await;
                    return Ok((0, select_sources_results(self.available_source_types())));
                }

                if wants_virtual {
                    // A plain ScreenCast asking for a private screen still needs the user's
                    // explicit consent, so it takes the picker path below rather than being
                    // granted here.
                    self.shared
                        .table
                        .update(session_handle.as_str(), |record| {
                            record.source = Some(crate::session::SourceKind::Virtual);
                        })
                        .await;
                }
                #[cfg(feature = "picker")]
                {
                    session_closed = session.closed.subscribe();
                }
            }

            #[cfg(feature = "picker")]
            if std::env::var("NIRI_SCREENSHARE_NO_PICKER").is_err() {
                let outputs = if requested_types & 1 != 0 {
                    match niri_ipc::list_outputs() {
                        Ok(outputs) => outputs,
                        Err(e) => {
                            tracing::error!("list_outputs failed: {e}");
                            Vec::new()
                        }
                    }
                } else {
                    Vec::new()
                };
                let windows = if requested_types & 2 != 0 {
                    match niri_ipc::list_windows() {
                        Ok(windows) => windows,
                        Err(e) => {
                            tracing::error!("list_windows failed: {e}");
                            Vec::new()
                        }
                    }
                } else {
                    Vec::new()
                };

                if outputs.is_empty() && windows.is_empty() {
                    tracing::warn!("SelectSources: no requested capture targets available");
                    return Ok((2, HashMap::new()));
                }

                tracing::info!(
                    "picker targets: {} display(s), {} window(s)",
                    outputs.len(),
                    windows.len()
                );

                let session_id = session_handle.to_string();
                let child_slot = self.picker.begin(&session_id);
                let slot_for_task = child_slot.clone();
                let mut picker_task = tokio::task::spawn_blocking(move || {
                    pick::show_picker_cancellable(&outputs, &windows, slot_for_task)
                });
                let joined = tokio::select! {
                    biased;
                    _ = request.cancelled() => {
                        pick::kill_slotted_picker(&child_slot);
                        picker_task.await
                    }
                    _ = wait_for_session_close(&mut session_closed) => {
                        pick::kill_slotted_picker(&child_slot);
                        picker_task.await
                    }
                    result = &mut picker_task => result,
                };
                self.picker.finish(&session_id, &child_slot);

                let choice =
                    joined.map_err(|e| fdo::Error::Failed(format!("picker task failed: {e}")))?;

                let mut state = self.state.lock().await;
                let Some(session) = state.get_mut(session_handle.as_str()) else {
                    // Session.Close can legitimately race with the picker.
                    return Ok((1, HashMap::new()));
                };

                session.target = Some(match choice {
                    Some(pick::PickerChoice::Monitor(name)) => CaptureTarget::Monitor(name),
                    Some(pick::PickerChoice::Window(id)) => CaptureTarget::Window(id),
                    // The approval dialog belongs to the remote-control path and is never
                    // produced by the source picker, so treat it as a cancellation here rather
                    // than selecting something the user did not pick.
                    Some(pick::PickerChoice::ApproveRemote) | None => {
                        tracing::info!("SelectSources: user cancelled");
                        return Ok((1, HashMap::new()));
                    }
                });

                tracing::info!(cursor = cursor_niri, target = ?session.target);

                return Ok((0, select_sources_results(self.available_source_types())));
            }

            // Pickerless builds are intentionally conservative: they can auto-pick
            // a monitor but will not silently choose an arbitrary window.
            if requested_types & 1 == 0 {
                tracing::warn!("pickerless mode cannot satisfy a window-only request");
                return Ok((2, HashMap::new()));
            }

            let output_name = niri_ipc::focused_output_name().ok().or_else(|| {
                niri_ipc::list_outputs()
                    .ok()?
                    .into_iter()
                    .next()
                    .map(|o| o.name)
            });
            let Some(output_name) = output_name else {
                return Ok((2, HashMap::new()));
            };

            let mut state = self.state.lock().await;
            let session = state.get_mut(session_handle.as_str()).ok_or_else(|| {
                fdo::Error::Failed(format!("session {} not found", session_handle))
            })?;
            session.target = Some(CaptureTarget::Monitor(output_name));

            tracing::info!(cursor = cursor_niri, target = ?session.target);

            Ok((0, select_sources_results(self.available_source_types())))
        }
        .await;
        if request.finish().await {
            return Ok((1, HashMap::new()));
        }
        result
    }

    async fn start(
        &self,
        request_handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        _app_id: &str,
        _parent_window: &str,
        _options: HashMap<String, OwnedValue>,
    ) -> fdo::Result<(u32, HashMap<String, OwnedValue>)> {
        tracing::info!("Start: session={}", session_handle);

        // A RemoteDesktop session must be started through RemoteDesktop.Start, which is where the
        // single authorization for devices happens. Starting it here would capture without ever
        // asking about input.
        if self
            .shared
            .table
            .get(session_handle.as_str())
            .await
            .is_some_and(|record| record.kind == crate::session::SessionKind::Remote)
        {
            return Err(fdo::Error::Failed(
                "remote sessions are started through RemoteDesktop.Start".into(),
            ));
        }
        let request = Request::pending(&self.conn, request_handle).await?;
        let _operation = self.operations.lock().await;
        let handler = self.session_handler(session_handle.as_str());
        let result = async {
            let conn = &self.conn;
            let (target, cursor_mode, mut session_closed) = {
                let mut sessions = self.state.lock().await;
                let session = sessions.get_mut(session_handle.as_str()).ok_or_else(|| {
                    fdo::Error::Failed(format!("session {} not found", session_handle))
                })?;
                let target = session
                    .target
                    .clone()
                    .ok_or_else(|| fdo::Error::Failed("no source selected".into()))?;

                match session.state {
                    CaptureState::Created => session.state = CaptureState::Starting,
                    CaptureState::Starting => {
                        return Err(fdo::Error::Failed("session is already starting".into()))
                    }
                    CaptureState::Started => {
                        return Err(fdo::Error::Failed("session already started".into()))
                    }
                }

                (target, session.cursor_mode, session.closed.subscribe())
            };
            // A dynamic stream can wait indefinitely for user selection. Other
            // sessions must remain usable while this one is starting.
            drop(_operation);

            let attempt = start_capture(
                conn,
                &target,
                cursor_mode,
                self.auto_select_monitor,
                &request,
                &mut session_closed,
            )
            .await;

            let StartedCapture {
                session_path: niri_session,
                stream_path: niri_stream,
                node_id,
                size,
                mut closed,
            } = match attempt {
                Ok(Some(value)) => value,
                Ok(None) => {
                    handler.terminate(false).await;
                    return Ok((1, HashMap::new()));
                }
                Err(e) => {
                    if let Some(session) = self.state.lock().await.get_mut(session_handle.as_str())
                    {
                        if session.state == CaptureState::Starting {
                            session.state = CaptureState::Created;
                        }
                    }
                    return Err(fdo::Error::Failed(format!("start: {e}")));
                }
            };

            let committed = {
                let mut sessions = self.state.lock().await;
                if let Some(session) = sessions.get_mut(session_handle.as_str()) {
                    if session.state == CaptureState::Starting {
                        session.state = CaptureState::Started;
                        session.niri_session_path = Some(niri_session.clone());
                        session.niri_stream_path = Some(niri_stream);
                        session.node_id = node_id;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };

            if !committed {
                stop_niri_session(conn, &niri_session).await;
                return Err(fdo::Error::Failed("session closed while starting".into()));
            }

            let monitor = handler.clone();
            tokio::spawn(async move {
                tokio::select! {
                    biased;
                    _ = wait_for_session_close(&mut session_closed) => {}
                    _ = closed.next() => monitor.terminate(true).await,
                }
            });

            tracing::info!("node={} size={:?} target={:?}", node_id, size, target);

            let mut results = HashMap::new();
            // v4 persistence: every request re-authorizes, so we never hand out a restore token and
            // always report that nothing may be persisted.
            results.insert(
                "persist_mode".into(),
                Value::from(0u32).try_to_owned().unwrap(),
            );
            let mut stream_properties: HashMap<String, Value<'_>> = HashMap::new();
            stream_properties.insert(
                "source_type".into(),
                Value::from(if matches!(target, CaptureTarget::Monitor(_)) {
                    1u32
                } else {
                    2u32
                }),
            );
            if let Some((width, height)) = size {
                stream_properties.insert("size".into(), Value::from((width as i32, height as i32)));
            }

            let stream_value: Value<'_> = (node_id, stream_properties).into();
            let mut streams = Array::new(&Signature::from_bytes(b"(ua{sv})").unwrap());
            streams.append(stream_value).unwrap();
            results.insert(
                "streams".into(),
                Value::Array(streams).try_to_owned().unwrap(),
            );
            Ok((0, results))
        }
        .await;
        if request.finish().await {
            handler.terminate(false).await;
            return Ok((1, HashMap::new()));
        }
        result
    }
}

/// Records one screen and returns its PipeWire node.
///
/// This is the entry point a remote session uses after the compositor granted it a private screen:
/// it goes through the same Mutter-compatible ScreenCast session that a plain cast uses, so there
/// is one capture implementation rather than two.
pub async fn start_recording(
    output: &str,
    request_handle: &str,
    _devices: u32,
) -> Result<crate::screencast::shared::Capture, String> {
    let conn = zbus_connection().await.map_err(|err| err.to_string())?;
    let request = Request::pending(
        &conn,
        ObjectPath::try_from(request_handle).map_err(|err| err.to_string())?,
    )
    .await
    .map_err(|err| err.to_string())?;

    let niri_session = create_niri_session(&conn)
        .await
        .map_err(|err| format!("compositor session: {err}"))?;

    // The output name comes from the compositor's own grant, so it is the exact screen the user
    // approved. An empty name means "the output the compositor created for this session" and is
    // resolved from its virtual-output list.
    let monitor = if output.is_empty() {
        resolve_virtual_monitor().await?
    } else {
        output.to_owned()
    };

    let size = get_output_size(&monitor);

    let stream = match record_niri_monitor(&conn, &niri_session, &monitor, 0).await {
        Ok(stream) => stream,
        Err(err) => {
            stop_niri_session(&conn, &niri_session).await;
            return Err(format!("record monitor: {err}"));
        }
    };

    let node_id = match start_and_get_node_id(&conn, &niri_session, &stream, false, false).await {
        Ok(node_id) => node_id,
        Err(err) => {
            stop_niri_session(&conn, &niri_session).await;
            return Err(format!("start stream: {err}"));
        }
    };

    request.finish().await;
    Ok(crate::screencast::shared::Capture { node_id, size })
}

/// Name of the virtual output a remote session is supposed to record.
async fn resolve_virtual_monitor() -> Result<String, String> {
    let outputs = tokio::task::spawn_blocking(niri_ipc::list_outputs)
        .await
        .map_err(|err| err.to_string())?
        .map_err(|err| err.to_string())?;

    outputs
        .into_iter()
        .find(|output| output.name.starts_with("riri-remote-"))
        .map(|output| output.name)
        .ok_or_else(|| "the compositor did not create a private screen".to_owned())
}

async fn zbus_connection() -> Result<Connection, zbus::Error> {
    Connection::session().await
}

fn value_u32(v: &OwnedValue) -> Option<u32> {
    let value: &Value<'_> = v;
    match value {
        Value::U32(value) => Some(*value),
        _ => None,
    }
}

/// Source types including the virtual bit (4).
///
/// The virtual bit only exists for remote sessions; a plain ScreenCast asking for it is still told
/// about it here so the refusal comes from the consent step rather than from a parse error.
fn normalize_source_types_wide(value: Option<u32>) -> Option<u32> {
    let supported = value.unwrap_or(1) & 7;
    (supported != 0).then_some(supported)
}

// Portal: 1=Hidden, 2=Embedded, 4=Metadata.
// Mutter/niri: 0=Hidden, 1=Embedded, 2=Metadata.
fn portal_cursor_to_niri(value: Option<u32>) -> u32 {
    match value {
        Some(2) => 1,
        Some(4) => 2,
        // Hidden is the protocol default, including for absent/invalid values.
        _ => 0,
    }
}

fn select_sources_results(source_types: u32) -> HashMap<String, OwnedValue> {
    let mut results = HashMap::new();
    results.insert(
        "available_source_types".into(),
        OwnedValue::from(source_types),
    );
    results.insert("available_cursor_modes".into(), OwnedValue::from(7u32));
    results
}

async fn wait_for_session_close(receiver: &mut watch::Receiver<bool>) {
    let _ = receiver.wait_for(|closed| *closed).await;
}

struct StartedCapture {
    session_path: String,
    stream_path: String,
    node_id: u32,
    size: Option<(u32, u32)>,
    closed: zbus::proxy::SignalStream<'static>,
}

#[derive(Debug, Clone)]
enum CaptureTarget {
    Monitor(String),
    #[cfg_attr(not(feature = "picker"), expect(dead_code))]
    Window(u64),
    Dynamic,
}

async fn start_capture(
    conn: &Connection,
    target: &CaptureTarget,
    cursor_mode: u32,
    auto_select_monitor: bool,
    request: &Request,
    session_closed: &mut watch::Receiver<bool>,
) -> anyhow::Result<Option<StartedCapture>> {
    let niri_session = create_niri_session(conn).await?;

    let attempt = async {
        // Subscribe before Start: a short-lived window may close before the
        // PipeWire node arrives, or immediately after it.
        let proxy = zbus::Proxy::new(
            conn,
            MUTTER_SCREENCAST_DEST,
            niri_session.as_str(),
            "org.gnome.Mutter.ScreenCast.Session",
        )
        .await?;
        let mut closed = proxy.receive_signal("Closed").await?;
        let capture = async {
            let (stream, size) = match target {
                CaptureTarget::Dynamic => {
                    let id = dynamic_cast_window(conn).await?;
                    let stream = record_niri_window(conn, &niri_session, id, cursor_mode).await?;
                    (stream, None)
                }
                CaptureTarget::Window(window_id) => {
                    let stream =
                        record_niri_window(conn, &niri_session, *window_id, cursor_mode).await?;
                    (stream, get_window_size(*window_id))
                }
                CaptureTarget::Monitor(output_name) => {
                    let stream =
                        record_niri_monitor(conn, &niri_session, output_name, cursor_mode).await?;
                    (stream, get_output_size(output_name))
                }
            };

            let node_id = start_and_get_node_id(
                conn,
                &niri_session,
                &stream,
                matches!(target, CaptureTarget::Dynamic),
                auto_select_monitor,
            )
            .await?;
            Ok::<_, anyhow::Error>((stream, node_id, size))
        };
        tokio::select! {
            biased;
            _ = request.cancelled() => Ok(None),
            _ = wait_for_session_close(session_closed) => Ok(None),
            _ = closed.next() => anyhow::bail!("compositor session closed while starting"),
            result = capture => {
                let (stream_path, node_id, size) = result?;
                Ok(Some(StartedCapture {
                    session_path: niri_session.clone(),
                    stream_path,
                    node_id,
                    size,
                    closed,
                }))
            }
        }
    }
    .await;

    if !matches!(attempt, Ok(Some(_))) {
        stop_niri_session(conn, &niri_session).await;
    }
    attempt
}

async fn stop_niri_session(conn: &Connection, session_path: &str) {
    if let Err(e) = conn
        .call_method(
            Some(MUTTER_SCREENCAST_DEST),
            session_path,
            Some("org.gnome.Mutter.ScreenCast.Session"),
            "Stop",
            &(),
        )
        .await
    {
        tracing::debug!("failed to stop screencast session {session_path}: {e}");
    }
}

async fn create_niri_session(conn: &Connection) -> anyhow::Result<String> {
    let msg = conn
        .call_method(
            Some(MUTTER_SCREENCAST_DEST),
            MUTTER_SCREENCAST_PATH,
            Some("org.gnome.Mutter.ScreenCast"),
            "CreateSession",
            &HashMap::<&str, OwnedValue>::new(),
        )
        .await?;
    let body = msg.body();
    let path: ObjectPath<'_> = body.deserialize()?;
    Ok(path.as_str().to_string())
}

async fn record_niri_monitor(
    conn: &Connection,
    session_path: &str,
    monitor: &str,
    cursor_mode: u32,
) -> anyhow::Result<String> {
    let mut options: HashMap<&str, OwnedValue> = HashMap::new();
    options.insert("cursor-mode", OwnedValue::from(cursor_mode));
    let msg = conn
        .call_method(
            Some(MUTTER_SCREENCAST_DEST),
            session_path,
            Some("org.gnome.Mutter.ScreenCast.Session"),
            "RecordMonitor",
            &(monitor, options),
        )
        .await?;
    let body = msg.body();
    let path: ObjectPath<'_> = body.deserialize()?;
    Ok(path.as_str().to_string())
}

async fn record_niri_window(
    conn: &Connection,
    session_path: &str,
    window_id: u64,
    cursor_mode: u32,
) -> anyhow::Result<String> {
    let mut options: HashMap<&str, OwnedValue> = HashMap::new();
    options.insert("cursor-mode", OwnedValue::from(cursor_mode));
    options.insert("window-id", OwnedValue::from(window_id));
    let msg = conn
        .call_method(
            Some(MUTTER_SCREENCAST_DEST),
            session_path,
            Some("org.gnome.Mutter.ScreenCast.Session"),
            "RecordWindow",
            &options,
        )
        .await?;
    let body = msg.body();
    let path: ObjectPath<'_> = body.deserialize()?;
    Ok(path.as_str().to_string())
}

async fn dynamic_cast_window(conn: &Connection) -> anyhow::Result<u64> {
    let reply = conn
        .call_method(
            Some("org.gnome.Shell.Introspect"),
            "/org/gnome/Shell/Introspect",
            Some("org.gnome.Shell.Introspect"),
            "GetWindows",
            &(),
        )
        .await?;
    let windows: HashMap<u64, HashMap<String, OwnedValue>> = reply.body().deserialize()?;
    let mut matches = windows.into_iter().filter_map(|(id, props)| {
        let title = props.get("title").and_then(|v| <&str>::try_from(v).ok());
        let app_id = props.get("app-id").and_then(|v| <&str>::try_from(v).ok());
        (title == Some("niri Dynamic Cast Target") && app_id == Some("rs.bxt.niri.desktop"))
            .then_some(id)
    });
    let id = matches
        .next()
        .ok_or_else(|| anyhow::anyhow!("Niri Dynamic Cast Target is unavailable"))?;
    anyhow::ensure!(
        matches.next().is_none(),
        "ambiguous Niri Dynamic Cast Target"
    );
    Ok(id)
}

async fn start_and_get_node_id(
    conn: &Connection,
    session_path: &str,
    stream_path: &str,
    dynamic_cast: bool,
    auto_select_monitor: bool,
) -> anyhow::Result<u32> {
    use futures_util::StreamExt;
    use tokio::time::timeout;
    use zbus::proxy::Proxy;

    let proxy = Proxy::new(
        conn,
        MUTTER_SCREENCAST_DEST,
        stream_path,
        "org.gnome.Mutter.ScreenCast.Stream",
    )
    .await?;
    let mut signal = proxy.receive_signal("PipeWireStreamAdded").await?;

    conn.call_method(
        Some(MUTTER_SCREENCAST_DEST),
        session_path,
        Some("org.gnome.Mutter.ScreenCast.Session"),
        "Start",
        &(),
    )
    .await?;

    if dynamic_cast && auto_select_monitor {
        // Start queues the pending cast before returning. Niri runs IPC actions
        // at idle, after queued compositor events, so selection must follow Start.
        timeout(
            std::time::Duration::from_secs(10),
            niri_ipc::set_dynamic_cast_monitor(),
        )
        .await
        .map_err(|_| anyhow::anyhow!("timeout selecting the dynamic cast monitor"))??;
    }

    // Niri does not publish a dynamic stream until the user chooses its first
    // target. The outer capture select still handles request/session closure.
    let node = if dynamic_cast && !auto_select_monitor {
        signal.next().await
    } else {
        timeout(std::time::Duration::from_secs(10), signal.next())
            .await
            .map_err(|_| anyhow::anyhow!("timeout waiting for PipeWire node"))?
    };
    match node {
        Some(msg) => {
            let (node_id,): (u32,) = msg.body().deserialize()?;
            Ok(node_id)
        }
        None => anyhow::bail!("signal stream ended"),
    }
}

fn get_window_size(window_id: u64) -> Option<(u32, u32)> {
    niri_ipc::list_windows()
        .ok()?
        .into_iter()
        .find_map(|window| {
            (window.id == window_id)
                .then(|| positive_size(window.size.width, window.size.height))?
        })
}

fn get_output_size(output_name: &str) -> Option<(u32, u32)> {
    niri_ipc::list_outputs()
        .ok()?
        .into_iter()
        .find_map(|output| {
            (output.name == output_name)
                .then(|| positive_size(output.logical.width, output.logical.height))?
        })
}

fn positive_size(width: i32, height: i32) -> Option<(u32, u32)> {
    if width > 0 && height > 0 {
        Some((width as u32, height as u32))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_types_use_portal_types_option_semantics() {
        assert_eq!(normalize_source_types_wide(None), Some(1));
        assert_eq!(normalize_source_types_wide(Some(1)), Some(1));
        assert_eq!(normalize_source_types_wide(Some(2)), Some(2));
        assert_eq!(normalize_source_types_wide(Some(3)), Some(3));
        assert_eq!(normalize_source_types_wide(Some(0)), None);
        // The wide parser keeps the virtual bit, which the narrow one rejected.
        assert_eq!(normalize_source_types_wide(Some(4)), Some(4));
        assert_eq!(normalize_source_types_wide(Some(5)), Some(5));
        assert_eq!(normalize_source_types_wide(Some(8)), None);
    }

    #[test]
    fn cursor_defaults_to_hidden() {
        assert_eq!(portal_cursor_to_niri(None), 0);
        assert_eq!(portal_cursor_to_niri(Some(1)), 0);
        assert_eq!(portal_cursor_to_niri(Some(2)), 1);
        assert_eq!(portal_cursor_to_niri(Some(4)), 2);
        assert_eq!(portal_cursor_to_niri(Some(99)), 0);
    }

    #[test]
    fn invalid_sizes_are_not_exposed_as_wrapped_u32() {
        assert_eq!(positive_size(1920, 1080), Some((1920, 1080)));
        assert_eq!(positive_size(0, 1080), None);
        assert_eq!(positive_size(-1, 1080), None);
    }
}
