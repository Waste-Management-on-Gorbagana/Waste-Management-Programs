extern crate std;

use super::*;
#[cfg(feature = "approval-sbf-fixture")]
use crate::approval::tests::dumpster as registry;
#[cfg(any(feature = "approval-sbf-fixture", feature = "production-lifecycle"))]
use crate::approval::tests::dumpster::bytes;
#[cfg(any(feature = "approval-sbf-fixture", feature = "production-lifecycle"))]
use crate::approval::tests::dumpster::{stored, write_new};
#[cfg(any(feature = "approval-sbf-fixture", feature = "production-lifecycle"))]
use alloc::string::ToString;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
#[cfg(any(feature = "approval-sbf-fixture", feature = "production-lifecycle"))]
use solana_instruction::Instruction;
#[cfg(any(feature = "approval-sbf-fixture", feature = "production-lifecycle"))]
use solana_program_error::ProgramError;
use solana_sysvar::rent::Rent;
use sovereign_protocol_abi::instructions::CoordinatorOwnerCloseInstruction;
use sovereign_protocol_abi::{
    events::{OwnerSovereignClosedV1, OwnerSovereignFinalizedV1, OwnerSovereignPageClosedV1},
    instructions::{CoordinatorOwnerFinalCleanupInstruction, CoordinatorOwnerPageCloseInstruction},
};
#[cfg(any(feature = "approval-sbf-fixture", feature = "production-lifecycle"))]
use spl_token_2022::extension::{
    transfer_fee::{TransferFeeAmount, TransferFeeConfig},
    BaseStateWithExtensions, BaseStateWithExtensionsMut, ExtensionType, StateWithExtensions,
    StateWithExtensionsMut,
};
use std::{fs, path::Path};

#[cfg(any(feature = "approval-sbf-fixture", feature = "production-lifecycle"))]
struct LifecycleBackend {
    ids: crate::dispatch::ProgramIds,
    clock: Clock,
    stage: &'static str,
    returned: Option<(Pubkey, Vec<u8>)>,
    event: Option<Vec<u8>>,
}

#[cfg(any(feature = "approval-sbf-fixture", feature = "production-lifecycle"))]
fn close_account(
    account: &AccountInfo<'_>,
    recipient: &AccountInfo<'_>,
    _owner: &Pubkey,
) -> Result<(), RuntimeError> {
    let balance = recipient
        .lamports()
        .checked_add(account.lamports())
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    **recipient
        .try_borrow_mut_lamports()
        .map_err(RuntimeError::Program)? = balance;
    **account
        .try_borrow_mut_lamports()
        .map_err(RuntimeError::Program)? = 0;
    *account
        .try_borrow_mut_data()
        .map_err(RuntimeError::Program)? = &mut [];
    account.assign(&solana_sdk_ids::system_program::ID);
    Ok(())
}

