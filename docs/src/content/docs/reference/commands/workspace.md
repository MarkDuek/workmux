---
title: workmux workspace
description: Manage project workspace directories.
---

```bash
workmux project list
workmux workspace list <project-id>
workmux workspace add <project-id> ~/scratch
workmux workspace default <project-id> <workspace-id>
workmux workspace remove <project-id> <workspace-id>
```

Listing discovers Git worktrees inside the project root. Ordinary directories
and directories outside the project can be added manually. Removing a
workspace never deletes its files; it stays excluded from discovery until
explicitly added again. Adding it again restores its existing ID.
Discovery does not follow symlinked directories; add those paths manually.

In the dashboard's Projects tab, select a project and press `w` to manage its
workspaces. Highlighting a row only changes the dashboard selection; `Enter`
sets the project's persistent default workspace.
