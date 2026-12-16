# Installing riri as a niri-compatible package

riri installs exactly like biri: as a package that **provides** and **conflicts**
with `niri`, so it replaces an installed `niri`/`biri` without changing
`/usr/bin/niri`, `niri-session`, `~/.config/niri/config.kdl`, the `niri` desktop
identity or the `niri-ipc` compatibility surface.

## Build

The recipe builds the checkout it sits in. Build outside the tree so no
`src/`/`pkg/` directories land in the repository:

```sh
rm -rf /tmp/riri-pkg && mkdir -p /tmp/riri-pkg && cd /tmp/riri-pkg
cp /data/code/rust/riri/packaging/arch/riri-git/PKGBUILD .
export RIRI_ROOT=/data/code/rust/riri
makepkg -f
```

Two packages come out:

| package | contents |
| --- | --- |
| `riri-git` | `usr/bin/niri`, `usr/bin/riri-sunshine`, `niri-session`, session files, completions, shaders. Provides and conflicts with `niri`. |
| `riri-portal-git` | `usr/lib/riri-portal`, `riri.portal`, D-Bus activation file, `riri-portal.service`, portal routing files. |

Depends on `riri-git=$pkgver`.

Build both binaries with the `remote` feature, which is what adds
`org.riri.Remote1`, EIS and the privacy shield. The manifest keeps a default
build possible, so the feature is opt-in in the recipe:

```sh
cargo build --locked --release -p niri --bin niri --features remote
cargo build --locked --release -p niri --bin riri-sunshine --features remote
cargo build --locked --release --manifest-path portal/Cargo.toml
```

## Install

```sh
pkexec pacman -U riri-git-*.pkg.tar.zst riri-portal-git-*.pkg.tar.zst
```

`pacman` will offer to remove `niri`/`biri`/`biri-git` because of the conflicts.
The existing `niri-screenshare` package keeps working and keeps owning
`niri.portal`; riri's backend is a separate BusName, so neither replaces the
other. Remove `niri-screenshare` only if you want riri to be the sole
ScreenCast backend.

Log out and back in for the session to use the new binary.

## Portal routing: the one thing a package cannot do for you

The compositor hard-sets `XDG_CURRENT_DESKTOP=niri` (`src/main.rs`), so
`xdg-desktop-portal` reads `niri-portals.conf`, not `riri-portals.conf`. The
package installs both:

- `/usr/share/xdg-desktop-portal/niri-portals.conf` — read in a real session;
  adds `ScreenCast=riri` and `RemoteDesktop=riri` while keeping biri's other keys.
- `/usr/share/xdg-desktop-portal/riri-portals.conf` — read only when a session
  brands itself `riri` (the staging tree does).

A **user-level** `~/.config/xdg-desktop-portal/portals.conf` outranks every file
under `/usr/share` — the directory takes precedence over the filename. If it
exists and pins ScreenCast elsewhere, no package can override it. Check:

```sh
cat ~/.config/xdg-desktop-portal/portals.conf
```

A current machine has `org.freedesktop.impl.portal.ScreenCast=niri`, which sends
ScreenCast to `niri-screenshare` and leaves RemoteDesktop unrouted. To use riri:

```sh
rm ~/.config/xdg-desktop-portal/portals.conf
```

or edit it to the same two keys the packaged file uses. Removing it restores the
distribution routing, which the package then supplements.

## Verify after install

```sh
# the compositor still identifies as niri and keeps its version surface
/usr/bin/niri --version
niri msg version

# both interfaces are reachable through the frontend
busctl --user introspect org.freedesktop.portal.Desktop \
    /org/freedesktop/portal/desktop | grep -iE 'ScreenCast|RemoteDesktop'
```

`org.riri.Remote1` only exists in a session started with `--session` and
`RIRI_REMOTE=1`; the packaged `niri.service` uses `--session`, so set
`RIRI_REMOTE=1` in the environment that starts the session (for example
`systemctl --user set-environment RIRI_REMOTE=1`) before relying on remote
control. Without it the session keeps working and only remote control is off.

## What this does not claim

- Installed ≠ verified end-to-end. Frames, input delivery, lock-screen ordering
  and two-monitor behaviour still need a real session and a real client.
- The recipe is a local development recipe, not an AUR submission.
- `arch=(x86_64 aarch64)` matches biri's, but only x86_64 is built and checked here.
