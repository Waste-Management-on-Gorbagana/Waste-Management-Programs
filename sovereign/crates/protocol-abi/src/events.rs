use alloc::vec::Vec;
use borsh::{BorshDeserialize, BorshSerialize};

use crate::fee_policy::InventoryFeePolicyV1;
use crate::{accounts::TradingMode, discriminator, AbiError, PubkeyBytes};

pub const EVENT_CPI_PREFIX: [u8; 8] = 0x1d9acb512ea545e4_u64.to_le_bytes();

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct ProtocolEventHeader {
    pub event_version: u8,
    pub protocol_state: PubkeyBytes,
    pub sequence: u64,
    pub slot: u64,
    pub unix_timestamp: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct SovereignEventHeader {
    pub event_version: u8,
    pub sovereign_id: u64,
    pub sovereign: PubkeyBytes,
    pub engine_pool: PubkeyBytes,
    pub sequence: u64,
    pub slot: u64,
    pub unix_timestamp: i64,
}

macro_rules! canonical_event {
    ($name:ident, $header:ty, $length:literal; $($field:ident: $kind:ty),* $(,)?) => {
        canonical_event!($name, $header, $length, 1; $($field: $kind),*);
    };
    ($name:ident, $header:ty, $length:literal, $version:literal; $($field:ident: $kind:ty),* $(,)?) => {
        canonical_event!($name, $header, $length, $version, |_: &Self| Ok::<(), AbiError>(()); $($field: $kind),*);
    };
    ($name:ident, $header:ty, $length:literal, $version:literal, $validate:expr; $($field:ident: $kind:ty),* $(,)?) => {
        #[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
        pub struct $name {
            pub header: $header,
            $(pub $field: $kind,)*
        }

        impl $name {
            pub const VERSION: u8 = $version;
            pub const FIELDS: &'static [(&'static str, &'static str)] = &[
                $((stringify!($field), stringify!($kind)),)*
            ];
    pub const STRUCT_LEN: usize = $length;
    pub const RECORD_LEN: usize = Self::STRUCT_LEN + 8;

    pub fn encode_cpi(&self) -> Result<Vec<u8>, AbiError> {
        if self.header.event_version != Self::VERSION {
            return Err(AbiError::UnsupportedVersion);
        }
        ($validate)(self)?;
        let mut data = Vec::with_capacity(Self::RECORD_LEN + 8);
        data.extend_from_slice(&EVENT_CPI_PREFIX);
        data.extend_from_slice(&discriminator("event", stringify!($name)));
        self.serialize(&mut data)
            .map_err(|_| AbiError::InvalidEncoding)?;
        if data.len() != Self::RECORD_LEN + 8 {
            return Err(AbiError::LengthMismatch);
        }
        Ok(data)
    }

    pub fn decode_cpi(data: &[u8]) -> Result<Self, AbiError> {
        if data.len() != Self::RECORD_LEN + 8 {
            return Err(AbiError::LengthMismatch);
        }
        if data[..8] != EVENT_CPI_PREFIX {
            return Err(AbiError::DiscriminatorMismatch);
        }
        Self::decode(&data[8..])
    }

    pub fn encode(&self) -> Result<Vec<u8>, AbiError> {
        if self.header.event_version != Self::VERSION {
            return Err(AbiError::UnsupportedVersion);
        }
        ($validate)(self)?;
        let mut data = Vec::with_capacity(Self::RECORD_LEN);
        data.extend_from_slice(&discriminator("event", stringify!($name)));
        self.serialize(&mut data)
            .map_err(|_| AbiError::InvalidEncoding)?;
        if data.len() != Self::RECORD_LEN {
            return Err(AbiError::LengthMismatch);
        }
        Ok(data)
    }

    pub fn decode(data: &[u8]) -> Result<Self, AbiError> {
        if data.len() != Self::RECORD_LEN {
            return Err(AbiError::LengthMismatch);
        }
        if data[..8] != discriminator("event", stringify!($name)) {
            return Err(AbiError::DiscriminatorMismatch);
        }
        if data[8] != Self::VERSION {
            return Err(AbiError::UnsupportedVersion);
        }
        let decoded = Self::try_from_slice(&data[8..]).map_err(|_| AbiError::InvalidEncoding)?;
        ($validate)(&decoded)?;
        Ok(decoded)
    }
        }
    };
}

canonical_event! { AdminTokenDecisionChangedV1, ProtocolEventHeader, 370;
    actor: PubkeyBytes, decision: PubkeyBytes, previous_active: bool,
    record: crate::admin_approval::AdminTokenDecisionV1,
}

canonical_event! { OwnershipSaleFeeConfigInitializedV1, ProtocolEventHeader, 211, 2;
    configuration: PubkeyBytes, authority: PubkeyBytes, payer: PubkeyBytes,
    recipient: PubkeyBytes, revision: u64, funding_lamports: u64,
    configuration_lamports: u64, sale_fee_bps: u16,
}

canonical_event! { BusinessSovereignDrainedV1, SovereignEventHeader, 324, 2;
    business_authority: PubkeyBytes, token_mint: PubkeyBytes,
    token_program: PubkeyBytes, token_recipient: PubkeyBytes,
    previous_lifecycle: crate::accounts::Lifecycle,
    accounted_tokens: u64, token_surplus: u64, tokens_returned: u64,
    principal_returned: u64, creator_fees_returned: u64, gor_surplus: u64,
    gor_returned: u64, gor_rent_retained: u64, pre_close_outstanding_tokens: u64,
    final_creator_fees_accrued: u64, final_creator_fees_claimed: u64,
    highest_allocated_page: u32, remaining_bin_arrays: u32,
    remaining_vaults: u8, remaining_state_accounts: u8,
}

canonical_event! { BusinessSovereignPageClosedV1, SovereignEventHeader, 193, 2;
    bin_array: PubkeyBytes, page_index: u32, rent_refund_recipient: PubkeyBytes,
    recovered_lamports: u64, previous_open_count: u32, new_open_count: u32,
    highest_allocated_page: u32, cumulative_cleanup_rent: u64,
}

canonical_event! { BusinessSovereignFinalizedV1, SovereignEventHeader, 326, 2;
    business_authority: PubkeyBytes, token_mint: PubkeyBytes,
    token_program: PubkeyBytes, token_recipient: PubkeyBytes,
    pre_close_outstanding_tokens: u64, original_tokens_returned: u64,
    original_principal_returned: u64, original_creator_fees_returned: u64,
    original_gor_surplus: u64, final_creator_fees_accrued: u64,
    final_creator_fees_claimed: u64, late_tokens_returned: u64,
    late_gor_returned: u64, native_returned: u64, terminal_rent_recovered: u64,
    total_cleanup_rent: u64, highest_allocated_page: u32,
    remaining_state_accounts: u8,
}

canonical_event! { OwnershipSaleFeeRecipientUpdatedV1, ProtocolEventHeader, 203, 2;
    configuration: PubkeyBytes, authority: PubkeyBytes,
    previous_recipient: PubkeyBytes, recipient: PubkeyBytes,
    previous_revision: u64, revision: u64, sale_fee_bps: u16,
}

canonical_event! { ProtocolInitialized, ProtocolEventHeader, 250;
    authority: PubkeyBytes, treasury: PubkeyBytes, authorized_trader: PubkeyBytes,
    creation_fee_lamports: u64, min_base_price: u64, max_base_price: u64,
    max_swap_fee_bps: u16, globally_paused: bool, allowed_token_programs: u8,
    allowed_extension_count: u8, allowed_extension_ids: [u16; 32], token_policy_version: u32,
}

canonical_event! { VettedLauncherChanged, ProtocolEventHeader, 187;
    authority: PubkeyBytes, launcher_program: PubkeyBytes, previous_active: bool,
    new_active: bool, approval_metadata_hash: [u8; 32], rent_refund_recipient: PubkeyBytes,
}

