use alloc::vec::Vec;
use borsh::{BorshDeserialize, BorshSerialize};

use crate::accounts::{EngineState, TradingMode};
use crate::fee_policy::InventoryFeePolicyV1;
use crate::primitives::{FixedAscii200, FixedAscii32};
use crate::{discriminator, AbiError, PubkeyBytes, DISCRIMINATOR_LEN};

#[cfg(test)]
mod eligibility_tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct TransferFeeQuote {
    pub epoch: u64,
    pub basis_points: u16,
    pub maximum_fee: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct InitializeProtocolArgs {
    pub treasury: PubkeyBytes,
    pub authorized_trader: PubkeyBytes,
    pub creation_fee_lamports: u64,
    pub min_base_price: u64,
    pub max_base_price: u64,
    pub max_swap_fee_bps: u16,
    pub allowed_token_programs: u8,
    pub allowed_extension_count: u8,
    pub allowed_extension_ids: [u16; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct UpdateProtocolConfigArgs {
    pub changed_fields: u16,
    pub treasury: PubkeyBytes,
    pub creation_fee_lamports: u64,
    pub min_base_price: u64,
    pub max_base_price: u64,
    pub max_swap_fee_bps: u16,
    pub allowed_token_programs: u8,
    pub allowed_extension_count: u8,
    pub allowed_extension_ids: [u16; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct CreateSovereignArgs {
    pub expected_sovereign_id: u64,
    pub display_name: FixedAscii32,
    pub image_uri: FixedAscii200,
    pub requested_inventory: u64,
    pub min_initial_inventory_received: u64,
    pub base_price: u64,
}

macro_rules! instruction_set {
    ($name:ident { $($variant:ident($wire_name:literal, $payload_len:literal) {
        $($field:ident: $field_type:ty),* $(,)?
    }),* $(,)? }) => {
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub enum $name {
            $($variant { $($field: $field_type),* }),*
        }

        impl $name {
            pub const LAYOUTS: &'static [(&'static str, usize)] = &[
                $(($wire_name, $payload_len)),*
            ];

            pub const fn name(&self) -> &'static str {
                match self {
                    $(Self::$variant { .. } => $wire_name),*
                }
            }

            pub const fn data_len(&self) -> usize {
                match self {
                    $(Self::$variant { .. } => DISCRIMINATOR_LEN + $payload_len),*
                }
            }

            pub fn encode(&self) -> Result<Vec<u8>, AbiError> {
                let mut data = Vec::with_capacity(self.data_len());
                data.extend_from_slice(&discriminator("global", self.name()));
                match self {
                    $(Self::$variant { $($field),* } => {
                        $($field.serialize(&mut data).map_err(|_| AbiError::InvalidEncoding)?;)*
                    }),*
                }
                if data.len() != self.data_len() {
                    return Err(AbiError::LengthMismatch);
                }
                Ok(data)
            }

            pub fn decode(data: &[u8]) -> Result<Self, AbiError> {
                let prefix = data.get(..DISCRIMINATOR_LEN).ok_or(AbiError::LengthMismatch)?;
                $(if prefix == discriminator("global", $wire_name) {
                    if data.len() != DISCRIMINATOR_LEN + $payload_len {
                        return Err(AbiError::LengthMismatch);
                    }
                    let ($($field,)*): ($($field_type,)*) =
                        BorshDeserialize::try_from_slice(&data[DISCRIMINATOR_LEN..])
                            .map_err(|_| AbiError::InvalidEncoding)?;
                    return Ok(Self::$variant { $($field),* });
                })*
                Err(AbiError::DiscriminatorMismatch)
            }
        }
    };
}

instruction_set!(CoordinatorInstruction {
    InitializeProtocol("initialize_protocol", 156) { args: InitializeProtocolArgs },
    ProposeAuthorityTransfer("propose_authority_transfer", 32) { proposed_authority: PubkeyBytes },
    CancelAuthorityTransfer("cancel_authority_transfer", 0) {},
    AcceptAuthorityTransfer("accept_authority_transfer", 40) {
        expected_current_authority: PubkeyBytes, expected_nonce: u64,
    },
    SetProtocolPaused("set_protocol_paused", 1) { paused: bool },
    UpdateProtocolConfig("update_protocol_config", 126) { args: UpdateProtocolConfigArgs },
    SetVettedLauncher("set_vetted_launcher", 33) { active: bool, approval_metadata_hash: [u8; 32] },
    SetLauncherVerifier("set_launcher_verifier", 37) {
        verifier_version: u32, active: bool, approval_metadata_hash: [u8; 32],
    },
    SetApprovedToken("set_approved_token", 9) { activate: bool, expected_generation: u64 },
    CreateSovereign("create_sovereign", 266) { args: CreateSovereignArgs },
    PauseSovereign("pause_sovereign", 0) {},
    ResumeSovereign("resume_sovereign", 0) {},
    UpdateSwapFee("update_swap_fee", 2) { new_fee_bps: u16 },
    UpdateSovereignImage("update_sovereign_image", 201) { image_uri: FixedAscii200 },
    ClaimCreatorFees("claim_creator_fees", 0) {},
    CloseSovereign("close_sovereign", 0) {},
    RenounceSovereignControl("renounce_sovereign_control", 0) {},
    SetSovereignTradingMode("set_sovereign_trading_mode", 1) { mode: TradingMode },
    SetAuthorizedTrader("set_authorized_trader", 32) { new_trader: PubkeyBytes },
    SwapBuy("swap_buy", 36) {
        gor_input: u64, min_tokens_out: u64, max_swap_fee_bps: u16,
        transfer_fee_quote: TransferFeeQuote,
    },
    SwapSell("swap_sell", 36) {
        token_input: u64, min_gor_out: u64, max_swap_fee_bps: u16,
        transfer_fee_quote: TransferFeeQuote,
    },
    AllocateBinPage("allocate_bin_page", 4) { page_index: u32 },
    CloseBinArray("close_bin_array", 4) { page_index: u32 },
    CloseEnginePool("close_engine_pool", 0) {},
    CloseSovereignAccounts("close_sovereign_accounts", 0) {},
    SweepTokenSurplus("sweep_token_surplus", 0) {},
    ClaimAirdroppedRewards("claim_airdropped_rewards", 8) { min_reward_received: u64 },
});

instruction_set!(EngineInstruction {
    InitializePool("initialize_pool", 34) {
        sovereign_id: u64, base_price: u64, requested_inventory: u64,
        min_initial_inventory_received: u64, creator_swap_fee_bps: u16,
    },
    SetPoolState("set_pool_state", 1) { new_state: EngineState },
    SetSwapFee("set_swap_fee", 2) { new_fee_bps: u16 },
    Buy("buy", 36) {
        gor_input: u64, min_tokens_out: u64, effective_fee_bps: u16,
        transfer_fee_quote: TransferFeeQuote,
    },
    Sell("sell", 36) {
        token_input: u64, min_gor_out: u64, effective_fee_bps: u16,
        transfer_fee_quote: TransferFeeQuote,
    },
    ClaimCreatorFees("claim_creator_fees", 0) {},
    DrainPool("drain_pool", 0) {},
    AllocateBinPage("allocate_bin_page", 4) { page_index: u32 },
    CloseBinArray("close_bin_array", 4) { page_index: u32 },
    ClosePoolAndVaults("close_pool_and_vaults", 0) {},
    SweepTokenSurplus("sweep_token_surplus", 0) {},
    ClaimAirdroppedRewards("claim_airdropped_rewards", 8) { min_reward_received: u64 },
});

instruction_set!(VerifierInstruction {
    VerifyToken("verify_token", 68) {
        launcher_program: PubkeyBytes, verifier_version: u32, approval_metadata_hash: [u8; 32],
    },
});

instruction_set!(CoordinatorFeePolicyInstruction {
    UpdateInventoryFeePolicyV1("update_inventory_fee_policy_v1", 108) {
        expected_revision: u64, policy: InventoryFeePolicyV1,
    },
});

instruction_set!(EngineFeePolicyInstruction {
    SetInventoryFeePolicyV1("set_inventory_fee_policy_v1", 108) {
        expected_revision: u64, policy: InventoryFeePolicyV1,
    },
});

instruction_set!(CoordinatorOwnerFeeClaimInstruction {
    ClaimOwnerFeesV1("claim_owner_fees_v1", 0) {},
});

instruction_set!(EngineOwnerFeeClaimInstruction {
    ClaimOwnerFeesV1("claim_owner_fees_v1", 0) {},
});

instruction_set!(CoordinatorOwnerCloseInstruction {
    CloseOwnerSovereignV1("close_owner_sovereign_v1", 0) {},
});

instruction_set!(EngineOwnerCloseInstruction {
    DrainOwnerPoolV1("drain_owner_pool_v1", 0) {},
});

instruction_set!(CoordinatorOwnerPageCloseInstruction {
    CloseOwnerBinArrayV1("close_owner_bin_array_v1", 4) { page_index: u32 },
});

instruction_set!(EngineOwnerPageCloseInstruction {
    CloseOwnerBinArrayV1("close_owner_bin_array_v1", 4) { page_index: u32 },
});

instruction_set!(CoordinatorOwnerFinalCleanupInstruction {
    FinalizeOwnerSovereignV1("finalize_owner_sovereign_v1", 0) {},
});

instruction_set!(EngineOwnerFinalCleanupInstruction {
    CloseOwnerPoolAndVaultsV1("close_owner_pool_and_vaults_v1", 0) {},
});

instruction_set!(CoordinatorFeePolicyBuyInstruction {
    SwapBuyInventoryFeePolicyV1("swap_buy_inventory_fee_policy_v1", 44) {
        expected_revision: u64, gor_input: u64, min_tokens_out: u64,
        max_swap_fee_bps: u16, transfer_fee_quote: TransferFeeQuote,
    },
});

instruction_set!(EngineFeePolicyBuyInstruction {
    BuyInventoryFeePolicyV1("buy_inventory_fee_policy_v1", 44) {
        expected_revision: u64, gor_input: u64, min_tokens_out: u64,
        max_swap_fee_bps: u16, transfer_fee_quote: TransferFeeQuote,
    },
});

instruction_set!(CoordinatorFeePolicySellInstruction {
    SwapSellInventoryFeePolicyV1("swap_sell_inventory_fee_policy_v1", 44) {
        expected_revision: u64, token_input: u64, min_gor_out: u64,
        max_swap_fee_bps: u16, transfer_fee_quote: TransferFeeQuote,
    },
});

instruction_set!(EngineFeePolicySellInstruction {
    SellInventoryFeePolicyV1("sell_inventory_fee_policy_v1", 44) {
        expected_revision: u64, token_input: u64, min_gor_out: u64,
        max_swap_fee_bps: u16, transfer_fee_quote: TransferFeeQuote,
    },
});

instruction_set!(CoordinatorFeePolicyCreateInstruction {
    CreateSovereignInventoryFeePolicyV1("create_sovereign_inventory_fee_policy_v1", 266) {
        args: CreateSovereignArgs,
    },
});

instruction_set!(CoordinatorEligibilityCreateInstruction {
    CreateSovereignEligibilityV1("create_sovereign_eligibility_v1", 267) {
        source: crate::creation_eligibility::CreationEligibilitySourceV1,
        args: CreateSovereignArgs,
    },
});

instruction_set!(CoordinatorOwnershipSaleFeeInstruction {
    InitializeOwnershipSaleFeeConfigV1("initialize_ownership_sale_fee_config_v1", 0) {},
    UpdateOwnershipSaleFeeRecipientV1("update_ownership_sale_fee_recipient_v1", 8) {
        expected_revision: u64,
    },
});

instruction_set!(EngineFeePolicyInitializeInstruction {
    InitializePoolInventoryFeePolicyV1("initialize_pool_inventory_fee_policy_v1", 50) {
        sovereign_id: u64, base_price: u64, requested_inventory: u64,
        min_initial_inventory_received: u64, transfer_fee_quote: TransferFeeQuote,
    },
});

instruction_set!(EngineOwnershipInitializeInstruction {
    InitializeOwnershipV1("initialize_ownership_v1", 0) {},
});

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fee_policy::{BuyFeeTierV1, INVENTORY_FEE_POLICY_VERSION, MAX_BUY_FEE_TIERS};

    #[test]
    fn engine_ownership_initialization_is_exact_and_isolated() {
        let instruction = EngineOwnershipInitializeInstruction::InitializeOwnershipV1 {};
        let bytes = instruction.encode().unwrap();
        assert_eq!(bytes, discriminator("global", "initialize_ownership_v1"));
        assert_eq!(bytes.len(), 8);
        assert_eq!(
            EngineOwnershipInitializeInstruction::decode(&bytes),
            Ok(instruction)
        );
        for length in 0..bytes.len() {
            assert!(EngineOwnershipInitializeInstruction::decode(&bytes[..length]).is_err());
        }
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(EngineOwnershipInitializeInstruction::decode(&trailing).is_err());
        let mut altered = bytes.clone();
        altered[0] ^= 1;
        assert!(EngineOwnershipInitializeInstruction::decode(&altered).is_err());
        assert!(EngineInstruction::decode(&bytes).is_err());
        assert!(CoordinatorInstruction::decode(&bytes).is_err());
        assert!(EngineFeePolicyInitializeInstruction::decode(&bytes).is_err());
        assert!(EngineOwnershipInitializeInstruction::decode(
            &EngineInstruction::Buy {
                gor_input: 1,
                min_tokens_out: 1,
                effective_fee_bps: 10,
                transfer_fee_quote: TransferFeeQuote {
                    epoch: 0,
                    basis_points: 0,
                    maximum_fee: 0
                },
            }
            .encode()
            .unwrap(),
        )
        .is_err());
    }

    #[test]
    fn ownership_sale_fee_instructions_are_exact_and_isolated() {
        for instruction in [
            CoordinatorOwnershipSaleFeeInstruction::InitializeOwnershipSaleFeeConfigV1 {},
            CoordinatorOwnershipSaleFeeInstruction::UpdateOwnershipSaleFeeRecipientV1 {
                expected_revision: 0,
            },
            CoordinatorOwnershipSaleFeeInstruction::UpdateOwnershipSaleFeeRecipientV1 {
                expected_revision: 0x0102030405060708,
            },
            CoordinatorOwnershipSaleFeeInstruction::UpdateOwnershipSaleFeeRecipientV1 {
                expected_revision: u64::MAX,
            },
        ] {
            let mut expected = discriminator("global", instruction.name()).to_vec();
            if let CoordinatorOwnershipSaleFeeInstruction::UpdateOwnershipSaleFeeRecipientV1 {
                expected_revision,
            } = &instruction
            {
                expected.extend_from_slice(&expected_revision.to_le_bytes());
            }
            let bytes = instruction.encode().unwrap();
            assert_eq!(bytes, expected);
            assert_eq!(bytes.len(), instruction.data_len());
            assert_eq!(
                CoordinatorOwnershipSaleFeeInstruction::decode(&bytes),
                Ok(instruction)
            );
            for length in 0..bytes.len() {
                assert!(CoordinatorOwnershipSaleFeeInstruction::decode(&bytes[..length]).is_err());
            }
            let mut changed = bytes.clone();
            changed[0] ^= 1;
            assert!(CoordinatorOwnershipSaleFeeInstruction::decode(&changed).is_err());
            let mut trailing = bytes.clone();
            trailing.push(0);
            assert!(CoordinatorOwnershipSaleFeeInstruction::decode(&trailing).is_err());
            assert!(CoordinatorInstruction::decode(&bytes).is_err());
            assert!(EngineInstruction::decode(&bytes).is_err());
            assert!(CoordinatorFeePolicyInstruction::decode(&bytes).is_err());
            assert!(CoordinatorFeePolicyCreateInstruction::decode(&bytes).is_err());
        }
        for frozen in [
            CoordinatorInstruction::CancelAuthorityTransfer {},
            CoordinatorInstruction::UpdateSwapFee { new_fee_bps: 100 },
        ] {
            assert!(
                CoordinatorOwnershipSaleFeeInstruction::decode(&frozen.encode().unwrap()).is_err()
            );
        }
        assert_eq!(
            CoordinatorOwnershipSaleFeeInstruction::LAYOUTS,
            &[
                ("initialize_ownership_sale_fee_config_v1", 0),
                ("update_ownership_sale_fee_recipient_v1", 8),
            ]
        );
    }

    #[test]
    fn fee_policy_creation_instruction_is_exact_and_isolated() {
        let mut args = CreateSovereignArgs::try_from_slice(&[0; 266]).unwrap();
        args.expected_sovereign_id = u64::MAX;
        args.requested_inventory = 321;
        args.min_initial_inventory_received = 123;
        args.base_price = 7;
        let instruction =
            CoordinatorFeePolicyCreateInstruction::CreateSovereignInventoryFeePolicyV1 {
                args: args.clone(),
            };
        let data = instruction.encode().unwrap();
        let mut expected =
            discriminator("global", "create_sovereign_inventory_fee_policy_v1").to_vec();
        let mut payload = [0; 266];
        payload[..8].copy_from_slice(&u64::MAX.to_le_bytes());
        payload[242..250].copy_from_slice(&321_u64.to_le_bytes());
        payload[250..258].copy_from_slice(&123_u64.to_le_bytes());
        payload[258..266].copy_from_slice(&7_u64.to_le_bytes());
        expected.extend_from_slice(&payload);
        assert_eq!(data, expected);
        assert_eq!(instruction.data_len(), 274);
        assert_eq!(
            CoordinatorFeePolicyCreateInstruction::decode(&data),
            Ok(instruction)
        );
        for length in 0..data.len() {
            assert!(CoordinatorFeePolicyCreateInstruction::decode(&data[..length]).is_err());
        }
        let mut changed = data.clone();
        changed.push(0);
        assert!(CoordinatorFeePolicyCreateInstruction::decode(&changed).is_err());
        for (offset, value) in [(0, data[0] ^ 1), (16, 33), (49, 201)] {
            changed = data.clone();
            changed[offset] = value;
            assert!(CoordinatorFeePolicyCreateInstruction::decode(&changed).is_err());
        }
        changed = data.clone();
        changed[16] = 1;
        changed[17] = 255;
        assert!(CoordinatorFeePolicyCreateInstruction::decode(&changed).is_err());
        let frozen = CoordinatorInstruction::CreateSovereign { args }
            .encode()
            .unwrap();
        assert_eq!(&frozen[8..], &data[8..]);
        assert!(CoordinatorInstruction::decode(&data).is_err());
        assert!(CoordinatorFeePolicyCreateInstruction::decode(&frozen).is_err());
        assert!(EngineFeePolicyInitializeInstruction::decode(&data).is_err());
        assert!(CoordinatorFeePolicyInstruction::decode(&data).is_err());
        assert!(CoordinatorFeePolicyBuyInstruction::decode(&data).is_err());
        assert!(CoordinatorFeePolicySellInstruction::decode(&data).is_err());
    }

    #[test]
    fn fee_policy_initialization_instruction_is_exact_and_isolated() {
        let instruction =
            EngineFeePolicyInitializeInstruction::InitializePoolInventoryFeePolicyV1 {
                sovereign_id: 1,
                base_price: 2,
                requested_inventory: 3,
                min_initial_inventory_received: 4,
                transfer_fee_quote: TransferFeeQuote {
                    epoch: 5,
                    basis_points: 6,
                    maximum_fee: 7,
                },
            };
        let data = instruction.encode().unwrap();
        let mut expected =
            discriminator("global", "initialize_pool_inventory_fee_policy_v1").to_vec();
        for amount in [1_u64, 2, 3, 4, 5] {
            expected.extend_from_slice(&amount.to_le_bytes());
        }
        expected.extend_from_slice(&6_u16.to_le_bytes());
        expected.extend_from_slice(&7_u64.to_le_bytes());
        assert_eq!(data, expected);
        assert_eq!(instruction.data_len(), 58);
        assert_eq!(
            EngineFeePolicyInitializeInstruction::decode(&data),
            Ok(instruction)
        );
        for length in 0..data.len() {
            assert!(EngineFeePolicyInitializeInstruction::decode(&data[..length]).is_err());
        }
        let mut trailing = data.clone();
        trailing.push(0);
        assert_eq!(
            EngineFeePolicyInitializeInstruction::decode(&trailing),
            Err(AbiError::LengthMismatch)
        );
        for offset in 0..8 {
            let mut changed = data.clone();
            changed[offset] ^= 1;
            assert_eq!(
                EngineFeePolicyInitializeInstruction::decode(&changed),
                Err(AbiError::DiscriminatorMismatch)
            );
        }
        assert!(EngineInstruction::decode(&data).is_err());
        assert!(CoordinatorInstruction::decode(&data).is_err());
        assert!(EngineFeePolicyInstruction::decode(&data).is_err());
        assert!(EngineFeePolicyBuyInstruction::decode(&data).is_err());
        assert!(EngineFeePolicySellInstruction::decode(&data).is_err());
        let frozen = EngineInstruction::InitializePool {
            sovereign_id: 1,
            base_price: 2,
            requested_inventory: 3,
            min_initial_inventory_received: 4,
            creator_swap_fee_bps: 10,
        }
        .encode()
        .unwrap();
        assert_eq!(frozen.len(), 42);
        assert!(EngineFeePolicyInitializeInstruction::decode(&frozen).is_err());
        for mut other in [frozen, fee_policy_sell_instructions().1.encode().unwrap()] {
            other.resize(58, 0);
            assert_eq!(
                EngineFeePolicyInitializeInstruction::decode(&other),
                Err(AbiError::DiscriminatorMismatch)
            );
        }
    }

    fn fee_policy_sell_instructions() -> (
        CoordinatorFeePolicySellInstruction,
        EngineFeePolicySellInstruction,
    ) {
        let transfer_fee_quote = TransferFeeQuote {
            epoch: 0x3132_3334_3536_3738,
            basis_points: 0x4142,
            maximum_fee: 0x5152_5354_5556_5758,
        };
        (
            CoordinatorFeePolicySellInstruction::SwapSellInventoryFeePolicyV1 {
                expected_revision: 0x0102_0304_0506_0708,
                token_input: 0x1112_1314_1516_1718,
                min_gor_out: 0x2122_2324_2526_2728,
                max_swap_fee_bps: 0x292a,
                transfer_fee_quote,
            },
            EngineFeePolicySellInstruction::SellInventoryFeePolicyV1 {
                expected_revision: 0x0102_0304_0506_0708,
                token_input: 0x1112_1314_1516_1718,
                min_gor_out: 0x2122_2324_2526_2728,
                max_swap_fee_bps: 0x292a,
                transfer_fee_quote,
            },
        )
    }

    #[test]
    fn fee_policy_sell_instructions_bind_revision_and_exact_field_order() {
        let (coordinator, engine) = fee_policy_sell_instructions();
        assert_eq!(
            CoordinatorFeePolicySellInstruction::LAYOUTS,
            &[("swap_sell_inventory_fee_policy_v1", 44)]
        );
        assert_eq!(
            EngineFeePolicySellInstruction::LAYOUTS,
            &[("sell_inventory_fee_policy_v1", 44)]
        );
        assert_eq!(coordinator.data_len(), 52);
        assert_eq!(engine.data_len(), 52);
        let coordinator_data = coordinator.encode().unwrap();
        let engine_data = engine.encode().unwrap();
        let payload = [
            8, 7, 6, 5, 4, 3, 2, 1, 0x18, 0x17, 0x16, 0x15, 0x14, 0x13, 0x12, 0x11, 0x28, 0x27,
            0x26, 0x25, 0x24, 0x23, 0x22, 0x21, 0x2a, 0x29, 0x38, 0x37, 0x36, 0x35, 0x34, 0x33,
            0x32, 0x31, 0x42, 0x41, 0x58, 0x57, 0x56, 0x55, 0x54, 0x53, 0x52, 0x51,
        ];
        assert_eq!(coordinator_data[8..], payload);
        assert_eq!(engine_data[8..], payload);
        assert_eq!(
            coordinator_data[..8],
            discriminator("global", "swap_sell_inventory_fee_policy_v1")
        );
        assert_eq!(
            engine_data[..8],
            discriminator("global", "sell_inventory_fee_policy_v1")
        );
        assert_ne!(coordinator_data[..8], engine_data[..8]);
        assert_eq!(
            CoordinatorFeePolicySellInstruction::decode(&coordinator_data),
            Ok(coordinator)
        );
        assert_eq!(
            EngineFeePolicySellInstruction::decode(&engine_data),
            Ok(engine)
        );
    }

    #[test]
    fn fee_policy_sell_instructions_reject_bad_lengths_and_other_dialects() {
        let (coordinator, engine) = fee_policy_sell_instructions();
        let coordinator_data = coordinator.encode().unwrap();
        let engine_data = engine.encode().unwrap();
        for length in 0..52 {
            assert_eq!(
                CoordinatorFeePolicySellInstruction::decode(&coordinator_data[..length]),
                Err(AbiError::LengthMismatch)
            );
            assert_eq!(
                EngineFeePolicySellInstruction::decode(&engine_data[..length]),
                Err(AbiError::LengthMismatch)
            );
        }
        for data in [&coordinator_data, &engine_data] {
            assert_eq!(
                CoordinatorInstruction::decode(data),
                Err(AbiError::DiscriminatorMismatch)
            );
            assert_eq!(
                EngineInstruction::decode(data),
                Err(AbiError::DiscriminatorMismatch)
            );
            assert_eq!(
                CoordinatorFeePolicyInstruction::decode(data),
                Err(AbiError::DiscriminatorMismatch)
            );
            assert_eq!(
                EngineFeePolicyInstruction::decode(data),
                Err(AbiError::DiscriminatorMismatch)
            );
            assert_eq!(
                CoordinatorFeePolicyBuyInstruction::decode(data),
                Err(AbiError::DiscriminatorMismatch)
            );
            assert_eq!(
                EngineFeePolicyBuyInstruction::decode(data),
                Err(AbiError::DiscriminatorMismatch)
            );
        }
        assert_eq!(
            CoordinatorFeePolicySellInstruction::decode(&engine_data),
            Err(AbiError::DiscriminatorMismatch)
        );
        assert_eq!(
            EngineFeePolicySellInstruction::decode(&coordinator_data),
            Err(AbiError::DiscriminatorMismatch)
        );
        let mut trailing_coordinator = coordinator_data.clone();
        trailing_coordinator.push(0);
        let mut trailing_engine = engine_data.clone();
        trailing_engine.push(0);
        assert_eq!(
            CoordinatorFeePolicySellInstruction::decode(&trailing_coordinator),
            Err(AbiError::LengthMismatch)
        );
        assert_eq!(
            EngineFeePolicySellInstruction::decode(&trailing_engine),
            Err(AbiError::LengthMismatch)
        );
        for offset in 0..8 {
            let mut changed_coordinator = coordinator_data.clone();
            let mut changed_engine = engine_data.clone();
            changed_coordinator[offset] ^= 1;
            changed_engine[offset] ^= 1;
            assert_eq!(
                CoordinatorFeePolicySellInstruction::decode(&changed_coordinator),
                Err(AbiError::DiscriminatorMismatch)
            );
            assert_eq!(
                EngineFeePolicySellInstruction::decode(&changed_engine),
                Err(AbiError::DiscriminatorMismatch)
            );
        }
        let quote = TransferFeeQuote {
            epoch: 0,
            basis_points: 0,
            maximum_fee: 0,
        };
        let old_sell = EngineInstruction::Sell {
            token_input: 100,
            min_gor_out: 1,
            effective_fee_bps: 10,
            transfer_fee_quote: quote,
        }
        .encode()
        .unwrap();
        let old_swap = CoordinatorInstruction::SwapSell {
            token_input: 100,
            min_gor_out: 1,
            max_swap_fee_bps: 10,
            transfer_fee_quote: quote,
        }
        .encode()
        .unwrap();
        let (buy_coordinator, buy_engine) = fee_policy_buy_instructions();
        for data in [
            old_sell,
            old_swap,
            buy_coordinator.encode().unwrap(),
            buy_engine.encode().unwrap(),
        ] {
            assert_eq!(
                CoordinatorFeePolicySellInstruction::decode(&data),
                Err(AbiError::DiscriminatorMismatch)
            );
            assert_eq!(
                EngineFeePolicySellInstruction::decode(&data),
                Err(AbiError::DiscriminatorMismatch)
            );
        }
    }

    fn fee_policy_buy_instructions() -> (
        CoordinatorFeePolicyBuyInstruction,
        EngineFeePolicyBuyInstruction,
    ) {
        let transfer_fee_quote = TransferFeeQuote {
            epoch: 0x3132_3334_3536_3738,
            basis_points: 0x4142,
            maximum_fee: 0x5152_5354_5556_5758,
        };
        (
            CoordinatorFeePolicyBuyInstruction::SwapBuyInventoryFeePolicyV1 {
                expected_revision: 0x0102_0304_0506_0708,
                gor_input: 0x1112_1314_1516_1718,
                min_tokens_out: 0x2122_2324_2526_2728,
                max_swap_fee_bps: 0x292a,
                transfer_fee_quote,
            },
            EngineFeePolicyBuyInstruction::BuyInventoryFeePolicyV1 {
                expected_revision: 0x0102_0304_0506_0708,
                gor_input: 0x1112_1314_1516_1718,
                min_tokens_out: 0x2122_2324_2526_2728,
                max_swap_fee_bps: 0x292a,
                transfer_fee_quote,
            },
        )
    }

    #[test]
    fn fee_policy_buy_instructions_bind_revision_and_exact_field_order() {
        let (coordinator, engine) = fee_policy_buy_instructions();
        assert_eq!(
            CoordinatorFeePolicyBuyInstruction::LAYOUTS,
            &[("swap_buy_inventory_fee_policy_v1", 44)]
        );
        assert_eq!(
            EngineFeePolicyBuyInstruction::LAYOUTS,
            &[("buy_inventory_fee_policy_v1", 44)]
        );
        assert_eq!(coordinator.data_len(), 52);
        assert_eq!(engine.data_len(), 52);
        let coordinator_data = coordinator.encode().unwrap();
        let engine_data = engine.encode().unwrap();
        let payload = [
            8, 7, 6, 5, 4, 3, 2, 1, 0x18, 0x17, 0x16, 0x15, 0x14, 0x13, 0x12, 0x11, 0x28, 0x27,
            0x26, 0x25, 0x24, 0x23, 0x22, 0x21, 0x2a, 0x29, 0x38, 0x37, 0x36, 0x35, 0x34, 0x33,
            0x32, 0x31, 0x42, 0x41, 0x58, 0x57, 0x56, 0x55, 0x54, 0x53, 0x52, 0x51,
        ];
        assert_eq!(coordinator_data[8..], payload);
        assert_eq!(engine_data[8..], payload);
        assert_ne!(coordinator_data[..8], engine_data[..8]);
        assert_eq!(
            CoordinatorFeePolicyBuyInstruction::decode(&coordinator_data),
            Ok(coordinator)
        );
        assert_eq!(
            EngineFeePolicyBuyInstruction::decode(&engine_data),
            Ok(engine)
        );
    }

    #[test]
    fn fee_policy_buy_instructions_reject_bad_lengths_and_other_dialects() {
        let (coordinator, engine) = fee_policy_buy_instructions();
        let coordinator_data = coordinator.encode().unwrap();
        let engine_data = engine.encode().unwrap();
        for length in 0..52 {
            assert_eq!(
                CoordinatorFeePolicyBuyInstruction::decode(&coordinator_data[..length]),
                Err(AbiError::LengthMismatch)
            );
            assert_eq!(
                EngineFeePolicyBuyInstruction::decode(&engine_data[..length]),
                Err(AbiError::LengthMismatch)
            );
        }
        let mut trailing_coordinator = coordinator_data.clone();
        trailing_coordinator.push(0);
        let mut trailing_engine = engine_data.clone();
        trailing_engine.push(0);
        assert_eq!(
            CoordinatorFeePolicyBuyInstruction::decode(&trailing_coordinator),
            Err(AbiError::LengthMismatch)
        );
        assert_eq!(
            EngineFeePolicyBuyInstruction::decode(&trailing_engine),
            Err(AbiError::LengthMismatch)
        );
        assert_eq!(
            CoordinatorFeePolicyBuyInstruction::decode(&engine_data),
            Err(AbiError::DiscriminatorMismatch)
        );
        assert_eq!(
            EngineFeePolicyBuyInstruction::decode(&coordinator_data),
            Err(AbiError::DiscriminatorMismatch)
        );
        for data in [&coordinator_data, &engine_data] {
            assert_eq!(
                CoordinatorInstruction::decode(data),
                Err(AbiError::DiscriminatorMismatch)
            );
            assert_eq!(
                EngineInstruction::decode(data),
                Err(AbiError::DiscriminatorMismatch)
            );
            assert_eq!(
                CoordinatorFeePolicyInstruction::decode(data),
                Err(AbiError::DiscriminatorMismatch)
            );
            assert_eq!(
                EngineFeePolicyInstruction::decode(data),
                Err(AbiError::DiscriminatorMismatch)
            );
        }
        let quote = TransferFeeQuote {
            epoch: 0,
            basis_points: 0,
            maximum_fee: 0,
        };
        let old_buy = EngineInstruction::Buy {
            gor_input: 100,
            min_tokens_out: 1,
            effective_fee_bps: 10,
            transfer_fee_quote: quote,
        }
        .encode()
        .unwrap();
        let old_swap = CoordinatorInstruction::SwapBuy {
            gor_input: 100,
            min_tokens_out: 1,
            max_swap_fee_bps: 10,
            transfer_fee_quote: quote,
        }
        .encode()
        .unwrap();
        for data in [old_buy, old_swap] {
            assert_eq!(
                CoordinatorFeePolicyBuyInstruction::decode(&data),
                Err(AbiError::DiscriminatorMismatch)
            );
            assert_eq!(
                EngineFeePolicyBuyInstruction::decode(&data),
                Err(AbiError::DiscriminatorMismatch)
            );
        }
    }

    fn fee_policy_fixture() -> InventoryFeePolicyV1 {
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
            revision: 0x0102_0304_0506_0709,
            initial_inventory: 1_000,
            buy_tiers,
        }
    }

