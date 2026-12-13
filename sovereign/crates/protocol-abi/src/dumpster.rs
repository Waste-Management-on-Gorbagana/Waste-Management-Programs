//! Sovereign adapter contract, separate from consumer-independent graduation checks.

pub const FIXTURE_VERIFIER: solana_pubkey::Pubkey = solana_pubkey::Pubkey::new_from_array([47; 32]);
pub const VERSION: u32 = 1;
pub const PROOF_TYPE: u16 = 1;
pub const SCHEMA: &[u8] = b"SOVEREIGN-DUMPSTER-VERIFIER-V1\0ordered-accounts:mint,curve,pool;exactly3;all-readonly-nonsigner-nonexecutable;origin=curve;proof_type=1;shared-graduation-policy;fixture-identity-only";
pub const PRODUCTION_SCHEMA: &[u8] = b"SOVEREIGN-DUMPSTER-VERIFIER-V1\0ordered-accounts:mint,curve,pool;exactly3;all-readonly-nonsigner-nonexecutable;origin=curve;proof_type=1;shared-graduation-policy;release-pinned-identity";

pub fn policy_hash(graduation_policy_hash: &[u8; 32]) -> [u8; 32] {
    solana_sha256_hasher::hashv(&[SCHEMA, graduation_policy_hash]).to_bytes()
}

pub fn production_policy_hash(graduation_policy_hash: &[u8; 32]) -> [u8; 32] {
    solana_sha256_hasher::hashv(&[PRODUCTION_SCHEMA, graduation_policy_hash]).to_bytes()
}
