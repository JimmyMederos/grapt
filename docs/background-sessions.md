# Background sessions and Git worktrees

Start a persistent service, then submit a prompt from your repository:

```sh
grapt service start --service /path/to/profile --product /path/to/grapt
grapt run --service /path/to/profile --background "Review the current changes"
```

The command returns the session and message IDs after admission. The service
continues execution when the CLI exits. Acceptance does not mean completion:
a queued prompt includes its blocking reason. Open the session in the native
TUI to read output and answer permission requests. The profile's service must
remain running. Background mode cannot use an embedded service or client-side
automatic permission replies (`--auto`, `--yolo`, `--dangerously-skip-permissions`).

Create an isolated checkout for a new session:

```sh
grapt run --service /path/to/profile --worktree ../review-task --background \
  "Inspect the repository and propose a fix"
```

The destination's parent directory must exist; the destination itself must not.
The checkout starts detached at the current committed HEAD. Uncommitted changes
stay in the source checkout. Running from a tracked subdirectory preserves that
relative working directory. Omit `--background` to follow the session's output
in the CLI. Worktree creation requires a local service on the same filesystem.

`--worktree` creates a new session; it cannot move a resumed or forked session.
Use the printed session ID with `--session` for later prompts. Worktrees are
retained, including after failed setup, and are never automatically deleted.

Follow output or interrupt the saved session:

```sh
grapt code --profile /path/to/profile --session <session-id>
```

The terminal shows live progress and the completed result. Ctrl+C interrupts
active work; completed file changes remain. Use `/quit` or press Ctrl+C twice
within 1.5 seconds to close the terminal. Quitting first stops the selected
Session's current response; the separately started persistent service and
independent Sessions remain running. `grapt attach` reads Session metadata;
use the TUI for output.

After restarting the same profile's service, open the printed session ID again
to read saved results. Inspect the execution status and files before retrying
unfinished work. Continue in that session and its existing checkout with:

```sh
grapt run --service /path/to/profile --session <session-id> --background \
  "Continue the review"
```

Use `--session` to keep that checkout. `--worktree` cannot be combined with an
existing session.

## Long shell commands