    #[test]
    fn fee_policy_instructions_have_exact_field_order_and_distinct_names() {
        let policy = fee_policy_fixture();
        let expected_revision = 0x0102_0304_0506_0708;
        let coordinator = CoordinatorFeePolicyInstruction::UpdateInventoryFeePolicyV1 {
            expected_revision,
            policy: policy.clone(),
        };
        let engine = EngineFeePolicyInstruction::SetInventoryFeePolicyV1 {
            expected_revision,
            policy: policy.clone(),
        };
        assert_eq!(
            CoordinatorFeePolicyInstruction::LAYOUTS,
            &[("update_inventory_fee_policy_v1", 108)]
        );
        assert_eq!(
            EngineFeePolicyInstruction::LAYOUTS,
            &[("set_inventory_fee_policy_v1", 108)]
        );
        assert_eq!(coordinator.name(), "update_inventory_fee_policy_v1");
        assert_eq!(engine.name(), "set_inventory_fee_policy_v1");
        assert_eq!(coordinator.data_len(), 116);
        assert_eq!(engine.data_len(), 116);
        let coordinator_data = coordinator.encode().unwrap();
        let engine_data = engine.encode().unwrap();
        assert_eq!(
            coordinator_data[..8],
            [0x69, 0x8a, 0x9a, 0x4a, 0x82, 0x5d, 0xb3, 0x0d]
        );
        assert_eq!(
            engine_data[..8],
            [0x6e, 0xd5, 0x60, 0x06, 0xeb, 0x41, 0x8b, 0x56]
        );
        assert_ne!(coordinator_data[..8], engine_data[..8]);
        assert_eq!(coordinator_data[8..16], [8, 7, 6, 5, 4, 3, 2, 1]);
        assert_eq!(coordinator_data[16..], policy.encode().unwrap());
        assert_eq!(coordinator_data[8..], engine_data[8..]);
        assert_eq!(
            CoordinatorFeePolicyInstruction::decode(&coordinator_data).unwrap(),
            coordinator
        );
        assert_eq!(
            EngineFeePolicyInstruction::decode(&engine_data).unwrap(),
            engine
        );
    }

