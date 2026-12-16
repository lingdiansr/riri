# Drop-in for a test Sunshine user unit.
#
# Install it against the *test* instance only:
#   systemctl --user edit app-dev.lizardbyte.app.Sunshine.service
# then paste this file, replacing @PREFIX@ with the staging root.
#
# The single cleanup entry point here is `riri-sunshine stop`; do not also enable the machine's
# existing screen-on script for the same unit, or the display would be restored twice by two
# different owners.

[Service]
# The helper needs the unit's invocation id and the session bus of the riri session.
Environment=RIRI_REMOTE=1
ExecStopPost=@PREFIX@/usr/bin/riri-sunshine stop
