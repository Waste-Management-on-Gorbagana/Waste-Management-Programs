use super::*;
use state::SessionBounds;

#[cfg(not(feature = "sovereign-settlement-fixture"))]
#[test]
fn sovereign_settlement_routes_require_their_own_feature() {
    let identities = ids();
    for (tag, length) in [(35, 65), (36, 65), (37, 41)] {
        let mut data = vec![0; length];
        data[0] = tag;
        assert_eq!(
            process_with(
                &identities.master,
                &identities,
                &[],
                &data,
                || panic!("disabled settlement must not read rent"),
                |_, _, _| panic!("disabled settlement must not invoke")
            ),
            Err(ProgramError::InvalidInstructionData)
        );
    }
}

#[cfg(not(feature = "sovereign-cleanup-fixture"))]
#[test]
fn sovereign_cleanup_routes_require_their_own_feature() {
    let identities = ids();
    for (tag, length) in [(33, 65), (34, 41)] {
        let mut data = vec![0; length];
        data[0] = tag;
        assert_eq!(
            process_with(
                &identities.master,
                &identities,
                &[],
                &data,
                || panic!("disabled cleanup must not read rent"),
                |_, _, _| panic!("disabled cleanup must not invoke"),
            ),
            Err(ProgramError::InvalidInstructionData)
        );
    }
}

#[cfg(all(feature = "business-fixture", not(feature = "sovereign-fixture")))]
#[test]
fn sovereign_route_requires_its_own_feature() {
    let identities = ids();
    let mut data = vec![0; 347];
    data[0] = 32;
    assert_eq!(
        process_with(
            &identities.master,
            &identities,
            &[],
            &data,
            || panic!("disabled route must not read rent"),
            |_, _, _| panic!("disabled route must not invoke"),
        ),
        Err(ProgramError::InvalidInstructionData)
    );
}

#[cfg(not(feature = "business-fixture"))]
#[test]
fn business_route_is_disabled_without_explicit_feature() {
    let identities = ids();
    for (tag, length) in [
        (8, 17),
        (9, 17),
        (10, 25),
        (11, 17),
        (12, 49),
        (13, 17),
        (14, 41),
        (15, 33),
        (16, 25),
        (17, 33),
        (18, 33),
        (19, 41),
        (20, 34),
        (21, 25),
        (22, 18),
        (23, 28),
        (24, 17),
        (26, 81),
        (27, 41),
        (28, 81),
        (29, 25),
        (30, 58),
        (31, 41),
        (32, 347),
    ] {
        let mut data = vec![0; length];
        data[0] = tag;
        assert_eq!(
            process_with(
                &identities.master,
                &identities,
                &[],
                &data,
                || panic!("disabled route must not read rent"),
                |_, _, _| panic!("disabled route must not invoke"),
            ),
            Err(ProgramError::InvalidInstructionData)
        );
    }
}

pub(super) fn sample() -> Config {
    Config {
        authority: Pubkey::new_from_array([44; 32]),
        pending_authority: Pubkey::default(),
        wm_mint: Pubkey::new_unique(),
        creation_stake_units: 100_000_000_000_000,
        default_tool_stake_units: 100_000_000_000_000,
        revision: 0,
        transfer_nonce: 0,
        paused: true,
        relayer_enabled: false,
        session: SessionBounds {
            maximum_duration_seconds: 900,
            maximum_active_sessions: 1,
            maximum_actions: 100,
            maximum_fee_lamports: 0,
        },
    }
}

pub(super) fn account(
    key: Pubkey,
    owner: Pubkey,
    lamports: u64,
    data: Vec<u8>,
    signer: bool,
    writable: bool,
    executable: bool,
) -> AccountInfo<'static> {
    AccountInfo::new(
        Box::leak(Box::new(key)),
        signer,
        writable,
        Box::leak(Box::new(lamports)),
        Box::leak(data.into_boxed_slice()),
        Box::leak(Box::new(owner)),
        executable,
        0,
    )
}

