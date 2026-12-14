# Grapt agent guide

Grapt is a coding-agent harness (runtime, server, TUI, and CLI) written in Rust.
It must work for a stranger on their first try, on a clean machine, with no manual steps.
Release criteria live in `docs/RELEASE-0.1.md`.

## Public repository hygiene

Treat everything in this repository as public: code, tests, fixtures, comments, docs, and commits.

- Never commit secrets, tokens, personal names/emails (outside required license notices), hostnames, non-loopback IPs, real home/drive paths, or internal run/evidence/ticket IDs.
- Keep diagnostics, evidence dumps, and operator defaults out of the repo. Tests use temp directories and obviously fake credentials.
- Describe Grapt on its own terms—never "like X" or "adapted from X" in code, comments, commits, or docs. Provenance of adapted code belongs solely under `notices/`.
- Reuse approved sources (`notices/02-approved-sources.md`) before reinventing; other upstream copies need maintainer approval. Never copy proprietary software. Record adaptations under `notices/10-adoptions/` or `notices/90-sections/` and regenerate `THIRD_PARTY_NOTICES.md` with `python3 scripts/release/notices.py`. Copyright holder is "The Grapt Authors".

## Architecture and trust boundaries

- **Workspace layout:** Foundation (`grapt-types`, `grapt-schema`) -> Persistence (`grapt-store`, `grapt-session`) -> Policy/Auth (`grapt-config`, `grapt-permission`, `grapt-login`, `grapt-connections`, `grapt-platform`) -> Execution (`grapt-provider`, `grapt-runtime`, `grapt-sandbox`, `grapt-mcp`, `grapt-plugin`, `grapt-worktree`, `grapt-tools`, `grapt-engine`) -> Server/API (`grapt-api`, `grapt-service`, `grapt-product`) -> Surfaces (`grapt-client`, `grapt-cli`, `grapt-tui`, `grapt-app`).
- **Crate boundaries:** Workspace edges are reviewed in `crates/grapt-types/tests/crate-graph.json`. Do not grow `crates/grapt-product/src/dogfood/`—place new domain logic in its owning crate or extract a clean module boundary first.
- **Untrusted repository boundary:** Repository files (`grapt.json`/`grapt.jsonc`, skills, hooks, `.claude/agents`, `.git/*`, symlinks) are **untrusted input**. Project config may only narrow permissions/sandbox/environment—never widen, set execution env vars (`LD_PRELOAD`, `PATH`, `GIT_*`, `BASH_ENV`), override models, follow symlinks outside the workspace, or remove user-global plugins. Encode trust origin in types (`UserOwnedConfig` vs `RepoConfig`), not flags or comments.
- **Unsafe quarantine:** Workspace `unsafe_code = "forbid"`. All FFI lives in pinned `third-party/` crates (`conpty-oxide`, `windows-spawn`, `se-windows-ipc-client`, `notify`, `regress`). Any patch to `third-party/` is High risk and must audit pointer provenance, handle lifetimes, callback unwind safety, and work budgets.

## Non-negotiable engineering invariants

- **Honest results:** Absent, unreadable, truncated, and zero are different facts. Never collapse them, swallow errors, or claim success without a witness.
- **Protect user data and live terminals:** Anything that can eat user data, corrupt a session, escape the sandbox, or leave a TTY stuck in raw/mouse mode on exit, error, panic, or `SIGTERM` is a blocker.
- **Refusals that help:** Name the real cause and a working recovery step. Fix product gaps in source instead of documenting workarounds.
- **Enforce read ceilings at the write chokepoint:** Never allow unbounded durable writes (`session_pending`, pending forms, caches, history) that a bounded reader/drainer later rejects as fatal. Mint IDs only through validated constructors (`ArtifactId::new`).
- **No catch-all `_ =>` on security, protocol, or lifecycle enums:** Match `ProtocolFamily`, `ToolFailureReason`, `ReplayPayload`, `EventKind`, and permission/authority actions exhaustively so new variants fail to compile until handled everywhere.
- **Sync domain vs async I/O:** No SQLite transaction, `std::sync` mutex guard, or blocking `std::fs`/IPC/HTTP call on an async Tokio worker or on the TUI render/input thread. Durable commit precedes live notification. Channels stay bounded and observable.
- **Clock, IDs, and panics:** Keep IDs and lifecycles as owning newtypes. No `unwrap` or `expect` (even in tests). Use injected `ClockAuthority` and `IdAuthority` (banned ambient methods live in `clippy.toml`; diagnostic exception: `DiagnosticClock::new` in `crates/grapt-cli/src/acp/timing.rs`). Guard all string/slice indexing on UTF-8 char boundaries and terminal resize/reset bounds.
- **Prompt cache & performance:** Never mutate or shift items before conversation history across steps, retries, or reconnects; keep tool/MCP ordering deterministic (`BTreeMap`/sorted). Measure binary size and startup RSS on release builds.

## Craft and ungameable structural laws

There is **no bool-field cap**, and the size laws below are coarse backstops against god items, not targets—never shred code to pass them. Split modules strictly along single-responsibility boundaries.

