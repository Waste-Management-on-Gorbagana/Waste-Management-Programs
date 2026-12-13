use super::*;
use alloc::{boxed::Box, vec};
use solana_sysvar::rent::Rent;
use sovereign_protocol_abi::{
    accounts::{Lifecycle, SovereignV3},
    creation_eligibility::{
        AdminCreationEvidenceV1, CreationEligibilitySnapshotV1, CreationEvidenceV1,
        DumpsterCreationEvidenceV1,
    },
    fee_policy::InventoryFeePolicyV1,
    pda::TOKEN_2022_PROGRAM,
    AccountLayout,
};

fn info<'info>(key: Pubkey, owner: Pubkey, data: Vec<u8>, lamports: u64) -> AccountInfo<'info> {
    AccountInfo::new(
        Box::leak(Box::new(key)),
        false,
        true,
        Box::leak(Box::new(lamports)),
        Box::leak(data.into_boxed_slice()),
        Box::leak(Box::new(owner)),
        false,
        0,
    )
}

// Fixture construction only, not an on-chain migration or an eligibility authorization.
pub(crate) fn v3_fixture<'info>(old: &AccountInfo<'info>, admin: bool) -> AccountInfo<'info> {
    let record: SovereignV2 = decode_runtime_account(old, old.key, old.owner).unwrap();
    let snapshot = CreationEligibilitySnapshotV1 {
        version: 1,
        mint: record.token_mint,
        token_program: record.token_program,
        admin_decision: sovereign_protocol_abi::admin_approval::address(
            &old.owner.to_bytes(),
            &record.token_mint,
        )
        .unwrap()
        .address,
        admin_decision_revision: if admin { 3 } else { 0 },
        evidence: if admin {
            CreationEvidenceV1::Admin(AdminCreationEvidenceV1 {
                authority: [31; 32],
                approval_generation: 2,
                approval_slot: 1,
                token_policy_version: 1,
                mint_snapshot_hash: [32; 32],
            })
        } else {
            CreationEvidenceV1::Dumpster(Box::new(DumpsterCreationEvidenceV1 {
                approved_token: [33; 32],
                approval_generation: 1,
                vetted_launcher: [34; 32],
                launcher_program: Pubkey::from_str_const(
                    "DUMPfA5gPgYgRA6xJ5vKtypK6jnVxywbkj7eb6k9HhdC",
                )
                .to_bytes(),
                launcher_verifier: [35; 32],
                verifier_program: sovereign_protocol_abi::dumpster::FIXTURE_VERIFIER.to_bytes(),
                verifier_version: 1,
                proof_type: 1,
                canonical_origin_account: [36; 32],
                migration_pool: [37; 32],
                proof_hash: [38; 32],
                graduation_evidence_hash: [39; 32],
                verification_slot: 1,
                token_policy_version: 1,
            }))
        },
    };
    let mut evidence = snapshot.encode().unwrap();
    evidence.resize(420, 0);
    let mut bytes = old.try_borrow_data().unwrap().to_vec();
    bytes.splice(384..480, evidence);
    bytes[..8].copy_from_slice(&sovereign_protocol_abi::discriminator(
        "account",
        SovereignV3::NAME,
    ));
    bytes[8] = SovereignV3::VERSION;
    let mut result = info(
        *old.key,
        *old.owner,
        bytes,
        old.lamports()
            .max(Rent::default().minimum_balance(SovereignV3::LEN)),
    );
    result.is_signer = old.is_signer;
    result.is_writable = old.is_writable;
    decode_runtime_account::<SovereignV3>(&result, result.key, result.owner).unwrap();
    result
}

fn legacy() -> AccountInfo<'static> {
    let mut bytes = vec![0; SovereignV2::LEN];
    bytes[..8].copy_from_slice(&sovereign_protocol_abi::discriminator(
        "account",
        SovereignV2::NAME,
    ));
    bytes[8] = SovereignV2::VERSION;
    bytes[320..352].fill(7);
    bytes[352..384].copy_from_slice(&TOKEN_2022_PROGRAM.to_bytes());
    bytes[384..480].fill(8);
    bytes[648..656].copy_from_slice(&1000u64.to_le_bytes());
    bytes[656..756].copy_from_slice(
        &InventoryFeePolicyV1::creation_default(1000)
            .unwrap()
            .encode()
            .unwrap(),
    );
    info(
        Pubkey::new_from_array([4; 32]),
        Pubkey::new_from_array([6; 32]),
        bytes,
        Rent::default().minimum_balance(SovereignV2::LEN),
    )
}

#[test]
fn financial_writes_preserve_version_and_evidence_without_reapproval() {
    for format in 0..3 {
        let account = if format == 0 {
            legacy()
        } else {
            v3_fixture(&legacy(), format == 1)
        };
        let result = load(&account, account.key, account.owner);
        if format != 0 && !cfg!(feature = "creation-eligibility") {
            assert!(result.is_err());
            continue;
        }
        let mut loaded = result.unwrap();
        let original = account.try_borrow_data().unwrap().to_vec();
        assert_eq!(loaded.encode().unwrap(), original);
        for lifecycle in [Lifecycle::Open, Lifecycle::Paused, Lifecycle::Closed] {
            loaded.lifecycle = lifecycle;
            loaded.closed_at = -100;
            loaded.event_sequence += 1;
            loaded.fee_policy.revision += 1;
            loaded.remaining_bin_arrays = 2;
            let bytes = loaded.encode().unwrap();
            assert_eq!(bytes.len(), original.len());
            assert_eq!(&bytes[..9], &original[..9]);
            let evidence_end = if format == 0 { 480 } else { 804 };
            assert_eq!(&bytes[384..evidence_end], &original[384..evidence_end]);
            account
                .try_borrow_mut_data()
                .unwrap()
                .copy_from_slice(&bytes);
            let read = load(&account, account.key, account.owner).unwrap();
            assert_eq!(read, loaded);
            assert_eq!(read.lifecycle, lifecycle);
        }
        loaded.account_version = 99;
        assert!(loaded.encode().is_err());
    }
}

#[test]
fn financial_loader_rejects_wrong_identity_version_length_and_borrows() {
    for account in [
        legacy(),
        v3_fixture(&legacy(), true),
        v3_fixture(&legacy(), false),
    ] {
        let wrong = Pubkey::new_from_array([99; 32]);
        assert!(load(&account, &wrong, account.owner).is_err());
        assert!(load(&account, account.key, &wrong).is_err());
        let held = account.try_borrow_mut_data().unwrap();
        assert_eq!(
            load(&account, account.key, account.owner),
            Err(RuntimeError::Program(
                solana_program_error::ProgramError::AccountBorrowFailed
            ))
        );
        drop(held);
        let original = account.try_borrow_data().unwrap().to_vec();
        for version in [0, 1, 99] {
            account.try_borrow_mut_data().unwrap()[8] = version;
            assert!(load(&account, account.key, account.owner).is_err());
        }
        account
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&original);
        for len in [0, 8, original.len() - 1, original.len() + 1] {
            let mut bytes = original.clone();
            bytes.resize(len, 0);
            let malformed = info(*account.key, *account.owner, bytes, account.lamports());
            assert!(load(&malformed, malformed.key, malformed.owner).is_err());
        }
    }
}
