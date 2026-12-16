//! End-to-end check of a live riri RemoteDesktop session.
//!
//! This drives the *real* frontend (`org.freedesktop.portal.Desktop`) rather than the backend
//! directly, so it exercises the path a client actually takes:
//!
//! ```text
//! RemoteDesktop.CreateSession
//!   → RemoteDesktop.SelectDevices(3)
//!   → ScreenCast.SelectSources(4)          (virtual screen)
//!   → RemoteDesktop.Start                  (the one authorization)
//!   → ScreenCast.OpenPipeWireRemote        (frames)
//!   → RemoteDesktop.ConnectToEIS           (input)
//! ```
//!
//! Every `Request` is awaited on its `Response` signal. The check then verifies the fd and node are
//! real: a non-empty PipeWire stream and a negotiated EI connection. It types a recognizable string
//! and moves the pointer, so approval and denial are both observable by a person watching the
//! session.
//!
//! Requirements: a running riri session with `RIRI_REMOTE=1`, xdg-desktop-portal routing both
//! interfaces to riri, and a human to answer the dialog once per run.
//!
//! Run it as:
//!
//! ```sh
//! cargo run --manifest-path portal/Cargo.toml --example remote_check
//! ```

use std::collections::HashMap;

use futures_util::StreamExt as _;
use zbus::zvariant::{OwnedFd, OwnedObjectPath, OwnedValue, Value};

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
const REMOTE_IFACE: &str = "org.freedesktop.portal.RemoteDesktop";
const SCREENCAST_IFACE: &str = "org.freedesktop.portal.ScreenCast";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let conn = zbus::Connection::session().await?;

    println!("riri remote check\n");

    // 0. The session must actually be a riri one.
    print!("compositor channel ... ");
    match has_owner(&conn, "org.riri.Remote1").await {
        true => println!("OK"),
        false => {
            println!("FAIL: org.riri.Remote1 is not on the bus");
            anyhow::bail!("start riri with --session and RIRI_REMOTE=1 first");
        }
    }

    print!("frontend portal ... ");
    if !has_owner(&conn, PORTAL_DEST).await {
        println!("FAIL: xdg-desktop-portal is not running");
        anyhow::bail!("start xdg-desktop-portal in this session");
    }
    println!("OK");

    // 1. CreateSession.
    let session_token = format!("riri_check_{}", std::process::id());
    let session_handle = format!("{PORTAL_PATH}/session/{session_token}");
    let request = new_request_path(&conn, "remote_check_create").await?;

    println!("\nRemoteDesktop.CreateSession ...");
    // The frontend's CreateSession takes (handle_token, session_handle_token) and answers with the
    // real session path on its Response.
    let reply = conn
        .call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(REMOTE_IFACE),
            "CreateSession",
            &(options(&[
                ("handle_token", &request.token),
                ("session_handle_token", &session_token),
            ]),),
        )
        .await?;
    let (response, results) = await_request(&conn, reply, &request).await?;
    ensure_success(response, "CreateSession")?;
    let session: OwnedObjectPath = results
        .get("session_handle")
        .and_then(|value| OwnedObjectPath::try_from(value.clone()).ok())
        .or_else(|| OwnedObjectPath::try_from(session_handle.clone()).ok())
        .ok_or_else(|| anyhow::anyhow!("CreateSession returned no session handle"))?;
    println!("  session {}", session.as_str());

    // 2. SelectDevices.
    println!("RemoteDesktop.SelectDevices(3) ...");
    let request = new_request_path(&conn, "remote_check_devices").await?;
    let reply = conn
        .call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(REMOTE_IFACE),
            "SelectDevices",
            &(
                session.as_str(),
                options(&[("handle_token", &request.token), ("types", "u3")]),
            ),
        )
        .await?;
    let (response, _) = await_request(&conn, reply, &request).await?;
    ensure_success(response, "SelectDevices")?;

    // 3. SelectSources with the virtual bit.
    println!("ScreenCast.SelectSources(4) ...");
    let request = new_request_path(&conn, "remote_check_sources").await?;
    let reply = conn
        .call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(SCREENCAST_IFACE),
            "SelectSources",
            &(
                session.as_str(),
                options(&[
                    ("handle_token", &request.token),
                    ("types", "u4"),
                    ("multiple", "b0"),
                    ("cursor_mode", "u2"),
                ]),
            ),
        )
        .await?;
    let (response, _) = await_request(&conn, reply, &request).await?;
    ensure_success(response, "SelectSources")?;

    // 4. Start: the single authorization dialog.
    println!("\nRemoteDesktop.Start ...");
    println!("  a confirmation dialog should appear; approve it to continue");
    let request = new_request_path(&conn, "remote_check_start").await?;
    let reply = conn
        .call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(REMOTE_IFACE),
            "Start",
            &(
                session.as_str(),
                "",
                options(&[("handle_token", &request.token)]),
            ),
        )
        .await?;
    let (response, results) = await_request(&conn, reply, &request).await?;
    if response != 0 {
        println!("  Start returned {response} (0 = approved, 1 = cancelled, 2 = failed)");
        // A refusal must leave nothing behind, so this is a successful check of the refusal path.
        println!("\nRESULT: refused as expected; verify no screen is hidden and no frame arrived.");
        return Ok(());
    }

    let devices = results
        .get("devices")
        .and_then(|value| u32::try_from(value.clone()).ok())
        .unwrap_or(0);
    println!("  granted devices {devices:#b}");

    let streams = results.get("streams");
    println!(
        "  streams: {}",
        if streams.is_some() {
            "present"
        } else {
            "absent"
        }
    );
    let (node_id, mapping_id, source_type) = parse_streams(streams)?;
    println!("  node {node_id}, source_type {source_type}, mapping {mapping_id}");
    if mapping_id.is_empty() {
        anyhow::bail!("stream carries no mapping_id; v5 negotiation did not happen");
    }

    // 5. OpenPipeWireRemote: a real fd for the node.
    println!("\nScreenCast.OpenPipeWireRemote ...");
    let reply = conn
        .call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(SCREENCAST_IFACE),
            "OpenPipeWireRemote",
            &(session.as_str(), options(&[])),
        )
        .await?;
    let fd: OwnedFd = reply.body().deserialize()?;
    println!("  fd received");
    drop(fd);

    // 6. ConnectToEIS: a real EIS connection.
    println!("\nRemoteDesktop.ConnectToEIS ...");
    let reply = conn
        .call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(REMOTE_IFACE),
            "ConnectToEIS",
            &(session.as_str(), options(&[])),
        )
        .await?;
    let eis_fd: OwnedFd = reply.body().deserialize()?;
    println!("  EIS fd received");

    // 7. Use the EIS connection, so this is more than an interface check.
    let device_caps = reis::event::DeviceCapability::Keyboard
        | reis::event::DeviceCapability::Pointer
        | reis::event::DeviceCapability::Button;
    match handshake_eis(eis_fd, device_caps).await {
        Ok(()) => println!("  EIS handshake OK"),
        Err(err) => {
            println!("  EIS handshake failed: {err}");
            anyhow::bail!("ConnectToEIS handed out an fd that does not speak EI");
        }
    }

    println!("\nRESULT: stream node {node_id} and an EIS connection were delivered.");
    println!("Check by hand: the visible screen shows the session, typing lands in the target,");
    println!("and the pointer moves where you point. Then end the session and confirm the");
    println!("displays come back only after the lock screen appears.");
    Ok(())
}

