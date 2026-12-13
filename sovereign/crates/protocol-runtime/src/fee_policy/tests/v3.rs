use super::*;
use crate::sovereign_account::tests::v3_fixture;

fn install_maximum_metadata(account: &AccountInfo<'_>) {
    use spl_token_2022::{
        extension::{
            metadata_pointer::MetadataPointer, transfer_fee::TransferFeeConfig,
            BaseStateWithExtensions, BaseStateWithExtensionsMut, StateWithExtensions,
            StateWithExtensionsMut,
        },
        state::Mint,
    };
    use spl_token_metadata_interface::state::TokenMetadata;
    use spl_type_length_value::variable_len_pack::VariableLenPack;
    let original = bytes(account);
    let original = StateWithExtensions::<Mint>::unpack(&original).unwrap();
    let mint = *account.key;
    let mut metadata = TokenMetadata {
        mint,
        update_authority: Some(mint).try_into().unwrap(),
        ..Default::default()
    };
    metadata.name = "x".repeat(usize::from(u16::MAX) - metadata.get_packed_len().unwrap());
    let mut data = crate::mint::tests::metadata_bytes(
        mint,
        &metadata,
        MetadataPointer {
            authority: Some(mint).try_into().unwrap(),
            metadata_address: None.try_into().unwrap(),
        },
        true,
    );
    let mut state = StateWithExtensionsMut::<Mint>::unpack(&mut data).unwrap();
    state.base = original.base;
    state.pack_base();
    *state.get_extension_mut::<TransferFeeConfig>().unwrap() =
        *original.get_extension::<TransferFeeConfig>().unwrap();
    assert_eq!(data.len(), 65_885);
    **account.try_borrow_mut_lamports().unwrap() =
        solana_sysvar::rent::Rent::default().minimum_balance(data.len());
    *account.try_borrow_mut_data().unwrap() = alloc::boxed::Box::leak(data.into_boxed_slice());
}

#[test]
fn bounded_mint_snapshot_matches_owned_drift_oracle() {
    let key = Pubkey::new_from_array([91; 32]);
    let owner = sovereign_protocol_abi::pda::TOKEN_2022_PROGRAM;
    for length in [82, 350, 65_885] {
        let mut data = vec![7; length];
        let mut lamports = 10;
        let account = AccountInfo::new(
            &key,
            false,
            false,
            &mut lamports,
            &mut data,
            &owner,
            false,
            0,
        );
        let owned = ExpectedPolicyAccount::capture(&account).unwrap();
        let bounded = ExpectedPolicyAccount::capture_with_mint(&account, &key).unwrap();
        let retained =
            core::mem::size_of_val(&bounded) + bounded.state.data.as_ref().map_or(0, Vec::capacity);
        assert!(
            retained < 512,
            "mint snapshot retains {retained} bytes for {length}-byte mint"
        );
        let compare = |a: &AccountInfo<'_>, expected| {
            assert_eq!(owned.verify(a), expected);
            assert_eq!(bounded.verify(a), expected);
        };
        compare(&account, Ok(()));
        for offset in [0, length / 2, length - 1] {
            account.try_borrow_mut_data().unwrap()[offset] ^= 1;
            compare(&account, Err(RuntimeError::AccountRelationship));
            account.try_borrow_mut_data().unwrap()[offset] ^= 1;
            compare(&account, Ok(()));
        }
        let held = account.try_borrow_mut_data().unwrap();
        compare(
            &account,
            Err(RuntimeError::Program(ProgramError::AccountBorrowFailed)),
        );
        drop(held);
        for variant in 0..5 {
            let mut changed = account.clone();
            match variant {
                0 => changed.owner = &key,
                1 => changed.is_signer = true,
                2 => changed.is_writable = true,
                3 => changed.executable = true,
                _ => **changed.try_borrow_mut_lamports().unwrap() += 1,
            }
            compare(&changed, Err(RuntimeError::AccountRelationship));
        }
        **account.try_borrow_mut_lamports().unwrap() -= 1;
        let mut shorter = vec![7; length - 1];
        let mut shorter_lamports = 10;
        let shorter = AccountInfo::new(
            &key,
            false,
            false,
            &mut shorter_lamports,
            &mut shorter,
            &owner,
            false,
            0,
        );
        compare(&shorter, Err(RuntimeError::AccountRelationship));
        compare(&account, Ok(()));
    }
}

