use solana_account_info::AccountInfo;
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use solana_sdk_ids::system_program;

use crate::RuntimeError;

pub(crate) fn closed(account: &AccountInfo<'_>) -> bool {
    account.lamports() == 0 && account.data_is_empty() && account.owner == &system_program::ID
}

pub(crate) fn close_owned(
    account: &AccountInfo<'_>,
    recipient: &AccountInfo<'_>,
    owner: &Pubkey,
) -> Result<(), RuntimeError> {
    if account.owner != owner
        || account.key == recipient.key
        || !account.is_writable
        || !recipient.is_writable
    {
        return Err(RuntimeError::AccountRelationship);
    }
    let balance = recipient
        .lamports()
        .checked_add(account.lamports())
        .ok_or(RuntimeError::Program(ProgramError::ArithmeticOverflow))?;
    **account
        .try_borrow_mut_lamports()
        .map_err(RuntimeError::Program)? = 0;
    **recipient
        .try_borrow_mut_lamports()
        .map_err(RuntimeError::Program)? = balance;
    account
        .try_borrow_mut_data()
        .map_err(RuntimeError::Program)?
        .fill(0);
    account.resize(0).map_err(RuntimeError::Program)?;
    account.assign(&system_program::ID);
    Ok(())
}
