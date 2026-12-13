use solana_account_info::AccountInfo;
use solana_pubkey::Pubkey;
use sovereign_protocol_abi::{
    accounts::{ApprovedToken, LauncherVerifier, ProtocolState, VettedLauncher},
    errors::CoordinatorError,
    image_uri::validate_image_uri,
    instructions::CreateSovereignArgs,
    names::{normalize_sovereign_name, NormalizedSovereignName},
    pda::{CanonicalPda, CoordinatorPda, LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM},
    primitives::FixedAscii200,
    AccountLayout,
};

use crate::{decode_runtime_account, RuntimeError};

pub struct CreationApprovalAccounts<'account, 'info> {
    pub approved_token: &'account AccountInfo<'info>,
    pub vetted_launcher: &'account AccountInfo<'info>,
    pub launcher_verifier: &'account AccountInfo<'info>,
}

pub struct CreationTokenAccounts<'account, 'info> {
    pub protocol_state: &'account AccountInfo<'info>,
    pub mint: &'account AccountInfo<'info>,
    pub token_program: &'account AccountInfo<'info>,
    pub approval: CreationApprovalAccounts<'account, 'info>,
}

#[derive(Debug, Clone, PartialEq)]
#[must_use = "Token preflight does not authorize or execute Sovereign creation"]
pub struct CreationToken {
    protocol: ProtocolState,
    approval: ApprovedToken,
    mint: crate::mint::ValidatedMint,
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::CreationToken {}
    #[cfg(feature = "creation-eligibility")]
    impl Sealed for crate::creation_eligibility::EligibleCreationTokenV1 {}
}

/// Common financial inputs; source-specific evidence stays on the concrete token type.
pub trait CreationTokenView: sealed::Sealed {
    fn protocol(&self) -> &ProtocolState;
    fn mint(&self) -> &crate::mint::ValidatedMint;
    fn mint_address(&self) -> &[u8; 32];
    fn token_program(&self) -> &[u8; 32];
}

impl CreationTokenView for CreationToken {
    fn protocol(&self) -> &ProtocolState {
        &self.protocol
    }
    fn mint(&self) -> &crate::mint::ValidatedMint {
        &self.mint
    }
    fn mint_address(&self) -> &[u8; 32] {
        &self.approval.mint
    }
    fn token_program(&self) -> &[u8; 32] {
        &self.approval.token_program
    }
}

#[cfg(feature = "creation-eligibility")]
impl CreationTokenView for crate::creation_eligibility::EligibleCreationTokenV1 {
    fn protocol(&self) -> &ProtocolState {
        self.protocol()
    }
    fn mint(&self) -> &crate::mint::ValidatedMint {
        self.mint()
    }
    fn mint_address(&self) -> &[u8; 32] {
        &self.snapshot().mint
    }
    fn token_program(&self) -> &[u8; 32] {
        &self.snapshot().token_program
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "Creation terms do not reserve IDs or execute creation"]
pub struct CreationTerms {
    sovereign_id: u64,
    next_sovereign_counter: u64,
    name: NormalizedSovereignName,
    image_uri: FixedAscii200,
    requested_inventory: u64,
    min_initial_inventory_received: u64,
    base_price: u64,
}

impl CreationTerms {
    pub fn sovereign_id(&self) -> u64 {
        self.sovereign_id
    }
    pub fn next_sovereign_counter(&self) -> u64 {
        self.next_sovereign_counter
    }
    pub fn name(&self) -> &NormalizedSovereignName {
        &self.name
    }
    pub fn image_uri(&self) -> &FixedAscii200 {
        &self.image_uri
    }
    pub fn requested_inventory(&self) -> u64 {
        self.requested_inventory
    }
    pub fn min_initial_inventory_received(&self) -> u64 {
        self.min_initial_inventory_received
    }
    pub fn base_price(&self) -> u64 {
        self.base_price
    }
}

impl CreationToken {
    pub fn protocol(&self) -> &ProtocolState {
        &self.protocol
    }

    pub fn approval(&self) -> &ApprovedToken {
        &self.approval
    }

    pub fn mint(&self) -> &crate::mint::ValidatedMint {
        &self.mint
    }

    pub fn prepare_creation_terms(
        &self,
        args: &CreateSovereignArgs,
    ) -> Result<CreationTerms, RuntimeError> {
        prepare_creation_terms(&self.protocol, args)
    }
}

pub(crate) fn prepare_creation_terms(
    protocol: &ProtocolState,
    args: &CreateSovereignArgs,
) -> Result<CreationTerms, RuntimeError> {
    if args.expected_sovereign_id != protocol.sovereign_counter {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::SovereignIdMismatch,
        ));
    }
    let next_sovereign_counter =
        protocol
            .sovereign_counter
            .checked_add(1)
            .ok_or(RuntimeError::Coordinator(
                CoordinatorError::ArithmeticOverflow,
            ))?;
    if args.requested_inventory == 0 || args.min_initial_inventory_received == 0 {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::InvalidInventory,
        ));
    }
    if args.min_initial_inventory_received > args.requested_inventory {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::InitialInventoryBelowMinimum,
        ));
    }
    if protocol.min_base_price == 0 || protocol.max_base_price < protocol.min_base_price {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::InvalidBasePriceBounds,
        ));
    }
    if args.base_price == 0
        || args.base_price < protocol.min_base_price
        || args.base_price > protocol.max_base_price
    {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::InvalidBasePrice,
        ));
    }
    let name = normalize_sovereign_name(&args.display_name).map_err(RuntimeError::Coordinator)?;
    validate_image_uri(&args.image_uri).map_err(RuntimeError::Coordinator)?;
    Ok(CreationTerms {
        sovereign_id: args.expected_sovereign_id,
        next_sovereign_counter,
        name,
        image_uri: args.image_uri.clone(),
        requested_inventory: args.requested_inventory,
        min_initial_inventory_received: args.min_initial_inventory_received,
        base_price: args.base_price,
    })
}

