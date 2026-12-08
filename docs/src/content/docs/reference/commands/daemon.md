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

### Inter-agent communication

`workmux session discover` outputs JSON containing saved agents, registered
projects, and running sessions, including stable references for an external fuzzy picker.
Assign or clear a session alias with `workmux session alias ID [ALIAS]`.
Aliases must be unique, use lowercase letters, digits or hyphens, and cannot
look like a 16-character session ID. Run `workmux setup` to install or update
the OpenCode V2 status plugin, which also provides the communication tools.
Inside an OpenCode conversation, `@agent:NAME` consults the saved agent, and
`@PROJECT/AGENT` consults it using the named project's memory. A project may be
specified by name or ID; ambiguous project names are rejected. Both use a fresh
child session, even if the agent already has running sessions.
`@agent-all:NAME` explicitly loads the agent's global memory and all project
memory files, including those belonging to unregistered projects. Each project
memory is labeled with its ID. Duplicate files for the same ID are an error.
`@session:ID` (or `@session:ALIAS`) messages that exact running session instead.
There is no fallback between consultation and messaging.

For a human sender, use `printf '%s' 'message' | workmux session send @session:ID`.
The recipient must be running and viewing its bound root OpenCode session.
OpenCode accepts messages into its native queue; acceptance does not mean the
recipient has processed them. If the outcome is uncertain, do not automatically
retry. Sender labels are routing metadata, not authenticated identity.

Ask to **consult** a saved agent to launch an OpenCode child with its identity,
global memory and the current project's memory, without a running Lodge session.
It reports back through OpenCode's child-session mechanism. It starts with
fresh context, so include relevant details in the request. Consultations use
the parent's model and workspace. `@PROJECT/AGENT` changes the memory scope,
not the working directory. Consultations are instructed not to submit Lodge
memory proposals; this is a behavioral guardrail, not an enforced boundary.

For messaging, ask for a reply when sending a question. The sender marks the
message as requesting a reply, and the recipient is instructed to send its
answer to the exact originating session without requesting another reply.
This is model-followed guidance, not a guarantee of delivery or exactly one reply.

### Agent memory

For a saved agent, Lodge loads `~/.lodge/AGENT/memory/global.md` and, when
the session has a registered project, `memory/projects/NAME--PROJECT_ID.md`
(or `memory/projects/PROJECT_ID.md`). Multiple files for the same ID are an
error; the name is a label and need not change when a project is renamed.
Project memory is shared between that project's workspaces. Missing files are
empty; each file is limited to 16 KiB. Use `workmux project list` to find IDs.
Unregistering and re-registering a project gives it a new ID; move its memory
file manually if needed.

Memory is captured when a session starts or an agent is selected. To reload
an edited memory file, select the agent again in the dashboard. Conversation
history remains visible after switching agents.

The bundled `lodge-memory` skill asks agents to propose concise updates rather
than edit memory directly. In a Lodge session, submit the complete proposed
file on stdin, choosing `global` or `project`:

```bash
workmux memory propose --scope project < proposed-memory.md
```

In the dashboard Agents tab, select the agent and press `m` to list proposals.
Use `j`/`k` to select, Enter to open a Vim or Neovim diff, or `d` to reject.
Edit the proposed side if desired, then run `:LodgeApprove` to save and approve;
ordinary editor exit cancels. A changed
memory file or proposal must be reviewed again. Approval writes atomically;
reselect the agent in each session to refresh its instructions. Proposals
remain bound to their original agent, project, scope and target after a switch.

Pending content is stored in `$XDG_STATE_HOME/lodge/memory-proposals/`; resolved
records retain metadata but not proposal content. The daemon socket and memory
files are accessible to processes running as the same user. An agent can
therefore invoke approval requests itself or edit files directly: the skill,
`AGENTS.md`, and review workflow are behavioral guardrails, **not an enforced
human-approval or filesystem security boundary**. External writers that ignore
Lodge's lock can race its conflict check.

An interrupted approval is reconciled when proposals are next listed: a
completed write is recorded as approved, an unchanged file returns to pending,
and any other result is marked uncertain for manual inspection. Lodge refuses
to approve changes to a symlinked memory file; update its target manually.
If editor submission fails, the dashboard shows the path to a preserved revision.
That private temporary file contains memory text; remove it after recovering it.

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
