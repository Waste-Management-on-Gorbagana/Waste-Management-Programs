use super::*;
use crate::{business::BusinessRecord, tests::account, tools::ToolRegistration};

pub(crate) fn packed_token(mint: Pubkey, holder: Pubkey, amount: u64) -> Vec<u8> {
    let state = TokenAccount {
        mint,
        owner: holder,
        amount,
        state: spl_token::state::AccountState::Initialized,
        delegate: None.into(),
        delegated_amount: 0,
        is_native: None.into(),
        close_authority: None.into(),
    };
    let mut bytes = vec![0; TokenAccount::LEN];
    TokenAccount::pack(state, &mut bytes).unwrap();
    bytes
}

pub(crate) fn fixture() -> (Pubkey, Vec<AccountInfo<'static>>, Installation) {
    let (master, existing, mut business) = crate::business::tests::transfer_accounts(7);
    let mut accounts = existing[..5].to_vec();
    accounts[3].is_writable = false;
    business.tools_enabled = true;
    business.tool_nonce = 7;
    business.tool_installations = 1;
    accounts[2]
        .try_borrow_mut_data()
        .unwrap()
        .copy_from_slice(&business.encode().unwrap());
    let mut config = Config::decode(&accounts[1].try_borrow_data().unwrap()).unwrap();
    config.wm_mint = business.stake_mint;
    config.creation_stake_units = 1;
    accounts[1]
        .try_borrow_mut_data()
        .unwrap()
        .copy_from_slice(&config.encode().unwrap());
    let policy = ToolRegistration {
        program: Pubkey::new_from_array([43; 32]),
        interface_version: 1,
        stake_scope: StakeScope::Business,
        required_stake_units: 10,
        revision: 1,
        status: ToolStatus::Active,
    };
    let mut state = Installation {
        business: *accounts[2].key,
        tool: policy.program,
        instance: Pubkey::default(),
        mint: business.stake_mint,
        vault: Pubkey::default(),
        scope: StakeScope::Business,
        principal: 7,
        revision: 1,
        generation: 1,
        used: false,
        obligations: 0,
        released: false,
        cleanup_proof: CleanupProof::None,
    };
    let installation = state.address(&master).0;
    state.vault = Pubkey::find_program_address(&[STAKE_SEED, installation.as_ref()], &master).0;
    let mut mint = vec![0; Mint::LEN];
    Mint::pack(
        Mint {
            mint_authority: None.into(),
            supply: 100,
            decimals: 0,
            is_initialized: true,
            freeze_authority: None.into(),
        },
        &mut mint,
    )
    .unwrap();
    accounts.extend([
        account(
            business.stake_mint,
            spl_token::ID,
            10_000_000,
            mint,
            false,
            false,
            false,
        ),
        account(
            Pubkey::new_unique(),
            spl_token::ID,
            10_000_000,
            packed_token(business.stake_mint, *accounts[0].key, 50),
            false,
            true,
            false,
        ),
        account(
            installation,
            master,
            10_000_000,
            state.encode().unwrap().to_vec(),
            false,
            true,
            false,
        ),
        account(
            state.vault,
            spl_token::ID,
            10_000_000,
            packed_token(business.stake_mint, installation, 11),
            false,
            true,
            false,
        ),
        account(spl_token::ID, bpf_loader::ID, 1, vec![], false, false, true),
        account(
            Pubkey::find_program_address(
                &[crate::tools::TOOL_SEED, policy.program.as_ref()],
                &master,
            )
            .0,
            master,
            10_000_000,
            policy.encode().unwrap().to_vec(),
            false,
            false,
            false,
        ),
        account(
            business.stake_vault,
            spl_token::ID,
            10_000_000,
            packed_token(business.stake_mint, business.authority, 1),
            false,
            false,
            false,
        ),
        account(
            system_program::ID,
            bpf_loader::ID,
            1,
            vec![],
            false,
            false,
            true,
        ),
        account(
            policy.program,
            bpf_loader_upgradeable::ID,
            1,
            vec![],
            false,
            false,
            true,
        ),
    ]);
    (master, accounts, state)
}