pub fn load_creation_token(
    coordinator_program: &Pubkey,
    accounts: CreationTokenAccounts<'_, '_>,
) -> Result<CreationToken, RuntimeError> {
    if coordinator_program == &Pubkey::default() {
        return Err(RuntimeError::WrongProgram);
    }
    let protocol_address = CoordinatorPda::ProtocolState
        .derive(&coordinator_program.to_bytes())
        .map_err(RuntimeError::Pda)?;
    let protocol: ProtocolState = decode_runtime_account(
        accounts.protocol_state,
        &Pubkey::new_from_array(protocol_address.address),
        coordinator_program,
    )?;
    validate_bump(protocol.bump, &protocol_address)?;
    if protocol.globally_paused {
        return Err(RuntimeError::Coordinator(CoordinatorError::ProtocolPaused));
    }
    let token_program = accounts.token_program.key;
    let program_bit = if *token_program == LEGACY_TOKEN_PROGRAM {
        1
    } else if *token_program == TOKEN_2022_PROGRAM {
        2
    } else {
        return Err(RuntimeError::UnsupportedTokenProgram);
    };
    if !accounts.token_program.executable {
        return Err(RuntimeError::Coordinator(CoordinatorError::InvalidProgram));
    }
    if protocol.allowed_token_programs & program_bit == 0 {
        return Err(RuntimeError::UnsupportedTokenProgram);
    }
    let approval = load_creation_approval(
        coordinator_program,
        accounts.mint.key,
        token_program,
        accounts.approval,
    )?;
    let mint = crate::mint::load_policy_mint(&protocol, accounts.mint, token_program)?;
    if mint.base.decimals != approval.token_decimals {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::InvalidAccountRelationship,
        ));
    }
    Ok(CreationToken {
        protocol,
        approval,
        mint,
    })
}

pub fn load_creation_approval(
    coordinator_program: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
    accounts: CreationApprovalAccounts<'_, '_>,
) -> Result<ApprovedToken, RuntimeError> {
    if coordinator_program == &Pubkey::default() {
        return Err(RuntimeError::WrongProgram);
    }
    let coordinator = coordinator_program.to_bytes();
    let mint = mint.to_bytes();
    let approved_address = CoordinatorPda::ApprovedToken { mint: &mint }
        .derive(&coordinator)
        .map_err(RuntimeError::Pda)?;
    let approval: ApprovedToken = load_registry(
        accounts.approved_token,
        &approved_address,
        coordinator_program,
        CoordinatorError::TokenNotApproved,
    )?;
    validate_bump(approval.bump, &approved_address)?;
    if approval.mint != mint {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::ProofIdentityMismatch,
        ));
    }
    if approval.token_program != token_program.to_bytes() {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::InvalidAccountRelationship,
        ));
    }
    if !approval.active {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::TokenApprovalInactive,
        ));
    }
    if approval.approval_generation == 0 {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::FreshProofRequired,
        ));
    }
    let launcher_address = CoordinatorPda::VettedLauncher {
        launcher_program: &approval.launcher_program,
    }
    .derive(&coordinator)
    .map_err(RuntimeError::Pda)?;
    let verifier_address = CoordinatorPda::LauncherVerifier {
        launcher_program: &approval.launcher_program,
        verifier_program: &approval.verifier_program,
        verifier_version: approval.verifier_version,
    }
    .derive(&coordinator)
    .map_err(RuntimeError::Pda)?;
    if approval.vetted_launcher != launcher_address.address
        || approval.launcher_verifier != verifier_address.address
    {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::ProofIdentityMismatch,
        ));
    }
    let launcher: VettedLauncher = load_registry(
        accounts.vetted_launcher,
        &launcher_address,
        coordinator_program,
        CoordinatorError::LauncherNotVetted,
    )?;
    validate_bump(launcher.bump, &launcher_address)?;
    if launcher.launcher_program != approval.launcher_program {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::ProofIdentityMismatch,
        ));
    }
    if !launcher.active {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::LauncherInactive,
        ));
    }
    let verifier: LauncherVerifier = load_registry(
        accounts.launcher_verifier,
        &verifier_address,
        coordinator_program,
        CoordinatorError::VerifierNotRegistered,
    )?;
    validate_bump(verifier.bump, &verifier_address)?;
    if verifier.launcher_program != approval.launcher_program
        || verifier.verifier_program != approval.verifier_program
        || verifier.verifier_version != approval.verifier_version
    {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::ProofIdentityMismatch,
        ));
    }
    if !verifier.active {
        return Err(RuntimeError::Coordinator(
            CoordinatorError::VerifierInactive,
        ));
    }
    Ok(approval)
}

fn load_registry<Record: AccountLayout>(
    account: &AccountInfo<'_>,
    canonical: &CanonicalPda,
    coordinator: &Pubkey,
    missing: CoordinatorError,
) -> Result<Record, RuntimeError> {
    if account.key.to_bytes() != canonical.address {
        return Err(RuntimeError::Coordinator(CoordinatorError::InvalidPda));
    }
    if account.executable {
        return Err(RuntimeError::ExecutableDataAccount);
    }
    if account.owner != coordinator {
        if account.owner == &solana_system_interface::program::ID
            && account
                .try_borrow_data()
                .map_err(RuntimeError::Program)?
                .is_empty()
        {
            return Err(RuntimeError::Coordinator(missing));
        }
        return Err(RuntimeError::Coordinator(CoordinatorError::InvalidOwner));
    }
    decode_runtime_account(
        account,
        &Pubkey::new_from_array(canonical.address),
        coordinator,
    )
}

