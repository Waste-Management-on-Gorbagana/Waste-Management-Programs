# Sovereign

Sovereign is a liquidity protocol being developed for GORbagana. Its design
lets an owner create a market for an existing token, with the Coordinator
managing protocol interactions and the Engine handling pricing and settlement.

## Status

**Development only: not approved for production or participant funds.** The
programs have not been verified on GORbagana or independently audited.

An isolated validator has exercised the production-lifecycle routes through
creation, trading, fee claims, closure and cleanup with a disposable
transfer-fee token. Successful and rollback receipts were replayed natively;
some System Program and token operations were modeled. This selected journey
does not establish GORbagana compatibility or cover every token and market
configuration.

## Reading the specification

[PROTOCOL_SPEC.md](PROTOCOL_SPEC.md) is the frozen September 2026 V2 design and
ABI baseline, not a description of everything currently available. It is
preserved unchanged because implementation tests refer to it.

Later development uses separately versioned, default-off production and
fixture features. In particular:

- The baseline describes launcher-proof eligibility. The newer test path also
  supports explicit administrator selection and a denial gate.
- The baseline describes a flat swap fee. A newer test path uses buy-side
  inventory fee tiers and a separately configured sell fee.
- The baseline describes irreversible creator-control renunciation. Renunciation,
  permanent locking and ownership sales are deferred from beta; they should not
  be presented as available features.
- The lifecycle diagram in section 6 omits the direct Open-to-Closed transition.
  The surrounding text permits closing an Open or Paused market.

These are distinctions between versions and development plans, not permission
to enable fixture features in production.

## Source layout

- `programs/coordinator/` — Coordinator program.
- `programs/engine/` — Engine program.
- `programs/dumpster-verifier/` — Dumpster eligibility verifier.
- `crates/` — shared protocol types, arithmetic, runtime and verification code.

See the [repository README](../README.md) for development commands. The
specification describes intended behavior and release requirements; it is not
an audit or a deployment guide.
