mod consent;
mod niri_ipc;
mod remote_desktop;
mod screencast;
mod session;

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(std::io::stderr)
        .init();

    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("check") | Some("--check") => cmd_check(),
        Some("forget-remote") | Some("--forget-remote") => {
            cmd_forget_remote(args.next().as_deref())
        }
        Some("list-remote") | Some("--list-remote") => cmd_list_remote(),
        Some("--picker") | Some("--debug-picker") => {
            #[cfg(feature = "picker")]
            {
                match screencast::run_picker_process() {
                    Some(screencast::DebugPickerChoice::Monitor(name)) => {
                        println!("M:{name}");
                    }
                    Some(screencast::DebugPickerChoice::Window(id)) => {
                        println!("W:{id}");
                    }
                    Some(screencast::DebugPickerChoice::AllMonitors) => {
                        println!("ALL");
                    }
                    Some(screencast::DebugPickerChoice::ApproveRemote) => {
                        println!("A:");
                    }
                    None => {
                        std::process::exit(1);
                    }
                }
                Ok(())
            }
            #[cfg(not(feature = "picker"))]
            {
                anyhow::bail!("--picker requires building with --features picker");
            }
        }
        // Remote-control confirmation, used by the picker child for a RemoteDesktop session.
        Some("--confirm-remote") => {
            #[cfg(feature = "picker")]
            {
                match screencast::run_remote_confirm_process() {
                    Some((screencast::DebugPickerChoice::ApproveRemote, remember)) => {
                        println!("A:{}", u8::from(remember));
                        Ok(())
                    }
                    _ => {
                        // Any other outcome is a refusal; exit non-zero so the caller reads it as
                        // "not approved" rather than as an empty approval.
                        std::process::exit(1);
                    }
                }
            }
            #[cfg(not(feature = "picker"))]
            {
                anyhow::bail!("--confirm-remote requires building with --features picker");
            }
        }
        Some(arg) => {
            anyhow::bail!(
                "unknown argument: {arg}\nusage: riri-portal [check|--picker|--debug-picker|--confirm-remote|forget-remote [APP]|list-remote]"
            );
        }
        None => run_portal(),
    }
}

fn cmd_check() -> anyhow::Result<()> {
    println!("riri-portal check\n");

    print!("niri IPC ... ");
    match niri_ipc::focused_output_name() {
        Ok(name) => println!("OK (focused output: {name})"),
        Err(e) => println!("FAIL: {e}"),
    }

    for (label, name) in [
        ("portal backend", "org.freedesktop.impl.portal.desktop.riri"),
        ("compositor remote channel", "org.riri.Remote1"),
        ("frontend", "org.freedesktop.portal.Desktop"),
    ] {
        print!("{label} ... ");
        let out = std::process::Command::new("dbus-send")
            .args([
                "--session",
                "--dest=org.freedesktop.DBus",
                "--type=method_call",
                "--print-reply",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus.NameHasOwner",
                &format!("string:{name}"),
            ])
            .output();
        match out {
            Ok(o) if o.status.success() => {
                let stdout = String::from_utf8_lossy(&o.stdout);
                if stdout.contains("boolean true") {
                    println!("OK");
                } else {
                    println!("WARN: not on bus");
                }
            }
            _ => println!("WARN: dbus-send failed"),
        }
    }

    // Read-only: report which backend the session routes the two interfaces to. This deliberately
    // does not create or patch anything.
    print!("portal routing ... ");
    match portals_conf_path() {
        Some(path) if path.exists() => {
            let content = std::fs::read_to_string(&path).unwrap_or_default();
            let screencast = content.contains("ScreenCast=riri");
            let remote = content.contains("RemoteDesktop=riri");
            match (screencast, remote) {
                (true, true) => println!("OK (both interfaces -> riri)"),
                (true, false) => {
                    println!("PARTIAL: ScreenCast=riri, RemoteDesktop is not routed here")
                }
                (false, true) => {
                    println!("PARTIAL: RemoteDesktop=riri, ScreenCast is not routed here")
                }
                (false, false) => println!("WARN: neither interface routes to riri"),
            }
        }
        Some(path) => println!("WARN: {} not found", path.display()),
        None => println!("WARN: cannot determine the config directory"),
    }

    println!();
    Ok(())
}

fn cmd_list_remote() -> anyhow::Result<()> {
    let store = consent::ConsentStore::new();
    let remembered = store.list();
    if remembered.is_empty() {
        println!("no remembered remote-control approvals");
        return Ok(());
    }
    for entry in remembered {
        println!("{} devices={:#x}", entry.app_id, entry.devices);
    }
    Ok(())
}

fn cmd_forget_remote(app_id: Option<&str>) -> anyhow::Result<()> {
    let store = consent::ConsentStore::new();
    let removed = store.forget(app_id)?;
    match app_id {
        Some(app) => println!("forgot {removed} remembered approval(s) for {app}"),
        None => println!("forgot {removed} remembered approval(s)"),
    }
    Ok(())
}

fn portals_conf_path() -> Option<std::path::PathBuf> {
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            let home = std::env::var_os("HOME")?;
            Some(std::path::PathBuf::from(home).join(".config"))
        })?;
    Some(config_home.join("xdg-desktop-portal").join("portals.conf"))
}

#[tokio::main]
async fn run_portal() -> anyhow::Result<()> {
    tracing::info!("starting riri-portal");
    tracing::debug!("stale sessions from previous instance will be dropped");

    // Nothing is written to the user's configuration here. Portal selection is a decision the
    // session owner makes by installing riri-portals.conf into the session's XDG_DATA_DIRS; a
    // backend that silently rewrites ~/.config would steal ScreenCast from an existing session.
    let conn = zbus::connection::Builder::session()?.build().await?;
    // One registration path for both interfaces: `remote_desktop::register` exports ScreenCast
    // and RemoteDesktop over a single shared session table. Registering ScreenCast separately
    // first would leave RemoteDesktop holding a table ScreenCast never sees.
    remote_desktop::register(&conn).await?;

    conn.request_name("org.freedesktop.impl.portal.desktop.riri")
        .await?;

    tracing::info!("listening on org.freedesktop.impl.portal.desktop.riri");

    loop {
        tokio::time::sleep(std::time::Duration::from_secs(86400)).await;
    }
}
