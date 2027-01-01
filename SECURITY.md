# Security

> Status: **not independently audited, not deployed**. No TSEA token exists on mainnet yet. Do not describe this repository, the contracts, or the token as audited until an independent report over the deployed commit is published.

This file covers the off-chain Rust tools in `tideseal/tools`. The Solidity contracts have their own policy in [tideseal/contracts `docs/SECURITY.md`](https://github.com/tideseal/contracts/blob/main/docs/SECURITY.md).

## Reporting a vulnerability

- Do **not** open a public issue for an exploitable or sensitive bug.
- Use GitHub private vulnerability reporting on this repository: **Security → Report a vulnerability**.
- Include the affected crate and commit, a minimal reproduction, and the impact.
- Non-sensitive bugs, docs issues, and test gaps can use the public issue templates.

A paid bug bounty is not live. Nothing is deployed.

## Scope notes

- `tideseal-core` and `tideseal-cli` are offline math helpers. They do not hold keys.
- `tideseal-keeper` can send permissionless transactions. The signing key is read only from `TIDESEAL_KEEPER_KEY`. Never put keys in flags, files, logs, issues, or pull requests.
- `tideseal-report` is read-only and needs no key.

If a report is about the on-chain contracts rather than these tools, use private reporting on [tideseal/contracts](https://github.com/tideseal/contracts) instead.
