# Contributing to riri

riri is a fork of [biri](https://github.com/barrulus/biri), which is a fork of
[niri](https://github.com/niri-wm/niri). This repository tracks upstream niri
and adds a remote-desktop path; contributions are welcome for both.

## Where to report what

- **Bugs in riri's own code** (the portal backend, `src/remote/`, the privacy
  shield, the packaging) → [open an issue](https://github.com/lingdiansr/riri/issues/new).
- **Bugs that also happen on upstream niri** → report them
  [upstream](https://github.com/niri-wm/niri/issues) instead. Duplicating a
  working upstream bug here just splits the fix.
- **Bugs that also happen on biri but not on niri** → mention it, but the fix
  likely belongs with biri's authors.
- **Ideas and questions** → [discussions](https://github.com/lingdiansr/riri/discussions)
  once enabled, otherwise an issue.

When reporting a bug, say what you observed and keep what you suspect separate.
"Remote input darkens the screen" is a report; "remote input calls
`activate_monitors`" is a hypothesis, and it helps more when labelled as one.

For anything touching the privacy shield or the portal, include:

- `riri -V` (or `niri -V`) and your distribution
- the backend in use: `busctl --user list | grep portal`
- `riri-portal check` output
- the relevant part of `journalctl --user -u niri`

## Development

### Branches

`main-riri` carries the remote-desktop work. It merges upstream niri and biri,
so keep changes that only exist here in that branch; a later sync then does not
have to unpick them.

### Building and testing

```sh
# The compositor. `remote` is opt-in.
cargo build --features remote --bin niri --bin riri-sunshine
cargo test --features remote --lib

# The portal has its own manifest and lockfile, excluded from the workspace so
# GTK4 and Tokio never enter the compositor build.
cargo build --manifest-path portal/Cargo.toml
cargo test --manifest-path portal/Cargo.toml

# rustfmt.toml uses unstable options, so formatting has to run on nightly.
cargo +nightly fmt --all -- --check
cargo +nightly fmt --manifest-path portal/Cargo.toml -- --check
```

CI runs all of the above plus a packaging build and a D-Bus contract check; see
`.github/workflows/riri.yml`. Running the same commands locally before pushing
saves a round trip.

### Testing the privacy shield

The shield has its own tests (`src/tests/remote_shield.rs`) because the failure
mode is silent: a compositor that repaints a shielded output looks fine until
someone else is in the room. If you change anything that can reach
`activate_monitors`, `set_monitors_active`, or the session-lock handlers, run
that file and add a case for your path.

Anything that needs a real GPU, a real session lock or a real client cannot be
verified in CI. Say which parts you actually observed when you open a pull
request; "the tests pass" is not the same as "the screens stayed off".

## Style

- Follow the surrounding code; the compositor follows upstream niri's
  conventions and the portal follows upstream niri-screenshare's.
- Comments should explain why a constraint exists, not restate the code. The
  privacy and ownership rules in `src/remote/` are the kind of thing a future
  reader cannot re-derive, so they are documented in place.
- Keep the `remote` feature optional: a build without it must still compile and
  pass its tests.
- Do not add a second way to do something that already exists here. The portal
  and the compositor each own their side of the D-Bus boundary; a helper that
  duplicates it will drift.

## LLM-assisted contributions

LLM-assisted and LLM-generated contributions are welcome, including code, tests,
documentation and reviews. If you use an LLM you are responsible for its output:
review it, check that it does what it claims, and follow through on review
feedback. State which parts you verified by running them and which parts you did
not; an unreviewed patch that claims a behaviour it never exercised costs more
time than it saves.

## License

riri is GPL-3.0-or-later, inherited from niri. By contributing you agree your
work is licensed the same way.