#[test]
fn snapshot_batch_matches_individual_capture_without_capacity_growth() {
    with_buy_funding_accounts(true, true, |accounts, _| {
        install_maximum_metadata(&accounts[9]);
        let roles = buy_gor_accounts(accounts).roles();
        for end in [11, 12] {
            let pages = &accounts[10..end];
            let batch =
                ExpectedPolicyAccount::capture_many(&roles, pages, accounts[9].key).unwrap();
            let oracle = roles
                .iter()
                .copied()
                .chain(pages.iter())
                .map(|account| ExpectedPolicyAccount::capture_with_mint(account, accounts[9].key))
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(batch, oracle);
            assert_eq!(batch.capacity(), roles.len() + pages.len());
            let held = pages.last().unwrap().try_borrow_mut_data().unwrap();
            assert_eq!(
                ExpectedPolicyAccount::capture_many(&roles, pages, accounts[9].key).err(),
                Some(RuntimeError::Program(ProgramError::AccountBorrowFailed))
            );
            drop(held);
        }
    });
}

#[test]
fn prepared_buy_movements_match_independent_stage_oracle() {
    for admin in [false, true] {
        for maximum_metadata in [false, true] {
            for page_end in [11, 12] {
                let mut oracle = None;
                for reuse in [false, true] {
                    with_buy_funding_accounts(true, true, |original, ids| {
                        let mut accounts = original.to_vec();
                        accounts[2] = v3_fixture(&accounts[2], admin);
                        if maximum_metadata {
                            install_maximum_metadata(&accounts[9]);
                        }
                        let accounts = &accounts;
                        let pages = &accounts[10..page_end];
                        let request = receipt_request(41, 250, 7);
                        let named = FeePolicyBuySettlementAccounts {
                            gor: buy_gor_accounts(accounts),
                            token_program: &accounts[13],
                        };
                        let mut prepared = prepare_fee_policy_buy_execution_with(
                            named,
                            pages,
                            ids,
                            &request,
                            || Ok(solana_sysvar::rent::Rent::default()),
                            || Ok(41),
                        )
                        .unwrap();
                        assert_eq!(prepared.expected.capacity(), prepared.expected.len());
                        let tokens = prepared.buy.tokens.quote.tokens;
                        let mut instructions = Vec::new();
                        let movements = if reuse {
                            let roles = named.gor.roles();
                            let all: Vec<_> = roles
                                .iter()
                                .copied()
                                .chain(core::iter::once(named.token_program))
                                .chain(pages.iter())
                                .collect();
                            let gor = move_prepared_fee_policy_buy_with(
                                named,
                                &all,
                                ids,
                                &request,
                                &mut prepared,
                                |instruction, forwarded, _| {
                                    instructions.push(instruction.clone());
                                    if instruction.program_id
                                        == solana_system_interface::program::ID
                                    {
                                        simulate_buy_gor_deposit(forwarded, request.gor_input)
                                    } else {
                                        simulate_buy_token_transfer(forwarded, tokens)
                                    }
                                },
                            )
                            .unwrap();
                            VerifiedFeePolicyBuyMovements {
                                transfer: VerifiedFeePolicyBuyTransfer { buy: prepared.buy },
                                gor,
                            }
                        } else {
                            let funded = fund_fee_policy_buy_with(
                                named.gor,
                                pages,
                                ids,
                                &request,
                                || Ok(solana_sysvar::rent::Rent::default()),
                                || Ok(41),
                                |instruction, forwarded| {
                                    instructions.push(instruction.clone());
                                    simulate_buy_gor_deposit(forwarded, request.gor_input)
                                },
                            )
                            .unwrap();
                            let transfer = transfer_fee_policy_buy_tokens_with(
                                FeePolicyBuyTransferAccounts {
                                    pricing: named.gor.pricing,
                                    parties: named.gor.parties,
                                    token_program: named.token_program,
                                },
                                pages,
                                ids,
                                &request,
                                || Ok(solana_sysvar::rent::Rent::default()),
                                || Ok(41),
                                |instruction, forwarded, _| {
                                    instructions.push(instruction.clone());
                                    simulate_buy_token_transfer(forwarded, tokens)
                                },
                            )
                            .unwrap();
                            funded
                                .refund_after_tokens(&ids.engine, &named.gor, pages, transfer)
                                .unwrap()
                        };
                        let result = (
                            movements,
                            instructions,
                            accounts
                                .iter()
                                .map(|account| (bytes(account), account.lamports()))
                                .collect::<Vec<_>>(),
                        );
                        if let Some(expected) = &oracle {
                            assert_eq!(&result, expected);
                        } else {
                            oracle = Some(result);
                        }
                    });
                }
            }
        }
    }
}

