# Permissions: presets

A Session runs at a **permission preset**: how much the agent may do without
asking you. Maintainer is the interactive default; bypass is an explicit choice
for unattended work.

| Preset | Reads and searches | Creating and editing files | Commands (shell) | Overwriting, moving or deleting a file | Anything else |
| - | - | - | - | - | - |
| `inspect` | allowed | denied | denied | denied | denied |
| `author` | allowed | allowed | denied | asks | asks |
| `maintainer` (default) | allowed | allowed | allowed in the sandbox; destructive asks | allowed | asks |
| `bypass` (explicit only) | allowed | allowed | allowed | allowed | allowed |

If you set `sandbox.enabled` to `false`, `maintainer` still runs ordinary
commands without asking, but they then run with no OS containment.

Creating, editing, moving or deleting a permission authority source asks under
`author` and `maintainer`. This includes `service.conf`, `grapt.json(c)` and the resolved
`GRAPT_CONFIG` path, whatever its filename. Every path in a patch is checked;
one denied path refuses the whole patch before any effects. `inspect` denies
mutations. Remembered approvals never lift a deny or the authority-source ask.

A file tool that names a host credential store asks under every preset except
`bypass`, whether or not the sandbox is enabled. These are the home paths the
sandbox hides from commands: `.ssh`, `.gnupg`, `.aws`, `.kube`,
`.cargo/credentials(.toml)`, `.config/gh/hosts.yml`, `.docker/config.json`,
`.git-credentials`, `.netrc`, `.npmrc` and `.pypirc`, reached directly, through a
link in either direction, or by another name for the same directory such as a
Windows share. Remembered approvals, configured rules, hooks and `--auto` never
answer that ask. Searching or listing a directory above a store skips the store,
even under `bypass`. `write` and the patch tools read before they ask, so they
refuse a store under every preset; `edit` asks. The service profile is never
opened by file tools, under any preset, unless you open the profile itself as a
workspace. A workspace inside it, such as a child agent's worktree, opens only
its own files.

`web_fetch` asks under every preset except `bypass`, including `inspect`: a URL
can carry anything the agent has read. Approving an origin with "always"
remembers that origin only. Plan mode refuses `web_fetch` outright.

## Repository profiles

An existing repository `.grapt` directory is a candidate, not a trusted user
profile. `grapt code` asks before using it. Without a terminal, it refuses
unless the exact canonical path and configuration were previously trusted, or
you explicitly select that profile with `--profile`.

After reviewing a profile, `grapt code --profile <profile> --trust-profile`
remembers the decision under `grapt/profile-trust` in your user configuration
directory, outside the opened repository. Changing `grapt.json`, `grapt.jsonc`,
`service.conf` or including adding or removing one of those
files, invalidates it. `--profile <profile> --revoke-profile-trust` revokes the
decision and exits without starting a service. Selection without `--trust-profile`
applies only to that launch.

Selection and trust do not promote repository configuration to user-global
authority. Repository permissions can only narrow the user's policy; their
MCP/plugin process declarations remain withheld rather than silently acquiring
spawn consent. File tools cannot read, search or modify `.grapt` contents,
including nested profile directories and searches with `include_ignored`.
These file-tool protections are not an operating-system shell sandbox.

## Windows profile protection

New profiles and account-staging directories receive an owner-only, inheritable
DACL before configuration or credentials are written. Persisted trust decisions
are accepted only from protected storage; a foreign or unverifiable owner/ACL
refuses rather than silently trusting existing records.

Provider keys and ChatGPT access/refresh tokens are sealed with AES-256-GCM in
the existing profile files, under a key that Windows Credential Manager holds.
Each key has its own `grapt-credential-key` entry, written once and never
replaced, and each sealed file names the key that sealed it. A small file in
the private directory `%LOCALAPPDATA%\grapt\credential-keys` records which key
seals next on this machine; losing it only creates a new key. A damaged sealed
file is refused as damaged, never treated as one whose key is missing. Keys stay with Windows, not in the repository or a
profile file. Files sealed earlier with DPAPI **CurrentUser** stay
readable and are sealed the new way when next written. Atomic replacement writes
only protected bytes to the private temporary file. Legacy ChatGPT state is
migrated under the existing renewal lock before contacting a provider; explicitly
imported legacy API keys are protected in the new profile. A damaged protected
file never falls back to plaintext. Moving a protected profile to another
Windows account or machine, or deleting a `grapt-credential-key` entry from
Credential Manager, requires signing in again or explicitly supplying the
account's credential; a credential whose key is gone says so, and can still be
replaced or removed. Protection failure refuses the write and preserves
the previous generation. An already private directory is verified without
rewriting its ACL, including repeated starts by a non-elevated user.

Legacy ChatGPT upgrades prepare both protected files before publishing either.
Their exact originals remain in the private `.chatgpt-protection-upgrade` slot
until the pair commits. A failed publication restores both originals; after a
process interruption, restart the new build so it completes recovery before
downgrading. Leave that recovery directory intact.

