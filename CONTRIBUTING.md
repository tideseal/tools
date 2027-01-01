# Contributing to TIDESEAL Tools

Thank you for helping with the off-chain Rust tooling. This repository is **pre-launch and not independently audited**. Do not describe the project, the token, or these crates as audited, deployed, live, listed, or partnered.

The Solidity contracts live in [tideseal/contracts](https://github.com/tideseal/contracts). Independent reviewers of those contracts should start at the public review call: https://github.com/tideseal/contracts/issues/9.

## Toolchain

- Rust stable, with `rustfmt` and `clippy` (`rust-toolchain.toml` selects this).
- Install [rustup](https://rustup.rs/) if needed, then from the repo root:

```bash
rustup show
cargo --version
```

Optional local tools used by CI:

```bash
cargo install cargo-audit --locked
cargo install cargo-deny --locked
cargo install cargo-llvm-cov --locked
```

## Build, test, and lint

Run these from the workspace root before opening a pull request:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace
cargo audit
cargo deny check
```

`cargo test --workspace` currently reports **45** tests: 17 in `tideseal-core`, 11 in `tideseal-cli`, 15 in `tideseal-keeper`, and 2 in `tideseal-report`.

Coverage is optional and non-blocking in CI:

```bash
cargo llvm-cov --workspace --all-features --summary-only
```

CLI smoke examples used by CI are listed in the README under Usage.

## Style

- Format with `cargo fmt`. Do not hand-format around rustfmt.
- Keep Clippy clean at `-D warnings` for `--all-targets --all-features`.
- Prefer integer/wei math in `tideseal-core`. Do not introduce floating point where the contracts use integer rounding.
- Keeper and report code must not take private keys from flags, files, or logs. The keeper reads `TIDESEAL_KEEPER_KEY` from the environment only.
- Do not commit `.env` files, RPC credentials, seed phrases, or key material.
- `tideseal-core` is **GPL-2.0-or-later** because of the Uniswap v3 TickMath port. Other crates default to MIT. Keep SPDX headers and license notices intact. See the README License section.

## Pull requests

1. Branch from `main`.
2. Keep each PR focused. Do not mix unrelated refactors with a bug fix.
3. Describe the change, how you tested it, and any docs you updated.
4. Fill in `.github/pull_request_template.md`.
5. CI must pass: format, Clippy, tests, `cargo-audit`, and `cargo-deny`. Coverage is informational.
6. If a dependency advisory cannot be fixed in the same PR, document it. Do not silently ignore new findings.

Commit messages in this repo often use a short prefix such as `fix(core):`, `docs:`, or `ci:`.

## Issues

- Bugs: use the bug report template. Include crate, command, expected vs actual output, and `rustc --version`.
- Features and docs: use the feature/docs template.
- **Security issues:** do not open a public issue. Use GitHub private vulnerability reporting on this repository (**Security → Report a vulnerability**) and follow [SECURITY.md](SECURITY.md).

## Review

Maintainers review for correctness against the documented tokenomics, test coverage, license notices, and the rule that this project is not independently audited. Contract-level review belongs on the contracts repository, not in this tools repo.
