# ToolLens Architecture Specification

**Status:** Ratified (3-0 Architecture Council Consensus)
**Scope:** PR 0 -> PR 7 rollout across `grapt-types`, `grapt-engine`, `grapt-extensions`, `grapt-provider`, `grapt-store`, `grapt-session`, `grapt-product`, and `grapt-cli`.

---

## 1. Mission & Design Principle

Every frontier model family is post-trained on a distinct coding-tool dialect -- tool names, parameter shapes, edit mechanisms, shell conventions, and subagent patterns. Presenting every model through a single rigid tool surface forces models into unfamiliar schemas, raising edit retry rates, invalid tool call rates, and wasted output tokens.

**ToolLens** solves this at the wire boundary without fracturing Grapt's architecture:

> **Canonical inside, model-native at the wire boundary.**
> Permissions, sandboxing, hooks, checkpoints, undo, durable events, TUI rendering, ACP, and Code Mode (`execute`) ONLY ever see canonical Grapt tools (`BUILTIN_TOOL_NAMES`). Each model family sees a clean, closed, versioned **ToolLens** matched to its native tool conventions, wire capabilities, and real host shell.

---

## 2. Core Invariants (Non-Negotiable)

1. **Zero behavior change on `canonical@1` and `canonical@2`.** Existing sessions and the default control arm remain byte-for-byte identical in tool definitions, schemas, permissions, and prompt prefixes.
2. **Crate DAG preservation (no new `grapt-lens` crate initially).**
   - `grapt-types::tool_lens`: dependency-free identity types (`LensId`, `LensVersion`, `HostShell`, `LensPin`, `LensSelection`, `ModelToolFamily`, `SchemaDialect`, `WireCaps`, `TOOL_LENS_ENV`).
   - `grapt-engine::tool_lens`: pure model classification, capability derivation, pin resolution, bidirectional `LensVocabulary`, `CompiledLens`, lens-scoped Tier 1 repair, and replay/format helpers.
   - `grapt-extensions::instructions::lens_epoch`: `core/tool-lens` (`AvailableOnce` metadata record, `LensEpoch`) alongside `BuiltinEpoch`.
   - `grapt-product::tools::lenses`: concrete lens profile definitions and request/execution wiring.
3. **Never unseal `ModelRef::family()`.** Routing authority stays sealed in `grapt-types`. ToolLens classifies a separate, non-authorizing `ModelToolFamily` from provider/model coordinates; unknown models always default safely to `canonical`.
4. **Canonical-only security & policy.** Every deny rule, preset (`Inspect`, `Author`, `Maintainer`, `Bypass`), hook, sandbox check, and `prepare_effect` evaluates canonical tool names after decoding wire calls. Projected wire names can never weaken or bypass a canonical policy rule.
5. **Same-pin verbatim replay; cross-pin safe projection.**
   - Within the same `LensPin`, durable tool calls and tool outputs replay their exact original wire bytes (preserving prompt-cache stability and Gemini `thoughtSignature` consistency).
   - Across a host change, non-shell calls project only when the lens id, version, wire name and argument mapping agree. A version change produces a factual note even for a shared wire name such as `read_file`. External MCP/plugin calls always replay verbatim.
   - Across a switch between lens ids, each prior built-in exchange becomes one bounded **user-role** record at its result's position: wire and canonical name, outcome, arguments, and the result quoted as untrusted data. It follows every real tool result of its response, so call/result pairing holds.
   - A record ends a complete user turn, as a tool result does. A continued step (a cross-family `fallback_chain` hop after a tool ran) can answer it, no request ends on assistant text because of it, and an instruction update may follow it on routes that require a user turn before a system message.
6. **Closed vocabulary on reduced lenses.** Legacy `canonical@1` and `canonical@2` preserve backward-compatible dispatch. Differentiated lenses (`openai@1`, `anthropic@1`, `google@1`, `google@2`, `muse@1`) refuse unadvertised capabilities via guided Tier 2 recovery instead of silently accepting hidden tool names.
7. **Honest host shell advertisement.** Never advertise `Bash` backed by `cmd.exe`. On Windows, retain native Rust `read`/`glob`/`grep` across all lenses and stay on honest `shell` (`+cmd`) until PR 4w introduces a sandboxed PowerShell host (`+pwsh`).
8. **Strict raw-byte argument validation.** Provider decoders (including Gemini `functionCall` / `args`) reject duplicate JSON object keys on the raw wire payload before `serde_json::Value` materialization can apply last-key-wins semantics.
9. **Case-insensitive external-tool reservation.** When a lens projects renamed wire tool names (e.g., `Read`, `Edit`, `Bash`), external MCP/plugin tools colliding case-insensitively with reserved lens wire or canonical names are withheld cleanly at publication/assembly time.

