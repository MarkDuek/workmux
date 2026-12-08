---
title: workmux project
description: Register local project directories.
---

Register a logical project root independently of Git:

```bash
workmux project add "My project" ~/Projects/my-project
workmux project list
workmux project edit <id> --name "New name" --directory ~/Projects/new-path
workmux project remove <id>
```

Projects can also be managed in the dashboard's Projects tab. Registrations are
stored in `$XDG_STATE_HOME/lodge/projects/` (default
`~/.local/state/lodge/projects/`). Removing a registration never deletes the
project directory or its contents.
