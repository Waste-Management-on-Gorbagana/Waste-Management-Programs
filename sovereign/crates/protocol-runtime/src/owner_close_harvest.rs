use solana_account_info::AccountInfo;
use solana_instruction::Instruction;
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use sovereign_protocol_abi::pda::TOKEN_2022_PROGRAM;
use spl_token_2022::{
    extension::{
        transfer_fee::{TransferFeeAmount, TransferFeeConfig},
        BaseStateWithExtensions, BaseStateWithExtensionsMut, StateWithExtensions,
        StateWithExtensionsMut,
    },
    state::{Account, Mint},
};

use crate::{account_snapshot::Snapshot, RuntimeError};

pub struct HarvestAccounts<'borrow, 'info> {
    pub mint: &'borrow AccountInfo<'info>,
    pub vault: &'borrow AccountInfo<'info>,
    pub token_program: &'borrow AccountInfo<'info>,
}

pub struct HarvestIdentity {
    pub mint: Pubkey,
    pub vault: Pubkey,
    pub vault_authority: Pubkey,
}

/// Harvests only the validated vault's withheld tokens. The caller must bind the
/// supplied identity to the canonical pool and reconcile its other accounts.
pub fn harvest_vault_withheld(
    accounts: HarvestAccounts<'_, '_>,
    identity: &HarvestIdentity,
) -> Result<u64, RuntimeError> {
    harvest_vault_withheld_with(accounts, identity, solana_cpi::invoke)
}