fn payload(tag: u8, amount: u64) -> Vec<u8> {
    let refunding = matches!(
        tag,
        REFUND | REFUND_SETTLED_RECYCLER | REFUND_SETTLED_SOVEREIGN | REFUND_FINALIZED_SOVEREIGN
    );
    let mut bytes = vec![0; if refunding { 41 } else { 81 }];
    bytes[0] = tag;
    bytes[9..17].copy_from_slice(&7u64.to_le_bytes());
    bytes[17..25].copy_from_slice(&7u64.to_le_bytes());
    bytes[25..33].copy_from_slice(&1u64.to_le_bytes());
    if refunding {
        bytes[33..41].copy_from_slice(&amount.to_le_bytes());
    } else {
        bytes[33..41].copy_from_slice(&1u64.to_le_bytes());
        bytes[41..49].copy_from_slice(&amount.to_le_bytes());
    }
    bytes
}

fn simulate(ix: &Instruction, infos: &[AccountInfo<'_>], seeds: &[&[&[u8]]]) -> ProgramResult {
    assert_eq!(ix.program_id, spl_token::ID);
    match ix.data[0] {
        12 => {
            let amount = u64::from_le_bytes(ix.data[1..9].try_into().unwrap());
            for (index, subtract) in [(0, true), (2, false)] {
                let mut data = infos[index].try_borrow_mut_data()?;
                let balance = u64::from_le_bytes(data[64..72].try_into().unwrap());
                data[64..72].copy_from_slice(
                    &(if subtract {
                        balance - amount
                    } else {
                        balance + amount
                    })
                    .to_le_bytes(),
                );
            }
        }
        9 => {
            assert_eq!(seeds[0][0], INSTALLATION_SEED);
            assert_eq!(*infos[2].key, ix.accounts[2].pubkey);
            **infos[1].try_borrow_mut_lamports()? += infos[0].lamports();
            **infos[0].try_borrow_mut_lamports()? = 0;
            *infos[0].try_borrow_mut_data()? = &mut [];
            infos[0].assign(&system_program::ID);
        }
        _ => panic!("unexpected CPI"),
    }
    Ok(())
}

#[test]
fn installation_and_business_v3_codecs_preserve_nonce_and_bounds() {
    let (_, accounts, mut state) = fixture();
    for scope in [StakeScope::Business, StakeScope::Instance] {
        state.scope = scope;
        state.instance = if scope == StakeScope::Business {
            Pubkey::default()
        } else {
            Pubkey::new_unique()
        };
        for value in [1, u64::MAX] {
            state.principal = value;
            state.revision = value;
            state.generation = value;
            let bytes = state.encode().unwrap();
            assert_eq!(Installation::decode(&bytes).unwrap(), state);
            for length in 0..INSTALLATION_LEN {
                assert!(Installation::decode(&bytes[..length]).is_err());
            }
            assert!(Installation::decode(&[bytes.as_slice(), &[0]].concat()).is_err());
            for offset in (0..10).chain(11..16).chain(209..INSTALLATION_LEN) {
                let mut changed = bytes;
                changed[offset] ^= 128;
                assert!(Installation::decode(&changed).is_err());
            }
        }
    }
    let mut business = BusinessRecord::decode(&accounts[2].try_borrow_data().unwrap()).unwrap();
    for count in [0, 1, u32::MAX] {
        business.tool_installations = count;
        business.tool_nonce = u64::MAX;
        assert_eq!(
            BusinessRecord::decode(&business.encode().unwrap()).unwrap(),
            business
        );
        let before = business.clone();
        assert_eq!(
            business.advance_tool_nonce(u64::MAX),
            Err(ProgramError::ArithmeticOverflow)
        );
        assert_eq!(before, business);
    }
    business.tool_installations = 0;
    business.closed = true;
    assert!(business.encode().is_ok());
    business.tool_installations = 1;
    assert!(business.encode().is_err());
}

#[test]
fn topups_ignore_donations_and_advance_persistent_business_nonce() {
    let (master, accounts, mut state) = fixture();
    process(
        &master,
        &accounts,
        &payload(TOP_UP, 3),
        || panic!(),
        simulate,
    )
    .unwrap();
    state.principal = 10;
    state.revision = 2;
    assert_eq!(bound_installation(&master, &accounts[7]).unwrap(), state);
    assert_eq!(
        TokenAccount::unpack(&accounts[6].try_borrow_data().unwrap())
            .unwrap()
            .amount,
        47
    );
    assert_eq!(
        TokenAccount::unpack(&accounts[8].try_borrow_data().unwrap())
            .unwrap()
            .amount,
        14
    );
    let business = BusinessRecord::decode(&accounts[2].try_borrow_data().unwrap()).unwrap();
    assert_eq!((business.tool_nonce, business.tool_installations), (8, 1));
}

#[test]
fn unused_refund_preserves_history_and_returns_all_wm_and_recoverable_rent_while_paused() {
    let (master, accounts, _) = fixture();
    let mut config = Config::decode(&accounts[1].try_borrow_data().unwrap()).unwrap();
    config.paused = true;
    accounts[1]
        .try_borrow_mut_data()
        .unwrap()
        .copy_from_slice(&config.encode().unwrap());
    process(
        &master,
        &accounts[..10],
        &payload(REFUND, 11),
        || Ok(Rent::default()),
        simulate,
    )
    .unwrap();
    let state = bound_installation(&master, &accounts[7]).unwrap();
    assert!(state.released);
    assert_eq!(state.principal, 0);
    assert_eq!((state.generation, state.revision), (1, 2));
    assert_eq!(
        accounts[7].lamports(),
        Rent::default().minimum_balance(INSTALLATION_LEN)
    );
    assert_eq!(accounts[0].lamports() + accounts[7].lamports(), 30_000_000);
    assert_eq!(
        TokenAccount::unpack(&accounts[6].try_borrow_data().unwrap())
            .unwrap()
            .amount,
        61
    );
    let business = BusinessRecord::decode(&accounts[2].try_borrow_data().unwrap()).unwrap();
    assert_eq!((business.tool_nonce, business.tool_installations), (8, 0));
}

#[test]
fn cleanup_proof_versions_are_canonical_and_generation_scoped() {
    let (_, _, mut state) = fixture();
    state.used = true;
    for version in 0..=u8::MAX {
        for proof in 0..=u8::MAX {
            let mut bytes = state.encode().unwrap();
            bytes[8] = version;
            bytes[209] = proof;
            let decoded = Installation::decode(&bytes);
            assert_eq!(decoded.is_ok(), matches!((version, proof), (1, 0) | (2, 1)));
            if let Ok(decoded) = decoded {
                assert_eq!(decoded.encode().unwrap(), bytes);
            }
        }
    }
    state.cleanup_proof = CleanupProof::RecyclerV1;
    for generation in [1, 2, u64::MAX] {
        for released in [false, true] {
            state.generation = generation;
            state.released = released;
            state.principal = if released { 0 } else { 7 };
            assert_eq!(
                Installation::decode(&state.encode().unwrap()).unwrap(),
                state
            );
        }
    }
    state.released = false;
    state.principal = 7;
    for case in 0..3 {
        let mut invalid = state.clone();
        match case {
            0 => invalid.used = false,
            1 => invalid.obligations = 1,
            _ => {
                invalid.scope = StakeScope::Instance;
                invalid.instance = Pubkey::new_unique();
            }
        }
        assert_eq!(invalid.encode(), Err(ProgramError::InvalidAccountData));
    }
}

#[test]
fn sovereign_cleanup_proof_is_separate_instance_scoped_and_terminal() {
    let (_, _, mut state) = fixture();
    state.scope = StakeScope::Instance;
    state.instance = Pubkey::new_unique();
    state.tool = Pubkey::new_from_array([6; 32]);
    state.used = true;
    state.cleanup_proof = CleanupProof::SovereignUnusedV1;
    let canonical = state.encode().unwrap();
    assert_eq!((canonical[8], canonical[209]), (3, 2));
    for version in 0..=u8::MAX {
        for proof in 0..=u8::MAX {
            let mut bytes = canonical;
            bytes[8] = version;
            bytes[209] = proof;
            assert_eq!(
                Installation::decode(&bytes).is_ok(),
                matches!((version, proof), (1, 0) | (3, 2) | (4, 3))
            );
        }
    }
    for case in 0..5 {
        let mut invalid = state.clone();
        match case {
            0 => invalid.obligations = 1,
            1 => invalid.used = false,
            2 => invalid.instance = Pubkey::default(),
            3 => invalid.scope = StakeScope::Business,
            _ => invalid.tool = Pubkey::new_unique(),
        }
        assert!(invalid.encode().is_err());
    }
    for generation in [1, 2, u64::MAX] {
        for released in [false, true] {
            state.generation = generation;
            state.released = released;
            state.principal = if released { 0 } else { 7 };
            assert_eq!(
                Installation::decode(&state.encode().unwrap()).unwrap(),
                state
            );
        }
    }
}

#[test]
fn certified_refund_keeps_business_treasury_and_other_installations_untouched() {
    assert_certified_refund(CleanupProof::RecyclerV1, REFUND_SETTLED_RECYCLER);
}

#[cfg(feature = "sovereign-cleanup-fixture")]
#[test]
fn sovereign_certified_refund_preserves_custody_and_other_installations() {
    assert_certified_refund(CleanupProof::SovereignUnusedV1, REFUND_SETTLED_SOVEREIGN);
}

fn certified_fixture(proof: CleanupProof) -> (Pubkey, Vec<AccountInfo<'static>>, Installation) {
    let (master, mut accounts, mut state) = fixture();
    if matches!(
        proof,
        CleanupProof::SovereignUnusedV1 | CleanupProof::SovereignSettledV1
    ) {
        state.tool = Pubkey::new_from_array([6; 32]);
        state.scope = StakeScope::Instance;
        state.instance = Pubkey::new_unique();
        let address = state.address(&master).0;
        state.vault = Pubkey::find_program_address(&[STAKE_SEED, address.as_ref()], &master).0;
        accounts[7].key = Box::leak(Box::new(address));
        accounts[8].key = Box::leak(Box::new(state.vault));
        accounts[8]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&packed_token(state.mint, address, 11));
        let mut policy =
            ToolRegistration::decode(&accounts[10].try_borrow_data().unwrap()).unwrap();
        policy.program = state.tool;
        policy.stake_scope = state.scope;
        accounts[10].key = Box::leak(Box::new(
            Pubkey::find_program_address(&[crate::tools::TOOL_SEED, state.tool.as_ref()], &master)
                .0,
        ));
        accounts[10]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&policy.encode().unwrap());
        accounts[13].key = Box::leak(Box::new(state.tool));
    }
    state.used = true;
    state.cleanup_proof = proof;
    accounts[7]
        .try_borrow_mut_data()
        .unwrap()
        .copy_from_slice(&state.encode().unwrap());
    (master, accounts, state)
}

