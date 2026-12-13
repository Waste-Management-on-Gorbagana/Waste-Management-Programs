#![deny(unsafe_code)]

use solana_account_info::AccountInfo;
use solana_instruction::AccountMeta;
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use solana_sha256_hasher::hashv;

pub const GRANT_SEED: &[u8] = b"wm-tool-grant";
pub const AUTHORITY_SEED: &[u8] = b"business-authority";
pub const GRANT_LEN: usize = 248;
pub const MAX_ACCOUNTS: usize = 64;
pub const MAX_PAYLOAD: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperationGrant {
    pub business: Pubkey,
    pub authority: Pubkey,
    pub tool: Pubkey,
    pub installation: Pubkey,
    pub ownership_epoch: u64,
    pub config_revision: u64,
    pub tool_revision: u64,
    pub nonce: u64,
    pub operation: u16,
    pub invocation_height: u8,
    pub payload_hash: [u8; 32],
    pub accounts_hash: [u8; 32],
}

pub struct CallBinding<'a, 'info> {
    pub master: &'a Pubkey,
    pub tool: &'a Pubkey,
    pub operation: u16,
    pub nonce: u64,
    pub payload: &'a [u8],
    pub accounts: &'a [AccountInfo<'info>],
    pub invocation_height: usize,
}

impl OperationGrant {
    pub fn encode(&self) -> Result<[u8; GRANT_LEN], ProgramError> {
        if [self.business, self.authority, self.tool, self.installation]
            .contains(&Pubkey::default())
            || self.tool_revision == 0
            || self.operation == 0
            || self.invocation_height < 2
        {
            return Err(ProgramError::InvalidAccountData);
        }
        let mut bytes = [0; GRANT_LEN];
        bytes[..8].copy_from_slice(b"WMTGR001");
        bytes[8] = 1;
        bytes[9] = 1; // Transient executing grant, never a reusable standing permission.
        bytes[10] = self.invocation_height;
        for (offset, key) in [
            (16, self.business),
            (48, self.authority),
            (80, self.tool),
            (112, self.installation),
        ] {
            bytes[offset..offset + 32].copy_from_slice(key.as_ref());
        }
        for (offset, value) in [
            (144, self.ownership_epoch),
            (152, self.config_revision),
            (160, self.tool_revision),
            (168, self.nonce),
        ] {
            bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        }
        bytes[176..178].copy_from_slice(&self.operation.to_le_bytes());
        bytes[184..216].copy_from_slice(&self.payload_hash);
        bytes[216..248].copy_from_slice(&self.accounts_hash);
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProgramError> {
        if bytes.len() != GRANT_LEN
            || &bytes[..8] != b"WMTGR001"
            || bytes[8..10] != [1, 1]
            || bytes[11..16].iter().any(|byte| *byte != 0)
            || bytes[178..184].iter().any(|byte| *byte != 0)
        {
            return Err(ProgramError::InvalidAccountData);
        }
        let grant = Self {
            business: Pubkey::new_from_array(bytes[16..48].try_into().unwrap()),
            authority: Pubkey::new_from_array(bytes[48..80].try_into().unwrap()),
            tool: Pubkey::new_from_array(bytes[80..112].try_into().unwrap()),
            installation: Pubkey::new_from_array(bytes[112..144].try_into().unwrap()),
            ownership_epoch: u64::from_le_bytes(bytes[144..152].try_into().unwrap()),
            config_revision: u64::from_le_bytes(bytes[152..160].try_into().unwrap()),
            tool_revision: u64::from_le_bytes(bytes[160..168].try_into().unwrap()),
            nonce: u64::from_le_bytes(bytes[168..176].try_into().unwrap()),
            operation: u16::from_le_bytes(bytes[176..178].try_into().unwrap()),
            invocation_height: bytes[10],
            payload_hash: bytes[184..216].try_into().unwrap(),
            accounts_hash: bytes[216..248].try_into().unwrap(),
        };
        grant.encode()?;
        Ok(grant)
    }

    pub fn address(&self, master: &Pubkey) -> (Pubkey, u8) {
        Pubkey::find_program_address(
            &[
                GRANT_SEED,
                self.business.as_ref(),
                self.tool.as_ref(),
                &self.nonce.to_le_bytes(),
            ],
            master,
        )
    }
}

pub fn payload_commitment(payload: &[u8]) -> Result<[u8; 32], ProgramError> {
    if payload.len() > MAX_PAYLOAD {
        return Err(ProgramError::InvalidInstructionData);
    }
    Ok(hashv(&[b"wm-tool-payload-v1", payload]).to_bytes())
}

#[inline(never)]
fn commit_accounts(
    count: usize,
    accounts: impl Iterator<Item = (Pubkey, bool, bool)>,
) -> Result<[u8; 32], ProgramError> {
    if count > MAX_ACCOUNTS {
        return Err(ProgramError::InvalidInstructionData);
    }
    let mut bytes = [0; MAX_ACCOUNTS * 33];
    for (index, (key, writable, signer)) in accounts.enumerate() {
        bytes[index * 33..index * 33 + 32].copy_from_slice(key.as_ref());
        bytes[index * 33 + 32] = u8::from(writable) | (u8::from(signer) << 1);
    }
    Ok(hashv(&[
        b"wm-tool-accounts-v1",
        &(count as u16).to_le_bytes(),
        &bytes[..count * 33],
    ])
    .to_bytes())
}

pub fn account_commitment(accounts: &[AccountMeta]) -> Result<[u8; 32], ProgramError> {
    commit_accounts(
        accounts.len(),
        accounts
            .iter()
            .map(|a| (a.pubkey, a.is_writable, a.is_signer)),
    )
}

pub fn validate_grant(
    account: &AccountInfo<'_>,
    call: &CallBinding<'_, '_>,
) -> Result<OperationGrant, ProgramError> {
    if !account.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }
    if call.master == &Pubkey::default()
        || call.master == call.tool
        || account.owner != call.master
        || account.executable
        || account.is_writable
        || call.accounts.iter().any(|item| item.key == account.key)
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let grant = OperationGrant::decode(&account.try_borrow_data()?)?;
    if grant.tool != *call.tool
        || grant.operation != call.operation
        || grant.nonce != call.nonce
        || usize::from(grant.invocation_height) != call.invocation_height
        || grant.payload_hash != payload_commitment(call.payload)?
        || grant.accounts_hash
            != commit_accounts(
                call.accounts.len(),
                call.accounts
                    .iter()
                    .map(|a| (*a.key, a.is_writable, a.is_signer)),
            )?
    {
        return Err(ProgramError::InvalidAccountData);
    }
    if grant.address(call.master).0 != *account.key
        || Pubkey::find_program_address(&[AUTHORITY_SEED, grant.business.as_ref()], call.master).0
            != grant.authority
    {
        return Err(ProgramError::InvalidSeeds);
    }
    Ok(grant)
}

pub fn invocation_height() -> Result<usize, ProgramError> {
    #[cfg(target_os = "solana")]
    {
        Ok(solana_instruction::syscalls::get_stack_height())
    }
    #[cfg(not(target_os = "solana"))]
    {
        Err(ProgramError::UnsupportedSysvar)
    }
}

#[cfg(test)]
mod tests;
