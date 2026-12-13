---
disable-model-invocation: true
description: Set the check the agent must pass before it may stop (no argument shows it)
argument-hint: <command>
allowed-tools: Bash(bash:*)
---

```!
bash "${CLAUDE_PLUGIN_ROOT}/scripts/gate.sh" check - <<'NK_GATE_EOF'
$ARGUMENTS
NK_GATE_EOF
```

Show the output above as it is. Add nothing else.
