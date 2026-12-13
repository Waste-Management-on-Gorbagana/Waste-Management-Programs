use crate::state::{Config, SessionBounds, CONFIG_LEN};
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MasterInstruction {
    Initialize(Config),
    SetPaused {
        revision: u64,
        value: bool,
    },
    SetRelayer {
        revision: u64,
        value: bool,
    },
    SetStakes {
        revision: u64,
        creation: u64,
        tool: u64,
    },
    SetSessionBounds {
        revision: u64,
        bounds: SessionBounds,
    },
    ProposeAuthority {
        revision: u64,
        recipient: Pubkey,
    },
    CancelAuthority {
        revision: u64,
    },
    AcceptAuthority {
        revision: u64,
        nonce: u64,
    },
}

impl MasterInstruction {
    pub fn decode(data: &[u8]) -> Result<Self, ProgramError> {
        if data.first() == Some(&0) && data.len() == 1 + CONFIG_LEN {
            return Ok(Self::Initialize(Config::decode(&data[1..])?));
        }
        if data.len() < 9 {
            return Err(ProgramError::InvalidInstructionData);
        }
        let revision = u64::from_le_bytes(data[1..9].try_into().unwrap());
        let read_u64 = |start| u64::from_le_bytes(data[start..start + 8].try_into().unwrap());
        match (data[0], data.len()) {
            (1, 10) | (2, 10) if data[9] <= 1 => {
                let value = data[9] == 1;
                if data[0] == 1 {
                    Ok(Self::SetPaused { revision, value })
                } else {
                    Ok(Self::SetRelayer { revision, value })
                }
            }
            (3, 25) => Ok(Self::SetStakes {
                revision,
                creation: read_u64(9),
                tool: read_u64(17),
            }),
            (4, 27) => Ok(Self::SetSessionBounds {
                revision,
                bounds: SessionBounds {
                    maximum_duration_seconds: u32::from_le_bytes(data[9..13].try_into().unwrap()),
                    maximum_active_sessions: u16::from_le_bytes(data[13..15].try_into().unwrap()),
                    maximum_actions: u32::from_le_bytes(data[15..19].try_into().unwrap()),
                    maximum_fee_lamports: read_u64(19),
                },
            }),
            (5, 41) => Ok(Self::ProposeAuthority {
                revision,
                recipient: Pubkey::new_from_array(data[9..41].try_into().unwrap()),
            }),
            (6, 9) => Ok(Self::CancelAuthority { revision }),
            (7, 17) => Ok(Self::AcceptAuthority {
                revision,
                nonce: read_u64(9),
            }),
            _ => Err(ProgramError::InvalidInstructionData),
        }
    }

    pub fn apply(&self, config: &Config, actor: &Pubkey) -> Result<Config, ProgramError> {
        let revision = match self {
            Self::Initialize(_) => return Err(ProgramError::InvalidInstructionData),
            Self::SetPaused { revision, .. }
            | Self::SetRelayer { revision, .. }
            | Self::SetStakes { revision, .. }
            | Self::SetSessionBounds { revision, .. }
            | Self::ProposeAuthority { revision, .. }
            | Self::CancelAuthority { revision }
            | Self::AcceptAuthority { revision, .. } => *revision,
        };
        if revision != config.revision {
            return Err(ProgramError::InvalidArgument);
        }
        let accepting = matches!(self, Self::AcceptAuthority { .. });
        let expected = if accepting {
            config.pending_authority
        } else {
            config.authority
        };
        if expected == Pubkey::default() || actor != &expected {
            return Err(ProgramError::IllegalOwner);
        }
        let mut next = config.clone();
        next.revision = next
            .revision
            .checked_add(1)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        match self {
            Self::SetPaused { value, .. } => next.paused = *value,
            Self::SetRelayer { value, .. } => next.relayer_enabled = *value,
            Self::SetStakes { creation, tool, .. } => {
                if *creation == 0 || *tool == 0 {
                    return Err(ProgramError::InvalidArgument);
                }
                next.creation_stake_units = *creation;
                next.default_tool_stake_units = *tool;
            }
            Self::SetSessionBounds { bounds, .. } => {
                bounds.validate()?;
                next.session = *bounds;
            }
            Self::ProposeAuthority { recipient, .. } => {
                if *recipient == Pubkey::default() || *recipient == config.authority {
                    return Err(ProgramError::InvalidArgument);
                }
                next.transfer_nonce = next
                    .transfer_nonce
                    .checked_add(1)
                    .ok_or(ProgramError::ArithmeticOverflow)?;
                next.pending_authority = *recipient;
            }
            Self::CancelAuthority { .. } => {
                if next.pending_authority == Pubkey::default() {
                    return Err(ProgramError::InvalidArgument);
                }
                next.transfer_nonce = next
                    .transfer_nonce
                    .checked_add(1)
                    .ok_or(ProgramError::ArithmeticOverflow)?;
                next.pending_authority = Pubkey::default();
            }
            Self::AcceptAuthority { nonce, .. } => {
                if *nonce != next.transfer_nonce {
                    return Err(ProgramError::InvalidArgument);
                }
                next.transfer_nonce = next
                    .transfer_nonce
                    .checked_add(1)
                    .ok_or(ProgramError::ArithmeticOverflow)?;
                next.authority = next.pending_authority;
                next.pending_authority = Pubkey::default();
            }
            Self::Initialize(_) => unreachable!(),
        }
        next.validate()?;
        Ok(next)
    }
}