fn assert_certified_refund(proof: CleanupProof, tag: u8) {
    let (master, accounts, _) = certified_fixture(proof);
    let mut business = BusinessRecord::decode(&accounts[2].try_borrow_data().unwrap()).unwrap();
    business.treasury_enabled = true;
    business.closing = true;
    business.tool_installations = 2;
    accounts[2]
        .try_borrow_mut_data()
        .unwrap()
        .copy_from_slice(&business.encode().unwrap());
    let mut config = Config::decode(&accounts[1].try_borrow_data().unwrap()).unwrap();
    config.paused = true;
    config.creation_stake_units = 100;
    accounts[1]
        .try_borrow_mut_data()
        .unwrap()
        .copy_from_slice(&config.encode().unwrap());
    accounts[10].try_borrow_mut_data().unwrap()[9] = 2;
    let treasury = accounts[4].lamports();
    process(
        &master,
        &accounts[..10],
        &payload(tag, 11),
        || Ok(Rent::default()),
        simulate,
    )
    .unwrap();
    let released = bound_installation(&master, &accounts[7]).unwrap();
    assert!(released.used && released.released);
    assert_eq!(released.cleanup_proof, proof);
    assert_eq!(
        (released.principal, released.generation, released.revision),
        (0, 1, 2)
    );
    assert_eq!(accounts[4].lamports(), treasury);
    assert_eq!(
        accounts[7].lamports(),
        Rent::default().minimum_balance(INSTALLATION_LEN)
    );
    assert_eq!(
        TokenAccount::unpack(&accounts[6].try_borrow_data().unwrap())
            .unwrap()
            .amount,
        61
    );
    let business = BusinessRecord::decode(&accounts[2].try_borrow_data().unwrap()).unwrap();
    assert_eq!((business.tool_installations, business.tool_nonce), (1, 8));
}

