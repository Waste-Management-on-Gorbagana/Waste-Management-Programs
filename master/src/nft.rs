use mpl_token_metadata::{
    accounts::{MasterEdition, Metadata},
    instructions::{
        BurnV1Builder, CreateV1Builder, DelegateStandardV1Builder, LockV1Builder, MintV1Builder,
        TransferV1Builder, UnlockV1Builder,
    },
    types::{Key, PrintSupply, TokenStandard},
};
use solana_account_info::AccountInfo;
use solana_instruction::Instruction;
use solana_program_error::{ProgramError, ProgramResult};
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use solana_sdk_ids::{system_program, sysvar};
use spl_token::state::{Account as TokenAccount, AccountState, Mint};

pub(crate) const ID: Pubkey = mpl_token_metadata::ID;
pub(crate) fn token_address(mint: &Pubkey, owner: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[owner.as_ref(), spl_token::ID.as_ref(), mint.as_ref()],
        &crate::treasury::ASSOCIATED_TOKEN,
    )
    .0
}

pub(crate) fn verify_token(
    account: &AccountInfo<'_>,
    owner: Option<&Pubkey>,
    authority: &Pubkey,
) -> Result<Pubkey, ProgramError> {
    verify_token_state(account, owner, authority, AccountState::Frozen)
}

pub(crate) fn verify_unlocked(
    account: &AccountInfo<'_>,
    owner: &Pubkey,
    authority: &Pubkey,
) -> ProgramResult {
    verify_token_state(account, Some(owner), authority, AccountState::Initialized).map(|_| ())
}

fn verify_token_state(
    account: &AccountInfo<'_>,
    owner: Option<&Pubkey>,
    authority: &Pubkey,
    state: AccountState,
) -> Result<Pubkey, ProgramError> {
    if account.owner != &spl_token::ID || account.executable {
        return Err(ProgramError::InvalidAccountData);
    }
    let token = TokenAccount::unpack(&account.try_borrow_data()?)?;
    if owner.is_some_and(|owner| token.owner != *owner)
        || account.key != &token_address(&token.mint, &token.owner)
        || token.amount != 1
        || token.state != state
        || token.delegate != solana_program_option::COption::Some(*authority)
        || token.delegated_amount != 1
        || token.close_authority.is_some()
        || token.is_native.is_some()
    {
        return Err(ProgramError::InvalidAccountData);
    }
    Ok(token.owner)
}

#[derive(Clone, Copy)]
pub(crate) struct NftAccounts<'a, 'info> {
    pub mint: &'a AccountInfo<'info>,
    pub token: &'a AccountInfo<'info>,
    pub metadata: &'a AccountInfo<'info>,
    pub edition: &'a AccountInfo<'info>,
    pub program: &'a AccountInfo<'info>,
    pub associated: &'a AccountInfo<'info>,
    pub instructions: &'a AccountInfo<'info>,
}

impl NftAccounts<'_, '_> {
    pub fn validate(&self, mint: &Pubkey, owner: &Pubkey) -> ProgramResult {
        if self.mint.key != mint
            || self.token.key != &token_address(mint, owner)
            || self.metadata.key != &Metadata::find_pda(mint).0
            || self.edition.key != &MasterEdition::find_pda(mint).0
            || self.program.key != &ID
            || !self.program.executable
            || self.associated.key != &crate::treasury::ASSOCIATED_TOKEN
            || !self.associated.executable
            || self.instructions.key != &sysvar::instructions::ID
            || self.instructions.executable
            || [self.mint, self.token, self.metadata, self.edition]
                .iter()
                .any(|account| account.executable || !account.is_writable)
        {
            return Err(ProgramError::InvalidAccountData);
        }
        Ok(())
    }