fn ids() -> ProgramIds {
    ProgramIds {
        master: Pubkey::new_from_array([42; 32]),
        genesis_authority: Pubkey::new_from_array([44; 32]),
    }
}

fn config_accounts(config: &Config) -> Vec<AccountInfo<'static>> {
    let ids = ids();
    vec![
        account(
            Pubkey::find_program_address(&[CONFIG_SEED], &ids.master).0,
            ids.master,
            10_000_000,
            config.encode().unwrap().to_vec(),
            false,
            true,
            false,
        ),
        account(
            config.authority,
            solana_sdk_ids::system_program::ID,
            1_000_000_000,
            vec![],
            true,
            false,
            false,
        ),
    ]
}

fn payload(tag: u8, revision: u64, suffix: &[u8]) -> Vec<u8> {
    let mut bytes = vec![tag];
    bytes.extend_from_slice(&revision.to_le_bytes());
    bytes.extend_from_slice(suffix);
    bytes
}

#[test]
fn administrative_updates_are_revision_bound_and_preserve_other_fields() {
    for tag in [1, 2] {
        let current = sample();
        let accounts = config_accounts(&current);
        let bytes = payload(tag, 0, &[u8::from(tag == 2)]);
        process_with(
            &ids().master,
            &ids(),
            &accounts,
            &bytes,
            || panic!("unexpected rent read"),
            |_, _, _| panic!("unexpected CPI"),
        )
        .unwrap();
        let mut expected = current.clone();
        expected.revision = 1;
        if tag == 1 {
            expected.paused = false;
        } else {
            expected.relayer_enabled = true;
        }
        assert_eq!(
            Config::decode(&accounts[0].try_borrow_data().unwrap()).unwrap(),
            expected
        );
        let before = accounts[0].try_borrow_data().unwrap().to_vec();
        assert!(process_with(
            &ids().master,
            &ids(),
            &accounts,
            &bytes,
            || panic!(),
            |_, _, _| panic!()
        )
        .is_err());
        assert_eq!(*accounts[0].try_borrow_data().unwrap(), before);
    }
}

#[test]
fn configuration_account_and_authority_authentication_rejects_before_write() {
    for change in 0..7 {
        let current = sample();
        let mut accounts = config_accounts(&current);
        let original = accounts[0].try_borrow_data().unwrap().to_vec();
        match change {
            0 => accounts[0].key = Box::leak(Box::new(Pubkey::new_unique())),
            1 => accounts[0].owner = Box::leak(Box::new(Pubkey::new_unique())),
            2 => accounts[0].is_writable = false,
            3 => accounts[0].is_signer = true,
            4 => accounts[1].is_signer = false,
            5 => accounts[1].key = Box::leak(Box::new(Pubkey::new_unique())),
            _ => accounts[1].executable = true,
        }
        assert!(process_with(
            &ids().master,
            &ids(),
            &accounts,
            &payload(1, 0, &[0]),
            || panic!(),
            |_, _, _| panic!()
        )
        .is_err());
        assert_eq!(*accounts[0].try_borrow_data().unwrap(), original);
    }
}

#[test]
fn authority_handoff_requires_recipient_and_exact_nonce() {
    let first = sample();
    let recipient = Pubkey::new_unique();
    let proposed = MasterInstruction::ProposeAuthority {
        revision: 0,
        recipient,
    }
    .apply(&first, &first.authority)
    .unwrap();
    assert_eq!(proposed.authority, first.authority);
    assert!(MasterInstruction::SetRelayer {
        revision: 1,
        value: true
    }
    .apply(&proposed, &recipient)
    .is_err());
    assert!(MasterInstruction::AcceptAuthority {
        revision: 1,
        nonce: 0
    }
    .apply(&proposed, &recipient)
    .is_err());
    let accepted = MasterInstruction::AcceptAuthority {
        revision: 1,
        nonce: 1,
    }
    .apply(&proposed, &recipient)
    .unwrap();
    assert_eq!(accepted.authority, recipient);
    assert_eq!(accepted.pending_authority, Pubkey::default());
    assert_eq!(accepted.transfer_nonce, 2);
    assert!(MasterInstruction::SetPaused {
        revision: 2,
        value: false
    }
    .apply(&accepted, &first.authority)
    .is_err());
    assert!(MasterInstruction::AcceptAuthority {
        revision: 1,
        nonce: 1
    }
    .apply(&accepted, &recipient)
    .is_err());
}