#[test]
fn reunlock_discards_prior_generation_proof_and_cannot_use_certified_refund() {
    assert_reunlock(CleanupProof::RecyclerV1, REFUND_SETTLED_RECYCLER);
}

#[cfg(feature = "sovereign-cleanup-fixture")]
#[test]
fn sovereign_reunlock_cannot_reuse_prior_generation_cleanup_proof() {
    assert_reunlock(CleanupProof::SovereignUnusedV1, REFUND_SETTLED_SOVEREIGN);
}

#[cfg(feature = "sovereign-settlement-fixture")]
#[test]
fn settled_sovereign_refund_and_reunlock_preserve_generation_isolation() {
    assert_certified_refund(CleanupProof::SovereignSettledV1, REFUND_FINALIZED_SOVEREIGN);
    assert_reunlock(CleanupProof::SovereignSettledV1, REFUND_FINALIZED_SOVEREIGN);
}

#[cfg(feature = "sovereign-settlement-fixture")]
#[test]
fn certified_refunds_reject_every_other_cleanup_proof() {
    let pairs = [
        (CleanupProof::RecyclerV1, REFUND_SETTLED_RECYCLER),
        (CleanupProof::SovereignUnusedV1, REFUND_SETTLED_SOVEREIGN),
        (CleanupProof::SovereignSettledV1, REFUND_FINALIZED_SOVEREIGN),
    ];
    for (proof, own_tag) in pairs {
        for tag in [
            REFUND,
            REFUND_SETTLED_RECYCLER,
            REFUND_SETTLED_SOVEREIGN,
            REFUND_FINALIZED_SOVEREIGN,
        ] {
            if tag == own_tag {
                continue;
            }
            let (master, accounts, _) = certified_fixture(proof);
            assert!(process(
                &master,
                &accounts[..10],
                &payload(tag, 11),
                || unreachable!(),
                |_, _, _| unreachable!()
            )
            .is_err());
        }
    }
}

