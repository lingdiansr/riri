//! `riri-sunshine`: the `do` / `undo` / `stop` helper Sunshine calls around a session.
//!
//! Sunshine's `global_prep_cmd` runs `do` when an application starts and `undo` when it stops. The
//! helper does not own the session: it asks the compositor for a lease over the private
//! `org.riri.Remote1` interface and records the generation it was granted, so `undo` ends exactly
//! that lease and a late or duplicated `undo` cannot disturb a newer session.
//!
//! The marker file lives in `$XDG_RUNTIME_DIR` with mode 0600 and is written atomically. If it
//! cannot be written, the lease is released immediately rather than being left unownable.
//!
//! What this does *not* claim: `undo` is not a network disconnect event, and Sunshine's `resume`
//! is not a new `do`. A new stream size requires the client to start the application again.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use clap::{Parser, Subcommand};
use zbus::blocking::Connection;

const REMOTE_DEST: &str = "org.riri.Remote1";
const REMOTE_PATH: &str = "/org/riri/Remote1";
const REMOTE_IFACE: &str = "org.riri.Remote1";

#[derive(Parser)]
#[command(name = "riri-sunshine", about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Prepare a session: create the private screen and take the display lease.
    Do {
        /// Explicit output scale, 1.0..=4.0. Omitted means "estimate from the frame".
        #[arg(long)]
        scale: Option<f64>,
    },
    /// End the session this invocation prepared.
    Undo,
    /// End a session because the Sunshine service is going away.
    Stop,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Command::Do { scale } => do_session(scale),
        Command::Undo => end_session(EndReason::Undo),
        Command::Stop => end_session(EndReason::Stop),
    }
}

fn do_session(scale: Option<f64>) -> anyhow::Result<()> {
    let invocation = invocation_id()?;

    // Sunshine puts the client's requested frame in the environment. Missing values are fine; a
    // half-given size is not, because guessing the other half would change the aspect ratio.
    let width = env_number("SUNSHINE_CLIENT_WIDTH")?;
    let height = env_number("SUNSHINE_CLIENT_HEIGHT")?;
    let fps = env_number("SUNSHINE_CLIENT_FPS")?;

    let conn = session_connection()?;

    // Verify we are talking to a real riri session before doing anything visible.
    if !remote_available(&conn) {
        bail!(
            "this session does not serve org.riri.Remote1; start riri with --session and RIRI_REMOTE=1"
        );
    }

    let width = width.unwrap_or(0);
    let height = height.unwrap_or(0);
    if (width == 0) != (height == 0) {
        bail!("SUNSHINE_CLIENT_WIDTH and SUNSHINE_CLIENT_HEIGHT must be set together");
    }

    let reply = conn
        .call_method(
            Some(REMOTE_DEST),
            REMOTE_PATH,
            Some(REMOTE_IFACE),
            "BeginSunshine",
            &(
                invocation.clone(),
                width,
                height,
                fps.unwrap_or(0),
                scale.unwrap_or(0.0),
            ),
        )
        .context("BeginSunshine failed")?;

    let generation: u64 = reply
        .body()
        .deserialize()
        .context("could not read the lease generation")?;

    // Record the generation before returning success: an `undo` that cannot find its marker must
    // not leave a lease nobody owns.
    if let Err(err) = write_marker(&invocation, generation) {
        let _ = conn.call_method(
            Some(REMOTE_DEST),
            REMOTE_PATH,
            Some(REMOTE_IFACE),
            "EndSunshine",
            &(invocation, generation),
        );
        return Err(err).context("released the lease because its marker could not be written");
    }

    eprintln!("riri-sunshine: session prepared (generation {generation})");
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndReason {
    /// Sunshine stopped the application.
    Undo,
    /// The service is exiting.
    Stop,
}

impl EndReason {
    fn label(self) -> &'static str {
        match self {
            Self::Undo => "undo",
            Self::Stop => "stop",
        }
    }
}

fn end_session(reason: EndReason) -> anyhow::Result<()> {
    let invocation = invocation_id()?;
    let Some(generation) = read_marker(&invocation)? else {
        // Nothing was prepared by this invocation: a duplicated or stale call is a no-op, so it
        // must not end whatever session is current.
        eprintln!(
            "riri-sunshine: {} found no prepared session for this invocation",
            reason.label()
        );
        return Ok(());
    };

    let conn = session_connection()?;
    conn.call_method(
        Some(REMOTE_DEST),
        REMOTE_PATH,
        Some(REMOTE_IFACE),
        "EndSunshine",
        &(invocation.clone(), generation),
    )
    .with_context(|| format!("EndSunshine ({}) failed", reason.label()))?;

    // The marker is consumed only after the compositor accepted the end, so a failed end can be
    // retried instead of silently orphaning the lease.
    remove_marker(&invocation)?;
    eprintln!(
        "riri-sunshine: session ended ({}) for generation {generation}",
        reason.label()
    );
    Ok(())
}

fn session_connection() -> anyhow::Result<Connection> {
    Connection::session().context("could not connect to the session bus")
}

