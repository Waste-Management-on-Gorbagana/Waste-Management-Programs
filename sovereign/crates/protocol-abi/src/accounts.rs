use crate::fee_policy::InventoryFeePolicyV1;
use crate::primitives::{FixedAscii200, FixedAscii32, OptionalPubkey};
use crate::{sealed, AbiError, AccountLayout, PubkeyBytes};
use borsh::{BorshDeserialize, BorshSerialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum Lifecycle {
    Open,
    Paused,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum TradingMode {
    Restricted,
    Public,
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct ProtocolState {
    pub account_version: u8,
    pub bump: u8,
    pub globally_paused: bool,
    pub allowed_token_programs: u8,
    pub allowed_extension_count: u8,
    pub authority: PubkeyBytes,
    pub pending_authority: PubkeyBytes,
    pub treasury: PubkeyBytes,
    pub authorized_trader: PubkeyBytes,
    pub authority_transfer_nonce: u64,
    pub authority_proposed_at: i64,
    pub authority_expires_at: i64,
    pub sovereign_counter: u64,
    pub creation_fee_lamports: u64,
    pub min_base_price: u64,
    pub max_base_price: u64,
    pub max_swap_fee_bps: u16,
    pub token_policy_version: u32,
    pub allowed_extension_ids: [u16; 32],
    pub protocol_event_sequence: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct VettedLauncher {
    pub account_version: u8,
    pub bump: u8,
    pub active: bool,
    pub launcher_program: PubkeyBytes,
    pub approval_slot: u64,
    pub approval_timestamp: i64,
    pub approval_metadata_hash: [u8; 32],
    pub rent_refund_recipient: PubkeyBytes,
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct LauncherVerifier {
    pub account_version: u8,
    pub bump: u8,
    pub active: bool,
    pub supported_loader: u8,
    pub launcher_program: PubkeyBytes,
    pub verifier_program: PubkeyBytes,
    pub program_data_address: PubkeyBytes,
    pub verifier_version: u32,
    pub registration_slot: u64,
    pub approval_metadata_hash: [u8; 32],
    pub rent_refund_recipient: PubkeyBytes,
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct ApprovedToken {
    pub account_version: u8,
    pub bump: u8,
    pub active: bool,
    pub token_decimals: u8,
    pub mint: PubkeyBytes,
    pub token_program: PubkeyBytes,
    pub vetted_launcher: PubkeyBytes,
    pub launcher_program: PubkeyBytes,
    pub launcher_verifier: PubkeyBytes,
    pub verifier_program: PubkeyBytes,
    pub canonical_origin_account: PubkeyBytes,
    pub rent_refund_recipient: PubkeyBytes,
    pub mint_authority: OptionalPubkey,
    pub freeze_authority: OptionalPubkey,
    pub transfer_fee_config_authority: OptionalPubkey,
    pub withdraw_withheld_authority: OptionalPubkey,
    pub verifier_version: u32,
    pub approval_generation: u64,
    pub proof_type: u16,
    pub proof_hash: [u8; 32],
    pub verification_slot: u64,
    pub approval_timestamp: i64,
    pub current_fee_epoch: u64,
    pub current_maximum_fee: u64,
    pub current_fee_bps: u16,
    pub next_fee_epoch: u64,
    pub next_maximum_fee: u64,
    pub next_fee_bps: u16,
    pub extension_snapshot_hash: [u8; 32],
    pub token_policy_version: u32,
}

macro_rules! sovereign_account {
    ($name:ident, $fee_field:ident: $fee_type:ty) => {
        sovereign_account!($name, $fee_field: $fee_type;
            approved_token: PubkeyBytes, vetted_launcher: PubkeyBytes, launcher_verifier: PubkeyBytes);
    };
    ($name:ident, $fee_field:ident: $fee_type:ty; $($evidence_field:ident: $evidence_type:ty),*) => {
        #[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
        pub struct $name {
            pub account_version: u8,
            pub bump: u8,
            pub lifecycle: Lifecycle,
            pub trading_mode: TradingMode,
            pub creator_control_renounced: bool,
            pub token_decimals: u8,
            pub display_name: FixedAscii32,
            pub image_uri: FixedAscii200,
            pub sovereign_id: u64,
            pub normalized_name_hash: [u8; 32],
            pub creator: PubkeyBytes,
            pub token_mint: PubkeyBytes,
            pub token_program: PubkeyBytes,
            $(pub $evidence_field: $evidence_type,)*
            pub engine_pool: PubkeyBytes,
            pub sovereign_name: PubkeyBytes,
            pub engine_token_vault: PubkeyBytes,
            pub engine_gor_vault: PubkeyBytes,
            pub rent_refund_recipient: PubkeyBytes,
            pub base_price: u64,
            pub initial_spendable_inventory: u64,
            pub $fee_field: $fee_type,
            pub created_at: i64,
            pub closed_at: i64,
            pub event_sequence: u64,
            pub cumulative_cleanup_rent: u64,
            pub creator_token_recipient: PubkeyBytes,
            pub gross_tokens_returned: u64,
            pub closure_token_transfer_fee: u64,
            pub net_tokens_returned: u64,
            pub vault_withheld_harvested_to_mint: u64,
            pub total_principal_gor_returned: u64,
            pub total_creator_fees_returned: u64,
            pub total_surplus_gor_returned: u64,
            pub pre_close_outstanding_settled_tokens: u64,
            pub final_creator_fees_accrued: u64,
            pub final_creator_fees_claimed: u64,
            pub highest_allocated_page_at_close: u32,
            pub remaining_bin_arrays: u32,
            pub remaining_vaults: u8,
            pub engine_pool_closed: bool,
        }
    };
}

sovereign_account!(Sovereign, creator_swap_fee_bps: u16);
sovereign_account!(SovereignV2, fee_policy: InventoryFeePolicyV1);
sovereign_account!(SovereignV3, fee_policy: InventoryFeePolicyV1;
    eligibility: crate::creation_eligibility::FixedCreationEligibilityV1);
// A shared financial projection, deliberately not an AccountLayout.
sovereign_account!(SovereignFinancialState, fee_policy: InventoryFeePolicyV1;);

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct SovereignName {
    pub account_version: u8,
    pub bump: u8,
    pub creator: PubkeyBytes,
    pub normalized_name_hash: [u8; 32],
    pub sovereign: PubkeyBytes,
    pub rent_refund_recipient: PubkeyBytes,
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct OwnershipAuthorityV1 {
    pub sovereign: PubkeyBytes,
    pub engine_pool: PubkeyBytes,
    pub original_creator: PubkeyBytes,
    pub current_owner: PubkeyBytes,
    pub permanently_locked: bool,
    pub ownership_revision: u64,
}

impl OwnershipAuthorityV1 {
    fn validate(&self) -> Result<(), AbiError> {
        if [
            self.sovereign,
            self.engine_pool,
            self.original_creator,
            self.current_owner,
        ]
        .contains(&[0; 32])
            || self.sovereign == self.engine_pool
            || [self.original_creator, self.current_owner]
                .iter()
                .any(|key| *key == self.sovereign || *key == self.engine_pool)
            || (!self.permanently_locked
                && (self.current_owner != self.original_creator || self.ownership_revision != 0))
            || (self.permanently_locked && self.ownership_revision == 0)
            || (self.current_owner != self.original_creator && self.ownership_revision < 2)
        {
            return Err(AbiError::InvalidEncoding);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct OwnershipOfferV1 {
    pub active: bool,
    pub price_lamports: u64,
    pub expires_at_slot: u64,
    pub designated_buyer: OptionalPubkey,
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct SovereignOwnershipV1 {
    pub account_version: u8,
    pub bump: u8,
    pub authority: OwnershipAuthorityV1,
    pub sale_nonce: u64,
    pub offer: OwnershipOfferV1,
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct EngineOwnershipV1 {
    pub account_version: u8,
    pub bump: u8,
    pub authority: OwnershipAuthorityV1,
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct OwnershipSaleFeeConfigV1 {
    pub account_version: u8,
    pub bump: u8,
    pub protocol: PubkeyBytes,
    pub recipient: PubkeyBytes,
    pub revision: u64,
}

impl sealed::Sealed for OwnershipSaleFeeConfigV1 {}
impl AccountLayout for OwnershipSaleFeeConfigV1 {
    const NAME: &'static str = "OwnershipSaleFeeConfigV1";
    const LEN: usize = 82;

    fn validate_encoding(&self) -> Result<(), AbiError> {
        if self.protocol == [0; 32] || self.recipient == [0; 32] || self.protocol == self.recipient
        {
            return Err(AbiError::InvalidEncoding);
        }
        Ok(())
    }
}

impl sealed::Sealed for SovereignOwnershipV1 {}
impl AccountLayout for SovereignOwnershipV1 {
    const NAME: &'static str = "SovereignOwnershipV1";
    const LEN: usize = 205;

    fn validate_encoding(&self) -> Result<(), AbiError> {
        self.authority.validate()?;
        let offer = &self.offer;
        if self.sale_nonce < self.authority.ownership_revision
            || (!offer.active
                && (offer.price_lamports != 0
                    || offer.expires_at_slot != 0
                    || offer.designated_buyer.present
                    || offer.designated_buyer.key != [0; 32]))
            || (offer.active
                && (!self.authority.permanently_locked
                    || self.sale_nonce == 0
                    || offer.price_lamports == 0
                    || offer.expires_at_slot == 0))
            || (offer.designated_buyer.present
                && [
                    [0; 32],
                    self.authority.current_owner,
                    self.authority.sovereign,
                    self.authority.engine_pool,
                ]
                .contains(&offer.designated_buyer.key))
        {
            return Err(AbiError::InvalidEncoding);
        }
        Ok(())
    }
}

impl sealed::Sealed for EngineOwnershipV1 {}
impl AccountLayout for EngineOwnershipV1 {
    const NAME: &'static str = "EngineOwnershipV1";
    const LEN: usize = 147;

    fn validate_encoding(&self) -> Result<(), AbiError> {
        self.authority.validate()
    }
}

macro_rules! account_layout {
    ($account:ident, $length:literal) => {
        impl sealed::Sealed for $account {}
        impl AccountLayout for $account {
            const NAME: &'static str = stringify!($account);
            const LEN: usize = $length;
        }
    };
}

account_layout!(VettedLauncher, 123);
account_layout!(LauncherVerifier, 184);
account_layout!(ApprovedToken, 534);
account_layout!(Sovereign, 812);
account_layout!(SovereignName, 138);

impl sealed::Sealed for ProtocolState {}
impl AccountLayout for ProtocolState {
    const NAME: &'static str = "ProtocolState";
    const LEN: usize = 275;

    fn validate_encoding(&self) -> Result<(), AbiError> {
        let count = usize::from(self.allowed_extension_count);
        if self.allowed_token_programs & !3 != 0
            || count > self.allowed_extension_ids.len()
            || !self.allowed_extension_ids[..count]
                .windows(2)
                .all(|pair| pair[0] < pair[1])
            || self.allowed_extension_ids[count..]
                .iter()
                .any(|value| *value != 0)
        {
            return Err(AbiError::InvalidEncoding);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum EngineState {
    Trading,
    Paused,
    Unwound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum VaultState {
    Active,
    Drained,
}

macro_rules! engine_pool_account {
    ($name:ident, $fee_field:ident: $fee_type:ty) => {
        #[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
        pub struct $name {
            pub account_version: u8,
            pub bump: u8,
            pub gor_vault_bump: u8,
            pub pool_state: EngineState,
            pub token_decimals: u8,
            pub open_vault_count: u8,
            pub sovereign: PubkeyBytes,
            pub coordinator_program: PubkeyBytes,
            pub creator: PubkeyBytes,
            pub token_mint: PubkeyBytes,
            pub token_program: PubkeyBytes,
            pub gor_vault: PubkeyBytes,
            pub token_vault: PubkeyBytes,
            pub rent_refund_recipient: PubkeyBytes,
            pub initial_spendable_inventory: u64,
            pub spendable_token_reserve: u64,
            pub virtual_gor_offset: u64,
            pub principal_gor_reserve: u64,
            pub outstanding_settled_tokens: u64,
            pub unclaimed_creator_fees: u64,
            pub cumulative_creator_fees_accrued: u64,
            pub cumulative_creator_fees_claimed: u64,
            pub base_price: u64,
            pub bin_zero_capacity: u64,
            pub cumulative_gross_buy_token_debits: u64,
            pub cumulative_net_sell_token_credits: u64,
            pub core_bins: u32,
            pub extension_bins: u32,
            pub total_bins: u32,
            pub active_bin: u32,
            pub highest_allocated_page: u32,
            pub open_bin_array_count: u32,
            pub $fee_field: $fee_type,
        }
    };
}

engine_pool_account!(EnginePool, creator_swap_fee_bps: u16);
engine_pool_account!(EnginePoolV2, fee_policy: InventoryFeePolicyV1);

macro_rules! inventory_fee_account_layout {
    ($account:ident, $length:literal) => {
        impl sealed::Sealed for $account {}
        impl AccountLayout for $account {
            const NAME: &'static str = stringify!($account);
            const LEN: usize = $length;
            const VERSION: u8 = 2;

            fn validate_encoding(&self) -> Result<(), AbiError> {
                self.fee_policy.validate_encoding()?;
                if self.initial_spendable_inventory != self.fee_policy.initial_inventory {
                    return Err(AbiError::InvalidEncoding);
                }
                Ok(())
            }
        }
    };
}

inventory_fee_account_layout!(SovereignV2, 910);
inventory_fee_account_layout!(EnginePoolV2, 490);

impl sealed::Sealed for SovereignV3 {}
impl AccountLayout for SovereignV3 {
    const NAME: &'static str = "SovereignV3";
    const LEN: usize = 1234;
    const VERSION: u8 = 3;

    fn validate_encoding(&self) -> Result<(), AbiError> {
        self.fee_policy.validate_encoding()?;
        let evidence = self.eligibility.snapshot();
        if self.initial_spendable_inventory != self.fee_policy.initial_inventory
            || evidence.mint != self.token_mint
            || evidence.token_program != self.token_program
        {
            return Err(AbiError::InvalidEncoding);
        }
        Ok(())
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Bin {
    pub original_capacity: u64,
    pub tokens_remaining: u64,
    pub gor_locked: u64,
}

#[repr(C)]
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct BinArray {
    pub sovereign: PubkeyBytes,
    pub engine_pool: PubkeyBytes,
    pub rent_refund_recipient: PubkeyBytes,
    pub page_index: u32,
    pub initialized_bins: u16,
    pub account_version: u8,
    pub bump: u8,
    pub bins: [Bin; 128],
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct GorVault {
    pub account_version: u8,
    pub bump: u8,
    pub vault_state: VaultState,
    pub sovereign: PubkeyBytes,
    pub engine_pool: PubkeyBytes,
    pub rent_refund_recipient: PubkeyBytes,
    pub accounted_principal_gor: u64,
    pub accounted_creator_fees: u64,
}

impl sealed::Sealed for EnginePool {}
impl AccountLayout for EnginePool {
    const NAME: &'static str = "EnginePool";
    const LEN: usize = 392;
}

impl sealed::Sealed for BinArray {}
impl AccountLayout for BinArray {
    const NAME: &'static str = "BinArray";
    const LEN: usize = 3_184;
    const VERSION_OFFSET: usize = 110;
}

impl sealed::Sealed for GorVault {}
impl AccountLayout for GorVault {
    const NAME: &'static str = "GorVault";
    const LEN: usize = 123;
}

#[cfg(test)]
mod fee_policy_account_tests {
    #[test]
    fn ownership_sale_fee_config_has_fixed_layout_and_strict_encoding() {
        let record = OwnershipSaleFeeConfigV1 {
            account_version: 1,
            bump: 9,
            protocol: [1; 32],
            recipient: [2; 32],
            revision: 123,
        };
        let bytes = encode_account(&record).unwrap();
        let mut expected = discriminator("account", "OwnershipSaleFeeConfigV1").to_vec();
        expected.extend_from_slice(&[1, 9]);
        expected.extend_from_slice(&[1; 32]);
        expected.extend_from_slice(&[2; 32]);
        expected.extend_from_slice(&123u64.to_le_bytes());
        assert_eq!(bytes.len(), 82);
        assert_eq!(bytes, expected);
        assert_eq!(
            decode::<OwnershipSaleFeeConfigV1>(&bytes),
            Ok(record.clone())
        );
        for length in 0..bytes.len() {
            assert!(decode::<OwnershipSaleFeeConfigV1>(&bytes[..length]).is_err());
        }
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(decode::<OwnershipSaleFeeConfigV1>(&trailing).is_err());
        for offset in [0, 8] {
            let mut changed = bytes.clone();
            changed[offset] ^= 1;
            assert!(decode::<OwnershipSaleFeeConfigV1>(&changed).is_err());
        }
        for (protocol, recipient) in [([0; 32], [2; 32]), ([1; 32], [0; 32]), ([1; 32], [1; 32])] {
            let invalid = OwnershipSaleFeeConfigV1 {
                protocol,
                recipient,
                ..record.clone()
            };
            assert!(encode_account(&invalid).is_err());
            let mut changed = bytes.clone();
            changed[10..42].copy_from_slice(&protocol);
            changed[42..74].copy_from_slice(&recipient);
            assert!(decode::<OwnershipSaleFeeConfigV1>(&changed).is_err());
        }
        assert!(decode::<SovereignOwnershipV1>(&bytes).is_err());
        assert!(decode::<ProtocolState>(&bytes).is_err());
        let maximum = OwnershipSaleFeeConfigV1 {
            revision: u64::MAX,
            ..record
        };
        assert_eq!(
            decode::<OwnershipSaleFeeConfigV1>(&encode_account(&maximum).unwrap()),
            Ok(maximum)
        );
    }

    fn ownership_fixture() -> SovereignOwnershipV1 {
        SovereignOwnershipV1 {
            account_version: 1,
            bump: 9,
            authority: OwnershipAuthorityV1 {
                sovereign: [1; 32],
                engine_pool: [2; 32],
                original_creator: [3; 32],
                current_owner: [3; 32],
                permanently_locked: false,
                ownership_revision: 0,
            },
            sale_nonce: 0,
            offer: OwnershipOfferV1 {
                active: false,
                price_lamports: 0,
                expires_at_slot: 0,
                designated_buyer: OptionalPubkey {
                    present: false,
                    key: [0; 32],
                },
            },
        }
    }

    #[test]
    fn ownership_accounts_have_exact_separate_versioned_layouts() {
        let coordinator = ownership_fixture();
        let engine = EngineOwnershipV1 {
            account_version: 1,
            bump: 10,
            authority: coordinator.authority.clone(),
        };
        let bytes = encode_account(&coordinator).unwrap();
        let mut expected = discriminator("account", "SovereignOwnershipV1").to_vec();
        expected.extend_from_slice(&[1, 9]);
        for key in [[1; 32], [2; 32], [3; 32], [3; 32]] {
            expected.extend_from_slice(&key);
        }
        expected.extend_from_slice(&[0; 67]);
        assert_eq!(bytes, expected);
        assert_eq!(bytes.len(), 205);
        assert_eq!(decode::<SovereignOwnershipV1>(&bytes), Ok(coordinator));
        let engine_bytes = encode_account(&engine).unwrap();
        assert_eq!(engine_bytes.len(), 147);
        assert_eq!(
            &engine_bytes[..8],
            &discriminator("account", "EngineOwnershipV1")
        );
        assert_eq!(&engine_bytes[10..], &bytes[10..147]);
        assert_eq!(decode::<EngineOwnershipV1>(&engine_bytes), Ok(engine));
        assert!(decode::<EngineOwnershipV1>(&bytes).is_err());
        assert!(decode::<SovereignOwnershipV1>(&engine_bytes).is_err());
        assert!(decode::<SovereignV2>(&bytes).is_err());
        assert!(decode::<EnginePoolV2>(&engine_bytes).is_err());
    }

    #[test]
    fn ownership_accounts_reject_truncations_and_noncanonical_states() {
        let coordinator = ownership_fixture();
        let engine = EngineOwnershipV1 {
            account_version: 1,
            bump: 10,
            authority: coordinator.authority.clone(),
        };
        let bytes = encode_account(&coordinator).unwrap();
        let engine_bytes = encode_account(&engine).unwrap();
        for length in 0..bytes.len() {
            assert!(decode::<SovereignOwnershipV1>(&bytes[..length]).is_err());
        }
        for length in 0..engine_bytes.len() {
            assert!(decode::<EngineOwnershipV1>(&engine_bytes[..length]).is_err());
        }
        for (offset, value) in [
            (0, bytes[0] ^ 1),
            (8, 2),
            (106, 4),
            (138, 1),
            (138, 2),
            (139, 1),
            (155, 1),
            (156, 1),
            (164, 1),
            (172, 1),
            (173, 1),
        ] {
            let mut changed = bytes.clone();
            changed[offset] = value;
            assert!(
                decode::<SovereignOwnershipV1>(&changed).is_err(),
                "{offset}"
            );
        }
        for offset in [10, 42, 74, 106] {
            let mut changed = bytes.clone();
            changed[offset..offset + 32].fill(0);
            assert!(decode::<SovereignOwnershipV1>(&changed).is_err());
        }
        let mut trailing = bytes;
        trailing.push(0);
        assert!(decode::<SovereignOwnershipV1>(&trailing).is_err());
        trailing = engine_bytes.clone();
        trailing.push(0);
        assert!(decode::<EngineOwnershipV1>(&trailing).is_err());
        for (offset, value) in [
            (0, engine_bytes[0] ^ 1),
            (8, 2),
            (106, 4),
            (138, 1),
            (139, 1),
        ] {
            let mut changed = engine_bytes.clone();
            changed[offset] = value;
            assert!(decode::<EngineOwnershipV1>(&changed).is_err());
        }
    }

    #[test]
    fn ownership_offer_encoding_requires_locked_state_and_canonical_terms() {
        let mut account = ownership_fixture();
        account.authority.permanently_locked = true;
        account.authority.ownership_revision = 2;
        account.authority.current_owner = [4; 32];
        account.sale_nonce = 3;
        account.offer = OwnershipOfferV1 {
            active: true,
            price_lamports: u64::MAX,
            expires_at_slot: u64::MAX,
            designated_buyer: OptionalPubkey {
                present: true,
                key: [3; 32],
            },
        };
        assert_eq!(
            decode::<SovereignOwnershipV1>(&encode_account(&account).unwrap()),
            Ok(account.clone())
        );
        for case in 0..11 {
            let mut changed = account.clone();
            match case {
                0 => changed.sale_nonce = 1,
                1 => changed.offer.active = false,
                2 => changed.offer.price_lamports = 0,
                3 => changed.offer.expires_at_slot = 0,
                4 => changed.offer.designated_buyer.key = [0; 32],
                5 => changed.offer.designated_buyer.key = changed.authority.current_owner,
                6 => changed.offer.designated_buyer.key = changed.authority.sovereign,
                7 => changed.offer.designated_buyer.key = changed.authority.engine_pool,
                8 => changed.authority.ownership_revision = 0,
                9 => changed.authority.ownership_revision = 1,
                _ => changed.authority.permanently_locked = false,
            }
            assert!(encode_account(&changed).is_err(), "{case}");
        }
        account.offer.designated_buyer = OptionalPubkey {
            present: false,
            key: [0; 32],
        };
        assert_eq!(
            decode::<SovereignOwnershipV1>(&encode_account(&account).unwrap()),
            Ok(account.clone())
        );
        account.offer = ownership_fixture().offer;
        account.sale_nonce = u64::MAX;
        assert_eq!(
            decode::<SovereignOwnershipV1>(&encode_account(&account).unwrap()),
            Ok(account)
        );
    }

    use super::*;
    use crate::fee_policy::{BuyFeeTierV1, INVENTORY_FEE_POLICY_VERSION, MAX_BUY_FEE_TIERS};
    use crate::{decode_account, discriminator, encode_account, AccountView, ACCOUNT_VERSION};
    use alloc::{vec, vec::Vec};

    fn policy() -> InventoryFeePolicyV1 {
        let mut buy_tiers = [BuyFeeTierV1::default(); MAX_BUY_FEE_TIERS];
        buy_tiers[0].fee_bps = 10;
        buy_tiers[1] = BuyFeeTierV1 {
            starts_at_outstanding: 500,
            fee_bps: 2_000,
        };
        InventoryFeePolicyV1 {
            format_version: INVENTORY_FEE_POLICY_VERSION,
            buy_tier_count: 2,
            sell_fee_bps: 20,
            revision: 7,
            initial_inventory: 1_000,
            buy_tiers,
        }
    }

    fn fixture<Account: AccountLayout>(inventory_offset: usize, policy_offset: usize) -> Vec<u8> {
        let policy = policy();
        let mut data = vec![0; Account::LEN];
        data[..8].copy_from_slice(&discriminator("account", Account::NAME));
        data[8] = Account::VERSION;
        data[inventory_offset..inventory_offset + 8]
            .copy_from_slice(&policy.initial_inventory.to_le_bytes());
        data[policy_offset..policy_offset + 100].copy_from_slice(&policy.encode().unwrap());
        data
    }

    fn decode<Account: AccountLayout>(data: &[u8]) -> Result<Account, AbiError> {
        decode_account(
            AccountView {
                address: &[1; 32],
                owner: &[2; 32],
                data,
            },
            &[1; 32],
            &[2; 32],
        )
    }

    #[test]
    fn fee_policy_accounts_have_exact_lengths_versions_and_policy_offsets() {
        assert_eq!(Sovereign::LEN, 812);
        assert_eq!(EnginePool::LEN, 392);
        assert_eq!(SovereignV2::LEN, 910);
        assert_eq!(EnginePoolV2::LEN, 490);
        assert_eq!(Sovereign::VERSION, ACCOUNT_VERSION);
        assert_eq!(EnginePool::VERSION, ACCOUNT_VERSION);
        assert_eq!(SovereignV2::VERSION, 2);
        assert_eq!(EnginePoolV2::VERSION, 2);
        let sovereign_data = fixture::<SovereignV2>(648, 656);
        let pool_data = fixture::<EnginePoolV2>(270, 390);
        let sovereign = decode::<SovereignV2>(&sovereign_data).unwrap();
        let pool = decode::<EnginePoolV2>(&pool_data).unwrap();
        assert_eq!(sovereign.fee_policy, policy());
        assert_eq!(pool.fee_policy, policy());
        assert_eq!(sovereign.initial_spendable_inventory, 1_000);
        assert_eq!(pool.initial_spendable_inventory, 1_000);
        assert_eq!(encode_account(&sovereign).unwrap(), sovereign_data);
        assert_eq!(encode_account(&pool).unwrap(), pool_data);
    }

    #[test]
    fn fee_policy_account_discriminators_match_independent_sha256_fixtures() {
        assert_eq!(
            discriminator("account", SovereignV2::NAME),
            [0xd3, 0x2e, 0xa6, 0xa5, 0xbd, 0x1e, 0xe6, 0xcc]
        );
        assert_eq!(
            discriminator("account", EnginePoolV2::NAME),
            [0x91, 0xfc, 0x3b, 0x26, 0xe2, 0x21, 0x77, 0xb3]
        );
    }

    fn frozen_comparison_bytes<Old: AccountLayout>(data: &[u8], policy_offset: usize) -> Vec<u8> {
        let mut comparison = data[..policy_offset].to_vec();
        comparison.extend_from_slice(&10_u16.to_le_bytes());
        comparison.extend_from_slice(&data[policy_offset + 100..]);
        comparison[..8].copy_from_slice(&discriminator("account", Old::NAME));
        comparison[Old::VERSION_OFFSET] = Old::VERSION;
        assert_eq!(comparison.len(), Old::LEN);
        comparison
    }

    #[test]
    fn fee_policy_accounts_preserve_nonfee_field_order_and_full_width_values() {
        let mut sovereign = decode::<SovereignV2>(&fixture::<SovereignV2>(648, 656)).unwrap();
        sovereign.sovereign_id = u64::MAX;
        sovereign.creator = [41; 32];
        sovereign.engine_pool = [42; 32];
        sovereign.initial_spendable_inventory = u64::MAX;
        sovereign.fee_policy.initial_inventory = u64::MAX;
        sovereign.fee_policy.revision = u64::MAX;
        sovereign.created_at = i64::MIN;
        sovereign.closed_at = i64::MAX;
        sovereign.event_sequence = u64::MAX;
        sovereign.gross_tokens_returned = u64::MAX;
        sovereign.pre_close_outstanding_settled_tokens = 701;
        sovereign.remaining_bin_arrays = 49;
        sovereign.remaining_vaults = 2;
        sovereign.engine_pool_closed = true;
        sovereign.creator_control_renounced = true;
        for lifecycle in [Lifecycle::Open, Lifecycle::Paused, Lifecycle::Closed] {
            sovereign.lifecycle = lifecycle;
            let data = encode_account(&sovereign).unwrap();
            assert_eq!(decode::<SovereignV2>(&data).unwrap(), sovereign);
            let old_data = frozen_comparison_bytes::<Sovereign>(&data, 656);
            let old = decode::<Sovereign>(&old_data).unwrap();
            assert_eq!(old.sovereign_id, u64::MAX);
            assert_eq!(old.creator, [41; 32]);
            assert_eq!(old.engine_pool, [42; 32]);
            assert_eq!(old.initial_spendable_inventory, u64::MAX);
            assert_eq!(old.created_at, i64::MIN);
            assert_eq!(old.closed_at, i64::MAX);
            assert_eq!(old.event_sequence, u64::MAX);
            assert_eq!(old.gross_tokens_returned, u64::MAX);
            assert_eq!(old.pre_close_outstanding_settled_tokens, 701);
            assert_eq!(old.remaining_bin_arrays, 49);
            assert_eq!(old.remaining_vaults, 2);
            assert!(old.engine_pool_closed);
            assert!(old.creator_control_renounced);
            assert_eq!(old.lifecycle, lifecycle);
            assert_eq!(old.creator_swap_fee_bps, 10);
            assert_eq!(encode_account(&old).unwrap(), old_data);
        }
        let mut pool = decode::<EnginePoolV2>(&fixture::<EnginePoolV2>(270, 390)).unwrap();
        pool.sovereign = [43; 32];
        pool.creator = [41; 32];
        pool.initial_spendable_inventory = u64::MAX;
        pool.fee_policy.initial_inventory = u64::MAX;
        pool.fee_policy.revision = u64::MAX;
        pool.spendable_token_reserve = u64::MAX - 701;
        pool.outstanding_settled_tokens = 701;
        pool.principal_gor_reserve = 800;
        pool.cumulative_creator_fees_claimed = 900;
        pool.active_bin = 127;
        pool.highest_allocated_page = 48;
        for state in [
            EngineState::Trading,
            EngineState::Paused,
            EngineState::Unwound,
        ] {
            pool.pool_state = state;
            let data = encode_account(&pool).unwrap();
            assert_eq!(decode::<EnginePoolV2>(&data).unwrap(), pool);
            let old_data = frozen_comparison_bytes::<EnginePool>(&data, 390);
            let old = decode::<EnginePool>(&old_data).unwrap();
            assert_eq!(old.sovereign, [43; 32]);
            assert_eq!(old.creator, [41; 32]);
            assert_eq!(old.initial_spendable_inventory, u64::MAX);
            assert_eq!(old.spendable_token_reserve, u64::MAX - 701);
            assert_eq!(old.outstanding_settled_tokens, 701);
            assert_eq!(old.principal_gor_reserve, 800);
            assert_eq!(old.cumulative_creator_fees_claimed, 900);
            assert_eq!(old.active_bin, 127);
            assert_eq!(old.highest_allocated_page, 48);
            assert_eq!(old.pool_state, state);
            assert_eq!(old.creator_swap_fee_bps, 10);
            assert_eq!(encode_account(&old).unwrap(), old_data);
        }
    }

    fn envelope_checks<Account: AccountLayout>(data: &[u8]) {
        for length in 0..data.len() {
            assert!(matches!(
                decode::<Account>(&data[..length]),
                Err(AbiError::LengthMismatch)
            ));
        }
        let mut extra = data.to_vec();
        extra.push(0);
        assert!(matches!(
            decode::<Account>(&extra),
            Err(AbiError::LengthMismatch)
        ));
        for version in 0..=u8::MAX {
            let mut changed = data.to_vec();
            changed[Account::VERSION_OFFSET] = version;
            if version == Account::VERSION {
                assert!(decode::<Account>(&changed).is_ok());
            } else {
                assert!(matches!(
                    decode::<Account>(&changed),
                    Err(AbiError::UnsupportedVersion)
                ));
            }
        }
        for offset in 0..8 {
            let mut changed = data.to_vec();
            changed[offset] ^= 1;
            assert!(matches!(
                decode::<Account>(&changed),
                Err(AbiError::DiscriminatorMismatch)
            ));
        }
        assert!(matches!(
            decode_account::<Account>(
                AccountView {
                    address: &[3; 32],
                    owner: &[2; 32],
                    data,
                },
                &[1; 32],
                &[2; 32]
            ),
            Err(AbiError::AddressMismatch)
        ));
        assert!(matches!(
            decode_account::<Account>(
                AccountView {
                    address: &[1; 32],
                    owner: &[3; 32],
                    data,
                },
                &[1; 32],
                &[2; 32]
            ),
            Err(AbiError::OwnerMismatch)
        ));
        let mut account = Account::try_from_slice(&data[8..]).unwrap();
        let mut raw = borsh::to_vec(&account).unwrap();
        raw[Account::VERSION_OFFSET - 8] = 1;
        account = Account::try_from_slice(&raw).unwrap();
        assert_eq!(encode_account(&account), Err(AbiError::UnsupportedVersion));
    }

    #[test]
    fn fee_policy_accounts_reject_invalid_envelopes() {
        envelope_checks::<SovereignV2>(&fixture::<SovereignV2>(648, 656));
        envelope_checks::<EnginePoolV2>(&fixture::<EnginePoolV2>(270, 390));
    }

    fn isolation_checks<Old: AccountLayout, New: AccountLayout>(new_data: &[u8]) {
        let mut old_data = vec![0; Old::LEN];
        old_data[..8].copy_from_slice(&discriminator("account", Old::NAME));
        old_data[Old::VERSION_OFFSET] = 1;
        assert!(decode::<Old>(&old_data).is_ok());
        assert!(matches!(
            decode::<Old>(new_data),
            Err(AbiError::LengthMismatch)
        ));
        assert!(matches!(
            decode::<New>(&old_data),
            Err(AbiError::LengthMismatch)
        ));
        old_data.resize(New::LEN, 0);
        assert!(matches!(
            decode::<New>(&old_data),
            Err(AbiError::DiscriminatorMismatch)
        ));
        old_data[..8].copy_from_slice(&new_data[..8]);
        assert!(matches!(
            decode::<New>(&old_data),
            Err(AbiError::UnsupportedVersion)
        ));
        let mut truncated = new_data[..Old::LEN].to_vec();
        assert!(matches!(
            decode::<Old>(&truncated),
            Err(AbiError::DiscriminatorMismatch)
        ));
        truncated[..8].copy_from_slice(&discriminator("account", Old::NAME));
        assert!(matches!(
            decode::<Old>(&truncated),
            Err(AbiError::UnsupportedVersion)
        ));
    }

    #[test]
    fn fee_policy_accounts_are_not_frozen_accounts_or_padding_migrations() {
        isolation_checks::<Sovereign, SovereignV2>(&fixture::<SovereignV2>(648, 656));
        isolation_checks::<EnginePool, EnginePoolV2>(&fixture::<EnginePoolV2>(270, 390));
    }

    #[test]
    fn fee_policy_accounts_bind_policy_inventory_on_encode_and_decode() {
        let sovereign_data = fixture::<SovereignV2>(648, 656);
        let pool_data = fixture::<EnginePoolV2>(270, 390);
        for inventory in [0, 999, 1_001, u64::MAX] {
            let mut sovereign = decode::<SovereignV2>(&sovereign_data).unwrap();
            let mut pool = decode::<EnginePoolV2>(&pool_data).unwrap();
            sovereign.initial_spendable_inventory = inventory;
            pool.initial_spendable_inventory = inventory;
            assert_eq!(encode_account(&sovereign), Err(AbiError::InvalidEncoding));
            assert_eq!(encode_account(&pool), Err(AbiError::InvalidEncoding));
            let mut bad_sovereign = sovereign_data.clone();
            bad_sovereign[648..656].copy_from_slice(&inventory.to_le_bytes());
            let mut bad_pool = pool_data.clone();
            bad_pool[270..278].copy_from_slice(&inventory.to_le_bytes());
            assert!(matches!(
                decode::<SovereignV2>(&bad_sovereign),
                Err(AbiError::InvalidEncoding)
            ));
            assert!(matches!(
                decode::<EnginePoolV2>(&bad_pool),
                Err(AbiError::InvalidEncoding)
            ));
        }
    }

    #[test]
    fn fee_policy_accounts_reject_malformed_embedded_policy_and_state_tags() {
        let sovereign_data = fixture::<SovereignV2>(648, 656);
        let pool_data = fixture::<EnginePoolV2>(270, 390);
        for (offset, byte) in [
            (0, 2),
            (1, 0),
            (1, 9),
            (2, 11),
            (20, 1),
            (28, 0),
            (40, 1),
            (99, 1),
        ] {
            let mut sovereign = sovereign_data.clone();
            let mut pool = pool_data.clone();
            sovereign[656 + offset] = byte;
            pool[390 + offset] = byte;
            assert!(matches!(
                decode::<SovereignV2>(&sovereign),
                Err(AbiError::InvalidEncoding)
            ));
            assert!(matches!(
                decode::<EnginePoolV2>(&pool),
                Err(AbiError::InvalidEncoding)
            ));
        }
        for (offset, byte) in [(10, 3), (11, 2), (12, 2), (909, 2)] {
            let mut sovereign = sovereign_data.clone();
            sovereign[offset] = byte;
            assert!(matches!(
                decode::<SovereignV2>(&sovereign),
                Err(AbiError::InvalidEncoding)
            ));
        }
        let mut pool = pool_data;
        pool[11] = 3;
        assert!(matches!(
            decode::<EnginePoolV2>(&pool),
            Err(AbiError::InvalidEncoding)
        ));
        let mut sovereign = decode::<SovereignV2>(&sovereign_data).unwrap();
        sovereign.fee_policy.buy_tiers[7].fee_bps = 10;
        assert_eq!(encode_account(&sovereign), Err(AbiError::InvalidEncoding));
    }
}
