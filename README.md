<h1 align="center">riri</h1>
<p align="center"><strong>remote-niri</strong> — a niri-compatible Wayland compositor that can be driven and captured remotely.</p>

riri is a fork of [biri](https://github.com/barrulus/biri), itself a fork of
[niri](https://github.com/niri-wm/niri). It keeps niri's session, configuration
and IPC surface exactly as they are, and adds a complete remote-desktop path:
a private virtual screen, an EIS input channel, and an
`xdg-desktop-portal` backend that serves `ScreenCast` **and** `RemoteDesktop`
from one process.

> [!IMPORTANT]
> Everything documented for upstream niri still applies: `niri-session`,
> `~/.config/niri/config.kdl`, `niri msg`, the `niri` desktop identity and the
> `niri-ipc` protocol are unchanged. The binary is still installed as
> `/usr/bin/niri`, and the package `provides`/`conflicts` niri the same way biri
> does, so it replaces an existing niri or biri install in place.
>
> Bugs you hit here should be reported to this repository, not to upstream niri.

## What riri adds

| Piece | What it does |
| --- | --- |
| `remote` feature | Adds the remote lease, EIS server, privacy shield and the `org.riri.Remote1` D-Bus service. Opt-in, so a plain niri build stays possible. |
| `riri-portal` | A portal backend on `org.freedesktop.impl.portal.desktop.riri` serving `org.freedesktop.impl.portal.ScreenCast` (v5) and `org.freedesktop.impl.portal.RemoteDesktop` (v2). Both interfaces share one session table. |
| Privacy shield | A private session creates a virtual output, proves it renders, then stops every physical connector from scanning out. They come back only after the session lock has *confirmed rendered*, never on a timer or a process exit code. |
| EIS input | Remote pointer and keyboard arrive over EIS and are fed through the compositor's normal input path, so binds, focus and client events behave exactly as they do for a local device. |
| `riri-sunshine` | `do`/`undo`/`stop` helper for Sunshine's `global_prep_cmd`, with a generation marker so a stale invocation cannot release a newer session. |
| `riri-stage` | Writes an installable staging tree so the portal, D-Bus activation and routing files can be tested without touching the system. |

Input can never lift the privacy shield: neither the local desk nor the remote
client wakes the physical screens while a private session holds the lease, and
an early unlock by the lock program keeps the shield and re-requests the lock.

## Building

The compositor needs the same dependencies as niri. The remote path also needs
PipeWire and (for the portal) GTK4 + libadwaita.

```sh
cargo build --release --features remote --bin niri --bin riri-sunshine

# The portal has its own manifest and lockfile; it is deliberately excluded from
# the compositor workspace so GTK4 and Tokio never enter that build.
cargo build --release --manifest-path portal/Cargo.toml
```

## Installing on Arch Linux

`packaging/arch/riri-git/PKGBUILD` builds two packages: `riri-git` (compositor,
provides/conflicts niri) and `riri-portal-git` (the backend). See
[its README](./packaging/arch/riri-git/README.md) for the procedure, including
the one routing file a package cannot install over a user's own
`~/.config/xdg-desktop-portal/portals.conf`.

## Layout

| Path | Contents |
| --- | --- |
| `src/remote/` | Lease state machine, privacy shield, EIS, input mapping, Sunshine cast tracking |
| `src/dbus/riri_remote.rs` | `org.riri.Remote1`, the compositor side the portal talks to |
| `src/bin/` | `riri-sunshine`, `riri-stage` |
| `portal/` | The portal backend (vendored from niri-screenshare; see `portal/UPSTREAM.md`) |
| `packaging/arch/` | Arch packaging recipe and install notes |

## Credits

riri is built on the work of others and keeps their licenses:

- [niri](https://github.com/niri-wm/niri) by Ivan Molodetskikh — the compositor this is a fork of.
- [biri](https://github.com/barrulus/biri) — the fork riri branches from.
- [niri-screenshare](https://github.com/pantarune/niri-screenshare) by pantarune — the portal backend vendored in `portal/`.

Licensed under GPL-3.0-or-later, the same as niri.
