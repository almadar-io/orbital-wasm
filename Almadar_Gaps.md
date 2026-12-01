<!-- Gap ledger for this repo: the source of truth for its open gaps. -->
# orbital-wasm — open gaps

Every open gap this repo owns lives here. This file is the source of truth; the monorepo's `docs/Almadar_Gaps.md` only rolls it up.

- **One entry per gap:** `- **<code>** — <what is wrong and where>. <owning package> [mechanical|architectural] — <evidence, prevention rung>`.
- **Codes:** new gaps use this repo's prefix `G-ORBITAL-WASM-`. Take the "Next code" below, then bump it in the same edit. Codes are never reused or renamed.
- **Close by deleting.** Remove the entry in the same commit as the fix.

Next code: `G-ORBITAL-WASM-011`

- **G-ORBITAL-WASM-010** [mechanical] — `wasm_api_session` `a_render_repeats_a_held_program_by_reference_and_releases_it_when_the_row_lets_go` fails in the orb-erlang worktree (P-058, 2026-12-01), cause not found. Its fixture declared the program field as a bare `"type": "object"`, which the load check now refuses at registration (`ORB_LOAD_ROW_SHAPE`), so the test's body had not run since the check began to enforce. With the field retyped (a declared record, and also `SExpr`), the first run failed on the second dispatch (the repeated render's program leaf read null where `{"$held": 0}` was expected), and after an assertion rewrite it fails earlier, in `held_id` ("a held leaf"), caller not identified. Two kernel probe tests (`exec_dist::frame_sync::a_client_traits_record_write_is_read_by_its_next_dispatch` and its control) pass, so the kernel's frame write and read are right; what is open is whether the program value is copied before the render (the held encoder writes by reference only a shared allocation inside a `render-ui` payload) and how the test reads the answer. The other 51 tests in the target pass. Worktree only; on main the test passes with the bare object field. orbital-wasm (tests, possibly `KernelApi`). Reproduce: `cargo test -p orbital-wasm` in the worktree; print the LOAD and SHOW answers under both field types. Prevention rung: (3) the verifiers; the wasm and ffi crates' tests join the checkpoint list. Severity: medium. Root cause: one-off.
