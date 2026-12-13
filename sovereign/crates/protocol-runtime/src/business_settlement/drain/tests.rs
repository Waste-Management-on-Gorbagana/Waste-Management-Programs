use super::*;
use solana_sdk_ids::bpf_loader;
use sovereign_protocol_abi::{
    accounts::{
        EngineOwnershipV1, EnginePoolV2, OwnershipAuthorityV1, OwnershipOfferV1,
        SovereignOwnershipV1, SovereignV2,
    },
    decode_account, discriminator,
    pda::{EnginePda, OwnershipPda, LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM},
    primitives::OptionalPubkey,
    AccountView,
};
use spl_token_2022::state::{Account, AccountState};

#[cfg(feature = "production-lifecycle")]
mod allocation;

pub(in crate::business_settlement) fn info(
    key: Pubkey,
    owner: Pubkey,
    data: Vec<u8>,
    lamports: u64,
) -> AccountInfo<'static> {
    AccountInfo::new(
        Box::leak(Box::new(key)),
        false,
        false,
        Box::leak(Box::new(lamports)),
        Box::leak(data.into_boxed_slice()),
        Box::leak(Box::new(owner)),
        false,
        0,
    )
}

fn clock() -> Clock {
    Clock {
        slot: 101,
        unix_timestamp: 12345,
        ..Clock::default()
    }
}

fn request() -> Vec<u8> {
    [abi::DRAIN_PREFIX.as_slice(), &7u64.to_le_bytes()].concat()
}

pub(in crate::business_settlement) fn fixture(
    token_2022: bool,
) -> (ProgramIds, Vec<AccountInfo<'static>>) {
    let ids = ProgramIds {
        coordinator: Pubkey::new_from_array([6; 32]),
        engine: Pubkey::new_from_array([5; 32]),
    };
    let authority = Pubkey::new_from_array([40; 32]);
    let floor_pda = CoordinatorPda::Sovereign { sovereign_id: 7 }
        .derive(&ids.coordinator.to_bytes())
        .unwrap();
    let pool_pda = EnginePda::EnginePool {
        sovereign: &floor_pda.address,
    }
    .derive(&ids.engine.to_bytes())
    .unwrap();
    let gor_pda = EnginePda::GorVault {
        engine_pool: &pool_pda.address,
    }
    .derive(&ids.engine.to_bytes())
    .unwrap();
    let token_pda = EnginePda::TokenVault {
        engine_pool: &pool_pda.address,
    }
    .derive(&ids.engine.to_bytes())
    .unwrap();
    let event_pda = CoordinatorPda::EventAuthority
        .derive(&ids.coordinator.to_bytes())
        .unwrap();
    let co_owner = OwnershipPda::Coordinator {
        sovereign: &floor_pda.address,
    }
    .derive(&ids.coordinator.to_bytes())
    .unwrap();
    let en_owner = OwnershipPda::Engine {
        engine_pool: &pool_pda.address,
    }
    .derive(&ids.engine.to_bytes())
    .unwrap();
    let token = if token_2022 {
        TOKEN_2022_PROGRAM
    } else {
        LEGACY_TOKEN_PROGRAM
    };
    let (mut pool, mut gor) = super::super::tests::fixture(1_000, 200, 50, 30, 20);
    pool.bump = pool_pda.bump;
    pool.gor_vault_bump = gor_pda.bump;
    pool.sovereign = floor_pda.address;
    pool.coordinator_program = ids.coordinator.to_bytes();
    pool.creator = authority.to_bytes();
    pool.rent_refund_recipient = authority.to_bytes();
    pool.gor_vault = gor_pda.address;
    pool.token_vault = token_pda.address;
    pool.token_program = token.to_bytes();
    pool.token_mint = [80; 32];
    gor.bump = gor_pda.bump;
    gor.sovereign = floor_pda.address;
    gor.engine_pool = pool_pda.address;
    gor.rent_refund_recipient = authority.to_bytes();
    let mut raw = vec![0; SovereignV2::LEN];
    raw[..8].copy_from_slice(&discriminator("account", SovereignV2::NAME));
    raw[8] = SovereignV2::VERSION;
    raw[648..656].copy_from_slice(&1_000u64.to_le_bytes());
    raw[656..756].copy_from_slice(&pool.fee_policy.encode().unwrap());
    let mut floor: SovereignV2 = decode_account(
        AccountView {
            address: &floor_pda.address,
            owner: &ids.coordinator.to_bytes(),
            data: &raw,
        },
        &floor_pda.address,
        &ids.coordinator.to_bytes(),
    )
    .unwrap();
    floor.bump = floor_pda.bump;
    floor.sovereign_id = 7;
    floor.creator = authority.to_bytes();
    floor.rent_refund_recipient = authority.to_bytes();
    floor.engine_pool = pool_pda.address;
    floor.engine_gor_vault = gor_pda.address;
    floor.engine_token_vault = token_pda.address;
    floor.token_mint = pool.token_mint;
    floor.token_program = pool.token_program;
    floor.token_decimals = pool.token_decimals;
    floor.base_price = pool.base_price;
    floor.event_sequence = 12;
    let owner = OwnershipAuthorityV1 {
        sovereign: floor_pda.address,
        engine_pool: pool_pda.address,
        original_creator: authority.to_bytes(),
        current_owner: authority.to_bytes(),
        permanently_locked: false,
        ownership_revision: 0,
    };
    let coordinator_owner = SovereignOwnershipV1 {
        account_version: SovereignOwnershipV1::VERSION,
        bump: co_owner.bump,
        authority: owner.clone(),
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
    };
    let engine_owner = EngineOwnershipV1 {
        account_version: EngineOwnershipV1::VERSION,
        bump: en_owner.bump,
        authority: owner,
    };
    let destination =
        associated_token_address(&authority.to_bytes(), &pool.token_mint, &pool.token_program)
            .unwrap();
    let mut mint = crate::mint::tests::base_mint();
    mint.decimals = pool.token_decimals;
    let token_data = |holder, amount| {
        crate::token_vault::tests::account_bytes(
            Account {
                mint: Pubkey::new_from_array(pool.token_mint),
                owner: holder,
                amount,
                delegate: None.into(),
                state: AccountState::Initialized,
                is_native: None.into(),
                delegated_amount: 0,
                close_authority: None.into(),
            },
            token_2022,
            None,
        )
    };
    let rent = Rent::default();
    let stored = |key, owner, data: Vec<u8>, extra| {
        let balance = rent.minimum_balance(data.len()) + extra;
        info(Pubkey::new_from_array(key), owner, data, balance)
    };
    let mut c = vec![
        info(authority, system_program::ID, vec![], 10_000_000),
        stored(
            floor_pda.address,
            ids.coordinator,
            encode_account(&floor).unwrap(),
            0,
        ),
        stored(
            pool_pda.address,
            ids.engine,
            encode_account(&pool).unwrap(),
            0,
        ),
        stored(
            gor_pda.address,
            ids.engine,
            encode_account(&gor).unwrap(),
            63,
        ),
        stored(
            token_pda.address,
            token,
            token_data(Pubkey::new_from_array(pool_pda.address), 807),
            0,
        ),
        stored(
            pool.token_mint,
            token,
            crate::mint::tests::mint_bytes(mint, None),
            0,
        ),
        stored(destination.address, token, token_data(authority, 5), 0),
        stored(
            co_owner.address,
            ids.coordinator,
            encode_account(&coordinator_owner).unwrap(),
            0,
        ),
        stored(
            en_owner.address,
            ids.engine,
            encode_account(&engine_owner).unwrap(),
            0,
        ),
        info(token, bpf_loader::ID, vec![], 1),
        info(ids.engine, bpf_loader::ID, vec![], 1),
        info(
            Pubkey::new_from_array(event_pda.address),
            system_program::ID,
            vec![],
            1,
        ),
        info(ids.coordinator, bpf_loader::ID, vec![], 1),
    ];
    for (role, account) in c.iter_mut().enumerate() {
        account.is_signer = role == 0;
        account.is_writable = abi::drain_writable(role);
        account.executable = matches!(role, 9 | 10 | 12);
    }
    (ids, c)
}