A `shell` call waits two minutes for its command, or as long as its
`timeout_ms` says, up to 10 minutes. A command that takes longer is not
stopped: it goes on in the background, as one started with `run_in_background`
does at once. The model ends its turn, nothing is asked of it while the command
runs, and the session is woken once with the exit code and the end of the
output. `grapt run` stays attached until then. At most, Anthropic is asked to
[keep the prompt cached](release-packaging/QUICKSTART.md#prompt-cache-lifetime).

A session may have four such commands at a time and a server 32. Interactive
sessions—including a headless-launched session resumed in an attached terminal
window—let each command run for at most two hours; headless `grapt run`
sessions without an attached window default to 10 minutes after any foreground
wait so a forgotten server or watcher cannot hold an unattended run for two
hours. Raise or lower the headless limit (from `1s` to `120m`) in your own user
configuration with `"headless_background_timeout"` (ignored for interactive
sessions and ignored in repository configuration) or for one run with
`grapt run --background-timeout <duration>`. While there is no place left, no more start in the
background, and a command that reaches its timeout is stopped there. Between
turns the terminal client shows "Background command running", and Esc or Ctrl+C
stops it like a running turn. Interrupting or deleting the session, a failed
turn, a used-up budget or step limit, and stopping the service all stop its
commands with every process they started. If the service ends without being
stopped, the next turn is told that the command's outcome is unknown.

A helper agent, a command typed by the user and an ephemeral session have no
background: their commands are stopped at the timeout, and the end of both
output streams is reported.

## Questions the assistant asks

`request_user_input` does not hold the session: the turn goes on and may end
with the question open. The answer or decline joins the next step of a running
turn, or wakes an idle session once. The turn it starts has only what is left of
the last run's step and budget limits; with none left, the answer waits for the
next prompt. A question stays open across a client
disconnect and a service restart, and an answer given just before the service
ended is delivered when it starts again. Interrupting the session withdraws its
open questions, and an answer that arrives while it is being stopped starts
nothing. Of two clients that answer one question, the second is told of
the conflict. A session keeps at most eight questions open.
A turn followed only to its end, as ACP does, waits for its answers instead.
See [Assistant questions](guides/COMPOSER.md#assistant-questions).

## Background notices for ACP clients

`grapt acp` shows a turn the session was woken for as `session/update`s, which
do not say when it is over. A client that sets `"grapt/backgroundEvents": true`
in the `_meta` of its `clientCapabilities` gets two more notifications. No other
client is sent either; `initialize` only lists them, under
`agentCapabilities._meta["grapt/backgroundEvents"]`.

`_grapt/background_turn_ended` follows the last update of such a turn, once:

```json
{"sessionId": "ses_1", "inputId": "msg_shell_wake_1", "stopReason": "end_turn"}
```

`inputId` is the background result that opened the turn. `stopReason` is
`end_turn`, `cancelled` or `failed`, the last with an `error` when there is a
message. A turn that a user's prompt joins is over for the background there,
with `end_turn`. A prompt's own end is its reply, and another client's prompt is
not reported.

`_grapt/background_work_ended` says that a helper or a command left running has
ended, also while a prompt runs:

```json
{"sessionId": "ses_1", "kind": "command", "id": "op_1", "status": "exited", "exitCode": 0, "inputId": "msg_shell_result_op_1"}
```

- `kind` is `command` or `helper`, and `id` the command's task or the helper's
  operation. `inputId` is the record of the result, which tells repeats apart.
- A command's `status` is `exited`, `signalled`, `timed_out`, `stopped` or
  `failed`; `exitCode` is there only if it exited.
- A new helper's `status` is `completed`, `failed` or `cancelled`, as the run
  that `spawn_agent` started ended, or `finished` when only its end is known.
  That is so for one that was started before the client attached or inside
  another tool, and for the work that `followup_task` gives a helper: the call
  only queues it, before it has an operation to follow. Such work is reported
  when it wakes the session, and not if a running turn reads its result first.

When a turn failed, the update that says why always comes before its
`_grapt/background_turn_ended`.

After a lost connection to the service, both are made up for from the session's
history, after the updates they follow. A turn's reason is then read from its
last answer. A command is reported once its record is found there. A helper that
was running before is asked for by its session: one that no longer runs and left
its answer unfinished was `cancelled`. Only the run that `spawn_agent` started
counts. If the helper has since run again and the two cannot be told apart, it
is `finished`. While the service cannot say, it is asked again a few times, and
after that the helper's wake still tells of its end. What another client's
prompt has since covered in history may stay unreported.

## Going back and reading context over ACP

An ACP client can also reach a few operations of the service's own API, for the
sessions it has attached. A client that sets `"grapt/api"` to `true` or to an
object in the `_meta` of its `clientCapabilities` can send the request
`_grapt/api`; to any other, that method does not exist. `initialize` lists the
operations under `agentCapabilities._meta["grapt/api"]`: previewing and doing a
rewind, an undo and a redo, listing messages, inspecting instructions, and the
[context sizes](context.md#sizes). No other operation can be reached this way.

```json
{"sessionId": "ses_1", "operation": "grapt.session.rewind.preview", "body": {"prompts": 1}}
```

`body` is the operation's own request. `v2.message.list` takes a `query` of
`limit`, `order` and `cursor`. The answer is the service's, a refusal too:

```json
{"status": 200, "body": {"data": {}}}
```

- An answer too long for one line comes as `{"status": 200, "part": "...",
  "next": "..."}`. Send `{"next": "..."}` alone for the part after it, until
  `next` is `null`; the parts join to the JSON text of the body. Each `next`
  works once, for a minute, and until its session is closed, even if it is
  attached again. Of many long answers left unread, the oldest are dropped.
- `{"status": 409, "body": null}`, with any status from 400 up, is a refusal
  whose own text could not be given.
- `{"status": null, "outcome": "unknown"}` means the request was sent and its
  answer was lost, or came after the session was closed, so it may have been
  done. It is never sent again. Ask for a new preview to see what happened.
- An error means that nothing was sent. At most eight calls of one session run
  at once. They take no room from prompts and cancels.

A rewind preview's `prompt` is the text of the message its `messageID` names, as
`v2.message.list` gives it. An image sent with text appears there as
`[Image attached: name]` after the text, and one sent alone leaves the text
empty.

## Managing checkouts in the native TUI

Select the source session or project, then use:

```text
/worktree create ../review task
/worktree create "../review task" --copy [".env.local","config/local.json"]
/worktree merge ../review task
/worktree remove ../review task
/worktree open "/absolute/backend/path/review task"
```

Paths consume the entire remaining argument, so spaces need no shell quoting.
You may instead use a JSON-quoted path (double quotes, with JSON escaping).
For `create`, the exact ` --copy ` delimiter introduces a JSON array, not a
shell list. Destinations must not exist and their parent must exist. Creation
starts detached at committed HEAD; source edits are not carried over.

Setup copies are explicit **untracked or ignored files relative to the repository
root**, never an implicit copy of local state. At most 32 files are allowed,
each at most 1 MiB and together at most 8 MiB. Backend containment and file
safety checks may refuse a copy. Inspect retained checkouts after failed setup;
the client does not delete them or retry creation.
Setup copying uses guarded descriptor-relative access on Unix (including
macOS) or pinned handles on Windows. Unsupported platforms fail closed for
nonempty setup lists; plain creation remains available. File contents are not
logged.

`merge` brings only committed changes from the named related checkout into the
currently selected source checkout, and only by fast-forward. Commit the work
first; divergence requires manual Git work. `remove` never forces removal and
refuses unmerged, current, and unrelated checkouts. Uncommitted changes and
retained untracked or ignored files also block removal; refusals distinguish
ignored files from uncommitted changes and name the affected paths. After content
checks, Git removes empty ignored or untracked directory scaffold without force.

Cleanup is supported on Linux, Windows, and macOS. It rejects descendant mount
crossings and fails closed if confinement cannot be verified. Linux requires
usable `openat2` mount confinement, with no fallback. Other operating systems
refuse cleanup because descendant mount crossings cannot be verified; inspect
the checkout and clean it up manually with Git.

Both `merge` and `remove` refuse `assume-unchanged` or `skip-worktree`
index entries, even when Git reports a clean working tree. Neither operation
changes these flags silently. Inspect the affected paths and any local edits
before explicitly clearing the flags and retrying.

`open` creates and selects a **new session** at the explicit existing directory,
using the selected agent, model, and effort. It never relocates the previous
session, and it does not send a model prompt. After `create`, use the displayed
`/worktree open` command when ready to start that session. Unlike the management
actions, `open` requires an **absolute backend path**, as printed by `create`.
The TUI never resolves paths against its own filesystem or current directory.
After creation, target metadata, catalogs, history, and questions are acquired
incrementally on the same independent lane. The source session stays selected
until the target attachment is validated; input, events, and interrupt controls
remain available while a read waits. A failed or canceled attachment reports
the known created session ID and never sends another creation request.

These effects use an independent request lane with an 80-second budget per
HTTP request in the fixed sequence; event delivery and interrupt controls remain
available. Changing session or
project discards the local result, not the backend effect. Only an explicit,
source-validated `not_started` receipt for create, merge, or remove permits a
corrected manual retry; it is shown as a refusal, not a successful operation.
A `may_have_changed` receipt preserves the backend's message and blocks another
mutation until inspection. HTTP 200 alone does not prove completion, and a
generic error—even a typed HTTP 400—does not prove that no effect happened.
Session creation may commit before its error response, so a failed `open` is
not permission to create another session.
The client never retries automatically. On an ambiguous transport/server failure,
canceled request, or unreadable success, inspect Git checkouts and the Sessions picker before
continuing. Further worktree effects are blocked for that client lifetime;
reopen the client only after inspection.
An attachment-read refusal after confirmed creation is uncertain too, even
when that read returns a typed 400; the created session is not recreated.
Staged images remain staged rather than being sent or silently discarded.