canonical_event! { LauncherVerifierChanged, ProtocolEventHeader, 296;
    authority: PubkeyBytes, launcher_program: PubkeyBytes, launcher_verifier: PubkeyBytes,
    verifier_program: PubkeyBytes, verifier_version: u32, supported_loader: u8,
    program_data_address: PubkeyBytes, registration_slot: u64,
    previous_active: bool, new_active: bool, approval_metadata_hash: [u8; 32],
    rent_refund_recipient: PubkeyBytes,
}

canonical_event! { ApprovedTokenChanged, ProtocolEventHeader, 582;
    actor: PubkeyBytes, mint: PubkeyBytes, token_program: PubkeyBytes, token_decimals: u8,
    launcher_program: PubkeyBytes, launcher_verifier: PubkeyBytes, verifier_program: PubkeyBytes,
    verifier_version: u32, approval_generation: u64, proof_type: u16,
    canonical_origin_account: PubkeyBytes, proof_hash: [u8; 32], verification_slot: u64,
    previous_active: bool, new_active: bool, approval_timestamp: i64,
    mint_authority: crate::primitives::OptionalPubkey,
    freeze_authority: crate::primitives::OptionalPubkey,
    transfer_fee_config_authority: crate::primitives::OptionalPubkey,
    withdraw_withheld_authority: crate::primitives::OptionalPubkey,
    current_fee_epoch: u64, current_maximum_fee: u64, current_fee_bps: u16,
    next_fee_epoch: u64, next_maximum_fee: u64, next_fee_bps: u16,
    extension_snapshot_hash: [u8; 32], token_policy_version: u32,
    rent_refund_recipient: PubkeyBytes,
}

canonical_event! { BuyExecuted, SovereignEventHeader, 405;
    trader: PubkeyBytes, token_mint: PubkeyBytes, token_program: PubkeyBytes, trading_mode: TradingMode,
    requested_gor_input: u64, min_tokens_out: u64, max_swap_fee_bps: u16,
    gross_gor_transferred: u64, principal_gor_spent: u64, engine_fee: u64,
    gor_refunded: u64, net_gor_consumed: u64, gross_tokens_debited: u64,
    token_transfer_fee: u64, net_tokens_received: u64, fee_epoch: u64,
    fee_bps: u16, maximum_fee: u64, creator_swap_fee_bps: u16,
    protocol_max_swap_fee_bps: u16, effective_swap_fee_bps: u16,
    pre_fee_price: u64, effective_price: u64, start_bin: u32, end_bin: u32,
    start_page: u32, end_page: u32, principal_gor_reserve: u64,
    spendable_token_reserve: u64, unclaimed_creator_fees: u64,
    cumulative_creator_fees_accrued: u64, cumulative_creator_fees_claimed: u64,
    outstanding_settled_tokens: u64, actual_gor_vault_balance: u64,
    actual_spendable_token_vault_balance: u64, token_vault_withheld_amount: u64,
    is_partial: bool,
}

canonical_event! { SellExecuted, SovereignEventHeader, 397;
    trader: PubkeyBytes, token_mint: PubkeyBytes, token_program: PubkeyBytes, trading_mode: TradingMode,
    requested_gross_tokens: u64, min_gor_out: u64, max_swap_fee_bps: u16,
    gross_tokens_debited: u64, token_transfer_fee: u64, net_tokens_credited: u64, gross_tokens_untransferred: u64,
    fee_epoch: u64, fee_bps: u16, maximum_fee: u64,
    gross_gor_payout: u64, engine_fee: u64, net_gor_received: u64,
    creator_swap_fee_bps: u16, protocol_max_swap_fee_bps: u16, effective_swap_fee_bps: u16,
    pre_fee_price: u64, effective_price: u64,
    start_bin: u32, end_bin: u32, start_page: u32, end_page: u32,
    principal_gor_reserve: u64, spendable_token_reserve: u64, unclaimed_creator_fees: u64,
    cumulative_creator_fees_accrued: u64, cumulative_creator_fees_claimed: u64, outstanding_settled_tokens: u64,
    actual_gor_vault_balance: u64, actual_spendable_token_vault_balance: u64, token_vault_withheld_amount: u64,
    is_partial: bool,
}

canonical_event! { BinArrayAllocated, SovereignEventHeader, 229, 1,
    |event: &BinArrayAllocated| {
        let initialized_bins = event.last_bin_index
            .checked_sub(event.first_bin_index)
            .and_then(|count| count.checked_add(1));
        if event.page_index >= 49
            || event.first_bin_index != event.page_index * 128
            || event.last_bin_index >= 6_250
            || !matches!(initialized_bins, Some(1..=128))
            || event.previous_highest_allocated_page.checked_add(1) != Some(event.page_index)
            || event.new_highest_allocated_page != event.page_index
            || event.previous_open_bin_array_count != event.page_index
            || event.previous_open_bin_array_count.checked_add(1)
                != Some(event.new_open_bin_array_count)
        {
            return Err(AbiError::InvalidEncoding);
        }
        Ok(())
    };
    caller: PubkeyBytes, rent_payer: PubkeyBytes, bin_array: PubkeyBytes,
    page_index: u32, first_bin_index: u32, last_bin_index: u32, rent_funded: u64,
    previous_highest_allocated_page: u32, new_highest_allocated_page: u32,
    previous_open_bin_array_count: u32, new_open_bin_array_count: u32,
}

canonical_event! { InventoryFeePolicyUpdatedV1, SovereignEventHeader, 443, 2;
    creator: PubkeyBytes, token_mint: PubkeyBytes, token_program: PubkeyBytes,
    protocol_max_swap_fee_bps: u16,
    previous_policy: InventoryFeePolicyV1, new_policy: InventoryFeePolicyV1,
    current_owner: PubkeyBytes, ownership_revision: u64, sale_nonce: u64,
}

canonical_event! { OwnerFeesClaimedV1, SovereignEventHeader, 193, 2;
    current_owner: PubkeyBytes, ownership_revision: u64,
    amount_claimed: u64, unclaimed_before: u64, unclaimed_after: u64,
    cumulative_creator_fees_accrued: u64, cumulative_creator_fees_claimed: u64,
    principal_gor_reserve: u64, actual_gor_vault_balance: u64,
}

canonical_event! { OwnerSovereignClosedV1, SovereignEventHeader, 556, 2;
    original_creator: PubkeyBytes, current_owner: PubkeyBytes, ownership_revision: u64,
    token_mint: PubkeyBytes, token_program: PubkeyBytes, token_recipient: PubkeyBytes,
    gor_recipient: PubkeyBytes, withdraw_withheld_authority: crate::primitives::OptionalPubkey,
    previous_lifecycle: crate::accounts::Lifecycle,
    accounted_tokens: u64, token_surplus: u64, gor_returned: u64, gor_rent_retained: u64,
    final_creator_fees_accrued: u64, final_creator_fees_claimed: u64,
    highest_allocated_page: u32, remaining_bin_arrays: u32, remaining_state_accounts: u8,
    engine_drain: crate::return_data::DrainPool,
}

canonical_event! { OwnerSovereignPageClosedV1, SovereignEventHeader, 225, 2;
    caller: PubkeyBytes, bin_array: PubkeyBytes, page_index: u32,
    rent_refund_recipient: PubkeyBytes, recovered_lamports: u64,
    previous_open_count: u32, new_open_count: u32,
    highest_allocated_page: u32, cumulative_cleanup_rent: u64,
}

