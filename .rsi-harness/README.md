# Staging area for the rsi run

Nothing in this directory is read by `rsi`. It holds the two files that Phase 3
of `rsi-harness/docs/hpx-optimization-loop.md` would otherwise have you write by
hand, kept out of the repo tree until the run is deliberately started.

## Contents

| File | Becomes |
|---|---|
| `program.md` | `program.md` at the hpx repo root (the agent's instruction set) |
| `config.toml` | `.rsi/config.toml` |

## Why not just run `rsi init`

`rsi init` writes a default config whose verifier is
`pass = "cargo test --workspace"` with `policy = "off"` review. Two of the values
here differ deliberately:

- `-p hpx -p hpx-yawc`, because the WebSocket crate's package name is
  `hpx-yawc` while its directory is `crates/yawc`. `-p yawc` is a hard error.
- No `--all-features`, because that build exceeds the 1800s per-turn timeout
  that `rsi run` hardcodes.

The default `[review] policy = "off"` is kept, and it is load-bearing rather than
incidental: the local laya reviewer cannot return `permit` for any payload, so
switching it on would discard every candidate.

## Note on `program.md`

The first draft of `program.md` listed two defects from `.codebuddy/memory/MEMORY.md`
(2026-08-25). Both have since been fixed in the codebase:

- `Sec-WebSocket-Accept` validation — already implemented in
  `crates/yawc/src/native/mod.rs:1397` with `expected_accept()` and
  `InvalidSecWebSocketAccept`.
- Decompression bomb cap — already implemented in
  `crates/yawc/src/compression.rs` with `max_output` and `with_max_output()`.

The current `program.md` is based on a fresh read of the code, not on the memory
file. Its objectives are code-quality improvements (test coverage, unsafe
verification) rather than defect fixes, because the known defects are already
addressed.

## Activation

Do this only after reviewing both files. `rsi init` creates and checks out a
branch `rsi/<tag>` in this repo and commits `program.md`; these commands assume
you are on `master` with a clean tree first.

```sh
cd /Volumes/akext/src/github.com/longcipher/hpx

git status --short          # must be empty
git log --oneline -1        # c728521

RSI=/Volumes/akext/src/github.com/akjong/rsi-harness/target/debug/rsi

# 1. init creates + checks out branch rsi/hpxfix and writes program.md
$RSI init --tag hpxfix --template optimize --locked-program true

# 2. install the staged config over the generated one
cp .rsi-harness/config.toml .rsi/config.toml
cp .rsi-harness/program.md  program.md

# 3. commit the replaced program (the harness hashes program.md)
git add -A && git commit -m "program: hpx HTTP/WS defect-fix run"

# 4. freeze the baseline; this re-pins the config hash
$RSI baseline --tag hpxfix --noise-check

# 5. confirm the state machine is where it should be
$RSI status --json
```

## Before step 4

The baseline must be green:

```sh
cargo nextest run -p hpx -p hpx-yawc -E 'not test(/badssl/)'
```

The badssl test binary is excluded by filterset, not by editing the file — see
the comment in `config.toml` for which four tests that means and why. The
harness pins the inline-test surface, so editing a test fails the run outright.

To check what the exclusion costs you on this machine:

```sh
cargo nextest run -p hpx -E 'test(/badssl/)'
```

If those four pass reliably and quickly here, delete the `-E` clause from
`config.toml` and keep them. But weigh it against the fact that each failure
mode then looks identical to a real regression.

## Red lines

`program.md` lists the per-crate boundaries. Two are worth repeating because
they are irreversible from inside the repo:

- `just publish` and any `v*` tag reach crates.io. `hpx` is a real published
  crate and `.github/workflows/release.yml` publishes on a version tag.
- Do not use `rsi run-job` here. It creates a detached `git worktree`, which
  `AGENTS.md` forbids in this repo.