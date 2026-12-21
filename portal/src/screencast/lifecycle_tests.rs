use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::timeout;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::OwnedObjectPath;

use super::*;

const BACKEND: &str = "org.freedesktop.impl.portal.desktop.niri";
const BASE: &str = "/org/freedesktop/portal/desktop";
const SESSION: &str = "/org/freedesktop/portal/desktop/session/test/capture";
const START: &str = "/org/freedesktop/portal/desktop/request/test/start";
const COMPOSITOR_SESSION: &str = "/org/gnome/Mutter/ScreenCast/Session/test";
const STREAM: &str = "/org/gnome/Mutter/ScreenCast/Stream/test";
const DEADLINE: Duration = Duration::from_secs(5);

type Response = (u32, HashMap<String, OwnedValue>);

struct TestBus(Child);

impl TestBus {
    fn start() -> (Self, String) {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("D-Bus tests require dbus-daemon");
        let mut address = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        (Self(child), address.trim().to_owned())
    }
}

impl Drop for TestBus {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Fixed monitor set for tests: no compositor binary is installed on CI runners.
struct MockMonitors;

impl crate::screencast::MonitorResolver for MockMonitors {
    fn list_outputs(&self) -> anyhow::Result<Vec<crate::niri_ipc::NiriOutput>> {
        Ok(vec![crate::niri_ipc::NiriOutput {
            name: "TEST-OUTPUT".to_owned(),
            logical: crate::niri_ipc::Size {
                width: 1920,
                height: 1080,
            },
            position: (0, 0),
        }])
    }

    fn focused_output(&self) -> anyhow::Result<String> {
        Ok("TEST-OUTPUT".to_owned())
    }
}

struct Compositor;

#[interface(name = "org.gnome.Mutter.ScreenCast")]
impl Compositor {
    fn create_session(&self, _options: HashMap<String, OwnedValue>) -> OwnedObjectPath {
        COMPOSITOR_SESSION.try_into().unwrap()
    }
}

struct CompositorSession {
    streams: Arc<std::sync::Mutex<Vec<FixtureStream>>>,
    started: Arc<Notify>,
    stops: Arc<AtomicUsize>,
}

#[derive(Clone)]
struct FixtureStream {
    path: String,
    output: String,
    position: (i32, i32),
    size: (i32, i32),
    node_id: u32,
    publish: bool,
    fail_record: bool,
    order: usize,
}

#[interface(name = "org.gnome.Mutter.ScreenCast.Session")]
impl CompositorSession {
    fn record_monitor(
        &self,
        output: &str,
        _options: HashMap<String, OwnedValue>,
    ) -> fdo::Result<OwnedObjectPath> {
        let streams = self.streams.lock().unwrap();
        let stream = streams
            .iter()
            .find(|stream| stream.output == output && !stream.fail_record)
            .ok_or_else(|| fdo::Error::Failed("no such monitor".into()))?;
        Ok(stream.path.clone().try_into().unwrap())
    }

    async fn start(&self, #[zbus(connection)] conn: &Connection) -> fdo::Result<()> {
        let mut streams = self.streams.lock().unwrap().clone();
        streams.sort_by_key(|stream| stream.order);
        for stream in streams {
            if stream.publish {
                let emitter = SignalEmitter::new(conn, stream.path.as_str())?;
                CompositorStream::pipe_wire_stream_added(&emitter, stream.node_id).await?;
                let mut props = HashMap::new();
                props.insert("node-id".to_owned(), OwnedValue::from(stream.node_id));
                props.insert("node-serial".to_owned(), OwnedValue::from(0u64));
                CompositorStream::pipe_wire_stream_added_v2(&emitter, props).await?;
            }
        }
        self.started.notify_one();
        Ok(())
    }

    async fn stop(&self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) -> fdo::Result<()> {
        self.stops.fetch_add(1, Ordering::SeqCst);
        Self::closed(&emitter).await.map_err(Into::into)
    }

    #[zbus(signal)]
    async fn closed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

#[derive(Clone)]
struct CompositorStream {
    position: (i32, i32),
    size: (i32, i32),
}

#[interface(name = "org.gnome.Mutter.ScreenCast.Stream")]
impl CompositorStream {
    #[zbus(property)]
    async fn parameters(&self) -> HashMap<String, OwnedValue> {
        let mut map = HashMap::new();
        map.insert(
            "position".into(),
            Value::from(self.position).try_to_owned().unwrap(),
        );
        map.insert(
            "size".into(),
            Value::from(self.size).try_to_owned().unwrap(),
        );
        map
    }

    #[zbus(signal)]
    async fn pipe_wire_stream_added(emitter: &SignalEmitter<'_>, node_id: u32) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn pipe_wire_stream_added_v2(
        emitter: &SignalEmitter<'_>,
        properties: HashMap<String, OwnedValue>,
    ) -> zbus::Result<()>;
}

type MockEntry = (String, String, i32, i32, u32, u32, f64);

#[derive(Clone, Debug, PartialEq)]
struct MockNotify {
    session: String,
    method: String,
    fields: HashMap<String, OwnedValue>,
}

#[derive(Default)]
struct MockRemoteState {
    begins: AtomicUsize,
    ends: AtomicUsize,
    fail: std::sync::atomic::AtomicBool,
    reply: std::sync::Mutex<Vec<MockEntry>>,
    notifies: std::sync::Mutex<Vec<MockNotify>>,
}

#[derive(Clone)]
struct MockRemote {
    state: Arc<MockRemoteState>,
}

#[interface(name = "org.riri.Remote1")]
impl MockRemote {
    async fn begin_portal(
        &self,
        _session: ObjectPath<'_>,
        _devices: u32,
        _targets: Vec<String>,
        _private: bool,
        _width: u32,
        _height: u32,
        _scale: f64,
    ) -> fdo::Result<Vec<MockEntry>> {
        self.state.begins.fetch_add(1, Ordering::SeqCst);
        if self.state.fail.load(Ordering::SeqCst) {
            return Err(fdo::Error::Failed("mock BeginPortal refused".into()));
        }
        Ok(self.state.reply.lock().unwrap().clone())
    }

