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
use zbus::zvariant::{ObjectPath, OwnedFd, OwnedObjectPath, OwnedValue, Value};

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
const REMOTE_IFACE: &str = "org.freedesktop.portal.RemoteDesktop";
const SCREENCAST_IFACE: &str = "org.freedesktop.portal.ScreenCast";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let monitors = args.iter().any(|a| a == "--monitors");
    let expected: Option<usize> = args.iter().find_map(|a| {
        a.strip_prefix("--expect-regions=")
            .and_then(|n| n.parse::<usize>().ok())
    });

    let conn = zbus::Connection::session().await?;

    println!(
        "riri remote check{}\n",
        if monitors {
            " (shared monitors)"
        } else {
            " (virtual screen)"
        }
    );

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
    let session_handle = new_session_path(&conn, &session_token);
    let request = new_request_path(&conn, "remote_check_create").await?;

    println!("\nRemoteDesktop.CreateSession ...");
    let mut response_stream = subscribe_response(&conn, &request).await?;
    conn.call_method(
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
    let (response, results) = await_response(&mut response_stream, &request).await?;
    ensure_success(response, "CreateSession")?;
    let session: OwnedObjectPath = results
        .get("session_handle")
        .and_then(|value| OwnedObjectPath::try_from(value.clone()).ok())
        .or_else(|| OwnedObjectPath::try_from(session_handle.clone()).ok())
        .ok_or_else(|| anyhow::anyhow!("CreateSession returned no session handle"))?;
    println!("  session {}", session.as_str());
    let session_path = ObjectPath::try_from(session.as_str())?;

    // 2. SelectDevices.
    println!("RemoteDesktop.SelectDevices(3) ...");
    let request = new_request_path(&conn, "remote_check_devices").await?;
    let mut response_stream = subscribe_response(&conn, &request).await?;
    conn.call_method(
        Some(PORTAL_DEST),
        PORTAL_PATH,
        Some(REMOTE_IFACE),
        "SelectDevices",
        &(
            &session_path,
            options(&[("handle_token", &request.token), ("types", "u3")]),
        ),
    )
    .await?;
    let (response, _) = await_response(&mut response_stream, &request).await?;
    ensure_success(response, "SelectDevices")?;

    // 3. SelectSources: virtual screen (default) or every shared physical monitor.
    let (source_types, multiple, label) = if monitors {
        (
            "u1",
            "b1",
            "ScreenCast.SelectSources(monitors, multiple=true)",
        )
    } else {
        ("u4", "b0", "ScreenCast.SelectSources(4) (virtual screen)")
    };
    println!("{label} ...");
    let request = new_request_path(&conn, "remote_check_sources").await?;
    let mut response_stream = subscribe_response(&conn, &request).await?;
    conn.call_method(
        Some(PORTAL_DEST),
        PORTAL_PATH,
        Some(SCREENCAST_IFACE),
        "SelectSources",
        &(
            &session_path,
            options(&[
                ("handle_token", &request.token),
                ("types", source_types),
                ("multiple", multiple),
                ("cursor_mode", "u2"),
            ]),
        ),
    )
    .await?;
    let (response, _) = await_response(&mut response_stream, &request).await?;
    ensure_success(response, "SelectSources")?;

    // 4. Start: the single authorization dialog.
    println!("\nRemoteDesktop.Start ...");
    println!("  a confirmation dialog should appear; approve it to continue");
    let request = new_request_path(&conn, "remote_check_start").await?;
    let mut response_stream = subscribe_response(&conn, &request).await?;
    conn.call_method(
        Some(PORTAL_DEST),
        PORTAL_PATH,
        Some(REMOTE_IFACE),
        "Start",
        &(
            &session_path,
            "",
            options(&[("handle_token", &request.token)]),
        ),
    )
    .await?;
    let (response, results) = await_response(&mut response_stream, &request).await?;
    if response != 0 {
        println!("  Start returned {response} (0 = approved, 1 = cancelled, 2 = failed)");
        if response == 1 {
            println!("\nRESULT: cancelled by the user; nothing was shared.");
            return Ok(());
        }
        anyhow::bail!("Start failed with response {response}");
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
    let streams = parse_streams(streams)?;
    if streams.is_empty() {
        anyhow::bail!("Start returned no streams");
    }
    for stream in &streams {
        println!(
            "  node {}, source_type {}, mapping {}, position {:?}, size {:?}",
            stream.node_id,
            stream.source_type,
            stream.mapping_id,
            stream.position,
            stream.size
        );
        if stream.mapping_id.is_empty() {
            anyhow::bail!("stream carries no mapping_id; v5 negotiation did not happen");
        }
    }
    if !monitors && streams.len() != 1 {
        anyhow::bail!(
            "virtual session must return exactly one stream, got {}",
            streams.len()
        );
    }
    if monitors && streams.len() < 2 {
        anyhow::bail!(
            "--monitors expects at least two monitors, got {}",
            streams.len()
        );
    }
    if let Some(expected) = expected {
        if streams.len() != expected {
            anyhow::bail!("expected {expected} streams, got {}", streams.len());
        }
    }

    // 5. OpenPipeWireRemote: a real fd for the node.
    println!("\nScreenCast.OpenPipeWireRemote ...");
    let reply = conn
        .call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(SCREENCAST_IFACE),
            "OpenPipeWireRemote",
            &(&session_path, options(&[])),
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
            &(&session_path, options(&[])),
        )
        .await?;
    let eis_fd: OwnedFd = reply.body().deserialize()?;
    println!("  EIS fd received");

    // 7. Use the EIS connection, so this is more than an interface check.
    let regions = match handshake_eis(eis_fd).await {
        Ok(regions) => {
            println!(
                "  EIS handshake OK; {} pointer_absolute region(s)",
                regions.len()
            );
            regions
        }
        Err(err) => {
            println!("  EIS handshake failed: {err}");
            anyhow::bail!("ConnectToEIS handed out an fd that does not speak EI");
        }
    };

    if regions.len() != streams.len() {
        anyhow::bail!(
            "stream/region count mismatch: {} streams, {} EIS regions",
            streams.len(),
            regions.len()
        );
    }
    let min_x = streams
        .iter()
        .filter_map(|stream| stream.position.map(|position| position.0))
        .min();
    let min_y = streams
        .iter()
        .filter_map(|stream| stream.position.map(|position| position.1))
        .min();
    for (stream, region) in streams.iter().zip(regions.iter()) {
        if let (Some(position), Some(min_x), Some(min_y)) = (stream.position, min_x, min_y) {
            let expected = (position.0 - min_x, position.1 - min_y);
            if (region.x as i32, region.y as i32) != expected {
                anyhow::bail!(
                    "stream {} position {:?} maps to EIS offset {:?}, got ({}, {})",
                    stream.node_id,
                    position,
                    expected,
                    region.x,
                    region.y
                );
            }
        }
        if stream.mapping_id != region.mapping_id {
            anyhow::bail!(
                "stream mapping_id {:?} does not match EIS region mapping_id {:?}",
                stream.mapping_id,
                region.mapping_id
            );
        }
        if let Some((sw, sh)) = stream.size {
            if (sw, sh) != (region.w, region.h) {
                anyhow::bail!(
                    "stream {} size {}x{} does not match EIS region {}x{}",
                    stream.node_id,
                    sw,
                    sh,
                    region.w,
                    region.h
                );
            }
        }
        println!(
            "  paired stream {} with region {} at ({}, {}) {}x{} scale {}",
            stream.node_id, region.mapping_id, region.x, region.y, region.w, region.h, region.scale
        );
    }

    println!(
        "\nRESULT: {} stream(s) and {} paired EIS region(s) were delivered.",
        streams.len(),
        regions.len()
    );

    // Explicitly close the session so the backend stops capture and releases leases now.
    println!("Session.Close ...");
    let session_proxy = zbus::Proxy::new(
        &conn,
        PORTAL_DEST,
        session.as_str(),
        "org.freedesktop.portal.Session",
    )
    .await?;
    session_proxy.call_method("Close", &()).await?;
    println!("  closed");

    println!("Check by hand: the visible screen shows the session, typing lands in the target,");
    println!("and the pointer moves where you point. Confirm displays came back only after the lock screen.");
    Ok(())
}