If an earlier failed upgrade left only some files sealed, the new build can read
that mixed state under the owning Windows account. To restore an older build's
plaintext format instead, stop the service and back up the profile, then run
Windows PowerShell from a source checkout:

```powershell
powershell -NoProfile -NonInteractive -File scripts/windows/recover-legacy-sign-in.ps1 -Profile <profile-path>
# After the check reports recoverable, explicitly restore the legacy format:
powershell -NoProfile -NonInteractive -File scripts/windows/recover-legacy-sign-in.ps1 -Profile <profile-path> -RestoreLegacy
```

The script uses DPAPI locally, makes no provider request and retains encrypted
originals in private `recovery-sealed` files. It imports Windows PowerShell's
bundled modules explicitly, so a `PSModulePath` inherited from PowerShell
7 cannot redirect `Get-Acl` module loading.


## macOS and Linux credential sealing

Provider keys and ChatGPT tokens are sealed the same way, with AES-256-GCM in the
existing profile files, under a key that the macOS Keychain or the Linux Secret
Service (for example GNOME Keyring or KeePassXC) holds, as a `grapt-credential-key`
entry. Linux reaches the Secret Service over D-Bus without any C library. The
pointer naming the next key lives in a private directory: `~/Library/Application
Support/grapt/credential-keys` on macOS, `$XDG_DATA_HOME/grapt/credential-keys`
(or `~/.local/share/grapt/credential-keys`) on Linux, mode 0700 with the pointer
at 0600, and neither it nor its `grapt` parent may be a link. Credentials stored
earlier as owner-only plaintext stay readable and are sealed when next written.

When no keystore is present at all (on Linux, no D-Bus session or no Secret
Service on it, as on a server over SSH; on macOS, no keychain), a new
credential is stored as an owner-only (0600) file without sealing, as before
this change. Grapt says so once per process: a JSON line on standard error with
`"warning":"credential-keystore-unavailable"`, the reason, and the step that
seals it. A keystore that is present but refuses, because it is locked, a
prompt was dismissed or the keychain is read-only, fails the write instead;
nothing is stored unsealed. A credential that is already sealed is never read,
overwritten or downgraded while its keystore is unavailable: reading it reports
that the keystore is unavailable, writing over it refuses, and removing the
connection still works. A sealed credential whose key is gone says so, and can
be replaced or removed.

## The default is `maintainer`

Maintainer works like auto mode: it allows reads and searches (inside and outside
the workspace, while keeping Grapt profile/credential directories protected),
ordinary file creation/editing/replacement inside the workspace, and non-destructive
shell commands without asking. It asks for destructive shell commands, writes
outside the workspace (`external_directory`), `web_fetch`, MCP/plugin tools, and
edits to permission authority files. With no approver attached, an Ask refuses immediately.

## Choosing a preset

- Choose with `grapt run --inspect`, `--author`, `--maintainer` or
  `--dangerously-bypass-permissions` (also available to `grapt code` and
  `grapt-tui`). The choice
  is saved on that Session and applies to later runs too. Several flags resolve
  to the strictest.
- As your default: `permission_preset=<name>` in the profile's `service.conf`,
  or `"permission_preset": "<name>"` in your global user config. The
  profile's `service.conf` wins over the global config.
- A repository's own configuration may only make the preset **stricter**: a
  project's `"permission_preset"` that is stricter than your default applies; a
  looser one is ignored. An explicit user-owned `bypass` selection skips
  repository permission restrictions as well; a repository cannot activate it.

Delegated Sessions inherit the parent's effective ceiling. A child selection
cannot widen it, and child configuration may narrow it further at every depth.

## Explicit bypass

`--dangerously-bypass-permissions`, `permission_preset=bypass` in `service.conf`,
or `"permission_preset": "bypass"` in user configuration disables every permission
Ask and Deny, including authority-file protection and configured rules. It is
never the default. The TUI footer shows `BYPASS: permission checks disabled`.
Authentication and native tool path confinement still apply. So does the command
sandbox, with network access off unless your configuration sets `sandbox.network`;
see [Command sandbox](../SANDBOX.md). Use it only when you
intend the agent to run unattended with this authority; combine trust flags only
when you intend the strictest flag to win.

## `--auto`

`grapt run --auto` (or `--yolo`) answers each pending request "once", except
one that would delete or move a file, including within a patch or a shell
command. A shell command that discards Git work, runs as another user, or cannot
be read before it runs counts as a removal. A command is read by the rules of
the shell that will run it. Code inside a script, an interpreter argument
(`python -c`) or a here-document given to an interpreter is not read; a
here-document a shell could run is. Both automatic modes refuse
changes to permission settings and requests whose classification is unavailable.
`--dangerously-skip-permissions` also approves ordinary removal requests. Neither
mode turns on sandbox network access.
Permission settings require an explicit interactive decision.

A refusal tells the model what was refused, that nobody is there to ask, and
that later changes in the turn stay blocked. The run then exits 4 even though its turn ended,
because its work may be incomplete; `--jsonl` still ends with the run receipt.
A `--bidi-stdio` run exits 4 once it is closed. A `--resident` run keeps going
instead.