#[cfg(feature = "sovereign-settlement-fixture")]
#[test]
fn settled_refund_remains_current_owner_only() {
    for case in 0..3 {
        let (master, mut accounts, _) = certified_fixture(CleanupProof::SovereignSettledV1);
        match case {
            0 => accounts[0].is_signer = false,
            1 => accounts[0].key = Box::leak(Box::new(Pubkey::new_unique())),
            _ => accounts[3].try_borrow_mut_data().unwrap()[32..64]
                .copy_from_slice(Pubkey::new_unique().as_ref()),
        }
        assert!(process(
            &master,
            &accounts[..10],
            &payload(REFUND_FINALIZED_SOVEREIGN, 11),
            || unreachable!(),
            |_, _, _| unreachable!()
        )
        .is_err());
    }
}

#[cfg(feature = "sovereign-settlement-fixture")]
#[test]
fn settled_refund_follows_transferred_nft_owner_not_original_owner() {
    let (master, mut accounts, _) = certified_fixture(CleanupProof::SovereignSettledV1);
    let next_owner = Pubkey::new_unique();
    crate::business::tests::set_owner(&mut accounts, next_owner);
    let mut business = BusinessRecord::decode(&accounts[2].try_borrow_data().unwrap()).unwrap();
    business.ownership_epoch = 8;
    accounts[2]
        .try_borrow_mut_data()
        .unwrap()
        .copy_from_slice(&business.encode().unwrap());
    let mut data = payload(REFUND_FINALIZED_SOVEREIGN, 11);
    data[9..17].copy_from_slice(&8u64.to_le_bytes());
    assert_eq!(
        process(
            &master,
            &accounts[..10],
            &data,
            || unreachable!(),
            |_, _, _| unreachable!()
        ),
        Err(ProgramError::InvalidAccountData)
    );
    accounts[0].key = Box::leak(Box::new(next_owner));
    accounts[6].try_borrow_mut_data().unwrap()[32..64].copy_from_slice(next_owner.as_ref());
    process(
        &master,
        &accounts[..10],
        &data,
        || Ok(Rent::default()),
        simulate,
    )
    .unwrap();
    assert!(bound_installation(&master, &accounts[7]).unwrap().released);
}