pub(in crate::business_settlement) fn load<T: AccountLayout>(
    c: &[AccountInfo<'_>],
    role: usize,
) -> T {
    crate::decode_runtime_account(&c[role], c[role].key, c[role].owner).unwrap()
}

pub(in crate::business_settlement) fn store<T: AccountLayout>(
    c: &[AccountInfo<'_>],
    role: usize,
    state: &T,
) {
    c[role]
        .try_borrow_mut_data()
        .unwrap()
        .copy_from_slice(&encode_account(state).unwrap());
}

fn transfer(
    c: &[AccountInfo<'_>],
    ids: &ProgramIds,
    ix: &Instruction,
    infos: &[AccountInfo<'_>],
    seeds: &[&[&[u8]]],
) -> Result<(), RuntimeError> {
    assert_eq!(ix.program_id, *c[9].key);
    assert_eq!(ix.data[0], 12);
    assert_eq!(
        Pubkey::create_program_address(seeds[0], &ids.engine).unwrap(),
        *c[2].key
    );
    assert_eq!(
        crate::sovereign_account::load(&c[1], c[1].key, &ids.coordinator)
            .unwrap()
            .lifecycle,
        Lifecycle::Closed
    );
    assert_eq!(load::<EnginePoolV2>(c, 2).pool_state, EngineState::Unwound);
    assert_eq!(load::<GorVault>(c, 3).vault_state, VaultState::Drained);
    let amount = u64::from_le_bytes(ix.data[1..9].try_into().unwrap());
    for (role, debit) in [(0, true), (2, false)] {
        let mut data = infos[role].try_borrow_mut_data().unwrap();
        let before = u64::from_le_bytes(data[64..72].try_into().unwrap());
        data[64..72].copy_from_slice(
            &(if debit {
                before - amount
            } else {
                before + amount
            })
            .to_le_bytes(),
        );
    }
    Ok(())
}

pub(in crate::business_settlement) fn execute(
    c: &[AccountInfo<'_>],
    ids: &ProgramIds,
    mode: u8,
) -> Result<Option<BusinessSovereignDrainedV1>, RuntimeError> {
    let mut event = None;
    coordinator_with(
        &ids.coordinator,
        ids,
        c,
        &request(),
        || Ok(Rent::default()),
        || Ok(clock()),
        |ix, infos, seeds| {
            if ix.program_id == ids.engine {
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                    *c[1].key
                );
                assert_eq!(ix.data, abi::ENGINE_DRAIN_PREFIX);
                if mode == 1 {
                    return Ok(());
                }
                if mode == 2 {
                    return Err(RuntimeError::Program(ProgramError::Custom(999)));
                }
                let child: Vec<_> = infos
                    .iter()
                    .zip(&ix.accounts)
                    .map(|(a, meta)| {
                        let mut a = a.clone();
                        a.is_signer = meta.is_signer;
                        a.is_writable = meta.is_writable;
                        a
                    })
                    .collect();
                engine_with(
                    &ids.engine,
                    ids,
                    &child,
                    || Ok(Rent::default()),
                    || Ok(clock()),
                    |ix, infos, seeds| {
                        if mode != 3 {
                            transfer(c, ids, ix, infos, seeds)?;
                        }
                        if mode == 4 {
                            **c[0].try_borrow_mut_lamports().unwrap() += 1;
                        }
                        if mode == 5 {
                            c[4].try_borrow_mut_data().unwrap()[0] ^= 1;
                        }
                        Ok(())
                    },
                )
            } else {
                assert_eq!(ix.program_id, ids.coordinator);
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                    *c[11].key
                );
                if mode == 6 {
                    return Err(RuntimeError::Program(ProgramError::Custom(998)));
                }
                let mut signed = infos[0].clone();
                signed.is_signer = true;
                process_event(&ids.coordinator, ids, &[signed], &ix.data)?;
                event = Some(BusinessSovereignDrainedV1::decode_cpi(&ix.data).unwrap());
                Ok(())
            }
        },
    )?;
    Ok(event)
}

#[test]
fn nested_drain_preserves_pages_rent_history_and_emits_exact_event() {
    for token_2022 in [false, true] {
        for paused in [false, true] {
            for pages in [1, 49] {
                let (ids, c) = fixture(token_2022);
                let mut pool: EnginePoolV2 = load(&c, 2);
                let mut floor: SovereignV2 = load(&c, 1);
                pool.highest_allocated_page = pages - 1;
                pool.open_bin_array_count = pages;
                if paused {
                    floor.lifecycle = Lifecycle::Paused;
                    pool.pool_state = EngineState::Paused;
                }
                store(&c, 1, &floor);
                store(&c, 2, &pool);
                let balances: Vec<_> = c.iter().map(AccountInfo::lamports).collect();
                let event = execute(&c, &ids, 0).unwrap().unwrap();
                assert_eq!(
                    (
                        event.tokens_returned,
                        event.accounted_tokens,
                        event.token_surplus
                    ),
                    (807, 800, 7)
                );
                assert_eq!(
                    (
                        event.principal_returned,
                        event.creator_fees_returned,
                        event.gor_surplus,
                        event.gor_returned
                    ),
                    (50, 10, 3, 63)
                );
                assert_eq!(
                    (
                        event.pre_close_outstanding_tokens,
                        event.final_creator_fees_claimed,
                        event.header.sequence
                    ),
                    (200, 30, 13)
                );
                assert_eq!(event.previous_lifecycle, floor.lifecycle);
                assert_eq!(
                    (
                        event.remaining_bin_arrays,
                        event.remaining_vaults,
                        event.remaining_state_accounts
                    ),
                    (pages, 2, 5)
                );
                let after: SovereignV2 = load(&c, 1);
                assert_eq!(after.closed_at, clock().unix_timestamp);
                assert_eq!(after.creator_token_recipient, c[6].key.to_bytes());
                assert_eq!(load::<EnginePoolV2>(&c, 2).open_bin_array_count, pages);
                for (role, balance) in balances.iter().enumerate() {
                    assert_eq!(
                        c[role].lamports(),
                        match role {
                            0 => balance + 63,
                            3 => balance - 63,
                            _ => *balance,
                        }
                    );
                    assert!(!c[role].data_is_empty() || matches!(role, 0 | 9..=12));
                }
                assert_eq!(
                    u64::from_le_bytes(c[6].try_borrow_data().unwrap()[64..72].try_into().unwrap()),
                    812
                );
                assert!(execute(&c, &ids, 0).is_err());
                for size in 0..event.encode_cpi().unwrap().len() {
                    assert!(BusinessSovereignDrainedV1::decode_cpi(
                        &event.encode_cpi().unwrap()[..size]
                    )
                    .is_err());
                }
                assert!(process_event(
                    &ids.coordinator,
                    &ids,
                    &[c[11].clone()],
                    &event.encode_cpi().unwrap()
                )
                .is_err());
            }
        }
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_close_preflight_binds_owner_destination_and_fee_accounting() {
    use crate::owner_close::prepare_owner_close_with;
    use solana_program_pack::Pack;
    use sovereign_protocol_abi::instructions::CoordinatorOwnerCloseInstruction;
    use spl_token_2022::extension::transfer_fee::{TransferFee, TransferFeeConfig};

    for fee_mint in [false, true] {
        let (ids, mut c) = fixture(fee_mint);
        c[5].is_writable = true;
        if fee_mint {
            let config = TransferFeeConfig {
                older_transfer_fee: TransferFee {
                    epoch: 0.into(),
                    transfer_fee_basis_points: 100.into(),
                    maximum_fee: 7.into(),
                },
                newer_transfer_fee: TransferFee {
                    epoch: 42.into(),
                    transfer_fee_basis_points: 250.into(),
                    maximum_fee: 19.into(),
                },
                ..Default::default()
            };
            let mint_data =
                crate::mint::tests::mint_bytes(crate::mint::tests::base_mint(), Some(config));
            let source = Account::unpack(&c[4].try_borrow_data().unwrap()[..Account::LEN]).unwrap();
            let destination =
                Account::unpack(&c[6].try_borrow_data().unwrap()[..Account::LEN]).unwrap();
            for (role, data) in [
                (
                    4,
                    crate::token_vault::tests::account_bytes(source, true, Some(13)),
                ),
                (5, mint_data),
                (
                    6,
                    crate::token_vault::tests::account_bytes(destination, true, Some(17)),
                ),
            ] {
                let len = data.len();
                *c[role].try_borrow_mut_data().unwrap() = Box::leak(data.into_boxed_slice());
                **c[role].try_borrow_mut_lamports().unwrap() = Rent::default().minimum_balance(len);
            }
        }
        let data = CoordinatorOwnerCloseInstruction::CloseOwnerSovereignV1 {}
            .encode()
            .unwrap();
        let run = |accounts: &[AccountInfo<'_>]| {
            prepare_owner_close_with(&ids.coordinator, &ids, accounts, &data, || {
                Ok((
                    Rent::default(),
                    Clock {
                        epoch: 42,
                        ..clock()
                    },
                ))
            })
        };
        let prepared = run(&c).unwrap();
        let transfer = prepared.plan.transfer.amounts();
        let fee = if fee_mint { 19 } else { 0 };
        assert_eq!(
            (transfer.gross, transfer.net, transfer.withheld),
            (807, 807 - fee, fee)
        );
        assert_eq!(
            prepared.plan.vault_withheld_to_harvest,
            if fee_mint { 13 } else { 0 }
        );
        assert_eq!(prepared.plan.accounting.gor_returned, 63);
        assert_eq!(prepared.ownership_revision, 0);
        let after: SovereignV2 = decode_account(
            AccountView {
                address: &c[1].key.to_bytes(),
                owner: &ids.coordinator.to_bytes(),
                data: &prepared.sovereign_after,
            },
            &c[1].key.to_bytes(),
            &ids.coordinator.to_bytes(),
        )
        .unwrap();
        assert_eq!(after.lifecycle, Lifecycle::Closed);
        assert_eq!(after.closed_at, clock().unix_timestamp);
        assert_eq!(
            (after.gross_tokens_returned, after.net_tokens_returned),
            (807, 807 - fee)
        );
        assert_eq!(after.closure_token_transfer_fee, fee);
        assert_eq!(
            after.vault_withheld_harvested_to_mint,
            if fee_mint { 13 } else { 0 }
        );
        assert_eq!(after.creator_token_recipient, c[6].key.to_bytes());
        prepared.verify_preimage(&c).unwrap();
        **c[0].try_borrow_mut_lamports().unwrap() += 1;
        assert!(prepared.verify_preimage(&c).is_err());
        **c[0].try_borrow_mut_lamports().unwrap() -= 1;
        let mut unsigned = c.clone();
        unsigned[0].is_signer = false;
        assert!(run(&unsigned).is_err());
        let mut substituted = c.clone();
        substituted[6] = c[4].clone();
        assert!(run(&substituted).is_err());
        let mut stranger = info(
            Pubkey::new_from_array([41; 32]),
            system_program::ID,
            vec![],
            10_000_000,
        );
        stranger.is_signer = true;
        stranger.is_writable = true;
        substituted = c.clone();
        substituted[0] = stranger;
        assert!(run(&substituted).is_err());
        let original_coordinator: SovereignOwnershipV1 = load(&c, 7);
        let original_engine: EngineOwnershipV1 = load(&c, 8);
        let mut locked_coordinator = original_coordinator.clone();
        let mut locked_engine = original_engine.clone();
        locked_coordinator.authority.permanently_locked = true;
        locked_coordinator.authority.ownership_revision = 1;
        locked_coordinator.sale_nonce = 1;
        locked_engine.authority.permanently_locked = true;
        locked_engine.authority.ownership_revision = 1;
        store(&c, 7, &locked_coordinator);
        store(&c, 8, &locked_engine);
        assert!(run(&c).is_err());
        store(&c, 7, &original_coordinator);
        store(&c, 8, &original_engine);
        if fee_mint {
            use spl_token_2022::extension::{BaseStateWithExtensionsMut, StateWithExtensionsMut};
            use spl_token_2022::state::Mint;
            {
                let mut bytes = c[5].try_borrow_mut_data().unwrap();
                let mut mint = StateWithExtensionsMut::<Mint>::unpack(&mut bytes).unwrap();
                mint.get_extension_mut::<TransferFeeConfig>()
                    .unwrap()
                    .withheld_amount = u64::MAX.into();
            }
            assert!(run(&c).is_err());
        }
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_engine_drain_requires_signed_closed_market_and_reconciles_transfer() {
    use crate::owner_close::{execute_engine_owner_drain_with, prepare_owner_close_with};
    use sovereign_protocol_abi::instructions::{
        CoordinatorOwnerCloseInstruction, EngineOwnerCloseInstruction,
    };

    for mode in 0..3 {
        let (ids, mut accounts) = fixture(false);
        accounts[5].is_writable = true;
        let prepared = prepare_owner_close_with(
            &ids.coordinator,
            &ids,
            &accounts,
            &CoordinatorOwnerCloseInstruction::CloseOwnerSovereignV1 {}
                .encode()
                .unwrap(),
            || Ok((Rent::default(), clock())),
        )
        .unwrap();
        accounts[1]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&prepared.sovereign_after);
        let mut engine = accounts[..10].to_vec();
        engine[1].is_signer = true;
        engine[1].is_writable = false;
        let ownership = [
            engine[1].clone(),
            engine[2].clone(),
            engine[7].clone(),
            engine[8].clone(),
        ];
        assert!(crate::ownership::load_ownership_accounts(&ids.engine, &ids, &ownership).is_err());
        assert!(
            crate::ownership::load_closing_ownership_accounts(&ids.engine, &ids, &ownership)
                .is_ok()
        );
        assert!(crate::ownership::load_closing_ownership_accounts(
            &ids.coordinator,
            &ids,
            &ownership
        )
        .is_err());
        let mut unsigned = ownership.clone();
        unsigned[0].is_signer = false;
        assert!(
            crate::ownership::load_closing_ownership_accounts(&ids.engine, &ids, &unsigned)
                .is_err()
        );
        let original_coordinator: SovereignOwnershipV1 = load(&accounts, 7);
        let original: EngineOwnershipV1 = load(&accounts, 8);
        let mut mismatched = original.clone();
        mismatched.authority.current_owner = [41; 32];
        mismatched.authority.permanently_locked = true;
        mismatched.authority.ownership_revision = 2;
        store(&accounts, 8, &mismatched);
        assert!(
            crate::ownership::load_closing_ownership_accounts(&ids.engine, &ids, &ownership)
                .is_err()
        );
        store(&accounts, 8, &original);
        let mut locked_coordinator = original_coordinator.clone();
        locked_coordinator.authority.permanently_locked = true;
        locked_coordinator.authority.ownership_revision = 1;
        locked_coordinator.sale_nonce = 1;
        let mut locked_engine = original.clone();
        locked_engine.authority = locked_coordinator.authority.clone();
        store(&accounts, 7, &locked_coordinator);
        store(&accounts, 8, &locked_engine);
        assert!(
            crate::ownership::load_closing_ownership_accounts(&ids.engine, &ids, &ownership)
                .is_err()
        );
        store(&accounts, 7, &original_coordinator);
        store(&accounts, 8, &original);
        let instruction = EngineOwnerCloseInstruction::DrainOwnerPoolV1 {}
            .encode()
            .unwrap();
        for role in [0, 1] {
            let mut unsigned = engine.clone();
            unsigned[role].is_signer = false;
            assert!(execute_engine_owner_drain_with(
                &ids.engine,
                &ids,
                &unsigned,
                &instruction,
                || Ok((Rent::default(), clock())),
                |_, _, _| panic!("unsigned close must not invoke CPI"),
                |_| panic!("unsigned close must not publish a return"),
            )
            .is_err());
        }
        let owner_before = accounts[0].lamports();
        let mut published = None;
        let result = execute_engine_owner_drain_with(
            &ids.engine,
            &ids,
            &engine,
            &instruction,
            || Ok((Rent::default(), clock())),
            |ix, infos, seeds| {
                if mode != 1 {
                    transfer(&accounts, &ids, ix, infos, seeds).unwrap();
                }
                if mode == 2 {
                    **accounts[0].try_borrow_mut_lamports().unwrap() += 1;
                }
                Ok(())
            },
            |bytes| published = Some(bytes.to_vec()),
        );
        if mode == 0 {
            let plan = result.unwrap();
            assert_eq!(plan.accounting.tokens_returned, 807);
            assert_eq!(plan.accounting.gor_returned, 63);
            assert_eq!(accounts[0].lamports(), owner_before + 63);
            assert_eq!(
                load::<EnginePoolV2>(&accounts, 2).pool_state,
                EngineState::Unwound
            );
            assert_eq!(
                load::<GorVault>(&accounts, 3).vault_state,
                VaultState::Drained
            );
            let bytes = published.unwrap();
            let producer = ids.engine.to_bytes();
            let returned = sovereign_protocol_abi::return_data::decode_engine_return::<
                sovereign_protocol_abi::return_data::DrainPool,
            >(
                Some(sovereign_protocol_abi::return_data::RuntimeReturn {
                    program: &producer,
                    data: &bytes,
                }),
                &producer,
                &accounts[1].key.to_bytes(),
                &accounts[2].key.to_bytes(),
            )
            .unwrap();
            assert_eq!(returned.gross_tokens_debited, 807);
            assert_eq!(returned.net_tokens_received, 807);
            assert_eq!(returned.withheld_harvested, 0);
            assert_eq!(
                returned.snapshot.actual_gor_vault_balance,
                accounts[3].lamports()
            );
            assert_eq!(returned.snapshot.pool_state, EngineState::Unwound);
        } else {
            assert!(result.is_err(), "mode {mode}");
            assert!(published.is_none(), "mode {mode}");
        }
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
fn install_owner_fee_mint(accounts: &[AccountInfo<'_>]) {
    use solana_program_pack::Pack;
    use spl_token_2022::extension::transfer_fee::{TransferFee, TransferFeeConfig};
    let config = TransferFeeConfig {
        older_transfer_fee: TransferFee {
            epoch: 0.into(),
            transfer_fee_basis_points: 250.into(),
            maximum_fee: 19.into(),
        },
        newer_transfer_fee: TransferFee {
            epoch: 0.into(),
            transfer_fee_basis_points: 250.into(),
            maximum_fee: 19.into(),
        },
        ..Default::default()
    };
    let source = Account::unpack(&accounts[4].try_borrow_data().unwrap()[..Account::LEN]).unwrap();
    let destination =
        Account::unpack(&accounts[6].try_borrow_data().unwrap()[..Account::LEN]).unwrap();
    for (role, data) in [
        (
            4,
            crate::token_vault::tests::account_bytes(source, true, Some(13)),
        ),
        (
            5,
            crate::mint::tests::mint_bytes(crate::mint::tests::base_mint(), Some(config)),
        ),
        (
            6,
            crate::token_vault::tests::account_bytes(destination, true, Some(17)),
        ),
    ] {
        let len = data.len();
        *accounts[role].try_borrow_mut_data().unwrap() = Box::leak(data.into_boxed_slice());
        **accounts[role].try_borrow_mut_lamports().unwrap() = Rent::default().minimum_balance(len);
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_engine_drain_harvests_vault_withholding_and_checks_cpi_effects() {
    use crate::owner_close::{execute_engine_owner_drain_with, prepare_owner_close_with};
    use sovereign_protocol_abi::instructions::{
        CoordinatorOwnerCloseInstruction, EngineOwnerCloseInstruction,
    };
    use spl_token_2022::extension::{
        transfer_fee::{TransferFeeAmount, TransferFeeConfig},
        BaseStateWithExtensions, BaseStateWithExtensionsMut, StateWithExtensions,
        StateWithExtensionsMut,
    };
    use spl_token_2022::state::Mint;

    for skip_harvest in [false, true] {
        let (ids, mut accounts) = fixture(true);
        accounts[5].is_writable = true;
        install_owner_fee_mint(&accounts);
        let prepared = prepare_owner_close_with(
            &ids.coordinator,
            &ids,
            &accounts,
            &CoordinatorOwnerCloseInstruction::CloseOwnerSovereignV1 {}
                .encode()
                .unwrap(),
            || Ok((Rent::default(), clock())),
        )
        .unwrap();
        accounts[1]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&prepared.sovereign_after);
        let mut engine = accounts[..10].to_vec();
        engine[1].is_signer = true;
        engine[1].is_writable = false;
        let mut calls = 0;
        let mut published = None;
        let result = execute_engine_owner_drain_with(
            &ids.engine,
            &ids,
            &engine,
            &EngineOwnerCloseInstruction::DrainOwnerPoolV1 {}
                .encode()
                .unwrap(),
            || Ok((Rent::default(), clock())),
            |ix, infos, seeds| {
                calls += 1;
                if calls == 1 {
                    assert_eq!(ix.data[0], 12);
                    assert_eq!(
                        Pubkey::create_program_address(seeds[0], &ids.engine).unwrap(),
                        *accounts[2].key
                    );
                    for (role, amount, withheld) in [(0, 0, 13), (2, 793, 36)] {
                        let mut data = infos[role].try_borrow_mut_data()?;
                        let mut state = StateWithExtensionsMut::<Account>::unpack(&mut data)?;
                        state.base.amount = amount;
                        state.pack_base();
                        state
                            .get_extension_mut::<TransferFeeAmount>()?
                            .withheld_amount = withheld.into();
                    }
                    Ok(())
                } else if skip_harvest {
                    Ok(())
                } else {
                    spl_token_2022::processor::Processor::process(
                        &ix.program_id,
                        &infos[..2],
                        &ix.data,
                    )
                }
            },
            |bytes| published = Some(bytes.to_vec()),
        );
        assert_eq!(calls, 2);
        if skip_harvest {
            assert!(result.is_err());
            assert!(published.is_none());
        } else {
            assert_eq!(result.unwrap().vault_withheld_to_harvest, 13);
            let bytes = published.unwrap();
            let producer = ids.engine.to_bytes();
            let returned = sovereign_protocol_abi::return_data::decode_engine_return::<
                sovereign_protocol_abi::return_data::DrainPool,
            >(
                Some(sovereign_protocol_abi::return_data::RuntimeReturn {
                    program: &producer,
                    data: &bytes,
                }),
                &producer,
                &accounts[1].key.to_bytes(),
                &accounts[2].key.to_bytes(),
            )
            .unwrap();
            assert_eq!(
                (
                    returned.gross_tokens_debited,
                    returned.net_tokens_received,
                    returned.token_transfer_fee,
                    returned.withheld_harvested
                ),
                (807, 788, 19, 13)
            );
            assert_eq!((returned.fee_bps, returned.maximum_fee), (250, 19));
            assert_eq!(returned.snapshot.token_vault_withheld_amount, 0);
            let mint_data = accounts[5].try_borrow_data().unwrap();
            let mint = StateWithExtensions::<Mint>::unpack(&mint_data).unwrap();
            assert_eq!(
                u64::from(
                    mint.get_extension::<TransferFeeConfig>()
                        .unwrap()
                        .withheld_amount
                ),
                13
            );
            let vault_data = accounts[4].try_borrow_data().unwrap();
            let vault = StateWithExtensions::<Account>::unpack(&vault_data).unwrap();
            assert_eq!(
                u64::from(
                    vault
                        .get_extension::<TransferFeeAmount>()
                        .unwrap()
                        .withheld_amount
                ),
                0
            );
        }
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
struct OwnerDrainBackend {
    ids: ProgramIds,
    accounts: Vec<AccountInfo<'static>>,
    mode: u8,
    fee_mint: bool,
    returned: Option<(Pubkey, Vec<u8>)>,
    event: Option<Vec<u8>>,
    event_calls: usize,
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
impl crate::cpi::CpiBackend for OwnerDrainBackend {
    fn current_slot(&mut self) -> Result<u64, RuntimeError> {
        Ok(clock().slot)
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
            self.event_calls += 1;
            assert_eq!(
                Pubkey::create_program_address(seeds[0], &self.ids.coordinator).unwrap(),
                *self.accounts[11].key
            );
            if self.mode == 7 {
                return Err(ProgramError::Custom(998));
            }
            let mut authority = infos[0].clone();
            authority.is_signer = true;
            crate::dispatch::process_coordinator(
                &self.ids.coordinator,
                &self.ids,
                &[authority],
                &instruction.data,
            )
            .unwrap();
            if self.mode == 8 {
                **self.accounts[0].try_borrow_mut_lamports().unwrap() += 1;
            }
            self.event = Some(instruction.data.clone());
            return Ok(());
        }
        assert_eq!(instruction.program_id, self.ids.engine);
        assert_eq!(
            Pubkey::create_program_address(seeds[0], &self.ids.coordinator).unwrap(),
            *self.accounts[1].key
        );
        if self.mode == 1 {
            return Ok(());
        }
        if self.mode == 4 {
            return Err(ProgramError::Custom(999));
        }
        let child: Vec<_> = infos
            .iter()
            .zip(&instruction.accounts)
            .map(|(account, meta)| {
                let mut account = account.clone();
                account.is_signer = meta.is_signer;
                account.is_writable = meta.is_writable;
                account
            })
            .collect();
        let mut bytes = None;
        let plan = crate::owner_close::execute_engine_owner_drain_with(
            &self.ids.engine,
            &self.ids,
            &child,
            &instruction.data,
            || Ok((Rent::default(), clock())),
            |ix, accounts, seeds| {
                if !self.fee_mint {
                    transfer(&self.accounts, &self.ids, ix, accounts, seeds).unwrap();
                    Ok(())
                } else if seeds.is_empty() {
                    spl_token_2022::processor::Processor::process(
                        &ix.program_id,
                        &accounts[..2],
                        &ix.data,
                    )
                } else {
                    use spl_token_2022::extension::{
                        transfer_fee::TransferFeeAmount, BaseStateWithExtensionsMut,
                        StateWithExtensionsMut,
                    };
                    assert_eq!(ix.data[0], 12);
                    assert_eq!(
                        Pubkey::create_program_address(seeds[0], &self.ids.engine).unwrap(),
                        *self.accounts[2].key
                    );
                    for (role, amount, withheld) in [(0, 0, 13), (2, 793, 36)] {
                        let mut data = accounts[role].try_borrow_mut_data()?;
                        let mut state = StateWithExtensionsMut::<Account>::unpack(&mut data)?;
                        state.base.amount = amount;
                        state.pack_base();
                        state
                            .get_extension_mut::<TransferFeeAmount>()?
                            .withheld_amount = withheld.into();
                    }
                    Ok(())
                }
            },
            |data| bytes = Some(data.to_vec()),
        )
        .unwrap();
        assert_eq!(plan.accounting.tokens_returned, 807);
        let mut bytes = bytes.unwrap();
        if self.mode == 2 {
            bytes[sovereign_protocol_abi::return_data::ENGINE_HEADER_LEN] ^= 1;
        }
        if self.mode == 3 {
            self.accounts[7].try_borrow_mut_data().unwrap()[0] ^= 1;
        }
        if self.mode == 6 {
            let mut mint = self.accounts[5].try_borrow_mut_data().unwrap();
            let last = mint.len() - 1;
            mint[last] ^= 1;
        }
        let producer = if self.mode == 5 {
            self.ids.coordinator
        } else {
            self.ids.engine
        };
        self.returned = Some((producer, bytes));
        Ok(())
    }

    fn get_return_data(&mut self) -> Option<(Pubkey, Vec<u8>)> {
        self.returned.clone()
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_coordinator_drain_authenticates_return_and_exact_account_effects() {
    use crate::owner_close::invoke_coordinator_owner_drain_with;
    use sovereign_protocol_abi::instructions::CoordinatorOwnerCloseInstruction;

    for (fee_mint, mode) in (0..=5)
        .map(|mode| (false, mode))
        .chain((0..=6).map(|mode| (true, mode)))
    {
        let (ids, mut accounts) = fixture(fee_mint);
        accounts[5].is_writable = true;
        if fee_mint {
            install_owner_fee_mint(&accounts);
        }
        let mut backend = OwnerDrainBackend {
            ids,
            accounts: accounts.clone(),
            mode,
            fee_mint,
            returned: None,
            event: None,
            event_calls: 0,
        };
        let result = invoke_coordinator_owner_drain_with(
            &ids.coordinator,
            &ids,
            &accounts,
            &CoordinatorOwnerCloseInstruction::CloseOwnerSovereignV1 {}
                .encode()
                .unwrap(),
            || Ok((Rent::default(), clock())),
            &mut backend,
        );
        if mode == 0 {
            let invoked = result.unwrap();
            assert_eq!(invoked.engine_return().gross_tokens_debited, 807);
            assert_eq!(invoked.engine_return().principal_gor_returned, 50);
            assert_eq!(
                invoked.engine_return().withheld_harvested,
                if fee_mint { 13 } else { 0 }
            );
            invoked.verify_accounts(&accounts).unwrap();
            let mut substituted = accounts.clone();
            substituted[11].key = Box::leak(Box::new(Pubkey::new_unique()));
            assert!(invoked.verify_accounts(&substituted).is_err());
            **accounts[0].try_borrow_mut_lamports().unwrap() += 1;
            assert!(invoked.verify_accounts(&accounts).is_err());
        } else {
            assert!(result.is_err(), "mode {mode}");
        }
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_close_event_is_authenticated_reconciled_and_reports_drain() {
    use crate::owner_close::execute_coordinator_owner_close_with;
    use sovereign_protocol_abi::{
        events::OwnerSovereignClosedV1, instructions::CoordinatorOwnerCloseInstruction,
    };

    for (fee_mint, mode, paused) in [
        (false, 0, false),
        (false, 0, true),
        (true, 0, false),
        (false, 7, false),
        (true, 8, false),
    ] {
        let (ids, mut accounts) = fixture(fee_mint);
        accounts[5].is_writable = true;
        if paused {
            let mut floor: SovereignV2 = load(&accounts, 1);
            let mut pool: EnginePoolV2 = load(&accounts, 2);
            floor.lifecycle = Lifecycle::Paused;
            pool.pool_state = EngineState::Paused;
            store(&accounts, 1, &floor);
            store(&accounts, 2, &pool);
        }
        if fee_mint {
            use spl_token_2022::extension::{
                transfer_fee::TransferFeeConfig, BaseStateWithExtensionsMut, StateWithExtensionsMut,
            };
            use spl_token_2022::state::Mint;
            install_owner_fee_mint(&accounts);
            let mut data = accounts[5].try_borrow_mut_data().unwrap();
            let mut mint = StateWithExtensionsMut::<Mint>::unpack(&mut data).unwrap();
            mint.get_extension_mut::<TransferFeeConfig>()
                .unwrap()
                .withdraw_withheld_authority =
                Some(Pubkey::new_from_array([43; 32])).try_into().unwrap();
        }
        let mut backend = OwnerDrainBackend {
            ids,
            accounts: accounts.clone(),
            mode,
            fee_mint,
            returned: None,
            event: None,
            event_calls: 0,
        };
        let result = execute_coordinator_owner_close_with(
            &ids.coordinator,
            &ids,
            &accounts,
            &CoordinatorOwnerCloseInstruction::CloseOwnerSovereignV1 {}
                .encode()
                .unwrap(),
            || Ok((Rent::default(), clock())),
            &mut backend,
        );
        assert_eq!(backend.event_calls, 1);
        if mode != 0 {
            assert!(result.is_err());
            continue;
        }
        let event = result.unwrap();
        assert_eq!(
            OwnerSovereignClosedV1::decode_cpi(backend.event.as_ref().unwrap()).unwrap(),
            event
        );
        assert_eq!(event.header.sequence, 13);
        assert_eq!(
            (event.header.slot, event.header.unix_timestamp),
            (clock().slot, clock().unix_timestamp)
        );
        assert_eq!(event.original_creator, accounts[0].key.to_bytes());
        assert_eq!(event.current_owner, accounts[0].key.to_bytes());
        assert_eq!(event.token_recipient, accounts[6].key.to_bytes());
        assert_eq!(event.gor_recipient, accounts[0].key.to_bytes());
        assert_eq!(
            event.previous_lifecycle,
            if paused {
                Lifecycle::Paused
            } else {
                Lifecycle::Open
            }
        );
        assert_eq!((event.accounted_tokens, event.token_surplus), (800, 7));
        assert_eq!(
            (event.gor_returned, event.engine_drain.gross_tokens_debited),
            (63, 807)
        );
        assert_eq!(
            event.engine_drain.token_transfer_fee,
            if fee_mint { 19 } else { 0 }
        );
        assert_eq!(
            event.engine_drain.withheld_harvested,
            if fee_mint { 13 } else { 0 }
        );
        assert_eq!(event.withdraw_withheld_authority.present, fee_mint);
        assert_eq!(
            event.withdraw_withheld_authority.key,
            if fee_mint { [43; 32] } else { [0; 32] }
        );
        assert_eq!(
            u32::from(event.remaining_state_accounts),
            event.remaining_bin_arrays + 5
        );
        let mut authority = accounts[11].clone();
        authority.is_signer = true;
        let bytes = backend.event.as_ref().unwrap();
        crate::owner_close::process_owner_close_event_cpi(
            &ids.coordinator,
            &ids.coordinator,
            &[authority.clone()],
            bytes,
        )
        .unwrap();
        assert!(crate::dispatch::process_coordinator(
            &ids.coordinator,
            &ProgramIds {
                engine: Pubkey::new_from_array([99; 32]),
                ..ids
            },
            &[authority.clone()],
            bytes,
        )
        .is_err());
        authority.is_signer = false;
        assert!(crate::owner_close::process_owner_close_event_cpi(
            &ids.coordinator,
            &ids.coordinator,
            &[authority.clone()],
            bytes,
        )
        .is_err());
        authority.is_signer = true;
        authority.is_writable = true;
        assert!(crate::owner_close::process_owner_close_event_cpi(
            &ids.coordinator,
            &ids.coordinator,
            &[authority],
            bytes,
        )
        .is_err());
        let mut malformed = bytes.clone();
        malformed.pop();
        let mut authority = accounts[11].clone();
        authority.is_signer = true;
        assert!(crate::owner_close::process_owner_close_event_cpi(
            &ids.coordinator,
            &ids.coordinator,
            &[authority],
            &malformed,
        )
        .is_err());
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_close_event_rejects_stale_state_before_invocation() {
    use crate::owner_close::{
        complete_owner_close_event_with, invoke_coordinator_owner_drain_with,
    };
    use sovereign_protocol_abi::instructions::CoordinatorOwnerCloseInstruction;
    for wrong_program in [false, true] {
        let (ids, mut accounts) = fixture(false);
        accounts[5].is_writable = true;
        let mut backend = OwnerDrainBackend {
            ids,
            accounts: accounts.clone(),
            mode: 0,
            fee_mint: false,
            returned: None,
            event: None,
            event_calls: 0,
        };
        let invoked = invoke_coordinator_owner_drain_with(
            &ids.coordinator,
            &ids,
            &accounts,
            &CoordinatorOwnerCloseInstruction::CloseOwnerSovereignV1 {}
                .encode()
                .unwrap(),
            || Ok((Rent::default(), clock())),
            &mut backend,
        )
        .unwrap();
        if !wrong_program {
            **accounts[0].try_borrow_mut_lamports().unwrap() += 1;
        }
        let program = if wrong_program {
            ids.engine
        } else {
            ids.coordinator
        };
        assert!(
            complete_owner_close_event_with(&program, &accounts, invoked, &mut backend).is_err()
        );
        assert_eq!(backend.event_calls, 0);
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
fn owner_page_fixture(
    fee_mint: bool,
    caller_is_recipient: bool,
) -> (ProgramIds, Vec<AccountInfo<'static>>) {
    let (ids, accounts, _) = owner_page_fixture_with_destination(fee_mint, caller_is_recipient);
    (ids, accounts)
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
fn owner_page_fixture_with_destination(
    fee_mint: bool,
    caller_is_recipient: bool,
) -> (ProgramIds, Vec<AccountInfo<'static>>, AccountInfo<'static>) {
    use crate::owner_close::execute_coordinator_owner_close_with;
    use sovereign_protocol_abi::{
        accounts::{Bin, BinArray},
        instructions::CoordinatorOwnerCloseInstruction,
    };
    let (ids, mut drained) = fixture(fee_mint);
    drained[5].is_writable = true;
    if fee_mint {
        install_owner_fee_mint(&drained);
    }
    let mut backend = OwnerDrainBackend {
        ids,
        accounts: drained.clone(),
        mode: 0,
        fee_mint,
        returned: None,
        event: None,
        event_calls: 0,
    };
    execute_coordinator_owner_close_with(
        &ids.coordinator,
        &ids,
        &drained,
        &CoordinatorOwnerCloseInstruction::CloseOwnerSovereignV1 {}
            .encode()
            .unwrap(),
        || Ok((Rent::default(), clock())),
        &mut backend,
    )
    .unwrap();
    let page_address = EnginePda::BinArray {
        sovereign: &drained[1].key.to_bytes(),
        page_index: 0,
    }
    .derive(&ids.engine.to_bytes())
    .unwrap();
    let page = BinArray {
        sovereign: drained[1].key.to_bytes(),
        engine_pool: drained[2].key.to_bytes(),
        rent_refund_recipient: drained[0].key.to_bytes(),
        page_index: 0,
        initialized_bins: 128,
        account_version: BinArray::VERSION,
        bump: page_address.bump,
        bins: [Bin {
            original_capacity: 8,
            tokens_remaining: 6,
            gor_locked: 1,
        }; 128],
    };
    let mut recipient = drained[0].clone();
    recipient.is_writable = true;
    recipient.is_signer = caller_is_recipient;
    let mut caller = if caller_is_recipient {
        recipient.clone()
    } else {
        info(Pubkey::new_unique(), system_program::ID, vec![], 1_000_000)
    };
    caller.is_signer = true;
    caller.is_writable = caller_is_recipient;
    let mut page = info(
        Pubkey::new_from_array(page_address.address),
        ids.engine,
        encode_account(&page).unwrap(),
        Rent::default().minimum_balance(BinArray::LEN) + 71,
    );
    page.is_writable = true;
    let mut accounts = vec![
        caller,
        drained[1].clone(),
        drained[2].clone(),
        page,
        recipient,
        drained[3].clone(),
        drained[4].clone(),
        drained[5].clone(),
        drained[7].clone(),
        drained[8].clone(),
        drained[10].clone(),
        drained[11].clone(),
        drained[12].clone(),
    ];
    for (role, account) in accounts.iter_mut().enumerate().skip(1) {
        account.is_writable = matches!(role, 1..=4);
        if role != 4 {
            account.is_signer = false;
        }
    }
    (ids, accounts, drained[6].clone())
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_page_preflight_preserves_payer_and_accepts_late_donations() {
    use crate::owner_page_cleanup::prepare_owner_page_close;
    use sovereign_protocol_abi::instructions::CoordinatorOwnerPageCloseInstruction;
    for fee_mint in [false, true] {
        for alias in [false, true] {
            let (ids, accounts) = owner_page_fixture(fee_mint, alias);
            if fee_mint {
                use spl_token_2022::extension::{
                    transfer_fee::TransferFeeAmount, BaseStateWithExtensionsMut,
                    StateWithExtensionsMut,
                };
                let mut data = accounts[6].try_borrow_mut_data().unwrap();
                let mut token = StateWithExtensionsMut::<Account>::unpack(&mut data).unwrap();
                token.base.amount = 11;
                token.pack_base();
                token
                    .get_extension_mut::<TransferFeeAmount>()
                    .unwrap()
                    .withheld_amount = 23.into();
            } else {
                accounts[6].try_borrow_mut_data().unwrap()[64..72]
                    .copy_from_slice(&11u64.to_le_bytes());
            }
            **accounts[5].try_borrow_mut_lamports().unwrap() += 17;
            let request =
                CoordinatorOwnerPageCloseInstruction::CloseOwnerBinArrayV1 { page_index: 0 }
                    .encode()
                    .unwrap();
            let prepared =
                prepare_owner_page_close(&ids.coordinator, &ids, &accounts, &request).unwrap();
            assert_eq!(prepared.page_index, 0);
            assert_eq!(
                (prepared.previous_open_count, prepared.remaining_open_count),
                (1, 0)
            );
            assert_eq!(prepared.rent_recovered, accounts[3].lamports());
            assert_eq!(
                prepared
                    .engine_return
                    .snapshot
                    .actual_spendable_token_vault_balance,
                11
            );
            assert_eq!(
                prepared.engine_return.snapshot.token_vault_withheld_amount,
                if fee_mint { 23 } else { 0 }
            );
            assert_eq!(
                prepared.engine_return.snapshot.actual_gor_vault_balance,
                accounts[5].lamports()
            );
            prepared.verify_preimage(&accounts).unwrap();
            **accounts[4].try_borrow_mut_lamports().unwrap() += 1;
            assert!(prepared.verify_preimage(&accounts).is_err());
        }
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_page_preflight_rejects_redirects_invalid_state_and_overflow() {
    use crate::owner_page_cleanup::prepare_owner_page_close;
    use sovereign_protocol_abi::instructions::CoordinatorOwnerPageCloseInstruction;
    for case in 0..13 {
        let (ids, mut accounts) = owner_page_fixture(false, false);
        let page_index = if case == 1 { 1 } else { 0 };
        match case {
            0 => accounts[4] = info(Pubkey::new_unique(), system_program::ID, vec![], 1),
            2 => accounts[0].is_signer = false,
            3 => accounts[3].is_writable = false,
            4 => **accounts[4].try_borrow_mut_lamports().unwrap() = u64::MAX,
            5 => {
                let mut pool: EnginePoolV2 = load(&accounts, 2);
                pool.open_bin_array_count = 0;
                store(&accounts, 2, &pool);
            }
            6 => accounts[7].key = Box::leak(Box::new(Pubkey::new_unique())),
            7 => accounts[9] = accounts[8].clone(),
            8 => {
                let mut coordinator: SovereignOwnershipV1 = load(&accounts, 8);
                let mut engine: EngineOwnershipV1 = load(&accounts, 9);
                coordinator.authority.permanently_locked = true;
                coordinator.authority.ownership_revision = 1;
                coordinator.sale_nonce = 1;
                engine.authority = coordinator.authority.clone();
                store(&accounts, 8, &coordinator);
                store(&accounts, 9, &engine);
            }
            9 => {
                let mut engine: EngineOwnershipV1 = load(&accounts, 9);
                engine.authority.current_owner = [41; 32];
                engine.authority.permanently_locked = true;
                engine.authority.ownership_revision = 2;
                store(&accounts, 9, &engine);
            }
            10 => {
                let mut page: sovereign_protocol_abi::accounts::BinArray = load(&accounts, 3);
                page.rent_refund_recipient = [42; 32];
                store(&accounts, 3, &page);
            }
            11 => {
                let mut floor: SovereignV2 = load(&accounts, 1);
                floor.event_sequence = u64::MAX;
                store(&accounts, 1, &floor);
            }
            12 => {
                let mut floor: SovereignV2 = load(&accounts, 1);
                floor.remaining_bin_arrays = 0;
                store(&accounts, 1, &floor);
            }
            _ => {}
        }
        if case == 0 {
            accounts[4].is_writable = true;
        }
        let request = CoordinatorOwnerPageCloseInstruction::CloseOwnerBinArrayV1 { page_index }
            .encode()
            .unwrap();
        assert!(
            prepare_owner_page_close(&ids.coordinator, &ids, &accounts, &request).is_err(),
            "case {case}"
        );
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_engine_page_close_reconciles_rent_aliases_and_return() {
    use crate::owner_page_cleanup::execute_engine_owner_page_close_with;
    use sovereign_protocol_abi::{
        instructions::EngineOwnerPageCloseInstruction,
        return_data::{decode_engine_return, CloseBinArray, RuntimeReturn},
    };
    for fee_mint in [false, true] {
        for alias in [false, true] {
            let (ids, coordinator_accounts) = owner_page_fixture(fee_mint, alias);
            let mut accounts = coordinator_accounts[..11].to_vec();
            accounts[1].is_signer = true;
            accounts[1].is_writable = false;
            if fee_mint {
                use spl_token_2022::extension::{
                    transfer_fee::TransferFeeAmount, BaseStateWithExtensionsMut,
                    StateWithExtensionsMut,
                };
                let mut data = accounts[6].try_borrow_mut_data().unwrap();
                let mut token = StateWithExtensionsMut::<Account>::unpack(&mut data).unwrap();
                token.base.amount = 11;
                token.pack_base();
                token
                    .get_extension_mut::<TransferFeeAmount>()
                    .unwrap()
                    .withheld_amount = 23.into();
            } else {
                accounts[6].try_borrow_mut_data().unwrap()[64..72]
                    .copy_from_slice(&11u64.to_le_bytes());
            }
            **accounts[5].try_borrow_mut_lamports().unwrap() += 17;
            let request = EngineOwnerPageCloseInstruction::CloseOwnerBinArrayV1 { page_index: 0 }
                .encode()
                .unwrap();
            let page_balance = accounts[3].lamports();
            let recipient_before = accounts[4].lamports();
            let caller_before = accounts[0].lamports();
            let floor_before = accounts[1].try_borrow_data().unwrap().to_vec();
            let mut returned = None;
            execute_engine_owner_page_close_with(
                &ids.engine,
                &ids,
                &accounts,
                &request,
                |page, recipient, owner| {
                    assert_eq!(owner, &ids.engine);
                    assert_eq!(load::<EnginePoolV2>(&accounts, 2).open_bin_array_count, 0);
                    **recipient.try_borrow_mut_lamports().unwrap() += page.lamports();
                    **page.try_borrow_mut_lamports().unwrap() = 0;
                    *page.try_borrow_mut_data().unwrap() = &mut [];
                    page.assign(&system_program::ID);
                    Ok(())
                },
                |data| returned = Some(data.to_vec()),
            )
            .unwrap();
            assert_eq!(accounts[4].lamports(), recipient_before + page_balance);
            assert_eq!(
                accounts[0].lamports(),
                caller_before + if alias { page_balance } else { 0 }
            );
            assert_eq!(&**accounts[1].try_borrow_data().unwrap(), floor_before);
            let bytes = returned.unwrap();
            let payload: CloseBinArray = decode_engine_return(
                Some(RuntimeReturn {
                    program: &ids.engine.to_bytes(),
                    data: &bytes,
                }),
                &ids.engine.to_bytes(),
                &accounts[1].key.to_bytes(),
                &accounts[2].key.to_bytes(),
            )
            .unwrap();
            assert_eq!(payload.page_index, 0);
            assert_eq!(payload.rent_recovered, page_balance);
            assert_eq!(
                (payload.previous_open_count, payload.new_open_count),
                (1, 0)
            );
            assert_eq!(payload.snapshot.open_bin_array_count, 0);
            assert_eq!(
                payload.snapshot.actual_gor_vault_balance,
                accounts[5].lamports()
            );
            assert_eq!(payload.snapshot.actual_spendable_token_vault_balance, 11);
            assert_eq!(
                payload.snapshot.token_vault_withheld_amount,
                if fee_mint { 23 } else { 0 }
            );
        }
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_engine_page_close_rejects_missing_authority_and_corrupt_effects() {
    use crate::owner_page_cleanup::execute_engine_owner_page_close_with;
    use sovereign_protocol_abi::instructions::EngineOwnerPageCloseInstruction;
    for mode in 0..9 {
        let (ids, coordinator_accounts) = owner_page_fixture(false, false);
        let mut accounts = coordinator_accounts[..11].to_vec();
        accounts[1].is_signer = mode != 0;
        accounts[1].is_writable = false;
        if mode == 6 {
            accounts[4] = info(Pubkey::new_unique(), system_program::ID, vec![], 1);
            accounts[4].is_writable = true;
        }
        if mode == 8 {
            accounts[0].is_signer = false;
        }
        let request = EngineOwnerPageCloseInstruction::CloseOwnerBinArrayV1 { page_index: 0 }
            .encode()
            .unwrap();
        let mut published = false;
        let mut close_called = false;
        let result = execute_engine_owner_page_close_with(
            if mode == 7 {
                &ids.coordinator
            } else {
                &ids.engine
            },
            &ids,
            &accounts,
            &request,
            |page, recipient, _| {
                close_called = true;
                if mode == 1 {
                    return Ok(());
                }
                if mode == 2 {
                    return Err(RuntimeError::Program(ProgramError::Custom(997)));
                }
                **recipient.try_borrow_mut_lamports().unwrap() += page.lamports();
                **page.try_borrow_mut_lamports().unwrap() = 0;
                *page.try_borrow_mut_data().unwrap() = &mut [];
                page.assign(&system_program::ID);
                if mode == 3 {
                    **recipient.try_borrow_mut_lamports().unwrap() -= 1;
                }
                if mode == 4 {
                    accounts[5].try_borrow_mut_data().unwrap()[0] ^= 1;
                }
                if mode == 5 {
                    accounts[2].try_borrow_mut_data().unwrap()[0] ^= 1;
                }
                Ok(())
            },
            |_| published = true,
        );
        assert!(result.is_err(), "mode {mode}");
        assert!(!published, "mode {mode}");
        assert_eq!(close_called, (1..=5).contains(&mode), "mode {mode}");
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
struct OwnerPageBackend {
    ids: ProgramIds,
    accounts: Vec<AccountInfo<'static>>,
    mode: u8,
    expected_return: Vec<u8>,
    returned: Option<(Pubkey, Vec<u8>)>,
    calls: usize,
    event_calls: usize,
    event: Option<Vec<u8>>,
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
impl crate::cpi::CpiBackend for OwnerPageBackend {
    fn current_slot(&mut self) -> Result<u64, RuntimeError> {
        Ok(clock().slot)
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
            self.event_calls += 1;
            assert_eq!(
                Pubkey::create_program_address(seeds[0], &self.ids.coordinator).unwrap(),
                *self.accounts[11].key
            );
            if self.mode == 9 {
                return Err(ProgramError::Custom(998));
            }
            let mut authority = infos[0].clone();
            authority.is_signer = true;
            crate::dispatch::process_coordinator(
                &self.ids.coordinator,
                &self.ids,
                &[authority],
                &instruction.data,
            )
            .map_err(|_| ProgramError::Custom(996))?;
            if self.mode == 10 {
                **self.accounts[4].try_borrow_mut_lamports().unwrap() += 1;
            }
            self.event = Some(instruction.data.clone());
            return Ok(());
        }
        self.calls += 1;
        assert_eq!(instruction.program_id, self.ids.engine);
        assert_eq!(
            Pubkey::create_program_address(seeds[0], &self.ids.coordinator).unwrap(),
            *self.accounts[1].key
        );
        if self.mode == 1 {
            return Ok(());
        }
        if self.mode == 4 {
            return Err(ProgramError::Custom(999));
        }
        if self.mode == 6 {
            self.returned = Some((self.ids.engine, self.expected_return.clone()));
            return Ok(());
        }
        let child: Vec<_> = infos
            .iter()
            .zip(&instruction.accounts)
            .map(|(account, meta)| {
                let mut account = account.clone();
                account.is_signer = meta.is_signer;
                account.is_writable = meta.is_writable;
                account
            })
            .collect();
        let mut bytes = None;
        crate::owner_page_cleanup::execute_engine_owner_page_close_with(
            &self.ids.engine,
            &self.ids,
            &child,
            &instruction.data,
            |page, recipient, _| {
                **recipient.try_borrow_mut_lamports().unwrap() += page.lamports();
                **page.try_borrow_mut_lamports().unwrap() = 0;
                *page.try_borrow_mut_data().unwrap() = &mut [];
                page.assign(&system_program::ID);
                Ok(())
            },
            |data| bytes = Some(data.to_vec()),
        )
        .map_err(|_| ProgramError::Custom(997))?;
        let mut bytes = bytes.unwrap();
        if self.mode == 2 {
            bytes[sovereign_protocol_abi::return_data::ENGINE_HEADER_LEN] ^= 1;
        }
        if self.mode == 3 {
            self.accounts[5].try_borrow_mut_data().unwrap()[0] ^= 1;
        }
        if self.mode == 7 {
            **self.accounts[4].try_borrow_mut_lamports().unwrap() -= 1;
        }
        if self.mode == 8 {
            self.accounts[1].try_borrow_mut_data().unwrap()[0] ^= 1;
        }
        self.returned = Some((
            if self.mode == 5 {
                self.ids.coordinator
            } else {
                self.ids.engine
            },
            bytes,
        ));
        Ok(())
    }

    fn get_return_data(&mut self) -> Option<(Pubkey, Vec<u8>)> {
        self.returned.clone()
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_coordinator_page_close_reconciles_signed_cpi_and_engine_return() {
    use crate::owner_page_cleanup::{
        invoke_coordinator_owner_page_close_with, prepare_owner_page_close,
    };
    use sovereign_protocol_abi::{
        instructions::CoordinatorOwnerPageCloseInstruction, return_data::encode_engine_return,
    };
    for (fee_mint, alias, mode) in [
        (false, false, 0),
        (false, true, 0),
        (true, false, 0),
        (true, true, 0),
    ]
    .into_iter()
    .chain((1..=8).map(|mode| (false, false, mode)))
    {
        let (ids, accounts) = owner_page_fixture(fee_mint, alias);
        let request = CoordinatorOwnerPageCloseInstruction::CloseOwnerBinArrayV1 { page_index: 0 }
            .encode()
            .unwrap();
        let prepared =
            prepare_owner_page_close(&ids.coordinator, &ids, &accounts, &request).unwrap();
        let expected_return = encode_engine_return(
            &accounts[1].key.to_bytes(),
            &accounts[2].key.to_bytes(),
            &prepared.engine_return,
        )
        .unwrap();
        let floor_before: SovereignV2 = load(&accounts, 1);
        let recipient_before = accounts[4].lamports();
        let recovered = accounts[3].lamports();
        let mut backend = OwnerPageBackend {
            ids,
            accounts: accounts.clone(),
            mode,
            expected_return,
            returned: None,
            calls: 0,
            event_calls: 0,
            event: None,
        };
        let result = invoke_coordinator_owner_page_close_with(
            &ids.coordinator,
            &ids,
            &accounts,
            &request,
            &mut backend,
        );
        assert_eq!(backend.calls, 1, "mode {mode}");
        if mode != 0 {
            assert!(result.is_err(), "mode {mode}");
            continue;
        }
        let invoked = result.unwrap();
        assert_eq!(invoked.engine_return(), &prepared.engine_return);
        assert_eq!(accounts[4].lamports(), recipient_before + recovered);
        let floor_after: SovereignV2 = load(&accounts, 1);
        assert_eq!(floor_after.remaining_bin_arrays, 0);
        assert_eq!(floor_after.event_sequence, floor_before.event_sequence + 1);
        assert_eq!(
            floor_after.cumulative_cleanup_rent,
            floor_before.cumulative_cleanup_rent + recovered
        );
        invoked.verify_accounts(&accounts).unwrap();
        **accounts[4].try_borrow_mut_lamports().unwrap() += 1;
        assert!(invoked.verify_accounts(&accounts).is_err());
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_coordinator_page_close_rejects_bad_inputs_before_cpi() {
    use crate::owner_page_cleanup::invoke_coordinator_owner_page_close_with;
    use sovereign_protocol_abi::instructions::CoordinatorOwnerPageCloseInstruction;
    for mode in 0..4 {
        let (ids, mut accounts) = owner_page_fixture(false, false);
        match mode {
            0 => accounts[0].is_signer = false,
            1 => {
                accounts[4] = info(Pubkey::new_unique(), system_program::ID, vec![], 1);
                accounts[4].is_writable = true;
            }
            2 => accounts[10].executable = false,
            _ => {}
        }
        let request = CoordinatorOwnerPageCloseInstruction::CloseOwnerBinArrayV1 { page_index: 0 }
            .encode()
            .unwrap();
        let mut backend = OwnerPageBackend {
            ids,
            accounts: accounts.clone(),
            mode: 0,
            expected_return: vec![],
            returned: None,
            calls: 0,
            event_calls: 0,
            event: None,
        };
        let program = if mode == 3 {
            &ids.engine
        } else {
            &ids.coordinator
        };
        assert!(
            invoke_coordinator_owner_page_close_with(
                program,
                &ids,
                &accounts,
                &request,
                &mut backend
            )
            .is_err(),
            "mode {mode}"
        );
        assert_eq!(backend.calls, 0, "mode {mode}");
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_page_close_event_authenticates_and_reports_cleanup() {
    use crate::owner_page_cleanup::execute_coordinator_owner_page_close_with;
    use sovereign_protocol_abi::{
        events::OwnerSovereignPageClosedV1, instructions::CoordinatorOwnerPageCloseInstruction,
    };
    for (fee_mint, alias, mode) in [
        (false, false, 0),
        (false, true, 0),
        (true, false, 0),
        (true, true, 0),
        (false, false, 9),
        (false, true, 10),
    ]
    .into_iter()
    .chain((1..=8).map(|mode| (false, false, mode)))
    {
        let (ids, accounts) = owner_page_fixture(fee_mint, alias);
        let request = CoordinatorOwnerPageCloseInstruction::CloseOwnerBinArrayV1 { page_index: 0 }
            .encode()
            .unwrap();
        let before: SovereignV2 = load(&accounts, 1);
        let recovered = accounts[3].lamports();
        let mut backend = OwnerPageBackend {
            ids,
            accounts: accounts.clone(),
            mode,
            expected_return: vec![],
            returned: None,
            calls: 0,
            event_calls: 0,
            event: None,
        };
        let result = execute_coordinator_owner_page_close_with(
            &ids.coordinator,
            &ids,
            &accounts,
            &request,
            || Ok(clock()),
            &mut backend,
        );
        assert_eq!(
            (backend.calls, backend.event_calls),
            (1, usize::from(mode == 0 || mode >= 9))
        );
        if mode != 0 {
            assert!(result.is_err(), "mode {mode}");
            continue;
        }
        let event = result.unwrap();
        let bytes = backend.event.unwrap();
        assert_eq!(
            OwnerSovereignPageClosedV1::decode_cpi(&bytes).unwrap(),
            event
        );
        assert_eq!(event.header.sovereign_id, before.sovereign_id);
        assert_eq!(event.header.sequence, before.event_sequence + 1);
        assert_eq!(
            (event.header.slot, event.header.unix_timestamp),
            (clock().slot, clock().unix_timestamp)
        );
        assert_eq!(event.caller, accounts[0].key.to_bytes());
        assert_eq!(event.bin_array, accounts[3].key.to_bytes());
        assert_eq!(event.rent_refund_recipient, accounts[4].key.to_bytes());
        assert_eq!(event.recovered_lamports, recovered);
        assert_eq!((event.previous_open_count, event.new_open_count), (1, 0));
        assert_eq!(
            event.cumulative_cleanup_rent,
            before.cumulative_cleanup_rent + recovered
        );
        let mut authority = accounts[11].clone();
        assert!(crate::dispatch::process_coordinator(
            &ids.coordinator,
            &ids,
            &[authority.clone()],
            &bytes
        )
        .is_err());
        authority.is_signer = true;
        assert!(crate::dispatch::process_coordinator(
            &ids.coordinator,
            &ids,
            &[authority.clone()],
            &bytes
        )
        .is_ok());
        assert!(crate::dispatch::process_coordinator(
            &ids.coordinator,
            &ids,
            &[authority.clone()],
            &bytes[..bytes.len() - 1]
        )
        .is_err());
        let wrong = ProgramIds {
            engine: Pubkey::new_unique(),
            ..ids
        };
        assert!(crate::dispatch::process_coordinator(
            &ids.coordinator,
            &wrong,
            &[authority],
            &bytes
        )
        .is_err());
        assert!(
            sovereign_protocol_abi::events::BusinessSovereignPageClosedV1::decode_cpi(&bytes)
                .is_err()
        );
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_page_close_event_rejects_stale_accounts_before_invocation() {
    use crate::owner_page_cleanup::{
        complete_owner_page_close_event_with, invoke_coordinator_owner_page_close_with,
    };
    use sovereign_protocol_abi::instructions::CoordinatorOwnerPageCloseInstruction;
    for mode in 0..3 {
        let (ids, accounts) = owner_page_fixture(false, false);
        let request = CoordinatorOwnerPageCloseInstruction::CloseOwnerBinArrayV1 { page_index: 0 }
            .encode()
            .unwrap();
        let mut backend = OwnerPageBackend {
            ids,
            accounts: accounts.clone(),
            mode: 0,
            expected_return: vec![],
            returned: None,
            calls: 0,
            event_calls: 0,
            event: None,
        };
        let invoked = invoke_coordinator_owner_page_close_with(
            &ids.coordinator,
            &ids,
            &accounts,
            &request,
            &mut backend,
        )
        .unwrap();
        if mode == 0 {
            **accounts[4].try_borrow_mut_lamports().unwrap() += 1;
        }
        let program = if mode == 1 {
            &ids.engine
        } else {
            &ids.coordinator
        };
        assert!(complete_owner_page_close_event_with(
            program,
            &accounts,
            invoked,
            || if mode == 2 {
                Err(RuntimeError::Program(ProgramError::Custom(995)))
            } else {
                Ok(clock())
            },
            &mut backend
        )
        .is_err());
        assert_eq!(backend.event_calls, 0);
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
fn owner_final_fixture(
    fee_mint: bool,
    caller_is_owner: bool,
) -> (ProgramIds, Vec<AccountInfo<'static>>) {
    use crate::owner_page_cleanup::execute_coordinator_owner_page_close_with;
    use sovereign_protocol_abi::{
        accounts::SovereignName, instructions::CoordinatorOwnerPageCloseInstruction,
    };
    let (ids, pages, destination) = owner_page_fixture_with_destination(fee_mint, caller_is_owner);
    let request = CoordinatorOwnerPageCloseInstruction::CloseOwnerBinArrayV1 { page_index: 0 }
        .encode()
        .unwrap();
    let mut backend = OwnerPageBackend {
        ids,
        accounts: pages.clone(),
        mode: 0,
        expected_return: vec![],
        returned: None,
        calls: 0,
        event_calls: 0,
        event: None,
    };
    execute_coordinator_owner_page_close_with(
        &ids.coordinator,
        &ids,
        &pages,
        &request,
        || Ok(clock()),
        &mut backend,
    )
    .unwrap();
    let mut floor: SovereignV2 = load(&pages, 1);
    let address = CoordinatorPda::SovereignName {
        creator: &floor.creator,
        normalized_name_hash: &floor.normalized_name_hash,
    }
    .derive(&ids.coordinator.to_bytes())
    .unwrap();
    floor.sovereign_name = address.address;
    store(&pages, 1, &floor);
    let name = SovereignName {
        account_version: SovereignName::VERSION,
        bump: address.bump,
        creator: floor.creator,
        normalized_name_hash: floor.normalized_name_hash,
        sovereign: pages[1].key.to_bytes(),
        rent_refund_recipient: floor.creator,
    };
    let mut accounts = vec![
        pages[0].clone(),
        pages[1].clone(),
        info(
            Pubkey::new_from_array(address.address),
            ids.coordinator,
            encode_account(&name).unwrap(),
            Rent::default().minimum_balance(SovereignName::LEN),
        ),
        pages[2].clone(),
        pages[5].clone(),
        pages[6].clone(),
        pages[7].clone(),
        destination,
        pages[8].clone(),
        pages[9].clone(),
        info(*pages[7].owner, bpf_loader::ID, vec![], 1),
        pages[10].clone(),
        pages[4].clone(),
        pages[4].clone(),
        pages[11].clone(),
        pages[12].clone(),
    ];
    accounts[10].executable = true;
    for (role, account) in accounts.iter_mut().enumerate() {
        account.is_writable = matches!(role, 1..=9 | 12 | 13) || (role == 0 && caller_is_owner);
        account.is_signer = role == 0 || (caller_is_owner && matches!(role, 12 | 13));
    }
    (ids, accounts)
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
fn final_request() -> Vec<u8> {
    sovereign_protocol_abi::instructions::CoordinatorOwnerFinalCleanupInstruction::FinalizeOwnerSovereignV1 {}
        .encode()
        .unwrap()
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
fn final_preflight(
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
) -> Result<crate::owner_final_cleanup::PreparedOwnerFinalCleanup, RuntimeError> {
    crate::owner_final_cleanup::prepare_owner_final_cleanup_with(
        &ids.coordinator,
        ids,
        accounts,
        &final_request(),
        || Ok((Rent::default(), clock())),
    )
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_final_preflight_plans_late_assets_and_aliased_rent() {
    use solana_program_pack::Pack;
    for fee_mint in [false, true] {
        for alias in [false, true] {
            let (ids, accounts) = owner_final_fixture(fee_mint, alias);
            let mut source =
                Account::unpack(&accounts[5].try_borrow_data().unwrap()[..Account::LEN]).unwrap();
            source.amount = 123;
            let bytes = crate::token_vault::tests::account_bytes(
                source,
                fee_mint,
                if fee_mint { Some(13) } else { None },
            );
            *accounts[5].try_borrow_mut_data().unwrap() = Box::leak(bytes.into_boxed_slice());
            **accounts[4].try_borrow_mut_lamports().unwrap() += 29;
            let owner_before = accounts[13].lamports();
            let expected_rent = [1usize, 2, 3, 5, 8, 9]
                .iter()
                .map(|&role| accounts[role].lamports())
                .sum::<u64>()
                + Rent::default().minimum_balance(GorVault::LEN);
            let prepared = final_preflight(&ids, &accounts).unwrap();
            assert_eq!(prepared.late_assets.transfer.amounts().gross, 123);
            assert_eq!(
                prepared.late_assets.transfer.amounts().withheld,
                if fee_mint { 4 } else { 0 }
            );
            assert_eq!(
                prepared.late_assets.transfer.amounts().net,
                if fee_mint { 119 } else { 123 }
            );
            assert_eq!(prepared.late_assets.late_gor, 29);
            assert_eq!(
                prepared.late_assets.vault_withheld_to_harvest,
                if fee_mint { 13 } else { 0 }
            );
            assert_eq!(
                prepared.late_assets.mint_withheld_after,
                if fee_mint { Some(26) } else { None }
            );
            assert_eq!(prepared.total_rent_recovered, expected_rent);
            assert_eq!(prepared.owner_after, owner_before + 29 + expected_rent);
            assert_eq!(prepared.rent_recipient_after, prepared.owner_after);
            prepared.verify_preimage(&accounts).unwrap();
            **accounts[4].try_borrow_mut_lamports().unwrap() += 1;
            assert!(prepared.verify_preimage(&accounts).is_err());
        }
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_final_preflight_checks_mint_and_destination_overflow() {
    use spl_token_2022::extension::{
        transfer_fee::{TransferFeeAmount, TransferFeeConfig},
        BaseStateWithExtensionsMut, StateWithExtensionsMut,
    };
    use spl_token_2022::state::Mint;
    for mode in 0..2 {
        let (ids, accounts) = owner_final_fixture(true, false);
        {
            let mut data = accounts[5].try_borrow_mut_data().unwrap();
            let mut source = StateWithExtensionsMut::<Account>::unpack(&mut data).unwrap();
            source.base.amount = 123;
            source.pack_base();
            source
                .get_extension_mut::<TransferFeeAmount>()
                .unwrap()
                .withheld_amount = 1.into();
        }
        if mode == 0 {
            let mut data = accounts[6].try_borrow_mut_data().unwrap();
            let mut mint = StateWithExtensionsMut::<Mint>::unpack(&mut data).unwrap();
            mint.get_extension_mut::<TransferFeeConfig>()
                .unwrap()
                .withheld_amount = u64::MAX.into();
        } else {
            let mut data = accounts[7].try_borrow_mut_data().unwrap();
            let mut destination = StateWithExtensionsMut::<Account>::unpack(&mut data).unwrap();
            destination.base.amount = u64::MAX;
            destination.pack_base();
        }
        assert!(final_preflight(&ids, &accounts).is_err(), "mode {mode}");
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_final_preflight_rejects_substitutions_invalid_state_and_overflow() {
    for case in 0..15 {
        let (ids, mut accounts) = owner_final_fixture(false, false);
        let mut floor: SovereignV2 = load(&accounts, 1);
        let mut pool: EnginePoolV2 = load(&accounts, 3);
        match case {
            0 => accounts[12].key = Box::leak(Box::new(Pubkey::new_unique())),
            1 => accounts[13].key = Box::leak(Box::new(Pubkey::new_unique())),
            2 => accounts[2].key = Box::leak(Box::new(Pubkey::new_unique())),
            3 => accounts[5].key = Box::leak(Box::new(Pubkey::new_unique())),
            4 => accounts[7].key = Box::leak(Box::new(Pubkey::new_unique())),
            5 => floor.remaining_bin_arrays = 1,
            6 => pool.open_bin_array_count = 1,
            7 => floor.remaining_vaults = 1,
            8 => floor.event_sequence = u64::MAX,
            9 => {
                let mut name: sovereign_protocol_abi::accounts::SovereignName = load(&accounts, 2);
                name.rent_refund_recipient = [99; 32];
                store(&accounts, 2, &name);
            }
            10 => {
                let mut co: SovereignOwnershipV1 = load(&accounts, 8);
                let mut en: EngineOwnershipV1 = load(&accounts, 9);
                co.authority.permanently_locked = true;
                co.authority.ownership_revision = 1;
                co.sale_nonce = 1;
                en.authority = co.authority.clone();
                store(&accounts, 8, &co);
                store(&accounts, 9, &en);
            }
            11 => {
                let mut ownership: EngineOwnershipV1 = load(&accounts, 9);
                ownership.authority.original_creator = [99; 32];
                ownership.authority.current_owner = [99; 32];
                store(&accounts, 9, &ownership);
            }
            12 => {
                **accounts[4].try_borrow_mut_lamports().unwrap() += 1;
                **accounts[13].try_borrow_mut_lamports().unwrap() = u64::MAX - 1;
            }
            13 => accounts[6].is_writable = false,
            _ => accounts[11].key = Box::leak(Box::new(Pubkey::new_unique())),
        }
        store(&accounts, 1, &floor);
        store(&accounts, 3, &pool);
        assert!(final_preflight(&ids, &accounts).is_err(), "case {case}");
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_engine_final_cleanup_reconciles_assets_closures_and_failures() {
    use crate::owner_final_cleanup::execute_engine_owner_final_cleanup_with;
    use solana_program_pack::Pack;
    use sovereign_protocol_abi::{
        instructions::EngineOwnerFinalCleanupInstruction,
        return_data::{decode_engine_return, ClosePoolAndVaults, RuntimeReturn},
    };
    use spl_token_2022::extension::{
        transfer_fee::TransferFeeAmount, BaseStateWithExtensionsMut, StateWithExtensionsMut,
    };
    for (fee_mint, alias, mode, tokens) in [
        (false, false, 0, 123),
        (false, true, 0, 123),
        (true, false, 0, 123),
        (true, true, 0, 123),
        (false, false, 0, 0),
        (true, false, 0, 0),
        (false, false, 1, 123),
        (true, false, 2, 123),
        (false, false, 3, 123),
        (false, false, 4, 123),
        (false, false, 5, 123),
        (false, false, 6, 123),
    ] {
        let (ids, coordinator) = owner_final_fixture(fee_mint, alias);
        let mut accounts = coordinator[..14].to_vec();
        accounts[1].is_signer = true;
        accounts[1].is_writable = false;
        accounts[2].is_writable = false;
        accounts[8].is_writable = false;
        {
            let mut data = accounts[5].try_borrow_mut_data().unwrap();
            if fee_mint {
                let mut vault = StateWithExtensionsMut::<Account>::unpack(&mut data).unwrap();
                vault.base.amount = tokens;
                vault.pack_base();
                vault
                    .get_extension_mut::<TransferFeeAmount>()
                    .unwrap()
                    .withheld_amount = 13.into();
            } else {
                data[64..72].copy_from_slice(&tokens.to_le_bytes());
            }
        }
        **accounts[4].try_borrow_mut_lamports().unwrap() += 29;
        let recipient_before = accounts[12].lamports();
        let engine_recovered = [3usize, 4, 5, 9]
            .iter()
            .map(|&i| accounts[i].lamports())
            .sum::<u64>();
        let mut returned = None;
        let instruction = EngineOwnerFinalCleanupInstruction::CloseOwnerPoolAndVaultsV1 {}
            .encode()
            .unwrap();
        let result = execute_engine_owner_final_cleanup_with(
            &ids.engine,
            &ids,
            &accounts,
            &instruction,
            || Ok((Rent::default(), clock())),
            |ix, infos, seeds| {
                if mode == 1 {
                    return Ok(());
                }
                if mode == 4 {
                    return Err(ProgramError::Custom(993));
                }
                if seeds.is_empty() {
                    if mode == 2 {
                        return Ok(());
                    }
                    return spl_token_2022::processor::Processor::process(
                        &ix.program_id,
                        &infos[..2],
                        &ix.data,
                    );
                }
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &ids.engine).unwrap(),
                    *accounts[3].key,
                );
                match ix.data[0] {
                    12 => {
                        if fee_mint {
                            for (role, debit, credit, fee) in [(0, 123, 0, 0), (2, 0, 119, 4)] {
                                let mut data = infos[role].try_borrow_mut_data()?;
                                let mut token =
                                    StateWithExtensionsMut::<Account>::unpack(&mut data)?;
                                token.base.amount = token.base.amount - debit + credit;
                                token.pack_base();
                                let extension = token.get_extension_mut::<TransferFeeAmount>()?;
                                extension.withheld_amount =
                                    (u64::from(extension.withheld_amount) + fee).into();
                            }
                        } else {
                            for (role, debit, credit) in [(0, 123, 0), (2, 0, 123)] {
                                let mut data = infos[role].try_borrow_mut_data()?;
                                let mut token = Account::unpack(&data)?;
                                token.amount = token.amount - debit + credit;
                                Account::pack(token, &mut data)?;
                            }
                        }
                        if mode == 5 {
                            **accounts[0].try_borrow_mut_lamports()? += 1;
                        }
                    }
                    9 => {
                        assert_eq!(
                            accounts[4].lamports(),
                            Rent::default().minimum_balance(GorVault::LEN)
                        );
                        assert_eq!(accounts[13].lamports(), recipient_before + 29);
                        if mode == 3 {
                            return Ok(());
                        }
                        **infos[1].try_borrow_mut_lamports()? += infos[0].lamports();
                        **infos[0].try_borrow_mut_lamports()? = 0;
                        *infos[0].try_borrow_mut_data()? = &mut [];
                        infos[0].assign(&system_program::ID);
                    }
                    _ => panic!("unexpected token instruction"),
                }
                Ok(())
            },
            |account, recipient, _| {
                if mode == 6 {
                    return Ok(());
                }
                **recipient
                    .try_borrow_mut_lamports()
                    .map_err(RuntimeError::Program)? += account.lamports();
                **account
                    .try_borrow_mut_lamports()
                    .map_err(RuntimeError::Program)? = 0;
                *account
                    .try_borrow_mut_data()
                    .map_err(RuntimeError::Program)? = &mut [];
                account.assign(&system_program::ID);
                Ok(())
            },
            |bytes| returned = Some(bytes.to_vec()),
        );
        if mode != 0 {
            assert!(result.is_err(), "mode {mode}");
            assert!(returned.is_none(), "mode {mode}");
            continue;
        }
        result.unwrap();
        assert_eq!(accounts[12].lamports(), recipient_before + engine_recovered);
        assert!([3usize, 4, 5, 9]
            .iter()
            .all(|&role| crate::account_close::closed(&accounts[role])));
        let bytes = returned.unwrap();
        let producer = ids.engine.to_bytes();
        let output = decode_engine_return::<ClosePoolAndVaults>(
            Some(RuntimeReturn {
                program: &producer,
                data: &bytes,
            }),
            &producer,
            &accounts[1].key.to_bytes(),
            &accounts[3].key.to_bytes(),
        )
        .unwrap();
        assert_eq!(output.late_gross_tokens_debited, tokens);
        assert_eq!(
            output.late_token_transfer_fee,
            if fee_mint && tokens != 0 { 4 } else { 0 }
        );
        assert_eq!(
            output.late_withheld_harvested,
            if fee_mint { 13 } else { 0 }
        );
        assert_eq!(output.late_surplus_gor_returned, 29);
        assert_eq!(output.snapshot.open_vault_count, 0);
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_engine_final_cleanup_rejects_unsigned_and_substituted_accounts() {
    use crate::owner_final_cleanup::execute_engine_owner_final_cleanup_with;
    use sovereign_protocol_abi::instructions::EngineOwnerFinalCleanupInstruction;
    for mode in 0..4 {
        let (ids, coordinator) = owner_final_fixture(false, false);
        let mut accounts = coordinator[..14].to_vec();
        accounts[1].is_signer = true;
        accounts[1].is_writable = false;
        accounts[2].is_writable = false;
        accounts[8].is_writable = false;
        match mode {
            0 => accounts[1].is_signer = false,
            1 => accounts[12].key = Box::leak(Box::new(Pubkey::new_unique())),
            2 => accounts[5].key = Box::leak(Box::new(Pubkey::new_unique())),
            _ => accounts[8].is_writable = true,
        }
        assert!(
            execute_engine_owner_final_cleanup_with(
                &ids.engine,
                &ids,
                &accounts,
                &EngineOwnerFinalCleanupInstruction::CloseOwnerPoolAndVaultsV1 {}
                    .encode()
                    .unwrap(),
                || Ok((Rent::default(), clock())),
                |_, _, _| panic!("invalid accounts reached CPI"),
                |_, _, _| panic!("invalid accounts reached closure"),
                |_| panic!("invalid accounts published a return"),
            )
            .is_err(),
            "mode {mode}"
        );
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
struct OwnerFinalBackend {
    ids: ProgramIds,
    accounts: Vec<AccountInfo<'static>>,
    fee_mint: bool,
    mode: u8,
    calls: usize,
    returned: Option<(Pubkey, Vec<u8>)>,
    expected_return: Vec<u8>,
    event_calls: usize,
    event: Option<Vec<u8>>,
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
impl crate::cpi::CpiBackend for OwnerFinalBackend {
    fn current_slot(&mut self) -> Result<u64, RuntimeError> {
        Ok(clock().slot)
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
        use solana_program_pack::Pack;
        use spl_token_2022::extension::{
            transfer_fee::TransferFeeAmount, BaseStateWithExtensionsMut, StateWithExtensionsMut,
        };
        if instruction.program_id == self.ids.coordinator {
            self.event_calls += 1;
            assert_eq!(
                Pubkey::create_program_address(seeds[0], &self.ids.coordinator).unwrap(),
                *self.accounts[14].key
            );
            if self.mode == 8 {
                return Err(ProgramError::Custom(990));
            }
            let mut authority = infos[0].clone();
            authority.is_signer = true;
            crate::dispatch::process_coordinator(
                &self.ids.coordinator,
                &self.ids,
                &[authority],
                &instruction.data,
            )
            .map_err(|_| ProgramError::Custom(989))?;
            if self.mode == 9 {
                **self.accounts[13].try_borrow_mut_lamports()? += 1;
            }
            self.event = Some(instruction.data.clone());
            return Ok(());
        }
        self.calls += 1;
        assert_eq!(instruction.program_id, self.ids.engine);
        assert_eq!(
            Pubkey::create_program_address(seeds[0], &self.ids.coordinator).unwrap(),
            *self.accounts[1].key,
        );
        if self.mode == 1 {
            return Ok(());
        }
        if self.mode == 4 {
            return Err(ProgramError::Custom(992));
        }
        if self.mode == 5 {
            self.returned = Some((self.ids.engine, self.expected_return.clone()));
            return Ok(());
        }
        let child: Vec<_> = infos
            .iter()
            .zip(&instruction.accounts)
            .map(|(account, meta)| {
                let mut account = account.clone();
                account.is_signer = meta.is_signer;
                account.is_writable = meta.is_writable;
                account
            })
            .collect();
        let mut bytes = None;
        crate::owner_final_cleanup::execute_engine_owner_final_cleanup_with(
            &self.ids.engine,
            &self.ids,
            &child,
            &instruction.data,
            || Ok((Rent::default(), clock())),
            |ix, inner, signer| {
                if signer.is_empty() {
                    return spl_token_2022::processor::Processor::process(
                        &ix.program_id,
                        &inner[..2],
                        &ix.data,
                    );
                }
                assert_eq!(
                    Pubkey::create_program_address(signer[0], &self.ids.engine).unwrap(),
                    *self.accounts[3].key,
                );
                match ix.data[0] {
                    12 => {
                        if self.fee_mint {
                            for (role, debit, credit, fee) in [(0, 123, 0, 0), (2, 0, 119, 4)] {
                                let mut data = inner[role].try_borrow_mut_data()?;
                                let mut state =
                                    StateWithExtensionsMut::<Account>::unpack(&mut data)?;
                                state.base.amount = state.base.amount - debit + credit;
                                state.pack_base();
                                let extension = state.get_extension_mut::<TransferFeeAmount>()?;
                                extension.withheld_amount =
                                    (u64::from(extension.withheld_amount) + fee).into();
                            }
                        } else {
                            for (role, debit, credit) in [(0, 123, 0), (2, 0, 123)] {
                                let mut data = inner[role].try_borrow_mut_data()?;
                                let mut token = Account::unpack(&data)?;
                                token.amount = token.amount - debit + credit;
                                Account::pack(token, &mut data)?;
                            }
                        }
                    }
                    9 => {
                        **inner[1].try_borrow_mut_lamports()? += inner[0].lamports();
                        **inner[0].try_borrow_mut_lamports()? = 0;
                        *inner[0].try_borrow_mut_data()? = &mut [];
                        inner[0].assign(&system_program::ID);
                    }
                    _ => panic!("unexpected token instruction"),
                }
                Ok(())
            },
            |account, recipient, _| {
                **recipient
                    .try_borrow_mut_lamports()
                    .map_err(RuntimeError::Program)? += account.lamports();
                **account
                    .try_borrow_mut_lamports()
                    .map_err(RuntimeError::Program)? = 0;
                *account
                    .try_borrow_mut_data()
                    .map_err(RuntimeError::Program)? = &mut [];
                account.assign(&system_program::ID);
                Ok(())
            },
            |data| bytes = Some(data.to_vec()),
        )
        .map_err(|_| ProgramError::Custom(991))?;
        let mut bytes = bytes.unwrap();
        if self.mode == 3 {
            bytes[sovereign_protocol_abi::return_data::ENGINE_HEADER_LEN] ^= 1;
        }
        if self.mode == 6 {
            self.accounts[2].try_borrow_mut_data()?[0] ^= 1;
        }
        self.returned = Some((
            if self.mode == 2 {
                self.ids.coordinator
            } else {
                self.ids.engine
            },
            bytes,
        ));
        Ok(())
    }

    fn get_return_data(&mut self) -> Option<(Pubkey, Vec<u8>)> {
        self.returned.clone()
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_coordinator_final_cleanup_authenticates_and_reconciles_every_account() {
    use crate::owner_final_cleanup::invoke_coordinator_owner_final_cleanup_with;
    use sovereign_protocol_abi::return_data::encode_engine_return;
    use spl_token_2022::extension::{
        transfer_fee::TransferFeeAmount, BaseStateWithExtensionsMut, StateWithExtensionsMut,
    };
    for (fee_mint, alias, mode) in [
        (false, false, 0),
        (false, true, 0),
        (true, false, 0),
        (true, true, 0),
        (false, false, 1),
        (false, false, 2),
        (false, false, 3),
        (false, false, 4),
        (false, false, 5),
        (false, false, 6),
        (false, false, 7),
    ] {
        let (ids, accounts) = owner_final_fixture(fee_mint, alias);
        {
            let mut data = accounts[5].try_borrow_mut_data().unwrap();
            if fee_mint {
                let mut vault = StateWithExtensionsMut::<Account>::unpack(&mut data).unwrap();
                vault.base.amount = 123;
                vault.pack_base();
                vault
                    .get_extension_mut::<TransferFeeAmount>()
                    .unwrap()
                    .withheld_amount = 13.into();
            } else {
                data[64..72].copy_from_slice(&123u64.to_le_bytes());
            }
        }
        **accounts[4].try_borrow_mut_lamports().unwrap() += 29;
        let prepared = final_preflight(&ids, &accounts).unwrap();
        let owner_after = prepared.owner_after;
        let expected = encode_engine_return(
            &accounts[1].key.to_bytes(),
            &accounts[3].key.to_bytes(),
            &prepared.engine_return,
        )
        .unwrap();
        let mut backend = OwnerFinalBackend {
            ids,
            accounts: accounts.clone(),
            fee_mint,
            mode,
            calls: 0,
            returned: None,
            expected_return: expected,
            event_calls: 0,
            event: None,
        };
        let mut closures = 0;
        let result = invoke_coordinator_owner_final_cleanup_with(
            &ids.coordinator,
            &ids,
            &accounts,
            &final_request(),
            || Ok((Rent::default(), clock())),
            &mut backend,
            |account, recipient, owner| {
                closures += 1;
                assert_eq!(owner, &ids.coordinator);
                if mode == 7 {
                    return Ok(());
                }
                **recipient
                    .try_borrow_mut_lamports()
                    .map_err(RuntimeError::Program)? += account.lamports();
                **account
                    .try_borrow_mut_lamports()
                    .map_err(RuntimeError::Program)? = 0;
                *account
                    .try_borrow_mut_data()
                    .map_err(RuntimeError::Program)? = &mut [];
                account.assign(&system_program::ID);
                Ok(())
            },
        );
        assert_eq!(backend.calls, 1);
        if mode != 0 {
            assert!(result.is_err(), "mode {mode}");
            if mode != 7 {
                assert_eq!(closures, 0, "mode {mode}");
            }
            continue;
        }
        let invoked = result.unwrap();
        assert_eq!(closures, 3);
        assert_eq!(accounts[13].lamports(), owner_after);
        assert_eq!(invoked.engine_return().late_gross_tokens_debited, 123);
        assert!([1usize, 2, 3, 4, 5, 8, 9]
            .iter()
            .all(|&role| crate::account_close::closed(&accounts[role])));
        invoked.verify_accounts(&accounts).unwrap();
        **accounts[13].try_borrow_mut_lamports().unwrap() += 1;
        assert!(invoked.verify_accounts(&accounts).is_err());
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_coordinator_final_cleanup_rejects_bad_inputs_before_cpi() {
    use crate::owner_final_cleanup::invoke_coordinator_owner_final_cleanup_with;
    for mode in 0..5 {
        let (ids, mut accounts) = owner_final_fixture(false, false);
        match mode {
            0 => accounts[0].is_signer = false,
            1 => accounts[12].key = Box::leak(Box::new(Pubkey::new_unique())),
            2 => accounts[14].key = Box::leak(Box::new(Pubkey::new_unique())),
            3 => accounts[11].executable = false,
            _ => **accounts[13].try_borrow_mut_lamports().unwrap() = u64::MAX,
        }
        let mut backend = OwnerFinalBackend {
            ids,
            accounts: accounts.clone(),
            fee_mint: false,
            mode: 0,
            calls: 0,
            returned: None,
            expected_return: vec![],
            event_calls: 0,
            event: None,
        };
        assert!(
            invoke_coordinator_owner_final_cleanup_with(
                &ids.coordinator,
                &ids,
                &accounts,
                &final_request(),
                || Ok((Rent::default(), clock())),
                &mut backend,
                |_, _, _| panic!("invalid accounts reached closure"),
            )
            .is_err(),
            "mode {mode}"
        );
        assert_eq!(backend.calls, 0, "mode {mode}");
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_final_cleanup_event_reports_and_authenticates_terminal_cleanup() {
    use crate::owner_final_cleanup::execute_coordinator_owner_final_cleanup_with;
    use sovereign_protocol_abi::{
        events::OwnerSovereignFinalizedV1, return_data::encode_engine_return,
    };
    use spl_token_2022::extension::{
        transfer_fee::TransferFeeAmount, BaseStateWithExtensionsMut, StateWithExtensionsMut,
    };
    for (fee_mint, alias, mode) in [
        (false, false, 0),
        (false, true, 0),
        (true, false, 0),
        (true, true, 0),
        (false, false, 6),
        (false, false, 7),
        (false, false, 8),
        (true, true, 9),
    ] {
        let (ids, accounts) = owner_final_fixture(fee_mint, alias);
        {
            let mut data = accounts[5].try_borrow_mut_data().unwrap();
            if fee_mint {
                let mut vault = StateWithExtensionsMut::<Account>::unpack(&mut data).unwrap();
                vault.base.amount = 123;
                vault.pack_base();
                vault
                    .get_extension_mut::<TransferFeeAmount>()
                    .unwrap()
                    .withheld_amount = 13.into();
            } else {
                data[64..72].copy_from_slice(&123u64.to_le_bytes());
            }
        }
        **accounts[4].try_borrow_mut_lamports().unwrap() += 29;
        let mut floor: SovereignV2 = load(&accounts, 1);
        floor.cumulative_cleanup_rent = u64::MAX - 1;
        store(&accounts, 1, &floor);
        let prepared = final_preflight(&ids, &accounts).unwrap();
        let terminal_rent = prepared.total_rent_recovered;
        let expected_return = encode_engine_return(
            &accounts[1].key.to_bytes(),
            &accounts[3].key.to_bytes(),
            &prepared.engine_return,
        )
        .unwrap();
        let expected_caller = accounts[0].key.to_bytes();
        let expected_owner = accounts[13].key.to_bytes();
        let token_recipient = accounts[7].key.to_bytes();
        let mut backend = OwnerFinalBackend {
            ids,
            accounts: accounts.clone(),
            fee_mint,
            mode,
            calls: 0,
            returned: None,
            expected_return,
            event_calls: 0,
            event: None,
        };
        let result = execute_coordinator_owner_final_cleanup_with(
            &ids.coordinator,
            &ids,
            &accounts,
            &final_request(),
            || Ok((Rent::default(), clock())),
            &mut backend,
            |account, recipient, _| {
                if mode == 7 {
                    return Ok(());
                }
                **recipient
                    .try_borrow_mut_lamports()
                    .map_err(RuntimeError::Program)? += account.lamports();
                **account
                    .try_borrow_mut_lamports()
                    .map_err(RuntimeError::Program)? = 0;
                *account
                    .try_borrow_mut_data()
                    .map_err(RuntimeError::Program)? = &mut [];
                account.assign(&system_program::ID);
                Ok(())
            },
        );
        assert_eq!(backend.calls, 1);
        assert_eq!(backend.event_calls, usize::from(mode == 0 || mode >= 8));
        if mode != 0 {
            assert!(result.is_err(), "mode {mode}");
            continue;
        }
        let event = result.unwrap();
        assert_eq!(event.header.sequence, floor.event_sequence + 1);
        assert_eq!(event.header.slot, clock().slot);
        assert_eq!(event.caller, expected_caller);
        assert_eq!(event.original_creator, floor.creator);
        assert_eq!(event.current_owner, expected_owner);
        assert_eq!(event.token_recipient, token_recipient);
        assert_eq!(event.rent_refund_recipient, floor.creator);
        assert_eq!(
            event.original_gross_tokens_returned,
            floor.gross_tokens_returned
        );
        assert_eq!(
            event.original_token_transfer_fee,
            floor.closure_token_transfer_fee
        );
        assert_eq!(
            event.original_net_tokens_returned,
            floor.net_tokens_returned
        );
        assert_eq!(event.terminal_rent_recovered, terminal_rent);
        assert_eq!(event.total_cleanup_rent, u64::MAX);
        assert_eq!(event.remaining_state_accounts, 0);
        assert_eq!(event.engine_final.late_gross_tokens_debited, 123);
        assert_eq!(
            event.engine_final.late_token_transfer_fee,
            if fee_mint { 4 } else { 0 }
        );
        assert_eq!(event.engine_final.late_surplus_gor_returned, 29);
        let bytes = backend.event.unwrap();
        assert_eq!(
            OwnerSovereignFinalizedV1::decode_cpi(&bytes).unwrap(),
            event
        );
        assert!(OwnerSovereignFinalizedV1::decode_cpi(&bytes[..bytes.len() - 1]).is_err());
        assert!(
            sovereign_protocol_abi::events::OwnerSovereignPageClosedV1::decode_cpi(&bytes).is_err()
        );
        let mut invalid = event.clone();
        invalid.engine_final.snapshot.open_vault_count = 1;
        assert!(invalid.encode_cpi().is_err());
        invalid = event.clone();
        invalid.engine_final.late_net_tokens_received += 1;
        assert!(invalid.encode_cpi().is_err());
        let authority = accounts[14].clone();
        assert!(
            crate::owner_final_cleanup::process_owner_final_cleanup_event_cpi(
                &ids.coordinator,
                &ids.coordinator,
                core::slice::from_ref(&authority),
                &bytes,
            )
            .is_err()
        );
        let mut signed = authority;
        signed.is_signer = true;
        crate::owner_final_cleanup::process_owner_final_cleanup_event_cpi(
            &ids.coordinator,
            &ids.coordinator,
            &[signed],
            &bytes,
        )
        .unwrap();
    }
}

#[cfg(feature = "eligibility-management-sbf-fixture")]
#[test]
fn owner_final_cleanup_event_rejects_stale_accounts_before_invocation() {
    use crate::owner_final_cleanup::{
        complete_owner_final_cleanup_event_with, invoke_coordinator_owner_final_cleanup_with,
    };
    for mode in 0..2 {
        let (ids, accounts) = owner_final_fixture(false, false);
        accounts[5].try_borrow_mut_data().unwrap()[64..72].copy_from_slice(&123u64.to_le_bytes());
        let mut backend = OwnerFinalBackend {
            ids,
            accounts: accounts.clone(),
            fee_mint: false,
            mode: 0,
            calls: 0,
            returned: None,
            expected_return: vec![],
            event_calls: 0,
            event: None,
        };
        let invoked = invoke_coordinator_owner_final_cleanup_with(
            &ids.coordinator,
            &ids,
            &accounts,
            &final_request(),
            || Ok((Rent::default(), clock())),
            &mut backend,
            |account, recipient, _| {
                **recipient
                    .try_borrow_mut_lamports()
                    .map_err(RuntimeError::Program)? += account.lamports();
                **account
                    .try_borrow_mut_lamports()
                    .map_err(RuntimeError::Program)? = 0;
                *account
                    .try_borrow_mut_data()
                    .map_err(RuntimeError::Program)? = &mut [];
                account.assign(&system_program::ID);
                Ok(())
            },
        )
        .unwrap();
        if mode == 0 {
            **accounts[13].try_borrow_mut_lamports().unwrap() += 1;
        }
        let program = if mode == 0 {
            &ids.coordinator
        } else {
            &ids.engine
        };
        assert!(
            complete_owner_final_cleanup_event_with(program, &accounts, invoked, &mut backend)
                .is_err()
        );
        assert_eq!(backend.event_calls, 0);
    }
}

#[test]
fn failed_noop_or_corrupt_cpi_cannot_report_success() {
    for mode in 1..=6 {
        let (ids, c) = fixture(false);
        assert!(execute(&c, &ids, mode).is_err(), "mode {mode}");
    }
}

#[test]
fn account_substitutions_privileges_and_direct_engine_calls_reject_before_cpi() {
    for role in 0..abi::DRAIN_ACCOUNT_COUNT {
        for mutation in 0..3 {
            let (ids, mut c) = fixture(false);
            match mutation {
                0 => c[role].is_writable = !c[role].is_writable,
                1 => c[role].is_signer = !c[role].is_signer,
                _ => c[role].key = Box::leak(Box::new(Pubkey::new_unique())),
            }
            assert!(coordinator_with(
                &ids.coordinator,
                &ids,
                &c,
                &request(),
                || Ok(Rent::default()),
                || Ok(clock()),
                |_, _, _| panic!("invalid role {role} mutation {mutation} reached CPI")
            )
            .is_err());
        }
    }
    let (ids, c) = fixture(false);
    assert!(engine_with(
        &ids.engine,
        &ids,
        &c[..11],
        || Ok(Rent::default()),
        || Ok(clock()),
        |_, _, _| panic!("unsigned floor reached token CPI")
    )
    .is_err());
}

#[test]
fn unsafe_lifecycles_partial_cleanup_and_overflow_reject_before_cpi() {
    for case in 0..13 {
        let (ids, c) = fixture(false);
        let mut floor: SovereignV2 = load(&c, 1);
        let mut pool: EnginePoolV2 = load(&c, 2);
        match case {
            0 => floor.creator_control_renounced = true,
            1 => floor.event_sequence = u64::MAX,
            2 => floor.closed_at = 1,
            3 => floor.remaining_bin_arrays = 1,
            4 => floor.gross_tokens_returned = 1,
            5 => pool.highest_allocated_page = 49,
            6 => pool.open_bin_array_count = 0,
            7 => pool.active_bin = 128,
            8 => pool.open_vault_count = 1,
            9 => floor.lifecycle = Lifecycle::Paused,
            10 => **c[0].try_borrow_mut_lamports().unwrap() = u64::MAX,
            11 => {
                c[6].try_borrow_mut_data().unwrap()[64..72].copy_from_slice(&u64::MAX.to_le_bytes())
            }
            _ => {
                let mut co: SovereignOwnershipV1 = load(&c, 7);
                let mut en: EngineOwnershipV1 = load(&c, 8);
                co.authority.permanently_locked = true;
                co.authority.ownership_revision = 1;
                co.sale_nonce = 1;
                en.authority = co.authority.clone();
                store(&c, 7, &co);
                store(&c, 8, &en);
            }
        }
        store(&c, 1, &floor);
        store(&c, 2, &pool);
        assert!(coordinator_with(
            &ids.coordinator,
            &ids,
            &c,
            &request(),
            || Ok(Rent::default()),
            || Ok(clock()),
            |_, _, _| panic!("unsafe case {case} reached CPI")
        )
        .is_err());
    }
}
