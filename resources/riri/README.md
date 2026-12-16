# riri Sunshine test resources

These files configure a **test** Sunshine instance against a staged riri build. They are never
installed over a real user configuration.

| file | purpose |
| --- | --- |
| `sunshine-test.conf` | Sunshine config fragment: `wlr` capture of the `sunshine` virtual output, with `riri-sunshine do` / `undo` as `global_prep_cmd`. |
| `riri-sunshine.service.d` | User-unit drop-in giving the helper its cleanup entry point (`stop`). |

`@PREFIX@` is replaced by `riri-stage` with the absolute staging root.

## What riri guarantees, and what it does not

- `do` adapts the virtual screen to the frame Sunshine reports and takes the display lease.
- If `do` fails, the launch fails: no stream is published from the physical desktop.
- The compositor — not the helper process — restores the displays, and only after the lock screen
  is confirmed.

Not guaranteed by Sunshine's own hooks:

- `undo` is **not** a network-disconnect event; a client that vanishes without stopping the app is
  handled by the compositor's cast tracking, not by `undo`.
- `resume` is not a new `do`. Changing the Moonlight window size requires stopping and restarting
  the application so a new `do` runs; there is no live re-negotiation.
- The reported scale is an estimate from the requested frame unless the user passes `--scale`.