#[test]
fn prepared_buy_reuse_rejects_dependency_drift_at_each_movement_boundary() {
    for admin in [false, true] {
        for boundary in 0..3 {
            for changed in [1, 2, 9, 10] {
                with_buy_funding_accounts(true, true, |original, ids| {
                    let mut accounts = original.to_vec();
                    accounts[2] = v3_fixture(&accounts[2], admin);
                    install_maximum_metadata(&accounts[9]);
                    let named = FeePolicyBuySettlementAccounts {
                        gor: buy_gor_accounts(&accounts),
                        token_program: &accounts[13],
                    };
                    let pages = &accounts[10..11];
                    let request = receipt_request(41, 250, 7);
                    let mut prepared = prepare_fee_policy_buy_execution_with(
                        named,
                        pages,
                        ids,
                        &request,
                        || Ok(solana_sysvar::rent::Rent::default()),
                        || Ok(41),
                    )
                    .unwrap();
                    let tokens = prepared.buy.tokens.quote.tokens;
                    let before = accounts[0].lamports();
                    let roles = named.gor.roles();
                    let all: Vec<_> = roles
                        .iter()
                        .copied()
                        .chain(core::iter::once(named.token_program))
                        .chain(pages.iter())
                        .collect();
                    let mutate = || {
                        let mut data = accounts[changed].try_borrow_mut_data().unwrap();
                        *data.last_mut().unwrap() ^= 1;
                    };
                    if boundary == 0 {
                        mutate();
                    }
                    let mut calls = 0;
                    let result = move_prepared_fee_policy_buy_with(
                        named,
                        &all,
                        ids,
                        &request,
                        &mut prepared,
                        |instruction, forwarded, _| {
                            calls += 1;
                            if instruction.program_id == solana_system_interface::program::ID {
                                simulate_buy_gor_deposit(forwarded, request.gor_input)?;
                            } else {
                                simulate_buy_token_transfer(forwarded, tokens)?;
                            }
                            if calls == boundary {
                                mutate();
                            }
                            Ok(())
                        },
                    );
                    assert_eq!(result.err(), Some(RuntimeError::AccountRelationship.into()));
                    assert_eq!(calls, boundary);
                    assert_eq!(
                        accounts[0].lamports(),
                        before - if boundary == 0 { 0 } else { request.gor_input }
                    );
                });
            }
        }
    }
}

#[test]
fn v3_policy_update_preserves_evidence_and_invalidates_ownership_offer() {
    for admin in [true, false] {
        with_update_token_accounts(true, true, |original, engine, coordinator| {
            let mut accounts = original.to_vec();
            accounts[2] = v3_fixture(&accounts[2], admin);
            let mut expected =
                load_financial_sovereign(&accounts[2], accounts[2].key, coordinator).unwrap();
            let policy = replacement(&accounts);
            expected.fee_policy = policy.clone();
            expected.event_sequence += 1;
            let mut backend =
                PolicyCpi::new(&accounts, engine, coordinator, PolicyCpiBehavior::Execute);
            let request = update_request(&accounts);
            let event = execute_coordinator_fee_policy_update_with(
                coordinator,
                coordinator,
                engine,
                &accounts,
                &request,
                || Ok((solana_sysvar::rent::Rent::default(), policy_clock())),
                &mut backend,
            )
            .unwrap();
            assert_eq!(backend.calls, ["sentinel", "invoke", "read", "event"]);
            assert_eq!(bytes(&accounts[2]), expected.encode().unwrap());
            assert_eq!(event.new_policy, policy);
            let current =
                load_fee_policy_accounts(&accounts[2], &accounts[3], engine, coordinator).unwrap();
            assert_eq!(current.sovereign.fee_policy, current.pool.fee_policy);
            let ownership: sovereign_protocol_abi::accounts::SovereignOwnershipV1 =
                decode_runtime_account(&accounts[10], accounts[10].key, coordinator).unwrap();
            assert_eq!(ownership.sale_nonce, 1);
            let before: Vec<_> = accounts.iter().map(bytes).collect();
            assert!(execute_coordinator_fee_policy_update_with(
                coordinator,
                coordinator,
                engine,
                &accounts,
                &request,
                || Ok((solana_sysvar::rent::Rent::default(), policy_clock())),
                &mut backend,
            )
            .is_err());
            assert_eq!(accounts.iter().map(bytes).collect::<Vec<_>>(), before);
        });
    }
}

