---
disable-model-invocation: true
description: Show how often the agent stopped and how often the check still failed
allowed-tools: Bash(bash:*)
---

!`bash "${CLAUDE_PLUGIN_ROOT}/scripts/gate.sh" tally`

Show the output above as it is. Add nothing else.