    async fn end_portal(&self, _session: ObjectPath<'_>) -> fdo::Result<()> {
        self.state.ends.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn notify(
        &self,
        session: ObjectPath<'_>,
        method: String,
        fields: HashMap<String, OwnedValue>,
    ) -> fdo::Result<()> {
        self.state.notifies.lock().unwrap().push(MockNotify {
            session: session.as_str().to_owned(),
            method,
            fields,
        });
        Ok(())
    }
}

struct Fixture {
    server: Connection,
    client: Connection,
    sessions: Arc<Mutex<HashMap<String, CaptureSession>>>,
    table: crate::session::SessionTable,
    started: Arc<Notify>,
    stops: Arc<AtomicUsize>,
    remote: Arc<MockRemoteState>,
    _bus: TestBus,
}

impl Fixture {
    fn default_streams() -> Vec<FixtureStream> {
        vec![FixtureStream {
            path: STREAM.to_owned(),
            output: "TEST-OUTPUT".to_owned(),
            position: (0, 0),
            size: (1920, 1080),
            node_id: 42,
            publish: true,
            fail_record: false,
            order: 0,
        }]
    }

    async fn new(publish_node: bool) -> Self {
        let mut streams = Self::default_streams();
        streams[0].publish = publish_node;
        Self::with_streams(streams).await
    }

    async fn with_streams(streams: Vec<FixtureStream>) -> Self {
        Self::with_streams_and_remote(streams, false).await
    }