canonical_event! { OwnerSovereignFinalizedV1, SovereignEventHeader, 622, 2,
    |event: &OwnerSovereignFinalizedV1| {
        event.engine_final.snapshot.validate_terminal().map_err(|_| AbiError::InvalidEncoding)?;
        if event.remaining_state_accounts != 0
            || event.engine_final.late_gross_tokens_debited
                .checked_sub(event.engine_final.late_token_transfer_fee)
                != Some(event.engine_final.late_net_tokens_received)
        {
            return Err(AbiError::InvalidEncoding);
        }
        Ok(())
    };
    caller: PubkeyBytes, original_creator: PubkeyBytes, current_owner: PubkeyBytes,
    token_mint: PubkeyBytes, token_program: PubkeyBytes, token_recipient: PubkeyBytes,
    gor_recipient: PubkeyBytes, rent_refund_recipient: PubkeyBytes, ownership_revision: u64,
    pre_close_outstanding_tokens: u64, original_gross_tokens_returned: u64,
    original_token_transfer_fee: u64, original_net_tokens_returned: u64,
    original_withheld_harvested: u64, original_principal_returned: u64,
    original_creator_fees_returned: u64, original_gor_surplus: u64,
    final_creator_fees_accrued: u64, final_creator_fees_claimed: u64,
    terminal_rent_recovered: u64, total_cleanup_rent: u64,
    highest_allocated_page: u32, remaining_state_accounts: u8,
    engine_final: crate::return_data::ClosePoolAndVaults,
}

canonical_event! { BuyInventoryFeePolicyExecutedV1, SovereignEventHeader, 501, 2;
    trader: PubkeyBytes, token_mint: PubkeyBytes, token_program: PubkeyBytes, trading_mode: TradingMode,
    requested_gor_input: u64, min_tokens_out: u64, max_swap_fee_bps: u16,
    gross_gor_transferred: u64, principal_gor_spent: u64, engine_fee: u64,
    gor_refunded: u64, net_gor_consumed: u64, gross_tokens_debited: u64,
    token_transfer_fee: u64, net_tokens_received: u64, fee_epoch: u64,
    fee_bps: u16, maximum_fee: u64, policy: InventoryFeePolicyV1,
    protocol_max_swap_fee_bps: u16,
    pre_fee_price: u64, effective_price: u64, start_bin: u32, end_bin: u32,
    start_page: u32, end_page: u32, principal_gor_reserve: u64,
    spendable_token_reserve: u64, unclaimed_creator_fees: u64,
    cumulative_creator_fees_accrued: u64, cumulative_creator_fees_claimed: u64,
    outstanding_settled_tokens: u64, actual_gor_vault_balance: u64,
    actual_spendable_token_vault_balance: u64, token_vault_withheld_amount: u64,
    is_partial: bool,
}

canonical_event! { SellInventoryFeePolicyExecutedV1, SovereignEventHeader, 493, 2;
    trader: PubkeyBytes, token_mint: PubkeyBytes, token_program: PubkeyBytes, trading_mode: TradingMode,
    requested_gross_tokens: u64, min_gor_out: u64, max_swap_fee_bps: u16,
    gross_tokens_debited: u64, token_transfer_fee: u64, net_tokens_credited: u64, gross_tokens_untransferred: u64,
    fee_epoch: u64, fee_bps: u16, maximum_fee: u64,
    gross_gor_payout: u64, engine_fee: u64, net_gor_received: u64,
    policy: InventoryFeePolicyV1, protocol_max_swap_fee_bps: u16,
    pre_fee_price: u64, effective_price: u64,
    start_bin: u32, end_bin: u32, start_page: u32, end_page: u32,
    principal_gor_reserve: u64, spendable_token_reserve: u64, unclaimed_creator_fees: u64,
    cumulative_creator_fees_accrued: u64, cumulative_creator_fees_claimed: u64, outstanding_settled_tokens: u64,
    actual_gor_vault_balance: u64, actual_spendable_token_vault_balance: u64, token_vault_withheld_amount: u64,
    is_partial: bool,
}

macro_rules! sovereign_creation_event {
    ($name:ident, $length:literal, $version:literal; $($evidence_field:ident: $evidence_type:ty),+ $(,)?) => {
        sovereign_creation_event!($name, $length, $version, |_: &Self| Ok::<(), AbiError>(()); $($evidence_field: $evidence_type),+);
    };
    ($name:ident, $length:literal, $version:literal, $validate:expr; $($evidence_field:ident: $evidence_type:ty),+ $(,)?) => {
canonical_event! { $name, SovereignEventHeader, $length, $version, $validate;
    creator: PubkeyBytes, rent_refund_recipient: PubkeyBytes,
    display_name: crate::primitives::FixedAscii32, normalized_name_hash: [u8; 32],
    image_uri: crate::primitives::FixedAscii200,
    token_mint: PubkeyBytes, token_program: PubkeyBytes, token_decimals: u8,
    $($evidence_field: $evidence_type,)+
    requested_inventory: u64, source_debit: u64, creation_transfer_fee: u64,
    actual_inventory_received: u64, base_price: u64, virtual_gor_offset: u64,
    principal_gor_reserve: u64, spendable_token_reserve: u64, outstanding_settled_tokens: u64,
    core_bins: u32, extension_bins: u32, total_bins: u32, bin_zero_capacity: u64, p_end_bps: u16,
    active_bin: u32, highest_allocated_page: u32, open_bin_array_count: u32,
    policy: InventoryFeePolicyV1, protocol_max_swap_fee_bps: u16,
    effective_buy_fee_bps: u16, effective_sell_fee_bps: u16,
    lifecycle: crate::accounts::Lifecycle, trading_mode: TradingMode, creator_control_renounced: bool,
    token_vault: PubkeyBytes, gor_vault: PubkeyBytes, sovereign_name: PubkeyBytes,
    creation_fee_paid: u64, min_initial_inventory_received: u64,
    fee_epoch: u64, fee_bps: u16, maximum_fee: u64,
    actual_gor_vault_balance: u64, actual_spendable_token_vault_balance: u64,
    token_vault_withheld_amount: u64,
}
    };
}

sovereign_creation_event! { SovereignInventoryFeePolicyCreatedV1, 1143, 2;
    vetted_launcher: PubkeyBytes, launcher_program: PubkeyBytes, approved_token: PubkeyBytes,
    launcher_verifier: PubkeyBytes, verifier_program: PubkeyBytes, verifier_version: u32,
    approval_generation: u64, proof_type: u16, canonical_origin_account: PubkeyBytes,
    proof_hash: [u8; 32], verification_slot: u64,
    extension_snapshot_hash: [u8; 32], token_policy_version: u32,
}

sovereign_creation_event! { SovereignEligibilityCreatedV1, 1281, 1, Self::validate_eligibility_binding;
    eligibility: crate::creation_eligibility::FixedCreationEligibilityV1,
}

