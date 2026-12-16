# riri-portal

The portal backend for riri (remote-niri). It implements
`org.freedesktop.impl.portal.ScreenCast` **and**
`org.freedesktop.impl.portal.RemoteDesktop` from a single process on
`org.freedesktop.impl.portal.desktop.riri`.

This directory is a modified copy of
[niri-screenshare](https://github.com/pantarune/niri-screenshare) `v0.2.5`;
see [UPSTREAM.md](UPSTREAM.md) for the exact commit and the list of changes.

## What differs from upstream

- **Two interfaces, one session table.** ScreenCast and RemoteDesktop share one
  process, one D-Bus name and one record of live sessions, so a remote session
  cannot be cancelled by a screencast request or vice versa.
- **Renamed backend.** `org.freedesktop.impl.portal.desktop.riri`, package and
  binary `riri-portal`.
- **No global config writes.** Upstream's `ensure_portals_config()` wrote the
  user's `portals.conf`; the packaged files under
  `/usr/share/xdg-desktop-portal/` replace that.
- **riri's own compositor interface.** A remote session asks the compositor over
  `org.riri.Remote1` for a private virtual output and an EIS socket; the
  ScreenCast path still uses the existing Mutter-compatible
  `org.gnome.Mutter.ScreenCast` interface.

## Build

The portal has its own manifest and lockfile; it is excluded from the compositor
workspace so GTK4 and libadwaita never enter that build.

```sh
cargo build --release
```

The default build includes the GTK4 picker, which needs the `gtk4` and
`libadwaita` system packages. Build without it:

```sh
cargo build --release --no-default-features
```

## Install

The compositor repository ships the packaging for both parts:

```sh
cd /data/code/rust/riri
cp packaging/arch/riri-git/PKGBUILD /tmp/riri-pkg/
cd /tmp/riri-pkg && RIRI_ROOT=/data/code/rust/riri makepkg -f
```

See `packaging/arch/riri-git/README.md` for the full procedure, including the
one routing file a package cannot install over a user's own
`~/.config/xdg-desktop-portal/portals.conf`.

## Check a live session

```sh
riri-portal check
```

Reports whether the niri IPC socket is reachable, the backend name is on the
bus, the compositor's remote channel answers, and how the two interfaces are
routed.
