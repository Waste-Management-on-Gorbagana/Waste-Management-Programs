# Shared Dumpster Graduation Verification

Consumer-independent Rust library used by the separate
[Sovereign verifier program](../../programs/dumpster-verifier/src/lib.rs) and
[The Trading Floor](../../../The%20Trading%20Floor/README.md).
Although housed in this workspace, it has no dependency on Sovereign's ABI,
runtime, master authorization, or Trading Floor operations.

**Native-tested and exercised through the actual verifier on isolated SBF.
No public deployment, registry activation or swap execution.**

## Shared contract

`verify(mint, curve, pool)` reads current account data and returns private-field
`Graduation` evidence or a Solana `ProgramError`. It checks:

- Distinct, nonsigner, nonexecutable accounts with pinned owners.
- An initialized Token-2022 mint; this is not its economic-risk approval.
- The launcher-owned canonical `["bonding-curve", mint]` PDA: exact 81-byte
  layout/discriminator, `complete == 1`, all four reserves zero.
- The AMM-owned canonical index-zero pool under the launcher's
  `["pool-authority", mint]` PDA, against the same mint and native WGOR.
- Exact 243-byte pool layout/discriminator, canonical bump/index, authority,
  mints and derived LP-mint/base-vault/quote-vault addresses.

Completion or settled reserves without the canonical pool is rejected, including
a prefunded System-owned account at that address. Creator handovers, curve
historical supply, and the pool's changing LP supply are not graduation identity.
The evidence hash commits the versioned policy/owners, mint and both proof
addresses and complete proof-account bytes. It is historical evidence, not a
cache that authorizes later operations.

The shared reader allows writable account privileges so a swap tool can inspect
its own pool before a typed exchange CPI; it never writes any account. The
Sovereign wrapper separately requires all three roles to be readonly. No caller
should disguise actual privileges to bypass that wrapper contract.

Graduation does **not** validate current liquidity, vault contents, LP ownership,
mint/metadata risk, spending authority, venue enablement, slippage, custody or
settlement. Those remain consumer checks. A swap must inspect evidence inside
its authorized operation and validate its own venue/settlement contract.
Admin selection is an independent eligibility path, not fabricated graduation.

## Sovereign adapter

Package `sovereign-dumpster-verifier` consumes the existing `VerifyToken`
instruction and returns the existing 184-byte verifier return frame.
Its account order is exactly `[mint, curve, pool]`; the approval instruction's
proof suffix therefore supplies `[curve, pool]`.