    #[test]
    fn fee_policy_instructions_reject_lengths_corrupt_policies_and_other_dialects() {
        let coordinator = CoordinatorFeePolicyInstruction::UpdateInventoryFeePolicyV1 {
            expected_revision: 1,
            policy: fee_policy_fixture(),
        }
        .encode()
        .unwrap();
        let engine = EngineFeePolicyInstruction::SetInventoryFeePolicyV1 {
            expected_revision: 1,
            policy: fee_policy_fixture(),
        }
        .encode()
        .unwrap();
        for length in 0..116 {
            assert_eq!(
                CoordinatorFeePolicyInstruction::decode(&coordinator[..length]),
                Err(AbiError::LengthMismatch)
            );
            assert_eq!(
                EngineFeePolicyInstruction::decode(&engine[..length]),
                Err(AbiError::LengthMismatch)
            );
        }
        let mut trailing_coordinator = coordinator.clone();
        trailing_coordinator.push(0);
        let mut trailing_engine = engine.clone();
        trailing_engine.push(0);
        assert_eq!(
            CoordinatorFeePolicyInstruction::decode(&trailing_coordinator),
            Err(AbiError::LengthMismatch)
        );
        assert_eq!(
            EngineFeePolicyInstruction::decode(&trailing_engine),
            Err(AbiError::LengthMismatch)
        );
        for (offset, value) in [
            (16, 2),
            (17, 0),
            (17, 9),
            (18, 11),
            (36, 1),
            (44, 0),
            (56, 1),
            (115, 1),
        ] {
            let mut bad_coordinator = coordinator.clone();
            let mut bad_engine = engine.clone();
            bad_coordinator[offset] = value;
            bad_engine[offset] = value;
            assert_eq!(
                CoordinatorFeePolicyInstruction::decode(&bad_coordinator),
                Err(AbiError::InvalidEncoding)
            );
            assert_eq!(
                EngineFeePolicyInstruction::decode(&bad_engine),
                Err(AbiError::InvalidEncoding)
            );
        }
        assert_eq!(
            CoordinatorFeePolicyInstruction::decode(&engine),
            Err(AbiError::DiscriminatorMismatch)
        );
        assert_eq!(
            EngineFeePolicyInstruction::decode(&coordinator),
            Err(AbiError::DiscriminatorMismatch)
        );
        for data in [&coordinator, &engine] {
            assert_eq!(
                CoordinatorInstruction::decode(data),
                Err(AbiError::DiscriminatorMismatch)
            );
            assert_eq!(
                EngineInstruction::decode(data),
                Err(AbiError::DiscriminatorMismatch)
            );
            assert_eq!(
                VerifierInstruction::decode(data),
                Err(AbiError::DiscriminatorMismatch)
            );
        }
        for &(name, payload_len) in CoordinatorInstruction::LAYOUTS
            .iter()
            .chain(EngineInstruction::LAYOUTS)
            .chain(VerifierInstruction::LAYOUTS)
        {
            let mut legacy = discriminator("global", name).to_vec();
            legacy.resize(8 + payload_len, 0);
            assert_eq!(
                CoordinatorFeePolicyInstruction::decode(&legacy),
                Err(AbiError::DiscriminatorMismatch)
            );
            assert_eq!(
                EngineFeePolicyInstruction::decode(&legacy),
                Err(AbiError::DiscriminatorMismatch)
            );
        }
    }