pub(crate) fn harvest_vault_withheld_with<'info>(
    accounts: HarvestAccounts<'_, 'info>,
    identity: &HarvestIdentity,
    invoke: impl FnOnce(&Instruction, &[AccountInfo<'info>]) -> Result<(), ProgramError>,
) -> Result<u64, RuntimeError> {
    let HarvestAccounts {
        mint,
        vault,
        token_program,
    } = accounts;
    if token_program.key != &TOKEN_2022_PROGRAM
        || !token_program.executable
        || mint.key != &identity.mint
        || vault.key != &identity.vault
        || mint.key == vault.key
        || mint.key == token_program.key
        || vault.key == token_program.key
        || !mint.is_writable
        || !vault.is_writable
        || mint.executable
        || vault.executable
        || vault.owner != token_program.key
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let validated = crate::mint::load_mint(mint, &identity.mint, token_program.key)?;
    let balances = crate::token_vault::decode_vault(
        &vault.try_borrow_data().map_err(RuntimeError::Program)?,
        token_program.key,
        &identity.mint,
        &identity.vault_authority,
        validated.transfer_fee_config.is_some(),
    )?;
    let withheld = balances.withheld_tokens;
    if withheld == 0 {
        return Ok(0);
    }
    if validated.transfer_fee_config.is_none() {
        return Err(RuntimeError::TokenAccountPolicy);
    }
    let expected_mint = expected_mint_after_harvest(mint, withheld)?;
    let expected_vault = {
        let snapshot = Snapshot::read(vault)?;
        let mut data = vault
            .try_borrow_data()
            .map_err(RuntimeError::Program)?
            .to_vec();
        let mut state =
            StateWithExtensionsMut::<Account>::unpack(&mut data).map_err(RuntimeError::Program)?;
        state
            .get_extension_mut::<TransferFeeAmount>()
            .map_err(RuntimeError::Program)?
            .withheld_amount = 0.into();
        snapshot.with_data(&data)
    };
    let expected_program = Snapshot::read(token_program)?;
    let instruction =
        spl_token_2022::extension::transfer_fee::instruction::harvest_withheld_tokens_to_mint(
            token_program.key,
            mint.key,
            &[vault.key],
        )
        .map_err(RuntimeError::Program)?;
    invoke(
        &instruction,
        &[mint.clone(), vault.clone(), token_program.clone()],
    )
    .map_err(RuntimeError::Program)?;
    if !expected_mint.matches(mint)?
        || !expected_vault.matches(vault)?
        || !expected_program.matches(token_program)?
    {
        return Err(RuntimeError::TransferFeeBalanceMismatch);
    }
    Ok(withheld)
}

pub(crate) fn expected_mint_after_harvest(
    mint: &AccountInfo<'_>,
    withheld: u64,
) -> Result<Snapshot, RuntimeError> {
    let snapshot = Snapshot::read(mint)?;
    let data = mint.try_borrow_data().map_err(RuntimeError::Program)?;
    let state = StateWithExtensions::<Mint>::unpack(&data).map_err(RuntimeError::Program)?;
    let field = &state
        .get_extension::<TransferFeeConfig>()
        .map_err(RuntimeError::Program)?
        .withheld_amount;
    let before = u64::from(*field);
    let after = before
        .checked_add(withheld)
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    let offset = (field as *const _ as usize)
        .checked_sub(data.as_ptr() as usize)
        .ok_or(RuntimeError::AccountRelationship)?;
    let end = offset
        .checked_add(core::mem::size_of_val(field))
        .filter(|end| *end <= data.len())
        .ok_or(RuntimeError::AccountRelationship)?;
    if &data[offset..end] != before.to_le_bytes().as_slice() {
        return Err(RuntimeError::AccountRelationship);
    }
    let hash = solana_sha256_hasher::hashv(&[&data[..offset], &after.to_le_bytes(), &data[end..]])
        .to_bytes();
    Ok(snapshot.with_digest(data.len(), hash))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{boxed::Box, vec::Vec};
    use solana_sdk_ids::bpf_loader;
    use spl_token_2022::{extension::metadata_pointer::MetadataPointer, state::AccountState};
    use spl_token_metadata_interface::state::TokenMetadata;
    use spl_type_length_value::variable_len_pack::VariableLenPack;

    fn account(key: Pubkey, owner: Pubkey, data: Vec<u8>) -> AccountInfo<'static> {
        AccountInfo::new(
            Box::leak(Box::new(key)),
            false,
            true,
            Box::leak(Box::new(1_000_000)),
            Box::leak(data.into_boxed_slice()),
            Box::leak(Box::new(owner)),
            false,
            0,
        )
    }

    fn fixture(
        withheld: u64,
        mint_withheld: u64,
        maximum_mint: bool,
    ) -> (Vec<AccountInfo<'static>>, HarvestIdentity) {
        let identity = HarvestIdentity {
            mint: Pubkey::new_from_array([11; 32]),
            vault: Pubkey::new_from_array([12; 32]),
            vault_authority: Pubkey::new_from_array([13; 32]),
        };
        let mut mint_data = if maximum_mint {
            let mut metadata = TokenMetadata {
                mint: identity.mint,
                update_authority: Some(identity.mint).try_into().unwrap(),
                ..Default::default()
            };
            metadata.name = "x".repeat(usize::from(u16::MAX) - metadata.get_packed_len().unwrap());
            crate::mint::tests::metadata_bytes(
                identity.mint,
                &metadata,
                MetadataPointer {
                    authority: None.try_into().unwrap(),
                    metadata_address: Some(identity.mint).try_into().unwrap(),
                },
                true,
            )
        } else {
            crate::mint::tests::mint_bytes(
                crate::mint::tests::base_mint(),
                Some(TransferFeeConfig::default()),
            )
        };
        let mut state = StateWithExtensionsMut::<Mint>::unpack(&mut mint_data).unwrap();
        state
            .get_extension_mut::<TransferFeeConfig>()
            .unwrap()
            .withheld_amount = mint_withheld.into();
        let vault_data = crate::token_vault::tests::account_bytes(
            Account {
                mint: identity.mint,
                owner: identity.vault_authority,
                amount: 100,
                delegate: None.into(),
                state: AccountState::Initialized,
                is_native: None.into(),
                delegated_amount: 0,
                close_authority: None.into(),
            },
            true,
            Some(withheld),
        );
        let mint = account(identity.mint, TOKEN_2022_PROGRAM, mint_data);
        let vault = account(identity.vault, TOKEN_2022_PROGRAM, vault_data);
        let mut program = account(TOKEN_2022_PROGRAM, bpf_loader::ID, Vec::new());
        program.is_writable = false;
        program.executable = true;
        (alloc::vec![mint, vault, program], identity)
    }

    fn accounts<'a>(infos: &'a [AccountInfo<'static>]) -> HarvestAccounts<'a, 'static> {
        HarvestAccounts {
            mint: &infos[0],
            vault: &infos[1],
            token_program: &infos[2],
        }
    }

    #[test]
    fn harvest_reconciles_real_token_processor_including_maximum_mint() {
        for maximum in [false, true] {
            let (infos, identity) = fixture(11, 7, maximum);
            let mint_length = infos[0].data_len();
            if maximum {
                assert!(mint_length > 65_000);
            }
            let harvested =
                harvest_vault_withheld_with(accounts(&infos), &identity, |ix, inner| {
                    assert_eq!(ix.accounts.len(), 2);
                    assert_eq!(inner.len(), 3);
                    spl_token_2022::processor::Processor::process(
                        &ix.program_id,
                        &inner[..2],
                        &ix.data,
                    )
                })
                .unwrap();
            assert_eq!(harvested, 11);
            assert_eq!(infos[0].data_len(), mint_length);
            let mint =
                crate::mint::load_mint(&infos[0], &identity.mint, &TOKEN_2022_PROGRAM).unwrap();
            assert_eq!(
                u64::from(mint.transfer_fee_config.unwrap().withheld_amount),
                18
            );
            let balances = crate::token_vault::decode_vault(
                &infos[1].try_borrow_data().unwrap(),
                &TOKEN_2022_PROGRAM,
                &identity.mint,
                &identity.vault_authority,
                true,
            )
            .unwrap();
            assert_eq!(
                (balances.spendable_tokens, balances.withheld_tokens),
                (100, 0)
            );
            assert_eq!(
                harvest_vault_withheld_with(accounts(&infos), &identity, |_, _| {
                    panic!("empty vault must not invoke token program")
                }),
                Ok(0)
            );
        }
    }

    #[test]
    fn harvest_rejects_skipped_cpi_overflow_and_account_substitution() {
        let (infos, identity) = fixture(11, 7, false);
        assert_eq!(
            harvest_vault_withheld_with(accounts(&infos), &identity, |_, _| Ok(())),
            Err(RuntimeError::TransferFeeBalanceMismatch)
        );
        assert_eq!(
            harvest_vault_withheld_with(accounts(&infos), &identity, |_, _| {
                Err(ProgramError::InvalidInstructionData)
            }),
            Err(RuntimeError::Program(ProgramError::InvalidInstructionData))
        );
        let mut wrong = HarvestIdentity { ..identity };
        wrong.vault_authority = Pubkey::new_from_array([99; 32]);
        assert!(
            harvest_vault_withheld_with(accounts(&infos), &wrong, |_, _| {
                panic!("invalid authority must not invoke token program")
            })
            .is_err()
        );
        let (overflow, identity) = fixture(1, u64::MAX, false);
        assert_eq!(
            harvest_vault_withheld_with(accounts(&overflow), &identity, |_, _| {
                panic!("overflow must not invoke token program")
            }),
            Err(RuntimeError::Program(ProgramError::ArithmeticOverflow))
        );
    }

    #[test]
    fn harvest_rejects_unexpected_cpi_changes() {
        for corrupt_mint in [false, true] {
            let (infos, identity) = fixture(11, 7, true);
            let result = harvest_vault_withheld_with(accounts(&infos), &identity, |ix, inner| {
                spl_token_2022::processor::Processor::process(
                    &ix.program_id,
                    &inner[..2],
                    &ix.data,
                )?;
                let info = if corrupt_mint { &inner[0] } else { &inner[1] };
                let mut data = info.try_borrow_mut_data()?;
                let index = if corrupt_mint { data.len() - 1 } else { 64 };
                data[index] ^= 1;
                Ok(())
            });
            assert_eq!(result, Err(RuntimeError::TransferFeeBalanceMismatch));
        }
    }
}