The request binds the real Dumpster launcher, verifier version 1 and the
adapter's `policy_hash()`, which also commits the shared policy hash.
Its unchanged identity/version/schema constants and policy-hash construction
are shared through the [Sovereign ABI contract](../protocol-abi/src/dumpster.rs).
The separate default-off [creation eligibility preflight](../../TOKEN_ELIGIBILITY_AMENDMENT.md#shared-creation-eligibility-preflight)
uses that contract and this graduation library directly, not the verifier program
crate. It rechecks current migration and the pinned immutable verifier alongside
the mandatory admin-denial gate. Its composed creation executor is native-tested
and now passes the recorded full-creation SBF campaign described below.
The result identifies the curve as canonical origin and binds the pool through
the evidence hash. Verification slot comes from the runtime Clock in the
entrypoint, not instruction data.

Default entrypoint calls reject. `test-only` binds disposable verifier `[47; 32]`;
this is not an approved production identity. Production identity/schema,
production immutable registration, production creation activation, broader SBF resource
tests and external-program upgrade/conformance checks remain release work.

## Evidence and validation

The [recorded account fixture](tests/fixtures/graduated.json) preserves the public
confirmed batch at slot 61,597,716 from 2026-11-11, inspected against SDK 2.0.1.
It is a native input fixture, not a live transaction. Lamports in the test helper
are synthetic; verification does not depend on them.

Seven shared-library tests cover the real recorded pool, every required
curve/pool byte, mutable creator/supply fields, missing/withdrawn/noncanonical
pools, length/typed-mint failures, privileges/aliases/borrows, and unchanged
accounts under all eight writable-role combinations. The adapter has one
default-rejection test and three enabled schema/request/return-contract tests.
No new property-testing framework is introduced.

```powershell
cargo test --locked -p dumpster-graduation -p sovereign-dumpster-verifier
cargo test --locked -p sovereign-dumpster-verifier --features test-only
cargo clippy --locked -p dumpster-graduation -p sovereign-dumpster-verifier --all-targets --features sovereign-dumpster-verifier/test-only -- -D warnings
```

These checks, default strict Clippy and a native fixture release build pass.
They do not exercise the actual Clock syscall, return-data CPI boundary,
immutable loader registration or validator execution.

### Isolated verifier and real ALT checkpoint

The actual 48,808-byte verifier passes SBPFv3 stack screening and is loaded with
no upgrade authority in a fresh network-isolated Agave 4.3.0 validator.
[Ten real transaction cases](../../evidence/dumpster-verifier-sbf-2026-11-14/dumpster-verifier-summary.json)
cover lookup-table creation/extension, freeze, rejected extension, legacy/v0
proofs and five rejected request/account shapes. The complete 184-byte return
matches the native oracle, including its producer and actual Clock slot.
Both successful proofs consume 23,376 CU with a 32 KiB heap request; their
packets are 392 bytes legacy and 335 bytes v0.

The table's exact frozen contents are finalized before use, with a matching
finalized blockhash/simulation/submission context for v0. Actual receipt-loaded
addresses equal all three proof accounts. All proof accounts remain unchanged.
The [provenance](../../evidence/dumpster-verifier-sbf-2026-11-14/provenance.json)
records unsuccessful setup/transport attempts and the final passing run; all
four validators are stopped without OOM.

The adapter now has four enabled tests plus an ignored exporter that was
explicitly run. These SBF tests use recorded proof data and direct verifier
invocation, not Coordinator registration/approval CPI or full Dumpster creation.
They do not establish maximum-metadata resources, heap high-water, mutable ALT
closure or Gorbagana support. The preceding native-only commands by themselves
still do not establish runtime guarantees.

### Actual Coordinator approval CPI checkpoint

A subsequent [ten-transaction campaign](../../evidence/dumpster-approval-sbf-2026-11-14/dumpster-approval-verified.json)
now covers real Coordinator launcher vetting, immutable verifier registration,
initial approval, deactivation/reactivation, stale-generation/replay rejection
and three late-instruction rollback cases. The actual verifier is invoked for
initial approval and reactivation. Native replay matches complete events,
184-byte verifier returns and all 18 tracked account states.

The actual captured launcher ELF and authority are preserved, with foreign
deployment slot and rent epoch rebased to disposable genesis zero. Launcher
code is not invoked. All four attempted validators are stopped without OOM;
[provenance](../../evidence/dumpster-approval-sbf-2026-11-14/provenance.json)
preserves the setup failures and exact source/harness hashes. This adds approval
CPI evidence, not full V3 creation, same-binary financial lifecycle, fresh live
graduation, maximum-profile resource bounds or target-chain certification.

### Complete Dumpster creation checkpoint

The subsequent [18-case protocol campaign plus two ALT transactions](../../evidence/dumpster-creation-sbf-2026-11-14/dumpster-creation-verified.json)
composes actual registry/approval with complete 26-account V3 creation, both
Engine stages, paired ownership and the 1,297-byte event. Creation without
admin selection completes before intentional late-instruction rollback;
initial denial blocks both sources, reactivation permits successful Dumpster
creation, and subsequent denial leaves the existing position unchanged.
Exact native replay matches all 29 account states, events and verifier returns.

The real frozen table resolves all seven readonly Dumpster suffix addresses.
Successful creation uses 1,371,329 CU and a 1,106-byte v0 packet; rollback peaks
at 1,371,839 CU. The oversized 1,287-byte legacy shape is not submitted.
Scoped ProgramData read locks and exact snapshot preallocation preserve CPI
checks while resolving prior compute/heap failures. Limits remain 1.4M CU and
a 32 KiB heap request; approximately 2% compute headroom is not maximum-profile
or heap high-water certification.

The [67-file evidence bundle](../../evidence/dumpster-creation-sbf-2026-11-14/integrity-manifest.json)
includes verified native replay, exact source/harness parity and attempt history;
all five validators are stopped without Docker OOM. This extends creation
evidence, not same-binary financial exits, fresh live graduation, maximum
metadata, production activation or Gorbagana compatibility.

### Resource boundary follow-up

The [resource matrix](../../evidence/dumpster-resource-sbf-2026-11-14/resource-profile-summary.json)
passes recorded plain/traced and maximum-display traced creation with exact
native replay. Completion tracing measures 2,034 Coordinator and 9,578 Engine
initialization heap bytes remaining; the maximum-display rollback consumes
1,384,383 CU against the unchanged 1.4M limit.

In that baseline, synthetic 65,885-byte mint profiles, with zero effective fee or 100 bps capped
at 777, pass native creation and actual SBF registry/approval but fail full
creation simulation. Engine attempts a full mint snapshot allocation larger
than the 26,040 heap bytes available. The failed creation is not submitted.
Approval/graduation verification success therefore does not establish
creation liveness at the admitted mint-size bound. All seven resource
validators are stopped without Docker OOM. Its plain ELFs are unchanged, and
these modified-mint profiles are not new live graduation observations.

The [bounded-snapshot follow-up](../../evidence/dumpster-bounded-sbf-2026-11-14/bounded-profile-summary.json)
replaces Engine mint copies with exact length/SHA-256 snapshots and stage-local
shared locks, preserving drift checks and rehashing on later public receipt
verification. Recorded plain/traced controls pass all 18 protocol and two ALT
transactions with exact replay. Plain creation uses 1,189,146 CU; traced uses
1,198,392 CU and leaves 2,034/9,866 Coordinator/Engine-initialization heap bytes.
The capped-fee maximum mint now completes Engine with 9,578 heap bytes free,
but Coordinator exhausts compute afterward. This is no longer the oversized
mint-copy failure, yet whole-flow creation remains blocked. Limits are
unchanged, failed creation is not submitted, and no public deployment or
participant funds are involved.
Plain capped-fee and zero-effective-fee maximum-mint controls reproduce the
Coordinator compute failure after Engine completion. The 291-file follow-up
bundle has verified download hashes; all eight task validators are stopped
without Docker OOM.

The subsequent [executor-lock campaign](../../evidence/dumpster-executor-sbf-2026-11-14/bounded-profile-summary.json)
clears that selected-profile compute blocker. Holding shared mint/ProgramData
locks from funding through event completion avoids repeated hashing without
dropping any stage checks or retaining locks in returned receipts. Six fresh
campaigns (recorded plain/traced, maximum-display traced, zero-effective-fee
maximum-mint plain, capped-fee maximum-mint plain/traced) each pass 18 protocol
and two ALT transactions with exact replay.

Recorded plain creation uses 1,040,033 CU; capped maximum-mint plain uses
1,336,020 CU. Its traced rollback uses 1,347,600 CU, leaving 52,400 CU; traced
Coordinator/Engine initialization leaves 1,962/9,578 heap bytes. Limits are
unchanged. Corrected native replay propagates the receipt epoch to Engine
instead of hardcoding 42, with epoch-0/42 regression coverage and unchanged
SBF binaries. The 418-file bundle is hash-verified, and all nine task validators
are stopped without Docker OOM. Wider margins, financial exits and target-chain
compatibility remain unverified; these fixtures are not new live graduations.

The recorded token also has a nonzero metadata-pointer authority. Sovereign's
frozen and display-only configurations still reject that, independently of
successful graduation. The separately approved
[metadata-independent fixture](../../README.md#metadata-independent-financial-validation-native-fixture)
now accepts its mint natively without following metadata pointers or parsing
display payloads. The complete SBF campaign above covers this recorded mint,
not arbitrary metadata profiles or production token admission.

Sources: [graduation/migration](https://docs.dumpster.cash/docs/protocol/graduation-migration),
the published `@dumpster-cash/dumpster-sdk` 2.0.1 IDLs and canonical PDA definitions.
Exact layouts are deliberately pinned; incompatible external upgrades reject
rather than being interpreted as a new schema.