    #[test]
    fn fee_policy_instructions_reject_invalid_policy_on_encode() {
        let mut policy = fee_policy_fixture();
        policy.buy_tiers[7].fee_bps = 10;
        assert_eq!(
            CoordinatorFeePolicyInstruction::UpdateInventoryFeePolicyV1 {
                expected_revision: 1,
                policy: policy.clone(),
            }
            .encode(),
            Err(AbiError::InvalidEncoding)
        );
        assert_eq!(
            EngineFeePolicyInstruction::SetInventoryFeePolicyV1 {
                expected_revision: 1,
                policy,
            }
            .encode(),
            Err(AbiError::InvalidEncoding)
        );
    }

    macro_rules! check_layouts {
        ($instruction:ident, $count:literal) => {{
            assert_eq!($instruction::LAYOUTS.len(), $count);
            for &(name, payload_len) in $instruction::LAYOUTS {
                let mut data = discriminator("global", name).to_vec();
                data.resize(8 + payload_len, 0);
                let decoded = $instruction::decode(&data).unwrap();
                assert_eq!(decoded.name(), name);
                assert_eq!(decoded.data_len(), data.len());
                assert_eq!(decoded.encode().unwrap(), data);
                for length in 0..data.len() {
                    assert_eq!(
                        $instruction::decode(&data[..length]).err(),
                        Some(AbiError::LengthMismatch)
                    );
                }
                data.push(0);
                assert_eq!(
                    $instruction::decode(&data).err(),
                    Some(AbiError::LengthMismatch)
                );
            }
            assert_eq!(
                $instruction::decode(&[255; 8]).err(),
                Some(AbiError::DiscriminatorMismatch)
            );
        }};
    }

