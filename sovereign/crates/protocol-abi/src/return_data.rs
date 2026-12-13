use alloc::vec::Vec;
use borsh::{BorshDeserialize, BorshSerialize};

use crate::accounts::{EnginePool, EngineState, GorVault};
use crate::fee_policy::InventoryFeePolicyV1;
use crate::{sealed, PubkeyBytes};

pub const ENGINE_RETURN_MAGIC: [u8; 8] = *b"SOVENG4\0";
pub const RETURN_ABI_VERSION: u8 = 1;
pub const ENGINE_HEADER_LEN: usize = 76;
pub const ENGINE_SNAPSHOT_LEN: usize = 86;
pub const VERIFIER_RETURN_MAGIC: [u8; 8] = *b"SOVPROOF";
pub const VERIFIER_RETURN_LEN: usize = 184;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReturnError {
    Missing,
    ProgramMismatch,
    LengthMismatch,
    MagicMismatch,
    VersionMismatch,
    OperationMismatch,
    IdentityMismatch,
    InvalidEncoding,
    InvalidTerminalState,
    ProofRejected,
    VerificationSlotMismatch,
    SnapshotMismatch,
    VaultBalanceMismatch,
}

pub struct RuntimeReturn<'data> {
    pub program: &'data PubkeyBytes,
    pub data: &'data [u8],
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct EngineStateSnapshot {
    pub principal_gor_reserve: u64,
    pub spendable_token_reserve: u64,
    pub unclaimed_creator_fees: u64,
    pub cumulative_creator_fees_accrued: u64,
    pub cumulative_creator_fees_claimed: u64,
    pub outstanding_settled_tokens: u64,
    pub actual_gor_vault_balance: u64,
    pub actual_spendable_token_vault_balance: u64,
    pub token_vault_withheld_amount: u64,
    pub active_bin: u32,
    pub active_page: u32,
    pub open_bin_array_count: u32,
    pub open_vault_count: u8,
    pub pool_state: EngineState,
}

impl EngineStateSnapshot {
    pub fn validate_terminal(&self) -> Result<(), ReturnError> {
        if self.principal_gor_reserve != 0
            || self.spendable_token_reserve != 0
            || self.unclaimed_creator_fees != 0
            || self.outstanding_settled_tokens != 0
            || self.actual_gor_vault_balance != 0
            || self.actual_spendable_token_vault_balance != 0
            || self.token_vault_withheld_amount != 0
            || self.open_bin_array_count != 0
            || self.open_vault_count != 0
            || self.pool_state != EngineState::Unwound
        {
            return Err(ReturnError::InvalidTerminalState);
        }
        Ok(())
    }
}

pub trait EnginePayload: sealed::Sealed + BorshSerialize + BorshDeserialize {
    const VERSION: u8 = RETURN_ABI_VERSION;
    const OPERATION: u8;
    const LEN: u16;
    const NAME: &'static str;
    const FIELDS: &'static [(&'static str, &'static str)];

    fn snapshot(&self) -> &EngineStateSnapshot;
}

macro_rules! engine_payload {
    ($name:ident, $operation:literal, $length:literal, { $($field:ident: $kind:ty),* $(,)? }) => {
        engine_payload!($name, $operation, $length, RETURN_ABI_VERSION, { $($field: $kind),* });
    };
    ($name:ident, $operation:literal, $length:literal, $version:expr, { $($field:ident: $kind:ty),* $(,)? }) => {
        #[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
        pub struct $name {
            $(pub $field: $kind,)*
            pub snapshot: EngineStateSnapshot,
        }

        impl sealed::Sealed for $name {}
        impl EnginePayload for $name {
            const VERSION: u8 = $version;
            const OPERATION: u8 = $operation;
            const LEN: u16 = $length;
            const NAME: &'static str = stringify!($name);
            const FIELDS: &'static [(&'static str, &'static str)] = &[
                $((stringify!($field), stringify!($kind)),)*
            ];

            fn snapshot(&self) -> &EngineStateSnapshot {
                &self.snapshot
            }
        }
    };
}

engine_payload!(InitializePool, 1, 140, {
    requested_inventory: u64, source_debit: u64, creation_transfer_fee: u64,
    actual_inventory: u64, virtual_gor_offset: u64, bin_zero_capacity: u64,
    total_bins: u32, initialized_bins: u16,
});
engine_payload!(SetPoolState, 2, 88, { previous_state: EngineState, new_state: EngineState });
engine_payload!(SetSwapFee, 3, 90, { previous_fee_bps: u16, new_fee_bps: u16 });
engine_payload!(Buy, 4, 209, {
    requested_gor: u64, gross_gor_transferred: u64, principal_spent: u64, engine_fee: u64,
    gor_refunded: u64, net_gor_consumed: u64, gross_tokens_debited: u64,
    token_transfer_fee: u64, net_tokens_received: u64, fee_epoch: u64,
    fee_bps: u16, maximum_fee: u64, pre_fee_price: u64, effective_price: u64,
    start_bin: u32, end_bin: u32, start_page: u32, end_page: u32, is_partial: bool,
});
engine_payload!(Sell, 5, 201, {
    requested_gross_tokens: u64, gross_tokens_debited: u64, token_transfer_fee: u64,
    net_tokens_credited: u64, gross_tokens_untransferred: u64, fee_epoch: u64,
    fee_bps: u16, maximum_fee: u64, gross_gor_payout: u64, engine_fee: u64,
    net_gor_received: u64, pre_fee_price: u64, effective_price: u64,
    start_bin: u32, end_bin: u32, start_page: u32, end_page: u32, is_partial: bool,
});
engine_payload!(ClaimCreatorFees, 6, 110, {
    amount_claimed: u64, unclaimed_before: u64, unclaimed_after: u64,
});
engine_payload!(DrainPool, 7, 168, {
    gross_tokens_debited: u64, token_transfer_fee: u64, net_tokens_received: u64,
    withheld_harvested: u64, principal_gor_returned: u64, creator_fees_returned: u64,
    surplus_gor_returned: u64, pre_drain_outstanding_settled_tokens: u64,
    fee_epoch: u64, fee_bps: u16, maximum_fee: u64,
});
engine_payload!(AllocateBinPage, 8, 116, {
    page_index: u32, initialized_bins: u16, rent_funded: u64,
    previous_highest_page: u32, new_highest_page: u32, previous_open_count: u32, new_open_count: u32,
});
engine_payload!(CloseBinArray, 9, 106, {
    page_index: u32, rent_recovered: u64, previous_open_count: u32, new_open_count: u32,
});
engine_payload!(ClosePoolAndVaults, 10, 160, {
    late_gross_tokens_debited: u64, late_token_transfer_fee: u64, late_net_tokens_received: u64,
    late_withheld_harvested: u64, late_fee_epoch: u64, late_fee_bps: u16,
    late_maximum_fee: u64, late_surplus_gor_returned: u64, token_vault_rent: u64, gor_vault_rent: u64,
});
engine_payload!(SweepTokenSurplus, 11, 152, {
    pre_actual_spendable_balance: u64, accounted_spendable_reserve: u64, gross_surplus_debited: u64,
    token_transfer_fee: u64, net_surplus_received: u64, post_actual_spendable_balance: u64,
    fee_epoch: u64, fee_bps: u16, maximum_fee: u64,
});
engine_payload!(ClaimAirdroppedRewards, 12, 160, {
    pre_spendable_reward_balance: u64, pre_withheld_reward_amount: u64, gross_reward_debited: u64,
    reward_transfer_fee: u64, net_reward_received: u64, withheld_harvested_to_mint: u64,
    reward_account_rent_returned: u64, fee_epoch: u64, fee_bps: u16, maximum_fee: u64,
});

