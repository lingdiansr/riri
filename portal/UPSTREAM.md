# Upstream provenance

This directory is a vendored copy of **niri-screenshare**, modified in place for
riri (remote-niri).

| field | value |
| --- | --- |
| upstream | https://github.com/pantarune/niri-screenshare |
| tag | `v0.2.5` |
| commit | `cc65ec6314a6d6844b051f6ce47104fed91d506e` |
| imported | `git fetch --depth=1 <url> refs/tags/v0.2.5` then `git archive <sha> \| tar -x -C portal` |
| upstream crate version | `0.2.2` (the tag and the manifest version differ upstream) |
| license | GPL-3.0-or-later, see `LICENSE` |

Local changes are tracked in the riri git history of this repository. The
directory has no `.git`, no submodules and no prebuilt binaries; it builds from
`portal/Cargo.toml` and `portal/Cargo.lock` only.

## Local deviations

- package and binary renamed to `riri-portal`
- portal backend name `org.freedesktop.impl.portal.desktop.riri`
- ScreenCast and RemoteDesktop served from one backend process sharing one
  session table
- `ensure_portals_config()` no longer writes the user's global portal config