    #[test]
    fn every_instruction_has_exact_length_and_no_enum_tag() {
        check_layouts!(CoordinatorInstruction, 27);
        check_layouts!(EngineInstruction, 12);
        check_layouts!(VerifierInstruction, 1);
    }

    #[test]
    fn instruction_names_and_lengths_match_frozen_specification() {
        let spec = include_str!("../../../PROTOCOL_SPEC.md");
        let coordinator_section = spec
            .split_once("### 26.5 Coordinator Instruction ABI")
            .unwrap()
            .1
            .split_once("### 26.6")
            .unwrap()
            .0;
        let mut expected = Vec::new();
        for line in coordinator_section.lines().filter(|line| {
            line.split_once(". ")
                .is_some_and(|(prefix, _)| prefix.parse::<u8>().is_ok())
        }) {
            let name = line.split_once('`').unwrap().1.split_once('(').unwrap().0;
            let lower = line.to_ascii_lowercase();
            let payload = lower.split_once("payload").unwrap().1.trim_start();
            let digits = payload
                .strip_prefix("is ")
                .unwrap_or(payload)
                .split(|character: char| !character.is_ascii_digit())
                .next()
                .unwrap();
            expected.push((name, digits.parse::<usize>().unwrap()));
        }
        assert_eq!(CoordinatorInstruction::LAYOUTS, expected);

        let engine_block = spec
            .split_once("### 26.6 Internal Engine V4 CPI ABI")
            .unwrap()
            .1
            .split_once("```text")
            .unwrap()
            .1
            .split_once("```")
            .unwrap()
            .0;
        let mut declarations = engine_block.split("payload");
        let mut declaration = declarations.next().unwrap();
        let mut engine_expected = Vec::new();
        for following in declarations {
            let name = declaration.trim().split_once('(').unwrap().0;
            let (length, next) = following
                .trim_start()
                .split_once('\n')
                .unwrap_or((following.trim(), ""));
            engine_expected.push((name, length.trim().parse::<usize>().unwrap()));
            declaration = next;
        }
        assert_eq!(EngineInstruction::LAYOUTS, engine_expected);
    }

