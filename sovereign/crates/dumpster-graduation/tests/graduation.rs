mod support;

use dumpster_graduation::{verify, Graduation};
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use support::{observed, with_accounts, StoredAccount};

fn check(stored: &mut [StoredAccount]) -> Result<Graduation, ProgramError> {
    let before = stored.to_vec();
    let result = with_accounts(stored, |a| verify(&a[0], &a[1], &a[2]));
    assert_eq!(stored, before);
    result
}

#[test]
fn observed_canonical_migration_verifies_without_modifying_any_account() {
    let mut stored = observed();
    let proof = check(&mut stored).unwrap();
    assert_eq!(proof.mint(), stored[0].key);
    assert_eq!(proof.curve(), stored[1].key);
    assert_eq!(proof.pool(), stored[2].key);
    assert_ne!(proof.evidence_hash(), [0; 32]);
}

#[test]
fn every_required_curve_and_pool_byte_is_enforced() {
    for (role, indices) in [
        (1, (0..40).chain(48..49).collect::<Vec<_>>()),
        (2, (0..203).collect::<Vec<_>>()),
    ] {
        for index in indices {
            let mut stored = observed();
            stored[role].data[index] ^= 0xff;
            assert!(check(&mut stored).is_err(), "role {role}, byte {index}");
        }
    }
}

#[test]
fn mutable_creator_and_supply_fields_change_evidence_not_graduation() {
    let original = check(&mut observed()).unwrap();
    for (role, indices) in [
        (1, (40..48).chain(49..81).collect::<Vec<_>>()),
        (2, (203..243).collect::<Vec<_>>()),
    ] {
        for index in indices {
            let mut stored = observed();
            stored[role].data[index] ^= 0xff;
            let proof = check(&mut stored).unwrap();
            assert_eq!(proof.pool(), original.pool());
            assert_ne!(proof.evidence_hash(), original.evidence_hash());
        }
    }
}

#[test]
fn incomplete_or_withdrawn_or_noncanonical_pool_is_not_graduation() {
    for complete in [0, 2, 255] {
        let mut stored = observed();
        stored[1].data[48] = complete;
        assert!(check(&mut stored).is_err());
    }
    let mut withdrawn = observed();
    withdrawn[2].data.clear();
    withdrawn[2].owner = Pubkey::default();
    assert!(check(&mut withdrawn).is_err());
    for role in 0..3 {
        let mut stored = observed();
        stored[role].key = Pubkey::new_from_array([12; 32]);
        assert!(check(&mut stored).is_err());
        let mut stored = observed();
        stored[role].owner = Pubkey::default();
        assert_eq!(check(&mut stored), Err(ProgramError::IncorrectProgramId));
    }
}

#[test]
fn proof_accounts_require_exact_lengths_and_a_typed_initialized_mint() {
    for role in [1, 2] {
        let length = observed()[role].data.len();
        for end in 0..length {
            let mut stored = observed();
            stored[role].data.truncate(end);
            assert!(check(&mut stored).is_err());
        }
        let mut stored = observed();
        stored[role].data.push(0);
        assert!(check(&mut stored).is_err());
    }
    for end in 0..82 {
        let mut stored = observed();
        stored[0].data.truncate(end);
        assert!(check(&mut stored).is_err());
    }
    for (index, value) in [(45, 0), (45, 2), (165, 2)] {
        let mut stored = observed();
        stored[0].data[index] = value;
        assert!(check(&mut stored).is_err());
    }
}

#[test]
fn privileges_aliases_and_borrow_failures_are_explicit() {
    for role in 0..3 {
        with_accounts(&mut observed(), |a| {
            a[role].is_signer = true;
            assert_eq!(
                verify(&a[0], &a[1], &a[2]),
                Err(ProgramError::InvalidAccountData)
            );
        });
        with_accounts(&mut observed(), |a| {
            a[role].executable = true;
            assert_eq!(
                verify(&a[0], &a[1], &a[2]),
                Err(ProgramError::InvalidAccountData)
            );
        });
        with_accounts(&mut observed(), |a| {
            let _borrow = a[role].try_borrow_mut_data().unwrap();
            assert_eq!(
                verify(&a[0], &a[1], &a[2]),
                Err(ProgramError::AccountBorrowFailed)
            );
        });
    }
    for (left, right) in [(0, 1), (0, 2), (1, 2)] {
        with_accounts(&mut observed(), |a| {
            a[left] = a[right].clone();
            assert_eq!(
                verify(&a[0], &a[1], &a[2]),
                Err(ProgramError::InvalidAccountData)
            );
        });
    }
}

#[test]
fn swap_writable_privileges_do_not_change_proof_or_accounts() {
    let mut stored = observed();
    let before = stored.clone();
    let expected = check(&mut stored).unwrap();
    for privileges in 0..8 {
        with_accounts(&mut stored, |a| {
            for (role, account) in a.iter_mut().enumerate() {
                account.is_writable = privileges & (1 << role) != 0;
            }
            assert_eq!(verify(&a[0], &a[1], &a[2]).unwrap(), expected);
        });
        assert_eq!(stored, before);
    }
}
