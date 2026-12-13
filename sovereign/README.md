# Sovereign Liquidity Protocol

Sovereign is a liquidity protocol being developed for GORbagana. It is designed
to let an owner create a market for an existing token, so traders can buy and
sell against that market.

## How it fits together

- **Coordinator** manages protocol and market interactions, including market
  creation, trading requests and owner actions.
- **Engine** handles market pricing, inventory and settlement.
- **Dumpster verifier** is intended to check token eligibility for supported
  creation paths.
- **Master integration** is being developed as a separate fixture-based path
  for game businesses; it is not a production-ready integration.

The tested lifecycle covers market creation and inventory allocation, trading,
fee claims, owner close and cleanup. Available routes depend on build features
and configuration; this is not a promise that every design feature is ready.

## Status

**Development only: not approved for production or participant funds.** The
programs have not been verified on GORbagana or independently audited.

An isolated validator has exercised the production-lifecycle routes through
creation, allocation, trading, fee claims, closure and cleanup with a
disposable transfer-fee token. Successful and rollback receipts were replayed
natively; some System Program and token operations were modeled. The journey
used a genesis protocol fixture and did not cover launcher or verifier
registration or address lookup table setup. It does not establish GORbagana
compatibility or cover every token and market configuration.

Renunciation, permanent locking and ownership sales are deferred from beta.
Test-fixture features are for development and must not be enabled for
production. A controlled GORbagana deployment with disposable funds and
further validation remain to be completed.

## Source layout

- `programs/coordinator/` — Coordinator program.
- `programs/engine/` — Engine program.
- `programs/dumpster-verifier/` — Dumpster eligibility verifier.
- `crates/` — shared protocol types, arithmetic, runtime and verification code.

Some ABI tests require a local, unpublished `PROTOCOL_SPEC.md` in the
`sovereign/` directory. A fresh public checkout does not include that file, so
the full Sovereign test command requires it to be supplied locally. Do not
commit it.

See the [repository README](../README.md) for development commands and the
overall project status.
