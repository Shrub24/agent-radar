# The tmux server

Why Radar's tmux invocations treat the agents' server as something they use and
never start — the parts the code alone cannot explain.

## No tmux command Radar runs may start the server it names

**Id:** ec4bd1ba-9335-43f1-a7be-030cbac73428
**Type:** decision
**Status:** active
**Evidence:** confirmed
**Source:** the intermittent `a_tmux_pane_from_another_server_generation_is_never_closed` failure ("the tmux unit did not start"), traced 2026-12-23
**Verification:** corroborated — a stray server was caught in the daemon's observer scope (`radar-<hex>-main.scope`) while the restarted unit failed; `no_command_starts_the_server_it_names` fails without `-N`; 22 control-plane runs under full CPU load show the failure no more
**Revisit when:** Radar needs to create a tmux server outside its systemd unit, which would contradict the unit's own ownership

Every tmux command Radar runs passes `-N`: the adapter's commands, the control-mode observer, the terminal that `attach` opens and the workspace host's inner attach. Each fails while the server is down instead of starting one.

**Reason:** the agents' server is its unit's (`radar-tmux@.service` runs `tmux -D`, with a readiness gate). `attach-session`, like `new-session`, starts a server when none answers, and the observer retries its control client every `POLL` while the server is down. After a `kill-server`, a retry could start a server of the same name inside the daemon's own scope, outside the unit. The unit restarted next connected to that server instead of serving, and failed its readiness. The stray server also escapes every generation fence keyed to the unit's process.

**Rejected alternative:** stop the observer from retrying while the server is down. Only the observer was caught, but every other command that can start a server (`new-session`, `attach-session` from `attach` or the workspace host) would be the same fault waiting for its turn.