    #[test]
    fn verifier_matches_frozen_discriminator_and_field_order() {
        let instruction = VerifierInstruction::VerifyToken {
            launcher_program: [17; 32],
            verifier_version: 0x0102_0304,
            approval_metadata_hash: [34; 32],
        };
        let mut expected = alloc::vec![0x2b, 0x31, 0xb7, 0x1f, 0x90, 0x4a, 0xa0, 0x8e];
        expected.extend_from_slice(&[17; 32]);
        expected.extend_from_slice(&[4, 3, 2, 1]);
        expected.extend_from_slice(&[34; 32]);
        assert_eq!(instruction.encode().unwrap(), expected);
        assert_eq!(VerifierInstruction::decode(&expected), Ok(instruction));
    }

    #[test]
    fn swap_fields_and_transfer_fee_quote_have_frozen_order() {
        let quote = TransferFeeQuote {
            epoch: 0x0102_0304_0506_0708,
            basis_points: 0x090a,
            maximum_fee: u64::MAX,
        };
        assert_eq!(
            borsh::to_vec(&quote).unwrap(),
            [8, 7, 6, 5, 4, 3, 2, 1, 10, 9, 255, 255, 255, 255, 255, 255, 255, 255]
        );
        let buy = CoordinatorInstruction::SwapBuy {
            gor_input: u64::MAX,
            min_tokens_out: 7,
            max_swap_fee_bps: 2_000,
            transfer_fee_quote: quote,
        };
        let data = buy.encode().unwrap();
        assert_eq!(&data[8..16], &[255; 8]);
        assert_eq!(&data[16..24], &[7, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&data[24..26], &[208, 7]);
        assert_eq!(&data[26..], borsh::to_vec(&quote).unwrap());
        assert_eq!(CoordinatorInstruction::decode(&data), Ok(buy));
        let engine = EngineInstruction::Buy {
            gor_input: u64::MAX,
            min_tokens_out: 7,
            effective_fee_bps: 2_000,
            transfer_fee_quote: quote,
        };
        assert_eq!(&engine.encode().unwrap()[8..], &data[8..]);
        assert!(EngineInstruction::decode(&data).is_err());
    }

    #[test]
    fn rejects_noncanonical_booleans_enums_and_ascii() {
        let mut paused = CoordinatorInstruction::SetProtocolPaused { paused: true }
            .encode()
            .unwrap();
        paused[8] = 2;
        assert_eq!(
            CoordinatorInstruction::decode(&paused).err(),
            Some(AbiError::InvalidEncoding)
        );
        let mut mode = CoordinatorInstruction::SetSovereignTradingMode {
            mode: TradingMode::Public,
        }
        .encode()
        .unwrap();
        mode[8] = 2;
        assert_eq!(
            CoordinatorInstruction::decode(&mode).err(),
            Some(AbiError::InvalidEncoding)
        );
        let mut state = EngineInstruction::SetPoolState {
            new_state: EngineState::Unwound,
        }
        .encode()
        .unwrap();
        state[8] = 3;
        assert_eq!(
            EngineInstruction::decode(&state).err(),
            Some(AbiError::InvalidEncoding)
        );
        let mut image = CoordinatorInstruction::UpdateSovereignImage {
            image_uri: FixedAscii200 {
                len: 0,
                bytes: [0; 200],
            },
        }
        .encode()
        .unwrap();
        image[9] = b'x';
        assert_eq!(
            CoordinatorInstruction::decode(&image).err(),
            Some(AbiError::InvalidEncoding)
        );
    }
}
