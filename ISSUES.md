# Drift — Production Readiness Issues

Tracked findings from the feature-vs-implementation audit. Each entry: severity, location, problem, and status. Severity drives the fix loop — the goal is **zero open Medium+ issues**.

Audit method: parallel per-crate audits, then every Critical/High claim is **manually verified against source** before being accepted. Agent-reported false positives are recorded under *Rejected* with evidence so they are not re-raised.

_Last updated: 2026-06-16. **Zero open Medium+ issues.** The resolved iteration-by-iteration history has been trimmed from this file (it lives in git history); only currently-open issues and known issues/limitations remain below._

---

## Open

_No open Medium+ issues._

## Experimental-path gaps (below the production Medium+ bar — recorded, not fixed)

The bytecode VM (`compiler.rs` + `vm.rs`, `Interpreter::evaluate_vm`) is documented in `FEATURES.md` as **experimental, opt-in, incomplete, and not used by any shipped path** — the default `evaluate` runs the tree-walker, which has full feature coverage. `evaluate_vm` is referenced only by its own tests and the docs (verified: no call site in `drift`, `drift-tools`, `acp_server`, or `run.rs`). The divergences below produce wrong *values* on the opt-in VM but cannot affect any shipped behavior, so they are not counted as production Medium+ issues. They are listed so whoever continues "Phase 5a" can close them, and `FEATURES.md` warns embedders explicitly.

- **`o["k"]` (object string-indexing) returns/stores nothing on the VM.** `vm.rs` `GetIndex` (~302) and `SetIndex` (~320) only match `(Array, Number)`; an object keyed by a string falls through to the catch-all → `Undefined` on read, write discarded. The tree-walker supports `(Object, String)` (`interpreter.rs:555`).
- **`.length` returns `undefined` on the VM.** `vm.rs` `GetMember` (~269) returns `Undefined` for any non-`Object` receiver, and the compiler emits a plain `GetMember` for `.length` with no array/string special-case (the tree-walker special-cases it at `interpreter.rs:521-534`).
- **`try`/`catch`/`finally` is non-functional on the VM.** `compiler.rs` never emits `TryPush`/`TryPop`, so a thrown value finds no handler and escapes as `VmResult::Error`; `run_chunk_continuation` is also a stub. This is an unbuilt feature, already noted in `FEATURES.md`.

## Low / accepted (not blocking)

### [LOW] Memory dedup keys on a 64-bit hash, not content
- **Where:** `crates/drift-core/src/memory.rs` (`MemoryEntry::content_hash`, `MemoryManager::append` / `seen_hashes: HashSet<u64>`)
- **Observation:** Deduplication compares `DefaultHasher` (SipHash) `u64` digests rather than the content itself, so a hash collision would silently drop a distinct memory entry.
- **Why Low (not fixed):** A 64-bit SipHash collision is ~1-in-2^64 and not adversarially reachable for ordinary user memory notes; the entries are short free text written by the agent/user, not attacker-chosen. Cost of the data-loss path is negligible. Recorded for awareness; left as-is to avoid an O(1)→O(n) dedup change with no practical benefit. If memory ever ingests untrusted bulk content, switch `seen_hashes` to `HashSet<String>` (content) or add a content-equality tiebreak.

## Rejected (investigated, not real)

### [REJECTED — iteration 13, was "MEDIUM: script_exec defeats an installed PermissionSet"]
- **Claim:** `script_exec` (`tools/script.rs:38`) declares only `ShellExec("drift_script_exec")` but runs arbitrary Drift Script whose stdlib (`fs`/`shell`/`http`) consults no `PermissionSet` (confirmed: zero permission references in `crates/drift-script-stdlib/src`), so an installed policy is bypassed.
- **Reality — consistent with the intentional coarse-grained model, not a bypass:** `script_exec`'s permission sits in the `shell:exec:` namespace, so policy gating works correctly: `deny shell:exec:*` blocks it (deny wins in `PermissionSet::check`), and an allow-list without a `shell:exec` grant (e.g. `allow: ["fs:read:/srv/*"]`) also denies it. The only case where the script then performs unconstrained `fs`/`http` is when the operator has **allowed `shell:exec` broadly** — which is identical to allowing `ShellExecTool`, where a command like `cat /etc/passwd` already escapes any `fs:read` deny. `shell:exec` is the project's documented "can execute arbitrary code" trust boundary; fs/http denies were never intended to sandbox what executed code does (there is no syscall-level sandbox — opt-in by design). `script_exec` shares that exact boundary and its description states it "runs with access to the B1 standard library (fs, shell, http)." Treating this as a defect would be re-raising "the coarse permission model isn't a sandbox," which is out of scope per the standing opt-in/backward-compatible-security constraint. Operators wanting to exclude code execution deny `shell:exec:drift_script_exec` (or `shell:exec:*`) or do not register the tool. No code change; recorded so it is not re-raised.

### [REJECTED — was "CRITICAL"] "try/catch/finally completely broken"
- **Claim:** `compiler.rs::compile_try` patches a `PushConst` as a jump and never registers a handler; exception handling non-functional.
- **Reality:** The default execution path is the **tree-walking interpreter** (`interpreter.rs:289-334`), which implements try/catch/finally correctly. Integration tests assert real catching (`drift_script_integration.rs:136`, `drift_script_comprehensive.rs:157`) and **pass**. The broken code is only in `Interpreter::evaluate_vm`, an opt-in experimental bytecode VM not used by `evaluate`. Reclassified as the LOW doc/feature-gate item above.

### [REJECTED — was "CRITICAL"] "WorkflowEngine has a data race on active_workflows"
- **Claim:** `HashMap<SessionId, ActiveWorkflow>` unprotected by a lock → races under concurrent tasks.
- **Reality:** `WorkflowEngine` is constructed **locally per call** (`acp_server.rs:876 let mut engine = WorkflowEngine::new()`), never stored in shared `ServerState`. Its methods take `&mut self`; Rust enforces exclusive access. No sharing, no race.

### [REJECTED] "drift-script has zero execution tests, only parsing"
- **Reality:** `crates/drift/tests/drift_script_comprehensive.rs` and `drift_script_integration.rs` execute scripts end-to-end (try/catch, async/await, for..of, objects) via `Interpreter::evaluate` and assert results. ~185 integration tests run green.

### [REJECTED — iteration 5] drift-lsp uses `std::sync::RwLock` in async fns
- **Reality:** The handlers (`did_open`/`did_change`/`did_close`/`completion`/`hover`/`goto_definition` in `crates/drift-lsp/src/server.rs`) drop every lock guard before any `.await`, so no guard is held across a suspension point and tokio's executor is never blocked. Lock-poisoning-on-panic is a generic property of all `std` locks, not a concrete defect here. No behavioral bug; not Medium+.
