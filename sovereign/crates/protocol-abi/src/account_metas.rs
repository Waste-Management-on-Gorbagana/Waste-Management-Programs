use alloc::vec::Vec;

use crate::instructions::{
    CoordinatorFeePolicyBuyInstruction, CoordinatorFeePolicyInstruction,
    CoordinatorFeePolicySellInstruction, CoordinatorInstruction, CoordinatorOwnerCloseInstruction,
    CoordinatorOwnerFeeClaimInstruction, CoordinatorOwnerFinalCleanupInstruction,
    CoordinatorOwnerPageCloseInstruction, EngineFeePolicyBuyInstruction,
    EngineFeePolicyInitializeInstruction, EngineFeePolicyInstruction,
    EngineFeePolicySellInstruction, EngineInstruction, EngineOwnerCloseInstruction,
    EngineOwnerFeeClaimInstruction, EngineOwnerFinalCleanupInstruction,
    EngineOwnerPageCloseInstruction, VerifierInstruction,
};
use crate::pda::EnginePda;
use crate::privileges::{validate_roles, AccountRole, PrivilegeError, Privileges, RoleClass};
use crate::PubkeyBytes;

const READ_ONLY: Privileges = Privileges {
    signer: false,
    writable: false,
};
const SIGNER: Privileges = Privileges {
    signer: true,
    writable: false,
};
const WRITABLE: Privileges = Privileges {
    signer: false,
    writable: true,
};
const SIGNER_WRITABLE: Privileges = Privileges {
    signer: true,
    writable: true,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Creation {
    Existing,
    Create,
    IfAbsent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutableRule {
    Data,
    Program,
    IdentityOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountSpec {
    pub name: &'static str,
    pub class: RoleClass,
    pub privileges: Privileges,
    pub executable: ExecutableRule,
    pub creation: Creation,
}

const fn data(name: &'static str, privileges: Privileges) -> AccountSpec {
    AccountSpec {
        name,
        class: RoleClass::NonWallet,
        privileges,
        executable: ExecutableRule::Data,
        creation: Creation::Existing,
    }
}

const fn wallet(name: &'static str, privileges: Privileges) -> AccountSpec {
    AccountSpec {
        class: RoleClass::Wallet,
        ..data(name, privileges)
    }
}

const fn program(name: &'static str) -> AccountSpec {
    AccountSpec {
        executable: ExecutableRule::Program,
        ..data(name, READ_ONLY)
    }
}

const fn create(name: &'static str) -> AccountSpec {
    AccountSpec {
        creation: Creation::Create,
        ..data(name, WRITABLE)
    }
}

const fn if_absent(name: &'static str) -> AccountSpec {
    AccountSpec {
        creation: Creation::IfAbsent,
        ..data(name, WRITABLE)
    }
}

const fn identity_program(name: &'static str) -> AccountSpec {
    AccountSpec {
        executable: ExecutableRule::IdentityOnly,
        ..program(name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemainingAccounts {
    None,
    BuyBinPages,
    SellBinPages,
    VerifierProof,
}

#[derive(Debug, Clone, Copy)]
pub struct AccountSchema {
    pub declared: &'static [AccountSpec],
    pub remaining: RemainingAccounts,
}

#[derive(Debug, Clone, Copy)]
pub struct AccountMetaView {
    pub address: PubkeyBytes,
    pub privileges: Privileges,
    pub executable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetaError {
    AccountCount,
    AddressMismatch,
    ExecutableMismatch,
    Privileges(PrivilegeError),
    InvalidBinPages,
    PdaDerivationFailed,
}

pub fn validate_bin_page_addresses(
    direction: RemainingAccounts,
    pages: &[PubkeyBytes],
    engine_program: &PubkeyBytes,
    sovereign: &PubkeyBytes,
    active_bin: u32,
) -> Result<(), MetaError> {
    if !matches!(
        direction,
        RemainingAccounts::BuyBinPages | RemainingAccounts::SellBinPages
    ) || active_bin >= 6_250
        || pages.len() > 49
    {
        return Err(MetaError::InvalidBinPages);
    }
    let active_page = active_bin / 128;
    for (index, address) in pages.iter().enumerate() {
        let distance = u32::try_from(index).map_err(|_| MetaError::InvalidBinPages)?;
        let page_index = match direction {
            RemainingAccounts::BuyBinPages => active_page.checked_add(distance),
            RemainingAccounts::SellBinPages => active_page.checked_sub(distance),
            _ => return Err(MetaError::InvalidBinPages),
        }
        .filter(|page| *page < 49)
        .ok_or(MetaError::InvalidBinPages)?;
        let expected = EnginePda::BinArray {
            sovereign,
            page_index,
        }
        .derive(engine_program)
        .map_err(|_| MetaError::PdaDerivationFailed)?;
        if *address != expected.address {
            return Err(MetaError::InvalidBinPages);
        }
    }
    Ok(())
}

impl AccountSchema {
    pub fn validate(
        &self,
        accounts: &[AccountMetaView],
        expected_addresses: &[PubkeyBytes],
    ) -> Result<(), MetaError> {
        if accounts.len() != expected_addresses.len() || accounts.len() < self.declared.len() {
            return Err(MetaError::AccountCount);
        }
        let remaining_count = accounts.len() - self.declared.len();
        match self.remaining {
            RemainingAccounts::None if remaining_count != 0 => return Err(MetaError::AccountCount),
            RemainingAccounts::BuyBinPages | RemainingAccounts::SellBinPages
                if remaining_count > 49 =>
            {
                return Err(MetaError::AccountCount)
            }
            _ => {}
        }
        let suffix = match self.remaining {
            RemainingAccounts::BuyBinPages | RemainingAccounts::SellBinPages => {
                data("contiguous_bin_arrays", WRITABLE)
            }
            _ => data("verifier_proof_accounts", READ_ONLY),
        };
        let mut roles = Vec::with_capacity(accounts.len());
        for (index, (account, expected)) in accounts.iter().zip(expected_addresses).enumerate() {
            if account.address != *expected {
                return Err(MetaError::AddressMismatch);
            }
            let spec = self.declared.get(index).unwrap_or(&suffix);
            match spec.executable {
                ExecutableRule::Data if account.executable => {
                    return Err(MetaError::ExecutableMismatch)
                }
                ExecutableRule::Program if !account.executable => {
                    return Err(MetaError::ExecutableMismatch)
                }
                _ => {}
            }
            roles.push(AccountRole {
                address: account.address,
                class: spec.class,
                required: spec.privileges,
                actual: account.privileges,
            });
        }
        validate_roles(&roles, &[]).map_err(MetaError::Privileges)
    }
}

macro_rules! account_specs {
    ($($spec:expr),* $(,)?) => {{
        const ACCOUNTS: &[AccountSpec] = &[$($spec),*];
        ACCOUNTS
    }};
}

impl CoordinatorFeePolicyInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        match self {
            Self::UpdateInventoryFeePolicyV1 { .. } => AccountSchema {
                declared: account_specs![
                    wallet("current_owner", SIGNER),
                    data("protocol_state", READ_ONLY),
                    data("sovereign", WRITABLE),
                    data("engine_pool", WRITABLE),
                    data("gor_vault", READ_ONLY),
                    data("token_vault", READ_ONLY),
                    program("engine_program"),
                    data("event_authority", READ_ONLY),
                    program("coordinator_program"),
                    data("mint", READ_ONLY),
                    data("sovereign_ownership", WRITABLE),
                    data("engine_ownership", READ_ONLY),
                ],
                remaining: RemainingAccounts::None,
            },
        }
    }
}

impl EngineFeePolicyInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        match self {
            Self::SetInventoryFeePolicyV1 { .. } => AccountSchema {
                declared: account_specs![
                    data("sovereign_authority", SIGNER),
                    data("engine_pool", WRITABLE),
                    data("gor_vault", READ_ONLY),
                    data("token_vault", READ_ONLY),
                    data("protocol_state", READ_ONLY),
                    data("mint", READ_ONLY),
                    data("sovereign_ownership", READ_ONLY),
                    data("engine_ownership", READ_ONLY),
                ],
                remaining: RemainingAccounts::None,
            },
        }
    }
}

impl CoordinatorOwnerFeeClaimInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        AccountSchema {
            declared: account_specs![
                wallet("current_owner", SIGNER_WRITABLE),
                data("sovereign", WRITABLE),
                data("engine_pool", WRITABLE),
                data("gor_vault", WRITABLE),
                data("token_vault", READ_ONLY),
                program("engine_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
                data("mint", READ_ONLY),
                data("sovereign_ownership", READ_ONLY),
                data("engine_ownership", READ_ONLY),
            ],
            remaining: RemainingAccounts::None,
        }
    }
}

impl EngineOwnerFeeClaimInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        AccountSchema {
            declared: account_specs![
                data("sovereign_authority", SIGNER),
                data("engine_pool", WRITABLE),
                data("gor_vault", WRITABLE),
                data("token_vault", READ_ONLY),
                wallet("current_owner", SIGNER_WRITABLE),
                data("mint", READ_ONLY),
                data("sovereign_ownership", READ_ONLY),
                data("engine_ownership", READ_ONLY),
            ],
            remaining: RemainingAccounts::None,
        }
    }
}

impl CoordinatorOwnerCloseInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        AccountSchema {
            declared: account_specs![
                wallet("current_owner", SIGNER_WRITABLE),
                data("sovereign", WRITABLE),
                data("engine_pool", WRITABLE),
                data("gor_vault", WRITABLE),
                data("token_vault", WRITABLE),
                data("mint", WRITABLE),
                data("owner_token_account", WRITABLE),
                data("sovereign_ownership", READ_ONLY),
                data("engine_ownership", READ_ONLY),
                program("token_program"),
                program("engine_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            remaining: RemainingAccounts::None,
        }
    }
}

impl EngineOwnerCloseInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        AccountSchema {
            declared: account_specs![
                wallet("current_owner", SIGNER_WRITABLE),
                data("sovereign_authority", SIGNER),
                data("engine_pool", WRITABLE),
                data("gor_vault", WRITABLE),
                data("token_vault", WRITABLE),
                data("mint", WRITABLE),
                data("owner_token_account", WRITABLE),
                data("sovereign_ownership", READ_ONLY),
                data("engine_ownership", READ_ONLY),
                program("token_program"),
            ],
            remaining: RemainingAccounts::None,
        }
    }
}

impl CoordinatorOwnerPageCloseInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        AccountSchema {
            declared: account_specs![
                wallet("caller", SIGNER),
                data("sovereign", WRITABLE),
                data("engine_pool", WRITABLE),
                data("bin_array", WRITABLE),
                wallet("rent_refund_recipient", WRITABLE),
                data("gor_vault", READ_ONLY),
                data("token_vault", READ_ONLY),
                data("mint", READ_ONLY),
                data("sovereign_ownership", READ_ONLY),
                data("engine_ownership", READ_ONLY),
                program("engine_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            remaining: RemainingAccounts::None,
        }
    }
}

impl EngineOwnerPageCloseInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        AccountSchema {
            declared: account_specs![
                wallet("caller", SIGNER),
                data("sovereign_authority", SIGNER),
                data("engine_pool", WRITABLE),
                data("bin_array", WRITABLE),
                wallet("rent_refund_recipient", WRITABLE),
                data("gor_vault", READ_ONLY),
                data("token_vault", READ_ONLY),
                data("mint", READ_ONLY),
                data("sovereign_ownership", READ_ONLY),
                data("engine_ownership", READ_ONLY),
                program("engine_program"),
            ],
            remaining: RemainingAccounts::None,
        }
    }
}

impl CoordinatorOwnerFinalCleanupInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        AccountSchema {
            declared: account_specs![
                wallet("caller", SIGNER),
                data("sovereign", WRITABLE),
                data("sovereign_name", WRITABLE),
                data("engine_pool", WRITABLE),
                data("gor_vault", WRITABLE),
                data("token_vault", WRITABLE),
                data("mint", WRITABLE),
                data("owner_token_account", WRITABLE),
                data("sovereign_ownership", WRITABLE),
                data("engine_ownership", WRITABLE),
                program("token_program"),
                program("engine_program"),
                wallet("rent_refund_recipient", WRITABLE),
                wallet("current_owner", WRITABLE),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            remaining: RemainingAccounts::None,
        }
    }
}

impl EngineOwnerFinalCleanupInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        AccountSchema {
            declared: account_specs![
                wallet("caller", SIGNER),
                data("sovereign_authority", SIGNER),
                data("sovereign_name", READ_ONLY),
                data("engine_pool", WRITABLE),
                data("gor_vault", WRITABLE),
                data("token_vault", WRITABLE),
                data("mint", WRITABLE),
                data("owner_token_account", WRITABLE),
                data("sovereign_ownership", READ_ONLY),
                data("engine_ownership", WRITABLE),
                program("token_program"),
                program("engine_program"),
                wallet("rent_refund_recipient", WRITABLE),
                wallet("current_owner", WRITABLE),
            ],
            remaining: RemainingAccounts::None,
        }
    }
}

impl CoordinatorFeePolicyBuyInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        AccountSchema {
            declared: account_specs![
                wallet("trader", SIGNER_WRITABLE),
                data("protocol_state", READ_ONLY),
                data("sovereign", WRITABLE),
                data("engine_pool", WRITABLE),
                data("mint", READ_ONLY),
                data("gor_vault", WRITABLE),
                data("token_vault", WRITABLE),
                data("trader_token_account", WRITABLE),
                program("token_program"),
                program("engine_program"),
                program("system_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            remaining: RemainingAccounts::BuyBinPages,
        }
    }
}

impl EngineFeePolicyBuyInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        AccountSchema {
            declared: account_specs![
                data("sovereign_authority", SIGNER),
                data("engine_pool", WRITABLE),
                wallet("trader", SIGNER_WRITABLE),
                data("mint", READ_ONLY),
                data("gor_vault", WRITABLE),
                data("token_vault", WRITABLE),
                data("trader_token_account", WRITABLE),
                program("token_program"),
                program("system_program"),
                data("protocol_state", READ_ONLY),
            ],
            remaining: RemainingAccounts::BuyBinPages,
        }
    }
}

impl CoordinatorFeePolicySellInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        AccountSchema {
            declared: account_specs![
                wallet("trader", SIGNER_WRITABLE),
                data("protocol_state", READ_ONLY),
                data("sovereign", WRITABLE),
                data("engine_pool", WRITABLE),
                data("mint", READ_ONLY),
                data("gor_vault", WRITABLE),
                data("token_vault", WRITABLE),
                data("trader_token_account", WRITABLE),
                program("token_program"),
                program("engine_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            remaining: RemainingAccounts::SellBinPages,
        }
    }
}

impl EngineFeePolicySellInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        AccountSchema {
            declared: account_specs![
                data("sovereign_authority", SIGNER),
                data("engine_pool", WRITABLE),
                wallet("trader", SIGNER_WRITABLE),
                data("mint", READ_ONLY),
                data("gor_vault", WRITABLE),
                data("token_vault", WRITABLE),
                data("trader_token_account", WRITABLE),
                program("token_program"),
                data("protocol_state", READ_ONLY),
            ],
            remaining: RemainingAccounts::SellBinPages,
        }
    }
}

impl crate::instructions::CoordinatorFeePolicyCreateInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        AccountSchema {
            declared: account_specs![
                wallet("creator", SIGNER_WRITABLE),
                data("protocol_state", WRITABLE),
                wallet("treasury", WRITABLE),
                data("approved_token", READ_ONLY),
                data("vetted_launcher", READ_ONLY),
                data("launcher_verifier", READ_ONLY),
                create("sovereign"),
                create("sovereign_name"),
                create("engine_pool"),
                create("bin_array_page_0"),
                create("gor_vault"),
                create("token_vault"),
                data("mint", READ_ONLY),
                data("creator_source_token", WRITABLE),
                program("token_program"),
                program("engine_program"),
                program("system_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
                create("sovereign_ownership"),
                create("engine_ownership"),
            ],
            remaining: RemainingAccounts::None,
        }
    }
}

impl crate::instructions::CoordinatorEligibilityCreateInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        use crate::creation_eligibility::CreationEligibilitySourceV1;
        macro_rules! creation_specs {
            ($($extra:expr),* $(,)?) => {
                account_specs![
                    wallet("creator", SIGNER_WRITABLE),
                    data("protocol_state", WRITABLE),
                    wallet("treasury", WRITABLE),
                    create("sovereign"),
                    create("sovereign_name"),
                    create("engine_pool"),
                    create("bin_array_page_0"),
                    create("gor_vault"),
                    create("token_vault"),
                    data("mint", READ_ONLY),
                    data("creator_source_token", WRITABLE),
                    program("token_program"),
                    program("engine_program"),
                    program("system_program"),
                    data("event_authority", READ_ONLY),
                    program("coordinator_program"),
                    create("sovereign_ownership"),
                    create("engine_ownership"),
                    data("admin_token_decision", READ_ONLY),
                    $($extra),*
                ]
            };
        }
        let Self::CreateSovereignEligibilityV1 { source, .. } = self;
        AccountSchema {
            declared: match source {
                CreationEligibilitySourceV1::Admin => creation_specs![],
                CreationEligibilitySourceV1::Dumpster => creation_specs![
                    data("approved_token", READ_ONLY),
                    data("vetted_launcher", READ_ONLY),
                    data("launcher_verifier", READ_ONLY),
                    data("canonical_curve", READ_ONLY),
                    data("migration_pool", READ_ONLY),
                    program("verifier_program"),
                    data("verifier_program_data", READ_ONLY),
                ],
            },
            remaining: RemainingAccounts::None,
        }
    }
}

impl crate::instructions::CoordinatorOwnershipSaleFeeInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        let declared = match self {
            Self::InitializeOwnershipSaleFeeConfigV1 {} => account_specs![
                data("protocol_state", WRITABLE),
                create("ownership_sale_fee_config"),
                wallet("authority", SIGNER),
                wallet("payer", SIGNER_WRITABLE),
                wallet("recipient", READ_ONLY),
                program("system_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::UpdateOwnershipSaleFeeRecipientV1 { .. } => account_specs![
                data("protocol_state", WRITABLE),
                data("ownership_sale_fee_config", WRITABLE),
                wallet("authority", SIGNER),
                wallet("recipient", READ_ONLY),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
        };
        AccountSchema {
            declared,
            remaining: RemainingAccounts::None,
        }
    }
}

impl EngineFeePolicyInitializeInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        AccountSchema {
            declared: account_specs![
                data("sovereign_authority", SIGNER),
                create("engine_pool"),
                wallet("creator", SIGNER_WRITABLE),
                data("mint", READ_ONLY),
                data("creator_source_token", WRITABLE),
                create("token_vault"),
                create("gor_vault"),
                create("bin_array_page_0"),
                program("token_program"),
                program("system_program"),
            ],
            remaining: RemainingAccounts::None,
        }
    }
}

impl EngineInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        let declared: &'static [AccountSpec] = match self {
            Self::InitializePool { .. } => account_specs![
                data("sovereign_authority", SIGNER),
                create("engine_pool"),
                wallet("creator", SIGNER_WRITABLE),
                data("mint", READ_ONLY),
                data("creator_source_token", WRITABLE),
                create("token_vault"),
                create("gor_vault"),
                create("bin_array_page_0"),
                program("token_program"),
                program("system_program"),
            ],
            Self::SetPoolState { .. } | Self::SetSwapFee { .. } => account_specs![
                data("sovereign_authority", SIGNER),
                data("engine_pool", WRITABLE),
                data("gor_vault", READ_ONLY),
                data("token_vault", READ_ONLY),
            ],
            Self::Buy { .. } | Self::Sell { .. } => account_specs![
                data("sovereign_authority", SIGNER),
                data("engine_pool", WRITABLE),
                wallet("trader", SIGNER_WRITABLE),
                data("mint", READ_ONLY),
                data("gor_vault", WRITABLE),
                data("token_vault", WRITABLE),
                data("trader_token_account", WRITABLE),
                program("token_program"),
                program("system_program"),
            ],
            Self::ClaimCreatorFees { .. } => account_specs![
                data("sovereign_authority", SIGNER),
                data("engine_pool", WRITABLE),
                wallet("creator", WRITABLE),
                data("gor_vault", WRITABLE),
                data("token_vault", READ_ONLY),
            ],
            Self::DrainPool { .. } => account_specs![
                data("sovereign_authority", SIGNER),
                data("engine_pool", WRITABLE),
                wallet("creator", WRITABLE),
                data("mint", WRITABLE),
                data("token_vault", WRITABLE),
                data("creator_token_account", WRITABLE),
                data("gor_vault", WRITABLE),
                program("token_program"),
                program("system_program"),
            ],
            Self::AllocateBinPage { .. } => account_specs![
                data("sovereign_authority", SIGNER),
                data("engine_pool", WRITABLE),
                wallet("payer", SIGNER_WRITABLE),
                create("bin_array"),
                data("gor_vault", READ_ONLY),
                data("token_vault", READ_ONLY),
                program("system_program"),
            ],
            Self::CloseBinArray { .. } => account_specs![
                data("sovereign_authority", SIGNER),
                data("engine_pool", WRITABLE),
                wallet("caller", SIGNER),
                data("bin_array", WRITABLE),
                wallet("rent_refund_recipient", WRITABLE),
                data("gor_vault", READ_ONLY),
                data("token_vault", READ_ONLY),
            ],
            Self::ClosePoolAndVaults { .. } => account_specs![
                data("sovereign_authority", SIGNER),
                data("engine_pool", WRITABLE),
                wallet("caller", SIGNER),
                wallet("creator", WRITABLE),
                data("mint", WRITABLE),
                data("token_vault", WRITABLE),
                data("creator_token_account", WRITABLE),
                data("gor_vault", WRITABLE),
                wallet("token_vault_rent_recipient", WRITABLE),
                wallet("gor_vault_rent_recipient", WRITABLE),
                program("token_program"),
            ],
            Self::SweepTokenSurplus { .. } => account_specs![
                data("sovereign_authority", SIGNER),
                data("engine_pool", WRITABLE),
                wallet("caller", SIGNER),
                data("mint", READ_ONLY),
                data("gor_vault", READ_ONLY),
                data("token_vault", WRITABLE),
                data("creator_token_account", WRITABLE),
                program("token_program"),
            ],
            Self::ClaimAirdroppedRewards { .. } => account_specs![
                data("sovereign_authority", SIGNER),
                data("engine_pool", WRITABLE),
                wallet("creator", SIGNER_WRITABLE),
                data("gor_vault", READ_ONLY),
                data("token_vault", READ_ONLY),
                data("reward_mint", WRITABLE),
                data("reward_token_account", WRITABLE),
                data("creator_reward_account", WRITABLE),
                program("reward_token_program"),
            ],
        };
        let remaining = match self {
            Self::Buy { .. } => RemainingAccounts::BuyBinPages,
            Self::Sell { .. } => RemainingAccounts::SellBinPages,
            _ => RemainingAccounts::None,
        };
        AccountSchema {
            declared,
            remaining,
        }
    }
}