#[test]
fn settled_proof_codec_requires_terminal_sovereign_instance() {
    let (_, _, mut state) = certified_fixture(CleanupProof::SovereignSettledV1);
    let bytes = state.encode().unwrap();
    assert_eq!((bytes.len(), bytes[8], bytes[209]), (232, 4, 3));
    assert_eq!(Installation::decode(&bytes).unwrap(), state);
    for case in 0..5 {
        let mut invalid = state.clone();
        match case {
            0 => invalid.obligations = 1,
            1 => invalid.used = false,
            2 => invalid.instance = Pubkey::default(),
            3 => invalid.scope = StakeScope::Business,
            _ => invalid.tool = Pubkey::new_unique(),
        }
        assert!(invalid.encode().is_err());
    }
    for generation in [1, 2, u64::MAX] {
        state.generation = generation;
        assert_eq!(
            Installation::decode(&state.encode().unwrap()).unwrap(),
            state
        );
    }
}

fn assert_reunlock(proof: CleanupProof, tag: u8) {
    let (master, accounts, state) = certified_fixture(proof);
    process(
        &master,
        &accounts[..10],
        &payload(tag, 11),
        || Ok(Rent::default()),
        simulate,
    )
    .unwrap();
    let mut data = payload(INSTALL, 10);
    data[49..81].copy_from_slice(state.instance.as_ref());
    data[17..25].copy_from_slice(&8u64.to_le_bytes());
    data[25..33].copy_from_slice(&2u64.to_le_bytes());
    process(
        &master,
        &accounts,
        &data,
        || Ok(Rent::default()),
        |ix, infos, seeds| {
            if ix.program_id == system_program::ID {
                let rent = Rent::default().minimum_balance(TokenAccount::LEN);
                **infos[0].try_borrow_mut_lamports()? -= rent;
                **infos[1].try_borrow_mut_lamports()? += rent;
                *infos[1].try_borrow_mut_data()? =
                    Box::leak(vec![0; TokenAccount::LEN].into_boxed_slice());
                infos[1].assign(&spl_token::ID);
                Ok(())
            } else if ix.data[0] == 18 {
                infos[0]
                    .try_borrow_mut_data()?
                    .copy_from_slice(&packed_token(*infos[1].key, *accounts[7].key, 0));
                Ok(())
            } else {
                simulate(ix, infos, seeds)
            }
        },
    )
    .unwrap();
    let next = bound_installation(&master, &accounts[7]).unwrap();
    assert_eq!((next.generation, next.revision), (2, 3));
    assert!(!next.used && !next.released);
    assert_eq!(next.cleanup_proof, CleanupProof::None);
    let mut refund = payload(tag, 10);
    refund[17..25].copy_from_slice(&9u64.to_le_bytes());
    refund[25..33].copy_from_slice(&3u64.to_le_bytes());
    assert_eq!(
        process(
            &master,
            &accounts[..10],
            &refund,
            || unreachable!(),
            |_, _, _| unreachable!()
        ),
        Err(ProgramError::Custom(137))
    );
}

#[test]
fn certified_refund_rejects_unknown_use_pending_operations_and_unused_state() {
    for case in 0..3 {
        let (master, accounts, mut state) = fixture();
        state.used = case != 0;
        state.obligations = u64::from(case == 2);
        accounts[7]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&state.encode().unwrap());
        let before = accounts[2].try_borrow_data().unwrap().to_vec();
        assert_eq!(
            process(
                &master,
                &accounts[..10],
                &payload(REFUND_SETTLED_RECYCLER, 11),
                || unreachable!(),
                |_, _, _| unreachable!()
            ),
            Err(ProgramError::Custom(if case == 2 { 132 } else { 137 }))
        );
        assert_eq!(
            accounts[2].try_borrow_data().unwrap().as_ref(),
            before.as_slice()
        );
    }
}