#[cfg(any(feature = "approval-sbf-fixture", feature = "production-lifecycle"))]
fn token_cpi(
    instruction: &Instruction,
    accounts: &[AccountInfo<'_>],
    seeds: &[&[&[u8]]],
    ids: &crate::dispatch::ProgramIds,
    pool: &Pubkey,
    epoch: u64,
) -> Result<(), ProgramError> {
    if seeds.is_empty() {
        assert_eq!(accounts.len(), 3);
        let expected =
            spl_token_2022::extension::transfer_fee::instruction::harvest_withheld_tokens_to_mint(
                &instruction.program_id,
                accounts[0].key,
                &[accounts[1].key],
            )?;
        assert_eq!(*instruction, expected);
        return spl_token_2022::processor::Processor::process(
            &instruction.program_id,
            &accounts[..2],
            &instruction.data,
        );
    }
    assert_eq!(
        Pubkey::create_program_address(seeds[0], &ids.engine).unwrap(),
        *pool
    );
    match instruction.data[0] {
        12 => {
            let amount = u64::from_le_bytes(instruction.data[1..9].try_into().unwrap());
            let fee = {
                let data = accounts[1].try_borrow_data()?;
                let mint = StateWithExtensions::<spl_token_2022::state::Mint>::unpack(&data)?;
                if mint
                    .get_extension_types()?
                    .contains(&ExtensionType::TransferFeeConfig)
                {
                    mint.get_extension::<TransferFeeConfig>()?
                        .calculate_epoch_fee(epoch, amount)
                        .ok_or(ProgramError::ArithmeticOverflow)?
                } else {
                    0
                }
            };
            for (index, debit) in [(0, true), (2, false)] {
                let mut data = accounts[index].try_borrow_mut_data()?;
                let value = u64::from_le_bytes(data[64..72].try_into().unwrap());
                let updated = if debit {
                    value.checked_sub(amount)
                } else {
                    value.checked_add(
                        amount
                            .checked_sub(fee)
                            .ok_or(ProgramError::ArithmeticOverflow)?,
                    )
                }
                .ok_or(ProgramError::ArithmeticOverflow)?;
                data[64..72].copy_from_slice(&updated.to_le_bytes());
                if !debit && fee != 0 {
                    let mut state =
                        StateWithExtensionsMut::<spl_token_2022::state::Account>::unpack(
                            &mut data,
                        )?;
                    let withheld = &mut state
                        .get_extension_mut::<TransferFeeAmount>()?
                        .withheld_amount;
                    *withheld = u64::from(*withheld)
                        .checked_add(fee)
                        .ok_or(ProgramError::ArithmeticOverflow)?
                        .into();
                }
            }
        }
        9 => close_account(&accounts[0], &accounts[1], &instruction.program_id)
            .map_err(|_| ProgramError::InvalidAccountData)?,
        other => panic!("unexpected token instruction {other}"),
    }
    Ok(())
}

#[cfg(any(feature = "approval-sbf-fixture", feature = "production-lifecycle"))]
impl crate::cpi::CpiBackend for LifecycleBackend {
    fn current_slot(&mut self) -> Result<u64, RuntimeError> {
        Ok(self.clock.slot)
    }

    fn set_return_data(&mut self, data: &[u8]) {
        self.returned = Some((self.ids.coordinator, data.to_vec()));
    }

    fn invoke_signed(
        &mut self,
        instruction: &Instruction,
        infos: &[AccountInfo<'_>],
        seeds: &[&[&[u8]]],
    ) -> Result<(), ProgramError> {
        if instruction.program_id == self.ids.coordinator {
            assert_eq!(
                Pubkey::create_program_address(seeds[0], &self.ids.coordinator).unwrap(),
                *infos[0].key
            );
            let mut authority = infos[0].clone();
            authority.is_signer = true;
            crate::dispatch::process_coordinator(
                &self.ids.coordinator,
                &self.ids,
                &[authority],
                &instruction.data,
            )
            .map_err(|_| ProgramError::InvalidAccountData)?;
            self.event = Some(instruction.data.clone());
            return Ok(());
        }
        assert_eq!(instruction.program_id, self.ids.engine);
        assert_eq!(
            Pubkey::create_program_address(seeds[0], &self.ids.coordinator).unwrap(),
            *infos[1].key
        );
        let child: Vec<_> = infos
            .iter()
            .zip(&instruction.accounts)
            .map(|(account, meta)| {
                assert_eq!(account.key, &meta.pubkey);
                let mut account = account.clone();
                account.is_signer = meta.is_signer;
                account.is_writable = meta.is_writable;
                account
            })
            .collect();
        let mut returned = None;
        match self.stage {
            "owner-close" => {
                let _drained = crate::owner_close::execute_engine_owner_drain_with(
                    &self.ids.engine,
                    &self.ids,
                    &child,
                    &instruction.data,
                    || Ok((Rent::default(), self.clock.clone())),
                    |ix, accounts, seeds| {
                        token_cpi(
                            ix,
                            accounts,
                            seeds,
                            &self.ids,
                            child[2].key,
                            self.clock.epoch,
                        )
                    },
                    |data| returned = Some(data.to_vec()),
                )
                .map_err(|_| ProgramError::InvalidAccountData)?;
            }
            "owner-page-close" => {
                crate::owner_page_cleanup::execute_engine_owner_page_close_with(
                    &self.ids.engine,
                    &self.ids,
                    &child,
                    &instruction.data,
                    close_account,
                    |data| returned = Some(data.to_vec()),
                )
                .map_err(|_| ProgramError::InvalidAccountData)?;
            }
            "owner-final-cleanup" => {
                crate::owner_final_cleanup::execute_engine_owner_final_cleanup_with(
                    &self.ids.engine,
                    &self.ids,
                    &child,
                    &instruction.data,
                    || Ok((Rent::default(), self.clock.clone())),
                    |ix, accounts, seeds| {
                        token_cpi(
                            ix,
                            accounts,
                            seeds,
                            &self.ids,
                            child[3].key,
                            self.clock.epoch,
                        )
                    },
                    close_account,
                    |data| returned = Some(data.to_vec()),
                )
                .map_err(|_| ProgramError::InvalidAccountData)?;
            }
            _ => unreachable!(),
        }
        self.returned = Some((self.ids.engine, returned.unwrap()));
        Ok(())
    }

    fn get_return_data(&mut self) -> Option<(Pubkey, Vec<u8>)> {
        self.returned.clone()
    }
}

#[test]
#[cfg(feature = "approval-sbf-fixture")]
#[ignore = "replays saved isolated owner lifecycle receipts"]
fn verify_validator_owner_lifecycle_receipts() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let fixture: Value =
        serde_json::from_slice(&fs::read(directory.join("owner-claim-journey.json")).unwrap())
            .unwrap();
    let summary: Value = serde_json::from_slice(
        &fs::read(
            directory
                .join("runtime-smoke")
                .join("owner-lifecycle-journey-summary.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(summary["fullLifecyclePassed"], true);
    let mut keys: Vec<Pubkey> = fixture["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| key.as_str().unwrap().parse().unwrap())
        .collect();
    assert_eq!(keys.len(), 29);
    let destination = sovereign_protocol_abi::pda::associated_token_address(
        &keys[0].to_bytes(),
        &keys[9].to_bytes(),
        &keys[10].to_bytes(),
    )
    .unwrap();
    keys.push(Pubkey::new_from_array(destination.address));
    let ids = registry::ids();
    let mut verified = Vec::new();
    for (stage, roles, writable) in [
        (
            "owner-close",
            vec![0, 19, 21, 23, 24, 9, 29, 26, 27, 10, 17, 15, 16],
            7,
        ),
        (
            "owner-page-close",
            vec![0, 19, 21, 22, 0, 23, 24, 9, 26, 27, 17, 15, 16],
            5,
        ),
        (
            "owner-final-cleanup",
            vec![0, 19, 20, 21, 23, 24, 9, 29, 26, 27, 10, 17, 0, 0, 15, 16],
            10,
        ),
    ] {
        for rollback in [true, false] {
            let name = if rollback {
                alloc::format!("{stage}-rollback")
            } else {
                stage.to_string()
            };
            let receipt: Value = serde_json::from_slice(
                &fs::read(
                    directory
                        .join("runtime-smoke")
                        .join(alloc::format!("{name}.json")),
                )
                .unwrap(),
            )
            .unwrap();
            assert_eq!(receipt["name"], name);
            assert_eq!(receipt["candidate"], summary["candidate"]);
            assert_eq!(
                receipt["error"],
                if rollback {
                    json!({"InstructionError":[3,"InvalidInstructionData"]})
                } else {
                    Value::Null
                }
            );
            assert_eq!(receipt["before"].as_array().unwrap().len(), keys.len());
            assert_eq!(receipt["after"].as_array().unwrap().len(), keys.len());
            let event_bytes = bytes(&receipt["eventData"]);
            let header = match stage {
                "owner-close" => {
                    OwnerSovereignClosedV1::decode_cpi(&event_bytes)
                        .unwrap()
                        .header
                }
                "owner-page-close" => {
                    OwnerSovereignPageClosedV1::decode_cpi(&event_bytes)
                        .unwrap()
                        .header
                }
                _ => {
                    OwnerSovereignFinalizedV1::decode_cpi(&event_bytes)
                        .unwrap()
                        .header
                }
            };
            assert_eq!(header.slot, receipt["slot"].as_u64().unwrap());
            let clock = Clock {
                slot: header.slot,
                unix_timestamp: header.unix_timestamp,
                epoch: 0,
                ..clock()
            };
            let world: Vec<_> = keys
                .iter()
                .zip(receipt["before"].as_array().unwrap())
                .map(|(key, state)| {
                    crate::approval::tests::account(
                        *key,
                        state["owner"].as_str().unwrap().parse().unwrap(),
                        state["lamports"].as_u64().unwrap(),
                        bytes(&state["data"]),
                        state["executable"].as_bool().unwrap(),
                    )
                })
                .collect();
            assert_eq!(world.len(), keys.len());
            **world[0].try_borrow_mut_lamports().unwrap() -= receipt["fee"].as_u64().unwrap();
            let fee_only: Vec<_> = world.iter().map(stored).collect();
            let infos: Vec<_> = roles
                .iter()
                .enumerate()
                .map(|(index, role)| {
                    let mut info = world[*role].clone();
                    info.is_signer = *role == 0;
                    info.is_writable = index < writable || *role == 0;
                    info
                })
                .collect();
            let mut backend = LifecycleBackend {
                ids,
                clock: clock.clone(),
                stage,
                returned: None,
                event: None,
            };
            match stage {
                "owner-close" => {
                    crate::owner_close::execute_coordinator_owner_close_with(
                        &ids.coordinator,
                        &ids,
                        &infos,
                        &CoordinatorOwnerCloseInstruction::CloseOwnerSovereignV1 {}
                            .encode()
                            .unwrap(),
                        || Ok((Rent::default(), clock)),
                        &mut backend,
                    )
                    .unwrap();
                }
                "owner-page-close" => {
                    crate::owner_page_cleanup::execute_coordinator_owner_page_close_with(
                        &ids.coordinator,
                        &ids,
                        &infos,
                        &CoordinatorOwnerPageCloseInstruction::CloseOwnerBinArrayV1 {
                            page_index: 0,
                        }
                        .encode()
                        .unwrap(),
                        || Ok(clock),
                        &mut backend,
                    )
                    .unwrap();
                }
                _ => {
                    crate::owner_final_cleanup::execute_coordinator_owner_final_cleanup_with(
                        &ids.coordinator,
                        &ids,
                        &infos,
                        &CoordinatorOwnerFinalCleanupInstruction::FinalizeOwnerSovereignV1 {}
                            .encode()
                            .unwrap(),
                        || Ok((Rent::default(), clock)),
                        &mut backend,
                        close_account,
                    )
                    .unwrap();
                }
            }
            assert_eq!(backend.event.unwrap(), event_bytes);
            let (producer, returned) = backend.returned.unwrap();
            assert_eq!(producer, ids.engine);
            let expected_return = receipt["engineReturn"]
                .as_str()
                .unwrap()
                .rsplit(' ')
                .next()
                .unwrap();
            assert_eq!(STANDARD.encode(returned), expected_return);
            let actual: Vec<_> = if rollback {
                fee_only
            } else {
                world.iter().map(stored).collect()
            };
            assert_eq!(json!(actual), receipt["after"], "{name}");
            verified.push(name);
        }
    }
    assert_eq!(
        summary["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|result| result["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        verified
            .iter()
            .map(|name| name.as_str())
            .collect::<Vec<_>>()
    );
    write_new(
        &directory
            .join("runtime-smoke")
            .join("owner-lifecycle-native-oracle.json"),
        &json!({"verified":verified, "complete":true, "profile":fixture["profile"].as_str().unwrap_or("recorded"), "tokenTransfer":"mocked using mint epoch fee", "withheldHarvest":"token processor"}),
    );
}

#[cfg(feature = "production-lifecycle")]
#[test]
#[ignore = "replays saved isolated real owner lifecycle receipts"]
fn verify_validator_real_owner_lifecycle_receipts() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let setup: Value = serde_json::from_slice(
        &fs::read(directory.join("runtime-smoke/real-owner-lifecycle-setup.json")).unwrap(),
    )
    .unwrap();
    let summary: Value = serde_json::from_slice(
        &fs::read(
            directory
                .join("runtime-smoke")
                .join("owner-lifecycle-journey-summary.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let fixture: Value =
        serde_json::from_slice(&fs::read(directory.join("real-owner-claim-journey.json")).unwrap())
            .unwrap();
    assert_eq!(summary["fullLifecyclePassed"], false);
    let keys: Vec<Pubkey> = setup["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| key.as_str().unwrap().parse().unwrap())
        .collect();
    assert_eq!(keys.len(), 32);
    let ids = crate::dispatch::ProgramIds {
        coordinator: Pubkey::from_str_const(env!("SOVEREIGN_COORDINATOR_PROGRAM_ID")),
        engine: Pubkey::from_str_const(env!("SOVEREIGN_ENGINE_PROGRAM_ID")),
    };
    let mut verified = Vec::new();
    for (stage, page_index, roles, writable) in [
        (
            "owner-close",
            None,
            vec![0, 19, 21, 23, 24, 9, 29, 26, 27, 10, 17, 15, 16],
            7,
        ),
        (
            "owner-page-2-close",
            Some(2),
            vec![0, 19, 21, 31, 0, 23, 24, 9, 26, 27, 17, 15, 16],
            5,
        ),
        (
            "owner-page-1-close",
            Some(1),
            vec![0, 19, 21, 30, 0, 23, 24, 9, 26, 27, 17, 15, 16],
            5,
        ),
        (
            "owner-page-0-close",
            Some(0),
            vec![0, 19, 21, 22, 0, 23, 24, 9, 26, 27, 17, 15, 16],
            5,
        ),
        (
            "owner-final-cleanup",
            None,
            vec![0, 19, 20, 21, 23, 24, 9, 29, 26, 27, 10, 17, 0, 0, 15, 16],
            10,
        ),
    ] {
        for rollback in [true, false] {
            let name = if rollback {
                alloc::format!("{stage}-rollback")
            } else {
                stage.to_string()
            };
            let receipt: Value = serde_json::from_slice(
                &fs::read(
                    directory
                        .join("runtime-smoke")
                        .join(alloc::format!("{name}.json")),
                )
                .unwrap(),
            )
            .unwrap();
            assert_eq!(receipt["name"], name);
            assert_eq!(receipt["candidate"], summary["candidate"]);
            assert_eq!(
                receipt["error"],
                if rollback {
                    json!({"InstructionError":[3,"InvalidInstructionData"]})
                } else {
                    Value::Null
                }
            );
            assert_eq!(receipt["before"].as_array().unwrap().len(), keys.len());
            assert_eq!(receipt["after"].as_array().unwrap().len(), keys.len());
            let event_bytes = bytes(&receipt["eventData"]);
            let header = match stage {
                "owner-close" => {
                    OwnerSovereignClosedV1::decode_cpi(&event_bytes)
                        .unwrap()
                        .header
                }
                "owner-page-2-close" | "owner-page-1-close" | "owner-page-0-close" => {
                    OwnerSovereignPageClosedV1::decode_cpi(&event_bytes)
                        .unwrap()
                        .header
                }
                _ => {
                    OwnerSovereignFinalizedV1::decode_cpi(&event_bytes)
                        .unwrap()
                        .header
                }
            };
            assert_eq!(header.slot, receipt["slot"].as_u64().unwrap());
            let clock = Clock {
                slot: header.slot,
                unix_timestamp: header.unix_timestamp,
                epoch: fixture["epoch"].as_u64().unwrap(),
                ..clock()
            };
            let world: Vec<_> = keys
                .iter()
                .zip(receipt["before"].as_array().unwrap())
                .map(|(key, state)| {
                    crate::approval::tests::account(
                        *key,
                        state["owner"].as_str().unwrap().parse().unwrap(),
                        state["lamports"].as_u64().unwrap(),
                        bytes(&state["data"]),
                        state["executable"].as_bool().unwrap(),
                    )
                })
                .collect();
            **world[0].try_borrow_mut_lamports().unwrap() -= receipt["fee"].as_u64().unwrap();
            let fee_only: Vec<_> = world.iter().map(stored).collect();
            let infos: Vec<_> = roles
                .iter()
                .enumerate()
                .map(|(index, role)| {
                    let mut info = world[*role].clone();
                    info.is_signer = *role == 0;
                    info.is_writable = index < writable || *role == 0;
                    info
                })
                .collect();
            let mut backend = LifecycleBackend {
                ids,
                clock: clock.clone(),
                stage: if stage.starts_with("owner-page-") {
                    "owner-page-close"
                } else {
                    stage
                },
                returned: None,
                event: None,
            };
            match stage {
                "owner-close" => {
                    crate::owner_close::execute_coordinator_owner_close_with(
                        &ids.coordinator,
                        &ids,
                        &infos,
                        &CoordinatorOwnerCloseInstruction::CloseOwnerSovereignV1 {}
                            .encode()
                            .unwrap(),
                        || Ok((Rent::default(), clock)),
                        &mut backend,
                    )
                    .unwrap();
                }
                "owner-page-2-close" | "owner-page-1-close" | "owner-page-0-close" => {
                    crate::owner_page_cleanup::execute_coordinator_owner_page_close_with(
                        &ids.coordinator,
                        &ids,
                        &infos,
                        &CoordinatorOwnerPageCloseInstruction::CloseOwnerBinArrayV1 {
                            page_index: page_index.unwrap(),
                        }
                        .encode()
                        .unwrap(),
                        || Ok(clock),
                        &mut backend,
                    )
                    .unwrap();
                }
                _ => {
                    crate::owner_final_cleanup::execute_coordinator_owner_final_cleanup_with(
                        &ids.coordinator,
                        &ids,
                        &infos,
                        &CoordinatorOwnerFinalCleanupInstruction::FinalizeOwnerSovereignV1 {}
                            .encode()
                            .unwrap(),
                        || Ok((Rent::default(), clock)),
                        &mut backend,
                        close_account,
                    )
                    .unwrap();
                }
            }
            assert_eq!(backend.event.unwrap(), event_bytes);
            let (producer, returned) = backend.returned.unwrap();
            assert_eq!(producer, ids.engine);
            let expected_return = receipt["engineReturn"]
                .as_str()
                .unwrap()
                .rsplit(' ')
                .next()
                .unwrap();
            assert_eq!(STANDARD.encode(returned), expected_return);
            let actual: Vec<_> = if rollback {
                fee_only
            } else {
                world.iter().map(stored).collect()
            };
            assert_eq!(json!(actual), receipt["after"], "{name}");
            verified.push(name);
        }
    }
    assert_eq!(
        summary["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|result| result["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        verified
            .iter()
            .map(|name| name.as_str())
            .collect::<Vec<_>>()
    );
    write_new(
        &directory
            .join("runtime-smoke")
            .join("real-owner-lifecycle-oracle.json"),
        &json!({"verified":verified, "complete":true, "profile":fixture["profile"].as_str().unwrap_or("recorded"), "tokenTransfer":"mocked using mint epoch fee", "withheldHarvest":"token processor"}),
    );
}
