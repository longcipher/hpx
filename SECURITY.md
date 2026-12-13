# Security Policy

## Supported versions

The latest `3.x` release line receives security fixes. Older major versions
are supported only for critical issues and only while a migration path is
available.

## Reporting a vulnerability

Do not open a public issue for a suspected vulnerability. Use GitHub's
private vulnerability reporting on <https://github.com/longcipher/hpx> or
email the maintainer listed in the repository profile. Include:

- the affected crate and version,
- a minimal reproduction or the exact wire input,
- the impact you believe is possible,
- whether the issue is already public.

We aim to acknowledge a report within 72 hours and to publish a coordinated
advisory once a fix is available.

## Supply-chain posture

- Releases are published from a protected tag. The workflow first exchanges a
  GitHub OIDC identity for a short-lived crates.io Trusted Publishing token;
  it only falls back to the `CARGO_REGISTRY_TOKEN` repository secret while a
  crate has no Trusted Publisher configured (crates.io requires one token
  publish before a new crate name can use OIDC). Remove that secret once every
  crate is configured.
- Every action should be pinned to a commit SHA and every job declares the
  minimum `permissions`.
- `cargo deny` checks advisories, licenses, banned crates and sources.
- `cargo-semver-checks` runs on the public API before a release.
- `hpx-http2`, `hpx-h3` and `hpx-yawc` are forks. Their upstream base and
  custom patches are recorded in each crate's `UPSTREAM.md`; a scheduled job
  compares them with upstream and maps upstream advisories to the fork.

## Verifying a release

1. Check out the signed tag and confirm it points at the published source.
2. Run `cargo package --workspace` and compare the generated `.crate`
   checksums with crates.io.
3. Prefer the GitHub Artifact Attestation attached to the release when
   available.
4. Report any mismatch through the private channel above.
