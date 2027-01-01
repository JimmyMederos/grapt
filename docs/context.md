# Inspect instruction context

Use `/context` in the R TUI to inspect the selected session's **last-captured**
instruction state. The command is read-only: it does not refresh instruction
files, submit a model prompt, or create an instruction epoch.

The view shows instruction-key names and the captured `core/instructions` text,
including the instruction-file headings and contents that the session loaded.
Values of session instruction entries, including StateEngine packets, are not
shown. Before the first capture, it explicitly says instructions have not yet
been captured. If a file changes afterward, `/context` continues to show the
capture rather than claiming those newer bytes were sent to the model.

The same inspection is available through authenticated
`GET /api/session/{sessionID}/instructions/inspect`. It returns `captured`,
`ambient`, and `keys`. A missing session, corrupt captured history, or a failed
read remains an error, not an empty context. On TUI failure, the draft is kept.

## Sizes

`GET /api/session/{sessionID}/context` says what fills the session's context,
also read-only and from the last capture:

- `model`: the `providerID` and `modelID` the next turn runs, and
  `limit.context`, the context limit the model list states for it in tokens.
  No agent definition is read for it: for a session with no model of its own
  whose agent may pin one, it is the model that agent's newest answer ran on.
  What is not known is `null`.
- `captured`, and `instructions`: the `key` and size in `bytes` of each captured
  value. After a rewind there are none until the next turn captures them again.
  `withheld` marks a value the inspection above does not show; it is
  never shown here either.
- `parts`: stored sizes, all in bytes, of the history a request draws on, with
  `totalBytes` their sum. `conversationBytes` is prompts, notices and the
  model's text and reasoning; `toolResultsBytes` tool calls' arguments and
  outputs; `imageBytes` the images, `imageCount` of them; `summaryBytes` the
  summary that stands for compacted history; `opaqueBytes` what only its
  provider can read. History that a rewind hid or a compaction covers is not
  counted.
- `tokens`: what the provider reported for the newest answer still in context:
  `input` (not served from a cache), `output`, `cacheRead`, `cacheWrite` and
  `total`, each `null` if it was not reported. `null` if nothing was, whatever
  was reported for an older answer. Grapt's own estimates are left out.

Bytes are not tokens, and neither number is an estimate of the other. A request
can also be smaller than these sizes, where it carries a preview of a long tool
output, and it adds the system prompt and tool definitions, which are not
counted. History that is damaged, or too long to measure within the read bounds,
is an error, not a partial size.
