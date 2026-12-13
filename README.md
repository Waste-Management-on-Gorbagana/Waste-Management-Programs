# Waste Management Programs

On-chain programs under development for the Waste Management game on
GORbagana.

- **Master** manages game businesses and their access to tools.
- **Sovereign** is a liquidity protocol with Coordinator, Engine and Dumpster
  eligibility verifier programs.

## Status

**Development only. Not approved for production or participant funds.** The
programs have not been independently audited or verified on GORbagana.

A selected Sovereign lifecycle has been exercised on an isolated validator
using a disposable transfer-fee token: creation, allocation, trading, fee
claims, owner close and cleanup. Related success and rollback receipts were
replayed natively, with some operations modeled. This journey used a genesis
protocol fixture and did not cover launcher or verifier registration or
address lookup table setup. It is not a full beta readiness or network
compatibility assessment.

Further work includes a controlled GORbagana test deployment using disposable
funds and completing the remaining validation and operational readiness checks.

## Repository

- [`master/`](master/README.md) — Master program and its shared tool interface.
- [`sovereign/`](sovereign/README.md) — Sovereign programs, supporting crates,
  development status and test prerequisites.

Keep build artifacts and private keys out of the repository. Test-fixture
features are for development and must not be enabled for production.

## Development

Each folder is a Rust workspace with a lockfile. With Rust installed, run:

```text
cargo test --manifest-path master\Cargo.toml --locked
cargo test --manifest-path sovereign\Cargo.toml --workspace --locked
```

The Sovereign workspace test command requires a local, unpublished
`sovereign/PROTOCOL_SPEC.md`, which is not included in a fresh public checkout.
These are general development tests, not a deployment certification. Building
deployable programs also requires Solana tooling and configured program
identities. Do not deploy development fixtures.