#[test]
fn cancellation_replacement_and_overflow_never_replay() {
    let mut config = sample();
    let proposed = MasterInstruction::ProposeAuthority {
        revision: 0,
        recipient: Pubkey::new_unique(),
    }
    .apply(&config, &config.authority)
    .unwrap();
    let cancelled = MasterInstruction::CancelAuthority { revision: 1 }
        .apply(&proposed, &config.authority)
        .unwrap();
    assert_eq!(cancelled.pending_authority, Pubkey::default());
    assert_eq!(cancelled.transfer_nonce, 2);
    assert!(MasterInstruction::AcceptAuthority {
        revision: 2,
        nonce: 1
    }
    .apply(&cancelled, &proposed.pending_authority)
    .is_err());
    config.revision = u64::MAX;
    assert_eq!(
        MasterInstruction::SetPaused {
            revision: u64::MAX,
            value: false
        }
        .apply(&config, &config.authority),
        Err(ProgramError::ArithmeticOverflow)
    );
    config.revision = 0;
    config.transfer_nonce = u64::MAX;
    assert_eq!(
        MasterInstruction::ProposeAuthority {
            revision: 0,
            recipient: Pubkey::new_unique()
        }
        .apply(&config, &config.authority),
        Err(ProgramError::ArithmeticOverflow)
    );
    for recipient in [Pubkey::default(), config.authority] {
        assert!(MasterInstruction::ProposeAuthority {
            revision: 0,
            recipient
        }
        .apply(&config, &config.authority)
        .is_err());
    }
}

#[test]
fn instruction_parser_exhausts_tags_lengths_and_booleans() {
    let lengths = [(1, 10), (2, 10), (3, 25), (4, 27), (5, 41), (6, 9), (7, 17)];
    for tag in 0..=255 {
        for length in 0..=1 + CONFIG_LEN {
            let mut bytes = vec![0; length];
            if length > 0 {
                bytes[0] = tag;
            }
            let allowed = lengths.contains(&(tag, length));
            assert_eq!(
                MasterInstruction::decode(&bytes).is_ok(),
                allowed,
                "tag {tag} len {length}"
            );
        }
    }
    for tag in [1, 2] {
        for value in 0..=255 {
            assert_eq!(
                MasterInstruction::decode(&payload(tag, u64::MAX, &[value])).is_ok(),
                value <= 1
            );
        }
    }
}

fn initialization(prefund: u64) -> (Vec<AccountInfo<'static>>, Config) {
    let config = sample();
    let mut mint_data = vec![0; spl_token::state::Mint::LEN];
    spl_token::state::Mint::pack(
        spl_token::state::Mint {
            mint_authority: None.into(),
            supply: 1,
            decimals: 9,
            is_initialized: true,
            freeze_authority: None.into(),
        },
        &mut mint_data,
    )
    .unwrap();
    (
        vec![
            account(
                config.authority,
                solana_sdk_ids::system_program::ID,
                1_000_000_000,
                vec![],
                true,
                true,
                false,
            ),
            account(
                Pubkey::find_program_address(&[CONFIG_SEED], &ids().master).0,
                solana_sdk_ids::system_program::ID,
                prefund,
                vec![],
                false,
                true,
                false,
            ),
            account(
                config.wm_mint,
                spl_token::ID,
                1_000_000,
                mint_data,
                false,
                false,
                false,
            ),
            account(
                spl_token::ID,
                solana_sdk_ids::bpf_loader::ID,
                1,
                vec![],
                false,
                false,
                true,
            ),
            account(
                solana_sdk_ids::system_program::ID,
                solana_sdk_ids::native_loader::ID,
                1,
                vec![],
                false,
                false,
                true,
            ),
        ],
        config,
    )
}

