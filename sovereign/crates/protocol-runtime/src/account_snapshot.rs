use crate::RuntimeError;
use solana_account_info::AccountInfo;
#[cfg(any(
    feature = "business-settlement-fixture",
    feature = "approval-sbf-fixture",
    feature = "admin-eligibility"
))]
use solana_pubkey::Pubkey;

pub(crate) struct DataReadLock<'a> {
    data: core::cell::Ref<'a, &'a mut [u8]>,
    hash: [u8; 32],
}

impl<'a> DataReadLock<'a> {
    pub(crate) fn new(account: &'a AccountInfo<'_>) -> Result<Self, RuntimeError> {
        let data = account.try_borrow_data().map_err(RuntimeError::Program)?;
        let hash = solana_sha256_hasher::hash(&data).to_bytes();
        Ok(Self { data, hash })
    }

    pub(crate) fn matches(
        &self,
        account: &AccountInfo<'_>,
        length: usize,
        hash: &[u8; 32],
    ) -> Result<bool, RuntimeError> {
        let data = account.try_borrow_data().map_err(RuntimeError::Program)?;
        // The live shared borrow prevents writes/resizes; replacement storage cannot reuse its digest.
        Ok(length == data.len()
            && length == self.data.len()
            && core::ptr::eq(data.as_ptr(), self.data.as_ptr())
            && hash == &self.hash)
    }

    pub(crate) fn digest(&self) -> (usize, [u8; 32]) {
        (self.data.len(), self.hash)
    }
}

#[derive(Clone, Copy)]
#[cfg(any(
    feature = "business-settlement-fixture",
    feature = "approval-sbf-fixture",
    feature = "admin-eligibility"
))]
pub(crate) struct Snapshot {
    pub(crate) owner: Pubkey,
    pub(crate) lamports: u64,
    executable: bool,
    length: usize,
    hash: Option<[u8; 32]>,
}

#[cfg(any(
    feature = "business-settlement-fixture",
    feature = "approval-sbf-fixture",
    feature = "admin-eligibility"
))]
impl Snapshot {
    pub(crate) fn read(account: &AccountInfo<'_>) -> Result<Self, RuntimeError> {
        let lamports = **account
            .try_borrow_lamports()
            .map_err(RuntimeError::Program)?;
        let data = account.try_borrow_data().map_err(RuntimeError::Program)?;
        Ok(Self {
            owner: *account.owner,
            lamports,
            executable: account.executable,
            length: data.len(),
            hash: if account.executable {
                None
            } else {
                // Hash borrowed data rather than copying arbitrary account data into the heap.
                Some(solana_sha256_hasher::hash(&data).to_bytes())
            },
        })
    }

    pub(crate) fn with_data(mut self, data: &[u8]) -> Self {
        self.length = data.len();
        self.hash = Some(solana_sha256_hasher::hash(data).to_bytes());
        self
    }

    #[cfg(any(
        feature = "eligibility-management-sbf-fixture",
        feature = "production-lifecycle"
    ))]
    pub(crate) fn with_digest(mut self, length: usize, hash: [u8; 32]) -> Self {
        self.length = length;
        self.hash = Some(hash);
        self
    }

    pub(crate) fn matches(&self, account: &AccountInfo<'_>) -> Result<bool, RuntimeError> {
        let actual = Self::read(account)?;
        Ok(self.owner == actual.owner
            && self.lamports == actual.lamports
            && self.executable == actual.executable
            && self.length == actual.length
            && self.hash == actual.hash)
    }

    #[cfg(feature = "creation-eligibility")]
    pub(crate) fn matches_locked(
        &self,
        account: &AccountInfo<'_>,
        locked: &DataReadLock<'_>,
    ) -> Result<bool, RuntimeError> {
        let lamports = account.try_lamports().map_err(RuntimeError::Program)?;
        Ok(self.owner == *account.owner
            && self.lamports == lamports
            && self.executable == account.executable
            && match self.hash.as_ref() {
                Some(hash) => locked.matches(account, self.length, hash)?,
                None => false,
            })
    }
}

#[cfg(all(
    test,
    any(
        feature = "business-settlement-fixture",
        feature = "approval-sbf-fixture",
        feature = "admin-eligibility"
    )
))]
mod tests {
    use super::*;

    #[cfg(feature = "creation-eligibility")]
    #[test]
    fn locked_digest_preserves_full_snapshot_checks_and_blocks_data_writes() {
        for size in [0, 45, 48853, 65885] {
            let key = Pubkey::new_from_array([1; 32]);
            let owner = Pubkey::new_from_array([2; 32]);
            let mut balance = 1;
            let mut data = alloc::vec![7; size];
            let account = AccountInfo::new(
                &key,
                false,
                false,
                &mut balance,
                &mut data,
                &owner,
                false,
                0,
            );
            let snapshot = Snapshot::read(&account).unwrap();
            let locked = DataReadLock::new(&account).unwrap();
            assert!(snapshot.matches_locked(&account, &locked).unwrap());
            assert!(account.try_borrow_mut_data().is_err());
            **account.try_borrow_mut_lamports().unwrap() += 1;
            assert!(!snapshot.matches_locked(&account, &locked).unwrap());
            **account.try_borrow_mut_lamports().unwrap() -= 1;
            let mut replacement_balance = 1;
            let mut replacement_data = alloc::vec![7; size.max(1)];
            let replacement = AccountInfo::new(
                &key,
                false,
                false,
                &mut replacement_balance,
                &mut replacement_data,
                &owner,
                false,
                0,
            );
            assert!(!snapshot.matches_locked(&replacement, &locked).unwrap());
            let mut wrong_owner = account.clone();
            wrong_owner.owner = &key;
            assert!(!snapshot.matches_locked(&wrong_owner, &locked).unwrap());
            let mut executable = account.clone();
            executable.executable = true;
            assert!(!snapshot.matches_locked(&executable, &locked).unwrap());
            drop(locked);
            if size != 0 {
                account.try_borrow_mut_data().unwrap()[size - 1] ^= 1;
                let changed = DataReadLock::new(&account).unwrap();
                assert!(!snapshot.matches_locked(&account, &changed).unwrap());
            }
        }
    }

    #[test]
    fn snapshot_borrow_conflicts_return_errors_instead_of_panicking() {
        let key = Pubkey::new_from_array([1; 32]);
        let owner = Pubkey::new_from_array([2; 32]);
        let mut balance = 1;
        let mut data = [0; 8];
        let account = AccountInfo::new(
            &key,
            false,
            false,
            &mut balance,
            &mut data,
            &owner,
            false,
            0,
        );
        let snapshot = Snapshot::read(&account).unwrap();
        {
            let _borrow = account.try_borrow_mut_lamports().unwrap();
            assert!(matches!(
                Snapshot::read(&account),
                Err(RuntimeError::Program(
                    solana_program_error::ProgramError::AccountBorrowFailed
                ))
            ));
        }
        {
            let _borrow = account.try_borrow_mut_data().unwrap();
            assert!(matches!(
                snapshot.matches(&account),
                Err(RuntimeError::Program(
                    solana_program_error::ProgramError::AccountBorrowFailed
                ))
            ));
        }
        assert!(snapshot.matches(&account).unwrap());
    }
}