All structural laws are shrink-only ledgers enforced by CI (`grapt-types/tests/structural_laws.rs` + `scripts/build/ratchet_monotonic.py`)—ledgers may only shrink, never grow against base:
- **Zero `include!()`** in workspace Rust and **zero new module cycles** in lib or bin crates.
- **No new `#[allow(...)]`** in production `src/` (reviewed exceptions use `#[expect(..., reason = "...")]` with a real reason; never add new `reason = "legacy"` markers or `too_many_arguments` escapes—use a typed struct/builder).
- **No new `super::super::`** or upward **`#[path = "../..."]`** in production `src/`.
- **No new unreachable production code** from shipped `grapt`/`grapt-migrate` `fn main`—wire it or delete it, never keep code alive for tests alone.
- **Test weight `<= 1.0`** (`test_loc <= prod_loc` per crate and workspace; crates already above `1.0` may only fall) and **no new test doubles or fixtures** compiled into non-`#[cfg(test)]` production `src/`. Production lines are what the shipped binaries build: code gated to unshipped features, double-named files and unshipped crates weigh as test code.
- **No new `Result<_, String>`** in production code; unlisted crates are held at zero.
- **No new god items:** no new production file above 700 weighed lines, struct above 25 fields, or enum above 60 variants, and no recorded one may grow; no crate may gain production files of 1–25 lines.
- **Anti-gaming bans** (reviewers refuse these even when every ledger passes):
  - no pass-through wrapper bags: a part extracted from a god struct owns behaviour and invariants, never just a slice of its fields (`UiPartA`/`UiPartB`);
  - no micro-file scatter: never shred a large file into sibling stubs under 30 lines;
  - no slicing a mega-enum into several smaller mega-enums: collapse repeated IO/operation variants into structured fields (`Io { op, path, source }`).
- **Proof a split is real:** the `Ui` split deletes `self.modal.take()` in `draw()` and the 31-field manual `Chrome` mirror; a mega-enum cleanup replaces repeated variants with structured fields.

## Testing, verification, and review

- **External-oracle / real-wire proof required:** Prove every fix or protocol boundary through its real consumer (compiled `grapt` over loopback TCP, real Hyper chunked SSE, real PTY/`SIGTERM`, real GNU/BSD `tar`, real `bwrap`/MXC/Seatbelt sandbox). `LocalHost`, `ContractDouble`, and `LocalConnection` may supplement that proof but never replace it.
- **Author vs reviewer roles:** Authors verify end-to-end before review and keep tests lean and focused. Reviewers write adversarial tests designed to falsify the change (failing on base, passing on fix).
- **TUI testing:** Assert behavioral and safety invariants (resize/0x0/reset bounds, modal exclusivity, clean `SIGTERM`/quit restoration, reconnect convergence)—not brittle pixel snapshots.
- **Broken tests:** Never silently delete or weaken a failing test. Only update or remove a test after proving it asserted an incidental detail rather than a product contract, and state that proof in the PR.
- **Twin paths & cross-platform:** Check both sides before review—TUI and CLI, `LocalHost` and TCP HTTP, Linux and Windows (compile Windows-target Clippy from Linux), each provider family, read and write. Note what was not exercised on macOS.
- **Risk-tiered review:**

| Risk | Scope | Required review |
|---|---|---|
| Low | Docs, copy, test-only cleanups | CI only (small docs-sync PRs are allowed) |
| Medium | Ordinary product changes | One reviewer (correctness + craft separately) |
| High | Credentials, sandbox, permissions, migrations, installers, data deletion, `third-party/` FFI | Two reviewers (cross-model when available); standard-user Windows verification before release |

- **Subtraction & Red-Team passes:** Every review checks two lenses besides correctness: *Subtraction* (what can be deleted or simplified?) and *Red Team* (how could an agent game these checks, and how could hostile input break this change?).
- **Stop thrashing:** After 3 review rounds or 3 consecutive CI failures on a PR, stop pushing patches, diagnose root cause, and reconsider the approach.
- **Diagnostic discipline:** On regressions, check `git log -S` and reproduce on `main` (`--no-fail-fast`) before redesigning. Never write to a real user database; open read-only. Restart live processes before verifying runtime fixes.

## Git and commits

- Work in your own branch/worktree from an accepted `main` commit. Never force-push shared history, `git stash`, `git commit --amend` in a shared repo, or `git add -A` (use path-limited commits: `git commit -F - -- PATH1 PATH2`).
- Subject: `type(scope): imperative summary` (<=72 chars). Body: optional, <=2 short lines explaining *why* (never test counts, gate logs, or process notes).
- Author: configured project identity or GitHub noreply address. Automated commits end with one harness trailer (`Co-Authored-By: Claude <noreply@anthropic.com>` or `Co-Authored-By: Codex <noreply@openai.com>`).
- PR body: **Testing** (how verified + what was not exercised), **Risk** (tier + why), **How to revert**.
- Safe process & Windows hygiene: stop processes only by exact PID after checking full cmdline; read exit codes directly (not through pipes); never rewrite UTF-8 source via PowerShell `Get-Content`/`Set-Content`; never link shared `node_modules` into worktrees.

## Commands

```sh
cargo fmt -p <crate> --check
cargo clippy -p <crate> --all-targets -- -D warnings
cargo clippy -p <crate> --target x86_64-pc-windows-msvc --all-targets -- -D warnings
cargo test -p <crate>
cargo test -p grapt-types --test crate_graph --test direct_include_format --test no_god_files --test structural_laws
cargo test -p grapt-store --test write_chokepoint
```
