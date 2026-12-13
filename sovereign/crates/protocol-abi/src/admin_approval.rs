//! Versioned admin decisions, distinct from launcher provenance and frozen approvals.

use alloc::vec::Vec;
use borsh::{BorshDeserialize, BorshSerialize};

use crate::{
    pda::{CanonicalPda, PdaError, LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM},
    AbiError, AccountLayout, PubkeyBytes,
};

pub const SEED: &[u8] = b"admin_token_decision_v1";
pub const COMMIT_ACCOUNT_COUNT: usize = 8;

pub fn address(coordinator: &PubkeyBytes, mint: &PubkeyBytes) -> Result<CanonicalPda, PdaError> {
    let (address, bump) = solana_pubkey::Pubkey::try_find_program_address(
        &[SEED, mint],
        &solana_pubkey::Pubkey::new_from_array(*coordinator),
    )
    .ok_or(PdaError::NoViableBump)?;
    Ok(CanonicalPda {
        address: address.to_bytes(),
        bump,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct AdminTokenDecisionV1 {
    pub account_version: u8,
    pub bump: u8,
    pub active: bool,
    pub token_decimals: u8,
    pub mint: PubkeyBytes,
    pub token_program: PubkeyBytes,
    pub authority: PubkeyBytes,
    pub rent_refund_recipient: PubkeyBytes,
    pub revision: u64,
    pub approval_generation: u64,
    pub approval_slot: u64,
    pub approval_timestamp: i64,
    pub decision_slot: u64,
    pub decision_timestamp: i64,
    pub token_policy_version: u32,
    pub mint_snapshot_hash: [u8; 32],
    pub reason_hash: [u8; 32],
}

impl crate::sealed::Sealed for AdminTokenDecisionV1 {}
impl AccountLayout for AdminTokenDecisionV1 {
    const NAME: &'static str = "AdminTokenDecisionV1";
    const LEN: usize = 256;

    fn validate_encoding(&self) -> Result<(), AbiError> {
        if self.mint == [0; 32]
            || self.authority == [0; 32]
            || self.rent_refund_recipient == [0; 32]
            || ![
                LEGACY_TOKEN_PROGRAM.to_bytes(),
                TOKEN_2022_PROGRAM.to_bytes(),
            ]
            .contains(&self.token_program)
            || self.revision == 0
            || self.approval_generation > self.revision
            || (self.active && self.approval_generation == 0)
            || self.token_decimals > 19
            || self.approval_slot > self.decision_slot
        {
            return Err(AbiError::InvalidEncoding);
        }
        if self.approval_generation == 0
            && (self.token_decimals != 0
                || self.approval_slot != 0
                || self.approval_timestamp != 0
                || self.token_policy_version != 0
                || self.mint_snapshot_hash != [0; 32])
        {
            return Err(AbiError::InvalidEncoding);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct SetAdminTokenDecisionV1 {
    pub active: bool,
    pub expected_revision: u64,
    pub reason_hash: [u8; 32],
}

impl SetAdminTokenDecisionV1 {
    pub const LEN: usize = 49;

    pub fn encode(&self) -> Result<Vec<u8>, AbiError> {
        let mut bytes = Vec::with_capacity(Self::LEN);
        bytes.extend_from_slice(&crate::discriminator(
            "global",
            "set_admin_token_decision_v1",
        ));
        self.serialize(&mut bytes)
            .map_err(|_| AbiError::InvalidEncoding)?;
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, AbiError> {
        if bytes.len() != Self::LEN {
            return Err(AbiError::LengthMismatch);
        }
        if bytes[..8] != crate::discriminator("global", "set_admin_token_decision_v1") {
            return Err(AbiError::DiscriminatorMismatch);
        }
        Self::try_from_slice(&bytes[8..]).map_err(|_| AbiError::InvalidEncoding)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decode_account, encode_account, AccountView};

    #[test]
    fn decision_and_request_have_exact_distinct_versioned_encodings() {
        let owner = [6; 32];
        let mint = [7; 32];
        let pda = address(&owner, &mint).unwrap();
        assert_ne!(
            pda.address,
            crate::pda::CoordinatorPda::ApprovedToken { mint: &mint }
                .derive(&owner)
                .unwrap()
                .address,
        );
        for revision in [1, 2, u64::MAX] {
            for active in [false, true] {
                let decision = AdminTokenDecisionV1 {
                    account_version: 1,
                    bump: pda.bump,
                    active,
                    token_decimals: 9,
                    mint,
                    token_program: TOKEN_2022_PROGRAM.to_bytes(),
                    authority: [1; 32],
                    rent_refund_recipient: [1; 32],
                    revision,
                    approval_generation: 1,
                    approval_slot: 1,
                    approval_timestamp: -1,
                    decision_slot: 2,
                    decision_timestamp: 0,
                    token_policy_version: 1,
                    mint_snapshot_hash: [3; 32],
                    reason_hash: [4; 32],
                };
                let bytes = encode_account(&decision).unwrap();
                assert_eq!(bytes.len(), AdminTokenDecisionV1::LEN);
                let decode = |data: &[u8]| {
                    decode_account::<AdminTokenDecisionV1>(
                        AccountView {
                            address: &pda.address,
                            owner: &owner,
                            data,
                        },
                        &pda.address,
                        &owner,
                    )
                };
                assert_eq!(decode(&bytes).unwrap(), decision);
                for end in 0..bytes.len() {
                    assert!(decode(&bytes[..end]).is_err());
                }
                for offset in [0, 8, 10] {
                    let mut bad = bytes.clone();
                    bad[offset] = 255;
                    assert!(decode(&bad).is_err());
                }
                let mut extra = bytes.clone();
                extra.push(0);
                assert!(decode(&extra).is_err());
                let request = SetAdminTokenDecisionV1 {
                    active,
                    expected_revision: revision,
                    reason_hash: [5; 32],
                };
                let bytes = request.encode().unwrap();
                assert_eq!(bytes.len(), 49);
                assert_eq!(SetAdminTokenDecisionV1::decode(&bytes).unwrap(), request);
                assert!(crate::instructions::CoordinatorInstruction::decode(&bytes).is_err());
                for end in 0..bytes.len() {
                    assert!(SetAdminTokenDecisionV1::decode(&bytes[..end]).is_err());
                }
                let mut bad = bytes.clone();
                bad[8] = 2;
                assert!(SetAdminTokenDecisionV1::decode(&bad).is_err());
                bad = bytes;
                bad.push(0);
                assert!(SetAdminTokenDecisionV1::decode(&bad).is_err());
            }
        }
    }
}