impl SovereignEligibilityCreatedV1 {
    pub fn validate_eligibility_binding(&self) -> Result<(), AbiError> {
        let snapshot = self.eligibility.snapshot();
        if snapshot.mint != self.token_mint
            || snapshot.token_program != self.token_program
            || self.policy.initial_inventory != self.actual_inventory_received
        {
            return Err(AbiError::InvalidEncoding);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_page_close_event_round_trips_and_rejects_bad_frames() {
        let mut event = OwnerSovereignPageClosedV1 {
            header: SovereignEventHeader {
                event_version: OwnerSovereignPageClosedV1::VERSION,
                sovereign_id: 7,
                sovereign: [1; 32],
                engine_pool: [2; 32],
                sequence: 3,
                slot: 4,
                unix_timestamp: -5,
            },
            caller: [6; 32],
            bin_array: [7; 32],
            page_index: 8,
            rent_refund_recipient: [9; 32],
            recovered_lamports: 10,
            previous_open_count: 11,
            new_open_count: 10,
            highest_allocated_page: 12,
            cumulative_cleanup_rent: 13,
        };
        let bytes = event.encode_cpi().unwrap();
        assert_eq!(
            OwnerSovereignPageClosedV1::decode_cpi(&bytes).unwrap(),
            event
        );
        assert!(BusinessSovereignPageClosedV1::decode_cpi(&bytes).is_err());
        assert!(OwnerSovereignPageClosedV1::decode_cpi(&bytes[..bytes.len() - 1]).is_err());
        let mut bad = bytes.clone();
        bad[0] ^= 1;
        assert!(OwnerSovereignPageClosedV1::decode_cpi(&bad).is_err());
        bad = bytes;
        bad[16] = 0;
        assert!(OwnerSovereignPageClosedV1::decode_cpi(&bad).is_err());
        event.header.event_version = 0;
        assert!(event.encode_cpi().is_err());
    }

    fn ownership_sale_fee_events() -> (
        OwnershipSaleFeeConfigInitializedV1,
        OwnershipSaleFeeRecipientUpdatedV1,
    ) {
        let header = ProtocolEventHeader {
            event_version: 2,
            protocol_state: [1; 32],
            sequence: u64::MAX,
            slot: 42,
            unix_timestamp: -7,
        };
        (
            OwnershipSaleFeeConfigInitializedV1 {
                header: header.clone(),
                configuration: [2; 32],
                authority: [3; 32],
                payer: [4; 32],
                recipient: [5; 32],
                revision: 0,
                funding_lamports: 17,
                configuration_lamports: 20_000,
                sale_fee_bps: 100,
            },
            OwnershipSaleFeeRecipientUpdatedV1 {
                header,
                configuration: [2; 32],
                authority: [3; 32],
                previous_recipient: [4; 32],
                recipient: [5; 32],
                previous_revision: 0,
                revision: 1,
                sale_fee_bps: 100,
            },
        )
    }

    #[test]
    fn ownership_sale_fee_events_have_exact_protocol_frames() {
        let (initialized, updated) = ownership_sale_fee_events();
        let mut header_bytes = alloc::vec![2];
        header_bytes.extend_from_slice(&[1; 32]);
        header_bytes.extend_from_slice(&u64::MAX.to_le_bytes());
        header_bytes.extend_from_slice(&42u64.to_le_bytes());
        header_bytes.extend_from_slice(&(-7i64).to_le_bytes());
        for (name, data, cpi, tail, struct_length) in [
            (
                "OwnershipSaleFeeConfigInitializedV1",
                initialized.encode().unwrap(),
                initialized.encode_cpi().unwrap(),
                alloc::vec![0u64, 17, 20_000],
                211,
            ),
            (
                "OwnershipSaleFeeRecipientUpdatedV1",
                updated.encode().unwrap(),
                updated.encode_cpi().unwrap(),
                alloc::vec![0u64, 1],
                203,
            ),
        ] {
            let mut expected = discriminator("event", name).to_vec();
            expected.extend_from_slice(&header_bytes);
            for key in [2, 3, 4, 5] {
                expected.extend_from_slice(&[key; 32]);
            }
            for value in tail {
                expected.extend_from_slice(&value.to_le_bytes());
            }
            expected.extend_from_slice(&100u16.to_le_bytes());
            assert_eq!(data, expected);
            assert_eq!(data.len(), struct_length + 8);
            assert_eq!(cpi.len(), struct_length + 16);
            assert_eq!(&cpi[..8], &EVENT_CPI_PREFIX);
            assert_eq!(&cpi[8..], data.as_slice());
            assert!(ProtocolInitialized::decode(&data).is_err());
            assert!(SovereignInventoryFeePolicyCreatedV1::decode(&data).is_err());
        }
        assert_eq!(
            OwnershipSaleFeeConfigInitializedV1::decode(&initialized.encode().unwrap()),
            Ok(initialized.clone())
        );
        assert_eq!(
            OwnershipSaleFeeConfigInitializedV1::decode_cpi(&initialized.encode_cpi().unwrap()),
            Ok(initialized.clone())
        );
        assert_eq!(
            OwnershipSaleFeeRecipientUpdatedV1::decode(&updated.encode().unwrap()),
            Ok(updated.clone())
        );
        assert_eq!(
            OwnershipSaleFeeRecipientUpdatedV1::decode_cpi(&updated.encode_cpi().unwrap()),
            Ok(updated.clone())
        );
        assert!(OwnershipSaleFeeConfigInitializedV1::decode(&updated.encode().unwrap()).is_err());
        assert!(
            OwnershipSaleFeeRecipientUpdatedV1::decode(&initialized.encode().unwrap()).is_err()
        );
    }

    #[test]
    fn ownership_sale_fee_events_reject_bad_framing_and_versions() {
        let (mut initialized, mut updated) = ownership_sale_fee_events();
        for initialization in [true, false] {
            let data = if initialization {
                initialized.encode().unwrap()
            } else {
                updated.encode().unwrap()
            };
            let cpi = if initialization {
                initialized.encode_cpi().unwrap()
            } else {
                updated.encode_cpi().unwrap()
            };
            let valid_record = |bytes: &[u8]| {
                if initialization {
                    OwnershipSaleFeeConfigInitializedV1::decode(bytes).is_ok()
                } else {
                    OwnershipSaleFeeRecipientUpdatedV1::decode(bytes).is_ok()
                }
            };
            let valid_cpi = |bytes: &[u8]| {
                if initialization {
                    OwnershipSaleFeeConfigInitializedV1::decode_cpi(bytes).is_ok()
                } else {
                    OwnershipSaleFeeRecipientUpdatedV1::decode_cpi(bytes).is_ok()
                }
            };
            for length in 0..data.len() {
                assert!(!valid_record(&data[..length]));
            }
            for length in 0..cpi.len() {
                assert!(!valid_cpi(&cpi[..length]));
            }
            for offset in 0..9 {
                let mut changed = data.clone();
                changed[offset] ^= 1;
                assert!(!valid_record(&changed));
            }
            for offset in 0..17 {
                let mut changed = cpi.clone();
                changed[offset] ^= 1;
                assert!(!valid_cpi(&changed));
            }
            let mut trailing = data.clone();
            trailing.push(0);
            assert!(!valid_record(&trailing));
            let mut trailing = cpi.clone();
            trailing.push(0);
            assert!(!valid_cpi(&trailing));
            assert!(!valid_record(&cpi));
            assert!(!valid_cpi(&data));
        }
        initialized.header.event_version = 1;
        updated.header.event_version = 1;
        assert_eq!(initialized.encode(), Err(AbiError::UnsupportedVersion));
        assert_eq!(updated.encode(), Err(AbiError::UnsupportedVersion));
    }

    fn creation_event() -> SovereignInventoryFeePolicyCreatedV1 {
        let mut bytes = alloc::vec![0; 1143];
        bytes[0] = 2;
        bytes[880..980].copy_from_slice(&crate::fee_policy::tests::fixture().encode().unwrap());
        let mut event = SovereignInventoryFeePolicyCreatedV1::try_from_slice(&bytes).unwrap();
        event.header = fee_policy_event().header;
        event.header.sequence = 0;
        event.creator = [17; 32];
        event.requested_inventory = u64::MAX;
        event.creation_fee_paid = 123;
        event.token_vault_withheld_amount = u64::MAX;
        event
    }

    #[test]
    fn fee_policy_creation_event_has_exact_versioned_layout_and_roundtrips() {
        let event = creation_event();
        let data = event.encode().unwrap();
        assert_eq!(SovereignInventoryFeePolicyCreatedV1::STRUCT_LEN, 1143);
        assert_eq!(data.len(), 1151);
        assert_eq!(
            &data[..8],
            &discriminator("event", "SovereignInventoryFeePolicyCreatedV1")
        );
        assert_eq!(data[8], 2);
        assert_eq!(&data[105..137], &[17; 32]);
        assert_eq!(&data[782..790], &u64::MAX.to_le_bytes());
        assert_eq!(&data[888..988], &event.policy.encode().unwrap());
        assert_eq!(&data[1093..1101], &123_u64.to_le_bytes());
        assert_eq!(&data[1143..1151], &u64::MAX.to_le_bytes());
        assert_eq!(
            SovereignInventoryFeePolicyCreatedV1::decode(&data),
            Ok(event.clone())
        );
        let cpi = event.encode_cpi().unwrap();
        assert_eq!(cpi.len(), 1159);
        assert_eq!(cpi.capacity(), 1159);
        assert_eq!(&cpi[..8], &EVENT_CPI_PREFIX);
        assert_eq!(&cpi[8..], data.as_slice());
        assert_eq!(
            SovereignInventoryFeePolicyCreatedV1::decode_cpi(&cpi),
            Ok(event)
        );
    }

    #[test]
    fn fee_policy_creation_event_rejects_malformed_frames_and_other_dialects() {
        let event = creation_event();
        let data = event.encode().unwrap();
        let cpi = event.encode_cpi().unwrap();
        for length in 0..data.len() {
            assert!(SovereignInventoryFeePolicyCreatedV1::decode(&data[..length]).is_err());
        }
        for length in 0..cpi.len() {
            assert!(SovereignInventoryFeePolicyCreatedV1::decode_cpi(&cpi[..length]).is_err());
        }
        for (offset, value) in [
            (0, data[0] ^ 1),
            (8, 1),
            (888, 0),
            (994, 3),
            (995, 2),
            (996, 2),
        ] {
            let mut changed = data.clone();
            changed[offset] = value;
            assert!(
                SovereignInventoryFeePolicyCreatedV1::decode(&changed).is_err(),
                "{offset}"
            );
        }
        let mut changed = data.clone();
        changed[..8].copy_from_slice(&discriminator("event", "SovereignCreated"));
        assert!(SovereignInventoryFeePolicyCreatedV1::decode(&changed).is_err());
        changed = data.clone();
        changed.push(0);
        assert!(SovereignInventoryFeePolicyCreatedV1::decode(&changed).is_err());
        changed = cpi.clone();
        changed[0] ^= 1;
        assert!(SovereignInventoryFeePolicyCreatedV1::decode_cpi(&changed).is_err());
        changed = cpi;
        changed.push(0);
        assert!(SovereignInventoryFeePolicyCreatedV1::decode_cpi(&changed).is_err());
        assert!(BuyInventoryFeePolicyExecutedV1::decode(&data).is_err());
        assert!(SellInventoryFeePolicyExecutedV1::decode(&data).is_err());
        assert!(InventoryFeePolicyUpdatedV1::decode(&data).is_err());
        assert!(SovereignInventoryFeePolicyCreatedV1::decode(
            &fee_policy_event().encode().unwrap()
        )
        .is_err());
        let mut wrong_version = event;
        wrong_version.header.event_version = 1;
        assert_eq!(wrong_version.encode(), Err(AbiError::UnsupportedVersion));
        assert_eq!(
            wrong_version.encode_cpi(),
            Err(AbiError::UnsupportedVersion)
        );
    }

    fn fee_policy_sell_event() -> SellInventoryFeePolicyExecutedV1 {
        let mut bytes = alloc::vec![0; 493];
        bytes[0] = 2;
        bytes[286..386].copy_from_slice(&crate::fee_policy::tests::fixture().encode().unwrap());
        let mut event = SellInventoryFeePolicyExecutedV1::try_from_slice(&bytes).unwrap();
        event.header = fee_policy_event().header;
        event.trader = [51; 32];
        event.token_mint = [68; 32];
        event.token_program = [85; 32];
        event.requested_gross_tokens = u64::MAX;
        event.min_gor_out = 123;
        event.max_swap_fee_bps = 2_000;
        event.protocol_max_swap_fee_bps = 1_500;
        event.is_partial = true;
        event
    }

    #[test]
    fn fee_policy_sell_event_has_exact_policy_layout_and_round_trips() {
        let event = fee_policy_sell_event();
        let data = event.encode().unwrap();
        assert_eq!(SellInventoryFeePolicyExecutedV1::STRUCT_LEN, 493);
        assert_eq!(data.len(), 501);
        assert_eq!(
            &data[..8],
            &discriminator("event", "SellInventoryFeePolicyExecutedV1")
        );
        assert_eq!(data[8], 2);
        assert_eq!(&data[105..137], &[51; 32]);
        assert_eq!(&data[137..169], &[68; 32]);
        assert_eq!(&data[169..201], &[85; 32]);
        assert_eq!(&data[202..210], &u64::MAX.to_le_bytes());
        assert_eq!(&data[210..218], &123_u64.to_le_bytes());
        assert_eq!(&data[218..220], &2_000_u16.to_le_bytes());
        assert_eq!(&data[294..394], &event.policy.encode().unwrap());
        assert_eq!(&data[394..396], &1_500_u16.to_le_bytes());
        assert_eq!(data[500], 1);
        assert_eq!(
            SellInventoryFeePolicyExecutedV1::decode(&data),
            Ok(event.clone())
        );
        let cpi = event.encode_cpi().unwrap();
        assert_eq!(cpi.len(), 509);
        assert_eq!(&cpi[..8], &EVENT_CPI_PREFIX);
        assert_eq!(&cpi[8..], &data);
        assert_eq!(
            SellInventoryFeePolicyExecutedV1::decode_cpi(&cpi),
            Ok(event)
        );
        assert_eq!(SellExecuted::STRUCT_LEN, 397);
        assert_eq!(SellExecuted::VERSION, 1);
    }

    #[test]
    fn fee_policy_sell_event_rejects_malformed_and_other_event_dialects() {
        let event = fee_policy_sell_event();
        let data = event.encode().unwrap();
        let cpi = event.encode_cpi().unwrap();
        for length in 0..data.len() {
            assert_eq!(
                SellInventoryFeePolicyExecutedV1::decode(&data[..length]),
                Err(AbiError::LengthMismatch)
            );
        }
        for length in 0..cpi.len() {
            assert_eq!(
                SellInventoryFeePolicyExecutedV1::decode_cpi(&cpi[..length]),
                Err(AbiError::LengthMismatch)
            );
        }
        for (offset, value) in [
            (0, data[0] ^ 1),
            (8, 1),
            (201, 255),
            (294, 255),
            (295, 0),
            (500, 2),
        ] {
            let mut changed = data.clone();
            changed[offset] = value;
            assert!(SellInventoryFeePolicyExecutedV1::decode(&changed).is_err());
        }
        let mut trailing = data.clone();
        trailing.push(0);
        assert_eq!(
            SellInventoryFeePolicyExecutedV1::decode(&trailing),
            Err(AbiError::LengthMismatch)
        );
        let mut bad_cpi = cpi.clone();
        bad_cpi[0] ^= 1;
        assert_eq!(
            SellInventoryFeePolicyExecutedV1::decode_cpi(&bad_cpi),
            Err(AbiError::DiscriminatorMismatch)
        );
        let mut trailing_cpi = cpi;
        trailing_cpi.push(0);
        assert_eq!(
            SellInventoryFeePolicyExecutedV1::decode_cpi(&trailing_cpi),
            Err(AbiError::LengthMismatch)
        );
        let mut old_version = event;
        old_version.header.event_version = 1;
        assert_eq!(old_version.encode(), Err(AbiError::UnsupportedVersion));
        let mut legacy = SellExecuted::try_from_slice(&[0; SellExecuted::STRUCT_LEN]).unwrap();
        legacy.header.event_version = 1;
        for other in [
            legacy.encode().unwrap(),
            fee_policy_buy_event().encode().unwrap(),
            fee_policy_event().encode().unwrap(),
        ] {
            assert!(SellInventoryFeePolicyExecutedV1::decode(&other).is_err());
        }
        assert!(SellExecuted::decode(&data).is_err());
        assert!(BuyInventoryFeePolicyExecutedV1::decode(&data).is_err());
        assert!(InventoryFeePolicyUpdatedV1::decode(&data).is_err());
    }

    fn fee_policy_buy_event() -> BuyInventoryFeePolicyExecutedV1 {
        let mut bytes = alloc::vec![0; 501];
        bytes[0] = 2;
        bytes[294..394].copy_from_slice(&crate::fee_policy::tests::fixture().encode().unwrap());
        let mut event = BuyInventoryFeePolicyExecutedV1::try_from_slice(&bytes).unwrap();
        event.header = fee_policy_event().header;
        event.trader = [51; 32];
        event.token_mint = [68; 32];
        event.token_program = [85; 32];
        event.requested_gor_input = u64::MAX;
        event.min_tokens_out = 123;
        event.max_swap_fee_bps = 2_000;
        event.protocol_max_swap_fee_bps = 1_500;
        event.is_partial = true;
        event
    }

    #[test]
    fn fee_policy_buy_event_has_exact_policy_layout_and_round_trips() {
        let event = fee_policy_buy_event();
        let data = event.encode().unwrap();
        assert_eq!(BuyInventoryFeePolicyExecutedV1::STRUCT_LEN, 501);
        assert_eq!(data.len(), 509);
        assert_eq!(
            &data[..8],
            &discriminator("event", "BuyInventoryFeePolicyExecutedV1")
        );
        assert_eq!(data[8], 2);
        assert_eq!(&data[105..137], &[51; 32]);
        assert_eq!(&data[137..169], &[68; 32]);
        assert_eq!(&data[169..201], &[85; 32]);
        assert_eq!(&data[202..210], &u64::MAX.to_le_bytes());
        assert_eq!(&data[210..218], &123_u64.to_le_bytes());
        assert_eq!(&data[218..220], &2_000_u16.to_le_bytes());
        assert_eq!(&data[302..402], &event.policy.encode().unwrap());
        assert_eq!(&data[402..404], &1_500_u16.to_le_bytes());
        assert_eq!(data[508], 1);
        assert_eq!(
            BuyInventoryFeePolicyExecutedV1::decode(&data),
            Ok(event.clone())
        );
        let cpi = event.encode_cpi().unwrap();
        assert_eq!(cpi.len(), 517);
        assert_eq!(&cpi[..8], &EVENT_CPI_PREFIX);
        assert_eq!(&cpi[8..], &data);
        assert_eq!(BuyInventoryFeePolicyExecutedV1::decode_cpi(&cpi), Ok(event));
        assert_eq!(BuyExecuted::STRUCT_LEN, 405);
        assert_eq!(BuyExecuted::VERSION, 1);
    }

    #[test]
    fn fee_policy_buy_event_rejects_malformed_and_other_event_dialects() {
        let event = fee_policy_buy_event();
        let data = event.encode().unwrap();
        let cpi = event.encode_cpi().unwrap();
        for length in 0..data.len() {
            assert_eq!(
                BuyInventoryFeePolicyExecutedV1::decode(&data[..length]),
                Err(AbiError::LengthMismatch)
            );
        }
        for length in 0..cpi.len() {
            assert_eq!(
                BuyInventoryFeePolicyExecutedV1::decode_cpi(&cpi[..length]),
                Err(AbiError::LengthMismatch)
            );
        }
        for (offset, value) in [
            (0, data[0] ^ 1),
            (8, 1),
            (201, 255),
            (302, 255),
            (303, 0),
            (508, 2),
        ] {
            let mut changed = data.clone();
            changed[offset] = value;
            assert!(BuyInventoryFeePolicyExecutedV1::decode(&changed).is_err());
        }
        let mut trailing = data.clone();
        trailing.push(0);
        assert_eq!(
            BuyInventoryFeePolicyExecutedV1::decode(&trailing),
            Err(AbiError::LengthMismatch)
        );
        let mut bad_cpi = cpi.clone();
        bad_cpi[0] ^= 1;
        assert_eq!(
            BuyInventoryFeePolicyExecutedV1::decode_cpi(&bad_cpi),
            Err(AbiError::DiscriminatorMismatch)
        );
        let mut trailing_cpi = cpi;
        trailing_cpi.push(0);
        assert_eq!(
            BuyInventoryFeePolicyExecutedV1::decode_cpi(&trailing_cpi),
            Err(AbiError::LengthMismatch)
        );
        let mut old_version = event;
        old_version.header.event_version = 1;
        assert_eq!(old_version.encode(), Err(AbiError::UnsupportedVersion));
        let legacy = BuyExecuted::try_from_slice(&[0; BuyExecuted::STRUCT_LEN]).unwrap();
        let mut legacy = legacy;
        legacy.header.event_version = 1;
        assert!(BuyInventoryFeePolicyExecutedV1::decode(&legacy.encode().unwrap()).is_err());
        assert!(
            BuyInventoryFeePolicyExecutedV1::decode(&fee_policy_event().encode().unwrap()).is_err()
        );
        assert!(BuyExecuted::decode(&data).is_err());
        assert!(InventoryFeePolicyUpdatedV1::decode(&data).is_err());
    }

    fn fee_policy_event() -> InventoryFeePolicyUpdatedV1 {
        let previous_policy = crate::fee_policy::tests::fixture();
        let mut new_policy = previous_policy.clone();
        new_policy.revision += 1;
        new_policy.sell_fee_bps = 20;
        InventoryFeePolicyUpdatedV1 {
            header: SovereignEventHeader {
                event_version: 2,
                sovereign_id: u64::MAX,
                sovereign: [17; 32],
                engine_pool: [34; 32],
                sequence: u64::MAX,
                slot: u64::MAX,
                unix_timestamp: i64::MIN,
            },
            creator: [51; 32],
            token_mint: [68; 32],
            token_program: [85; 32],
            protocol_max_swap_fee_bps: 2_000,
            previous_policy,
            new_policy,
            current_owner: [102; 32],
            ownership_revision: 2,
            sale_nonce: 9,
        }
    }

    #[test]
    fn fee_policy_event_has_exact_discriminator_version_policy_offsets_and_cpi_prefix() {
        let event = fee_policy_event();
        let data = event.encode().unwrap();
        assert_eq!(InventoryFeePolicyUpdatedV1::STRUCT_LEN, 443);
        assert_eq!(data.len(), 451);
        assert_eq!(
            &data[..8],
            &[0x7a, 0xcd, 0x2a, 0xc1, 0x3c, 0x99, 0xeb, 0x02]
        );
        assert_eq!(data[8], 2);
        assert_eq!(&data[9..17], &u64::MAX.to_le_bytes());
        assert_eq!(&data[17..49], &[17; 32]);
        assert_eq!(&data[49..81], &[34; 32]);
        assert_eq!(&data[81..89], &u64::MAX.to_le_bytes());
        assert_eq!(&data[89..97], &u64::MAX.to_le_bytes());
        assert_eq!(&data[97..105], &i64::MIN.to_le_bytes());
        assert_eq!(&data[105..137], &[51; 32]);
        assert_eq!(&data[137..169], &[68; 32]);
        assert_eq!(&data[169..201], &[85; 32]);
        assert_eq!(&data[201..203], &2_000_u16.to_le_bytes());
        assert_eq!(&data[203..303], &event.previous_policy.encode().unwrap());
        assert_eq!(&data[303..403], &event.new_policy.encode().unwrap());
        assert_eq!(&data[403..435], &[102; 32]);
        assert_eq!(&data[435..443], &2_u64.to_le_bytes());
        assert_eq!(&data[443..451], &9_u64.to_le_bytes());
        assert_eq!(
            InventoryFeePolicyUpdatedV1::decode(&data),
            Ok(event.clone())
        );
        let cpi = event.encode_cpi().unwrap();
        assert_eq!(cpi.len(), 459);
        assert_eq!(&cpi[..8], &[0xe4, 0x45, 0xa5, 0x2e, 0x51, 0xcb, 0x9a, 0x1d]);
        assert_eq!(&cpi[8..], &data);
        assert_eq!(InventoryFeePolicyUpdatedV1::decode_cpi(&cpi), Ok(event));
        assert_eq!(BuyExecuted::VERSION, 1);
        assert_eq!(SellExecuted::VERSION, 1);
        assert_eq!(ProtocolInitialized::VERSION, 1);
    }

    #[test]
    fn fee_policy_event_rejects_corruption_truncation_and_legacy_records() {
        let event = fee_policy_event();
        let data = event.encode().unwrap();
        let cpi = event.encode_cpi().unwrap();
        for length in 0..data.len() {
            assert_eq!(
                InventoryFeePolicyUpdatedV1::decode(&data[..length]),
                Err(AbiError::LengthMismatch)
            );
        }
        for length in 0..cpi.len() {
            assert_eq!(
                InventoryFeePolicyUpdatedV1::decode_cpi(&cpi[..length]),
                Err(AbiError::LengthMismatch)
            );
        }
        let mut extra = data.clone();
        extra.push(0);
        assert_eq!(
            InventoryFeePolicyUpdatedV1::decode(&extra),
            Err(AbiError::LengthMismatch)
        );
        let mut extra_cpi = cpi.clone();
        extra_cpi.push(0);
        assert_eq!(
            InventoryFeePolicyUpdatedV1::decode_cpi(&extra_cpi),
            Err(AbiError::LengthMismatch)
        );
        for version in 0..=u8::MAX {
            let mut changed = event.clone();
            changed.header.event_version = version;
            let mut bytes = data.clone();
            bytes[8] = version;
            assert_eq!(changed.encode().is_ok(), version == 2);
            assert_eq!(
                InventoryFeePolicyUpdatedV1::decode(&bytes).is_ok(),
                version == 2
            );
        }
        for offset in [0, 8, 211, 212, 261, 311, 312, 361] {
            let mut changed = cpi.clone();
            changed[offset] = 255;
            assert!(
                InventoryFeePolicyUpdatedV1::decode_cpi(&changed).is_err(),
                "offset {offset}"
            );
        }
        for change_previous in [false, true] {
            let mut changed = event.clone();
            if change_previous {
                changed.previous_policy.buy_tier_count = 0;
            } else {
                changed.new_policy.buy_tiers[7].fee_bps = 10;
            }
            assert_eq!(changed.encode(), Err(AbiError::InvalidEncoding));
            assert_eq!(changed.encode_cpi(), Err(AbiError::InvalidEncoding));
        }
        assert!(BuyExecuted::decode(&data).is_err());
        assert!(SellExecuted::decode(&data).is_err());
        assert!(ProtocolInitialized::decode(&data).is_err());
        let mut legacy = SellExecuted::try_from_slice(&[0; SellExecuted::STRUCT_LEN]).unwrap();
        legacy.header.event_version = 1;
        let mut legacy_bytes = legacy.encode().unwrap();
        assert!(InventoryFeePolicyUpdatedV1::decode(&legacy_bytes).is_err());
        legacy_bytes.resize(data.len(), 0);
        legacy_bytes[..8].copy_from_slice(&data[..8]);
        assert_eq!(
            InventoryFeePolicyUpdatedV1::decode(&legacy_bytes),
            Err(AbiError::UnsupportedVersion)
        );
        let mut disguised = data.clone();
        disguised.resize(SellExecuted::RECORD_LEN, 0);
        disguised[..8].copy_from_slice(&discriminator("event", "SellExecuted"));
        assert_eq!(
            SellExecuted::decode(&disguised),
            Err(AbiError::UnsupportedVersion)
        );
    }

    #[test]
    fn protocol_initialized_matches_frozen_layout_and_strict_encoding() {
        let spec = include_str!("../../../PROTOCOL_SPEC.md").replace("\r\n", "\n");
        let body = spec
            .split_once("### 26.8 Event ABI")
            .unwrap()
            .1
            .split_once("ProtocolInitialized:\n")
            .unwrap()
            .1
            .split_once("\n\n")
            .unwrap()
            .0;
        let actual = ProtocolInitialized::FIELDS
            .iter()
            .map(|(name, kind)| {
                alloc::format!(
                    "{} {}",
                    name,
                    if *kind == "PubkeyBytes" {
                        "Pubkey"
                    } else {
                        kind
                    }
                )
            })
            .collect::<Vec<_>>()
            .join(";");
        assert_eq!(
            actual.split_whitespace().collect::<alloc::string::String>(),
            body.split_whitespace().collect::<alloc::string::String>()
        );
        let mut event =
            ProtocolInitialized::try_from_slice(&[0; ProtocolInitialized::STRUCT_LEN]).unwrap();
        event.header = ProtocolEventHeader {
            event_version: 1,
            protocol_state: [17; 32],
            sequence: u64::MAX,
            slot: u64::MAX,
            unix_timestamp: i64::MIN,
        };
        event.globally_paused = true;
        event.allowed_extension_count = 32;
        event.allowed_extension_ids = [u16::MAX; 32];
        event.token_policy_version = u32::MAX;
        let record = event.encode().unwrap();
        assert_eq!(record.len(), 258);
        assert_eq!(&record[9..41], &[17; 32]);
        assert_eq!(&record[57..65], &i64::MIN.to_le_bytes());
        assert_eq!(ProtocolInitialized::decode(&record), Ok(event.clone()));
        let cpi = event.encode_cpi().unwrap();
        assert_eq!(cpi.len(), 266);
        assert_eq!(ProtocolInitialized::decode_cpi(&cpi), Ok(event.clone()));
        for length in 0..cpi.len() {
            assert!(ProtocolInitialized::decode_cpi(&cpi[..length]).is_err());
        }
        let mut trailing = cpi.clone();
        trailing.push(0);
        assert_eq!(
            ProtocolInitialized::decode_cpi(&trailing),
            Err(AbiError::LengthMismatch)
        );
        for (offset, value, error) in [
            (0, cpi[0] ^ 1, AbiError::DiscriminatorMismatch),
            (8, cpi[8] ^ 1, AbiError::DiscriminatorMismatch),
            (16, 2, AbiError::UnsupportedVersion),
            (195, 2, AbiError::InvalidEncoding),
        ] {
            let mut data = cpi.clone();
            data[offset] = value;
            assert_eq!(ProtocolInitialized::decode_cpi(&data), Err(error));
        }
        event.header.event_version = 2;
        assert_eq!(event.encode(), Err(AbiError::UnsupportedVersion));
    }

    #[test]
    fn buy_event_matches_spec_and_rejects_noncanonical_encoding() {
        let spec = include_str!("../../../PROTOCOL_SPEC.md").replace("\r\n", "\n");
        let body = spec
            .split_once("### 26.8 Event ABI")
            .unwrap()
            .1
            .split_once("BuyExecuted:\n")
            .unwrap()
            .1
            .split_once("\n\n")
            .unwrap()
            .0;
        let expected: Vec<_> = body
            .split(';')
            .map(|field| {
                let mut parts = field.split_whitespace();
                (parts.next().unwrap(), parts.next().unwrap())
            })
            .collect();
        let actual: Vec<_> = BuyExecuted::FIELDS
            .iter()
            .map(|(name, kind)| {
                (
                    *name,
                    match *kind {
                        "PubkeyBytes" => "Pubkey",
                        "TradingMode" => "u8",
                        other => other,
                    },
                )
            })
            .collect();
        assert_eq!(actual, expected);
        let mut event = BuyExecuted::try_from_slice(&[0; BuyExecuted::STRUCT_LEN]).unwrap();
        event.header = SovereignEventHeader {
            event_version: 1,
            sovereign_id: u64::MAX,
            sovereign: [17; 32],
            engine_pool: [34; 32],
            sequence: u64::MAX,
            slot: u64::MAX,
            unix_timestamp: i64::MIN,
        };
        event.trading_mode = TradingMode::Public;
        event.gross_gor_transferred = u64::MAX;
        event.is_partial = true;
        let data = event.encode().unwrap();
        assert_eq!(data.len(), 413);
        assert_eq!(BuyExecuted::decode(&data), Ok(event.clone()));
        let cpi = event.encode_cpi().unwrap();
        assert_eq!(cpi.len(), 421);
        assert_eq!(BuyExecuted::decode_cpi(&cpi), Ok(event.clone()));
        for size in 0..cpi.len() {
            assert!(BuyExecuted::decode_cpi(&cpi[..size]).is_err());
        }
        let mut trailing = cpi.clone();
        trailing.push(0);
        assert_eq!(
            BuyExecuted::decode_cpi(&trailing),
            Err(AbiError::LengthMismatch)
        );
        for (offset, value, error) in [
            (0, cpi[0] ^ 1, AbiError::DiscriminatorMismatch),
            (8, cpi[8] ^ 1, AbiError::DiscriminatorMismatch),
            (16, 2, AbiError::UnsupportedVersion),
            (209, 2, AbiError::InvalidEncoding),
            (420, 2, AbiError::InvalidEncoding),
        ] {
            let mut changed = cpi.clone();
            changed[offset] = value;
            assert_eq!(BuyExecuted::decode_cpi(&changed), Err(error));
        }
        event.header.event_version = 2;
        assert_eq!(event.encode(), Err(AbiError::UnsupportedVersion));
    }

    #[test]
    fn sell_event_fields_match_frozen_specification() {
        let spec = include_str!("../../../PROTOCOL_SPEC.md").replace("\r\n", "\n");
        let body = spec
            .split_once("### 26.8 Event ABI")
            .unwrap()
            .1
            .split_once("SellExecuted:\n")
            .unwrap()
            .1
            .split_once("\n\n")
            .unwrap()
            .0;
        let fields: Vec<_> = body
            .split(';')
            .filter_map(|field| {
                let mut parts = field.split_whitespace();
                Some((parts.next()?, parts.next()?))
            })
            .collect();
        let actual: Vec<_> = SellExecuted::FIELDS
            .iter()
            .map(|(name, kind)| {
                (
                    *name,
                    match *kind {
                        "PubkeyBytes" => "Pubkey",
                        "TradingMode" => "u8",
                        other => other,
                    },
                )
            })
            .collect();
        assert_eq!(actual, fields);
    }

    #[test]
    fn sell_event_record_round_trips_and_rejects_noncanonical_encoding() {
        let mut event = SellExecuted::try_from_slice(&[0; SellExecuted::STRUCT_LEN]).unwrap();
        event.header = SovereignEventHeader {
            event_version: 1,
            sovereign_id: u64::MAX,
            sovereign: [17; 32],
            engine_pool: [34; 32],
            sequence: u64::MAX,
            slot: u64::MAX,
            unix_timestamp: i64::MIN,
        };
        event.trading_mode = TradingMode::Public;
        event.is_partial = true;
        event.max_swap_fee_bps = u16::MAX;
        event.start_bin = u32::MAX;
        event.gross_tokens_debited = u64::MAX;
        let data = event.encode().unwrap();
        assert_eq!(data.len(), 405);
        assert_eq!(&data[8..17], &[1, 255, 255, 255, 255, 255, 255, 255, 255]);
        assert_eq!(&data[17..49], &[17; 32]);
        assert_eq!(&data[49..81], &[34; 32]);
        assert_eq!(&data[97..105], &i64::MIN.to_le_bytes());
        assert_eq!(SellExecuted::decode(&data), Ok(event.clone()));
        let mut cpi = event.encode_cpi().unwrap();
        assert_eq!(cpi.len(), 413);
        assert_eq!(&cpi[..8], &[0xe4, 0x45, 0xa5, 0x2e, 0x51, 0xcb, 0x9a, 0x1d]);
        assert_eq!(SellExecuted::decode_cpi(&cpi), Ok(event.clone()));
        cpi[0] ^= 1;
        assert_eq!(
            SellExecuted::decode_cpi(&cpi),
            Err(AbiError::DiscriminatorMismatch)
        );
        for length in 0..data.len() {
            assert_eq!(
                SellExecuted::decode(&data[..length]),
                Err(AbiError::LengthMismatch)
            );
        }
        let mut changed = data.clone();
        changed.push(0);
        assert_eq!(
            SellExecuted::decode(&changed),
            Err(AbiError::LengthMismatch)
        );
        for (offset, value, error) in [
            (0, data[0] ^ 1, AbiError::DiscriminatorMismatch),
            (8, 2, AbiError::UnsupportedVersion),
            (201, 2, AbiError::InvalidEncoding),
            (404, 2, AbiError::InvalidEncoding),
        ] {
            let mut changed = data.clone();
            changed[offset] = value;
            assert_eq!(SellExecuted::decode(&changed), Err(error));
        }
        event.header.event_version = 2;
        assert_eq!(event.encode(), Err(AbiError::UnsupportedVersion));
    }

    #[test]
    fn bin_array_allocation_event_matches_spec_and_rejects_invalid_page_transitions() {
        let spec = include_str!("../../../PROTOCOL_SPEC.md").replace("\r\n", "\n");
        let body = spec
            .split_once("### 26.8 Event ABI")
            .unwrap()
            .1
            .split_once("BinArrayAllocated:\n")
            .unwrap()
            .1
            .split_once("\n\n")
            .unwrap()
            .0;
        let expected: Vec<_> = body
            .split(';')
            .map(|field| {
                let mut parts = field.split_whitespace();
                (parts.next().unwrap(), parts.next().unwrap())
            })
            .collect();
        let actual: Vec<_> = BinArrayAllocated::FIELDS
            .iter()
            .map(|(name, kind)| {
                (
                    *name,
                    if *kind == "PubkeyBytes" {
                        "Pubkey"
                    } else {
                        kind
                    },
                )
            })
            .collect();
        assert_eq!(actual, expected);

        let event = BinArrayAllocated {
            header: SovereignEventHeader {
                event_version: 1,
                sovereign_id: 7,
                sovereign: [17; 32],
                engine_pool: [34; 32],
                sequence: 9,
                slot: 10,
                unix_timestamp: 11,
            },
            caller: [51; 32],
            rent_payer: [51; 32],
            bin_array: [68; 32],
            page_index: 48,
            first_bin_index: 6_144,
            last_bin_index: 6_249,
            rent_funded: 12_345,
            previous_highest_allocated_page: 47,
            new_highest_allocated_page: 48,
            previous_open_bin_array_count: 48,
            new_open_bin_array_count: 49,
        };
        assert_eq!(BinArrayAllocated::STRUCT_LEN, 229);
        assert_eq!(event.encode().unwrap().len(), 237);
        let cpi = event.encode_cpi().unwrap();
        assert_eq!(cpi.len(), 245);
        assert_eq!(BinArrayAllocated::decode_cpi(&cpi), Ok(event.clone()));

        let mut invalid = event.clone();
        invalid.page_index = 2;
        assert_eq!(invalid.encode(), Err(AbiError::InvalidEncoding));
        invalid = event;
        invalid.last_bin_index += 1;
        assert_eq!(invalid.encode(), Err(AbiError::InvalidEncoding));
    }
}