---

## 3. Durable State & Pinning

### 3.1 Session Pinning (`core/tool-lens`)

Each persistent Session records its active `LensPin` (`<id>@<version>+<host>`, e.g., `canonical@2+sh`, `openai@1+sh`, `anthropic@1+cmd`) under an invisible metadata key (`core/tool-lens`). A pin `auto` chose also names the model family it was chosen for (`anthropic@1+sh auto:claude`):

- **New sessions (`RecordedValue::Never`)**: pin at session creation.
- **Model switch, `auto` pin**: moves to what a new Session would pin once the model's family changes. Models of one family share the pin, so the cached prefix holds. The base guidance, agent guidance and `core/date` move with it, and earlier calls replay per section 2, invariant 5.
- **Base guidance (`core/base`)**: one text for every lens, whose `{TOOLS}`, `{DISCOVERY_TOOLS}` and `{SPAWN_TOOL}` slots are filled per pin with the names that lens offers. A Session keeps the bytes it recorded for a whole instruction epoch, so upgrading Grapt never breaks an open Session's cached prefix. Compaction, a move or a rewind takes the current text, and so does a lens move or a resume on another host, because the recorded text would name tools no longer offered.
- **Prefix layout (`core/prefix-layout`)**: an instruction epoch sends what every Session shares first, then the workspace's instructions, then the working directory, date and Session ID. On the OpenAI Responses and ChatGPT routes the instructions are `developer` items and those runtime facts one `user` item after them, so Sessions in different directories share the opening block; other routes keep `system`. A later change to those facts is sent the same way, apart from and after any instruction changed with it. An epoch that began before this record keeps its key order and roles until compaction, a move or a rewind begins the next.
- **Interactive surface (`core/surface`)**: what the terminal shows and the commands a user can type, for Sessions a user follows and never for a headless or ephemeral run. It is written as an epoch begins, or by the request that moves the lens or replaces the base, which changes the prefix anyway. A Session that turns headless drops it when its next epoch begins. A window that opens or closes therefore never moves an open epoch's prefix, also after a resume on another host.
- **Mid-turn fallback**: a `fallback_chain` hop to another family is the same move, made between two steps of one turn. The turn continues on the fallback model's lens.
- **`GRAPT_TOOL_LENS` / `--tool-lens` on an existing `auto` Session**: the selection is read when a pin is chosen, not on every request. While the model stays in its family the Session keeps its recorded pin, so restarting the service with a different selection never breaks its cached prefix. The next family change takes the selection and records it as an explicit pin. To use a selected lens at once, start a new Session.
- **Long shell commands** can continue in the background and wake a persistent Session (see `docs/background-sessions.md`). On `google@2+sh`, `WaitMsBeforeAsync` sets the foreground wait (500–600000 ms, default 120000). Ephemeral and helper runs offer `timeout_ms` and stop at the deadline.
- **Background work across a move**: `anthropic@1`, `google@1` and `muse@1` drop `exec_command` terminals where their one-shot shell is available, and `anthropic@1` drops async subagents for blocking `Agent`, but work an earlier lens started keeps running. An `auto` pin the Session moved to from such a lens is recorded with a `+background` suffix (`anthropic@1+sh auto:claude+background`). It keeps the tools that control such work (`write_stdin`, `wait_agent`, `send_message`, `followup_task`, `interrupt_agent`, `list_agents`) and adds none that start more (`exec_command`, `spawn_agent`). The suffix is decided at the move, not from what is still running, so the tool list never changes under a held pin. It stays for later moves too. Plan mode and permissions withhold these tools as usual. A move that takes an explicit selection records a bare pin and does not keep them.
- **Model switch, explicit pin**: a bare record was selected explicitly and never moves. Pins recorded before `auto` named its family are also bare, so those Sessions keep `canonical@2`.
- **Pre-ToolLens sessions (`RecordedValue::Absent`)**: stay `Derived`, write nothing, and follow `BuiltinEpoch` (`canonical@1` for Legacy, `canonical@2` for Current).
- **Forward/rollback safety**: an unrecognized future pin is preserved verbatim (`Newer(String)`), and any pin whose `LensId` is not executable on the current binary falls back to `BuiltinEpoch` rather than downgrading a Current session to Legacy.

### 3.2 Durable Call Projection (PR 1)

Keep `session.tool.input.started.2` unchanged (avoiding churn across wire/ACP/client/TUI/fork consumers) and commit an atomic companion fact `session.tool.call.projected.1 { callID, lens, wireTool, canonical }` in the same governed SQLite transaction via pre-commit pure name lookup (`CallProjector`). Full argument decoding and Tier 1 repair execute in `run_for_output` before hooks, `prepare_effect`, and permission checks.