engine_payload!(SetInventoryFeePolicyV1, 13, 288, 2, {
    previous_policy: InventoryFeePolicyV1, new_policy: InventoryFeePolicyV1,
    protocol_max_swap_fee_bps: u16,
});

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct BuyInventoryFeePolicyV1 {
    pub policy: InventoryFeePolicyV1,
    pub protocol_max_swap_fee_bps: u16,
    pub buy: Buy,
}

impl sealed::Sealed for BuyInventoryFeePolicyV1 {}
impl EnginePayload for BuyInventoryFeePolicyV1 {
    const VERSION: u8 = 2;
    const OPERATION: u8 = 14;
    const LEN: u16 = 311;
    const NAME: &'static str = "BuyInventoryFeePolicyV1";
    const FIELDS: &'static [(&'static str, &'static str)] = &[
        ("policy", "InventoryFeePolicyV1"),
        ("protocol_max_swap_fee_bps", "u16"),
        ("buy", "Buy"),
    ];

    fn snapshot(&self) -> &EngineStateSnapshot {
        &self.buy.snapshot
    }
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct SellInventoryFeePolicyV1 {
    pub policy: InventoryFeePolicyV1,
    pub protocol_max_swap_fee_bps: u16,
    pub sell: Sell,
}

impl sealed::Sealed for SellInventoryFeePolicyV1 {}
impl EnginePayload for SellInventoryFeePolicyV1 {
    const VERSION: u8 = 2;
    const OPERATION: u8 = 15;
    const LEN: u16 = 303;
    const NAME: &'static str = "SellInventoryFeePolicyV1";
    const FIELDS: &'static [(&'static str, &'static str)] = &[
        ("policy", "InventoryFeePolicyV1"),
        ("protocol_max_swap_fee_bps", "u16"),
        ("sell", "Sell"),
    ];

    fn snapshot(&self) -> &EngineStateSnapshot {
        &self.sell.snapshot
    }
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct InitializePoolInventoryFeePolicyV1 {
    pub policy: InventoryFeePolicyV1,
    pub minimum_inventory: u64,
    pub transfer_fee: crate::instructions::TransferFeeQuote,
    pub initialization: InitializePool,
}

impl sealed::Sealed for InitializePoolInventoryFeePolicyV1 {}
impl EnginePayload for InitializePoolInventoryFeePolicyV1 {
    const VERSION: u8 = 2;
    const OPERATION: u8 = 16;
    const LEN: u16 = 266;
    const NAME: &'static str = "InitializePoolInventoryFeePolicyV1";
    const FIELDS: &'static [(&'static str, &'static str)] = &[
        ("policy", "InventoryFeePolicyV1"),
        ("minimum_inventory", "u64"),
        ("transfer_fee", "TransferFeeQuote"),
        ("initialization", "InitializePool"),
    ];

    fn snapshot(&self) -> &EngineStateSnapshot {
        &self.initialization.snapshot
    }
}

pub fn encode_engine_return<Payload: EnginePayload>(
    sovereign: &PubkeyBytes,
    engine_pool: &PubkeyBytes,
    payload: &Payload,
) -> Result<Vec<u8>, ReturnError> {
    if Payload::OPERATION == ClosePoolAndVaults::OPERATION {
        payload.snapshot().validate_terminal()?;
    }
    let mut data = Vec::with_capacity(ENGINE_HEADER_LEN + usize::from(Payload::LEN));
    data.extend_from_slice(&ENGINE_RETURN_MAGIC);
    data.push(Payload::VERSION);
    data.push(Payload::OPERATION);
    data.extend_from_slice(&Payload::LEN.to_le_bytes());
    data.extend_from_slice(sovereign);
    data.extend_from_slice(engine_pool);
    payload
        .serialize(&mut data)
        .map_err(|_| ReturnError::InvalidEncoding)?;
    if data.len() != ENGINE_HEADER_LEN + usize::from(Payload::LEN) {
        return Err(ReturnError::LengthMismatch);
    }
    Ok(data)
}

pub fn encode_engine_return_into<Payload: EnginePayload>(
    sovereign: &PubkeyBytes,
    engine_pool: &PubkeyBytes,
    payload: &Payload,
    data: &mut [u8],
) -> Result<(), ReturnError> {
    if Payload::OPERATION == ClosePoolAndVaults::OPERATION {
        payload.snapshot().validate_terminal()?;
    }
    if data.len() != ENGINE_HEADER_LEN + usize::from(Payload::LEN) {
        return Err(ReturnError::LengthMismatch);
    }
    data[..8].copy_from_slice(&ENGINE_RETURN_MAGIC);
    data[8] = Payload::VERSION;
    data[9] = Payload::OPERATION;
    data[10..12].copy_from_slice(&Payload::LEN.to_le_bytes());
    data[12..44].copy_from_slice(sovereign);
    data[44..ENGINE_HEADER_LEN].copy_from_slice(engine_pool);
    let mut remaining = &mut data[ENGINE_HEADER_LEN..];
    payload
        .serialize(&mut remaining)
        .map_err(|_| ReturnError::InvalidEncoding)?;
    if !remaining.is_empty() {
        return Err(ReturnError::LengthMismatch);
    }
    Ok(())
}

pub fn decode_engine_return<Payload: EnginePayload>(
    returned: Option<RuntimeReturn<'_>>,
    expected_engine_program: &PubkeyBytes,
    expected_sovereign: &PubkeyBytes,
    expected_engine_pool: &PubkeyBytes,
) -> Result<Payload, ReturnError> {
    let returned = returned.ok_or(ReturnError::Missing)?;
    if returned.program != expected_engine_program {
        return Err(ReturnError::ProgramMismatch);
    }
    let data = returned.data;
    if data.len() != ENGINE_HEADER_LEN + usize::from(Payload::LEN) {
        return Err(ReturnError::LengthMismatch);
    }
    if data[..8] != ENGINE_RETURN_MAGIC {
        return Err(ReturnError::MagicMismatch);
    }
    if data[8] != Payload::VERSION {
        return Err(ReturnError::VersionMismatch);
    }
    if data[9] != Payload::OPERATION {
        return Err(ReturnError::OperationMismatch);
    }
    if data[10..12] != Payload::LEN.to_le_bytes() {
        return Err(ReturnError::LengthMismatch);
    }
    if data[12..44] != *expected_sovereign || data[44..76] != *expected_engine_pool {
        return Err(ReturnError::IdentityMismatch);
    }
    let payload = Payload::try_from_slice(&data[ENGINE_HEADER_LEN..])
        .map_err(|_| ReturnError::InvalidEncoding)?;
    if Payload::OPERATION == ClosePoolAndVaults::OPERATION {
        payload.snapshot().validate_terminal()?;
    }
    Ok(payload)
}

#[derive(Debug, Clone, Copy)]
pub struct ObservedVaultBalances {
    pub gor_lamports: u64,
    pub gor_rent_exempt_minimum: u64,
    pub spendable_tokens: u64,
    pub withheld_tokens: u64,
}

