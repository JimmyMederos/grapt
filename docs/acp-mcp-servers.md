# MCP servers from an ACP client

`session/new`, `session/load`, `session/resume` and `session/fork` accept
`mcpServers`. Those servers belong to the session they were given to.

- Only that session's turns see and call their tools. Another session in the
  same `cwd` does not, whatever it was opened with.
- Two sessions may each bring a server of the same name. Each gets its own
  process, with its own command and environment.
- A fork starts with the servers passed to `session/fork`, never its parent's.
  A subagent has its own session, so it does not inherit them either.
- A session's own server hides a configured server of the same name, for that
  session only.
- `cwd` may be written in any equivalent spelling. On Windows neither letter case
  nor the choice of `\` or `/` makes a different folder.

Servers from `grapt.json` and user configuration are unchanged: every session in
the folder can use them.

## When they stop

Deleting the session ends its servers at once. After `session/close`, or when the
client goes away, they end once the service's window grace (30 seconds by default)
passes with no other client attached to the session. Attaching again within that
time keeps the ones already running, and adds any new ones.

## Capability

The `initialize` result says that a build behaves this way:

```json
{
  "agentCapabilities": {
    "mcpCapabilities": {
      "http": true,
      "sse": false,
      "_meta": {
        "grapt/mcpServers": { "scope": "session", "normalizedCwd": true }
      }
    }
  }
}
```

A client that gives sessions different identities through their MCP servers should
check for `scope: "session"`. Earlier builds shared such servers across the folder
and do not send this entry.