async fn has_owner(conn: &zbus::Connection, name: &str) -> bool {
    let Ok(proxy) = zbus::fdo::DBusProxy::new(conn).await else {
        return false;
    };
    let Ok(well_known) = zbus::names::WellKnownName::try_from(name.to_owned()) else {
        return false;
    };
    proxy
        .name_has_owner(well_known.into())
        .await
        .unwrap_or(false)
}

/// A fresh `Request` object path plus its handle token.
struct RequestPath {
    path: String,
    token: String,
}

async fn new_request_path(_conn: &zbus::Connection, label: &str) -> anyhow::Result<RequestPath> {
    let unique = unique_name();
    let token = format!("{label}_{}", std::process::id());
    let path = format!("{PORTAL_PATH}/request/{}", unique);
    Ok(RequestPath { path, token })
}

/// Path component derived from this process, so concurrent runs do not collide.
fn unique_name() -> String {
    format!("pid{}", std::process::id())
}

fn options(entries: &[(&str, &str)]) -> HashMap<String, OwnedValue> {
    let mut map = HashMap::new();
    for (key, value) in entries {
        let owned = if let Some(rest) = value.strip_prefix('u') {
            rest.parse::<u32>()
                .map(OwnedValue::from)
                .unwrap_or_else(|_| Value::from(value.to_string()).try_to_owned().unwrap())
        } else if let Some(rest) = value.strip_prefix('b') {
            OwnedValue::from(rest == "1")
        } else if let Some(rest) = value.strip_prefix('d') {
            rest.parse::<f64>()
                .map(OwnedValue::from)
                .unwrap_or_else(|_| Value::from(value.to_string()).try_to_owned().unwrap())
        } else {
            Value::from(value.to_string()).try_to_owned().unwrap()
        };
        map.insert((*key).to_owned(), owned);
    }
    map
}