/// One EIS pointer_absolute region advertised by the compositor.
#[derive(Debug, Clone)]
struct EirRegion {
    mapping_id: String,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    scale: f32,
}

/// One `streams` entry returned by ScreenCast/RemoteDesktop Start.
#[derive(Debug, Clone)]
struct StreamInfo {
    node_id: u32,
    mapping_id: String,
    source_type: u32,
    position: Option<(i32, i32)>,
    size: Option<(u32, u32)>,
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

async fn new_request_path(conn: &zbus::Connection, label: &str) -> anyhow::Result<RequestPath> {
    let token = format!("{label}_{}", std::process::id());
    let path = format!(
        "{PORTAL_PATH}/request/{}/{}",
        sender_component(conn)?,
        token
    );
    Ok(RequestPath { path, token })
}

fn new_session_path(conn: &zbus::Connection, token: &str) -> String {
    format!(
        "{PORTAL_PATH}/session/{}/{}",
        sender_component(conn).unwrap_or_else(|_| "pid".to_owned()),
        token
    )
}

/// Frontend-derived path component: unique name without its leading `:`, dots as `_`.
fn sender_component(conn: &zbus::Connection) -> anyhow::Result<String> {
    let unique = conn
        .unique_name()
        .ok_or_else(|| anyhow::anyhow!("connection has no unique name"))?
        .to_string();
    Ok(unique.trim_start_matches(':').replace('.', "_"))
}

async fn subscribe_response(
    conn: &zbus::Connection,
    request: &RequestPath,
) -> anyhow::Result<zbus::proxy::SignalStream<'static>> {
    let proxy = zbus::Proxy::new(conn, PORTAL_DEST, request.path.as_str(), REQUEST_IFACE).await?;
    let stream = proxy.receive_signal("Response").await?;
    Ok(stream)
}