fn validate_bump(bump: u8, canonical: &CanonicalPda) -> Result<(), RuntimeError> {
    if bump != canonical.bump {
        return Err(RuntimeError::Coordinator(CoordinatorError::InvalidPda));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use alloc::{vec, vec::Vec};
    use sovereign_protocol_abi::{decode_account, discriminator, encode_account, AccountView};

    fn with_accounts(
        mutate: impl FnOnce(&mut ApprovedToken, &mut VettedLauncher, &mut LauncherVerifier),
        test: impl FnOnce(&mut [AccountInfo<'_>], &Pubkey, &Pubkey, &Pubkey, &ApprovedToken),
    ) {
        let coordinator = Pubkey::new_from_array([6; 32]);
        let mint = Pubkey::new_from_array([7; 32]);
        let token_program = spl_token_2022::ID;
        let launcher_program = [8; 32];
        let verifier_program = [9; 32];
        let verifier_version = 4;
        let approved_address = CoordinatorPda::ApprovedToken {
            mint: &mint.to_bytes(),
        }
        .derive(&coordinator.to_bytes())
        .unwrap();
        let launcher_address = CoordinatorPda::VettedLauncher {
            launcher_program: &launcher_program,
        }
        .derive(&coordinator.to_bytes())
        .unwrap();
        let verifier_address = CoordinatorPda::LauncherVerifier {
            launcher_program: &launcher_program,
            verifier_program: &verifier_program,
            verifier_version,
        }
        .derive(&coordinator.to_bytes())
        .unwrap();
        let mut bytes = vec![0; ApprovedToken::LEN];
        bytes[..8].copy_from_slice(&discriminator("account", "ApprovedToken"));
        bytes[8] = 1;
        let mut approval: ApprovedToken = decode_account(
            AccountView {
                address: &approved_address.address,
                owner: &coordinator.to_bytes(),
                data: &bytes,
            },
            &approved_address.address,
            &coordinator.to_bytes(),
        )
        .unwrap();
        approval.bump = approved_address.bump;
        approval.active = true;
        approval.token_decimals = 9;
        approval.mint = mint.to_bytes();
        approval.token_program = token_program.to_bytes();
        approval.vetted_launcher = launcher_address.address;
        approval.launcher_program = launcher_program;
        approval.launcher_verifier = verifier_address.address;
        approval.verifier_program = verifier_program;
        approval.verifier_version = verifier_version;
        approval.approval_generation = 1;
        approval.canonical_origin_account = [10; 32];
        approval.proof_type = 42;
        approval.proof_hash = [11; 32];
        approval.verification_slot = 123;
        approval.token_policy_version = 1;
        let mut launcher = VettedLauncher {
            account_version: 1,
            bump: launcher_address.bump,
            active: true,
            launcher_program,
            approval_slot: 100,
            approval_timestamp: -100,
            approval_metadata_hash: [12; 32],
            rent_refund_recipient: [13; 32],
        };
        let mut verifier = LauncherVerifier {
            account_version: 1,
            bump: verifier_address.bump,
            active: true,
            supported_loader: 1,
            launcher_program,
            verifier_program,
            program_data_address: solana_loader_v3_interface::get_program_data_address(
                &Pubkey::new_from_array(verifier_program),
            )
            .to_bytes(),
            verifier_version,
            registration_slot: 101,
            approval_metadata_hash: [14; 32],
            rent_refund_recipient: [15; 32],
        };
        mutate(&mut approval, &mut launcher, &mut verifier);
        let mut storage = [
            (
                Pubkey::new_from_array(approved_address.address),
                123,
                encode_account(&approval).unwrap(),
            ),
            (
                Pubkey::new_from_array(launcher_address.address),
                456,
                encode_account(&launcher).unwrap(),
            ),
            (
                Pubkey::new_from_array(verifier_address.address),
                789,
                encode_account(&verifier).unwrap(),
            ),
        ];
        let mut infos: Vec<_> = storage
            .iter_mut()
            .map(|(address, balance, bytes)| {
                AccountInfo::new(
                    address,
                    false,
                    false,
                    balance,
                    bytes,
                    &coordinator,
                    false,
                    0,
                )
            })
            .collect();
        let before = snapshot(&infos);
        test(&mut infos, &coordinator, &mint, &token_program, &approval);
        assert_eq!(snapshot(&infos), before);
    }

    pub(crate) fn with_token_accounts(
        token_program: Pubkey,
        mutate: impl FnOnce(&mut ProtocolState, &mut Vec<u8>),
        test: impl FnOnce(&mut [AccountInfo<'_>], &Pubkey),
    ) {
        with_accounts(
            |approval, _, _| {
                approval.token_program = token_program.to_bytes();
            },
            |registries, coordinator, mint, _, _| {
                let canonical = CoordinatorPda::ProtocolState
                    .derive(&coordinator.to_bytes())
                    .unwrap();
                let mut protocol = ProtocolState {
                    account_version: 1,
                    bump: canonical.bump,
                    globally_paused: false,
                    allowed_token_programs: 3,
                    allowed_extension_count: 0,
                    authority: [1; 32],
                    pending_authority: [0; 32],
                    treasury: [2; 32],
                    authorized_trader: [3; 32],
                    authority_transfer_nonce: 0,
                    authority_proposed_at: 0,
                    authority_expires_at: 0,
                    sovereign_counter: 0,
                    creation_fee_lamports: 0,
                    min_base_price: 1,
                    max_base_price: u64::MAX,
                    max_swap_fee_bps: 2000,
                    token_policy_version: 7,
                    allowed_extension_ids: [0; 32],
                    protocol_event_sequence: 1,
                };
                let mut mint_data =
                    crate::mint::tests::mint_bytes(crate::mint::tests::base_mint(), None);
                mutate(&mut protocol, &mut mint_data);
                let mut storage: Vec<_> = registries
                    .iter()
                    .map(|account| {
                        (
                            *account.key,
                            *account.owner,
                            false,
                            false,
                            false,
                            account.lamports(),
                            account.try_borrow_data().unwrap().to_vec(),
                        )
                    })
                    .collect();
                storage.extend([
                    (
                        Pubkey::new_from_array(canonical.address),
                        *coordinator,
                        false,
                        true,
                        false,
                        100,
                        encode_account(&protocol).unwrap(),
                    ),
                    (*mint, token_program, false, false, false, 200, mint_data),
                    (
                        token_program,
                        solana_sdk_ids::bpf_loader_upgradeable::ID,
                        false,
                        false,
                        true,
                        300,
                        Vec::new(),
                    ),
                ]);
                let mut accounts: Vec<_> = storage
                    .iter_mut()
                    .map(
                        |(key, owner, signer, writable, executable, balance, data)| {
                            AccountInfo::new(
                                key,
                                *signer,
                                *writable,
                                balance,
                                data,
                                owner,
                                *executable,
                                0,
                            )
                        },
                    )
                    .collect();
                let before = snapshot(&accounts);
                test(&mut accounts, coordinator);
                assert_eq!(snapshot(&accounts), before);
            },
        );
    }

    fn load_token(
        accounts: &[AccountInfo<'_>],
        coordinator: &Pubkey,
    ) -> Result<CreationToken, RuntimeError> {
        load_creation_token(
            coordinator,
            CreationTokenAccounts {
                protocol_state: &accounts[3],
                mint: &accounts[4],
                token_program: &accounts[5],
                approval: CreationApprovalAccounts {
                    approved_token: &accounts[0],
                    vetted_launcher: &accounts[1],
                    launcher_verifier: &accounts[2],
                },
            },
        )
    }

    #[test]
    fn creation_token_loads_live_mint_and_current_policy_without_rewriting_approval() {
        with_token_accounts(
            TOKEN_2022_PROGRAM,
            |_, _| {},
            |accounts, coordinator| {
                let token = load_token(accounts, coordinator).unwrap();
                assert_eq!(token.protocol().token_policy_version, 7);
                assert_eq!(token.approval().token_policy_version, 1);
                assert_eq!(token.mint().base, crate::mint::tests::base_mint());
                assert!(token.mint().base.mint_authority.is_some());
                assert!(token.mint().transfer_fee_config.is_none());
            },
        );
    }

    #[test]
    fn creation_token_enforces_current_program_mask_for_both_token_programs() {
        for (program, bit) in [(LEGACY_TOKEN_PROGRAM, 1), (TOKEN_2022_PROGRAM, 2)] {
            for mask in 0..=3 {
                with_token_accounts(
                    program,
                    |protocol, _| {
                        protocol.allowed_token_programs = mask;
                    },
                    |accounts, coordinator| {
                        let result = load_token(accounts, coordinator);
                        if mask & bit != 0 {
                            assert_eq!(
                                result.unwrap().approval().token_program,
                                program.to_bytes()
                            );
                        } else {
                            assert_eq!(result, Err(RuntimeError::UnsupportedTokenProgram));
                        }
                    },
                );
            }
        }
    }

    #[test]
    fn creation_token_requires_every_live_extension_in_current_allowlist() {
        use spl_token_2022::extension::{
            metadata_pointer::MetadataPointer, transfer_fee::TransferFeeConfig, ExtensionType,
        };
        use spl_token_metadata_interface::state::TokenMetadata;
        for extensions in [
            vec![ExtensionType::TransferFeeConfig],
            vec![ExtensionType::MetadataPointer, ExtensionType::TokenMetadata],
            vec![
                ExtensionType::TransferFeeConfig,
                ExtensionType::MetadataPointer,
                ExtensionType::TokenMetadata,
            ],
        ] {
            for omitted in 0..=extensions.len() {
                with_token_accounts(
                    TOKEN_2022_PROGRAM,
                    |protocol, data| {
                        let allowed: Vec<_> = extensions
                            .iter()
                            .enumerate()
                            .filter(|(index, _)| *index != omitted)
                            .map(|(_, extension)| *extension as u16)
                            .collect();
                        protocol.allowed_extension_count = allowed.len() as u8;
                        protocol.allowed_extension_ids[..allowed.len()].copy_from_slice(&allowed);
                        if extensions.len() == 1 {
                            *data = crate::mint::tests::mint_bytes(
                                crate::mint::tests::base_mint(),
                                Some(TransferFeeConfig::default()),
                            );
                        } else {
                            let mint = Pubkey::new_from_array([7; 32]);
                            let metadata = TokenMetadata {
                                mint,
                                name: "Fixture".into(),
                                symbol: "TEST".into(),
                                uri: "https://example.invalid/token".into(),
                                ..Default::default()
                            };
                            let pointer = MetadataPointer {
                                authority: None.try_into().unwrap(),
                                metadata_address: Some(mint).try_into().unwrap(),
                            };
                            *data = crate::mint::tests::metadata_bytes(
                                mint,
                                &metadata,
                                pointer,
                                extensions.len() == 3,
                            );
                        }
                    },
                    |accounts, coordinator| {
                        let result = load_token(accounts, coordinator);
                        if omitted == extensions.len() {
                            let token = result.unwrap();
                            assert_eq!(
                                token.protocol().allowed_extension_count as usize,
                                extensions.len()
                            );
                            assert_eq!(
                                token.mint().transfer_fee_config.is_some(),
                                extensions.contains(&ExtensionType::TransferFeeConfig)
                            );
                            assert_eq!(token.approval().token_policy_version, 1);
                        } else {
                            assert_eq!(result, Err(RuntimeError::UnsupportedMintExtension));
                        }
                    },
                );
            }
        }
    }

    #[test]
    fn creation_rechecks_live_mutable_metadata_under_the_fixture_policy() {
        use spl_token_2022::extension::{metadata_pointer::MetadataPointer, ExtensionType};
        use spl_token_metadata_interface::state::TokenMetadata;

        for display in ["Original", "Updated display metadata"] {
            with_token_accounts(
                TOKEN_2022_PROGRAM,
                |protocol, data| {
                    let extensions = [
                        ExtensionType::MetadataPointer as u16,
                        ExtensionType::TokenMetadata as u16,
                    ];
                    protocol.allowed_extension_count = 2;
                    protocol.allowed_extension_ids[..2].copy_from_slice(&extensions);
                    let mint = Pubkey::new_from_array([7; 32]);
                    let metadata = TokenMetadata {
                        mint,
                        update_authority: Some(Pubkey::new_from_array([9; 32])).try_into().unwrap(),
                        name: display.into(),
                        symbol: "TEST".into(),
                        uri: "https://example.invalid/token".into(),
                        ..Default::default()
                    };
                    *data = crate::mint::tests::metadata_bytes(
                        mint,
                        &metadata,
                        MetadataPointer {
                            authority: None.try_into().unwrap(),
                            metadata_address: Some(mint).try_into().unwrap(),
                        },
                        false,
                    );
                },
                |accounts, coordinator| {
                    let result = load_token(accounts, coordinator);
                    if cfg!(feature = "mutable-display-metadata") {
                        let token = result.unwrap();
                        assert_eq!(token.mint().base.decimals, 9);
                        assert_eq!(token.approval().approval_generation, 1);
                    } else {
                        assert_eq!(result, Err(RuntimeError::MintPolicy));
                    }
                },
            );
        }
    }

    #[test]
    fn creation_token_allowlist_cannot_override_hard_mint_safety() {
        use solana_program_option::COption;
        use spl_token_2022::extension::{
            transfer_fee::TransferFeeConfig, transfer_hook::TransferHook,
            BaseStateWithExtensionsMut, ExtensionType, StateWithExtensionsMut,
        };
        for case in [
            "freeze",
            "mutable_fee",
            "older_confiscatory",
            "newer_confiscatory",
            "decimals",
            "hook",
            "decimal_mismatch",
            "withdraw_authority",
        ] {
            with_token_accounts(
                TOKEN_2022_PROGRAM,
                |protocol, data| {
                    let extension = if case == "hook" {
                        ExtensionType::TransferHook
                    } else {
                        ExtensionType::TransferFeeConfig
                    };
                    protocol.allowed_extension_count = 1;
                    protocol.allowed_extension_ids[0] = extension as u16;
                    let mut base = crate::mint::tests::base_mint();
                    let mut config = TransferFeeConfig::default();
                    match case {
                        "freeze" => {
                            base.freeze_authority = COption::Some(Pubkey::new_from_array([8; 32]))
                        }
                        "mutable_fee" => {
                            config.transfer_fee_config_authority =
                                Some(Pubkey::new_from_array([8; 32])).try_into().unwrap()
                        }
                        "older_confiscatory" => {
                            config.older_transfer_fee.transfer_fee_basis_points = 10000.into()
                        }
                        "newer_confiscatory" => {
                            config.newer_transfer_fee.transfer_fee_basis_points = 10000.into()
                        }
                        "decimals" => base.decimals = 20,
                        "decimal_mismatch" => base.decimals = 8,
                        "withdraw_authority" => {
                            config.withdraw_withheld_authority =
                                Some(Pubkey::new_from_array([8; 32])).try_into().unwrap()
                        }
                        _ => (),
                    }
                    *data = crate::mint::tests::mint_bytes(base, Some(config));
                    if case == "hook" {
                        *data = vec![
                            0;
                            ExtensionType::try_calculate_account_len::<
                                spl_token_2022::state::Mint,
                            >(&[extension])
                            .unwrap()
                        ];
                        let mut state = StateWithExtensionsMut::<spl_token_2022::state::Mint>::unpack_uninitialized(data).unwrap();
                        state.init_extension::<TransferHook>(true).unwrap();
                        state.base = base;
                        state.pack_base();
                        state.init_account_type().unwrap();
                    }
                },
                |accounts, coordinator| {
                    let result = load_token(accounts, coordinator);
                    if case == "withdraw_authority" {
                        let token = result.unwrap();
                        assert_eq!(
                            Option::<Pubkey>::from(
                                token
                                    .mint()
                                    .transfer_fee_config
                                    .unwrap()
                                    .withdraw_withheld_authority
                            ),
                            Some(Pubkey::new_from_array([8; 32]))
                        );
                    } else {
                        let error = match case {
                            "freeze" => RuntimeError::UnsafeFreezeAuthority,
                            "hook" => RuntimeError::UnsupportedMintExtension,
                            "decimal_mismatch" => RuntimeError::Coordinator(
                                CoordinatorError::InvalidAccountRelationship,
                            ),
                            _ => RuntimeError::MintPolicy,
                        };
                        assert_eq!(result, Err(error), "{case}");
                    }
                },
            );
        }
        with_token_accounts(
            LEGACY_TOKEN_PROGRAM,
            |_, data| {
                let mut base = crate::mint::tests::base_mint();
                base.freeze_authority = COption::Some(Pubkey::new_from_array([8; 32]));
                *data = crate::mint::tests::mint_bytes(base, None);
            },
            |accounts, coordinator| {
                assert_eq!(
                    load_token(accounts, coordinator),
                    Err(RuntimeError::UnsafeFreezeAuthority)
                );
            },
        );
    }

    #[test]
    fn creation_token_rejects_pause_policy_and_revocation_before_mint_borrows() {
        for case in [
            "paused",
            "program_disabled",
            "bump",
            "approval",
            "launcher",
            "verifier",
        ] {
            with_token_accounts(
                TOKEN_2022_PROGRAM,
                |protocol, _| match case {
                    "paused" => protocol.globally_paused = true,
                    "program_disabled" => protocol.allowed_token_programs = 1,
                    "bump" => protocol.bump ^= 1,
                    _ => (),
                },
                |accounts, coordinator| {
                    let revoked = match case {
                        "approval" => Some(0),
                        "launcher" => Some(1),
                        "verifier" => Some(2),
                        _ => None,
                    };
                    if let Some(index) = revoked {
                        accounts[index].try_borrow_mut_data().unwrap()[10] = 0;
                    }
                    let mint = accounts[4].clone();
                    let held = mint.try_borrow_mut_data().unwrap();
                    let error = match case {
                        "paused" => RuntimeError::Coordinator(CoordinatorError::ProtocolPaused),
                        "program_disabled" => RuntimeError::UnsupportedTokenProgram,
                        "bump" => RuntimeError::Coordinator(CoordinatorError::InvalidPda),
                        "approval" => {
                            RuntimeError::Coordinator(CoordinatorError::TokenApprovalInactive)
                        }
                        "launcher" => RuntimeError::Coordinator(CoordinatorError::LauncherInactive),
                        _ => RuntimeError::Coordinator(CoordinatorError::VerifierInactive),
                    };
                    assert_eq!(load_token(accounts, coordinator), Err(error));
                    drop(held);
                    if let Some(index) = revoked {
                        accounts[index].try_borrow_mut_data().unwrap()[10] = 1;
                    }
                },
            );
        }
    }

    #[test]
    fn creation_token_authenticates_live_accounts_and_propagates_borrow_failures() {
        use solana_program_error::ProgramError;
        use sovereign_protocol_abi::AbiError;
        const WRONG: Pubkey = Pubkey::new_from_array([99; 32]);
        for index in [3, 4] {
            with_token_accounts(
                TOKEN_2022_PROGRAM,
                |_, _| {},
                |accounts, coordinator| {
                    let original = accounts[index].clone();
                    let held = original.try_borrow_mut_data().unwrap();
                    accounts[index].key = &WRONG;
                    let error = if index == 3 {
                        RuntimeError::Abi(AbiError::AddressMismatch)
                    } else {
                        RuntimeError::Coordinator(CoordinatorError::InvalidPda)
                    };
                    assert_eq!(load_token(accounts, coordinator), Err(error));
                    accounts[index].key = original.key;
                    accounts[index].owner = &WRONG;
                    assert_eq!(
                        load_token(accounts, coordinator),
                        Err(RuntimeError::Abi(AbiError::OwnerMismatch))
                    );
                    accounts[index].owner = original.owner;
                    accounts[index].executable = true;
                    assert_eq!(
                        load_token(accounts, coordinator),
                        Err(RuntimeError::ExecutableDataAccount)
                    );
                    accounts[index].executable = false;
                    assert_eq!(
                        load_token(accounts, coordinator),
                        Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                    );
                    assert_eq!(
                        load_token(accounts, &Pubkey::default()),
                        Err(RuntimeError::WrongProgram)
                    );
                    drop(held);
                },
            );
        }
        with_token_accounts(
            TOKEN_2022_PROGRAM,
            |_, _| {},
            |accounts, coordinator| {
                let mint = accounts[4].clone();
                let held = mint.try_borrow_mut_data().unwrap();
                accounts[5].executable = false;
                assert_eq!(
                    load_token(accounts, coordinator),
                    Err(RuntimeError::Coordinator(CoordinatorError::InvalidProgram))
                );
                accounts[5].executable = true;
                let key = accounts[5].key;
                accounts[5].key = &WRONG;
                assert_eq!(
                    load_token(accounts, coordinator),
                    Err(RuntimeError::UnsupportedTokenProgram)
                );
                accounts[5].key = key;
                drop(held);
            },
        );
    }

    #[test]
    fn creation_token_rejects_malformed_policy_before_extension_list_indexing() {
        use sovereign_protocol_abi::AbiError;
        for (offset, value) in [(11, 4), (12, 33), (12, 2), (203, 1)] {
            with_token_accounts(
                TOKEN_2022_PROGRAM,
                |_, _| {},
                |accounts, coordinator| {
                    let previous = accounts[3].try_borrow_data().unwrap()[offset];
                    accounts[3].try_borrow_mut_data().unwrap()[offset] = value;
                    let mint = accounts[4].clone();
                    let held = mint.try_borrow_mut_data().unwrap();
                    assert_eq!(
                        load_token(accounts, coordinator),
                        Err(RuntimeError::Abi(AbiError::InvalidEncoding))
                    );
                    drop(held);
                    accounts[3].try_borrow_mut_data().unwrap()[offset] = previous;
                },
            );
        }
    }

    pub(crate) fn creation_args() -> CreateSovereignArgs {
        use sovereign_protocol_abi::primitives::{FixedAscii200, FixedAscii32};
        let input = b"  The   GOR Father!  ";
        let mut display_name = FixedAscii32 {
            len: input.len() as u8,
            bytes: [0; 32],
        };
        display_name.bytes[..input.len()].copy_from_slice(input);
        CreateSovereignArgs {
            expected_sovereign_id: 0,
            display_name,
            image_uri: FixedAscii200 {
                len: 0,
                bytes: [0; 200],
            },
            requested_inventory: 1_000_000_000,
            min_initial_inventory_received: 900_000_000,
            base_price: 1,
        }
    }

    #[test]
    fn creation_terms_normalize_names_and_plan_counter_without_reserving_id() {
        with_token_accounts(
            TOKEN_2022_PROGRAM,
            |_, _| {},
            |accounts, coordinator| {
                let token = load_token(accounts, coordinator).unwrap();
                let before = token.clone();
                let args = creation_args();
                let terms = token.prepare_creation_terms(&args).unwrap();
                assert_eq!(terms.sovereign_id(), 0);
                assert_eq!(terms.next_sovereign_counter(), 1);
                assert_eq!(
                    terms.name(),
                    &normalize_sovereign_name(&args.display_name).unwrap()
                );
                assert_eq!(terms.requested_inventory(), args.requested_inventory);
                assert_eq!(
                    terms.min_initial_inventory_received(),
                    args.min_initial_inventory_received
                );
                assert_eq!(terms.base_price(), args.base_price);
                assert_eq!(token.prepare_creation_terms(&args), Ok(terms));
                assert_eq!(token, before);
            },
        );
    }

    #[test]
    fn creation_terms_reject_invalid_names_amounts_and_stale_ids() {
        for case in [
            "id",
            "inventory",
            "minimum",
            "unreachable_minimum",
            "price",
            "short_name",
            "padding",
            "name_length",
        ] {
            with_token_accounts(
                TOKEN_2022_PROGRAM,
                |_, _| {},
                |accounts, coordinator| {
                    let token = load_token(accounts, coordinator).unwrap();
                    let mut args = creation_args();
                    match case {
                        "id" => args.expected_sovereign_id = 1,
                        "inventory" => args.requested_inventory = 0,
                        "minimum" => args.min_initial_inventory_received = 0,
                        "unreachable_minimum" => {
                            args.min_initial_inventory_received = args.requested_inventory + 1
                        }
                        "price" => args.base_price = 0,
                        "short_name" => {
                            args.display_name.bytes.fill(0);
                            args.display_name.len = 2;
                            args.display_name.bytes[..2].copy_from_slice(b"ab");
                        }
                        "padding" => args.display_name.bytes[31] = b'X',
                        _ => args.display_name.len = u8::MAX,
                    }
                    let error = match case {
                        "id" => CoordinatorError::SovereignIdMismatch,
                        "inventory" | "minimum" => CoordinatorError::InvalidInventory,
                        "unreachable_minimum" => CoordinatorError::InitialInventoryBelowMinimum,
                        "price" => CoordinatorError::InvalidBasePrice,
                        _ => CoordinatorError::InvalidSovereignName,
                    };
                    assert_eq!(
                        token.prepare_creation_terms(&args),
                        Err(RuntimeError::Coordinator(error)),
                        "{case}"
                    );
                },
            );
        }
    }

    #[test]
    fn creation_terms_use_current_price_bounds_and_checked_counter() {
        for (minimum, maximum) in [(1, u64::MAX), (10, 20), (10, 10), (0, 20), (20, 10)] {
            with_token_accounts(
                TOKEN_2022_PROGRAM,
                |protocol, _| {
                    protocol.min_base_price = minimum;
                    protocol.max_base_price = maximum;
                },
                |accounts, coordinator| {
                    let token = load_token(accounts, coordinator).unwrap();
                    for price in [0, 1, 9, 10, 20, 21, u64::MAX] {
                        let mut args = creation_args();
                        args.base_price = price;
                        args.requested_inventory = u64::MAX;
                        args.min_initial_inventory_received = u64::MAX;
                        let result = token.prepare_creation_terms(&args);
                        if minimum == 0 || maximum < minimum {
                            assert_eq!(
                                result,
                                Err(RuntimeError::Coordinator(
                                    CoordinatorError::InvalidBasePriceBounds
                                ))
                            );
                        } else if price < minimum || price > maximum {
                            assert_eq!(
                                result,
                                Err(RuntimeError::Coordinator(
                                    CoordinatorError::InvalidBasePrice
                                ))
                            );
                        } else {
                            let terms = result.unwrap();
                            assert_eq!(terms.base_price(), price);
                            assert_eq!(terms.requested_inventory(), u64::MAX);
                            assert_eq!(terms.min_initial_inventory_received(), u64::MAX);
                        }
                    }
                },
            );
        }
        for counter in [u64::MAX - 1, u64::MAX] {
            with_token_accounts(
                TOKEN_2022_PROGRAM,
                |protocol, _| {
                    protocol.sovereign_counter = counter;
                },
                |accounts, coordinator| {
                    let token = load_token(accounts, coordinator).unwrap();
                    let mut args = creation_args();
                    args.expected_sovereign_id = counter;
                    let result = token.prepare_creation_terms(&args);
                    if counter == u64::MAX {
                        assert_eq!(
                            result,
                            Err(RuntimeError::Coordinator(
                                CoordinatorError::ArithmeticOverflow
                            ))
                        );
                    } else {
                        assert_eq!(result.unwrap().next_sovereign_counter(), u64::MAX);
                    }
                },
            );
        }
    }

    #[test]
    fn creation_terms_validate_image_uri_and_preserve_submitted_bytes() {
        for (value, valid) in [
            ("", true),
            ("https://Example.COM/image%2Epng?x=1", true),
            ("http://a.b/image.png", false),
            ("https://a.b/%2e%2e/image", false),
            ("ipfs://not-a-cid/image.png", false),
            ("ar://not-an-id", false),
        ] {
            with_token_accounts(
                TOKEN_2022_PROGRAM,
                |_, _| {},
                |accounts, coordinator| {
                    let token = load_token(accounts, coordinator).unwrap();
                    let mut args = creation_args();
                    args.image_uri.len = value.len() as u8;
                    args.image_uri.bytes[..value.len()].copy_from_slice(value.as_bytes());
                    let before = args.clone();
                    let result = token.prepare_creation_terms(&args);
                    if valid {
                        assert_eq!(result.unwrap().image_uri(), &args.image_uri);
                    } else {
                        assert_eq!(
                            result,
                            Err(RuntimeError::Coordinator(CoordinatorError::InvalidImageUri))
                        );
                    }
                    assert_eq!(args, before);
                },
            );
        }
        for malformed_length in [false, true] {
            with_token_accounts(
                TOKEN_2022_PROGRAM,
                |_, _| {},
                |accounts, coordinator| {
                    let token = load_token(accounts, coordinator).unwrap();
                    let mut args = creation_args();
                    if malformed_length {
                        args.image_uri.len = u8::MAX;
                    } else {
                        args.image_uri.bytes[199] = b'X';
                    }
                    assert_eq!(
                        token.prepare_creation_terms(&args),
                        Err(RuntimeError::Coordinator(CoordinatorError::InvalidImageUri))
                    );
                },
            );
        }
    }

    fn snapshot(accounts: &[AccountInfo<'_>]) -> Vec<(u64, Vec<u8>)> {
        accounts
            .iter()
            .map(|account| {
                (
                    account.lamports(),
                    account.try_borrow_data().unwrap().to_vec(),
                )
            })
            .collect()
    }

    fn load(
        accounts: &[AccountInfo<'_>],
        coordinator: &Pubkey,
        mint: &Pubkey,
        token_program: &Pubkey,
    ) -> Result<ApprovedToken, RuntimeError> {
        load_creation_approval(
            coordinator,
            mint,
            token_program,
            CreationApprovalAccounts {
                approved_token: &accounts[0],
                vetted_launcher: &accounts[1],
                launcher_verifier: &accounts[2],
            },
        )
    }

    #[test]
    fn creation_approval_preserves_historical_proof_without_sysvars_or_cpi() {
        for generation in [1, u64::MAX] {
            with_accounts(
                |approval, _, _| {
                    approval.approval_generation = generation;
                },
                |accounts, coordinator, mint, token_program, approval| {
                    assert_eq!(
                        load(accounts, coordinator, mint, token_program),
                        Ok(approval.clone())
                    );
                },
            );
        }
        with_accounts(
            |approval, _, _| {
                approval.verification_slot = 0;
                approval.proof_type = 0;
                approval.proof_hash = [0; 32];
                approval.token_policy_version = 99;
            },
            |accounts, coordinator, mint, token_program, approval| {
                assert_eq!(
                    load(accounts, coordinator, mint, token_program),
                    Ok(approval.clone())
                );
            },
        );
    }

    #[test]
    fn creation_approval_rejects_inactive_dependencies_and_unproven_generation() {
        for case in 0..4 {
            with_accounts(
                |approval, launcher, verifier| match case {
                    0 => approval.active = false,
                    1 => launcher.active = false,
                    2 => verifier.active = false,
                    _ => approval.approval_generation = 0,
                },
                |accounts, coordinator, mint, token_program, _| {
                    let error = [
                        CoordinatorError::TokenApprovalInactive,
                        CoordinatorError::LauncherInactive,
                        CoordinatorError::VerifierInactive,
                        CoordinatorError::FreshProofRequired,
                    ][case];
                    assert_eq!(
                        load(accounts, coordinator, mint, token_program),
                        Err(RuntimeError::Coordinator(error))
                    );
                },
            );
        }
    }

    #[test]
    fn creation_approval_rejects_stored_identity_and_bump_substitution() {
        for case in 0..14 {
            with_accounts(
                |approval, launcher, verifier| match case {
                    0 => approval.mint = [88; 32],
                    1 => approval.vetted_launcher = [88; 32],
                    2 => approval.launcher_verifier = [88; 32],
                    3 => approval.launcher_program = [88; 32],
                    4 => approval.verifier_program = [88; 32],
                    5 => approval.verifier_version += 1,
                    6 => launcher.launcher_program = [88; 32],
                    7 => verifier.launcher_program = [88; 32],
                    8 => verifier.verifier_program = [88; 32],
                    9 => verifier.verifier_version += 1,
                    10 => approval.bump ^= 1,
                    11 => launcher.bump ^= 1,
                    12 => verifier.bump ^= 1,
                    _ => approval.token_program = [88; 32],
                },
                |accounts, coordinator, mint, token_program, _| {
                    let error = match case {
                        10..=12 => CoordinatorError::InvalidPda,
                        13 => CoordinatorError::InvalidAccountRelationship,
                        _ => CoordinatorError::ProofIdentityMismatch,
                    };
                    assert_eq!(
                        load(accounts, coordinator, mint, token_program),
                        Err(RuntimeError::Coordinator(error)),
                        "case {case}"
                    );
                },
            );
        }
    }

    #[test]
    fn creation_approval_checks_metadata_before_borrows_and_propagates_borrow_errors() {
        use solana_program_error::ProgramError;
        const WRONG: Pubkey = Pubkey::new_from_array([99; 32]);
        for index in 0..3 {
            with_accounts(
                |_, _, _| {},
                |accounts, coordinator, mint, token_program, _| {
                    let original = accounts[index].clone();
                    let held = original.try_borrow_mut_data().unwrap();
                    accounts[index].key = &WRONG;
                    assert_eq!(
                        load(accounts, coordinator, mint, token_program),
                        Err(RuntimeError::Coordinator(CoordinatorError::InvalidPda))
                    );
                    accounts[index].key = original.key;
                    accounts[index].owner = &WRONG;
                    assert_eq!(
                        load(accounts, coordinator, mint, token_program),
                        Err(RuntimeError::Coordinator(CoordinatorError::InvalidOwner))
                    );
                    accounts[index].owner = original.owner;
                    accounts[index].executable = true;
                    assert_eq!(
                        load(accounts, coordinator, mint, token_program),
                        Err(RuntimeError::ExecutableDataAccount)
                    );
                    accounts[index].executable = false;
                    assert_eq!(
                        load(accounts, coordinator, mint, token_program),
                        Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                    );
                    accounts[index].owner = &solana_system_interface::program::ID;
                    assert_eq!(
                        load(accounts, coordinator, mint, token_program),
                        Err(RuntimeError::Program(ProgramError::AccountBorrowFailed))
                    );
                    accounts[index].owner = original.owner;
                    drop(held);
                    assert_eq!(
                        load(accounts, &Pubkey::default(), mint, token_program),
                        Err(RuntimeError::WrongProgram)
                    );
                    assert_eq!(
                        load(accounts, coordinator, &WRONG, token_program),
                        Err(RuntimeError::Coordinator(CoordinatorError::InvalidPda))
                    );
                    assert_eq!(
                        load(accounts, coordinator, mint, &WRONG),
                        Err(RuntimeError::Coordinator(
                            CoordinatorError::InvalidAccountRelationship
                        ))
                    );
                },
            );
        }
    }

    #[test]
    fn creation_approval_classifies_absent_canonical_registries() {
        for index in 0..3 {
            with_accounts(
                |_, _, _| {},
                |accounts, coordinator, mint, token_program, _| {
                    let owner = accounts[index].owner;
                    accounts[index].owner = &solana_system_interface::program::ID;
                    assert_eq!(
                        load(accounts, coordinator, mint, token_program),
                        Err(RuntimeError::Coordinator(CoordinatorError::InvalidOwner))
                    );
                    let data =
                        core::mem::take(&mut *accounts[index].try_borrow_mut_data().unwrap());
                    let error = [
                        CoordinatorError::TokenNotApproved,
                        CoordinatorError::LauncherNotVetted,
                        CoordinatorError::VerifierNotRegistered,
                    ][index];
                    assert_eq!(
                        load(accounts, coordinator, mint, token_program),
                        Err(RuntimeError::Coordinator(error))
                    );
                    *accounts[index].try_borrow_mut_data().unwrap() = data;
                    accounts[index].owner = owner;
                },
            );
        }
    }

    #[test]
    fn creation_approval_rejects_noncanonical_registry_encodings() {
        use sovereign_protocol_abi::AbiError;
        for index in 0..3 {
            for (offset, value, error) in [
                (0, 0, AbiError::DiscriminatorMismatch),
                (8, 2, AbiError::UnsupportedVersion),
                (10, 2, AbiError::InvalidEncoding),
            ] {
                with_accounts(
                    |_, _, _| {},
                    |accounts, coordinator, mint, token_program, _| {
                        let previous = accounts[index].try_borrow_data().unwrap()[offset];
                        accounts[index].try_borrow_mut_data().unwrap()[offset] =
                            if offset == 0 { previous ^ 1 } else { value };
                        assert_eq!(
                            load(accounts, coordinator, mint, token_program),
                            Err(RuntimeError::Abi(error))
                        );
                        accounts[index].try_borrow_mut_data().unwrap()[offset] = previous;
                    },
                );
            }
            with_accounts(
                |_, _, _| {},
                |accounts, coordinator, mint, token_program, _| {
                    let data =
                        core::mem::take(&mut *accounts[index].try_borrow_mut_data().unwrap());
                    assert_eq!(
                        load(accounts, coordinator, mint, token_program),
                        Err(RuntimeError::Abi(AbiError::LengthMismatch))
                    );
                    *accounts[index].try_borrow_mut_data().unwrap() = data;
                },
            );
        }
    }
}
