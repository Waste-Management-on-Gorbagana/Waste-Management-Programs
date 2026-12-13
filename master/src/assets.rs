use crate::{
    business::allocate,
    state::{Config, CONFIG_SEED},
};
use solana_account_info::AccountInfo;
use solana_instruction::Instruction;
use solana_program_error::{ProgramError, ProgramResult};
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use solana_sdk_ids::system_program;
use solana_sysvar::rent::Rent;
use spl_token_2022::extension::{
    metadata_pointer::MetadataPointer, BaseStateWithExtensions, ExtensionType, StateWithExtensions,
};
use spl_token_metadata_interface::state::TokenMetadata;

pub const APPROVE_TAG: u8 = 12;
pub const RETIRE_TAG: u8 = 13;
pub const NATIVE_POLICY_TAG: u8 = 22;
pub const NATIVE_POLICY_SEED: &[u8] = b"wm-native";
pub const NATIVE_POLICY_LEN: usize = 32;
pub const ASSET_POLICY_SEED: &[u8] = b"wm-asset";
pub const ASSET_POLICY_LEN: usize = 128;
pub const MAX_MINT_BYTES: usize = 4096;
const METADATA_MASK: u64 = (1 << 18) | (1 << 19);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativePolicy {
    pub enabled: bool,
    pub revision: u64,
}