fn remote_available(conn: &Connection) -> bool {
    conn.call_method(
        Some(REMOTE_DEST),
        REMOTE_PATH,
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &(REMOTE_IFACE, "Available"),
    )
    .ok()
    .and_then(|reply| {
        let value: zbus::zvariant::OwnedValue = reply.body().deserialize().ok()?;
        match &*value {
            zbus::zvariant::Value::Bool(available) => Some(*available),
            _ => None,
        }
    })
    .unwrap_or(false)
}

/// `INVOCATION_ID` identifies this start of the Sunshine unit, so a marker from an earlier start
/// can never be mistaken for this one.
fn invocation_id() -> anyhow::Result<String> {
    match std::env::var("INVOCATION_ID") {
        Ok(value) if !value.trim().is_empty() => Ok(value),
        _ => bail!(
            "INVOCATION_ID is unset; riri-sunshine only runs under the Sunshine systemd unit"
        ),
    }
}

fn env_number(key: &str) -> anyhow::Result<Option<u32>> {
    match std::env::var(key) {
        Ok(value) if !value.trim().is_empty() => {
            let parsed: u32 = value
                .trim()
                .parse()
                .with_context(|| format!("{key} is not a number: {value:?}"))?;
            Ok(Some(parsed))
        }
        _ => Ok(None),
    }
}

fn marker_path(invocation: &str) -> anyhow::Result<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("XDG_RUNTIME_DIR is unset"))?;
    Ok(marker_path_in(Path::new(&runtime), invocation))
}

/// Marker location inside a given runtime directory.
///
/// Split out so the tests can exercise the file handling without mutating the process environment,
/// which is shared by every test in the binary.
fn marker_path_in(runtime: &Path, invocation: &str) -> PathBuf {
    runtime.join(format!("riri-sunshine-{invocation}"))
}

fn write_marker(invocation: &str, generation: u64) -> anyhow::Result<()> {
    let path = marker_path(invocation)?;
    write_marker_at(&path, generation)
}

fn write_marker_at(path: &Path, generation: u64) -> anyhow::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    let tmp = path.with_extension("tmp");

    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            // 0600: the marker names a live lease, so only this user may read or forge it.
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("could not create {}", tmp.display()))?;
        writeln!(file, "{generation}")?;
        file.sync_all()?;
    }

    std::fs::rename(&tmp, path).with_context(|| format!("could not install {}", path.display()))?;
    Ok(())
}

fn read_marker(invocation: &str) -> anyhow::Result<Option<u64>> {
    let path = marker_path(invocation)?;
    read_marker_at(&path)
}

fn read_marker_at(path: &Path) -> anyhow::Result<Option<u64>> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("could not read {}", path.display())),
    };
    Ok(content.trim().parse::<u64>().ok())
}

fn remove_marker(invocation: &str) -> anyhow::Result<()> {
    let path = marker_path(invocation)?;
    remove_marker_at(&path)
}

fn remove_marker_at(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("could not remove {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_runtime(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "riri-sunshine-{tag}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn marker_path_lives_in_the_runtime_dir() {
        let path = marker_path_in(Path::new("/run/user/1000"), "abc123");
        assert_eq!(path, PathBuf::from("/run/user/1000/riri-sunshine-abc123"));
    }

    #[test]
    fn marker_round_trips_and_is_removed() {
        let dir = temp_runtime("roundtrip");
        let path = marker_path_in(&dir, "inv-roundtrip");

        assert_eq!(read_marker_at(&path).unwrap(), None);

        write_marker_at(&path, 42).unwrap();
        assert_eq!(read_marker_at(&path).unwrap(), Some(42));

        // Overwriting is allowed: a second `do` in the same unit start replaces the generation.
        write_marker_at(&path, 43).unwrap();
        assert_eq!(read_marker_at(&path).unwrap(), Some(43));

        remove_marker_at(&path).unwrap();
        assert_eq!(read_marker_at(&path).unwrap(), None);
        // Removing twice is not an error.
        remove_marker_at(&path).unwrap();

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn marker_file_is_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_runtime("perm");
        let path = marker_path_in(&dir, "perm-check");

        write_marker_at(&path, 7).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "marker must not be world-readable");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_garbage_marker_reads_as_absent() {
        let dir = temp_runtime("garbage");
        let path = marker_path_in(&dir, "garbage");

        std::fs::write(&path, "not a number\n").unwrap();
        assert_eq!(read_marker_at(&path).unwrap(), None);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn end_reason_labels_are_stable() {
        assert_eq!(EndReason::Undo.label(), "undo");
        assert_eq!(EndReason::Stop.label(), "stop");
    }

    #[test]
    fn env_numbers_reject_non_numbers() {
        std::env::set_var("RIRI_TEST_NUM", "1920");
        assert_eq!(env_number("RIRI_TEST_NUM").unwrap(), Some(1920));

        std::env::set_var("RIRI_TEST_NUM", "");
        assert_eq!(env_number("RIRI_TEST_NUM").unwrap(), None);

        std::env::set_var("RIRI_TEST_NUM", "abc");
        assert!(env_number("RIRI_TEST_NUM").is_err());
    }
}