impl CoordinatorInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        let declared = match self {
            Self::InitializeProtocol { .. } => account_specs![
                wallet("payer", SIGNER_WRITABLE),
                wallet("authority", SIGNER),
                create("protocol_state"),
                data("coordinator_program_data", READ_ONLY),
                program("engine_program"),
                data("engine_program_data", READ_ONLY),
                program("upgradeable_loader_program"),
                program("system_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::ProposeAuthorityTransfer { .. }
            | Self::CancelAuthorityTransfer { .. }
            | Self::SetProtocolPaused { .. }
            | Self::UpdateProtocolConfig { .. }
            | Self::SetAuthorizedTrader { .. } => account_specs![
                wallet("authority", SIGNER),
                data("protocol_state", WRITABLE),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::AcceptAuthorityTransfer { .. } => account_specs![
                wallet("pending_authority", SIGNER),
                data("protocol_state", WRITABLE),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::SetVettedLauncher { active: true, .. } => account_specs![
                wallet("payer", SIGNER_WRITABLE),
                wallet("authority", SIGNER),
                data("protocol_state", WRITABLE),
                program("launcher_program"),
                if_absent("vetted_launcher"),
                program("system_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::SetVettedLauncher { active: false, .. } => account_specs![
                wallet("payer", SIGNER_WRITABLE),
                wallet("authority", SIGNER),
                data("protocol_state", WRITABLE),
                identity_program("launcher_program"),
                data("vetted_launcher", WRITABLE),
                program("system_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::SetLauncherVerifier { active: true, .. } => account_specs![
                wallet("payer", SIGNER_WRITABLE),
                wallet("authority", SIGNER),
                data("protocol_state", WRITABLE),
                data("vetted_launcher", READ_ONLY),
                program("verifier_program"),
                data("verifier_program_data", READ_ONLY),
                program("upgradeable_loader_program"),
                if_absent("launcher_verifier"),
                program("system_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::SetLauncherVerifier { active: false, .. } => account_specs![
                wallet("payer", SIGNER_WRITABLE),
                wallet("authority", SIGNER),
                data("protocol_state", WRITABLE),
                data("vetted_launcher", READ_ONLY),
                identity_program("verifier_program"),
                data("verifier_program_data", READ_ONLY),
                identity_program("upgradeable_loader_program"),
                data("launcher_verifier", WRITABLE),
                program("system_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::SetApprovedToken { activate: true, .. } => account_specs![
                wallet("actor", SIGNER_WRITABLE),
                data("protocol_state", WRITABLE),
                data("mint", READ_ONLY),
                program("token_program"),
                data("vetted_launcher", READ_ONLY),
                data("launcher_verifier", READ_ONLY),
                program("verifier_program"),
                if_absent("approved_token"),
                program("system_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::SetApprovedToken {
                activate: false, ..
            } => account_specs![
                wallet("actor", SIGNER_WRITABLE),
                data("protocol_state", WRITABLE),
                data("mint", READ_ONLY),
                identity_program("token_program"),
                data("vetted_launcher", READ_ONLY),
                data("launcher_verifier", READ_ONLY),
                identity_program("verifier_program"),
                data("approved_token", WRITABLE),
                program("system_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::CreateSovereign { .. } => account_specs![
                wallet("creator", SIGNER_WRITABLE),
                data("protocol_state", WRITABLE),
                wallet("treasury", WRITABLE),
                data("approved_token", READ_ONLY),
                data("vetted_launcher", READ_ONLY),
                data("launcher_verifier", READ_ONLY),
                create("sovereign"),
                create("sovereign_name"),
                create("engine_pool"),
                create("bin_array_page_0"),
                create("gor_vault"),
                create("token_vault"),
                data("mint", READ_ONLY),
                data("creator_source_token", WRITABLE),
                program("token_program"),
                program("engine_program"),
                program("system_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::PauseSovereign { .. }
            | Self::ResumeSovereign { .. }
            | Self::UpdateSwapFee { .. } => account_specs![
                wallet("creator", SIGNER),
                data("protocol_state", READ_ONLY),
                data("sovereign", WRITABLE),
                data("engine_pool", WRITABLE),
                data("gor_vault", READ_ONLY),
                data("token_vault", READ_ONLY),
                program("engine_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::UpdateSovereignImage { .. } => account_specs![
                wallet("creator", SIGNER),
                data("sovereign", WRITABLE),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::ClaimCreatorFees { .. } => account_specs![
                wallet("creator", SIGNER_WRITABLE),
                data("sovereign", WRITABLE),
                data("engine_pool", WRITABLE),
                data("gor_vault", WRITABLE),
                data("token_vault", READ_ONLY),
                program("engine_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::CloseSovereign { .. } => account_specs![
                wallet("creator", SIGNER_WRITABLE),
                data("sovereign", WRITABLE),
                data("engine_pool", WRITABLE),
                data("mint", WRITABLE),
                data("token_vault", WRITABLE),
                data("creator_token_account", WRITABLE),
                data("gor_vault", WRITABLE),
                program("token_program"),
                program("engine_program"),
                program("system_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::RenounceSovereignControl { .. } => account_specs![
                wallet("creator", SIGNER),
                data("protocol_state", READ_ONLY),
                data("sovereign", WRITABLE),
                data("engine_pool", READ_ONLY),
                data("mint", READ_ONLY),
                program("token_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::SetSovereignTradingMode { .. } => account_specs![
                wallet("authority", SIGNER),
                data("protocol_state", READ_ONLY),
                data("sovereign", WRITABLE),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::SwapBuy { .. } | Self::SwapSell { .. } => account_specs![
                wallet("trader", SIGNER_WRITABLE),
                data("protocol_state", READ_ONLY),
                data("sovereign", WRITABLE),
                data("engine_pool", WRITABLE),
                data("mint", READ_ONLY),
                data("gor_vault", WRITABLE),
                data("token_vault", WRITABLE),
                data("trader_token_account", WRITABLE),
                program("token_program"),
                program("engine_program"),
                program("system_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::AllocateBinPage { .. } => account_specs![
                wallet("payer", SIGNER_WRITABLE),
                data("protocol_state", READ_ONLY),
                data("sovereign", WRITABLE),
                data("engine_pool", WRITABLE),
                create("bin_array"),
                data("gor_vault", READ_ONLY),
                data("token_vault", READ_ONLY),
                program("engine_program"),
                program("system_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::CloseBinArray { .. } => account_specs![
                wallet("caller", SIGNER),
                data("sovereign", WRITABLE),
                data("engine_pool", WRITABLE),
                data("bin_array", WRITABLE),
                wallet("rent_refund_recipient", WRITABLE),
                data("gor_vault", READ_ONLY),
                data("token_vault", READ_ONLY),
                program("engine_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::CloseEnginePool { .. } => account_specs![
                wallet("caller", SIGNER),
                wallet("creator", WRITABLE),
                data("sovereign", WRITABLE),
                data("engine_pool", WRITABLE),
                data("mint", WRITABLE),
                data("token_vault", WRITABLE),
                data("creator_token_account", WRITABLE),
                data("gor_vault", WRITABLE),
                wallet("token_vault_rent_recipient", WRITABLE),
                wallet("gor_vault_rent_recipient", WRITABLE),
                program("token_program"),
                program("engine_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::CloseSovereignAccounts { .. } => account_specs![
                wallet("caller", SIGNER),
                data("sovereign", WRITABLE),
                data("sovereign_name", WRITABLE),
                wallet("sovereign_rent_refund_recipient", WRITABLE),
                wallet("name_rent_refund_recipient", WRITABLE),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::SweepTokenSurplus { .. } => account_specs![
                wallet("caller", SIGNER),
                data("sovereign", WRITABLE),
                data("engine_pool", WRITABLE),
                data("mint", READ_ONLY),
                data("gor_vault", READ_ONLY),
                data("token_vault", WRITABLE),
                data("creator_token_account", WRITABLE),
                program("token_program"),
                program("engine_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
            Self::ClaimAirdroppedRewards { .. } => account_specs![
                wallet("creator", SIGNER_WRITABLE),
                data("sovereign", WRITABLE),
                data("engine_pool", WRITABLE),
                data("gor_vault", READ_ONLY),
                data("token_vault", READ_ONLY),
                data("reward_mint", WRITABLE),
                data("reward_token_account", WRITABLE),
                data("creator_reward_account", WRITABLE),
                program("reward_token_program"),
                program("engine_program"),
                data("event_authority", READ_ONLY),
                program("coordinator_program"),
            ],
        };
        let remaining = match self {
            Self::SwapBuy { .. } => RemainingAccounts::BuyBinPages,
            Self::SwapSell { .. } => RemainingAccounts::SellBinPages,
            Self::SetApprovedToken { activate: true, .. } => RemainingAccounts::VerifierProof,
            _ => RemainingAccounts::None,
        };
        AccountSchema {
            declared,
            remaining,
        }
    }
}

impl VerifierInstruction {
    pub fn account_schema(&self) -> AccountSchema {
        match self {
            Self::VerifyToken { .. } => AccountSchema {
                declared: account_specs![data("mint", READ_ONLY)],
                remaining: RemainingAccounts::VerifierProof,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discriminator;
    use crate::fee_policy::{
        BuyFeeTierV1, InventoryFeePolicyV1, INVENTORY_FEE_POLICY_VERSION, MAX_BUY_FEE_TIERS,
    };

    #[test]
    fn ownership_sale_fee_schemas_enforce_roles_and_wallet_aliases() {
        use crate::instructions::CoordinatorOwnershipSaleFeeInstruction;
        for (instruction, description) in [
            (CoordinatorOwnershipSaleFeeInstruction::InitializeOwnershipSaleFeeConfigV1 {}, "protocol_state(w), ownership_sale_fee_config(w,i), authority(s), payer(s,w), recipient, system_program, event_authority, coordinator_program"),
            (CoordinatorOwnershipSaleFeeInstruction::UpdateOwnershipSaleFeeRecipientV1 { expected_revision: 1 }, "protocol_state(w), ownership_sale_fee_config(w), authority(s), recipient, event_authority, coordinator_program"),
        ] {
            let schema = instruction.account_schema();
            assert_spec_list(schema, description);
            assert_eq!(schema.remaining, RemainingAccounts::None);
            let (accounts, addresses) = fixture(schema);
            assert_eq!(schema.validate(&accounts, &addresses), Ok(()));
            for role in 0..accounts.len() {
                for change in 0..4 {
                    let mut changed = accounts.clone();
                    match change {
                        0 => changed[role].address = [255; 32],
                        1 => changed[role].privileges.signer = !changed[role].privileges.signer,
                        2 => changed[role].privileges.writable = !changed[role].privileges.writable,
                        _ => changed[role].executable = !changed[role].executable,
                    }
                    assert!(schema.validate(&changed, &addresses).is_err(), "{role}:{change}");
                }
            }
            for length in 0..accounts.len() { assert!(schema.validate(&accounts[..length], &addresses).is_err()); }
            let mut extra = accounts.clone();
            extra.push(accounts[0]);
            assert!(schema.validate(&extra, &addresses).is_err());
            for first in 0..accounts.len() {
                for second in first + 1..accounts.len() {
                    let mut changed = accounts.clone();
                    let mut expected = addresses.clone();
                    changed[second].address = changed[first].address;
                    expected[second] = expected[first];
                    let union = Privileges { signer: changed[first].privileges.signer || changed[second].privileges.signer, writable: changed[first].privileges.writable || changed[second].privileges.writable };
                    changed[first].privileges = union;
                    changed[second].privileges = union;
                    let allowed = schema.declared[first].class == RoleClass::Wallet && schema.declared[second].class == RoleClass::Wallet;
                    assert_eq!(schema.validate(&changed, &expected).is_ok(), allowed, "{first}:{second}");
                }
            }
            let mut aliased = accounts.clone();
            let mut expected = addresses.clone();
            let wallet_roles: Vec<_> = schema.declared.iter().enumerate().filter_map(|(role, spec)| (spec.class == RoleClass::Wallet).then_some(role)).collect();
            let union = wallet_roles.iter().fold(READ_ONLY, |union, role| Privileges { signer: union.signer || accounts[*role].privileges.signer, writable: union.writable || accounts[*role].privileges.writable });
            for role in &wallet_roles { aliased[*role].address = addresses[2]; expected[*role] = addresses[2]; aliased[*role].privileges = union; }
            assert_eq!(schema.validate(&aliased, &expected), Ok(()));
            aliased[*wallet_roles.last().unwrap()].privileges.signer = false;
            assert!(schema.validate(&aliased, &expected).is_err());
        }
    }

    fn fee_policy_sell_schemas() -> [AccountSchema; 2] {
        let transfer_fee_quote = crate::instructions::TransferFeeQuote {
            epoch: 0,
            basis_points: 0,
            maximum_fee: 0,
        };
        [
            CoordinatorFeePolicySellInstruction::SwapSellInventoryFeePolicyV1 {
                expected_revision: 7,
                token_input: 1_000,
                min_gor_out: 1,
                max_swap_fee_bps: 2_000,
                transfer_fee_quote,
            }
            .account_schema(),
            EngineFeePolicySellInstruction::SellInventoryFeePolicyV1 {
                expected_revision: 7,
                token_input: 1_000,
                min_gor_out: 1,
                max_swap_fee_bps: 2_000,
                transfer_fee_quote,
            }
            .account_schema(),
        ]
    }

    #[test]
    fn fee_policy_creation_schema_binds_all_twenty_one_roles() {
        let args =
            <crate::instructions::CreateSovereignArgs as borsh::BorshDeserialize>::try_from_slice(
                &[0; 266],
            )
            .unwrap();
        let schema = crate::instructions::CoordinatorFeePolicyCreateInstruction::CreateSovereignInventoryFeePolicyV1 { args }.account_schema();
        assert_spec_list(schema, "creator(s,w), protocol_state(w), treasury(w), approved_token, vetted_launcher, launcher_verifier, sovereign(w,i), sovereign_name(w,i), engine_pool(w,i), bin_array_page_0(w,i), gor_vault(w,i), token_vault(w,i), mint, creator_source_token(w), token_program, engine_program, system_program, event_authority, coordinator_program, sovereign_ownership(w,i), engine_ownership(w,i)");
        assert_eq!(schema.remaining, RemainingAccounts::None);
        let (accounts, addresses) = fixture(schema);
        assert_eq!(schema.validate(&accounts, &addresses), Ok(()));
        for (index, spec) in schema.declared.iter().enumerate() {
            assert_eq!(
                spec.creation,
                if (6..12).contains(&index) || index >= 19 {
                    Creation::Create
                } else {
                    Creation::Existing
                }
            );
            assert_eq!(
                spec.class,
                if [0, 2].contains(&index) {
                    RoleClass::Wallet
                } else {
                    RoleClass::NonWallet
                }
            );
            assert_eq!(
                spec.executable,
                if [14, 15, 16, 18].contains(&index) {
                    ExecutableRule::Program
                } else {
                    ExecutableRule::Data
                }
            );
            for change in 0..4 {
                let mut changed = accounts.clone();
                match change {
                    0 => changed[index].address = [255; 32],
                    1 => changed[index].privileges.signer = !changed[index].privileges.signer,
                    2 => changed[index].privileges.writable = !changed[index].privileges.writable,
                    _ => changed[index].executable = !changed[index].executable,
                }
                assert!(
                    schema.validate(&changed, &addresses).is_err(),
                    "role {index}, change {change}"
                );
            }
        }
        for count in 0..accounts.len() {
            assert!(schema.validate(&accounts[..count], &addresses).is_err());
        }
        let mut extra = accounts.clone();
        extra.push(accounts[0]);
        assert!(schema.validate(&extra, &addresses).is_err());
    }

    #[test]
    fn fee_policy_initialization_schema_binds_exact_creation_roles() {
        let schema = EngineFeePolicyInitializeInstruction::InitializePoolInventoryFeePolicyV1 {
            sovereign_id: 1,
            base_price: 2,
            requested_inventory: 3,
            min_initial_inventory_received: 1,
            transfer_fee_quote: crate::instructions::TransferFeeQuote {
                epoch: 0,
                basis_points: 0,
                maximum_fee: 0,
            },
        }
        .account_schema();
        assert_spec_list(schema, "sovereign_authority(s), engine_pool(w,i), creator(s,w), mint, creator_source_token(w), token_vault(w,i), gor_vault(w,i), bin_array_page_0(w,i), token_program, system_program");
        assert_eq!(schema.remaining, RemainingAccounts::None);
        let (accounts, addresses) = fixture(schema);
        assert_eq!(schema.validate(&accounts, &addresses), Ok(()));
        for (index, spec) in schema.declared.iter().enumerate() {
            assert_eq!(
                spec.creation,
                if [1, 5, 6, 7].contains(&index) {
                    Creation::Create
                } else {
                    Creation::Existing
                }
            );
            assert_eq!(
                spec.class,
                if index == 2 {
                    RoleClass::Wallet
                } else {
                    RoleClass::NonWallet
                }
            );
            assert_eq!(
                spec.executable,
                if index >= 8 {
                    ExecutableRule::Program
                } else {
                    ExecutableRule::Data
                }
            );
            for change in 0..4 {
                let mut changed = accounts.clone();
                match change {
                    0 => changed[index].address = [255; 32],
                    1 => changed[index].privileges.signer = !changed[index].privileges.signer,
                    2 => changed[index].privileges.writable = !changed[index].privileges.writable,
                    _ => changed[index].executable = !changed[index].executable,
                }
                assert!(
                    schema.validate(&changed, &addresses).is_err(),
                    "role {index} change {change}"
                );
            }
        }
        for length in 0..10 {
            assert!(schema
                .validate(&accounts[..length], &addresses[..length])
                .is_err());
        }
        let mut extra = accounts.clone();
        extra.push(accounts[3]);
        let mut extra_addresses = addresses.clone();
        extra_addresses.push(addresses[3]);
        assert!(schema.validate(&extra, &extra_addresses).is_err());
    }

    #[test]
    fn fee_policy_sell_schemas_bind_signers_cap_and_program_roles() {
        let [coordinator, engine] = fee_policy_sell_schemas();
        assert_spec_list(coordinator, "trader(s,w), protocol_state, sovereign(w), engine_pool(w), mint, gor_vault(w), token_vault(w), trader_token_account(w), token_program, engine_program, event_authority, coordinator_program, remaining_bin_arrays(w)");
        assert_spec_list(engine, "sovereign_authority(s), engine_pool(w), trader(s,w), mint, gor_vault(w), token_vault(w), trader_token_account(w), token_program, protocol_state, remaining_bin_arrays(w)");
        assert_eq!(coordinator.declared.len(), 12);
        assert_eq!(engine.declared.len(), 9);
        for (schema, trader_index, program_indices) in
            [(coordinator, 0, &[8, 9, 11][..]), (engine, 2, &[7][..])]
        {
            assert_eq!(schema.remaining, RemainingAccounts::SellBinPages);
            for (index, spec) in schema.declared.iter().enumerate() {
                assert_eq!(spec.creation, Creation::Existing);
                assert_eq!(
                    spec.class,
                    if index == trader_index {
                        RoleClass::Wallet
                    } else {
                        RoleClass::NonWallet
                    }
                );
                assert_eq!(
                    spec.executable,
                    if program_indices.contains(&index) {
                        ExecutableRule::Program
                    } else {
                        ExecutableRule::Data
                    }
                );
            }
        }
    }

    #[test]
    fn fee_policy_sell_schemas_reject_role_and_page_meta_mutations() {
        for schema in fee_policy_sell_schemas() {
            let (mut accounts, mut addresses) = fixture(schema);
            for page in 100..102 {
                addresses.push([page; 32]);
                accounts.push(AccountMetaView {
                    address: [page; 32],
                    privileges: WRITABLE,
                    executable: false,
                });
            }
            assert_eq!(schema.validate(&accounts, &addresses), Ok(()));
            assert_eq!(
                schema.validate(&accounts, &addresses[..addresses.len() - 1]),
                Err(MetaError::AccountCount)
            );
            for length in 0..schema.declared.len() {
                assert_eq!(
                    schema.validate(&accounts[..length], &addresses[..length]),
                    Err(MetaError::AccountCount)
                );
            }
            for index in 0..accounts.len() {
                for privileges in [READ_ONLY, SIGNER, WRITABLE, SIGNER_WRITABLE] {
                    let mut changed = accounts.clone();
                    changed[index].privileges = privileges;
                    assert_eq!(
                        schema.validate(&changed, &addresses).is_ok(),
                        privileges == accounts[index].privileges
                    );
                }
                let mut changed = accounts.clone();
                changed[index].address = [255; 32];
                assert_eq!(
                    schema.validate(&changed, &addresses),
                    Err(MetaError::AddressMismatch)
                );
                let mut changed = accounts.clone();
                changed[index].executable = !changed[index].executable;
                assert_eq!(
                    schema.validate(&changed, &addresses),
                    Err(MetaError::ExecutableMismatch)
                );
                for other in index + 1..accounts.len() {
                    let mut changed = accounts.clone();
                    changed.swap(index, other);
                    assert_eq!(
                        schema.validate(&changed, &addresses),
                        Err(MetaError::AddressMismatch)
                    );
                    let mut changed = accounts.clone();
                    let mut aliases = addresses.clone();
                    changed[other].address = changed[index].address;
                    aliases[other] = aliases[index];
                    assert_eq!(
                        schema.validate(&changed, &aliases),
                        Err(MetaError::Privileges(PrivilegeError::ForbiddenAlias))
                    );
                }
            }
        }
    }

    #[test]
    fn fee_policy_sell_schemas_bound_pages_and_use_descending_canonical_addresses() {
        let engine_program = [201; 32];
        let sovereign = [202; 32];
        let pages: Vec<_> = (0..49)
            .rev()
            .map(|page_index| {
                EnginePda::BinArray {
                    sovereign: &sovereign,
                    page_index,
                }
                .derive(&engine_program)
                .unwrap()
                .address
            })
            .collect();
        for schema in fee_policy_sell_schemas() {
            let (mut accounts, mut addresses) = fixture(schema);
            for count in 0..=49 {
                assert_eq!(schema.validate(&accounts, &addresses), Ok(()));
                assert_eq!(
                    validate_bin_page_addresses(
                        schema.remaining,
                        &pages[..count],
                        &engine_program,
                        &sovereign,
                        6_249
                    ),
                    Ok(())
                );
                let address = pages.get(count).copied().unwrap_or([255; 32]);
                addresses.push(address);
                accounts.push(AccountMetaView {
                    address,
                    privileges: WRITABLE,
                    executable: false,
                });
            }
            assert_eq!(
                schema.validate(&accounts, &addresses),
                Err(MetaError::AccountCount)
            );
            assert_eq!(
                validate_bin_page_addresses(
                    schema.remaining,
                    &pages[48..],
                    &engine_program,
                    &sovereign,
                    0
                ),
                Ok(())
            );
            let wrong_engine = [203; 32];
            let wrong_sovereign = [204; 32];
            let reversed = [pages[1], pages[0]];
            let duplicate = [pages[0], pages[0]];
            let skipped = [pages[0], pages[2]];
            let underflow = [pages[48], pages[47]];
            for (supplied, program, authority, active_bin) in [
                (&reversed[..], &engine_program, &sovereign, 6_249),
                (&duplicate[..], &engine_program, &sovereign, 6_249),
                (&skipped[..], &engine_program, &sovereign, 6_249),
                (&underflow[..], &engine_program, &sovereign, 0),
                (&pages[..1], &wrong_engine, &sovereign, 6_249),
                (&pages[..1], &engine_program, &wrong_sovereign, 6_249),
                (&pages[..1], &engine_program, &sovereign, 6_250),
                (&pages[..1], &engine_program, &sovereign, 128),
            ] {
                assert_eq!(
                    validate_bin_page_addresses(
                        schema.remaining,
                        supplied,
                        program,
                        authority,
                        active_bin
                    ),
                    Err(MetaError::InvalidBinPages)
                );
            }
        }
    }

    fn fee_policy_buy_schemas() -> [AccountSchema; 2] {
        let transfer_fee_quote = crate::instructions::TransferFeeQuote {
            epoch: 0,
            basis_points: 0,
            maximum_fee: 0,
        };
        [
            CoordinatorFeePolicyBuyInstruction::SwapBuyInventoryFeePolicyV1 {
                expected_revision: 7,
                gor_input: 1_000,
                min_tokens_out: 1,
                max_swap_fee_bps: 2_000,
                transfer_fee_quote,
            }
            .account_schema(),
            EngineFeePolicyBuyInstruction::BuyInventoryFeePolicyV1 {
                expected_revision: 7,
                gor_input: 1_000,
                min_tokens_out: 1,
                max_swap_fee_bps: 2_000,
                transfer_fee_quote,
            }
            .account_schema(),
        ]
    }

    #[test]
    fn fee_policy_buy_schemas_bind_signers_cap_and_program_roles() {
        let [coordinator, engine] = fee_policy_buy_schemas();
        assert_spec_list(coordinator, "trader(s,w), protocol_state, sovereign(w), engine_pool(w), mint, gor_vault(w), token_vault(w), trader_token_account(w), token_program, engine_program, system_program, event_authority, coordinator_program, remaining_bin_arrays(w)");
        assert_spec_list(engine, "sovereign_authority(s), engine_pool(w), trader(s,w), mint, gor_vault(w), token_vault(w), trader_token_account(w), token_program, system_program, protocol_state, remaining_bin_arrays(w)");
        for (schema, trader_index, program_indices) in [
            (coordinator, 0, &[8, 9, 10, 12][..]),
            (engine, 2, &[7, 8][..]),
        ] {
            assert_eq!(schema.remaining, RemainingAccounts::BuyBinPages);
            for (index, spec) in schema.declared.iter().enumerate() {
                assert_eq!(spec.creation, Creation::Existing);
                assert_eq!(
                    spec.class,
                    if index == trader_index {
                        RoleClass::Wallet
                    } else {
                        RoleClass::NonWallet
                    }
                );
                assert_eq!(
                    spec.executable,
                    if program_indices.contains(&index) {
                        ExecutableRule::Program
                    } else {
                        ExecutableRule::Data
                    }
                );
            }
        }
    }

    #[test]
    fn fee_policy_buy_schemas_reject_role_and_page_meta_mutations() {
        for schema in fee_policy_buy_schemas() {
            let (mut accounts, mut addresses) = fixture(schema);
            for page in 100..102 {
                addresses.push([page; 32]);
                accounts.push(AccountMetaView {
                    address: [page; 32],
                    privileges: WRITABLE,
                    executable: false,
                });
            }
            assert_eq!(schema.validate(&accounts, &addresses), Ok(()));
            for length in 0..schema.declared.len() {
                assert_eq!(
                    schema.validate(&accounts[..length], &addresses[..length]),
                    Err(MetaError::AccountCount)
                );
            }
            for index in 0..accounts.len() {
                for privileges in [READ_ONLY, SIGNER, WRITABLE, SIGNER_WRITABLE] {
                    let mut changed = accounts.clone();
                    changed[index].privileges = privileges;
                    assert_eq!(
                        schema.validate(&changed, &addresses).is_ok(),
                        privileges == accounts[index].privileges
                    );
                }
                let mut changed = accounts.clone();
                changed[index].address = [255; 32];
                assert_eq!(
                    schema.validate(&changed, &addresses),
                    Err(MetaError::AddressMismatch)
                );
                let mut changed = accounts.clone();
                changed[index].executable = !changed[index].executable;
                assert_eq!(
                    schema.validate(&changed, &addresses),
                    Err(MetaError::ExecutableMismatch)
                );
                for other in index + 1..accounts.len() {
                    let mut changed = accounts.clone();
                    changed.swap(index, other);
                    assert_eq!(
                        schema.validate(&changed, &addresses),
                        Err(MetaError::AddressMismatch)
                    );
                    let mut changed = accounts.clone();
                    let mut aliases = addresses.clone();
                    changed[other].address = changed[index].address;
                    aliases[other] = aliases[index];
                    assert_eq!(
                        schema.validate(&changed, &aliases),
                        Err(MetaError::Privileges(PrivilegeError::ForbiddenAlias))
                    );
                }
            }
        }
    }

    #[test]
    fn fee_policy_buy_schemas_bound_pages_and_use_forward_canonical_addresses() {
        let engine_program = [201; 32];
        let sovereign = [202; 32];
        let pages: Vec<_> = (0..49)
            .map(|page_index| {
                EnginePda::BinArray {
                    sovereign: &sovereign,
                    page_index,
                }
                .derive(&engine_program)
                .unwrap()
                .address
            })
            .collect();
        for schema in fee_policy_buy_schemas() {
            let (mut accounts, mut addresses) = fixture(schema);
            for count in 0..=49 {
                assert_eq!(schema.validate(&accounts, &addresses), Ok(()));
                assert_eq!(
                    validate_bin_page_addresses(
                        schema.remaining,
                        &pages[..count],
                        &engine_program,
                        &sovereign,
                        0
                    ),
                    Ok(())
                );
                let address = pages.get(count).copied().unwrap_or([255; 32]);
                addresses.push(address);
                accounts.push(AccountMetaView {
                    address,
                    privileges: WRITABLE,
                    executable: false,
                });
            }
            assert_eq!(
                schema.validate(&accounts, &addresses),
                Err(MetaError::AccountCount)
            );
            assert_eq!(
                validate_bin_page_addresses(
                    schema.remaining,
                    &pages[48..],
                    &engine_program,
                    &sovereign,
                    6_249
                ),
                Ok(())
            );
            assert_eq!(
                validate_bin_page_addresses(
                    schema.remaining,
                    &pages[..2],
                    &engine_program,
                    &sovereign,
                    128
                ),
                Err(MetaError::InvalidBinPages)
            );
            let mut reversed = pages[..2].to_vec();
            reversed.reverse();
            assert_eq!(
                validate_bin_page_addresses(
                    schema.remaining,
                    &reversed,
                    &engine_program,
                    &sovereign,
                    0
                ),
                Err(MetaError::InvalidBinPages)
            );
        }
    }

    fn fee_policy_schemas() -> [AccountSchema; 2] {
        let mut buy_tiers = [BuyFeeTierV1::default(); MAX_BUY_FEE_TIERS];
        buy_tiers[0].fee_bps = 10;
        let policy = InventoryFeePolicyV1 {
            format_version: INVENTORY_FEE_POLICY_VERSION,
            buy_tier_count: 1,
            sell_fee_bps: 10,
            revision: 1,
            initial_inventory: 1_000,
            buy_tiers,
        };
        [
            CoordinatorFeePolicyInstruction::UpdateInventoryFeePolicyV1 {
                expected_revision: 0,
                policy: policy.clone(),
            }
            .account_schema(),
            EngineFeePolicyInstruction::SetInventoryFeePolicyV1 {
                expected_revision: 0,
                policy,
            }
            .account_schema(),
        ]
    }

    #[test]
    fn fee_policy_schemas_require_owner_cpi_signer_and_independent_protocol_cap() {
        let [coordinator, engine] = fee_policy_schemas();
        assert_spec_list(coordinator, "current_owner(s), protocol_state, sovereign(w), engine_pool(w), gor_vault, token_vault, engine_program, event_authority, coordinator_program, mint, sovereign_ownership(w), engine_ownership");
        assert_spec_list(
            engine,
            "sovereign_authority(s), engine_pool(w), gor_vault, token_vault, protocol_state, mint, sovereign_ownership, engine_ownership",
        );
        assert_eq!(coordinator.declared[0].class, RoleClass::Wallet);
        assert!(coordinator.declared[1..]
            .iter()
            .all(|spec| spec.class == RoleClass::NonWallet));
        assert!(engine
            .declared
            .iter()
            .all(|spec| spec.class == RoleClass::NonWallet));
        for schema in [coordinator, engine] {
            assert_eq!(schema.remaining, RemainingAccounts::None);
            assert!(schema
                .declared
                .iter()
                .all(|spec| spec.creation == Creation::Existing));
        }
    }

    #[test]
    fn fee_policy_schemas_reject_each_meta_mutation_and_all_aliases() {
        for schema in fee_policy_schemas() {
            let (accounts, addresses) = fixture(schema);
            assert_eq!(schema.validate(&accounts, &addresses), Ok(()));
            for length in 0..accounts.len() {
                assert_eq!(
                    schema.validate(&accounts[..length], &addresses[..length]),
                    Err(MetaError::AccountCount)
                );
            }
            let mut extra = accounts.clone();
            let mut extra_addresses = addresses.clone();
            extra.push(AccountMetaView {
                address: [200; 32],
                privileges: READ_ONLY,
                executable: false,
            });
            extra_addresses.push([200; 32]);
            assert_eq!(
                schema.validate(&extra, &extra_addresses),
                Err(MetaError::AccountCount)
            );
            for index in 0..accounts.len() {
                for privileges in [READ_ONLY, SIGNER, WRITABLE, SIGNER_WRITABLE] {
                    let mut changed = accounts.clone();
                    changed[index].privileges = privileges;
                    assert_eq!(
                        schema.validate(&changed, &addresses).is_ok(),
                        privileges == accounts[index].privileges
                    );
                }
                let mut changed = accounts.clone();
                changed[index].address = [255; 32];
                assert_eq!(
                    schema.validate(&changed, &addresses),
                    Err(MetaError::AddressMismatch)
                );
                let mut changed = accounts.clone();
                changed[index].executable = !changed[index].executable;
                assert_eq!(
                    schema.validate(&changed, &addresses),
                    Err(MetaError::ExecutableMismatch)
                );
                for other in index + 1..accounts.len() {
                    let mut changed = accounts.clone();
                    changed.swap(index, other);
                    assert_eq!(
                        schema.validate(&changed, &addresses),
                        Err(MetaError::AddressMismatch)
                    );
                    let mut changed = accounts.clone();
                    let mut aliases = addresses.clone();
                    changed[other].address = changed[index].address;
                    aliases[other] = aliases[index];
                    assert_eq!(
                        schema.validate(&changed, &aliases),
                        Err(MetaError::Privileges(PrivilegeError::ForbiddenAlias))
                    );
                }
            }
        }
    }

    fn engine_instructions() -> Vec<EngineInstruction> {
        EngineInstruction::LAYOUTS
            .iter()
            .map(|&(name, length)| {
                let mut bytes = discriminator("global", name).to_vec();
                bytes.resize(8 + length, 0);
                EngineInstruction::decode(&bytes).unwrap()
            })
            .collect()
    }

    fn fixture(schema: AccountSchema) -> (Vec<AccountMetaView>, Vec<PubkeyBytes>) {
        let addresses: Vec<_> = (1..=schema.declared.len())
            .map(|index| [u8::try_from(index).unwrap(); 32])
            .collect();
        let accounts = schema
            .declared
            .iter()
            .zip(&addresses)
            .map(|(spec, address)| AccountMetaView {
                address: *address,
                privileges: spec.privileges,
                executable: spec.executable == ExecutableRule::Program,
            })
            .collect();
        (accounts, addresses)
    }

    fn assert_spec_list(schema: AccountSchema, text: &str) {
        let tokens: Vec<_> = text.split(", ").collect();
        let has_remaining = tokens.last().unwrap().contains("remaining");
        assert_eq!(
            schema.declared.len(),
            tokens.len() - usize::from(has_remaining)
        );
        assert_eq!(schema.remaining != RemainingAccounts::None, has_remaining);
        for (actual, token) in schema.declared.iter().zip(tokens) {
            let (name, flags) = token.split_once('(').unwrap_or((token, ""));
            let flags: Vec<_> = flags.trim_end_matches(')').split(',').collect();
            assert_eq!(actual.name, name);
            assert_eq!(actual.privileges.signer, flags.contains(&"s"), "{name}");
            assert_eq!(actual.privileges.writable, flags.contains(&"w"), "{name}");
            assert_eq!(
                actual.creation == Creation::Create,
                flags.contains(&"i"),
                "{name}"
            );
            assert_eq!(
                actual.creation == Creation::IfAbsent,
                flags.contains(&"i-if-absent"),
                "{name}"
            );
            assert_eq!(
                actual.executable == ExecutableRule::Program,
                name.ends_with("_program"),
                "{name}"
            );
        }
    }

    #[test]
    fn all_engine_account_lists_match_frozen_specification() {
        let spec = include_str!("../../../PROTOCOL_SPEC.md");
        let section = spec
            .split_once("### 26.6 Internal Engine V4 CPI ABI")
            .unwrap()
            .1
            .split_once("### 26.7")
            .unwrap()
            .0;
        for instruction in engine_instructions() {
            let row = section
                .lines()
                .find(|line| {
                    line.split('|')
                        .nth(1)
                        .is_some_and(|column| column.trim().trim_matches('`') == instruction.name())
                })
                .unwrap();
            let list = row.split('|').nth(2).unwrap().trim().trim_matches('`');
            assert_spec_list(instruction.account_schema(), list);
        }
    }

    #[test]
    fn all_engine_schemas_reject_missing_accounts_wrong_keys_and_bad_privileges() {
        for instruction in engine_instructions() {
            let schema = instruction.account_schema();
            let (accounts, addresses) = fixture(schema);
            assert_eq!(schema.validate(&accounts, &addresses), Ok(()));
            assert_eq!(
                schema.validate(&accounts[..accounts.len() - 1], &addresses),
                Err(MetaError::AccountCount)
            );
            for index in 0..accounts.len() {
                let mut changed = accounts.clone();
                changed[index].address = [255; 32];
                assert_eq!(
                    schema.validate(&changed, &addresses),
                    Err(MetaError::AddressMismatch)
                );
                changed = accounts.clone();
                changed[index].privileges.signer = !changed[index].privileges.signer;
                assert_eq!(
                    schema.validate(&changed, &addresses),
                    Err(MetaError::Privileges(PrivilegeError::PrivilegeMismatch))
                );
                changed = accounts.clone();
                changed[index].privileges.writable = !changed[index].privileges.writable;
                assert_eq!(
                    schema.validate(&changed, &addresses),
                    Err(MetaError::Privileges(PrivilegeError::PrivilegeMismatch))
                );
                changed = accounts.clone();
                changed[index].executable = !changed[index].executable;
                assert_eq!(
                    schema.validate(&changed, &addresses),
                    Err(MetaError::ExecutableMismatch)
                );
            }
        }
    }

    #[test]
    fn cleanup_wallet_aliases_merge_privileges_but_cannot_alias_vaults() {
        let schema = EngineInstruction::ClosePoolAndVaults {}.account_schema();
        let (mut accounts, mut addresses) = fixture(schema);
        for index in [2, 3, 8, 9] {
            addresses[index] = addresses[2];
            accounts[index].address = addresses[2];
            accounts[index].privileges = SIGNER_WRITABLE;
        }
        assert_eq!(schema.validate(&accounts, &addresses), Ok(()));
        addresses[7] = addresses[2];
        accounts[7].address = addresses[2];
        accounts[7].privileges = SIGNER_WRITABLE;
        assert_eq!(
            schema.validate(&accounts, &addresses),
            Err(MetaError::Privileges(PrivilegeError::ForbiddenAlias))
        );
    }

    #[test]
    fn owner_final_cleanup_schemas_union_wallet_privileges_and_reject_vault_aliases() {
        for schema in [
            CoordinatorOwnerFinalCleanupInstruction::FinalizeOwnerSovereignV1 {}.account_schema(),
            EngineOwnerFinalCleanupInstruction::CloseOwnerPoolAndVaultsV1 {}.account_schema(),
        ] {
            let (mut accounts, mut addresses) = fixture(schema);
            assert_eq!(schema.validate(&accounts, &addresses), Ok(()));
            for index in [0, 12, 13] {
                addresses[index] = addresses[0];
                accounts[index].address = addresses[0];
                accounts[index].privileges = SIGNER_WRITABLE;
            }
            assert_eq!(schema.validate(&accounts, &addresses), Ok(()));
            accounts[13].privileges.signer = false;
            assert_eq!(
                schema.validate(&accounts, &addresses),
                Err(MetaError::Privileges(PrivilegeError::PrivilegeMismatch))
            );
            accounts[13].privileges = SIGNER_WRITABLE;
            addresses[5] = addresses[0];
            accounts[5].address = addresses[0];
            accounts[5].privileges = SIGNER_WRITABLE;
            assert_eq!(
                schema.validate(&accounts, &addresses),
                Err(MetaError::Privileges(PrivilegeError::ForbiddenAlias))
            );
        }
    }

    fn coordinator_instructions() -> Vec<CoordinatorInstruction> {
        CoordinatorInstruction::LAYOUTS
            .iter()
            .map(|&(name, length)| {
                let mut bytes = discriminator("global", name).to_vec();
                bytes.resize(8 + length, 0);
                match name {
                    "set_vetted_launcher" | "set_approved_token" => bytes[8] = 1,
                    "set_launcher_verifier" => bytes[12] = 1,
                    _ => {}
                }
                CoordinatorInstruction::decode(&bytes).unwrap()
            })
            .collect()
    }

    #[test]
    fn all_coordinator_account_lists_match_frozen_specification() {
        let spec = include_str!("../../../PROTOCOL_SPEC.md");
        let section = spec
            .split_once("### 26.5 Coordinator Instruction ABI")
            .unwrap()
            .1
            .split_once("### 26.6")
            .unwrap()
            .0;
        for instruction in coordinator_instructions() {
            let name = match instruction.name() {
                "resume_sovereign" | "update_swap_fee" => "pause_sovereign",
                "swap_sell" => "swap_buy",
                name => name,
            };
            let row = section
                .lines()
                .find(|line| {
                    line.split('`')
                        .nth(1)
                        .is_some_and(|signature| signature.split('(').next() == Some(name))
                })
                .unwrap();
            let list = row
                .split_once("Accounts: `")
                .unwrap()
                .1
                .split('`')
                .next()
                .unwrap();
            let schema = instruction.account_schema();
            assert_spec_list(schema, list);
            let (accounts, addresses) = fixture(schema);
            assert_eq!(schema.validate(&accounts, &addresses), Ok(()));
            let count = schema.declared.len();
            assert_eq!(schema.declared[count - 2].name, "event_authority");
            assert_eq!(schema.declared[count - 1].name, "coordinator_program");
        }
    }

    #[test]
    fn deactivation_keeps_identities_but_does_not_require_executable_dependencies() {
        let cases = [
            (
                CoordinatorInstruction::SetVettedLauncher {
                    active: false,
                    approval_metadata_hash: [0; 32],
                },
                alloc::vec![3],
                4,
            ),
            (
                CoordinatorInstruction::SetLauncherVerifier {
                    verifier_version: 1,
                    active: false,
                    approval_metadata_hash: [0; 32],
                },
                alloc::vec![4, 6],
                7,
            ),
            (
                CoordinatorInstruction::SetApprovedToken {
                    activate: false,
                    expected_generation: 1,
                },
                alloc::vec![3, 6],
                7,
            ),
        ];
        for (instruction, identity_positions, record) in cases {
            let schema = instruction.account_schema();
            assert_eq!(schema.declared[record].creation, Creation::Existing);
            assert_eq!(schema.remaining, RemainingAccounts::None);
            let (mut accounts, addresses) = fixture(schema);
            assert_eq!(schema.validate(&accounts, &addresses), Ok(()));
            for index in identity_positions {
                assert_eq!(
                    schema.declared[index].executable,
                    ExecutableRule::IdentityOnly
                );
                accounts[index].executable = true;
                assert_eq!(schema.validate(&accounts, &addresses), Ok(()));
                accounts[index].address = [255; 32];
                assert_eq!(
                    schema.validate(&accounts, &addresses),
                    Err(MetaError::AddressMismatch)
                );
                accounts[index].address = addresses[index];
            }
            accounts.last_mut().unwrap().executable = false;
            assert_eq!(
                schema.validate(&accounts, &addresses),
                Err(MetaError::ExecutableMismatch)
            );
        }
    }

    #[test]
    fn verifier_proof_envelope_rejects_executables_privileges_and_aliases() {
        let schema = VerifierInstruction::VerifyToken {
            launcher_program: [0; 32],
            verifier_version: 1,
            approval_metadata_hash: [0; 32],
        }
        .account_schema();
        assert_eq!(schema.declared.len(), 1);
        assert_eq!(schema.declared[0].name, "mint");
        let (mut accounts, mut addresses) = fixture(schema);
        addresses.push([2; 32]);
        accounts.push(AccountMetaView {
            address: [2; 32],
            privileges: READ_ONLY,
            executable: false,
        });
        assert_eq!(schema.validate(&accounts, &addresses), Ok(()));
        for privileges in [SIGNER, WRITABLE, SIGNER_WRITABLE] {
            accounts[1].privileges = privileges;
            assert_eq!(
                schema.validate(&accounts, &addresses),
                Err(MetaError::Privileges(PrivilegeError::PrivilegeMismatch))
            );
        }
        accounts[1].privileges = READ_ONLY;
        accounts[1].executable = true;
        assert_eq!(
            schema.validate(&accounts, &addresses),
            Err(MetaError::ExecutableMismatch)
        );
        accounts[1].executable = false;
        addresses[1] = addresses[0];
        accounts[1].address = addresses[0];
        assert_eq!(
            schema.validate(&accounts, &addresses),
            Err(MetaError::Privileges(PrivilegeError::ForbiddenAlias))
        );
    }

    #[test]
    fn coordinator_schemas_reject_each_privilege_executable_and_order_mutation() {
        for instruction in coordinator_instructions() {
            let schema = instruction.account_schema();
            let (accounts, addresses) = fixture(schema);
            for index in 0..accounts.len() {
                for privileges in [READ_ONLY, SIGNER, WRITABLE, SIGNER_WRITABLE] {
                    let mut changed = accounts.clone();
                    changed[index].privileges = privileges;
                    assert_eq!(
                        schema.validate(&changed, &addresses).is_ok(),
                        privileges == accounts[index].privileges
                    );
                }
                let mut changed = accounts.clone();
                changed[index].executable = !changed[index].executable;
                assert_eq!(
                    schema.validate(&changed, &addresses),
                    Err(MetaError::ExecutableMismatch)
                );
            }
            let mut swapped = accounts.clone();
            swapped.swap(0, 1);
            assert_eq!(
                schema.validate(&swapped, &addresses),
                Err(MetaError::AddressMismatch)
            );
            let mut extra = accounts.clone();
            let mut extra_addresses = addresses.clone();
            extra.push(AccountMetaView {
                address: [200; 32],
                privileges: READ_ONLY,
                executable: false,
            });
            extra_addresses.push([200; 32]);
            if schema.remaining == RemainingAccounts::None {
                assert_eq!(
                    schema.validate(&extra, &extra_addresses),
                    Err(MetaError::AccountCount)
                );
            }
        }
    }

    #[test]
    fn swap_suffixes_require_writable_unique_non_executable_pages() {
        for instruction in engine_instructions().into_iter().filter(|instruction| {
            matches!(
                instruction,
                EngineInstruction::Buy { .. } | EngineInstruction::Sell { .. }
            )
        }) {
            let schema = instruction.account_schema();
            let (mut accounts, mut addresses) = fixture(schema);
            accounts.push(AccountMetaView {
                address: [100; 32],
                privileges: WRITABLE,
                executable: false,
            });
            addresses.push([100; 32]);
            assert_eq!(schema.validate(&accounts, &addresses), Ok(()));
            let index = accounts.len() - 1;
            accounts[index].privileges = READ_ONLY;
            assert_eq!(
                schema.validate(&accounts, &addresses),
                Err(MetaError::Privileges(PrivilegeError::PrivilegeMismatch))
            );
            accounts[index].privileges = WRITABLE;
            accounts[index].executable = true;
            assert_eq!(
                schema.validate(&accounts, &addresses),
                Err(MetaError::ExecutableMismatch)
            );
            accounts[index].executable = false;
            accounts.push(accounts[index]);
            addresses.push(addresses[index]);
            assert_eq!(
                schema.validate(&accounts, &addresses),
                Err(MetaError::Privileges(PrivilegeError::ForbiddenAlias))
            );
        }
    }

    fn page(page_index: u32) -> PubkeyBytes {
        EnginePda::BinArray {
            sovereign: &[2; 32],
            page_index,
        }
        .derive(&[1; 32])
        .unwrap()
        .address
    }

    #[test]
    fn canonical_pages_start_at_active_page_and_follow_swap_direction() {
        let buy = RemainingAccounts::BuyBinPages;
        let sell = RemainingAccounts::SellBinPages;
        assert_eq!(
            validate_bin_page_addresses(buy, &[page(2), page(3), page(4)], &[1; 32], &[2; 32], 257),
            Ok(())
        );
        assert_eq!(
            validate_bin_page_addresses(
                sell,
                &[page(2), page(1), page(0)],
                &[1; 32],
                &[2; 32],
                257
            ),
            Ok(())
        );
        assert_eq!(
            validate_bin_page_addresses(buy, &[page(48)], &[1; 32], &[2; 32], 6_249),
            Ok(())
        );
        assert_eq!(
            validate_bin_page_addresses(buy, &[], &[1; 32], &[2; 32], 0),
            Ok(())
        );
        for pages in [
            alloc::vec![page(3)],
            alloc::vec![page(2), page(4)],
            alloc::vec![page(2), page(2)],
            alloc::vec![page(2), page(1)],
        ] {
            assert_eq!(
                validate_bin_page_addresses(buy, &pages, &[1; 32], &[2; 32], 257),
                Err(MetaError::InvalidBinPages)
            );
        }
        assert_eq!(
            validate_bin_page_addresses(buy, &[page(48), page(49)], &[1; 32], &[2; 32], 6_249),
            Err(MetaError::InvalidBinPages)
        );
        assert_eq!(
            validate_bin_page_addresses(sell, &[page(0), page(1)], &[1; 32], &[2; 32], 0),
            Err(MetaError::InvalidBinPages)
        );
        assert_eq!(
            validate_bin_page_addresses(buy, &[page(0)], &[9; 32], &[2; 32], 0),
            Err(MetaError::InvalidBinPages)
        );
        assert_eq!(
            validate_bin_page_addresses(buy, &[page(0)], &[1; 32], &[9; 32], 0),
            Err(MetaError::InvalidBinPages)
        );
        assert_eq!(
            validate_bin_page_addresses(buy, &[], &[1; 32], &[2; 32], 6_250),
            Err(MetaError::InvalidBinPages)
        );
        assert_eq!(
            validate_bin_page_addresses(
                RemainingAccounts::VerifierProof,
                &[],
                &[1; 32],
                &[2; 32],
                0
            ),
            Err(MetaError::InvalidBinPages)
        );
        assert_eq!(
            validate_bin_page_addresses(buy, &[page(0); 50], &[1; 32], &[2; 32], 0),
            Err(MetaError::InvalidBinPages)
        );
    }
}