An Ask needs an attached approver. The TUI attaches while its event stream is
connected; automatic CLI modes attach for their selected Session before
submitting work. An ordinary headless run does not attach an approver. If nobody
can answer, the tool immediately returns `ApprovalUnavailable` with
`approval unavailable (headless)` and executes no effect for that call. The
same result reaches nested CodeMode calls and remains in durable tool history.
Configured Allow and Deny decisions retain their behavior.

External approvers opt in on their authenticated `/api/event` subscription
with `X-Grapt-Approver: <session ID>`, or `*` when they handle every Session
visible to that principal and location. An ordinary event subscription is only
an observer. The attachment ends on disconnect or stream overflow. Losing the
last matching approver cancels unresolved Asks; reconnecting cannot revive
them. Already-settled decisions remain effective.

`X-Grapt-Approver-Woken: <session ID>` on its own opts in only for the turns
Grapt starts itself on that Session when background work ends, never for a turn
someone prompted. `grapt acp` sends it for every attached Session between
prompts, so its editor is asked about those turns too.

## Configured rules

Use `permission` in the same global, profile or project JSON/JSONC documents
that choose the preset. An effect (`allow`, `ask` or `deny`) applies to every
resource of an action; an object applies effects to resource patterns in order.
Within one document, the last matching rule wins. For example:

```json
{
  "permission": {
    "shell": { "*": "allow", "*production-secret*": "deny" },
    "edit": "ask",
    "webfetch": "deny"
  }
}
```

Resource patterns use `*` for any run and `?` for one character; file-tool
resources are resolved paths. `edit` covers creating, modifying, overwriting,
moving and deleting files. `bash` names the `shell` action; `web_fetch` and
`view_image` name `webfetch` and `read`. A rule may also name an MCP tool.
Rules in `agent.<selected agent ID>.permission` follow that document's general
rules and apply only to the Session's selected agent.

User-owned rules may lift an ordinary preset ask. Project rules only narrow;
project asks and ancestor limits remain floors outside bypass. Neither configuration nor
remembered approvals lift a deny or an authority-file ask. Configured denials
apply to both the permission API and real tool effects, including each path of
a patch. A malformed permission document refuses resolution rather than
silently restoring defaults.

Each resolution allows up to 1,024 configured rules, with patterns of at most
4,096 bytes. A delegated lineage allows at most 4,096 configured rules across
its existing 64-parent bound.

For a launcher-bound MCP server named `stateengine`, place this rule beside
its user-owned server declaration in the seat profile's `grapt.jsonc`:

```json
{
  "permission": {
    "stateengine_*": {
      "stateengine/*": "allow",
      "stateengine/*/*": "ask"
    }
  }
}
```

The action matches the published tool name; the resource matches the original
server/tool pair. Keep the second entry: ordinary patterns cross separators,
so it prevents a different server such as `stateengine/other` from receiving
the grant. Tools containing separators continue to ask. The profile is loaded
before the launcher's `GRAPT_CONFIG` document; an MCP-only launcher document
preserves the profile's rules. Later explicit permission rules may override
them, and configured narrowing still applies.

## Literal command prefixes

Use `execpolicy` alongside `permission` to match command arguments after shell
quote removal. The program name is exact: `git` does not match `/tmp/git` or
`Git`. Later positions accept a literal or an array of literal alternatives;
`*` and `?` are literal characters here. Trailing arguments are permitted.

```json
{
  "execpolicy": [
    { "pattern": ["git", ["status", "diff"]], "decision": "allow" },
    { "pattern": ["git", "push"], "decision": "ask" },
    { "pattern": ["rm"], "decision": "deny" }
  ]
}
```

`agent.<selected agent ID>.execpolicy` adds rules for that agent. The strictest
matching prefix decision wins. An allow must cover every simple command,
including commands inside transparent wrappers. Environment assignments,
unmodeled wrapper options, supplied shell or PowerShell startup state,
variables, globs, redirected writes, unread scripts, terminal input and
expressions exceeding the reader's bounds cannot receive a prefix grant.
File locks, tracing options, options targeting other processes and input-fed
commands (`xargs`, `parallel`, `fd -x`, `find -exec`) use the ordinary policy
decision. A known ask or deny still applies when another part is incomplete.
Ordinary permission rules continue to apply when no prefix decision covers
the expression.

For `exec_command`, a command-only prefix grant also requires the default
shell's native invocation with profiles disabled. A different shell executable
or a profile-loading invocation keeps the ordinary decision; known prefix
asks and denials still apply.

Within each document, prefix decisions follow ordinary rules. They share that
document's authority: user rules can lift asks, project rules only narrow, and
neither can override a deny or an ancestor's ceiling. Prefixes and ordinary rules
share the 1,024-rule resolution and 4,096-rule lineage limits. A prefix permits
at most 64 argument positions, 64 alternatives per position and 4,096 bytes.
