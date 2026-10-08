# Project Conventions

Repo-level conventions for agents working in this codebase. The harness pointer surface
lives in `.maestro/AGENTS.md`; this file holds code conventions, build commands, and
feature boundaries.

## Build / test / verify

```bash
# build:   cargo build --workspace
# test:    cargo nextest run --workspace   (falls back to `cargo test --workspace`)
# lint:    cargo clippy --workspace --all-targets
# format:  treefmt
# audit:   cargo audit --ignore RUSTSEC-2023-0071 --ignore RUSTSEC-2025-0111
```

`--ignore RUSTSEC-2023-0071` is a deliberate, scoped exception, not a
blanket suppression habit: plan 111 (`history/2026-09-21T202000Z-plan-
111-crypto-asymmetric.md`) knowingly depends on the `rsa` crate despite
its real, currently unpatched Marvin Attack advisory (`patched = []` —
no fixed version exists to upgrade to), restricting the affected
private-key operations (`Rsa.decrypt`/`RsaKeyPair#sign`) to non-network-
timing-observable use and reproducing the advisory's own stated
workaround verbatim in their doc comments. The installed `cargo-audit`
binary in this environment has no config-file support (`--help` lists
no `-c`/`--config` flag), so `--ignore` on the command line is the only
working mechanism — a future advisory being added to this line must
carry the same kind of documented justification, not be added
silently.

`--ignore RUSTSEC-2025-0111` is the second such exception, added by
plan 138 (`history/2026-09-21T204700Z-plan-138-postgresql.md`): the
plan's own testing leaf requires `testcontainers`/`testcontainers-
modules` (a real Docker-backed Postgres for round-trip tests, since
Postgres has no embedded/in-memory mode to fall back to, unlike plan
137's SQLite). `testcontainers` 0.23/0.24 — both real, current releases,
verified directly against each crate's own `Cargo.toml` — pin
`tokio-tar = "0.3.1"` unconditionally, which carries RUSTSEC-2025-0111
(malformed-PAX-header tar file smuggling), and the advisory's own
"Solution" field reads "No fixed upgrade is available!" — the identical
`patched = []` situation the `rsa` exception above already established
a precedent for, not something a version bump could resolve. Real,
disclosed scoping: this dependency is dev-only (`crates/emerald-rt/
Cargo.toml`'s/`crates/emerald-cli/Cargo.toml`'s own `[dev-dependencies]`
— never a production dependency of the compiler or any compiled Emerald
binary), and the vulnerable code path (parsing a maliciously crafted,
attacker-controlled tar stream) is never reached by this repo's own
usage — `testcontainers` only ever uses `tokio-tar` to WRITE a small,
self-authored tar stream (copying local fixture bytes into a container
it just started against a locally-controlled Docker daemon pulling a
known official `postgres` image), never to parse an untrusted one.

## Layout

- `crates/` — Rust workspace crates (compiler pipeline: lexer, parser, sema, types, ir, codegen, driver, cli)
- `spec/` — language specification (`GRAMMAR.md`, `SEMANTICS.md`, `TYPE_SYSTEM.md`, `RUNTIME.md`, `COMPILER.md`)
- `history/` — timestamped project-brief and plan-of-plans records
- `tests/` — automated tests
- `.maestro/` — harness state (read `.maestro/AGENTS.md` first)

## Conventions

- Match existing code style; use established libraries before adding new ones.
- Surgical edits only — touch what the task requires.
- Bump the relevant version when behavior changes.

## Known tooling gotchas

- **`ctx_shell` without `raw: true` can silently truncate trailing lines
  of looped/repeated subprocess output.** Confirmed via direct A/B
  testing across independently-built binaries (2026-09-19): identical
  command, identical binary, `raw: true` → correct output every time;
  default (compressed) output → trailing lines missing, correlated with
  loop repeat count, not with anything the subprocess actually printed.
  This already produced one false compiler-bug report (history's plan
  68 — a "generic method repeated-print bug" that was never real).
  **When verifying N-times/loop-based regression checks (the pattern
  this project's own tests use to catch races — see plans 66/68), pass
  `raw: true`, or verify via `cargo nextest`/`cargo test` directly,
  which capture stdout in-process and are immune to this.**

- **`cargo nextest run --workspace` needs a large `TMPDIR` and, on a
  busy machine, a reduced thread count — the default `threads = "auto"`
  can fail or wedge the suite for reasons that have nothing to do with
  the code under test.** `emerald-driver` extracts a **~112 MB**
  `libemerald_rt_<pid>.a` into `std::env::temp_dir()` for every
  compiling process (`crates/emerald-driver/src/lib.rs:418`/`:428`, plus
  per-object temporaries in `cache.rs`), and `compile_and_run` in
  `crates/emerald-cli/tests/examples.rs` puts each compiled example
  binary there too. At 32 nextest threads that is ~3.5 GB of `TMPDIR`
  at once. Two distinct failure modes follow, confirmed by direct A/B
  testing (2026-10-08, plan 140's own EXECUTE):
  1. If `/tmp` is a small tmpfs (2 GB on the machine this was found on),
     it fills and **≈39 completely unrelated tests fail together** —
     `examples`, `contracts`, `distributed_actors`, `escape_report`,
     `actor_concurrency`. Every one of them passes in isolation, which
     is exactly what makes this trap expensive: it reads as a broad
     regression in the compiler. Fix: `TMPDIR=<repo>/.tmp/nextest-tmp
     cargo nextest run --workspace`.
  2. With `TMPDIR` on real disk but still 32 threads, the parallel link
     steps can **wedge** instead — `emerald` processes sit in `do_wait`
     at 0% CPU indefinitely under memory pressure, and the run never
     finishes rather than failing.
  **Both go away at `-j 6`.** The known-good invocation is:
  `TMPDIR=<repo>/.tmp/nextest-tmp cargo nextest run --workspace -j 6`
  (96 seconds for the full 1387-test suite, warm). Like the `ctx_shell`
  gotcha above, this already produced one false failure report before
  the cause was found — check `df -h /tmp` and thread count before
  believing a broad, cross-subsystem test failure.

## See also

- `.maestro/MAESTRO.md` — read order, lane policy, daily commands
- `.maestro/docs/HARNESS.md` — product-delta vs harness-delta model
- `.maestro/docs/FEATURE_INTAKE.md` — work-type classification decision tree
- `.maestro/docs/VALIDATION_LADDER.md` — 7-step verification protocol

<!-- maestro-setup:start -->
## Maestro

This project is wired into the Maestro harness. State and config live
under `.maestro/`. Run `./init.sh` to bring a fresh checkout up; run
`maestro doctor` and `maestro status` to see what Maestro knows.

Preserve content outside this managed block; the block is rewritten by
`maestro setup` and the `maestro-setup` skill, but everything else in
this file is yours.
<!-- maestro-setup:end -->
