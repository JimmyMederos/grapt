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
- A question one of these servers asks (MCP elicitation) belongs to the session
  too. Clients showing other sessions in the folder neither see nor answer it.
  During an ACP prompt it is treated like every other question the session asks:
  the protocol cannot show one, so it is cancelled and the prompt goes on.
- `cwd` may be written in any equivalent spelling. On Windows neither letter case
  nor the choice of `\` or `/` makes a different folder.

Servers from `grapt.json` and user configuration are unchanged: every session in
the folder can use them.

## Attaching again

Every `session/new`, `session/load`, `session/resume` and `session/fork` names the
session's whole set, and that set replaces the one before it:

- A server named with the same configuration keeps running. It is not restarted.
- A new name, or a changed configuration, starts a server.
- A name that is left out is withdrawn, and its server ends. An empty or missing
  `mcpServers` withdraws them all.
- One list may not name a server twice. The request fails with invalid params, and
  changes nothing.

The set changes as a whole and last, so an attach that fails before then changes
nothing. If the attach fails once the set may have changed, the client's previous
set is put back, or none if it had not attached to the session before. A server that
fails to start does not fail the attach; it is tried again when it is next needed.

A session has one set, not one for each client. When two clients attach to the same
session, the last attach decides, also for the other client's turns. A client that
wants to keep the servers another client gave the session has to name them itself.

## When they stop

Deleting the session ends its servers at once. After `session/close`, or when the
client goes away, they end once the service's window grace (30 seconds by default)
passes with no other client attached to the session. This also holds for a session
that was started without a client and keeps running without one.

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
