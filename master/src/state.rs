use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;

pub const CONFIG_SEED: &[u8] = b"wm-config";
pub const CONFIG_LEN: usize = 177;
pub const CONFIG_TAG: &[u8; 8] = b"WMCONF01";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionBounds {
    pub maximum_duration_seconds: u32,
    pub maximum_active_sessions: u16,
    pub maximum_actions: u32,
    pub maximum_fee_lamports: u64,
}

impl SessionBounds {
    pub fn validate(self) -> Result<(), ProgramError> {
        if self.maximum_duration_seconds == 0
            || self.maximum_active_sessions == 0
            || self.maximum_actions == 0
        {
            return Err(ProgramError::InvalidArgument);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub authority: Pubkey,
    pub pending_authority: Pubkey,
    pub wm_mint: Pubkey,
    pub creation_stake_units: u64,
    pub default_tool_stake_units: u64,
    pub revision: u64,
    pub transfer_nonce: u64,
    pub paused: bool,
    pub relayer_enabled: bool,
    pub session: SessionBounds,
}

impl Config {
    pub fn validate(&self) -> Result<(), ProgramError> {
        if self.authority == Pubkey::default()
            || self.wm_mint == Pubkey::default()
            || self.pending_authority == self.authority
        {
            return Err(ProgramError::InvalidAccountData);
        }
        self.session.validate()
    }

    pub fn encode(&self) -> Result<[u8; CONFIG_LEN], ProgramError> {
        self.validate()?;
        let mut data = [0; CONFIG_LEN];
        data[..8].copy_from_slice(CONFIG_TAG);
        data[8] = 1;
        data[9..41].copy_from_slice(self.authority.as_ref());
        data[41..73].copy_from_slice(self.pending_authority.as_ref());
        data[73..105].copy_from_slice(self.wm_mint.as_ref());
        data[105..113].copy_from_slice(&self.creation_stake_units.to_le_bytes());
        data[113..121].copy_from_slice(&self.default_tool_stake_units.to_le_bytes());
        data[121..129].copy_from_slice(&self.revision.to_le_bytes());
        data[129..137].copy_from_slice(&self.transfer_nonce.to_le_bytes());
        data[137] = u8::from(self.paused);
        data[138] = u8::from(self.relayer_enabled);
        data[139..143].copy_from_slice(&self.session.maximum_duration_seconds.to_le_bytes());
        data[143..145].copy_from_slice(&self.session.maximum_active_sessions.to_le_bytes());
        data[145..149].copy_from_slice(&self.session.maximum_actions.to_le_bytes());
        data[149..157].copy_from_slice(&self.session.maximum_fee_lamports.to_le_bytes());
        Ok(data)
    }

    pub fn decode(data: &[u8]) -> Result<Self, ProgramError> {
        if data.len() != CONFIG_LEN
            || &data[..8] != CONFIG_TAG
            || data[8] != 1
            || data[137] > 1
            || data[138] > 1
            || data[157..].iter().any(|byte| *byte != 0)
        {
            return Err(ProgramError::InvalidAccountData);
        }
        let config = Self {
            authority: Pubkey::new_from_array(data[9..41].try_into().unwrap()),
            pending_authority: Pubkey::new_from_array(data[41..73].try_into().unwrap()),
            wm_mint: Pubkey::new_from_array(data[73..105].try_into().unwrap()),
            creation_stake_units: u64::from_le_bytes(data[105..113].try_into().unwrap()),
            default_tool_stake_units: u64::from_le_bytes(data[113..121].try_into().unwrap()),
            revision: u64::from_le_bytes(data[121..129].try_into().unwrap()),
            transfer_nonce: u64::from_le_bytes(data[129..137].try_into().unwrap()),
            paused: data[137] == 1,
            relayer_enabled: data[138] == 1,
            session: SessionBounds {
                maximum_duration_seconds: u32::from_le_bytes(data[139..143].try_into().unwrap()),
                maximum_active_sessions: u16::from_le_bytes(data[143..145].try_into().unwrap()),
                maximum_actions: u32::from_le_bytes(data[145..149].try_into().unwrap()),
                maximum_fee_lamports: u64::from_le_bytes(data[149..157].try_into().unwrap()),
            },
        };
        config.validate()?;
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Config {
        Config {
            authority: Pubkey::new_unique(),
            pending_authority: Pubkey::default(),
            wm_mint: Pubkey::new_unique(),
            creation_stake_units: 100_000,
            default_tool_stake_units: 100_000,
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

    #[test]
    fn config_roundtrip_at_integer_boundaries() {
        for value in [0, 1, u32::MAX as u64, u64::MAX] {
            let mut config = sample();
            config.creation_stake_units = value;
            config.default_tool_stake_units = value;
            config.revision = value;
            config.transfer_nonce = value;
            config.session.maximum_fee_lamports = value;
            assert_eq!(Config::decode(&config.encode().unwrap()).unwrap(), config);
        }
    }

    #[test]
    fn invalid_encodings_fail_closed() {
        let data = sample().encode().unwrap();
        for length in 0..=CONFIG_LEN + 1 {
            if length != CONFIG_LEN {
                assert!(Config::decode(&vec![0; length]).is_err());
            }
        }
        for offset in (0..9).chain(157..CONFIG_LEN) {
            let mut changed = data;
            changed[offset] ^= 1;
            assert!(Config::decode(&changed).is_err());
        }
        for value in 2..=255 {
            for offset in [137, 138] {
                let mut changed = data;
                changed[offset] = value;
                assert!(Config::decode(&changed).is_err());
            }
        }
    }

    #[test]
    fn zero_session_limits_are_not_unlimited() {
        for field in 0..3 {
            let mut config = sample();
            match field {
                0 => config.session.maximum_duration_seconds = 0,
                1 => config.session.maximum_active_sessions = 0,
                _ => config.session.maximum_actions = 0,
            }
            assert!(config.encode().is_err());
        }
    }
}