### 3.3 Three-Tier Self-Correction & Zero-Network Telemetry

- **Tier 1 (Silent Safe Coercion, PR 1):** Lens-scoped parameter alias normalization and unambiguous scalar coercion before schema validation. Ambiguous calls (competing aliases) are preserved verbatim with zero partial mutation.
- **Tier 2 (Permission-Checked Guided Recovery, PR 2):** Structured, non-mutating error hints naming the exact advertised lens tool and schema fields when a call is malformed or targets an unadvertised capability. Never leaks denied paths or restricted capabilities.
- **Tier 3 (Closed-Enum Local Counters, PR 1):** Zero-network session counters (`invalid_tool_call_rate`, `tier1_repairs`, `tier2_recoveries`, `edit_retry_rate`, `cache_hit_rate`) emitted locally for A/B gating.

Direct builtin calls can recover trailing commas and unescaped control characters in strings, and convert exact whole decimals through 2^53 in unsigned integer fields before lens decoding. Replay uses valid JSON and preserves wire names and coordinates. After authorization, an unmatched edit may show bounded nearby lines from the locked file snapshot only when read policy allows the path and no read hook can block or redact the result. Public errors omit the excerpt.

### 3.4 Specialists & History Tools

- Retain both `history` (tool outputs) and `read_history` (messages) as distinct canonical tools in `@1`, projected through `LensVocabulary`.
- Replace polymorphic subagent dispatch with model-native forms per lens: blocking `Agent` on `anthropic@1`; asynchronous `spawn_agent` + `wait_agent` on `openai@1`, `google@1`, and `muse@1`.

### 3.5 External Tool Publication

When differentiated lenses activate (PR 3+), wire `LensVocabulary` collision reservation directly into MCP/plugin catalog publication so shadowed tools are never advertised, guided, or routed.

---

## 4. Model-Family Lenses & Runtime Considerations

Where offered, `apply_patch` takes grammar-constrained text on freeform routes and a single JSON `input` string elsewhere. Both reach the same governed executor. Reduced lenses retain their native editing tools and can omit patch tools when those tools and the shell cover all operations. When a policy excludes `apply_patch`, reduced lenses can fall back to the operations-based `patch`.

| Lens Pin | Target Family | Patch / Edit Style | Shell Surface | Key Runtime Notes |
|---|---|---|---|---|
| `canonical@1` | Historical pins | `apply_patch` on freeform routes, legacy `patch` elsewhere | `shell` / `exec_command` | Retains `read_lines` and `subagent`. |
| `canonical@2` | Control / Unknown | `apply_patch`, `edit`, `write` | `shell` / `exec_command` | Retires `read_lines`, `subagent` and the operations-based `patch` catalog entry. |
| `openai@1` (`openai-shell@1` POSIX A/B) | GPT / Codex / o3 / o4 | `apply_patch` | `exec_command` + `write_stdin` (POSIX) / `shell` (`+cmd`) | Keep `read` by default on POSIX; benchmark shell-only `openai-shell@1` against `openai@1` and `canonical@2`. |
| `anthropic@1` | Claude (Anthropic, Vertex, Bedrock, compatible) | `Edit` / `Write` / `Read` / `Glob` / `Grep` | `Bash` (POSIX) / `shell` (`+cmd`) / `PowerShell` (`+pwsh`) | Preserve Anthropic prompt-cache breakpoints and blocking `Agent` tool shape. |
| `google@2` | New Gemini and explicit `google` sessions | `edit_file` / `write_file` / `read_file` | `run_command` (POSIX) / `shell` (Windows) | Inclusive `StartLine` and `EndLine`. `Target` must be unique unless `ReplaceAll=true`. Existing files require `Overwrite=true` and normal `fs.overwrite` authorization. |
| `google@1` | Historical Gemini pins | `replace` / `write_file` / `read_file` | `run_shell_command` (POSIX) / `shell` (`+cmd`) | Raw-byte duplicate-key guard on `functionCall.args`; preserve `thoughtSignature` exact replay; Gemini `RequestFingerprint` tracking. |
| `muse@1` | Muse / Glimmer (e.g., Glimmer 1.5) | Benchmarked via local 3-arm naming A/B | Honest native shell | Pin `current_date` / `reasoning_effort` per cache epoch to avoid midnight KV-cache busts; enable `CompatibleReasoningReplay::ReasoningContent`; preserve `<tool_output>` `tool_call_id` pairing across compaction; probe `defer_loading` pass-through before enabling. |

---

## 5. Sequenced Rollout Plan & Exit Gates (PR 0 -> PR 7)