    async fn with_streams_and_remote(streams: Vec<FixtureStream>, approve_remote: bool) -> Self {
        let (bus, address) = TestBus::start();
        let mut builder = zbus::connection::Builder::address(address.as_str())
            .unwrap()
            .name(BACKEND)
            .unwrap()
            .name(MUTTER_SCREENCAST_DEST)
            .unwrap()
            .name("org.riri.Remote1")
            .unwrap();
        if approve_remote {
            builder = builder.name("org.freedesktop.portal.Desktop").unwrap();
        }
        let server = builder.build().await.unwrap();
        let client = zbus::connection::Builder::address(address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let consent = if approve_remote {
            let path = std::env::temp_dir().join(format!(
                "riri-remote-test-{}-{}.json",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let store = crate::consent::ConsentStore::with_path(path.clone());
            store.remember("test.app", 3).unwrap();
            store
        } else {
            crate::consent::ConsentStore::default()
        };
        let shared = crate::screencast::SharedScreenCast::with_monitors(
            crate::session::SessionTable::new(),
            server.clone(),
            consent,
            Arc::new(MockMonitors),
        );
        let table = shared.table.clone();
        let remote_state = Arc::new(MockRemoteState::default());
        server
            .object_server()
            .at(
                "/org/riri/Remote1",
                MockRemote {
                    state: remote_state.clone(),
                },
            )
            .await
            .unwrap();
        let remote = crate::remote_desktop::RemoteDesktop {
            table: table.clone(),
            screen_cast: shared.clone(),
        };
        let portal = ScreenCastInterface::new(server.clone(), shared);
        let sessions = portal.state.clone();
        let stream_defs = Arc::new(std::sync::Mutex::new(streams.clone()));
        let started = Arc::new(Notify::new());
        let stops = Arc::new(AtomicUsize::new(0));
        server
            .object_server()
            .at(BASE, dispatch::OrderedScreenCast::new(portal))
            .await
            .unwrap();
        server.object_server().at(BASE, remote).await.unwrap();
        server
            .object_server()
            .at(MUTTER_SCREENCAST_PATH, Compositor)
            .await
            .unwrap();
        server
            .object_server()
            .at(
                COMPOSITOR_SESSION,
                CompositorSession {
                    streams: stream_defs.clone(),
                    started: started.clone(),
                    stops: stops.clone(),
                },
            )
            .await
            .unwrap();
        for stream in streams {
            server
                .object_server()
                .at(
                    stream.path.as_str(),
                    CompositorStream {
                        position: stream.position,
                        size: stream.size,
                    },
                )
                .await
                .unwrap();
        }
        Self {
            server,
            client,
            sessions,
            table,
            started,
            stops,
            remote: remote_state,
            _bus: bus,
        }
    }
}

impl Fixture {
    async fn create(&self) {
        let response: Response = self
            .client
            .call_method(
                Some(BACKEND),
                BASE,
                Some("org.freedesktop.impl.portal.ScreenCast"),
                "CreateSession",
                &(
                    ObjectPath::try_from("/org/freedesktop/portal/desktop/request/test/create")
                        .unwrap(),
                    ObjectPath::try_from(SESSION).unwrap(),
                    "test.app",
                    HashMap::<String, OwnedValue>::new(),
                ),
            )
            .await
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert_eq!(response.0, 0);
        // This fixture exercises Start and lifecycle independently of a GUI or
        // real compositor; seed the target normally supplied by SelectSources.
        self.sessions.lock().await.get_mut(SESSION).unwrap().targets =
            vec![CaptureTarget::Monitor("TEST-OUTPUT".into())];
    }

    async fn create_monitors(&self, outputs: &[&str]) {
        let response: Response = self
            .client
            .call_method(
                Some(BACKEND),
                BASE,
                Some("org.freedesktop.impl.portal.ScreenCast"),
                "CreateSession",
                &(
                    ObjectPath::try_from("/org/freedesktop/portal/desktop/request/test/create")
                        .unwrap(),
                    ObjectPath::try_from(SESSION).unwrap(),
                    "test.app",
                    HashMap::<String, OwnedValue>::new(),
                ),
            )
            .await
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert_eq!(response.0, 0);
        self.sessions.lock().await.get_mut(SESSION).unwrap().targets = outputs
            .iter()
            .map(|name| CaptureTarget::Monitor((*name).to_owned()))
            .collect();
    }

    async fn create_remote(&self) -> Response {
        self.client
            .call_method(
                Some(BACKEND),
                BASE,
                Some("org.freedesktop.impl.portal.RemoteDesktop"),
                "CreateSession",
                &(
                    ObjectPath::try_from(
                        "/org/freedesktop/portal/desktop/request/test/remote_create",
                    )
                    .unwrap(),
                    ObjectPath::try_from(SESSION).unwrap(),
                    "test.app",
                    HashMap::<String, OwnedValue>::new(),
                ),
            )
            .await
            .unwrap()
            .body()
            .deserialize()
            .unwrap()
    }

    async fn create_remote_session(
        &self,
        devices: u32,
        source: crate::session::SourceKind,
        sources: &[&str],
        multiple: bool,
    ) -> Response {
        let create = self.create_remote().await;
        assert_eq!(create.0, 0);
        let session = self.table.get(SESSION).await.unwrap();
        self.table
            .try_update(SESSION, |record| {
                record.devices = devices;
                record.source = Some(source.clone());
                record.sources = sources.iter().map(|name| (*name).to_owned()).collect();
                record.multiple = multiple;
                Ok(())
            })
            .await
            .unwrap();
        let _ = session;
        create
    }

    fn set_remote_reply(&self, reply: Vec<MockEntry>, fail: bool) {
        self.remote.fail.store(fail, Ordering::SeqCst);
        *self.remote.reply.lock().unwrap() = reply;
    }

    fn notifies(&self) -> Vec<MockNotify> {
        self.remote.notifies.lock().unwrap().clone()
    }

    async fn remote_notify_absolute(&self, node: u32, x: f64, y: f64) -> fdo::Result<()> {
        self.client
            .call_method(
                Some(BACKEND),
                BASE,
                Some("org.freedesktop.impl.portal.RemoteDesktop"),
                "NotifyPointerMotionAbsolute",
                &(
                    ObjectPath::try_from(SESSION).unwrap(),
                    HashMap::<String, OwnedValue>::new(),
                    node,
                    x,
                    y,
                ),
            )
            .await
            .map(|_| ())
            .map_err(|err| match err {
                zbus::Error::MethodError(name, detail, _) => {
                    fdo::Error::Failed(format!("{name}: {detail:?}"))
                }
                zbus::Error::InputOutput(err) => fdo::Error::Failed(err.to_string()),
                other => fdo::Error::Failed(other.to_string()),
            })
    }

    async fn remote_notify_relative(&self, dx: f64, dy: f64) -> fdo::Result<()> {
        self.client
            .call_method(
                Some(BACKEND),
                BASE,
                Some("org.freedesktop.impl.portal.RemoteDesktop"),
                "NotifyPointerMotion",
                &(
                    ObjectPath::try_from(SESSION).unwrap(),
                    HashMap::<String, OwnedValue>::new(),
                    dx,
                    dy,
                ),
            )
            .await
            .map(|_| ())
            .map_err(|err| match err {
                zbus::Error::MethodError(name, detail, _) => {
                    fdo::Error::Failed(format!("{name}: {detail:?}"))
                }
                zbus::Error::InputOutput(err) => fdo::Error::Failed(err.to_string()),
                other => fdo::Error::Failed(other.to_string()),
            })
    }
    fn remote_start(&self) -> tokio::task::JoinHandle<Response> {
        let client = self.client.clone();
        tokio::spawn(async move {
            client
                .call_method(
                    Some(BACKEND),
                    BASE,
                    Some("org.freedesktop.impl.portal.RemoteDesktop"),
                    "Start",
                    &(
                        ObjectPath::try_from(
                            "/org/freedesktop/portal/desktop/request/test/remote_start",
                        )
                        .unwrap(),
                        ObjectPath::try_from(SESSION).unwrap(),
                        "test.app",
                        "",
                        HashMap::<String, OwnedValue>::new(),
                    ),
                )
                .await
                .unwrap()
                .body()
                .deserialize()
                .unwrap()
        })
    }

    fn start_expect_error(&self) -> tokio::task::JoinHandle<zbus::Error> {
        let client = self.client.clone();
        tokio::spawn(async move {
            client
                .call_method(
                    Some(BACKEND),
                    BASE,
                    Some("org.freedesktop.impl.portal.ScreenCast"),
                    "Start",
                    &(
                        ObjectPath::try_from(START).unwrap(),
                        ObjectPath::try_from(SESSION).unwrap(),
                        "test.app",
                        "",
                        HashMap::<String, OwnedValue>::new(),
                    ),
                )
                .await
                .unwrap_err()
        })
    }

    fn start(&self) -> tokio::task::JoinHandle<Response> {
        let client = self.client.clone();
        tokio::spawn(async move {
            client
                .call_method(
                    Some(BACKEND),
                    BASE,
                    Some("org.freedesktop.impl.portal.ScreenCast"),
                    "Start",
                    &(
                        ObjectPath::try_from(START).unwrap(),
                        ObjectPath::try_from(SESSION).unwrap(),
                        "test.app",
                        "",
                        HashMap::<String, OwnedValue>::new(),
                    ),
                )
                .await
                .unwrap()
                .body()
                .deserialize()
                .unwrap()
        })
    }

    async fn close(&self, path: &str, interface: &str) {
        timeout(
            DEADLINE,
            self.client
                .call_method(Some(BACKEND), path, Some(interface), "Close", &()),
        )
        .await
        .unwrap()
        .unwrap();
    }

    async fn assert_unexported(&self, path: &str, interface: &str) {
        let reply = self
            .client
            .call_method(
                Some(BACKEND),
                path,
                Some("org.freedesktop.DBus.Introspectable"),
                "Introspect",
                &(),
            )
            .await;
        match reply {
            Ok(reply) => {
                let xml: String = reply.body().deserialize().unwrap();
                assert!(!xml.contains(interface), "object still exported: {xml}");
            }
            Err(zbus::Error::MethodError(name, _, _)) => {
                assert_eq!(name.as_str(), "org.freedesktop.DBus.Error.UnknownObject")
            }
            Err(error) => panic!("unexpected introspection failure: {error}"),
        }
    }
}

#[tokio::test]
async fn remote_session_can_select_sources_without_screencast_state() {
    let fixture = Fixture::new(false).await;
    let create = fixture.create_remote().await;
    assert_eq!(create.0, 0);

    let mut options = HashMap::new();
    options.insert("types".to_owned(), OwnedValue::from(1u32));
    let response: Response = fixture
        .client
        .call_method(
            Some(BACKEND),
            BASE,
            Some("org.freedesktop.impl.portal.ScreenCast"),
            "SelectSources",
            &(
                ObjectPath::try_from("/org/freedesktop/portal/desktop/request/test/remote_select")
                    .unwrap(),
                ObjectPath::try_from(SESSION).unwrap(),
                "test.app",
                options,
            ),
        )
        .await
        .unwrap()
        .body()
        .deserialize()
        .unwrap();
    assert_eq!(response.0, 0);
    let record = fixture.table.get(SESSION).await.unwrap();
    assert_eq!(record.kind, crate::session::SessionKind::Remote);
    match record.source {
        Some(crate::session::SourceKind::Monitor(name)) => {
            assert!(
                !name.is_empty(),
                "selected monitor must be frozen before Start"
            );
            assert_eq!(record.sources, vec![name]);
        }
        other => panic!("unexpected source {other:?}"),
    }
}

#[tokio::test]
async fn remote_desktop_methods_match_the_spec_dbus_signatures() {
    let fixture = Fixture::new(false).await;
    let remote = Some("org.freedesktop.impl.portal.RemoteDesktop");
    let session = ObjectPath::try_from(SESSION).unwrap();
    let options = HashMap::<String, OwnedValue>::new();

    // xdg-desktop-portal calls the backend with the frontend's argument shapes. These calls must
    // reach session validation ("session not found"); a D-Bus signature mismatch means the call
    // never arrives and input silently disappears.
    let calls: [(&str, String); 3] = [
        (
            "NotifyKeyboardKeycode",
            fixture
                .client
                .call_method(
                    Some(BACKEND),
                    BASE,
                    remote,
                    "NotifyKeyboardKeycode",
                    &(session.clone(), options.clone(), 30i32, 1u32),
                )
                .await
                .err()
                .map(|err| err.to_string())
                .unwrap_or_default(),
        ),
        (
            "NotifyPointerMotionAbsolute",
            fixture
                .client
                .call_method(
                    Some(BACKEND),
                    BASE,
                    remote,
                    "NotifyPointerMotionAbsolute",
                    &(session.clone(), options.clone(), 112u32, 900.0f64, 600.0f64),
                )
                .await
                .err()
                .map(|err| err.to_string())
                .unwrap_or_default(),
        ),
        (
            "ConnectToEIS",
            fixture
                .client
                .call_method(
                    Some(BACKEND),
                    BASE,
                    remote,
                    "ConnectToEIS",
                    &(session, "rustdesk", options),
                )
                .await
                .err()
                .map(|err| err.to_string())
                .unwrap_or_default(),
        ),
    ];

    for (method, error) in calls {
        assert!(
            error.contains("not found"),
            "{method} did not reach the backend: {error}"
        );
        assert!(
            !error.contains("Signature mismatch"),
            "{method} signature does not match the portal spec: {error}"
        );
    }
}

#[tokio::test]
async fn request_close_is_sticky_and_does_not_cancel_another_request() {
    let fixture = Fixture::new(false).await;
    let first = Request::export(&fixture.server, ObjectPath::try_from(START).unwrap())
        .await
        .unwrap();
    let second_path = "/org/freedesktop/portal/desktop/request/test/other";
    let second = Request::export(&fixture.server, ObjectPath::try_from(second_path).unwrap())
        .await
        .unwrap();
    fixture
        .close(START, "org.freedesktop.impl.portal.Request")
        .await;
    // Subscribe after Close to cover cancellation before the worker starts.
    timeout(DEADLINE, first.cancelled()).await.unwrap();
    assert!(first.finish().await);
    assert!(!second.finish().await);
    fixture
        .assert_unexported(START, "org.freedesktop.impl.portal.Request")
        .await;
    fixture
        .assert_unexported(second_path, "org.freedesktop.impl.portal.Request")
        .await;
}

#[tokio::test]
async fn request_close_during_start_stops_compositor_and_removes_session() {
    let fixture = Fixture::new(false).await;
    fixture.create().await;
    let start = fixture.start();
    timeout(DEADLINE, fixture.started.notified()).await.unwrap();
    fixture
        .close(START, "org.freedesktop.impl.portal.Request")
        .await;
    let response = timeout(DEADLINE, start).await.unwrap().unwrap();
    assert_eq!(response.0, 1);
    assert!(!response.1.contains_key("streams"));
    assert_eq!(fixture.stops.load(Ordering::SeqCst), 1);
    assert!(!fixture.sessions.lock().await.contains_key(SESSION));
    fixture
        .assert_unexported(START, "org.freedesktop.impl.portal.Request")
        .await;
    fixture
        .assert_unexported(SESSION, "org.freedesktop.impl.portal.Session")
        .await;
}

#[tokio::test]
async fn compositor_close_notifies_frontend_and_removes_session() {
    let fixture = Fixture::new(true).await;
    fixture.create().await;
    let session = zbus::Proxy::new(
        &fixture.client,
        BACKEND,
        SESSION,
        "org.freedesktop.impl.portal.Session",
    )
    .await
    .unwrap();
    assert_eq!(session.get_property::<u32>("version").await.unwrap(), 1);
    let mut closed = session.receive_signal("Closed").await.unwrap();
    let response = timeout(DEADLINE, fixture.start()).await.unwrap().unwrap();
    assert_eq!(response.0, 0);
    let streams: Vec<(u32, HashMap<String, OwnedValue>)> = response.1["streams"]
        .try_clone()
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(streams[0].0, 42);
    let emitter = SignalEmitter::new(&fixture.server, COMPOSITOR_SESSION).unwrap();
    CompositorSession::closed(&emitter).await.unwrap();
    timeout(DEADLINE, closed.next())
        .await
        .unwrap()
        .expect("missing Session.Closed");
    // The signal is emitted before unexporting; synchronizing on the object
    // server ensures the close task has completed without a timing sleep.
    timeout(DEADLINE, async {
        loop {
            if fixture
                .server
                .object_server()
                .interface::<_, SessionHandler>(SESSION)
                .await
                .is_err()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!fixture.sessions.lock().await.contains_key(SESSION));
    fixture
        .assert_unexported(SESSION, "org.freedesktop.impl.portal.Session")
        .await;
    assert_eq!(fixture.stops.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn session_close_during_start_cancels_without_leaking_capture() {
    let fixture = Fixture::new(false).await;
    fixture.create().await;
    let start = fixture.start();
    timeout(DEADLINE, fixture.started.notified()).await.unwrap();
    fixture
        .close(SESSION, "org.freedesktop.impl.portal.Session")
        .await;
    assert_eq!(timeout(DEADLINE, start).await.unwrap().unwrap().0, 1);
    assert_eq!(fixture.stops.load(Ordering::SeqCst), 1);
    fixture
        .assert_unexported(SESSION, "org.freedesktop.impl.portal.Session")
        .await;
    fixture
        .assert_unexported(START, "org.freedesktop.impl.portal.Request")
        .await;
}

#[tokio::test]
async fn close_immediately_after_start_does_not_race_request_registration() {
    let fixture = Fixture::new(false).await;
    fixture.create().await;
    let start = zbus::Message::method_call(BASE, "Start")
        .unwrap()
        .destination(BACKEND)
        .unwrap()
        .interface("org.freedesktop.impl.portal.ScreenCast")
        .unwrap()
        .build(&(
            ObjectPath::try_from(START).unwrap(),
            ObjectPath::try_from(SESSION).unwrap(),
            "test.app",
            "",
            HashMap::<String, OwnedValue>::new(),
        ))
        .unwrap();
    let close = zbus::Message::method_call(START, "Close")
        .unwrap()
        .destination(BACKEND)
        .unwrap()
        .interface("org.freedesktop.impl.portal.Request")
        .unwrap()
        .build(&())
        .unwrap();
    let mut replies = zbus::MessageStream::from(&fixture.client);
    // Do not wait for a picker, node or backend method to start. The object
    // server must export the request before dispatching the very next message.
    fixture.client.send(&start).await.unwrap();
    fixture.client.send(&close).await.unwrap();
    timeout(DEADLINE, async {
        let mut got_start = false;
        let mut got_close = false;
        while !got_start || !got_close {
            let reply = replies.next().await.unwrap().unwrap();
            let serial = reply.header().reply_serial();
            if serial == Some(close.primary_header().serial_num()) {
                assert_eq!(reply.message_type(), zbus::message::Type::MethodReturn);
                reply.body().deserialize::<()>().unwrap();
                got_close = true;
            } else if serial == Some(start.primary_header().serial_num()) {
                let response: Response = reply.body().deserialize().unwrap();
                assert_eq!(response.0, 1);
                assert!(!response.1.contains_key("streams"));
                got_start = true;
            }
        }
    })
    .await
    .unwrap();
    assert!(!fixture.sessions.lock().await.contains_key(SESSION));
    fixture
        .assert_unexported(START, "org.freedesktop.impl.portal.Request")
        .await;
}

fn two_monitor_streams(order: &str, publish: bool) -> Vec<FixtureStream> {
    let mut streams = vec![
        FixtureStream {
            path: STREAM.to_owned(),
            output: "A".to_owned(),
            position: (-1920, 0),
            size: (1920, 1080),
            node_id: 42,
            publish,
            fail_record: false,
            order: 1,
        },
        FixtureStream {
            path: "/org/gnome/Mutter/ScreenCast/Stream/test_b".to_owned(),
            output: "B".to_owned(),
            position: (0, 120),
            size: (2048, 1152),
            node_id: 77,
            publish,
            fail_record: false,
            order: 0,
        },
    ];
    if order == "A-first" {
        streams[0].order = 0;
        streams[1].order = 1;
    }
    streams
}

fn assert_stream_geometry(response: &Response) {
    let streams: Vec<(u32, HashMap<String, OwnedValue>)> = response.1["streams"]
        .try_clone()
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(streams.len(), 2);
    assert_eq!(streams[0].0, 42, "input order must be preserved");
    assert_eq!(streams[1].0, 77, "input order must be preserved");
    let pos_a: (i32, i32) = streams[0].1["position"]
        .try_clone()
        .unwrap()
        .try_into()
        .unwrap();
    let size_a: (i32, i32) = streams[0].1["size"]
        .try_clone()
        .unwrap()
        .try_into()
        .unwrap();
    let pos_b: (i32, i32) = streams[1].1["position"]
        .try_clone()
        .unwrap()
        .try_into()
        .unwrap();
    let size_b: (i32, i32) = streams[1].1["size"]
        .try_clone()
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(pos_a, (-1920, 0));
    assert_eq!(size_a, (1920, 1080));
    assert_eq!(pos_b, (0, 120));
    assert_eq!(size_b, (2048, 1152));
}

#[tokio::test]
async fn multi_monitor_start_preserves_request_order_and_geometry() {
    let fixture = Fixture::with_streams(two_monitor_streams("A-first", true)).await;
    fixture.create_monitors(&["A", "B"]).await;
    let response = timeout(DEADLINE, fixture.start()).await.unwrap().unwrap();
    assert_eq!(response.0, 0);
    assert_stream_geometry(&response);

    // A second Start on the same session must be refused and must not re-emit nodes.
    let second = fixture
        .client
        .call_method(
            Some(BACKEND),
            BASE,
            Some("org.freedesktop.impl.portal.ScreenCast"),
            "Start",
            &(
                ObjectPath::try_from(START).unwrap(),
                ObjectPath::try_from(SESSION).unwrap(),
                "test.app",
                "",
                HashMap::<String, OwnedValue>::new(),
            ),
        )
        .await
        .unwrap_err();
    assert!(second.to_string().contains("already started"), "{second}");

    // Closing the session once sends exactly one Stop for the whole group.
    fixture
        .close(SESSION, "org.freedesktop.impl.portal.Session")
        .await;
    assert_eq!(fixture.stops.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn multi_monitor_start_is_order_independent_for_signals() {
    let fixture = Fixture::with_streams(two_monitor_streams("B-first", true)).await;
    fixture.create_monitors(&["A", "B"]).await;
    let response = timeout(DEADLINE, fixture.start()).await.unwrap().unwrap();
    assert_eq!(response.0, 0);
    assert_stream_geometry(&response);
}

#[tokio::test]
async fn multi_monitor_second_record_failure_rolls_back_whole_session() {
    let mut streams = two_monitor_streams("A-first", true);
    streams[1].fail_record = true;
    let fixture = Fixture::with_streams(streams).await;
    fixture.create_monitors(&["A", "B"]).await;
    let error = timeout(DEADLINE, fixture.start_expect_error())
        .await
        .unwrap()
        .unwrap();
    assert!(error.to_string().contains("no such monitor"), "{error}");
    assert_eq!(fixture.stops.load(Ordering::SeqCst), 1);
    // Reset returned the state to Created; request Close cleans the session.
    fixture
        .close(SESSION, "org.freedesktop.impl.portal.Session")
        .await;
    assert!(!fixture.sessions.lock().await.contains_key(SESSION));
}

#[tokio::test]
async fn multi_monitor_duplicate_node_ids_are_rejected() {
    let mut streams = two_monitor_streams("A-first", true);
    streams[1].node_id = 42;
    let fixture = Fixture::with_streams(streams).await;
    fixture.create_monitors(&["A", "B"]).await;
    let error = timeout(DEADLINE, fixture.start_expect_error())
        .await
        .unwrap()
        .unwrap();
    assert!(
        error.to_string().contains("duplicate PipeWire node"),
        "{error}"
    );
    assert_eq!(fixture.stops.load(Ordering::SeqCst), 1);
    fixture
        .close(SESSION, "org.freedesktop.impl.portal.Session")
        .await;
    assert!(!fixture.sessions.lock().await.contains_key(SESSION));
}

#[tokio::test]
async fn multi_monitor_missing_second_signal_cancels_and_stops_once() {
    let mut streams = two_monitor_streams("A-first", true);
    streams[1].publish = false;
    let fixture = Fixture::with_streams(streams).await;
    fixture.create_monitors(&["A", "B"]).await;
    let start = fixture.start();
    timeout(DEADLINE, fixture.started.notified()).await.unwrap();
    fixture
        .close(START, "org.freedesktop.impl.portal.Request")
        .await;
    let response = timeout(DEADLINE, start).await.unwrap().unwrap();
    assert_eq!(response.0, 1);
    assert_eq!(fixture.stops.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn multi_monitor_compositor_closed_before_reply_aborts() {
    let mut streams = two_monitor_streams("A-first", true);
    streams[0].publish = false;
    streams[1].publish = false;
    let fixture = Fixture::with_streams(streams).await;
    fixture.create_monitors(&["A", "B"]).await;
    let start = fixture.start_expect_error();
    timeout(DEADLINE, fixture.started.notified()).await.unwrap();
    let emitter = SignalEmitter::new(&fixture.server, COMPOSITOR_SESSION).unwrap();
    CompositorSession::closed(&emitter).await.unwrap();
    let error = timeout(DEADLINE, start).await.unwrap().unwrap();
    assert!(
        error.to_string().contains("compositor session closed"),
        "{error}"
    );
    assert_eq!(fixture.stops.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn multi_monitor_concurrent_start_is_rejected_and_next_session_succeeds() {
    let fixture = Fixture::with_streams(two_monitor_streams("A-first", true)).await;
    fixture.create_monitors(&["A", "B"]).await;
    let first = fixture.start();
    timeout(DEADLINE, fixture.started.notified()).await.unwrap();
    // By the time Start is notified, the handler may have already committed Started.
    let second = fixture
        .client
        .call_method(
            Some(BACKEND),
            BASE,
            Some("org.freedesktop.impl.portal.ScreenCast"),
            "Start",
            &(
                ObjectPath::try_from("/org/freedesktop/portal/desktop/request/test/other_start")
                    .unwrap(),
                ObjectPath::try_from(SESSION).unwrap(),
                "test.app",
                "",
                HashMap::<String, OwnedValue>::new(),
            ),
        )
        .await
        .unwrap_err();
    let second = second.to_string();
    assert!(
        second.contains("already starting") || second.contains("already started"),
        "{second}"
    );
    let first_reply = timeout(DEADLINE, first).await.unwrap().unwrap();
    assert_eq!(first_reply.0, 0);
    fixture
        .close(SESSION, "org.freedesktop.impl.portal.Session")
        .await;
    assert_eq!(fixture.stops.load(Ordering::SeqCst), 1);

    // A fresh connection can create and start a new multi-monitor session once cleanup completed.
    let again = Fixture::with_streams(two_monitor_streams("A-first", true)).await;
    again.create_monitors(&["A", "B"]).await;
    let response = timeout(DEADLINE, again.start()).await.unwrap().unwrap();
    assert_eq!(response.0, 0);
    assert_stream_geometry(&response);
}

#[tokio::test]
async fn multi_monitor_session_close_and_compositor_close_each_stop_once() {
    let fixture = Fixture::with_streams(two_monitor_streams("A-first", true)).await;
    fixture.create_monitors(&["A", "B"]).await;
    let response = timeout(DEADLINE, fixture.start()).await.unwrap().unwrap();
    assert_eq!(response.0, 0);
    fixture
        .close(SESSION, "org.freedesktop.impl.portal.Session")
        .await;
    // Closing again must be a no-op: the session already elected one closer.
    let _ = fixture
        .client
        .call_method(
            Some(BACKEND),
            SESSION,
            Some("org.freedesktop.impl.portal.Session"),
            "Close",
            &(),
        )
        .await;
    assert_eq!(fixture.stops.load(Ordering::SeqCst), 1);
}

#[cfg(feature = "picker")]
#[tokio::test]
async fn remote_start_succeeds_without_second_prompt_when_single_shared_is_remembered() {
    let fixture = Fixture::with_streams_and_remote(Fixture::default_streams(), true).await;
    fixture
        .create_remote_session(
            3,
            crate::session::SourceKind::Monitor("TEST-OUTPUT".into()),
            &["TEST-OUTPUT"],
            false,
        )
        .await;
    fixture.set_remote_reply(
        vec![("TEST-OUTPUT".into(), "riri-1".into(), 0, 0, 1920, 1080, 1.0)],
        false,
    );

    let response = timeout(DEADLINE, fixture.remote_start())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        response.0, 0,
        "Start should succeed after remembered consent"
    );
    assert_eq!(fixture.remote.begins.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.remote.ends.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.stops.load(Ordering::SeqCst), 0);

    let streams: Vec<(u32, HashMap<String, OwnedValue>)> =
        response.1["streams"].clone().try_into().unwrap();
    assert_eq!(streams.len(), 1);
    assert_eq!(streams[0].0, 42);
    let mapping: String = streams[0].1["mapping_id"].clone().try_into().unwrap();
    assert_eq!(mapping, "riri-1");
    let record = fixture.table.get(SESSION).await.unwrap();
    assert_eq!(record.state, crate::session::CaptureState::Started);
    assert_eq!(record.streams.len(), 1);

    fixture
        .close(SESSION, "org.freedesktop.impl.portal.Session")
        .await;
    assert_eq!(fixture.remote.ends.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.stops.load(Ordering::SeqCst), 1);
    fixture
        .assert_unexported(SESSION, "org.freedesktop.impl.portal.Session")
        .await;
    assert!(!fixture.table.contains(SESSION).await);
}

#[cfg(feature = "picker")]
#[tokio::test]
async fn remote_start_begin_refusal_returns_failure_without_end_or_capture() {
    let fixture = Fixture::with_streams_and_remote(Fixture::default_streams(), true).await;
    fixture
        .create_remote_session(
            3,
            crate::session::SourceKind::Monitor("TEST-OUTPUT".into()),
            &["TEST-OUTPUT"],
            false,
        )
        .await;
    fixture.set_remote_reply(Vec::new(), true);

    let response = timeout(DEADLINE, fixture.remote_start())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.0, 2);
    assert_eq!(fixture.remote.begins.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.remote.ends.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.stops.load(Ordering::SeqCst), 0);
    let record = fixture.table.get(SESSION).await.unwrap();
    assert_eq!(record.state, crate::session::CaptureState::Created);

    // A later close has no lease to end and removes the session locally.
    fixture
        .close(SESSION, "org.freedesktop.impl.portal.Session")
        .await;
    assert_eq!(fixture.remote.ends.load(Ordering::SeqCst), 0);
}

#[cfg(feature = "picker")]
#[tokio::test]
async fn remote_start_empty_reply_releases_lease_once() {
    let fixture = Fixture::with_streams_and_remote(Fixture::default_streams(), true).await;
    fixture
        .create_remote_session(
            3,
            crate::session::SourceKind::Monitor("TEST-OUTPUT".into()),
            &["TEST-OUTPUT"],
            false,
        )
        .await;
    fixture.set_remote_reply(Vec::new(), false);

    let response = timeout(DEADLINE, fixture.remote_start())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.0, 2);
    assert_eq!(fixture.remote.begins.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.remote.ends.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.stops.load(Ordering::SeqCst), 0);
}

#[cfg(feature = "picker")]
#[tokio::test]
async fn remote_start_geometry_mismatch_releases_lease_and_stops_capture_once() {
    let fixture = Fixture::with_streams_and_remote(Fixture::default_streams(), true).await;
    fixture
        .create_remote_session(
            3,
            crate::session::SourceKind::Monitor("TEST-OUTPUT".into()),
            &["TEST-OUTPUT"],
            false,
        )
        .await;
    // The compositor claims a size different from the stream's real Parameters.
    fixture.set_remote_reply(
        vec![("TEST-OUTPUT".into(), "riri-1".into(), 0, 0, 1280, 720, 1.0)],
        false,
    );

    let response = timeout(DEADLINE, fixture.remote_start())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.0, 2);
    assert_eq!(fixture.remote.begins.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.remote.ends.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.stops.load(Ordering::SeqCst), 1);
}

#[cfg(feature = "picker")]
#[tokio::test]
async fn remote_start_rejects_wrong_mapping_shape_before_capture() {
    let fixture = Fixture::with_streams_and_remote(Fixture::default_streams(), true).await;
    fixture
        .create_remote_session(
            3,
            crate::session::SourceKind::Monitor("TEST-OUTPUT".into()),
            &["TEST-OUTPUT"],
            false,
        )
        .await;
    // Wrong output for the frozen screen set, plus an empty mapping id.
    fixture.set_remote_reply(
        vec![("OTHER-OUTPUT".into(), "".into(), 0, 0, 1920, 1080, 1.0)],
        false,
    );

    let response = timeout(DEADLINE, fixture.remote_start())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.0, 2);
    assert_eq!(fixture.remote.ends.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.stops.load(Ordering::SeqCst), 0);
}

#[cfg(feature = "picker")]
#[tokio::test]
async fn remote_stream_notify_routes_absolute_input_by_node_id_and_mapping_id() {
    let fixture = Fixture::with_streams_and_remote(Fixture::default_streams(), true).await;
    fixture
        .create_remote_session(
            3,
            crate::session::SourceKind::Monitor("TEST-OUTPUT".into()),
            &["TEST-OUTPUT"],
            false,
        )
        .await;
    fixture.set_remote_reply(
        vec![("TEST-OUTPUT".into(), "riri-1".into(), 0, 0, 1920, 1080, 1.0)],
        false,
    );
    let response = timeout(DEADLINE, fixture.remote_start())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.0, 0);

    fixture
        .remote_notify_absolute(42, 960.0, 540.0)
        .await
        .unwrap();
    let notifies = fixture.notifies();
    assert_eq!(notifies.len(), 1);
    assert_eq!(notifies[0].session, SESSION);
    assert_eq!(notifies[0].method, "PointerMotionAbsolute");
    let mapping = String::try_from(notifies[0].fields["mapping_id"].clone()).unwrap();
    assert_eq!(mapping, "riri-1");
    let x = f64::try_from(notifies[0].fields["x"].clone()).unwrap();
    let y = f64::try_from(notifies[0].fields["y"].clone()).unwrap();
    assert!((x - 0.5).abs() < 1e-9, "x={x}");
    assert!((y - 0.5).abs() < 1e-9, "y={y}");

    // A node id that was never part of the session is rejected before the compositor sees it.
    let err = fixture
        .remote_notify_absolute(999, 0.0, 0.0)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("not part of this session"),
        "{err}"
    );
    assert_eq!(fixture.notifies().len(), 1);

    // Relative pointer notification uses the legacy path too.
    fixture.remote_notify_relative(4.0, -6.0).await.unwrap();
    let notifies = fixture.notifies();
    assert_eq!(notifies.len(), 2);
    assert_eq!(notifies[1].method, "PointerMotion");
    assert_eq!(
        notifies[1]
            .fields
            .get("dx")
            .and_then(|v| f64::try_from(v.clone()).ok()),
        Some(4.0)
    );
    assert_eq!(
        notifies[1]
            .fields
            .get("dy")
            .and_then(|v| f64::try_from(v.clone()).ok()),
        Some(-6.0)
    );
}

#[cfg(feature = "picker")]
#[tokio::test]
async fn remote_start_reply_carries_v5_stream_mapping_for_absolute_input() {
    let fixture = Fixture::with_streams_and_remote(Fixture::default_streams(), true).await;
    fixture
        .create_remote_session(
            3,
            crate::session::SourceKind::Monitor("TEST-OUTPUT".into()),
            &["TEST-OUTPUT"],
            false,
        )
        .await;
    fixture.set_remote_reply(
        vec![("TEST-OUTPUT".into(), "riri-7".into(), 0, 0, 1920, 1080, 1.0)],
        false,
    );
    let response = timeout(DEADLINE, fixture.remote_start())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.0, 0);
    let streams: Vec<(u32, HashMap<String, OwnedValue>)> =
        response.1["streams"].clone().try_into().unwrap();
    assert_eq!(streams[0].0, 42);
    let mapping: String = streams[0].1["mapping_id"].clone().try_into().unwrap();
    assert_eq!(mapping, "riri-7");
    // Start exposes the node id the client addresses over Notify, and the same mapping is what
    // the compositor receives from the portal notify path.
    let record = fixture.table.get(SESSION).await.unwrap();
    assert_eq!(record.streams[0].node_id, 42);
    assert_eq!(record.streams[0].mapping_id.as_deref(), Some("riri-7"));
    assert_eq!(record.streams[0].size, Some((1920, 1080)));
}

#[cfg(not(feature = "picker"))]
#[tokio::test]
async fn remote_start_without_picker_is_denied_before_begin_portal() {
    let fixture = Fixture::with_streams_and_remote(Fixture::default_streams(), true).await;
    fixture
        .create_remote_session(
            3,
            crate::session::SourceKind::Monitor("TEST-OUTPUT".into()),
            &["TEST-OUTPUT"],
            false,
        )
        .await;
    let response = timeout(DEADLINE, fixture.remote_start())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.0, 1);
    assert_eq!(fixture.remote.begins.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.remote.ends.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.stops.load(Ordering::SeqCst), 0);
}
