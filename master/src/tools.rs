use crate::{
    assets::authenticate_registry,
    business::{allocate, empty_system_account},
};
use solana_account_info::AccountInfo;
use solana_instruction::Instruction;
use solana_program_error::{ProgramError, ProgramResult};
use solana_pubkey::Pubkey;
use solana_sdk_ids::{bpf_loader, bpf_loader_upgradeable, system_program};
use solana_sysvar::rent::Rent;

pub const REGISTER_TAG: u8 = 23;
pub const RETIRE_TAG: u8 = 24;
pub const SET_STAKE_TAG: u8 = 29;
pub const TOOL_SEED: &[u8] = b"wm-tool";
pub const TOOL_LEN: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ToolStatus {
    Disabled = 1,
    ExitOnly = 2,
    Active = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum StakeScope {
    Business = 1,
    Instance = 2,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolRegistration {
    pub program: Pubkey,
    pub interface_version: u16,
    pub stake_scope: StakeScope,
    pub required_stake_units: u64,
    pub revision: u64,
    pub status: ToolStatus,
}

impl ToolRegistration {
    pub fn encode(&self) -> Result<[u8; TOOL_LEN], ProgramError> {
        if self.program == Pubkey::default()
            || self.interface_version == 0
            || self.required_stake_units == 0
            || self.revision == 0
        {
            return Err(ProgramError::InvalidAccountData);
        }
        let mut bytes = [0; TOOL_LEN];
        bytes[..8].copy_from_slice(b"WMTOOL01");
        bytes[8] = 1;
        bytes[9] = self.status as u8;
        bytes[10] = self.stake_scope as u8;
        bytes[12..14].copy_from_slice(&self.interface_version.to_le_bytes());
        bytes[16..48].copy_from_slice(self.program.as_ref());
        bytes[48..56].copy_from_slice(&self.required_stake_units.to_le_bytes());
        bytes[56..64].copy_from_slice(&self.revision.to_le_bytes());
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProgramError> {
        if bytes.len() != TOOL_LEN
            || &bytes[..8] != b"WMTOOL01"
            || bytes[8] != 1
            || bytes[11] != 0
            || bytes[14..16] != [0; 2]
            || bytes[64..].iter().any(|byte| *byte != 0)
        {
            return Err(ProgramError::InvalidAccountData);
        }
        let state = Self {
            status: match bytes[9] {
                1 => ToolStatus::Disabled,
                2 => ToolStatus::ExitOnly,
                3 => ToolStatus::Active,
                _ => return Err(ProgramError::InvalidAccountData),
            },
            stake_scope: match bytes[10] {
                1 => StakeScope::Business,
                2 => StakeScope::Instance,
                _ => return Err(ProgramError::InvalidAccountData),
            },
            interface_version: u16::from_le_bytes(bytes[12..14].try_into().unwrap()),
            program: Pubkey::new_from_array(bytes[16..48].try_into().unwrap()),
            required_stake_units: u64::from_le_bytes(bytes[48..56].try_into().unwrap()),
            revision: u64::from_le_bytes(bytes[56..64].try_into().unwrap()),
        };
        state.encode()?;
        Ok(state)
    }
}

pub fn bound_registration(
    master: &Pubkey,
    account: &AccountInfo<'_>,
) -> Result<ToolRegistration, ProgramError> {
    if account.owner != master || account.executable || account.is_signer {
        return Err(ProgramError::InvalidAccountData);
    }
    let state = ToolRegistration::decode(&account.try_borrow_data()?)?;
    if state.program == *master
        || account.key
            != &Pubkey::find_program_address(&[TOOL_SEED, state.program.as_ref()], master).0
    {
        return Err(ProgramError::InvalidAccountData);
    }
    Ok(state)
}

#[inline(never)]
pub(crate) fn process<'info>(
    master: &Pubkey,
    accounts: &[AccountInfo<'info>],
    data: &[u8],
    read_rent: impl FnOnce() -> Result<Rent, ProgramError>,
    mut invoke: impl FnMut(&Instruction, &[AccountInfo<'info>], &[&[&[u8]]]) -> ProgramResult,
) -> ProgramResult {
    let registering = match (data.first(), data.len()) {
        (Some(&REGISTER_TAG), 28) => true,
        (Some(&RETIRE_TAG), 17) => false,
        (Some(&SET_STAKE_TAG), 25) => false,
        _ => return Err(ProgramError::InvalidInstructionData),
    };
    if registering
        && (data[17..19] == [0; 2] || !matches!(data[19], 1 | 2) || data[20..28] == [0; 8])
    {
        return Err(ProgramError::InvalidInstructionData);
    }
    if data[0] == SET_STAKE_TAG && data[17..25] == [0; 8] {
        return Err(ProgramError::InvalidInstructionData);
    }
    if accounts.len() != if registering { 5 } else { 3 } {
        return Err(ProgramError::NotEnoughAccountKeys);
    }
    authenticate_registry(
        master,
        accounts,
        u64::from_le_bytes(data[1..9].try_into().unwrap()),
    )?;
    let actor = &accounts[0];
    let target = &accounts[2];
    let expected = u64::from_le_bytes(data[9..17].try_into().unwrap());
    let next = if registering {
        let tool = &accounts[3];
        let system = &accounts[4];
        if !actor.is_writable
            || !empty_system_account(actor)
            || tool.key == master
            || !tool.executable
            || tool.is_writable
            || tool.is_signer
            || ![bpf_loader::ID, bpf_loader_upgradeable::ID].contains(tool.owner)
            || system.key != &system_program::ID
            || !system.executable
            || system.is_writable
            || system.is_signer
        {
            return Err(ProgramError::InvalidAccountData);
        }
        let (key, bump) = Pubkey::find_program_address(&[TOOL_SEED, tool.key.as_ref()], master);
        if target.key != &key {
            return Err(ProgramError::InvalidAccountData);
        }
        let fresh = empty_system_account(target);
        let current = if fresh {
            None
        } else {
            Some(bound_registration(master, target)?)
        };
        if current.as_ref().map_or(0, |state| state.revision) != expected {
            return Err(ProgramError::Custom(106));
        }
        if current
            .as_ref()
            .is_some_and(|state| state.status != ToolStatus::Disabled)
        {
            return Err(ProgramError::Custom(128));
        }
        let mut next = ToolRegistration {
            program: *tool.key,
            interface_version: u16::from_le_bytes(data[17..19].try_into().unwrap()),
            stake_scope: if data[19] == 1 {
                StakeScope::Business
            } else {
                StakeScope::Instance
            },
            required_stake_units: u64::from_le_bytes(data[20..28].try_into().unwrap()),
            revision: expected,
            status: ToolStatus::Disabled,
        };
        if current.as_ref() == Some(&next) {
            return Err(ProgramError::Custom(107));
        }
        next.revision = expected
            .checked_add(1)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        if fresh {
            allocate(
                actor,
                target,
                system,
                (master, TOOL_LEN),
                &[TOOL_SEED, tool.key.as_ref(), &[bump]],
                &read_rent()?,
                &mut invoke,
            )?;
        }
        next
    } else {
        let mut next = bound_registration(master, target)?;
        if next.revision != expected {
            return Err(ProgramError::Custom(106));
        }
        if data[0] == SET_STAKE_TAG {
            if next.status == ToolStatus::ExitOnly {
                return Err(ProgramError::Custom(128));
            }
            let required = u64::from_le_bytes(data[17..25].try_into().unwrap());
            if required == next.required_stake_units {
                return Err(ProgramError::Custom(107));
            }
            next.required_stake_units = required;
        } else {
            if next.status == ToolStatus::ExitOnly {
                return Err(ProgramError::Custom(107));
            }
            next.status = ToolStatus::ExitOnly;
        }
        next.revision = expected
            .checked_add(1)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        next
    };
    target
        .try_borrow_mut_data()?
        .copy_from_slice(&next.encode()?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        state::CONFIG_SEED,
        tests::{account, sample},
    };

    #[test]
    fn active_policy_only_allows_stake_updates_and_retirement() {
        let (master, accounts, mut state) = fixture();
        state.status = ToolStatus::Active;
        accounts[2]
            .try_borrow_mut_data()
            .unwrap()
            .copy_from_slice(&state.encode().unwrap());
        assert_eq!(
            process(
                &master,
                &accounts,
                &payload(REGISTER_TAG, 1),
                || panic!(),
                |_, _, _| panic!()
            ),
            Err(ProgramError::Custom(128))
        );
        let mut update = payload(RETIRE_TAG, 1);
        update[0] = SET_STAKE_TAG;
        update.extend_from_slice(&20u64.to_le_bytes());
        process(
            &master,
            &accounts[..3],
            &update,
            || panic!(),
            |_, _, _| panic!(),
        )
        .unwrap();
        state.required_stake_units = 20;
        state.revision = 2;
        assert_eq!(bound_registration(&master, &accounts[2]).unwrap(), state);
        process(
            &master,
            &accounts[..3],
            &payload(RETIRE_TAG, 2),
            || panic!(),
            |_, _, _| panic!(),
        )
        .unwrap();
        state.status = ToolStatus::ExitOnly;
        state.revision = 3;
        assert_eq!(bound_registration(&master, &accounts[2]).unwrap(), state);
        update[9..17].copy_from_slice(&3u64.to_le_bytes());
        assert_eq!(
            process(
                &master,
                &accounts[..3],
                &update,
                || panic!(),
                |_, _, _| panic!()
            ),
            Err(ProgramError::Custom(128))
        );
    }

    fn fixture() -> (Pubkey, Vec<AccountInfo<'static>>, ToolRegistration) {
        let master = Pubkey::new_from_array([42; 32]);
        let config = sample();
        let state = ToolRegistration {
            program: Pubkey::new_from_array([43; 32]),
            interface_version: 1,
            stake_scope: StakeScope::Business,
            required_stake_units: 10,
            revision: 1,
            status: ToolStatus::Disabled,
        };
        let accounts = vec![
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
                Pubkey::find_program_address(&[CONFIG_SEED], &master).0,
                master,
                10_000_000,
                config.encode().unwrap().to_vec(),
                false,
                false,
                false,
            ),
            account(
                Pubkey::find_program_address(&[TOOL_SEED, state.program.as_ref()], &master).0,
                master,
                10_000_000,
                state.encode().unwrap().to_vec(),
                false,
                true,
                false,
            ),
            account(
                state.program,
                bpf_loader_upgradeable::ID,
                10_000_000,
                vec![],
                false,
                false,
                true,
            ),
            account(
                system_program::ID,
                Pubkey::new_unique(),
                0,
                vec![],
                false,
                false,
                true,
            ),
        ];
        (master, accounts, state)
    }

    fn payload(tag: u8, expected: u64) -> Vec<u8> {
        let mut data = vec![tag];
        data.extend_from_slice(&0u64.to_le_bytes());
        data.extend_from_slice(&expected.to_le_bytes());
        if tag == REGISTER_TAG {
            data.extend_from_slice(&1u16.to_le_bytes());
            data.push(2);
            data.extend_from_slice(&10u64.to_le_bytes());
        }
        data
    }

    #[test]
    fn registry_codec_is_bounded_with_separate_activation() {
        let (_, _, mut state) = fixture();
        for scope in [StakeScope::Business, StakeScope::Instance] {
            for status in [
                ToolStatus::Disabled,
                ToolStatus::ExitOnly,
                ToolStatus::Active,
            ] {
                for number in [1, u64::MAX] {
                    state.stake_scope = scope;
                    state.status = status;
                    state.revision = number;
                    state.required_stake_units = number;
                    state.interface_version = number as u16;
                    let bytes = state.encode().unwrap();
                    assert_eq!(ToolRegistration::decode(&bytes).unwrap(), state);
                    for length in 0..TOOL_LEN {
                        assert!(ToolRegistration::decode(&bytes[..length]).is_err());
                    }
                    assert!(ToolRegistration::decode(&[bytes.as_slice(), &[0]].concat()).is_err());
                    for flag in 0..=u8::MAX {
                        for offset in [9, 10] {
                            let mut changed = bytes;
                            changed[offset] = flag;
                            assert_eq!(
                                ToolRegistration::decode(&changed).is_ok(),
                                if offset == 9 {
                                    matches!(flag, 1..=3)
                                } else {
                                    matches!(flag, 1 | 2)
                                }
                            );
                        }
                    }
                    for offset in [0, 7, 8, 11, 14, 15].into_iter().chain(64..TOOL_LEN) {
                        let mut changed = bytes;
                        changed[offset] ^= 255;
                        assert!(ToolRegistration::decode(&changed).is_err());
                    }
                }
            }
        }
        for field in 0..4 {
            let mut invalid = state.clone();
            match field {
                0 => invalid.program = Pubkey::default(),
                1 => invalid.interface_version = 0,
                2 => invalid.required_stake_units = 0,
                _ => invalid.revision = 0,
            }
            assert!(invalid.encode().is_err());
        }
    }

    #[test]
    fn disabled_registration_updates_and_retirement_preserve_identity_and_rent() {
        let (master, accounts, mut expected) = fixture();
        process(
            &master,
            &accounts,
            &payload(REGISTER_TAG, 1),
            || panic!(),
            |_, _, _| panic!(),
        )
        .unwrap();
        expected.revision = 2;
        expected.stake_scope = StakeScope::Instance;
        assert_eq!(bound_registration(&master, &accounts[2]).unwrap(), expected);
        process(
            &master,
            &accounts[..3],
            &payload(RETIRE_TAG, 2),
            || panic!(),
            |_, _, _| panic!(),
        )
        .unwrap();
        expected.revision = 3;
        expected.status = ToolStatus::ExitOnly;
        assert_eq!(bound_registration(&master, &accounts[2]).unwrap(), expected);
        assert_eq!(accounts[2].lamports(), 10_000_000);
        assert_eq!(
            process(
                &master,
                &accounts,
                &payload(REGISTER_TAG, 3),
                || panic!(),
                |_, _, _| panic!()
            ),
            Err(ProgramError::Custom(128))
        );
        assert_eq!(
            process(
                &master,
                &accounts[..3],
                &payload(RETIRE_TAG, 3),
                || panic!(),
                |_, _, _| panic!()
            ),
            Err(ProgramError::Custom(107))
        );
    }

    #[test]
    fn registry_rejects_bad_authority_accounts_revisions_and_overflow() {
        for change in 0..16 {
            let (master, mut accounts, mut state) = fixture();
            let mut data = payload(REGISTER_TAG, 1);
            match change {
                0 => accounts[0].is_signer = false,
                1 => accounts[0].key = Box::leak(Box::new(Pubkey::new_unique())),
                2 => accounts[2].is_writable = false,
                3 => accounts[2].is_signer = true,
                4 => accounts[3].executable = false,
                5 => accounts[3].is_writable = true,
                6 => accounts[3].owner = &system_program::ID,
                7 => data[1] = 1,
                8 => data[9] = 0,
                9 => data[19] = 1,
                10 => accounts[2].key = Box::leak(Box::new(Pubkey::new_unique())),
                11 => accounts[4].executable = false,
                12 => accounts[0].is_writable = false,
                13 => accounts[1].owner = &system_program::ID,
                14 => accounts[3].is_signer = true,
                _ => {
                    state.revision = u64::MAX;
                    accounts[2]
                        .try_borrow_mut_data()
                        .unwrap()
                        .copy_from_slice(&state.encode().unwrap());
                    data[9..17].copy_from_slice(&u64::MAX.to_le_bytes());
                }
            }
            assert!(
                process(&master, &accounts, &data, || panic!(), |_, _, _| panic!()).is_err(),
                "case {change}"
            );
            assert_eq!(
                &*accounts[2].try_borrow_data().unwrap(),
                &state.encode().unwrap()
            );
        }
    }

    #[test]
    fn registry_creation_requires_real_system_cpi_effects() {
        for failure in [false, true] {
            let (master, mut accounts, _) = fixture();
            accounts[2] = account(
                *accounts[2].key,
                system_program::ID,
                1,
                vec![],
                false,
                true,
                false,
            );
            assert!(process(
                &master,
                &accounts,
                &payload(REGISTER_TAG, 0),
                || Ok(Rent::default()),
                |_, _, _| if failure {
                    Err(ProgramError::Custom(999))
                } else {
                    Ok(())
                }
            )
            .is_err());
            assert!(empty_system_account(&accounts[2]));
        }
    }

    #[test]
    fn registry_payloads_are_exact_and_activation_is_not_exposed() {
        let (master, accounts, _) = fixture();
        for (tag, length) in [(REGISTER_TAG, 28), (RETIRE_TAG, 17), (SET_STAKE_TAG, 25)] {
            for size in 0..40 {
                if size != length {
                    assert_eq!(
                        process(
                            &master,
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
        for offset in [17, 19, 20] {
            let mut data = payload(REGISTER_TAG, 1);
            data[offset] = 0;
            assert_eq!(
                process(&master, &accounts, &data, || panic!(), |_, _, _| panic!()),
                Err(ProgramError::InvalidInstructionData)
            );
        }
        assert_eq!(
            crate::process_with(
                &master,
                &crate::ProgramIds {
                    master,
                    genesis_authority: *accounts[0].key
                },
                &[],
                &[25],
                || panic!(),
                |_, _, _| panic!()
            ),
            Err(ProgramError::InvalidInstructionData)
        );
    }
}