#[test]
fn v3_buy_matches_v2_economics_and_preserves_each_source() {
    for (admin, token_2022, fees) in [
        (true, false, false),
        (true, true, true),
        (false, true, true),
    ] {
        let mut oracle = None;
        for version in [2, 3, 4] {
            if version == 4 && !fees {
                continue;
            }
            with_coordinator_buy_accounts(token_2022, fees, |original, ids| {
                let mut accounts = buy_cpi_accounts(original);
                if version >= 3 {
                    accounts[2] = v3_fixture(&accounts[2], admin);
                }
                if version == 4 {
                    install_maximum_metadata(&accounts[4]);
                }
                let mut expected =
                    load_financial_sovereign(&accounts[2], accounts[2].key, &ids.coordinator)
                        .unwrap();
                expected.event_sequence += 1;
                let request = if fees {
                    receipt_request(41, 250, 7)
                } else {
                    receipt_request(0, 0, 0)
                };
                let mut backend = BuyCpi::new(&accounts, ids, &request, BuyCpiBehavior::Succeed);
                let event = execute_coordinator_fee_policy_buy_with(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &buy_cpi_data(&request),
                    || Ok((solana_sysvar::rent::Rent::default(), buy_event_clock())),
                    &mut backend,
                )
                .unwrap();
                assert_eq!(backend.calls, ["sentinel", "invoke", "read", "event"]);
                assert_eq!(bytes(&accounts[2]), expected.encode().unwrap());
                let outcome = (
                    event,
                    accounts
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| !matches!(i, 2 | 4))
                        .map(|(_, a)| (a.lamports(), bytes(a)))
                        .collect::<Vec<_>>(),
                    backend.success_return,
                );
                if version == 2 {
                    oracle = Some(outcome);
                } else {
                    assert_eq!(Some(outcome), oracle);
                }
            });
        }
    }
}

#[test]
fn v3_sell_matches_v2_economics_and_preserves_each_source() {
    for (admin, token_2022, fees) in [
        (true, false, false),
        (true, true, true),
        (false, true, true),
    ] {
        let mut oracle = None;
        for version in [2, 3, 4] {
            if version == 4 && !fees {
                continue;
            }
            with_coordinator_fee_policy_sell_accounts(token_2022, fees, |original, ids| {
                let mut accounts = sell_cpi_accounts(original);
                if version >= 3 {
                    accounts[2] = v3_fixture(&accounts[2], admin);
                }
                if version == 4 {
                    install_maximum_metadata(&accounts[4]);
                }
                let mut expected =
                    load_financial_sovereign(&accounts[2], accounts[2].key, &ids.coordinator)
                        .unwrap();
                expected.event_sequence += 1;
                let request = if fees {
                    sell_quote_request(41, 250, 7)
                } else {
                    sell_quote_request(0, 0, 0)
                };
                let mut backend = SellCpi::new(&accounts, ids, &request, SellCpiBehavior::Succeed);
                let event = execute_coordinator_fee_policy_sell_with(
                    &ids.coordinator,
                    ids,
                    &accounts,
                    &sell_cpi_data(&request),
                    || Ok((solana_sysvar::rent::Rent::default(), buy_event_clock())),
                    &mut backend,
                )
                .unwrap();
                assert_eq!(backend.calls, ["sentinel", "invoke", "read", "event"]);
                assert_eq!(bytes(&accounts[2]), expected.encode().unwrap());
                let outcome = (
                    event,
                    accounts
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| !matches!(i, 2 | 4))
                        .map(|(_, a)| (a.lamports(), bytes(a)))
                        .collect::<Vec<_>>(),
                    backend.success_return,
                );
                if version == 2 {
                    oracle = Some(outcome);
                } else {
                    assert_eq!(Some(outcome), oracle);
                }
            });
        }
    }
}
