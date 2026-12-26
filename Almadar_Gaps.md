<!-- Gap ledger for this repo: the source of truth for its open gaps. -->
# orbital-wasm — open gaps

Every open gap this repo owns lives here. This file is the source of truth; the monorepo's `docs/Almadar_Gaps.md` only rolls it up.

- **One entry per gap:** `- **<code>** — <what is wrong and where>. <owning package> [mechanical|architectural] — <evidence, prevention rung>`.
- **Codes:** new gaps use this repo's prefix `G-ORBITAL-WASM-`. Take the "Next code" below, then bump it in the same edit. Codes are never reused or renamed.
- **Close by deleting.** Remove the entry in the same commit as the fix.

- **G-ORBITAL-WASM-011** [mechanical] — The package's Node tests cannot start their programs: 14 of 30 cases of `js/test/{kernel,server,client}.test.mjs` fail with `unsupported type contract version 1; this build reads 2`, because `js/test/fixtures` still hold programs resolved at version 1 (run 2026-12-22 with `ORB_BIN` set). So the browser package's own tick, stream and instance tests check nothing on erlang. Fix: resolve the fixtures again with this build. Prevention rung: (3) the release check runs `npm test` of this package.
  Pillar: none. Severity: medium.
  Root cause: periphery.
  Evidence: observed.
  Validate-preventable: no.

Next code: `G-ORBITAL-WASM-014`

- **G-ORBITAL-WASM-013** [architectural] — One canvas stutters while another reads GPU results back. Owner: orbital-wasm (`src/lib.rs` 125-166); the kernel should state GPU order. Reproduction: audit CK7, not re-read; inferred. Prevention rung: none in validate.
  Pillar: 2. Severity: medium.
  Root cause: one-off.
  Evidence: finding.
  Validate-preventable: no.

- **G-ORBITAL-WASM-010** [mechanical] — `wasm_api_session` `a_render_repeats_a_held_program_by_reference_and_releases_it_when_the_row_lets_go` fails in the orb-erlang worktree (P-058, 2026-12-01), cause not found. Its fixture declared the program field as a bare `"type": "object"`, which the load check now refuses at registration (`ORB_LOAD_ROW_SHAPE`), so the test's body had not run since the check began to enforce. With the field retyped (a declared record, and also `SExpr`), the first run failed on the second dispatch (the repeated render's program leaf read null where `{"$held": 0}` was expected), and after an assertion rewrite it fails earlier, in `held_id` ("a held leaf"), caller not identified. Two kernel probe tests (`exec_dist::frame_sync::a_client_traits_record_write_is_read_by_its_next_dispatch` and its control) pass, so the kernel's frame write and read are right; what is open is whether the program value is copied before the render (the held encoder writes by reference only a shared allocation inside a `render-ui` payload) and how the test reads the answer. The other 51 tests in the target pass. Worktree only; on main the test passes with the bare object field. Update 2026-12-15: it now fails on main too, after the all-sessions commit (root bdd31a2b3, orbital-core eaf925cc), with the same symptom at `wasm_api_session.rs:1259`: on SHOW the Viewer render's root arrives as a bare `{"$held": 0}`, so `held_leaf` reads Null. It still fails with the held-string hook (`held_values::write` on `Value::String`) and the held emit-payload region (`bus_event::held_payload`) switched off, so neither causes it. orbital-wasm (tests, possibly `KernelApi`). Reproduce: `cargo test -p orbital-wasm` in the worktree; print the LOAD and SHOW answers under both field types. Prevention rung: (3) the verifiers; the wasm and ffi crates' tests join the checkpoint list. Pillar: none. Severity: medium. Root cause: OK7.
- **G-ORBITAL-WASM-012** [mechanical] — The browser kernel's client door resolves a server-held entity's row reference against its local store. Owner: orbital-wasm (`src/api.rs:582-588`, exported as `resolveRows`). Symptom: an empty page is read as the answer, where the FFI host refuses. No TypeScript caller of this door was found. State: fixed in lane L/k-w7a (`resolve_rows_through`), not on main. Reproduction: wasm api twin of `resolve_rows_tests.rs` `a_reference_to_a_server_held_entity_is_refused_by_a_client_with_no_server`. Prevention rung: none in validate; that test.
  Pillar: 3. Severity: medium.
  Root cause: one-off.
  Evidence: latent.
  Validate-preventable: no.
  (If the coordinator merges that lane first, do not paste this.)