    pub fn verify_mint(&self, authority: &Pubkey, supply: u64) -> ProgramResult {
        if self.mint.owner != &spl_token::ID {
            return Err(ProgramError::InvalidAccountData);
        }
        let mint = Mint::unpack(&self.mint.try_borrow_data()?)?;
        if mint.supply != supply
            || mint.decimals != 0
            || mint.mint_authority != solana_program_option::COption::Some(*self.edition.key)
            || mint.freeze_authority != solana_program_option::COption::Some(*self.edition.key)
        {
            return Err(ProgramError::InvalidAccountData);
        }
        if supply == 1 {
            if self.metadata.owner != &ID || self.edition.owner != &ID {
                return Err(ProgramError::InvalidAccountData);
            }
            let metadata = Metadata::from_bytes(&self.metadata.try_borrow_data()?)?;
            let edition = MasterEdition::from_bytes(&self.edition.try_borrow_data()?)?;
            if metadata.key != Key::MetadataV1
                || metadata.mint != *self.mint.key
                || metadata.update_authority != *authority
                || metadata.token_standard != Some(TokenStandard::NonFungible)
                || metadata.collection.is_some()
                || metadata.uses.is_some()
                || metadata.programmable_config.is_some()
                || edition.key != Key::MasterEditionV2
                || edition.supply != 0
                || edition.max_supply != Some(0)
            {
                return Err(ProgramError::InvalidAccountData);
            }
        }
        Ok(())
    }

    pub fn create(&self, owner: &Pubkey, authority: &Pubkey, nonce: u64) -> [Instruction; 2] {
        [
            CreateV1Builder::new()
                .metadata(*self.metadata.key)
                .master_edition(Some(*self.edition.key))
                .mint(*self.mint.key, true)
                .authority(*authority)
                .payer(*owner)
                .update_authority(*authority, true)
                .spl_token_program(Some(spl_token::ID))
                .name(format!("WM Business Fixture {nonce}"))
                .uri("urn:wm:business-fixture".to_owned())
                .seller_fee_basis_points(0)
                .token_standard(TokenStandard::NonFungible)
                .print_supply(PrintSupply::Zero)
                .instruction(),
            MintV1Builder::new()
                .token(*self.token.key)
                .token_owner(Some(*owner))
                .metadata(*self.metadata.key)
                .master_edition(Some(*self.edition.key))
                .mint(*self.mint.key)
                .authority(*authority)
                .payer(*owner)
                .amount(1)
                .instruction(),
        ]
    }

    pub fn delegate(&self, owner: &Pubkey, authority: &Pubkey, payer: &Pubkey) -> Instruction {
        DelegateStandardV1Builder::new()
            .delegate(*authority)
            .metadata(*self.metadata.key)
            .master_edition(Some(*self.edition.key))
            .mint(*self.mint.key)
            .token(*self.token.key)
            .authority(*owner)
            .payer(*payer)
            .spl_token_program(Some(spl_token::ID))
            .amount(1)
            .instruction()
    }

    pub fn lock(&self, owner: &Pubkey, authority: &Pubkey, payer: &Pubkey) -> Instruction {
        LockV1Builder::new()
            .authority(*authority)
            .token_owner(Some(*owner))
            .token(*self.token.key)
            .mint(*self.mint.key)
            .metadata(*self.metadata.key)
            .edition(Some(*self.edition.key))
            .payer(*payer)
            .spl_token_program(Some(spl_token::ID))
            .instruction()
    }

    pub fn unlock(&self, owner: &Pubkey, authority: &Pubkey, payer: &Pubkey) -> Instruction {
        UnlockV1Builder::new()
            .authority(*authority)
            .token_owner(Some(*owner))
            .token(*self.token.key)
            .mint(*self.mint.key)
            .metadata(*self.metadata.key)
            .edition(Some(*self.edition.key))
            .payer(*payer)
            .spl_token_program(Some(spl_token::ID))
            .instruction()
    }

    pub fn transfer(&self, owner: &Pubkey, authority: &Pubkey, recipient: &Pubkey) -> Instruction {
        TransferV1Builder::new()
            .token(*self.token.key)
            .token_owner(*owner)
            .destination_token(token_address(self.mint.key, recipient))
            .destination_owner(*recipient)
            .mint(*self.mint.key)
            .metadata(*self.metadata.key)
            .edition(Some(*self.edition.key))
            .authority(*authority)
            .payer(*owner)
            .amount(1)
            .instruction()
    }

    pub fn burn(&self, owner: &Pubkey) -> Instruction {
        BurnV1Builder::new()
            .authority(*owner)
            .metadata(*self.metadata.key)
            .edition(Some(*self.edition.key))
            .mint(*self.mint.key)
            .token(*self.token.key)
            .system_program(system_program::ID)
            .amount(1)
            .instruction()
    }
}
