mod dispatch;
#[cfg(feature = "picker")]
mod pick;
mod request;
mod shared;

pub use shared::{MonitorResolver, SharedScreenCast};

#[cfg(test)]
mod lifecycle_tests;

use std::collections::HashMap;
use std::sync::Arc;

use futures_util::StreamExt;
#[cfg(feature = "picker")]
pub use pick::{run_picker_process, run_remote_confirm_process, PickerChoice as DebugPickerChoice};
use request::Request;
use tokio::sync::{watch, Mutex};
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::{fdo, interface, Connection};

use crate::niri_ipc;
use crate::session::CaptureState;

const MUTTER_SCREENCAST_DEST: &str = "org.gnome.Mutter.ScreenCast";
const MUTTER_SCREENCAST_PATH: &str = "/org/gnome/Mutter/ScreenCast";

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
    cursor_mode: u32,
    multiple: bool,
    targets: Vec<CaptureTarget>,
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

/// Exports ScreenCast sharing the table and compositor bridge the caller already owns.
///
/// The real service registers both interfaces through [`crate::remote_desktop::register`],
/// which calls this with the shared table RemoteDesktop also holds.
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
        if let Some(record) = self.shared.table.remove(&self.session_id).await {
            if record.portal_lease && !record.portal_ended {
                self.shared.end_session(&self.session_id).await;
            }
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

    pub(crate) async fn closed_emitter(
        emitter: &zbus::object_server::SignalEmitter<'_>,
    ) -> zbus::Result<()> {
        SessionObject::closed(emitter).await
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
        self.shared.close_remote(&self.session_id, false).await;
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
                    // XDG ScreenCast defaults cursor_mode to Hidden.
                    cursor_mode: 0,
                    multiple: false,
                    targets: Vec::new(),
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
            let wants_virtual = requested_types == 4;
            if requested_types & 4 != 0 && !wants_virtual {
                // A mixed monitor+virtual request cannot satisfy its virtual bit; never
                // silently downgrade it to an ordinary monitor capture.
                return Ok((2, HashMap::new()));
            }
            let multiple = match options.get("multiple") {
                None => false,
                Some(value) => match &**value {
                    Value::Bool(v) => *v,
                    _ => return Err(fdo::Error::InvalidArgs("multiple must be a boolean".into())),
                },
            };
            tracing::info!(
                "SelectSources: kind={:?} types={:#x} multiple={multiple} session={}",
                if self
                    .shared
                    .table
                    .get(session_handle.as_str())
                    .await
                    .is_some_and(|r| r.kind == crate::session::SessionKind::Remote)
                {
                    "remote"
                } else {
                    "cast"
                },
                requested_types,
                session_handle,
            );

            // A RemoteDesktop session lives in the shared table, not in ScreenCast's private
            // capture-state map, so resolve it before touching that map. The source is only a
            // request; the single authorization happens at RemoteDesktop.Start.
            if let Some(record) = self
                .shared
                .table
                .get(session_handle.as_str())
                .await
                .filter(|record| record.kind == crate::session::SessionKind::Remote)
            {
                if record.state != CaptureState::Created {
                    return Err(fdo::Error::Failed(
                        "cannot select sources after Start".into(),
                    ));
                }
                if requested_types == 4 && !self.shared.can_create_virtual() {
                    return Err(fdo::Error::Failed(
                        "this compositor cannot create a private screen".into(),
                    ));
                }
                if requested_types & 1 == 0 {
                    // Remote control has no window source: desktop-wide input must never be
                    // paired with a window-only capture request.
                    return Ok((2, HashMap::new()));
                }
                // Freeze the screen set now, before any confirmation dialog, so a focus change
                // cannot substitute a different monitor for the one the user approved.
                let monitors = self.shared.monitors.clone();
                let targets = if requested_types == 4 {
                    Vec::new()
                } else if multiple {
                    tokio::task::spawn_blocking(move || monitors.list_outputs())
                        .await
                        .map_err(|e| fdo::Error::Failed(format!("niri outputs task: {e}")))?
                        .map_err(|e| fdo::Error::Failed(format!("list outputs: {e}")))?
                        .into_iter()
                        .map(|output| output.name)
                        .collect::<Vec<_>>()
                } else {
                    let name = tokio::task::spawn_blocking(move || {
                        monitors.focused_output().or_else(|_| {
                            monitors
                                .list_outputs()?
                                .into_iter()
                                .next()
                                .map(|output| output.name)
                                .ok_or_else(|| anyhow::anyhow!("no output is available"))
                        })
                    })
                    .await
                    .map_err(|e| fdo::Error::Failed(format!("niri focus task: {e}")))?
                    .map_err(|e| fdo::Error::Failed(e.to_string()))?;
                    vec![name]
                };
                if requested_types != 4 && targets.is_empty() {
                    return Ok((2, HashMap::new()));
                }
                let source = if requested_types == 4 {
                    crate::session::SourceKind::Virtual
                } else {
                    crate::session::SourceKind::Monitor(
                        targets.first().cloned().unwrap_or_default(),
                    )
                };
                self.shared
                    .table
                    .try_update(session_handle.as_str(), |record| {
                        if record.state != CaptureState::Created {
                            return Err(fdo::Error::Failed(
                                "cannot select sources after Start".into(),
                            ));
                        }
                        record.multiple = multiple;
                        record.cursor_mode = cursor_niri;
                        record.sources = targets.clone();
                        record.source = Some(source);
                        if requested_types == 4 {
                            record.requested_size = value_u32_pair(options.get("size"));
                        }
                        Ok(())
                    })
                    .await?;
                tracing::info!(
                    "SelectSources remote: types={:#x} multiple={multiple} screens={}",
                    requested_types,
                    targets.len()
                );
                return Ok((0, select_sources_results(self.available_source_types())));
            }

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
                session.multiple = multiple;
                session.targets.clear();
                if self.dynamic_cast {
                    if requested_types & 2 == 0 {
                        return Ok((2, HashMap::new()));
                    }
                    session.targets.push(CaptureTarget::Dynamic);
                    return Ok((0, select_sources_results(self.available_source_types())));
                }

                if wants_virtual {
                    // A plain ScreenCast has no private-screen authorization path; never fall
                    // back to capturing a physical monitor for a virtual-only request.
                    return Ok((2, HashMap::new()));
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

                let all_outputs: Vec<String> = outputs.iter().map(|o| o.name.clone()).collect();
                let session_id = session_handle.to_string();
                let child_slot = self.picker.begin(&session_id);
                let slot_for_task = child_slot.clone();
                let mut picker_task = tokio::task::spawn_blocking(move || {
                    pick::show_picker_cancellable(
                        &outputs,
                        &windows,
                        multiple && requested_types & 1 != 0,
                        slot_for_task,
                    )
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

                session.targets = match choice {
                    Some(pick::PickerChoice::AllMonitors)
                        if multiple && requested_types & 1 != 0 =>
                    {
                        all_outputs
                            .iter()
                            .map(|name| CaptureTarget::Monitor(name.clone()))
                            .collect()
                    }
                    Some(pick::PickerChoice::AllMonitors) => {
                        tracing::warn!(
                            "SelectSources: rejected All displays without multi-monitor request"
                        );
                        return Ok((2, HashMap::new()));
                    }
                    Some(pick::PickerChoice::Monitor(name)) => {
                        vec![CaptureTarget::Monitor(name)]
                    }
                    Some(pick::PickerChoice::Window(id)) => vec![CaptureTarget::Window(id)],
                    // The approval dialog belongs to the remote-control path and is never
                    // produced by the source picker, so treat it as a cancellation here rather
                    // than selecting something the user did not pick.
                    Some(pick::PickerChoice::ApproveRemote) | None => {
                        tracing::info!("SelectSources: user cancelled");
                        return Ok((1, HashMap::new()));
                    }
                };

                tracing::info!(cursor = cursor_niri, targets = ?session.targets);

                return Ok((0, select_sources_results(self.available_source_types())));
            }

            // Pickerless builds are intentionally conservative: they can auto-pick
            // a monitor but will not silently choose an arbitrary window.
            if requested_types & 1 == 0 {
                tracing::warn!("pickerless mode cannot satisfy a window-only request");
                return Ok((2, HashMap::new()));
            }

            let output_name = self.shared.monitors.focused_output().ok().or_else(|| {
                self.shared
                    .monitors
                    .list_outputs()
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
            session.targets = vec![CaptureTarget::Monitor(output_name)];

            tracing::info!(cursor = cursor_niri, targets = ?session.targets);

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
            let (targets, cursor_mode, mut session_closed) = {
                let mut sessions = self.state.lock().await;
                let session = sessions.get_mut(session_handle.as_str()).ok_or_else(|| {
                    fdo::Error::Failed(format!("session {} not found", session_handle))
                })?;
                if session.targets.is_empty() {
                    return Err(fdo::Error::Failed("no source selected".into()));
                }
                let targets = session.targets.clone();

                match session.state {
                    CaptureState::Created => session.state = CaptureState::Starting,
                    CaptureState::Starting => {
                        return Err(fdo::Error::Failed("session is already starting".into()))
                    }
                    CaptureState::Started => {
                        return Err(fdo::Error::Failed("session already started".into()))
                    }
                }

                (targets, session.cursor_mode, session.closed.subscribe())
            };
            // A dynamic stream can wait indefinitely for user selection. Other
            // sessions must remain usable while this one is starting.
            drop(_operation);

            let attempt = start_capture(
                conn,
                &targets,
                cursor_mode,
                self.auto_select_monitor,
                &request,
                &mut session_closed,
            )
            .await;

            let StartedCapture {
                session_path: niri_session,
                streams,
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

            tracing::info!("streams={:?} targets={:?}", streams, targets);

            let mut results = HashMap::new();
            // v4 persistence: every request re-authorizes, so we never hand out a restore token and
            // always report that nothing may be persisted.
            results.insert(
                "persist_mode".into(),
                Value::from(0u32).try_to_owned().unwrap(),
            );
            let source_type = if targets
                .iter()
                .all(|target| matches!(target, CaptureTarget::Monitor(_)))
            {
                1u32
            } else {
                2u32
            };
            let portal_streams: Vec<crate::session::PortalStream> = streams
                .iter()
                .map(|stream| crate::session::PortalStream {
                    node_id: stream.node_id,
                    source_type,
                    position: stream.position,
                    size: stream.size,
                    mapping_id: None,
                })
                .collect();
            results.insert(
                "streams".into(),
                crate::session::build_streams(&portal_streams),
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

fn value_u32_pair(v: Option<&OwnedValue>) -> Option<(u32, u32)> {
    let Value::Structure(structure) = &**v? else {
        return None;
    };
    let fields = structure.fields();
    if fields.len() != 2 {
        return None;
    }
    let width = u32::try_from(fields[0].clone()).ok()?;
    let height = u32::try_from(fields[1].clone()).ok()?;
    Some((width, height))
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

pub(crate) struct StartedCapture {
    pub(crate) session_path: String,
    pub(crate) streams: Vec<StartedStream>,
    pub(crate) closed: zbus::proxy::SignalStream<'static>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct StartedStream {
    pub(crate) node_id: u32,
    pub(crate) position: Option<(i32, i32)>,
    pub(crate) size: Option<(u32, u32)>,
}

#[derive(Debug, Clone)]
pub(crate) enum CaptureTarget {
    Monitor(String),
    #[cfg_attr(not(feature = "picker"), expect(dead_code))]
    Window(u64),
    Dynamic,
}

pub(crate) async fn start_capture(
    conn: &Connection,
    targets: &[CaptureTarget],
    cursor_mode: u32,
    auto_select_monitor: bool,
    request: &Request,
    session_closed: &mut watch::Receiver<bool>,
) -> anyhow::Result<Option<StartedCapture>> {
    anyhow::ensure!(!targets.is_empty(), "no capture target selected");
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
            if targets.len() > 1 {
                anyhow::ensure!(
                    targets
                        .iter()
                        .all(|target| matches!(target, CaptureTarget::Monitor(_))),
                    "window and dynamic targets cannot be combined with multiple monitors"
                );
            }
            let streams = if targets.len() > 1 {
                let mut stream_paths = Vec::with_capacity(targets.len());
                for target in targets {
                    match target {
                        CaptureTarget::Monitor(output_name) => stream_paths.push(
                            record_niri_monitor(conn, &niri_session, output_name, cursor_mode)
                                .await?,
                        ),
                        _ => unreachable!("checked above"),
                    }
                }
                let mut geometry = Vec::with_capacity(stream_paths.len());
                for path in &stream_paths {
                    geometry.push(read_monitor_stream_geometry(conn, path).await?);
                }
                let nodes = start_and_get_node_ids(
                    conn,
                    &niri_session,
                    &stream_paths,
                    false,
                    auto_select_monitor,
                )
                .await?;
                let mut streams = Vec::with_capacity(nodes.len());
                for ((node_id, (position, size)), _target) in
                    nodes.into_iter().zip(geometry.into_iter()).zip(targets)
                {
                    streams.push(StartedStream {
                        node_id,
                        position: Some(position),
                        size: Some(size),
                    });
                }
                streams
            } else {
                let target = &targets[0];
                match target {
                    CaptureTarget::Dynamic => {
                        let id = dynamic_cast_window(conn).await?;
                        let stream =
                            record_niri_window(conn, &niri_session, id, cursor_mode).await?;
                        let node_id = start_and_get_node_ids(
                            conn,
                            &niri_session,
                            std::slice::from_ref(&stream),
                            true,
                            auto_select_monitor,
                        )
                        .await?
                        .into_iter()
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("no PipeWire node"))?;
                        vec![StartedStream {
                            node_id,
                            position: None,
                            size: None,
                        }]
                    }
                    CaptureTarget::Window(window_id) => {
                        let stream =
                            record_niri_window(conn, &niri_session, *window_id, cursor_mode)
                                .await?;
                        let node_id = start_and_get_node_ids(
                            conn,
                            &niri_session,
                            std::slice::from_ref(&stream),
                            false,
                            auto_select_monitor,
                        )
                        .await?
                        .into_iter()
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("no PipeWire node"))?;
                        vec![StartedStream {
                            node_id,
                            position: None,
                            size: get_window_size(*window_id),
                        }]
                    }
                    CaptureTarget::Monitor(output_name) => {
                        let stream =
                            record_niri_monitor(conn, &niri_session, output_name, cursor_mode)
                                .await?;
                        let (position, size) = read_monitor_stream_geometry(conn, &stream).await?;
                        let node_id = start_and_get_node_ids(
                            conn,
                            &niri_session,
                            std::slice::from_ref(&stream),
                            false,
                            auto_select_monitor,
                        )
                        .await?
                        .into_iter()
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("no PipeWire node"))?;
                        vec![StartedStream {
                            node_id,
                            position: Some(position),
                            size: Some(size),
                        }]
                    }
                }
            };
            Ok::<_, anyhow::Error>(streams)
        };
        tokio::select! {
            biased;
            _ = request.cancelled() => Ok(None),
            _ = wait_for_session_close(session_closed) => Ok(None),
            _ = closed.next() => anyhow::bail!("compositor session closed while starting"),
            result = capture => {
                let streams = result?;
                Ok(Some(StartedCapture {
                    session_path: niri_session.clone(),
                    streams,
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

pub(crate) async fn stop_niri_session_pub(conn: &Connection, session_path: &str) {
    stop_niri_session(conn, session_path).await;
}

#[cfg(feature = "picker")]
pub(crate) fn register_picker(session: &str) -> pick::PickerChildSlot {
    let slot = Arc::new(std::sync::Mutex::new(pick::PickerChild::default()));
    REMOTE_PICKERS
        .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .insert(session.to_owned(), slot.clone());
    slot
}

#[cfg(feature = "picker")]
pub(crate) fn unregister_picker(session: &str, slot: &pick::PickerChildSlot) {
    if let Some(map) = REMOTE_PICKERS.get() {
        if let Ok(mut map) = map.lock() {
            if map
                .get(session)
                .is_some_and(|current| Arc::ptr_eq(current, slot))
            {
                map.remove(session);
            }
        }
    }
}

#[cfg(feature = "picker")]
pub(crate) fn cancel_picker(session: &str) {
    if let Some(map) = REMOTE_PICKERS.get() {
        let slot = map.lock().ok().and_then(|mut map| map.remove(session));
        if let Some(slot) = slot {
            pick::kill_slotted_picker(&slot);
        }
    }
}

#[cfg(feature = "picker")]
static REMOTE_PICKERS: std::sync::OnceLock<
    std::sync::Mutex<HashMap<String, pick::PickerChildSlot>>,
> = std::sync::OnceLock::new();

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

async fn start_and_get_node_ids(
    conn: &Connection,
    session_path: &str,
    stream_paths: &[String],
    dynamic_cast: bool,
    auto_select_monitor: bool,
) -> anyhow::Result<Vec<u32>> {
    use futures_util::StreamExt;
    use tokio::time::timeout;
    use zbus::proxy::Proxy;

    anyhow::ensure!(!stream_paths.is_empty(), "no streams to start");
    let mut seen_paths = std::collections::HashSet::with_capacity(stream_paths.len());
    for path in stream_paths {
        anyhow::ensure!(
            seen_paths.insert(path.as_str()),
            "duplicate stream path {path}"
        );
    }

    let mut signals = Vec::with_capacity(stream_paths.len());
    for path in stream_paths {
        let proxy = Proxy::new(
            conn,
            MUTTER_SCREENCAST_DEST,
            path.as_str(),
            "org.gnome.Mutter.ScreenCast.Stream",
        )
        .await?;
        // Subscribe to both the original and v2 signals before Start so a short-lived
        // stream cannot emit before we are listening. V2 carries the node id in its dict.
        let v1 = proxy.receive_signal("PipeWireStreamAdded").await?;
        let v2 = proxy.receive_signal("PipeWireStreamAddedV2").await?;
        signals.push((v1, v2));
    }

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

    let collect = async {
        let pending = signals.into_iter().map(|(mut v1, mut v2)| async move {
            // niri emits both PipeWireStreamAdded and V2; prefer V2 because it carries the node
            // id in a properties dict.
            tokio::select! {
                msg = v2.next() => match msg {
                    Some(msg) => {
                        let props: HashMap<String, OwnedValue> = msg.body().deserialize()?;
                        let node_id = props
                            .get("node-id")
                            .and_then(|value| u32::try_from(value.clone()).ok())
                            .ok_or_else(|| anyhow::anyhow!("PipeWireStreamAddedV2 has no node-id"))?;
                        Ok::<u32, anyhow::Error>(node_id)
                    }
                    None => {
                        let msg = v1
                            .next()
                            .await
                            .ok_or_else(|| anyhow::anyhow!("signal stream ended"))?;
                        let (node_id,): (u32,) = msg.body().deserialize()?;
                        Ok(node_id)
                    }
                },
                msg = v1.next() => match msg {
                    Some(msg) => {
                        let (v1_node,): (u32,) = msg.body().deserialize()?;
                        // Give V2 a brief chance to arrive; a mismatched node id is a protocol
                        // error rather than a second stream.
                        match tokio::time::timeout(
                            std::time::Duration::from_millis(100),
                            v2.next(),
                        )
                        .await
                        {
                            Ok(Some(msg)) => {
                                let props: HashMap<String, OwnedValue> = msg.body().deserialize()?;
                                let v2_node = props
                                    .get("node-id")
                                    .and_then(|value| u32::try_from(value.clone()).ok())
                                    .ok_or_else(|| anyhow::anyhow!("PipeWireStreamAddedV2 has no node-id"))?;
                                anyhow::ensure!(
                                    v2_node == v1_node,
                                    "PipeWireStreamAdded and V2 disagree on node id: {v1_node} vs {v2_node}"
                                );
                                Ok(v2_node)
                            }
                            Ok(None) | Err(_) => Ok(v1_node),
                        }
                    }
                    None => anyhow::bail!("signal stream ended"),
                },
            }
        });
        futures_util::future::try_join_all(pending).await
    };

    // Niri does not publish a dynamic stream until the user chooses its first
    // target. The outer capture select still handles request/session closure.
    let nodes = if dynamic_cast && !auto_select_monitor {
        collect.await?
    } else {
        timeout(std::time::Duration::from_secs(10), collect)
            .await
            .map_err(|_| anyhow::anyhow!("timeout waiting for PipeWire node"))??
    };

    let mut seen_nodes = std::collections::HashSet::with_capacity(nodes.len());
    for node_id in &nodes {
        anyhow::ensure!(
            seen_nodes.insert(*node_id),
            "duplicate PipeWire node {node_id}"
        );
    }
    Ok(nodes)
}

async fn read_monitor_stream_geometry(
    conn: &Connection,
    stream_path: &str,
) -> anyhow::Result<((i32, i32), (u32, u32))> {
    let proxy = zbus::Proxy::new(
        conn,
        MUTTER_SCREENCAST_DEST,
        stream_path,
        "org.gnome.Mutter.ScreenCast.Stream",
    )
    .await?;
    let parameters: HashMap<String, OwnedValue> = proxy.get_property("Parameters").await?;
    let position = parameters
        .get("position")
        .and_then(tuple_i32)
        .ok_or_else(|| anyhow::anyhow!("stream {stream_path} has no position"))?;
    let (width, height) = parameters
        .get("size")
        .and_then(tuple_i32)
        .ok_or_else(|| anyhow::anyhow!("stream {stream_path} has no size"))?;
    anyhow::ensure!(
        width > 0 && height > 0,
        "stream {stream_path} has non-positive size {width}x{height}"
    );
    Ok((position, (width as u32, height as u32)))
}

fn tuple_i32(value: &OwnedValue) -> Option<(i32, i32)> {
    let Value::Structure(structure) = &**value else {
        return None;
    };
    let fields = structure.fields();
    if fields.len() != 2 {
        return None;
    }
    let x = i32::try_from(fields[0].clone()).ok()?;
    let y = i32::try_from(fields[1].clone()).ok()?;
    Some((x, y))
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