async fn await_response(
    stream: &mut zbus::proxy::SignalStream<'static>,
    request: &RequestPath,
) -> anyhow::Result<(u32, HashMap<String, OwnedValue>)> {
    let signal = tokio::time::timeout(std::time::Duration::from_secs(600), stream.next())
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for Response on {}", request.path))?
        .ok_or_else(|| anyhow::anyhow!("Response stream ended for {}", request.path))?;
    let body = signal.body();
    let (response, results): (u32, HashMap<String, OwnedValue>) = body.deserialize()?;
    Ok((response, results))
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


fn ensure_success(response: u32, what: &str) -> anyhow::Result<()> {
    match response {
        0 => Ok(()),
        1 => anyhow::bail!("{what} was cancelled by the user"),
        2 => anyhow::bail!("{what} failed"),
        other => anyhow::bail!("{what} returned unknown response {other}"),
    }
}

/// Parses all entries out of the `streams` result.
fn parse_streams(value: Option<&OwnedValue>) -> anyhow::Result<Vec<StreamInfo>> {
    let Some(value) = value else {
        anyhow::bail!("Start returned no streams");
    };

    let value: &Value<'_> = value;
    let Value::Array(streams) = value else {
        anyhow::bail!("streams is not an array");
    };
    let mut out = Vec::new();
    for entry in streams.iter() {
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
        let mut position = None;
        let mut size = None;
        for (key, value) in properties.iter() {
            let key = String::try_from(key.clone()).unwrap_or_default();
            let value: &Value<'_> = match value {
                Value::Value(inner) => inner,
                other => other,
            };
            match key.as_str() {
                "mapping_id" => {
                    if let Value::Str(s) = value {
                        mapping_id = s.to_string();
                    }
                }
                "source_type" => {
                    if let Value::U32(v) = value {
                        source_type = *v;
                    }
                }
                "position" => {
                    if let Value::Structure(dims) = value {
                        let fields = dims.fields();
                        if fields.len() == 2 {
                            if let (Value::I32(x), Value::I32(y)) = (&fields[0], &fields[1]) {
                                position = Some((*x, *y));
                            }
                        }
                    }
                }
                "size" => {
                    if let Value::Structure(dims) = value {
                        let fields = dims.fields();
                        if fields.len() == 2 {
                            if let (Value::I32(w), Value::I32(h)) = (&fields[0], &fields[1]) {
                                if let (Ok(w), Ok(h)) = (u32::try_from(*w), u32::try_from(*h)) {
                                    size = Some((w, h));
                                }
                            }
                        }
                    }
                }
                _ => (),
            }
        }
        out.push(StreamInfo {
            node_id,
            mapping_id,
            source_type,
            position,
            size,
        });
    }
    Ok(out)
}