pub fn reconcile_live_snapshot(
    snapshot: &EngineStateSnapshot,
    pool: &EnginePool,
    gor_vault: &GorVault,
    balances: ObservedVaultBalances,
) -> Result<(), ReturnError> {
    let actual_gor_vault_balance = balances
        .gor_lamports
        .checked_sub(balances.gor_rent_exempt_minimum)
        .ok_or(ReturnError::VaultBalanceMismatch)?;
    let accounted_gor = pool
        .principal_gor_reserve
        .checked_add(pool.unclaimed_creator_fees)
        .ok_or(ReturnError::VaultBalanceMismatch)?;
    if gor_vault.accounted_principal_gor != pool.principal_gor_reserve
        || gor_vault.accounted_creator_fees != pool.unclaimed_creator_fees
        || actual_gor_vault_balance < accounted_gor
        || balances.spendable_tokens < pool.spendable_token_reserve
    {
        return Err(ReturnError::VaultBalanceMismatch);
    }
    let expected = EngineStateSnapshot {
        principal_gor_reserve: pool.principal_gor_reserve,
        spendable_token_reserve: pool.spendable_token_reserve,
        unclaimed_creator_fees: pool.unclaimed_creator_fees,
        cumulative_creator_fees_accrued: pool.cumulative_creator_fees_accrued,
        cumulative_creator_fees_claimed: pool.cumulative_creator_fees_claimed,
        outstanding_settled_tokens: pool.outstanding_settled_tokens,
        actual_gor_vault_balance,
        actual_spendable_token_vault_balance: balances.spendable_tokens,
        token_vault_withheld_amount: balances.withheld_tokens,
        active_bin: pool.active_bin,
        active_page: pool.active_bin / 128,
        open_bin_array_count: pool.open_bin_array_count,
        open_vault_count: pool.open_vault_count,
        pool_state: pool.pool_state,
    };
    if *snapshot != expected {
        return Err(ReturnError::SnapshotMismatch);
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct VerifierProof {
    pub verified: bool,
    pub mint: PubkeyBytes,
    pub launcher_program: PubkeyBytes,
    pub verifier_program: PubkeyBytes,
    pub verifier_version: u32,
    pub proof_type: u16,
    pub canonical_origin_account: PubkeyBytes,
    pub proof_hash: [u8; 32],
    pub verification_slot: u64,
}

pub struct ExpectedVerifier {
    pub verifier_program: PubkeyBytes,
    pub mint: PubkeyBytes,
    pub launcher_program: PubkeyBytes,
    pub verifier_version: u32,
    pub current_slot: u64,
}

pub fn encode_verifier_return(proof: &VerifierProof) -> Result<Vec<u8>, ReturnError> {
    let mut data = Vec::with_capacity(VERIFIER_RETURN_LEN);
    data.extend_from_slice(&VERIFIER_RETURN_MAGIC);
    data.push(RETURN_ABI_VERSION);
    proof
        .serialize(&mut data)
        .map_err(|_| ReturnError::InvalidEncoding)?;
    if data.len() != VERIFIER_RETURN_LEN {
        return Err(ReturnError::LengthMismatch);
    }
    Ok(data)
}

pub fn decode_verifier_return(
    returned: Option<RuntimeReturn<'_>>,
    expected: &ExpectedVerifier,
) -> Result<VerifierProof, ReturnError> {
    let returned = returned.ok_or(ReturnError::Missing)?;
    if *returned.program != expected.verifier_program {
        return Err(ReturnError::ProgramMismatch);
    }
    let data = returned.data;
    if data.len() != VERIFIER_RETURN_LEN {
        return Err(ReturnError::LengthMismatch);
    }
    if data[..8] != VERIFIER_RETURN_MAGIC {
        return Err(ReturnError::MagicMismatch);
    }
    if data[8] != RETURN_ABI_VERSION {
        return Err(ReturnError::VersionMismatch);
    }
    let proof =
        VerifierProof::try_from_slice(&data[9..]).map_err(|_| ReturnError::InvalidEncoding)?;
    if proof.verifier_program != expected.verifier_program
        || proof.mint != expected.mint
        || proof.launcher_program != expected.launcher_program
        || proof.verifier_version != expected.verifier_version
    {
        return Err(ReturnError::IdentityMismatch);
    }
    if !proof.verified {
        return Err(ReturnError::ProofRejected);
    }
    if proof.verification_slot != expected.current_slot {
        return Err(ReturnError::VerificationSlotMismatch);
    }
    Ok(proof)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verifier_fixture() -> (VerifierProof, ExpectedVerifier) {
        let proof = VerifierProof {
            verified: true,
            mint: [2; 32],
            launcher_program: [3; 32],
            verifier_program: [1; 32],
            verifier_version: 0x0102_0304,
            proof_type: 0x0506,
            canonical_origin_account: [4; 32],
            proof_hash: [5; 32],
            verification_slot: 0x0708_090a_0b0c_0d0e,
        };
        let expected = ExpectedVerifier {
            verifier_program: proof.verifier_program,
            mint: proof.mint,
            launcher_program: proof.launcher_program,
            verifier_version: proof.verifier_version,
            current_slot: proof.verification_slot,
        };
        (proof, expected)
    }

    fn decode_proof(
        data: &[u8],
        expected: &ExpectedVerifier,
    ) -> Result<VerifierProof, ReturnError> {
        decode_verifier_return(
            Some(RuntimeReturn {
                program: &[1; 32],
                data,
            }),
            expected,
        )
    }

    #[test]
    fn verifier_bytes_match_independently_assembled_layout() {
        let (proof, expected) = verifier_fixture();
        let mut data = b"SOVPROOF\x01\x01".to_vec();
        data.extend_from_slice(&[2; 32]);
        data.extend_from_slice(&[3; 32]);
        data.extend_from_slice(&[1; 32]);
        data.extend_from_slice(&[4, 3, 2, 1, 6, 5]);
        data.extend_from_slice(&[4; 32]);
        data.extend_from_slice(&[5; 32]);
        data.extend_from_slice(&[14, 13, 12, 11, 10, 9, 8, 7]);
        assert_eq!(data.len(), 184);
        assert_eq!(encode_verifier_return(&proof).unwrap(), data);
        assert_eq!(decode_proof(&data, &expected), Ok(proof));
        for length in 0..data.len() {
            assert_eq!(
                decode_proof(&data[..length], &expected),
                Err(ReturnError::LengthMismatch)
            );
        }
        data.push(0);
        assert_eq!(
            decode_proof(&data, &expected),
            Err(ReturnError::LengthMismatch)
        );
    }

    #[test]
    fn verifier_rejects_wrong_domains_identities_negative_proofs_and_stale_slots() {
        let (proof, expected) = verifier_fixture();
        assert_eq!(
            decode_verifier_return(None, &expected),
            Err(ReturnError::Missing)
        );
        assert_eq!(
            decode_verifier_return(
                Some(RuntimeReturn {
                    program: &[9; 32],
                    data: b"sentinel"
                }),
                &expected
            ),
            Err(ReturnError::ProgramMismatch)
        );
        for (offset, value, error) in [
            (0, 0, ReturnError::MagicMismatch),
            (8, 2, ReturnError::VersionMismatch),
            (9, 2, ReturnError::InvalidEncoding),
            (9, 0, ReturnError::ProofRejected),
            (10, 0, ReturnError::IdentityMismatch),
            (42, 0, ReturnError::IdentityMismatch),
            (74, 0, ReturnError::IdentityMismatch),
            (106, 0, ReturnError::IdentityMismatch),
            (176, 0, ReturnError::VerificationSlotMismatch),
        ] {
            let mut data = encode_verifier_return(&proof).unwrap();
            data[offset] = value;
            assert_eq!(decode_proof(&data, &expected), Err(error));
        }
        for slot in [expected.current_slot - 1, expected.current_slot + 1] {
            let mut changed = proof.clone();
            changed.verification_slot = slot;
            assert_eq!(
                decode_proof(&encode_verifier_return(&changed).unwrap(), &expected),
                Err(ReturnError::VerificationSlotMismatch)
            );
        }
    }

    fn live_fixture() -> (
        EnginePool,
        GorVault,
        ObservedVaultBalances,
        EngineStateSnapshot,
    ) {
        let mut pool = EnginePool::try_from_slice(&[0; 384]).unwrap();
        pool.account_version = 1;
        pool.principal_gor_reserve = 100;
        pool.unclaimed_creator_fees = 7;
        pool.spendable_token_reserve = 200;
        pool.outstanding_settled_tokens = 50;
        pool.cumulative_creator_fees_accrued = 10;
        pool.cumulative_creator_fees_claimed = 3;
        pool.active_bin = 129;
        pool.open_bin_array_count = 2;
        pool.open_vault_count = 2;
        let mut vault = GorVault::try_from_slice(&[0; 115]).unwrap();
        vault.account_version = 1;
        vault.accounted_principal_gor = 100;
        vault.accounted_creator_fees = 7;
        let balances = ObservedVaultBalances {
            gor_lamports: 1_110,
            gor_rent_exempt_minimum: 1_000,
            spendable_tokens: 205,
            withheld_tokens: 2,
        };
        let snapshot = EngineStateSnapshot {
            principal_gor_reserve: 100,
            spendable_token_reserve: 200,
            unclaimed_creator_fees: 7,
            cumulative_creator_fees_accrued: 10,
            cumulative_creator_fees_claimed: 3,
            outstanding_settled_tokens: 50,
            actual_gor_vault_balance: 110,
            actual_spendable_token_vault_balance: 205,
            token_vault_withheld_amount: 2,
            active_bin: 129,
            active_page: 1,
            open_bin_array_count: 2,
            open_vault_count: 2,
            pool_state: EngineState::Trading,
        };
        (pool, vault, balances, snapshot)
    }

    #[test]
    fn live_snapshot_reconciles_every_field_and_keeps_surplus_separate() {
        let (pool, vault, balances, snapshot) = live_fixture();
        assert_eq!(
            reconcile_live_snapshot(&snapshot, &pool, &vault, balances),
            Ok(())
        );
        let data = borsh::to_vec(&snapshot).unwrap();
        for offset in [0, 8, 16, 24, 32, 40, 48, 56, 64, 72, 76, 80, 84, 85] {
            let mut changed = data.clone();
            changed[offset] ^= 1;
            let changed = EngineStateSnapshot::try_from_slice(&changed).unwrap();
            assert_eq!(
                reconcile_live_snapshot(&changed, &pool, &vault, balances),
                Err(ReturnError::SnapshotMismatch)
            );
        }
        let mut rent_included = snapshot.clone();
        rent_included.actual_gor_vault_balance = balances.gor_lamports;
        assert_eq!(
            reconcile_live_snapshot(&rent_included, &pool, &vault, balances),
            Err(ReturnError::SnapshotMismatch)
        );
    }

    #[test]
    fn live_snapshot_rejects_vault_drift_insolvency_and_overflow() {
        let (mut pool, mut vault, balances, snapshot) = live_fixture();
        for changed in [
            ObservedVaultBalances {
                gor_lamports: 999,
                ..balances
            },
            ObservedVaultBalances {
                gor_lamports: 1_106,
                ..balances
            },
            ObservedVaultBalances {
                spendable_tokens: 199,
                ..balances
            },
        ] {
            assert_eq!(
                reconcile_live_snapshot(&snapshot, &pool, &vault, changed),
                Err(ReturnError::VaultBalanceMismatch)
            );
        }
        vault.accounted_principal_gor += 1;
        assert_eq!(
            reconcile_live_snapshot(&snapshot, &pool, &vault, balances),
            Err(ReturnError::VaultBalanceMismatch)
        );
        vault.accounted_principal_gor -= 1;
        vault.accounted_creator_fees += 1;
        assert_eq!(
            reconcile_live_snapshot(&snapshot, &pool, &vault, balances),
            Err(ReturnError::VaultBalanceMismatch)
        );
        pool.principal_gor_reserve = u64::MAX;
        assert_eq!(
            reconcile_live_snapshot(&snapshot, &pool, &vault, balances),
            Err(ReturnError::VaultBalanceMismatch)
        );
    }

    fn fixture<Payload: EnginePayload>() -> Vec<u8> {
        let mut data = ENGINE_RETURN_MAGIC.to_vec();
        data.extend_from_slice(&[1, Payload::OPERATION]);
        data.extend_from_slice(&Payload::LEN.to_le_bytes());
        data.extend_from_slice(&[2; 32]);
        data.extend_from_slice(&[3; 32]);
        data.resize(ENGINE_HEADER_LEN + usize::from(Payload::LEN), 0);
        if Payload::OPERATION == 10 {
            *data.last_mut().unwrap() = 2;
        }
        data
    }

    fn decode<Payload: EnginePayload>(data: &[u8]) -> Result<Payload, ReturnError> {
        decode_engine_return(
            Some(RuntimeReturn {
                program: &[1; 32],
                data,
            }),
            &[1; 32],
            &[2; 32],
            &[3; 32],
        )
    }

    fn fee_policy_buy_payload() -> BuyInventoryFeePolicyV1 {
        BuyInventoryFeePolicyV1 {
            policy: crate::fee_policy::tests::fixture(),
            protocol_max_swap_fee_bps: 2_000,
            buy: Buy {
                requested_gor: 100,
                gross_gor_transferred: 100,
                principal_spent: 80,
                engine_fee: 2,
                gor_refunded: 18,
                net_gor_consumed: 82,
                gross_tokens_debited: 20,
                token_transfer_fee: 3,
                net_tokens_received: 17,
                fee_epoch: 42,
                fee_bps: 250,
                maximum_fee: 7,
                pre_fee_price: 4_000,
                effective_price: 4_823,
                start_bin: 127,
                end_bin: 129,
                start_page: 0,
                end_page: 1,
                is_partial: true,
                snapshot: live_fixture().3,
            },
        }
    }

    #[test]
    fn fee_policy_buy_return_preserves_exact_policy_cap_buy_and_snapshot_offsets() {
        let payload = fee_policy_buy_payload();
        let data = encode_engine_return(&[2; 32], &[3; 32], &payload).unwrap();
        let mut expected = b"SOVENG4\0\x02\x0e\x37\x01".to_vec();
        expected.extend_from_slice(&[2; 32]);
        expected.extend_from_slice(&[3; 32]);
        expected.extend_from_slice(&payload.policy.encode().unwrap());
        expected.extend_from_slice(&2_000_u16.to_le_bytes());
        for amount in [100_u64, 100, 80, 2, 18, 82, 20, 3, 17, 42] {
            expected.extend_from_slice(&amount.to_le_bytes());
        }
        expected.extend_from_slice(&250_u16.to_le_bytes());
        for amount in [7_u64, 4_000, 4_823] {
            expected.extend_from_slice(&amount.to_le_bytes());
        }
        for index in [127_u32, 129, 0, 1] {
            expected.extend_from_slice(&index.to_le_bytes());
        }
        expected.push(1);
        expected.extend_from_slice(&borsh::to_vec(&payload.buy.snapshot).unwrap());
        assert_eq!(data, expected);
        assert_eq!(data.len(), 387);
        assert_eq!(&data[301..], &borsh::to_vec(payload.snapshot()).unwrap());
        assert_eq!(decode::<BuyInventoryFeePolicyV1>(&data), Ok(payload));
        assert_eq!((Buy::VERSION, Buy::OPERATION, Buy::LEN), (1, 4, 209));
    }

    #[test]
    fn fee_policy_buy_return_rejects_wrong_framing_identity_and_malformed_policy() {
        let payload = fee_policy_buy_payload();
        let data = encode_engine_return(&[2; 32], &[3; 32], &payload).unwrap();
        for length in 0..data.len() {
            assert_eq!(
                decode::<BuyInventoryFeePolicyV1>(&data[..length]),
                Err(ReturnError::LengthMismatch)
            );
        }
        let mut extra = data.clone();
        extra.push(0);
        assert_eq!(
            decode::<BuyInventoryFeePolicyV1>(&extra),
            Err(ReturnError::LengthMismatch)
        );
        for (offset, value, error) in [
            (0, 0, ReturnError::MagicMismatch),
            (10, 0, ReturnError::LengthMismatch),
            (12, 0, ReturnError::IdentityMismatch),
            (44, 0, ReturnError::IdentityMismatch),
            (76, 2, ReturnError::InvalidEncoding),
            (77, 9, ReturnError::InvalidEncoding),
            (126, 1, ReturnError::InvalidEncoding),
            (300, 2, ReturnError::InvalidEncoding),
            (386, 255, ReturnError::InvalidEncoding),
        ] {
            let mut changed = data.clone();
            changed[offset] = value;
            assert_eq!(decode::<BuyInventoryFeePolicyV1>(&changed), Err(error));
        }
        for value in 0..=u8::MAX {
            let mut changed = data.clone();
            changed[8] = value;
            assert_eq!(
                decode::<BuyInventoryFeePolicyV1>(&changed).is_ok(),
                value == 2
            );
            changed = data.clone();
            changed[9] = value;
            assert_eq!(
                decode::<BuyInventoryFeePolicyV1>(&changed).is_ok(),
                value == 14
            );
        }
        assert_eq!(
            decode_engine_return::<BuyInventoryFeePolicyV1>(None, &[1; 32], &[2; 32], &[3; 32]),
            Err(ReturnError::Missing)
        );
        assert_eq!(
            decode_engine_return::<BuyInventoryFeePolicyV1>(
                Some(RuntimeReturn {
                    program: &[9; 32],
                    data: &data
                }),
                &[1; 32],
                &[2; 32],
                &[3; 32]
            ),
            Err(ReturnError::ProgramMismatch)
        );
        let mut invalid = payload;
        invalid.policy.buy_tier_count = 9;
        assert_eq!(
            encode_engine_return(&[2; 32], &[3; 32], &invalid),
            Err(ReturnError::InvalidEncoding)
        );
        assert_eq!(
            encode_engine_return_into(
                &[2; 32],
                &[3; 32],
                &invalid,
                &mut alloc::vec![0; data.len()]
            ),
            Err(ReturnError::InvalidEncoding)
        );
    }

    #[test]
    fn fee_policy_buy_return_cannot_be_confused_with_frozen_buy_or_policy_update() {
        let payload = fee_policy_buy_payload();
        let data = encode_engine_return(&[2; 32], &[3; 32], &payload).unwrap();
        let legacy = encode_engine_return(&[2; 32], &[3; 32], &payload.buy).unwrap();
        assert!(decode::<Buy>(&data).is_err());
        assert!(decode::<BuyInventoryFeePolicyV1>(&legacy).is_err());
        assert!(decode::<SetInventoryFeePolicyV1>(&data).is_err());
        let mut disguised = legacy;
        disguised.resize(data.len(), 0);
        disguised[9] = 14;
        disguised[10..12].copy_from_slice(&311_u16.to_le_bytes());
        assert_eq!(
            decode::<BuyInventoryFeePolicyV1>(&disguised),
            Err(ReturnError::VersionMismatch)
        );
    }

    fn fee_policy_sell_payload() -> SellInventoryFeePolicyV1 {
        SellInventoryFeePolicyV1 {
            policy: crate::fee_policy::tests::fixture(),
            protocol_max_swap_fee_bps: 2_000,
            sell: Sell {
                requested_gross_tokens: 100,
                gross_tokens_debited: 83,
                token_transfer_fee: 3,
                net_tokens_credited: 80,
                gross_tokens_untransferred: 17,
                fee_epoch: 42,
                fee_bps: 250,
                maximum_fee: 7,
                gross_gor_payout: 400,
                engine_fee: 12,
                net_gor_received: 388,
                pre_fee_price: 5_000,
                effective_price: 4_674,
                start_bin: 129,
                end_bin: 127,
                start_page: 1,
                end_page: 0,
                is_partial: true,
                snapshot: live_fixture().3,
            },
        }
    }

    fn fee_policy_initialization_payload() -> InitializePoolInventoryFeePolicyV1 {
        InitializePoolInventoryFeePolicyV1 {
            policy: InventoryFeePolicyV1::creation_default(97).unwrap(),
            minimum_inventory: 90,
            transfer_fee: crate::instructions::TransferFeeQuote {
                epoch: 42,
                basis_points: 250,
                maximum_fee: 7,
            },
            initialization: InitializePool {
                requested_inventory: 100,
                source_debit: 100,
                creation_transfer_fee: 3,
                actual_inventory: 97,
                virtual_gor_offset: 1000,
                bin_zero_capacity: 1,
                total_bins: 6250,
                initialized_bins: 128,
                snapshot: live_fixture().3,
            },
        }
    }

    #[test]
    fn fee_policy_initialization_return_has_exact_field_order_and_lengths() {
        let payload = fee_policy_initialization_payload();
        let data = encode_engine_return(&[2; 32], &[3; 32], &payload).unwrap();
        let mut expected = b"SOVENG4\0\x02\x10\x0a\x01".to_vec();
        expected.extend_from_slice(&[2; 32]);
        expected.extend_from_slice(&[3; 32]);
        expected.extend_from_slice(&payload.policy.encode().unwrap());
        expected.extend_from_slice(&90_u64.to_le_bytes());
        expected.extend_from_slice(&42_u64.to_le_bytes());
        expected.extend_from_slice(&250_u16.to_le_bytes());
        expected.extend_from_slice(&7_u64.to_le_bytes());
        for amount in [100_u64, 100, 3, 97, 1000, 1] {
            expected.extend_from_slice(&amount.to_le_bytes());
        }
        expected.extend_from_slice(&6250_u32.to_le_bytes());
        expected.extend_from_slice(&128_u16.to_le_bytes());
        expected.extend_from_slice(&borsh::to_vec(payload.snapshot()).unwrap());
        assert_eq!(data, expected);
        assert_eq!(data.len(), 342);
        assert_eq!(&data[256..], borsh::to_vec(payload.snapshot()).unwrap());
        assert_eq!(
            decode::<InitializePoolInventoryFeePolicyV1>(&data),
            Ok(payload)
        );
        assert_eq!(
            (
                InitializePool::VERSION,
                InitializePool::OPERATION,
                InitializePool::LEN
            ),
            (1, 1, 140)
        );
    }

    #[test]
    fn fee_policy_initialization_return_rejects_malformed_frames_and_wrong_producer() {
        let payload = fee_policy_initialization_payload();
        let data = encode_engine_return(&[2; 32], &[3; 32], &payload).unwrap();
        for length in 0..data.len() {
            assert_eq!(
                decode::<InitializePoolInventoryFeePolicyV1>(&data[..length]),
                Err(ReturnError::LengthMismatch)
            );
        }
        let mut extra = data.clone();
        extra.push(0);
        assert_eq!(
            decode::<InitializePoolInventoryFeePolicyV1>(&extra),
            Err(ReturnError::LengthMismatch)
        );
        for (offset, value, error) in [
            (0, 0, ReturnError::MagicMismatch),
            (10, 0, ReturnError::LengthMismatch),
            (12, 0, ReturnError::IdentityMismatch),
            (44, 0, ReturnError::IdentityMismatch),
            (76, 2, ReturnError::InvalidEncoding),
            (77, 9, ReturnError::InvalidEncoding),
            (106, 1, ReturnError::InvalidEncoding),
            (341, 255, ReturnError::InvalidEncoding),
        ] {
            let mut changed = data.clone();
            changed[offset] = value;
            assert_eq!(
                decode::<InitializePoolInventoryFeePolicyV1>(&changed),
                Err(error)
            );
        }
        for value in 0..=u8::MAX {
            let mut changed = data.clone();
            changed[8] = value;
            assert_eq!(
                decode::<InitializePoolInventoryFeePolicyV1>(&changed).is_ok(),
                value == 2
            );
            changed = data.clone();
            changed[9] = value;
            assert_eq!(
                decode::<InitializePoolInventoryFeePolicyV1>(&changed).is_ok(),
                value == 16
            );
        }
        assert_eq!(
            decode_engine_return::<InitializePoolInventoryFeePolicyV1>(
                None, &[1; 32], &[2; 32], &[3; 32]
            ),
            Err(ReturnError::Missing)
        );
        assert_eq!(
            decode_engine_return::<InitializePoolInventoryFeePolicyV1>(
                Some(RuntimeReturn {
                    program: &[9; 32],
                    data: &data
                }),
                &[1; 32],
                &[2; 32],
                &[3; 32]
            ),
            Err(ReturnError::ProgramMismatch)
        );
        let mut invalid = payload;
        invalid.policy.buy_tier_count = 9;
        assert_eq!(
            encode_engine_return(&[2; 32], &[3; 32], &invalid),
            Err(ReturnError::InvalidEncoding)
        );
    }

    #[test]
    fn fee_policy_initialization_return_is_isolated_from_existing_returns() {
        let payload = fee_policy_initialization_payload();
        check_fixed_encoding(&payload);
        let data = encode_engine_return(&[2; 32], &[3; 32], &payload).unwrap();
        let legacy = encode_engine_return(&[2; 32], &[3; 32], &payload.initialization).unwrap();
        assert_eq!(legacy.len(), 216);
        assert!(decode::<InitializePool>(&data).is_err());
        assert!(decode::<InitializePoolInventoryFeePolicyV1>(&legacy).is_err());
        assert!(decode::<BuyInventoryFeePolicyV1>(&data).is_err());
        assert!(decode::<SellInventoryFeePolicyV1>(&data).is_err());
        assert!(decode::<SetInventoryFeePolicyV1>(&data).is_err());
        for other in [
            encode_engine_return(&[2; 32], &[3; 32], &fee_policy_buy_payload()).unwrap(),
            encode_engine_return(&[2; 32], &[3; 32], &fee_policy_sell_payload()).unwrap(),
            encode_engine_return(&[2; 32], &[3; 32], &fee_policy_payload()).unwrap(),
        ] {
            assert!(decode::<InitializePoolInventoryFeePolicyV1>(&other).is_err());
        }
        let mut disguised = legacy;
        disguised.resize(data.len(), 0);
        disguised[9] = 16;
        disguised[10..12].copy_from_slice(&266_u16.to_le_bytes());
        assert_eq!(
            decode::<InitializePoolInventoryFeePolicyV1>(&disguised),
            Err(ReturnError::VersionMismatch)
        );
    }

    #[test]
    fn fee_policy_sell_return_preserves_exact_policy_cap_sell_and_snapshot_offsets() {
        let payload = fee_policy_sell_payload();
        let data = encode_engine_return(&[2; 32], &[3; 32], &payload).unwrap();
        let mut expected = b"SOVENG4\0\x02\x0f\x2f\x01".to_vec();
        expected.extend_from_slice(&[2; 32]);
        expected.extend_from_slice(&[3; 32]);
        expected.extend_from_slice(&payload.policy.encode().unwrap());
        expected.extend_from_slice(&2_000_u16.to_le_bytes());
        for amount in [100_u64, 83, 3, 80, 17, 42] {
            expected.extend_from_slice(&amount.to_le_bytes());
        }
        expected.extend_from_slice(&250_u16.to_le_bytes());
        for amount in [7_u64, 400, 12, 388, 5_000, 4_674] {
            expected.extend_from_slice(&amount.to_le_bytes());
        }
        for index in [129_u32, 127, 1, 0] {
            expected.extend_from_slice(&index.to_le_bytes());
        }
        expected.push(1);
        expected.extend_from_slice(&borsh::to_vec(payload.snapshot()).unwrap());
        assert_eq!(data, expected);
        assert_eq!(data.len(), 379);
        assert_eq!(&data[293..], &borsh::to_vec(payload.snapshot()).unwrap());
        assert_eq!(decode::<SellInventoryFeePolicyV1>(&data), Ok(payload));
        assert_eq!((Sell::VERSION, Sell::OPERATION, Sell::LEN), (1, 5, 201));
    }

    #[test]
    fn fee_policy_sell_return_rejects_wrong_framing_identity_and_malformed_policy() {
        let payload = fee_policy_sell_payload();
        let data = encode_engine_return(&[2; 32], &[3; 32], &payload).unwrap();
        for length in 0..data.len() {
            assert_eq!(
                decode::<SellInventoryFeePolicyV1>(&data[..length]),
                Err(ReturnError::LengthMismatch)
            );
        }
        let mut extra = data.clone();
        extra.push(0);
        assert_eq!(
            decode::<SellInventoryFeePolicyV1>(&extra),
            Err(ReturnError::LengthMismatch)
        );
        for (offset, value, error) in [
            (0, 0, ReturnError::MagicMismatch),
            (10, 0, ReturnError::LengthMismatch),
            (12, 0, ReturnError::IdentityMismatch),
            (44, 0, ReturnError::IdentityMismatch),
            (76, 2, ReturnError::InvalidEncoding),
            (77, 9, ReturnError::InvalidEncoding),
            (126, 1, ReturnError::InvalidEncoding),
            (292, 2, ReturnError::InvalidEncoding),
            (378, 255, ReturnError::InvalidEncoding),
        ] {
            let mut changed = data.clone();
            changed[offset] = value;
            assert_eq!(decode::<SellInventoryFeePolicyV1>(&changed), Err(error));
        }
        for value in 0..=u8::MAX {
            let mut changed = data.clone();
            changed[8] = value;
            assert_eq!(
                decode::<SellInventoryFeePolicyV1>(&changed).is_ok(),
                value == 2
            );
            changed = data.clone();
            changed[9] = value;
            assert_eq!(
                decode::<SellInventoryFeePolicyV1>(&changed).is_ok(),
                value == 15
            );
        }
        assert_eq!(
            decode_engine_return::<SellInventoryFeePolicyV1>(None, &[1; 32], &[2; 32], &[3; 32]),
            Err(ReturnError::Missing)
        );
        assert_eq!(
            decode_engine_return::<SellInventoryFeePolicyV1>(
                Some(RuntimeReturn {
                    program: &[9; 32],
                    data: &data
                }),
                &[1; 32],
                &[2; 32],
                &[3; 32]
            ),
            Err(ReturnError::ProgramMismatch)
        );
        let mut invalid = payload;
        invalid.policy.buy_tier_count = 9;
        assert_eq!(
            encode_engine_return(&[2; 32], &[3; 32], &invalid),
            Err(ReturnError::InvalidEncoding)
        );
    }

    #[test]
    fn fee_policy_sell_return_is_isolated_from_frozen_sell_and_other_draft_returns() {
        let payload = fee_policy_sell_payload();
        let data = encode_engine_return(&[2; 32], &[3; 32], &payload).unwrap();
        let legacy = encode_engine_return(&[2; 32], &[3; 32], &payload.sell).unwrap();
        let buy = encode_engine_return(&[2; 32], &[3; 32], &fee_policy_buy_payload()).unwrap();
        let update = encode_engine_return(&[2; 32], &[3; 32], &fee_policy_payload()).unwrap();
        assert!(decode::<Sell>(&data).is_err());
        assert!(decode::<SellInventoryFeePolicyV1>(&legacy).is_err());
        assert!(decode::<BuyInventoryFeePolicyV1>(&data).is_err());
        assert!(decode::<SellInventoryFeePolicyV1>(&buy).is_err());
        assert!(decode::<SetInventoryFeePolicyV1>(&data).is_err());
        assert!(decode::<SellInventoryFeePolicyV1>(&update).is_err());
        let mut disguised = legacy;
        disguised.resize(data.len(), 0);
        disguised[9] = 15;
        disguised[10..12].copy_from_slice(&303_u16.to_le_bytes());
        assert_eq!(
            decode::<SellInventoryFeePolicyV1>(&disguised),
            Err(ReturnError::VersionMismatch)
        );
    }

    fn fee_policy_payload() -> SetInventoryFeePolicyV1 {
        let previous_policy = crate::fee_policy::tests::fixture();
        let mut new_policy = previous_policy.clone();
        new_policy.revision += 1;
        new_policy.sell_fee_bps = 20;
        SetInventoryFeePolicyV1 {
            previous_policy,
            new_policy,
            protocol_max_swap_fee_bps: 2_000,
            snapshot: live_fixture().3,
        }
    }

    #[test]
    fn fee_policy_return_preserves_exact_header_policies_cap_and_snapshot_offsets() {
        let payload = fee_policy_payload();
        let data = encode_engine_return(&[2; 32], &[3; 32], &payload).unwrap();
        assert_eq!(data.len(), 364);
        assert_eq!(&data[..12], b"SOVENG4\0\x02\x0d\x20\x01");
        assert_eq!(&data[12..44], &[2; 32]);
        assert_eq!(&data[44..76], &[3; 32]);
        assert_eq!(&data[76..176], &payload.previous_policy.encode().unwrap());
        assert_eq!(&data[176..276], &payload.new_policy.encode().unwrap());
        assert_eq!(&data[276..278], &2_000_u16.to_le_bytes());
        assert_eq!(&data[278..], &borsh::to_vec(&payload.snapshot).unwrap());
        assert_eq!(&data[278..286], &100_u64.to_le_bytes());
        assert_eq!(&data[326..334], &110_u64.to_le_bytes());
        assert_eq!(decode::<SetInventoryFeePolicyV1>(&data), Ok(payload));
        assert_eq!(SetSwapFee::VERSION, 1);
        assert_eq!(SetInventoryFeePolicyV1::VERSION, 2);
    }

    #[test]
    fn fee_policy_return_rejects_bad_envelopes_policies_and_legacy_versions() {
        let payload = fee_policy_payload();
        let data = encode_engine_return(&[2; 32], &[3; 32], &payload).unwrap();
        for length in 0..data.len() {
            assert_eq!(
                decode::<SetInventoryFeePolicyV1>(&data[..length]),
                Err(ReturnError::LengthMismatch)
            );
        }
        let mut extra = data.clone();
        extra.push(0);
        assert_eq!(
            decode::<SetInventoryFeePolicyV1>(&extra),
            Err(ReturnError::LengthMismatch)
        );
        for version in 0..=u8::MAX {
            let mut changed = data.clone();
            changed[8] = version;
            assert_eq!(
                decode::<SetInventoryFeePolicyV1>(&changed).is_ok(),
                version == 2
            );
        }
        for (offset, value, error) in [
            (0, 0, ReturnError::MagicMismatch),
            (9, 3, ReturnError::OperationMismatch),
            (10, 0, ReturnError::LengthMismatch),
            (12, 0, ReturnError::IdentityMismatch),
            (44, 0, ReturnError::IdentityMismatch),
            (76, 2, ReturnError::InvalidEncoding),
            (177, 9, ReturnError::InvalidEncoding),
            (126, 1, ReturnError::InvalidEncoding),
            (226, 1, ReturnError::InvalidEncoding),
            (363, 255, ReturnError::InvalidEncoding),
        ] {
            let mut changed = data.clone();
            changed[offset] = value;
            assert_eq!(decode::<SetInventoryFeePolicyV1>(&changed), Err(error));
        }
        assert_eq!(
            decode_engine_return::<SetInventoryFeePolicyV1>(None, &[1; 32], &[2; 32], &[3; 32]),
            Err(ReturnError::Missing)
        );
        assert_eq!(
            decode_engine_return::<SetInventoryFeePolicyV1>(
                Some(RuntimeReturn {
                    program: &[9; 32],
                    data: &[]
                }),
                &[1; 32],
                &[2; 32],
                &[3; 32]
            ),
            Err(ReturnError::ProgramMismatch)
        );
        assert!(decode::<SetSwapFee>(&data).is_err());
        let mut disguised = data.clone();
        disguised.truncate(ENGINE_HEADER_LEN + usize::from(SetSwapFee::LEN));
        disguised[9] = SetSwapFee::OPERATION;
        disguised[10..12].copy_from_slice(&SetSwapFee::LEN.to_le_bytes());
        assert_eq!(
            decode::<SetSwapFee>(&disguised),
            Err(ReturnError::VersionMismatch)
        );
        let mut legacy = fixture::<SetSwapFee>();
        assert!(decode::<SetInventoryFeePolicyV1>(&legacy).is_err());
        legacy.resize(data.len(), 0);
        legacy[9] = SetInventoryFeePolicyV1::OPERATION;
        legacy[10..12].copy_from_slice(&SetInventoryFeePolicyV1::LEN.to_le_bytes());
        assert_eq!(
            decode::<SetInventoryFeePolicyV1>(&legacy),
            Err(ReturnError::VersionMismatch)
        );
        for change_previous in [false, true] {
            let mut malformed = payload.clone();
            if change_previous {
                malformed.previous_policy.buy_tier_count = 0;
            } else {
                malformed.new_policy.buy_tiers[7].fee_bps = 10;
            }
            assert_eq!(
                encode_engine_return(&[2; 32], &[3; 32], &malformed),
                Err(ReturnError::InvalidEncoding)
            );
        }
    }

    fn check_fixed_encoding<Payload: EnginePayload>(payload: &Payload) {
        let expected = encode_engine_return(&[2; 32], &[3; 32], payload).unwrap();
        let mut storage = alloc::vec![0xa5; expected.len() + 1];
        for length in 0..expected.len() {
            assert_eq!(
                encode_engine_return_into(&[2; 32], &[3; 32], payload, &mut storage[..length]),
                Err(ReturnError::LengthMismatch)
            );
            assert!(storage.iter().all(|byte| *byte == 0xa5));
        }
        assert_eq!(
            encode_engine_return_into(&[2; 32], &[3; 32], payload, &mut storage),
            Err(ReturnError::LengthMismatch)
        );
        assert!(storage.iter().all(|byte| *byte == 0xa5));
        encode_engine_return_into(&[2; 32], &[3; 32], payload, &mut storage[..expected.len()])
            .unwrap();
        assert_eq!(&storage[..expected.len()], expected.as_slice());
        assert_eq!(storage[expected.len()], 0xa5);
    }

    fn check_payload<Payload: EnginePayload>() {
        let data = fixture::<Payload>();
        let payload = decode::<Payload>(&data).unwrap();
        check_fixed_encoding(&payload);
        assert_eq!(
            encode_engine_return(&[2; 32], &[3; 32], &payload).unwrap(),
            data
        );
        assert_eq!(
            borsh::to_vec(payload.snapshot()).unwrap().len(),
            ENGINE_SNAPSHOT_LEN
        );
        for length in 0..data.len() {
            assert_eq!(
                decode::<Payload>(&data[..length]).err(),
                Some(ReturnError::LengthMismatch)
            );
        }
        let mut extra = data;
        extra.push(0);
        assert_eq!(
            decode::<Payload>(&extra).err(),
            Some(ReturnError::LengthMismatch)
        );

        let spec = include_str!("../../../PROTOCOL_SPEC.md");
        let section = spec
            .split_once("### 26.7 Engine and Verifier Return Data")
            .unwrap()
            .1
            .split_once("### 26.8")
            .unwrap()
            .0;
        let row = section
            .lines()
            .find(|line| {
                let columns: Vec<_> = line.split('|').map(str::trim).collect();
                columns.get(2) == Some(&Payload::NAME)
            })
            .unwrap();
        let columns: Vec<_> = row.split('|').map(str::trim).collect();
        assert_eq!(columns[1].parse::<u8>().unwrap(), Payload::OPERATION);
        assert_eq!(columns[4].parse::<u16>().unwrap(), Payload::LEN);
        let expected_fields: Vec<_> = columns[3]
            .trim_matches('`')
            .split(';')
            .map(|field| field.trim().split_once(' ').unwrap())
            .collect();
        let actual_fields: Vec<_> = Payload::FIELDS
            .iter()
            .map(|&(name, kind)| (name, if kind == "EngineState" { "u8" } else { kind }))
            .collect();
        assert_eq!(actual_fields, expected_fields);
    }

    #[test]
    fn all_engine_payloads_match_spec_fields_ids_lengths_and_exact_encoding() {
        check_payload::<InitializePool>();
        check_payload::<SetPoolState>();
        check_payload::<SetSwapFee>();
        check_payload::<Buy>();
        check_payload::<Sell>();
        check_payload::<ClaimCreatorFees>();
        check_payload::<DrainPool>();
        check_payload::<AllocateBinPage>();
        check_payload::<CloseBinArray>();
        check_payload::<ClosePoolAndVaults>();
        check_payload::<SweepTokenSurplus>();
        check_payload::<ClaimAirdroppedRewards>();
        assert_eq!(ENGINE_HEADER_LEN + usize::from(Buy::LEN), 285);
    }

    #[test]
    fn engine_return_authenticates_program_before_untrusted_bytes() {
        assert_eq!(
            decode_engine_return::<Buy>(None, &[1; 32], &[2; 32], &[3; 32]).err(),
            Some(ReturnError::Missing)
        );
        for data in [&[][..], &b"coordinator sentinel"[..], &fixture::<Buy>()[..]] {
            assert_eq!(
                decode_engine_return::<Buy>(
                    Some(RuntimeReturn {
                        program: &[9; 32],
                        data
                    }),
                    &[1; 32],
                    &[2; 32],
                    &[3; 32]
                )
                .err(),
                Some(ReturnError::ProgramMismatch)
            );
        }
    }

    #[test]
    fn buy_return_preserves_maximum_amounts_and_frozen_snapshot_offsets() {
        let mut data = fixture::<Buy>();
        data[76..84].copy_from_slice(&u64::MAX.to_le_bytes());
        data[148..156].copy_from_slice(&0x0102_0304_0506_0708_u64.to_le_bytes());
        data[156..158].copy_from_slice(&0x090a_u16.to_le_bytes());
        data[158..166].copy_from_slice(&u64::MAX.to_le_bytes());
        data[182..186].copy_from_slice(&0x0102_0304_u32.to_le_bytes());
        data[198] = 1;
        data[199..207].copy_from_slice(&0x1112_1314_1516_1718_u64.to_le_bytes());
        data[223..231].copy_from_slice(&u64::MAX.to_le_bytes());
        data[275..279].copy_from_slice(&48_u32.to_le_bytes());
        data[279..283].copy_from_slice(&49_u32.to_le_bytes());
        data[283] = 2;
        let decoded = decode::<Buy>(&data).unwrap();
        assert_eq!(decoded.requested_gor, u64::MAX);
        assert_eq!(decoded.fee_epoch, 0x0102_0304_0506_0708);
        assert_eq!(decoded.fee_bps, 0x090a);
        assert_eq!(decoded.maximum_fee, u64::MAX);
        assert_eq!(decoded.start_bin, 0x0102_0304);
        assert!(decoded.is_partial);
        assert_eq!(
            decoded.snapshot.principal_gor_reserve,
            0x1112_1314_1516_1718
        );
        assert_eq!(decoded.snapshot.cumulative_creator_fees_accrued, u64::MAX);
        assert_eq!(decoded.snapshot.active_page, 48);
        assert_eq!(decoded.snapshot.open_bin_array_count, 49);
        assert_eq!(decoded.snapshot.open_vault_count, 2);
        assert_eq!(
            encode_engine_return(&[2; 32], &[3; 32], &decoded).unwrap(),
            data
        );
    }

    #[test]
    fn engine_return_rejects_each_corrupted_header_field() {
        for (offset, value, error) in [
            (0, 0, ReturnError::MagicMismatch),
            (8, 2, ReturnError::VersionMismatch),
            (9, 0, ReturnError::OperationMismatch),
            (10, 0, ReturnError::LengthMismatch),
            (12, 0, ReturnError::IdentityMismatch),
            (44, 0, ReturnError::IdentityMismatch),
        ] {
            let mut data = fixture::<Buy>();
            data[offset] = value;
            assert_eq!(decode::<Buy>(&data).err(), Some(error));
        }
        let same_length_other_operation = fixture::<ClaimAirdroppedRewards>();
        assert_eq!(
            decode::<ClosePoolAndVaults>(&same_length_other_operation).err(),
            Some(ReturnError::OperationMismatch)
        );
    }

    #[test]
    fn engine_return_rejects_invalid_booleans_and_states() {
        let mut data = fixture::<Buy>();
        data[198] = 2;
        assert_eq!(
            decode::<Buy>(&data).err(),
            Some(ReturnError::InvalidEncoding)
        );
        data[198] = 0;
        *data.last_mut().unwrap() = 3;
        assert_eq!(
            decode::<Buy>(&data).err(),
            Some(ReturnError::InvalidEncoding)
        );
        let mut state = fixture::<SetPoolState>();
        for offset in [76, 77] {
            state[offset] = 3;
            assert_eq!(
                decode::<SetPoolState>(&state).err(),
                Some(ReturnError::InvalidEncoding)
            );
            state[offset] = 0;
        }
    }

    #[test]
    fn terminal_snapshot_rejects_assets_and_open_accounts_but_preserves_history() {
        let data = fixture::<ClosePoolAndVaults>();
        let start = data.len() - ENGINE_SNAPSHOT_LEN;
        for offset in [0, 8, 16, 40, 48, 56, 64, 80, 84] {
            let mut invalid = data.clone();
            invalid[start + offset] = 1;
            assert_eq!(
                decode::<ClosePoolAndVaults>(&invalid).err(),
                Some(ReturnError::InvalidTerminalState)
            );
            let payload =
                ClosePoolAndVaults::try_from_slice(&invalid[ENGINE_HEADER_LEN..]).unwrap();
            let mut output = alloc::vec![0xa5; invalid.len()];
            assert_eq!(
                encode_engine_return_into(&[2; 32], &[3; 32], &payload, &mut output),
                Err(ReturnError::InvalidTerminalState)
            );
            assert!(output.iter().all(|byte| *byte == 0xa5));
            assert_eq!(
                encode_engine_return_into(&[2; 32], &[3; 32], &payload, &mut []),
                Err(ReturnError::InvalidTerminalState)
            );
        }
        let mut history = data;
        history[start + 24..start + 40].fill(255);
        history[start + 72..start + 80].fill(255);
        let mut decoded = decode::<ClosePoolAndVaults>(&history).unwrap();
        check_fixed_encoding(&decoded);
        assert_eq!(
            encode_engine_return(&[2; 32], &[3; 32], &decoded).unwrap(),
            history
        );
        decoded.snapshot.pool_state = EngineState::Trading;
        assert_eq!(
            encode_engine_return(&[2; 32], &[3; 32], &decoded),
            Err(ReturnError::InvalidTerminalState)
        );
    }
}