fn simulate_system(
    instruction: &solana_instruction::Instruction,
    infos: &[AccountInfo<'_>],
    seeds: &[&[&[u8]]],
) -> ProgramResult {
    assert_eq!(instruction.program_id, solana_sdk_ids::system_program::ID);
    let tag = u32::from_le_bytes(instruction.data[..4].try_into().unwrap());
    match tag {
        0 | 2 => {
            let funding = u64::from_le_bytes(instruction.data[4..12].try_into().unwrap());
            **infos[0].try_borrow_mut_lamports()? -= funding;
            **infos[1].try_borrow_mut_lamports()? += funding;
            if tag == 0 {
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &ids().master).unwrap(),
                    *infos[1].key
                );
                *infos[1].try_borrow_mut_data()? =
                    Box::leak(vec![0; CONFIG_LEN].into_boxed_slice());
                infos[1].assign(&ids().master);
            }
        }
        8 => {
            *infos[0].try_borrow_mut_data()? = Box::leak(vec![0; CONFIG_LEN].into_boxed_slice());
        }
        1 => infos[0].assign(&ids().master),
        _ => panic!("unexpected System instruction"),
    }
    Ok(())
}

#[test]
fn initializes_fresh_and_prefunded_canonical_configurations() {
    for prefund in [0, 1, 1_000_000_000] {
        let (accounts, config) = initialization(prefund);
        let before = accounts[0].lamports() + accounts[1].lamports();
        initialize_with(
            &ids(),
            &accounts,
            config.clone(),
            || Ok(Rent::default()),
            simulate_system,
        )
        .unwrap();
        assert_eq!(accounts[0].lamports() + accounts[1].lamports(), before);
        assert_eq!(
            Config::decode(&accounts[1].try_borrow_data().unwrap()).unwrap(),
            config
        );
    }
}

#[test]
fn initialization_failure_noop_and_bad_roles_reject() {
    for change in 0..9 {
        let (mut accounts, mut config) = initialization(0);
        match change {
            0 => accounts[0].is_signer = false,
            1 => accounts[0].key = Box::leak(Box::new(Pubkey::new_unique())),
            2 => accounts[1].key = Box::leak(Box::new(Pubkey::new_unique())),
            3 => accounts[2].owner = Box::leak(Box::new(Pubkey::new_unique())),
            4 => config.paused = false,
            5 => config.relayer_enabled = true,
            6 => config.creation_stake_units = 100_000,
            7 => config.revision = 1,
            _ => config.pending_authority = Pubkey::new_unique(),
        }
        assert!(initialize_with(
            &ids(),
            &accounts,
            config,
            || Ok(Rent::default()),
            |_, _, _| panic!("unexpected CPI")
        )
        .is_err());
    }
    for no_op in [true, false] {
        let (accounts, config) = initialization(0);
        assert!(initialize_with(
            &ids(),
            &accounts,
            config,
            || Ok(Rent::default()),
            |_, _, _| {
                if no_op {
                    Ok(())
                } else {
                    Err(ProgramError::Custom(1234))
                }
            }
        )
        .is_err());
        assert_eq!(accounts[1].lamports(), 0);
    }
}

#[test]
fn unsafe_limits_and_zero_stakes_are_rejected_without_mutation() {
    let config = sample();
    assert!(MasterInstruction::SetStakes {
        revision: 0,
        creation: 0,
        tool: 1
    }
    .apply(&config, &config.authority)
    .is_err());
    for field in 0..3 {
        let mut bounds = config.session;
        match field {
            0 => bounds.maximum_duration_seconds = 0,
            1 => bounds.maximum_active_sessions = 0,
            _ => bounds.maximum_actions = 0,
        }
        assert!(MasterInstruction::SetSessionBounds {
            revision: 0,
            bounds
        }
        .apply(&config, &config.authority)
        .is_err());
    }
}
