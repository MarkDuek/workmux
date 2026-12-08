---
title: workmux daemon
description: Run the local project registry daemon.
---

```bash
workmux daemon start
workmux daemon status
workmux daemon stop
```

The daemon runs independently of the dashboard and multiplexers. It listens on
`$XDG_RUNTIME_DIR/lodge/daemon.sock`, or a private per-user directory under
`/tmp` when `XDG_RUNTIME_DIR` is unset. Project records stay in
`$XDG_STATE_HOME/lodge/projects/`. Existing project CLI and dashboard actions
continue to work without the daemon.

Send one JSON request on stdin:

```bash
printf '%s' '{"type":"project_list"}' | workmux daemon request
printf '%s' '{"type":"project_add","name":"Example","root":"/absolute/path"}' | workmux daemon request
printf '%s' '{"type":"project_edit","id":"0123456789abcdef","name":"Renamed","root":"/absolute/path"}' | workmux daemon request
printf '%s' '{"type":"project_remove","id":"0123456789abcdef"}' | workmux daemon request
```

Responses are JSON objects with `ok` and either `result` or `error`. Removing
a project unregisters it; it never deletes the directory.

## OpenCode sessions

Inside tmux, start the daemon and select a location:

```bash
workmux daemon start
workmux session new
```

Choose the current directory without a project, a registered project's root,
or one of its registered workspaces. The new OpenCode window opens in tmux.
Use `workmux session list` to see session IDs and `workmux session open ID` to
return to a running session.

In the dashboard's Projects tab, press `l` to launch in the selected project
root, or press `w` and then `l` to launch in the selected workspace.
Choose a saved Lodge agent or none when launching. In the Sessions tab, select
a Lodge session and press `a` to switch its agent without replacing the
conversation. Lodge identity is separate from OpenCode's Build/Plan profile.
Switching requires the installed OpenCode V2 status plugin and a fresh report
showing the bound root session; return from subagents or other sessions first.
If an update is uncertain, choose reconcile in the agent picker before switching.

Alternatively, send JSON requests directly:

```bash
printf '%s' '{"type":"workspace_list","project_id":"PROJECT_ID"}' | workmux daemon request
printf '%s' '{"type":"session_start","project_id":"PROJECT_ID","workspace_id":"WORKSPACE_ID","tmux_socket":"/absolute/path/to/tmux/socket","tmux_session":"SESSION_NAME"}' | workmux daemon request
printf '%s' '{"type":"session_list"}' | workmux daemon request
```

Inside tmux, `tmux display-message -p '#{socket_path}'` and
`tmux display-message -p '#{session_name}'` identify the target. The daemon
must have `opencode` on its PATH. It opens a detached window in that tmux
session; use the existing dashboard's Agents tab to monitor it. Run
`workmux setup` to install OpenCode's status plugin if needed.

Session records remain in `$XDG_STATE_HOME/lodge/sessions/` after the pane or
daemon exits. Their IDs are independent of panes; `running` reflects whether
the original tmux pane process is still present. Starting a session queues
OpenCode in the pane; it does not guarantee OpenCode initialized successfully.
Sessions are not automatically resumed after the pane closes.
