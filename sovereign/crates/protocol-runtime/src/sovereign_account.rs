//! Version-preserving financial access; historical eligibility is never reauthorized here.

use alloc::vec::Vec;
use core::ops::{Deref, DerefMut};
use solana_account_info::AccountInfo;
use solana_pubkey::Pubkey;
#[cfg(feature = "creation-eligibility")]
use sovereign_protocol_abi::{
    accounts::SovereignV3, creation_eligibility::FixedCreationEligibilityV1, AccountLayout,
};
use sovereign_protocol_abi::{
    accounts::{SovereignFinancialState, SovereignV2},
    encode_account, AbiError,
};

use crate::{decode_runtime_account, RuntimeError};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Evidence {
    V2 {
        approved_token: [u8; 32],
        vetted_launcher: [u8; 32],
        launcher_verifier: [u8; 32],
    },
    #[cfg(feature = "creation-eligibility")]
    V3(FixedCreationEligibilityV1),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinancialSovereign {
    state: SovereignFinancialState,
    evidence: Evidence,
}

impl Deref for FinancialSovereign {
    type Target = SovereignFinancialState;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl DerefMut for FinancialSovereign {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

pub fn load(
    account: &AccountInfo<'_>,
    expected_address: &Pubkey,
    coordinator: &Pubkey,
) -> Result<FinancialSovereign, RuntimeError> {
    #[cfg(feature = "creation-eligibility")]
    {
        crate::validate_runtime_account_identity(account, expected_address, coordinator)?;
        let is_v3 = account
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .get(..8)
            == Some(&sovereign_protocol_abi::discriminator(
                "account",
                SovereignV3::NAME,
            ));
        if is_v3 {
            return decode_runtime_account::<SovereignV3>(account, expected_address, coordinator)
                .map(FinancialSovereign::from);
        }
    }
    decode_runtime_account::<SovereignV2>(account, expected_address, coordinator)
        .map(FinancialSovereign::from)
}

macro_rules! financial_fields {
    ($($field:ident),+ $(,)?) => {
        impl From<SovereignV2> for FinancialSovereign {
            fn from(record: SovereignV2) -> Self {
                Self {
                    state: SovereignFinancialState { $($field: record.$field,)+ },
                    evidence: Evidence::V2 {
                        approved_token: record.approved_token,
                        vetted_launcher: record.vetted_launcher,
                        launcher_verifier: record.launcher_verifier,
                    },
                }
            }
        }
        #[cfg(feature = "creation-eligibility")]
        impl From<SovereignV3> for FinancialSovereign {
            fn from(record: SovereignV3) -> Self {
                Self {
                    state: SovereignFinancialState { $($field: record.$field,)+ },
                    evidence: Evidence::V3(record.eligibility),
                }
            }
        }
        impl FinancialSovereign {
            pub fn encode(&self) -> Result<Vec<u8>, AbiError> {
                let state = self.state.clone();
                match &self.evidence {
                    Evidence::V2 { approved_token, vetted_launcher, launcher_verifier } =>
                        encode_account(&SovereignV2 {
                            $($field: state.$field,)+
                            approved_token: *approved_token,
                            vetted_launcher: *vetted_launcher,
                            launcher_verifier: *launcher_verifier,
                        }),
                    #[cfg(feature = "creation-eligibility")]
                    Evidence::V3(eligibility) => encode_account(&SovereignV3 {
                        $($field: state.$field,)+
                        eligibility: eligibility.clone(),
                    }),
                }
            }
        }
    };
}

financial_fields!(
    account_version,
    bump,
    lifecycle,
    trading_mode,
    creator_control_renounced,
    token_decimals,
    display_name,
    image_uri,
    sovereign_id,
    normalized_name_hash,
    creator,
    token_mint,
    token_program,
    engine_pool,
    sovereign_name,
    engine_token_vault,
    engine_gor_vault,
    rent_refund_recipient,
    base_price,
    initial_spendable_inventory,
    fee_policy,
    created_at,
    closed_at,
    event_sequence,
    cumulative_cleanup_rent,
    creator_token_recipient,
    gross_tokens_returned,
    closure_token_transfer_fee,
    net_tokens_returned,
    vault_withheld_harvested_to_mint,
    total_principal_gor_returned,
    total_creator_fees_returned,
    total_surplus_gor_returned,
    pre_close_outstanding_settled_tokens,
    final_creator_fees_accrued,
    final_creator_fees_claimed,
    highest_allocated_page_at_close,
    remaining_bin_arrays,
    remaining_vaults,
    engine_pool_closed,
);

#[cfg(test)]
pub(crate) mod tests;