#[test]
fn invalid_authority_roles_quotes_and_used_installations_fail_without_cpi() {
    for case in 0..16 {
        let (master, mut accounts, mut state) = fixture();
        let mut data = payload(TOP_UP, 3);
        let count = if case >= 12 {
            data = payload(REFUND, 11);
            10
        } else {
            14
        };
        match case {
            0 => accounts[0].is_signer = false,
            1 => accounts[7].is_signer = true,
            2 => accounts[2].is_writable = false,
            3 => accounts[10].is_writable = true,
            4 => accounts[13].executable = false,
            5 => data[1] = 1,
            6 => data[9] = 1,
            7 => data[17] = 1,
            8 => data[25] = 0,
            9 => data[41] = 4,
            10 => accounts[10].try_borrow_mut_data().unwrap()[9] = 1,
            11 => accounts[10].try_borrow_mut_data().unwrap()[9] = 2,
            12 => state.used = true,
            13 => {
                state.used = true;
                state.obligations = 1;
            }
            14 => data[33] = 10,
            _ => accounts[6].key = accounts[8].key,
        }
        accounts[7]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&state.encode().unwrap());
        let before = accounts[2].try_borrow_data().unwrap().to_vec();
        assert!(
            process(
                &master,
                &accounts[..count],
                &data,
                || panic!(),
                |_, _, _| panic!()
            )
            .is_err(),
            "case {case}"
        );
        assert_eq!(&**accounts[2].try_borrow_data().unwrap(), before.as_slice());
    }
}

#[test]
fn fresh_and_reinstalled_stakes_require_real_allocation_and_checked_counters() {
    for case in 0..5 {
        let (master, mut accounts, mut state) = fixture();
        let mut business = BusinessRecord::decode(&accounts[2].try_borrow_data().unwrap()).unwrap();
        business.tool_installations = if case == 3 { u32::MAX } else { 0 };
        state.released = true;
        state.principal = 0;
        if case == 4 {
            state.generation = u64::MAX;
        }
        accounts[2]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&business.encode().unwrap());
        accounts[7]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&state.encode().unwrap());
        accounts[8] = account(
            state.vault,
            system_program::ID,
            1,
            vec![],
            false,
            true,
            false,
        );
        let mut data = payload(INSTALL, 10);
        if case < 2 {
            accounts[7] = account(
                *accounts[7].key,
                system_program::ID,
                1,
                vec![],
                false,
                true,
                false,
            );
            data[25..33].fill(0);
        }
        let before = accounts[2].try_borrow_data().unwrap().to_vec();
        assert!(process(
            &master,
            &accounts,
            &data,
            || Ok(Rent::default()),
            |_, _, _| {
                assert!(case < 3, "counter overflow reached CPI");
                if case == 1 {
                    Err(ProgramError::Custom(999))
                } else {
                    Ok(())
                }
            }
        )
        .is_err());
        assert_eq!(&**accounts[2].try_borrow_data().unwrap(), before.as_slice());
    }
}

#[test]
fn exact_payloads_and_failed_or_noop_cpi_never_commit_metadata() {
    for (tag, length) in [
        (INSTALL, 81),
        (TOP_UP, 81),
        (REFUND, 41),
        (REFUND_SETTLED_RECYCLER, 41),
    ] {
        for size in 0..90 {
            if size != length {
                assert_eq!(
                    process(
                        &Pubkey::new_unique(),
                        &[],
                        &vec![tag; size],
                        || panic!(),
                        |_, _, _| panic!()
                    ),
                    Err(ProgramError::InvalidInstructionData)
                );
            }
        }
    }
    for fail in [false, true] {
        let (master, accounts, state) = fixture();
        assert!(process(
            &master,
            &accounts,
            &payload(TOP_UP, 3),
            || panic!(),
            |_, _, _| if fail {
                Err(ProgramError::Custom(999))
            } else {
                Ok(())
            }
        )
        .is_err());
        assert_eq!(bound_installation(&master, &accounts[7]).unwrap(), state);
        assert_eq!(
            BusinessRecord::decode(&accounts[2].try_borrow_data().unwrap())
                .unwrap()
                .tool_nonce,
            7
        );
    }
}