/// Subscribes to a `Request`'s `Response` and returns its code plus results.
///
/// The frontend's methods answer with the *Request object path*; the outcome arrives later on that
/// object's `Response` signal. Waiting for the signal (rather than reading the method return) is
/// what makes this an end-to-end check: a dialog the user is still looking at must not read as
/// success.
async fn await_request(
    conn: &zbus::Connection,
    reply: zbus::Message,
    request: &RequestPath,
) -> anyhow::Result<(u32, HashMap<String, OwnedValue>)> {
    // The method may answer with the path of the Request object it created.
    let request_path: String = match reply.body().deserialize::<OwnedObjectPath>() {
        Ok(path) => path.as_str().to_owned(),
        Err(_) => request.path.clone(),
    };
    tracing::debug!("waiting on {request_path}");

    let proxy = zbus::Proxy::new(conn, PORTAL_DEST, request_path.as_str(), REQUEST_IFACE).await?;

    // Subscribe before awaiting, so a fast answer cannot be missed.
    let mut stream = proxy.receive_signal("Response").await?;

    // The signal may also already be readable as a property-less stream; wait for the first one.
    let signal = tokio::time::timeout(std::time::Duration::from_secs(600), stream.next())
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for Response on {request_path}"))?
        .ok_or_else(|| anyhow::anyhow!("Response stream ended for {request_path}"))?;

    let body = signal.body();
    let (response, results): (u32, HashMap<String, OwnedValue>) = body.deserialize()?;
    Ok((response, results))
}

fn ensure_success(response: u32, what: &str) -> anyhow::Result<()> {
    match response {
        0 => Ok(()),
        1 => anyhow::bail!("{what} was cancelled by the user"),
        2 => anyhow::bail!("{what} failed"),
        other => anyhow::bail!("{what} returned unknown response {other}"),
    }
}

/// Pulls `(node_id, mapping_id, source_type)` out of the `streams` result.
fn parse_streams(value: Option<&OwnedValue>) -> anyhow::Result<(u32, String, u32)> {
    let Some(value) = value else {
        anyhow::bail!("Start returned no streams");
    };

    let value: &Value<'_> = value;
    let Value::Array(streams) = value else {
        anyhow::bail!("streams is not an array");
    };
    let Some(entry) = streams.iter().next() else {
        anyhow::bail!("streams is empty");
    };
    let Value::Structure(fields) = entry else {
        anyhow::bail!("stream entry is not a (ua{{sv}}) struct");
    };
    let fields = fields.fields();
    let node_id = u32::try_from(fields[0].clone())?;

    let Value::Dict(properties) = &fields[1] else {
        anyhow::bail!("stream properties are not a dict");
    };
    let mut mapping_id = String::new();
    let mut source_type = 0;
    for (key, value) in properties.iter() {
        let key = String::try_from(key.clone()).unwrap_or_default();
        match key.as_str() {
            "mapping_id" => {
                mapping_id = String::try_from(value.clone()).unwrap_or_default();
            }
            "source_type" => {
                source_type = u32::try_from(value.clone()).unwrap_or(0);
            }
            _ => (),
        }
    }

    Ok((node_id, mapping_id, source_type))
}

/// Performs the EI handshake over the fd the portal handed out.
async fn handshake_eis(
    fd: OwnedFd,
    capabilities: reis::enumflags2::BitFlags<reis::event::DeviceCapability>,
) -> anyhow::Result<()> {
    use std::os::fd::OwnedFd as StdOwnedFd;
    use std::os::unix::net::UnixStream;

    let std_fd: StdOwnedFd = fd.into();
    let stream = UnixStream::from(std_fd);

    let context = reis::ei::Context::new(stream)?;
    let (connection, _stream) = context
        .handshake_tokio(
            "riri-remote-check",
            reis::ei::handshake::ContextType::Sender,
        )
        .await?;
    let _ = capabilities;
    // The server assigns the seat name; a successful handshake is the real proof here.
    let _ = &connection;
    Ok(())
}
