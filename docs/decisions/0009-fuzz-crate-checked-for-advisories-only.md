# 0009 The fuzz crate's dependencies are checked for advisories only

Status: accepted

## Context

`fuzz/` has a manifest and a lock file of its own. `cargo deny` in CI reads the root manifest only, so it never sees
the fuzz crate's dependencies. Pointed at `fuzz/Cargo.toml` with this repository's `deny.toml`, the advisories check
passes, and the bans and licenses checks fail on three things:

- `libfuzzer-sys` is under `(MIT OR Apache-2.0) AND NCSA`, and NCSA is not on the allow list.
  [Decision 0007](0007-libfuzzer-sys-license-in-the-fuzz-crate.md) already accepts it for this crate.
- The fuzz manifest has no `license` field, so the crate itself counts as unlicensed.
- Its dependency on the library is a path with no version, which the bans check reports as a wildcard.

The crate has `publish = false` and is not in the published package. Its targets are built with nightly Rust on a
contributor's machine; nothing from them reaches a user of the library.

## Decision

The fuzz crate's dependencies are checked for advisories only:

```sh
cargo deny --locked --manifest-path fuzz/Cargo.toml check advisories
```

A vulnerable `libfuzzer-sys`, `arbitrary` or anything under them still matters, because whoever runs the targets
builds and executes that code. Bans and licenses are not checked for `fuzz/`. NCSA stays out of the allow list of
`deny.toml`, and the license of `libfuzzer-sys` is covered by 0007, which this record does not change.

## Alternatives

- Make the full check pass for `fuzz/` through `deny.toml`: an NCSA exception for `libfuzzer-sys` alone, plus
  `[licenses.private] ignore = true` and `[bans] allow-wildcard-paths = true`, which let an unpublished crate go
  without a license and depend on a path with no version. A `license` field and a versioned path dependency in the
  fuzz manifest would do instead of those two settings. Rejected: either way it changes the policy file the library is
  checked against, for a crate that does not ship.
- A separate `deny.toml` for `fuzz/`. Rejected: a second policy to keep in step for one crate that does not ship.
- No check of `fuzz/` at all. Rejected: an advisory in the fuzz tree concerns anyone who runs the targets.

## Consequences

`CONTRIBUTING.md` lists the command next to `cargo deny check`. CI does not run it, just as it does not run the fuzz
targets.

Bans and licenses come back for `fuzz/` if the crate is ever shipped in any form, or if a dependency of the fuzz crate
gets bundled into the library. 0007 covers `libfuzzer-sys` only while the crate does not ship, so its license then
needs a decision of its own, and that decision also picks how the full check is made to pass.
