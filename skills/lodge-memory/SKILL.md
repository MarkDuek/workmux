---
name: lodge-memory
description: Propose concise, durable Lodge agent memory updates after meaningful discoveries or user requests.
---

Identify important reusable facts, decisions, and preferences. Avoid temporary details, duplicates, and sensitive data. Never directly edit Lodge memory files. Propose an update for human review instead.

Choose `global` for agent-wide knowledge or `project` for knowledge specific to the current registered project. Read the appropriate existing memory first, preserve its contents, and prepare the complete updated file. Submit it on stdin:

```sh
workmux memory propose --session SESSION_ID --scope project <<'LODGE_MEMORY'
Complete revised memory text goes here.
LODGE_MEMORY
```

Use the Lodge workmux executable and session ID from the session instructions (replace `workmux` and `SESSION_ID` above), and a unique quoted heredoc delimiter that does not appear in the content. Tell the user that the proposal awaits review in the dashboard Agents tab (`m`). Do not approve proposals yourself. The user must reselect the agent to refresh memory after approval. This policy is a behavioral guardrail, not a filesystem security boundary.