impl NativePolicy {
    pub fn encode(&self) -> Result<[u8; NATIVE_POLICY_LEN], ProgramError> {
        if self.revision == 0 {
            return Err(ProgramError::InvalidAccountData);
        }
        let mut bytes = [0; NATIVE_POLICY_LEN];
        bytes[..8].copy_from_slice(b"WMNAT001");
        bytes[8] = 1;
        bytes[9] = u8::from(self.enabled);
        bytes[10..18].copy_from_slice(&self.revision.to_le_bytes());
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProgramError> {
        if bytes.len() != NATIVE_POLICY_LEN
            || &bytes[..8] != b"WMNAT001"
            || bytes[8] != 1
            || bytes[9] > 1
            || bytes[18..].iter().any(|byte| *byte != 0)
        {
            return Err(ProgramError::InvalidAccountData);
        }
        let policy = Self {
            enabled: bytes[9] == 1,
            revision: u64::from_le_bytes(bytes[10..18].try_into().unwrap()),
        };
        policy.encode()?;
        Ok(policy)
    }
}

pub fn native_policy(
    program: &Pubkey,
    account: &AccountInfo<'_>,
) -> Result<Option<NativePolicy>, ProgramError> {
    if account.key != &Pubkey::find_program_address(&[NATIVE_POLICY_SEED], program).0
        || account.executable
        || account.is_signer
    {
        return Err(ProgramError::InvalidAccountData);
    }
    if crate::business::empty_system_account(account) {
        return Ok(None);
    }
    if account.owner != program {
        return Err(ProgramError::InvalidAccountData);
    }
    Ok(Some(NativePolicy::decode(&account.try_borrow_data()?)?))
}

#[inline(never)]
pub(crate) fn set_native_policy<'info>(
    program: &Pubkey,
    accounts: &[AccountInfo<'info>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, ProgramError>,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> ProgramResult,
) -> ProgramResult {
    if data.len() != 18 || data[0] != NATIVE_POLICY_TAG || data[17] > 1 {
        return Err(ProgramError::InvalidInstructionData);
    }
    let [actor, _, target, system] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    authenticate_registry(
        program,
        accounts,
        u64::from_le_bytes(data[1..9].try_into().unwrap()),
    )?;
    if !actor.is_writable
        || !crate::business::empty_system_account(actor)
        || system.key != &system_program::ID
        || !system.executable
        || system.is_writable
        || system.is_signer
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let current = native_policy(program, target)?;
    let expected = u64::from_le_bytes(data[9..17].try_into().unwrap());
    if current.as_ref().map_or(0, |policy| policy.revision) != expected {
        return Err(ProgramError::Custom(106));
    }
    let enabled = data[17] == 1;
    if current
        .as_ref()
        .is_some_and(|policy| policy.enabled == enabled)
    {
        return Err(ProgramError::Custom(107));
    }
    let next = NativePolicy {
        enabled,
        revision: expected
            .checked_add(1)
            .ok_or(ProgramError::ArithmeticOverflow)?,
    };
    if current.is_none() {
        let bump = Pubkey::find_program_address(&[NATIVE_POLICY_SEED], program).1;
        allocate(
            actor,
            target,
            system,
            (program, NATIVE_POLICY_LEN),
            &[NATIVE_POLICY_SEED, &[bump]],
            &read_rent()?,
            &mut invoke,
        )?;
    }
    target
        .try_borrow_mut_data()?
        .copy_from_slice(&next.encode()?);
    Ok(())
}

pub(crate) fn authenticate_registry(
    program_id: &Pubkey,
    accounts: &[AccountInfo<'_>],
    expected: u64,
) -> ProgramResult {
    let actor = &accounts[0];
    let config_account = &accounts[1];
    let target = &accounts[2];
    if !actor.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }
    if config_account.key != &Pubkey::find_program_address(&[CONFIG_SEED], program_id).0
        || config_account.owner != program_id
        || config_account.executable
        || config_account.is_signer
        || actor.executable
        || !target.is_writable
        || target.is_signer
        || target.executable
    {
        return Err(ProgramError::InvalidAccountData);
    }
    for (position, account) in accounts.iter().enumerate() {
        if accounts[..position]
            .iter()
            .any(|prior| prior.key == account.key)
        {
            return Err(ProgramError::InvalidArgument);
        }
    }
    let config = Config::decode(&config_account.try_borrow_data()?)?;
    if config.authority != *actor.key {
        return Err(ProgramError::MissingRequiredSignature);
    }
    if config.revision != expected {
        return Err(ProgramError::Custom(101));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MintProfile {
    pub token_program: Pubkey,
    pub decimals: u8,
    pub extensions: u64,
    pub fingerprint: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetPolicy {
    pub mint: Pubkey,
    pub profile: MintProfile,
    pub revision: u64,
    pub exit_only: bool,
}

impl AssetPolicy {
    pub fn encode(&self) -> Result<[u8; ASSET_POLICY_LEN], ProgramError> {
        if self.mint == Pubkey::default()
            || self.revision == 0
            || self.profile.fingerprint == [0; 32]
            || ![spl_token::ID, spl_token_2022::ID].contains(&self.profile.token_program)
            || ![0, METADATA_MASK].contains(&self.profile.extensions)
            || (self.profile.token_program == spl_token::ID && self.profile.extensions != 0)
        {
            return Err(ProgramError::InvalidAccountData);
        }
        let mut bytes = [0; ASSET_POLICY_LEN];
        bytes[..8].copy_from_slice(b"WMASST01");
        bytes[8] = 1;
        bytes[9] = if self.exit_only { 2 } else { 1 };
        bytes[10..42].copy_from_slice(self.mint.as_ref());
        bytes[42..74].copy_from_slice(self.profile.token_program.as_ref());
        bytes[74] = self.profile.decimals;
        bytes[75..83].copy_from_slice(&self.profile.extensions.to_le_bytes());
        bytes[83..115].copy_from_slice(&self.profile.fingerprint);
        bytes[115..123].copy_from_slice(&self.revision.to_le_bytes());
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProgramError> {
        if bytes.len() != ASSET_POLICY_LEN
            || &bytes[..8] != b"WMASST01"
            || bytes[8] != 1
            || !matches!(bytes[9], 1 | 2)
            || bytes[123..].iter().any(|byte| *byte != 0)
        {
            return Err(ProgramError::InvalidAccountData);
        }
        let policy = Self {
            mint: Pubkey::new_from_array(bytes[10..42].try_into().unwrap()),
            profile: MintProfile {
                token_program: Pubkey::new_from_array(bytes[42..74].try_into().unwrap()),
                decimals: bytes[74],
                extensions: u64::from_le_bytes(bytes[75..83].try_into().unwrap()),
                fingerprint: bytes[83..115].try_into().unwrap(),
            },
            revision: u64::from_le_bytes(bytes[115..123].try_into().unwrap()),
            exit_only: bytes[9] == 2,
        };
        policy.encode()?;
        Ok(policy)
    }
}

pub fn mint_profile(mint: &AccountInfo<'_>) -> Result<MintProfile, ProgramError> {
    if mint.executable || mint.is_signer || mint.is_writable || mint.key == &Pubkey::default() {
        return Err(ProgramError::InvalidAccountData);
    }
    let bytes = mint.try_borrow_data()?;
    if bytes.len() > MAX_MINT_BYTES {
        return Err(ProgramError::InvalidAccountData);
    }
    let (decimals, extensions) = if mint.owner == &spl_token::ID {
        let base = spl_token::state::Mint::unpack(&bytes)?;
        (base.decimals, 0)
    } else if mint.owner == &spl_token_2022::ID {
        let parsed = StateWithExtensions::<spl_token_2022::state::Mint>::unpack(&bytes)?;
        let types = parsed.get_extension_types()?;
        let mask = if types.is_empty() {
            0
        } else if types.len() == 2
            && types.contains(&ExtensionType::MetadataPointer)
            && types.contains(&ExtensionType::TokenMetadata)
        {
            let pointer = parsed.get_extension::<MetadataPointer>()?;
            let metadata = sovereign_protocol_abi::primitives::parse_token_metadata_prefix(
                parsed.get_extension_bytes::<TokenMetadata>()?,
            )
            .map_err(|error| ProgramError::BorshIoError(error.to_string()))?;
            if Option::<Pubkey>::from(pointer.metadata_address) != Some(*mint.key)
                || metadata.mint != &mint.key.to_bytes()
            {
                return Err(ProgramError::InvalidAccountData);
            }
            METADATA_MASK
        } else {
            return Err(ProgramError::InvalidAccountData);
        };
        (parsed.base.decimals, mask)
    } else {
        return Err(ProgramError::IncorrectProgramId);
    };
    // Supply and mutable display metadata do not change spending permissions.
    let fingerprint = solana_sha256_hasher::hashv(&[
        b"wm-asset-profile-v1",
        mint.key.as_ref(),
        mint.owner.as_ref(),
        &bytes[..36],
        &bytes[44..82],
        &extensions.to_le_bytes(),
    ])
    .to_bytes();
    Ok(MintProfile {
        token_program: *mint.owner,
        decimals,
        extensions,
        fingerprint,
    })
}

pub fn bound_policy(
    program_id: &Pubkey,
    account: &AccountInfo<'_>,
) -> Result<AssetPolicy, ProgramError> {
    if account.owner != program_id || account.executable || account.is_signer {
        return Err(ProgramError::InvalidAccountData);
    }
    let policy = AssetPolicy::decode(&account.try_borrow_data()?)?;
    if account.key
        != &Pubkey::find_program_address(&[ASSET_POLICY_SEED, policy.mint.as_ref()], program_id).0
    {
        return Err(ProgramError::InvalidAccountData);
    }
    Ok(policy)
}

// This verifies registration only; it is not a treasury or tool authorization.
pub fn verify_approved_mint(
    program_id: &Pubkey,
    policy_account: &AccountInfo<'_>,
    mint: &AccountInfo<'_>,
) -> ProgramResult {
    let policy = bound_policy(program_id, policy_account)?;
    if policy.exit_only {
        return Err(ProgramError::Custom(107));
    }
    if mint.key != &policy.mint || mint_profile(mint)? != policy.profile {
        return Err(ProgramError::Custom(108));
    }
    Ok(())
}

#[inline(never)]
pub(crate) fn process<'info>(
    program_id: &Pubkey,
    accounts: &[AccountInfo<'info>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, ProgramError>,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> ProgramResult,
) -> ProgramResult {
    let approving = match (data.first(), data.len()) {
        (Some(&APPROVE_TAG), 49) => true,
        (Some(&RETIRE_TAG), 17) => false,
        _ => return Err(ProgramError::InvalidInstructionData),
    };
    if accounts.len() != if approving { 6 } else { 3 } {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    let actor = &accounts[0];
    let target = &accounts[2];
    authenticate_registry(
        program_id,
        accounts,
        u64::from_le_bytes(data[1..9].try_into().unwrap()),
    )?;
    let expected = u64::from_le_bytes(data[9..17].try_into().unwrap());
    let mut next;
    if approving {
        let mint = &accounts[3];
        let token = &accounts[4];
        let system = &accounts[5];
        if token.key != mint.owner
            || !token.executable
            || token.is_writable
            || token.is_signer
            || system.key != &system_program::ID
            || !system.executable
            || system.is_writable
            || system.is_signer
            || !actor.is_writable
            || actor.owner != &system_program::ID
            || !actor.data_is_empty()
        {
            return Err(ProgramError::InvalidAccountData);
        }
        let profile = mint_profile(mint)?;
        if profile.fingerprint != data[17..49] {
            return Err(ProgramError::Custom(108));
        }
        let (address, bump) =
            Pubkey::find_program_address(&[ASSET_POLICY_SEED, mint.key.as_ref()], program_id);
        if target.key != &address {
            return Err(ProgramError::InvalidAccountData);
        }
        let fresh = target.owner == &system_program::ID && target.data_is_empty();
        if fresh {
            if expected != 0 {
                return Err(ProgramError::Custom(106));
            }
        } else {
            let current = bound_policy(program_id, target)?;
            if current.revision != expected {
                return Err(ProgramError::Custom(106));
            }
            if !current.exit_only && current.profile == profile {
                return Err(ProgramError::Custom(107));
            }
        }
        next = AssetPolicy {
            mint: *mint.key,
            profile,
            revision: expected
                .checked_add(1)
                .ok_or(ProgramError::ArithmeticOverflow)?,
            exit_only: false,
        };
        next.encode()?;
        if fresh {
            allocate(
                actor,
                target,
                system,
                (program_id, ASSET_POLICY_LEN),
                &[ASSET_POLICY_SEED, mint.key.as_ref(), &[bump]],
                &read_rent()?,
                &mut invoke,
            )?;
        }
    } else {
        next = bound_policy(program_id, target)?;
        if next.revision != expected {
            return Err(ProgramError::Custom(106));
        }
        if next.exit_only {
            return Err(ProgramError::Custom(107));
        }
        next.revision = expected
            .checked_add(1)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        next.exit_only = true;
    }
    target
        .try_borrow_mut_data()?
        .copy_from_slice(&next.encode()?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{account, sample};
    use spl_token_2022::extension::BaseStateWithExtensionsMut;

    fn mint(program: Pubkey) -> AccountInfo<'static> {
        let mut bytes = vec![0; 82];
        bytes[44] = 6;
        bytes[45] = 1;
        account(
            Pubkey::new_unique(),
            program,
            10_000_000,
            bytes,
            false,
            false,
            false,
        )
    }

    fn record(mint: &AccountInfo<'_>) -> AssetPolicy {
        AssetPolicy {
            mint: *mint.key,
            profile: mint_profile(mint).unwrap(),
            revision: 1,
            exit_only: false,
        }
    }

    #[test]
    fn native_policy_codec_has_strict_flags_lengths_and_revisions() {
        for revision in [1, u64::MAX] {
            for enabled in [false, true] {
                let policy = NativePolicy { enabled, revision };
                let bytes = policy.encode().unwrap();
                assert_eq!(NativePolicy::decode(&bytes).unwrap(), policy);
                for length in 0..NATIVE_POLICY_LEN {
                    assert!(NativePolicy::decode(&bytes[..length]).is_err());
                }
                for flag in 0..=u8::MAX {
                    let mut changed = bytes;
                    changed[9] = flag;
                    assert_eq!(NativePolicy::decode(&changed).is_ok(), flag <= 1);
                }
                for offset in [0, 8, 18, 31] {
                    let mut changed = bytes;
                    changed[offset] ^= 255;
                    assert!(NativePolicy::decode(&changed).is_err());
                }
            }
        }
        assert!(NativePolicy {
            enabled: false,
            revision: 0
        }
        .encode()
        .is_err());
    }

    #[test]
    fn native_policy_updates_authenticate_and_reject_noops_stale_quotes_and_overflow() {
        for change in 0..7 {
            let (program, mut base) = accounts(1);
            let mut policy = NativePolicy {
                enabled: false,
                revision: 1,
            };
            if change == 6 {
                policy.revision = u64::MAX;
            }
            base[2] = account(
                Pubkey::find_program_address(&[NATIVE_POLICY_SEED], &program).0,
                program,
                10_000_000,
                policy.encode().unwrap().to_vec(),
                false,
                true,
                false,
            );
            let mut list = vec![
                base[0].clone(),
                base[1].clone(),
                base[2].clone(),
                base[5].clone(),
            ];
            let mut data = payload(NATIVE_POLICY_TAG, policy.revision);
            data.push(1);
            match change {
                1 => list[0].is_signer = false,
                2 => list[0].key = Box::leak(Box::new(Pubkey::new_unique())),
                3 => data[1] = 1,
                4 => data[9] = 0,
                5 => data[17] = 0,
                _ => {}
            }
            let result = set_native_policy(&program, &list, &data, || panic!(), |_, _, _| panic!());
            if change == 0 {
                result.unwrap();
                assert_eq!(
                    native_policy(&program, &list[2]).unwrap(),
                    Some(NativePolicy {
                        enabled: true,
                        revision: 2
                    })
                );
            } else {
                assert!(result.is_err());
                assert_eq!(native_policy(&program, &list[2]).unwrap(), Some(policy));
            }
        }
    }

    #[test]
    fn native_policy_creation_rejects_failed_or_noop_cpi_and_malformed_payloads() {
        for fail in [false, true] {
            let (program, base) = accounts(1);
            let target = account(
                Pubkey::find_program_address(&[NATIVE_POLICY_SEED], &program).0,
                system_program::ID,
                0,
                vec![],
                false,
                true,
                false,
            );
            assert_eq!(native_policy(&program, &target).unwrap(), None);
            let list = vec![base[0].clone(), base[1].clone(), target, base[5].clone()];
            let mut data = payload(NATIVE_POLICY_TAG, 0);
            data.push(1);
            assert!(set_native_policy(
                &program,
                &list,
                &data,
                || Ok(Rent::default()),
                |_, _, _| if fail {
                    Err(ProgramError::Custom(999))
                } else {
                    Ok(())
                }
            )
            .is_err());
            assert_eq!(native_policy(&program, &list[2]).unwrap(), None);
        }
        for length in 0..40 {
            if length == 18 {
                continue;
            }
            assert_eq!(
                set_native_policy(
                    &Pubkey::new_unique(),
                    &[],
                    &vec![NATIVE_POLICY_TAG; length],
                    || panic!(),
                    |_, _, _| panic!()
                ),
                Err(ProgramError::InvalidInstructionData)
            );
        }
    }

    #[test]
    fn policy_codec_boundaries_and_flags() {
        for program in [spl_token::ID, spl_token_2022::ID] {
            let mut policy = record(&mint(program));
            for revision in [1, 2, u64::MAX] {
                for exit_only in [false, true] {
                    policy.revision = revision;
                    policy.exit_only = exit_only;
                    let bytes = policy.encode().unwrap();
                    assert_eq!(AssetPolicy::decode(&bytes).unwrap(), policy);
                    for length in 0..ASSET_POLICY_LEN {
                        assert!(AssetPolicy::decode(&bytes[..length]).is_err());
                    }
                    for flag in 0..=u8::MAX {
                        let mut changed = bytes;
                        changed[9] = flag;
                        assert_eq!(AssetPolicy::decode(&changed).is_ok(), matches!(flag, 1 | 2));
                    }
                    for offset in [0, 8, 123, 124, 125, 126, 127] {
                        let mut changed = bytes;
                        changed[offset] ^= 255;
                        assert!(AssetPolicy::decode(&changed).is_err());
                    }
                }
            }
        }
    }

    #[test]
    fn profile_ignores_supply_but_binds_authorities_and_decimals() {
        for program in [spl_token::ID, spl_token_2022::ID] {
            let mint = mint(program);
            let profile = mint_profile(&mint).unwrap();
            for supply in [0u64, 1, u64::MAX] {
                mint.try_borrow_mut_data().unwrap()[36..44].copy_from_slice(&supply.to_le_bytes());
                assert_eq!(mint_profile(&mint).unwrap(), profile);
            }
            for decimal in 0..=u8::MAX {
                mint.try_borrow_mut_data().unwrap()[44] = decimal;
                assert_eq!(mint_profile(&mint).unwrap() == profile, decimal == 6);
            }
            mint.try_borrow_mut_data().unwrap()[44] = 6;
            mint.try_borrow_mut_data().unwrap()[46] = 1;
            mint.try_borrow_mut_data().unwrap()[50..82].fill(42);
            assert_ne!(mint_profile(&mint).unwrap(), profile);
        }
    }

    fn metadata_mint(extra: Option<u16>) -> AccountInfo<'static> {
        let base = mint(spl_token_2022::ID);
        let mut bytes = base.try_borrow_data().unwrap().to_vec();
        bytes.resize(166, 0);
        bytes[165] = 1;
        bytes.extend_from_slice(&18u16.to_le_bytes());
        bytes.extend_from_slice(&64u16.to_le_bytes());
        bytes.extend_from_slice(&[0; 32]);
        bytes.extend_from_slice(base.key.as_ref());
        let mut metadata = vec![0; 32];
        metadata.extend_from_slice(base.key.as_ref());
        for text in ["Fixture", "FIX", "urn:fixture"] {
            metadata.extend_from_slice(&(text.len() as u32).to_le_bytes());
            metadata.extend_from_slice(text.as_bytes());
        }
        metadata.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&19u16.to_le_bytes());
        bytes.extend_from_slice(&(metadata.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&metadata);
        if let Some(kind) = extra {
            bytes.extend_from_slice(&kind.to_le_bytes());
            bytes.extend_from_slice(&0u16.to_le_bytes());
        }
        account(
            *base.key,
            spl_token_2022::ID,
            10_000_000,
            bytes,
            false,
            false,
            false,
        )
    }

    #[test]
    fn metadata_profile_rejects_behavioral_unknown_and_duplicate_extensions() {
        let mint = metadata_mint(None);
        let profile = mint_profile(&mint).unwrap();
        assert_eq!(profile.extensions, METADATA_MASK);
        mint.try_borrow_mut_data().unwrap()[306] = b'X';
        assert_eq!(mint_profile(&mint).unwrap(), profile);
        for kind in [1, 10, 14, 18, 19, 26, u16::MAX] {
            assert!(mint_profile(&metadata_mint(Some(kind))).is_err(), "{kind}");
        }
        let bytes = mint.try_borrow_data().unwrap().to_vec();
        for length in 0..bytes.len() {
            let truncated = account(
                *mint.key,
                spl_token_2022::ID,
                1,
                bytes[..length].to_vec(),
                false,
                false,
                false,
            );
            // An exactly base-sized Token-2022 mint is independently valid.
            if length == 82 || (166..170).contains(&length) {
                continue;
            }
            assert!(mint_profile(&truncated).is_err(), "length {length}");
        }
        mint.try_borrow_mut_data().unwrap()[202..234].fill(42);
        assert!(mint_profile(&mint).is_err());
    }

    #[test]
    fn metadata_profile_matches_sdk_without_allocating_metadata() {
        let base = metadata_mint(None);
        let profile = mint_profile(&base).unwrap();
        let prefix = base.try_borrow_data().unwrap()[..238].to_vec();
        let pack = |metadata: &TokenMetadata| {
            let mut bytes = vec![0; MAX_MINT_BYTES];
            bytes[..166].copy_from_slice(&prefix[..166]);
            let mut state = spl_token_2022::extension::StateWithExtensionsMut::<
                spl_token_2022::state::Mint,
            >::unpack(&mut bytes)
            .unwrap();
            state.init_variable_len_extension(metadata, false).unwrap();
            state
                .get_extension_bytes::<TokenMetadata>()
                .unwrap()
                .to_vec()
        };
        let check = |metadata: &[u8]| {
            let mut bytes = prefix.clone();
            bytes[236..238].copy_from_slice(&(metadata.len() as u16).to_le_bytes());
            bytes.extend_from_slice(metadata);
            assert!(bytes.len() <= MAX_MINT_BYTES);
            let expected = StateWithExtensions::<spl_token_2022::state::Mint>::unpack(&bytes)
                .and_then(|state| state.get_variable_len_extension::<TokenMetadata>())
                .and_then(|value| {
                    if value.mint == *base.key {
                        Ok(())
                    } else {
                        Err(ProgramError::InvalidAccountData)
                    }
                });
            let candidate = account(
                *base.key,
                spl_token_2022::ID,
                10_000_000,
                bytes,
                false,
                false,
                false,
            );
            assert_eq!(
                mint_profile(&candidate).map(|actual| assert_eq!(actual, profile)),
                expected,
                "metadata length {}",
                metadata.len()
            );
        };
        let mut metadata = TokenMetadata {
            mint: *base.key,
            name: "\u{e9}\u{1f600}".into(),
            symbol: "FIX".into(),
            uri: "urn:fixture".into(),
            ..TokenMetadata::default()
        };
        let small = pack(&metadata);
        for index in 0..small.len() {
            for bit in 0..8 {
                let mut changed = small.clone();
                changed[index] ^= 1 << bit;
                check(&changed);
            }
        }
        // The SDK accepts mutable authorities and trailing bytes; preserve both policies.
        metadata.update_authority = Some(Pubkey::new_unique()).try_into().unwrap();
        for fields in [0, 1, 85, 170, 256, 400] {
            metadata.additional_metadata = (0..fields)
                .map(|_| (String::new(), String::new()))
                .collect();
            let packed = pack(&metadata);
            check(&packed);
            for length in 0..packed.len() {
                check(&packed[..length]);
            }
            let mut trailing = packed;
            trailing.extend_from_slice(&[0, 255]);
            check(&trailing);
        }
        metadata.additional_metadata = (0..256).map(|_| ("0000".into(), String::new())).collect();
        let used = 238 + pack(&metadata).len();
        metadata.uri.push_str(&"x".repeat(MAX_MINT_BYTES - used));
        let maximum = pack(&metadata);
        assert_eq!(238 + maximum.len(), MAX_MINT_BYTES);
        check(&maximum);
    }

    fn accounts(revision: u64) -> (Pubkey, Vec<AccountInfo<'static>>) {
        let program = Pubkey::new_from_array([42; 32]);
        let config = sample();
        let mint = mint(spl_token::ID);
        let mut policy = record(&mint);
        policy.revision = revision;
        let policy_account = account(
            Pubkey::find_program_address(&[ASSET_POLICY_SEED, mint.key.as_ref()], &program).0,
            program,
            10_000_000,
            policy.encode().unwrap().to_vec(),
            false,
            true,
            false,
        );
        (
            program,
            vec![
                account(
                    config.authority,
                    system_program::ID,
                    10_000_000,
                    vec![],
                    true,
                    true,
                    false,
                ),
                account(
                    Pubkey::find_program_address(&[CONFIG_SEED], &program).0,
                    program,
                    10_000_000,
                    config.encode().unwrap().to_vec(),
                    false,
                    false,
                    false,
                ),
                policy_account,
                mint,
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
                    system_program::ID,
                    solana_sdk_ids::native_loader::ID,
                    1,
                    vec![],
                    false,
                    false,
                    true,
                ),
            ],
        )
    }

    fn payload(tag: u8, revision: u64) -> Vec<u8> {
        let mut bytes = vec![tag];
        bytes.extend_from_slice(&0u64.to_le_bytes());
        bytes.extend_from_slice(&revision.to_le_bytes());
        bytes
    }

    #[test]
    fn retire_and_reapprove_preserve_identity_rent_and_config_while_paused() {
        let (program, accounts) = accounts(1);
        let before = bound_policy(&program, &accounts[2]).unwrap();
        let config_before = accounts[1].try_borrow_data().unwrap().to_vec();
        process(
            &program,
            &accounts[..3],
            &payload(RETIRE_TAG, 1),
            || panic!(),
            |_, _, _| panic!(),
        )
        .unwrap();
        let mut expected = before.clone();
        expected.exit_only = true;
        expected.revision = 2;
        assert_eq!(bound_policy(&program, &accounts[2]).unwrap(), expected);
        assert_eq!(
            verify_approved_mint(&program, &accounts[2], &accounts[3]),
            Err(ProgramError::Custom(107))
        );
        let mut approve = payload(APPROVE_TAG, 2);
        approve.extend_from_slice(&before.profile.fingerprint);
        process(
            &program,
            &accounts,
            &approve,
            || panic!(),
            |_, _, _| panic!(),
        )
        .unwrap();
        expected.exit_only = false;
        expected.revision = 3;
        assert_eq!(bound_policy(&program, &accounts[2]).unwrap(), expected);
        verify_approved_mint(&program, &accounts[2], &accounts[3]).unwrap();
        assert_eq!(accounts[2].lamports(), 10_000_000);
        assert_eq!(*accounts[1].try_borrow_data().unwrap(), config_before);
    }

    #[test]
    fn registry_errors_precede_writes_and_reject_replays_and_overflow() {
        for change in 0..7 {
            let (program, mut accounts) = accounts(if change == 6 { u64::MAX } else { 1 });
            let before = accounts[2].try_borrow_data().unwrap().to_vec();
            let mut data = payload(RETIRE_TAG, 1);
            match change {
                0 => accounts[0].is_signer = false,
                1 => accounts[0].key = Box::leak(Box::new(Pubkey::new_unique())),
                2 => accounts[2].is_writable = false,
                3 => data[1] = 1,
                4 => data[9] = 0,
                5 => accounts[2].key = Box::leak(Box::new(Pubkey::new_unique())),
                6 => data[9..17].copy_from_slice(&u64::MAX.to_le_bytes()),
                _ => unreachable!(),
            }
            assert!(process(
                &program,
                &accounts[..3],
                &data,
                || panic!(),
                |_, _, _| panic!()
            )
            .is_err());
            assert_eq!(*accounts[2].try_borrow_data().unwrap(), before);
        }
        for (tag, valid) in [(APPROVE_TAG, 49), (RETIRE_TAG, 17)] {
            for length in 0..70 {
                if length == valid {
                    continue;
                }
                let mut data = vec![tag; length];
                if let Some(first) = data.first_mut() {
                    *first = tag;
                }
                assert_eq!(
                    process(
                        &Pubkey::new_unique(),
                        &[],
                        &data,
                        || panic!(),
                        |_, _, _| panic!()
                    ),
                    Err(ProgramError::InvalidInstructionData)
                );
            }
        }
    }

    #[test]
    fn changed_mint_permissions_need_a_fresh_quote_and_reapproval() {
        let (program, accounts) = accounts(1);
        let old = bound_policy(&program, &accounts[2]).unwrap();
        let mut data = payload(APPROVE_TAG, 1);
        data.extend_from_slice(&old.profile.fingerprint);
        accounts[3].try_borrow_mut_data().unwrap()[46] = 1;
        accounts[3].try_borrow_mut_data().unwrap()[50..82].fill(42);
        assert_eq!(
            verify_approved_mint(&program, &accounts[2], &accounts[3]),
            Err(ProgramError::Custom(108))
        );
        assert_eq!(
            process(&program, &accounts, &data, || panic!(), |_, _, _| panic!()),
            Err(ProgramError::Custom(108))
        );
        assert_eq!(bound_policy(&program, &accounts[2]).unwrap(), old);
        data[17..49].copy_from_slice(&mint_profile(&accounts[3]).unwrap().fingerprint);
        process(&program, &accounts, &data, || panic!(), |_, _, _| panic!()).unwrap();
        verify_approved_mint(&program, &accounts[2], &accounts[3]).unwrap();
        assert_eq!(bound_policy(&program, &accounts[2]).unwrap().revision, 2);
    }

    #[test]
    fn fresh_registry_failed_or_noop_allocation_cannot_install_policy() {
        for fail in [true, false] {
            let (program, mut accounts) = accounts(1);
            let key = *accounts[2].key;
            accounts[2] = account(key, system_program::ID, 0, vec![], false, true, false);
            let mut data = payload(APPROVE_TAG, 0);
            data.extend_from_slice(&mint_profile(&accounts[3]).unwrap().fingerprint);
            assert!(process(
                &program,
                &accounts,
                &data,
                || Ok(Rent::default()),
                |_, _, _| {
                    if fail {
                        Err(ProgramError::Custom(999))
                    } else {
                        Ok(())
                    }
                }
            )
            .is_err());
            assert!(accounts[2].data_is_empty());
            assert_eq!(accounts[2].lamports(), 0);
        }
    }
}