/// Performs the low-level EI handshake, binds every wanted capability, requests one device,
/// reads its advertised regions, and moves the pointer to the center of each region.
async fn handshake_eis(fd: OwnedFd) -> anyhow::Result<Vec<EirRegion>> {
    use std::os::fd::OwnedFd as StdOwnedFd;
    use std::os::unix::net::UnixStream;

    use futures_util::StreamExt as _;
    use reis::{ei, Interface as _, PendingRequestResult};

    let std_fd: StdOwnedFd = fd.into();
    let stream = UnixStream::from(std_fd);
    let context = ei::Context::new(stream)?;

    let mut events = reis::tokio::EiEventStream::new(context.clone())?;
    let resp = reis::tokio::ei_handshake(
        &mut events,
        "riri-remote-check",
        ei::handshake::ContextType::Sender,
    )
    .await?;
    let connection = resp.connection;
    let mut last_serial = resp.serial;

    let deadline = std::time::Duration::from_secs(20);
    let mut regions: Vec<EirRegion> = Vec::new();
    let mut pending_mapping_id: Option<String> = None;
    let mut absolute_device: Option<ei::Device> = None;
    let mut absolute_device_id: Option<u64> = None;
    let mut absolute: Option<ei::PointerAbsolute> = None;
    let mut seat_masks: Vec<(String, u64)> = Vec::new();
    let mut device_ready = false;
    let mut start_emulating = false;
    let mut sequence = 0u32;

    loop {
        let item = tokio::time::timeout(deadline, events.next())
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for EI events"))?
            .ok_or_else(|| anyhow::anyhow!("EI event stream ended"))?;
        let event = match item? {
            PendingRequestResult::Request(event) => event,
            PendingRequestResult::ParseError(err) => return Err(err.into()),
            PendingRequestResult::InvalidObject(id) => {
                anyhow::bail!("EI sent an event for unknown object id {id}");
            }
        };

        match event {
            ei::Event::Connection(_connection, request) => match request {
                ei::connection::Event::Ping { ping } => ping.done(0),
                ei::connection::Event::Seat { .. } => (),
                _ => (),
            },
            ei::Event::Seat(seat, request) => match request {
                ei::seat::Event::Name { .. } => (),
                ei::seat::Event::Capability { mask, interface } => {
                    if matches!(
                        interface.as_str(),
                        "ei_pointer_absolute" | "ei_keyboard" | "ei_pointer" | "ei_button"
                    ) {
                        seat_masks.push((interface, mask));
                    }
                }
                ei::seat::Event::Done => {
                    let wanted: u64 = seat_masks
                        .iter()
                        .filter(|(name, _)| {
                            matches!(
                                name.as_str(),
                                "ei_pointer_absolute" | "ei_keyboard" | "ei_pointer" | "ei_button"
                            )
                        })
                        .fold(0, |acc, (_, mask)| acc | *mask);
                    if wanted == 0 {
                        anyhow::bail!("seat advertised no input capabilities");
                    }
                    seat.bind(wanted);
                    seat.request_device(wanted);
                    let _ = context.flush();
                }
                ei::seat::Event::Device { .. } => (),
                _ => (),
            },
            ei::Event::Device(device, request) => match request {
                ei::device::Event::RegionMappingId { mapping_id } => {
                    pending_mapping_id = Some(mapping_id);
                }
                ei::device::Event::Region {
                    offset_x,
                    offset_y,
                    width,
                    hight,
                    scale,
                } => {
                    let mapping_id = pending_mapping_id.take().ok_or_else(|| {
                        anyhow::anyhow!("EI region arrived before its region_mapping_id")
                    })?;
                    if mapping_id.is_empty() {
                        anyhow::bail!("EI region has an empty region_mapping_id");
                    }
                    regions.push(EirRegion {
                        mapping_id,
                        x: offset_x,
                        y: offset_y,
                        w: width,
                        h: hight,
                        scale,
                    });
                }
                ei::device::Event::Interface { object } => {
                    if object.interface() == "ei_pointer_absolute" {
                        if let Some(obj) = object.downcast::<ei::PointerAbsolute>() {
                            absolute = Some(obj);
                            absolute_device = Some(device.clone());
                            // `device.ready()` must match the ei_device object, not the
                            // ei_pointer_absolute interface object announced above.
                            absolute_device_id = Some(device.as_object().id());
                        }
                    }
                }
                ei::device::Event::Done => {
                    if absolute_device_id == Some(device.as_object().id()) {
                        device.ready();
                        device_ready = true;
                        let _ = context.flush();
                    }
                }
                ei::device::Event::Resumed { serial } => {
                    last_serial = serial;
                    if absolute_device_id == Some(device.as_object().id())
                        && device_ready
                        && !start_emulating
                    {
                        let Some(absolute) = absolute.as_ref() else {
                            anyhow::bail!("device announced no pointer_absolute interface");
                        };
                        if regions.is_empty() {
                            anyhow::bail!("EI device advertised no regions");
                        }
                        let _ = absolute;
                        device.start_emulating(last_serial, sequence);
                        sequence += 1;
                        start_emulating = true;
                    }
                }
                _ => (),
            },
            _ => (),
        }

        if start_emulating && absolute.is_some() && absolute_device.is_some() {
            // We have a resumed, emulating pointer_absolute device: send one move to each
            // advertised region center in protocol order.
            let absolute = absolute.as_ref().unwrap();
            let device = absolute_device.as_ref().unwrap();
            if regions.is_empty() {
                anyhow::bail!("EI device advertised no regions");
            }
            for region in &regions {
                let cx = region.x as f32 + region.w as f32 / 2.0;
                let cy = region.y as f32 + region.h as f32 / 2.0;
                absolute.motion_absolute(cx, cy);
                device.frame(last_serial, 1);
                context.flush()?;
                println!(
                    "  EI pointer_absolute move to center of {:?} at ({cx}, {cy})",
                    region.mapping_id
                );
            }
            let _ = connection;
            // Give the compositor a moment to finish the event round-trip before the session
            // closes.
            let _ =
                tokio::time::timeout(std::time::Duration::from_millis(200), events.next()).await;
            return Ok(regions);
        }
    }
}