All benchmark gates compare each candidate lens directly against Grapt's own `canonical@2` control arm on the same model, hardware, and task suite.

- **PR 0 -- Core Foundation (this PR):**
  - Identity types (`grapt-types::tool_lens`), classification/vocabulary/compilation (`grapt-engine::tool_lens`), `core/tool-lens` epoch pinning (`grapt-extensions`), compiled-lens wiring (`grapt-product`), Gemini raw-byte duplicate-key scanner + `RequestFingerprint` support (`grapt-provider`), and `--tool-lens` CLI flag (`grapt-cli`).
  - **Exit gate:** Byte-for-byte identity against `b5870b42` across all 10 `ProtocolFamily` variants (`legacy`, `current`, `ephemeral`), canonical deny-rule enforcement through `assemble_tools`, zero dead code / cycle / ratchet regressions, clean clippy and tests.
- **PR 1 -- Durable Projection, Replay & Tier 3 Diagnostics:**
  - `session.tool.call.projected.1`, pre-commit `CallProjector`, same-pin verbatim replay, cross-pin projection, lens-scoped Tier 1 repair, and zero-network Tier 3 counters.
  - **Exit gate:** Round-trip replay + cross-pin switch tests, zero prompt-cache prefix regression on `canonical@2`.
- **PR 2 -- Unified Multimodal `read` & Permission-Checked Tier 2 Guided Recovery:**
  - Consolidate image/text reading cleanly under canonical `read` and wire non-mutating Tier 2 recovery hints gated by canonical policy.
  - **Exit gate:** Reduced invalid-call retry loops with zero policy-leak regressions.
- **PR 3 -- `openai@1` (+ `openai-shell@1` POSIX A/B) & Benchmark Harness:**
  - Implement `openai@1` lens and repeatable A/B harness comparing candidate lenses against `canonical@2`.
  - **Exit gate:** `openai@1` matches or beats `canonical@2` on task pass rate, cost per solve, tokens per solve, `edit_retry_rate`, `invalid_tool_call_rate`, cache hit rate, and wall time.
- **PR 4 -- `anthropic@1` (Anthropic, Vertex, Bedrock, Compatible):**
  - Implement `anthropic@1` with blocking `Agent` and honest host-shell gating.
  - **Exit gate:** `anthropic@1` matches or beats `canonical@2` on pass rate, cost per solve, tokens per solve, edit/call error rates, and cache hit rate.
- **PR 4w -- Sandboxed Windows PowerShell Host (`+pwsh`):**
  - Introduce sandboxed PowerShell execution on Windows so `+pwsh` lenses can advertise honest PowerShell tooling.
  - **Exit gate:** Full Windows sandbox confinement and policy parity with POSIX and `+cmd`.
- **PR 5 -- `muse@1` (Glimmer 1.5 Format-Native Surface):**
  - Executable closed-vocabulary `muse@1` surface (honest native shell, multimodal `read`, async `spawn_agent` + `wait_agent`, unclamped `shell.timeout_ms`), per-cache-epoch `core/date` pinning (`SourceObservation::AvailableForEpoch`), and Muse-scoped `OpenAiCompatible` `ReasoningContent` replay (preserving `compatible_input.rs` `tool_call_id` pairing). Live vLLM 3-arm naming A/B, `defer_loading` probing, and `reasoning_effort` epoch pinning run as the pre-PR 7 benchmark/promotion gate once custom OpenAiCompatible effort controls land.
  - **Exit gate:** Unit, structural, policy, per-epoch date-pinning, and Muse-scoped `ReasoningContent` replay gates pass with zero drift on non-Muse lenses (live vLLM A/B and `defer_loading` probing gate PR 7 promotion).
- **PR 6 -- `google@1` (Gemini & Vertex Gemini):**
  - Implement `google@1` with strict Gemini OpenAPI schema lowering and verified `thoughtSignature` replay.
  - **Exit gate:** `google@1` matches or beats `canonical@2` on Gemini pass rate, cost per solve, tokens per solve, invalid-call rate, and cache hit rate.
- **PR 7 -- Benchmark-Gated `--tool-lens auto` Promotion:**
  - Flip `--tool-lens auto` from `canonical@2` to per-family lenses ONLY for families that cleared their PR 3--PR 6 benchmark exit gates (including cost per solve and tokens per solve against `canonical@2`).
  - Promoted: Claude (`anthropic@1`), Gemini (`google@2`, existing `google@1` pins resume unchanged) and Muse (`muse@1`). OpenAI stays on `canonical@2` until its A/B run completes; `openai` and `openai-shell` remain explicit selections.
  - **Exit gate:** Every auto-selected lens has verified passing A/B evidence against `canonical@2` with zero regressions.
