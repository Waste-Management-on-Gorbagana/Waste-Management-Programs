#![deny(unsafe_code)]

use solana_account_info::AccountInfo;
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use spl_token_2022::{extension::StateWithExtensions, state::Mint};

pub const LAUNCHER: Pubkey = Pubkey::from_str_const("DUMPfA5gPgYgRA6xJ5vKtypK6jnVxywbkj7eb6k9HhdC");
pub const AMM: Pubkey = Pubkey::from_str_const("DUMPa37F7hSccYfbman3k5h93LhBayXEUdWdUHZ5Bhev");
pub const QUOTE_MINT: Pubkey =
    Pubkey::from_str_const("So11111111111111111111111111111111111111112");
pub const VERSION: u32 = 1;
pub const CURVE_LEN: usize = 81;
pub const POOL_LEN: usize = 243;
pub const CURVE_TAG: [u8; 8] = [23, 183, 248, 55, 96, 216, 172, 96];
pub const POOL_TAG: [u8; 8] = [241, 154, 109, 4, 17, 177, 109, 188];
pub const POLICY: &[u8] = b"DUMPSTER-GRADUATION-V1\0sdk-layout:2.0.1;mint=initialized-Token2022;distinct-nonsigner-nonexecutable-accounts;writable-allowed-no-writes;curve=launcher-owned,pda(bonding-curve,mint),length81,tag[23,183,248,55,96,216,172,96],reserves8..40=zero,complete48=1;pool=amm-owned,pda(pool,u16le0,pda-launcher(pool-authority,mint),mint,WGOR),length243,tag[241,154,109,4,17,177,109,188],canonical-bump8,index9..11=zero,authority11..43,base43..75,quote75..107,lp107..139=pda(pool-lp-mint,pool),base-vault139..171=pda(pool-base-account,pool),quote-vault171..203=pda(pool-quote-account,pool);curve-supply-and-creators-and-pool-lp-supply-not-eligibility;no-token-risk-or-trade-authorization";

pub fn policy_hash() -> [u8; 32] {
    solana_sha256_hasher::hashv(&[
        POLICY,
        LAUNCHER.as_ref(),
        AMM.as_ref(),
        QUOTE_MINT.as_ref(),
        spl_token_2022::ID.as_ref(),
    ])
    .to_bytes()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "Graduation evidence is not token-risk approval or spending authority"]
pub struct Graduation {
    mint: Pubkey,
    curve: Pubkey,
    pool: Pubkey,
    evidence_hash: [u8; 32],
}

impl Graduation {
    pub fn mint(&self) -> Pubkey {
        self.mint
    }

    pub fn curve(&self) -> Pubkey {
        self.curve
    }

    pub fn pool(&self) -> Pubkey {
        self.pool
    }

    pub fn evidence_hash(&self) -> [u8; 32] {
        self.evidence_hash
    }
}

/// Checks current migration evidence without transferring assets or applying token-risk policy.
/// Writable accounts are allowed for a swap caller; their data is only borrowed.
pub fn verify<'info>(
    mint: &AccountInfo<'info>,
    curve: &AccountInfo<'info>,
    pool: &AccountInfo<'info>,
) -> Result<Graduation, ProgramError> {
    if [mint, curve, pool]
        .iter()
        .any(|account| account.is_signer || account.executable)
        || mint.key == curve.key
        || mint.key == pool.key
        || curve.key == pool.key
    {
        return Err(ProgramError::InvalidAccountData);
    }
    if mint.owner != &spl_token_2022::ID || curve.owner != &LAUNCHER || pool.owner != &AMM {
        return Err(ProgramError::IncorrectProgramId);
    }
    let mint_data = mint.try_borrow_data()?;
    StateWithExtensions::<Mint>::unpack(&mint_data)?;
    let curve_data = curve.try_borrow_data()?;
    let pool_data = pool.try_borrow_data()?;
    if curve_data.len() != CURVE_LEN
        || pool_data.len() != POOL_LEN
        || curve_data[..8] != CURVE_TAG
        || pool_data[..8] != POOL_TAG
        || curve_data[8..40].iter().any(|byte| *byte != 0)
        || curve_data[48] != 1
        || pool_data[9..11] != [0; 2]
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let expected_curve =
        Pubkey::find_program_address(&[b"bonding-curve", mint.key.as_ref()], &LAUNCHER).0;
    let authority =
        Pubkey::find_program_address(&[b"pool-authority", mint.key.as_ref()], &LAUNCHER).0;
    let (expected_pool, bump) = Pubkey::find_program_address(
        &[
            b"pool",
            &0u16.to_le_bytes(),
            authority.as_ref(),
            mint.key.as_ref(),
            QUOTE_MINT.as_ref(),
        ],
        &AMM,
    );
    if curve.key != &expected_curve || pool.key != &expected_pool {
        return Err(ProgramError::InvalidSeeds);
    }
    let lp = Pubkey::find_program_address(&[b"pool-lp-mint", pool.key.as_ref()], &AMM).0;
    let base = Pubkey::find_program_address(&[b"pool-base-account", pool.key.as_ref()], &AMM).0;
    let quote = Pubkey::find_program_address(&[b"pool-quote-account", pool.key.as_ref()], &AMM).0;
    if pool_data[8] != bump
        || pool_data[11..43] != authority.to_bytes()
        || pool_data[43..75] != mint.key.to_bytes()
        || pool_data[75..107] != QUOTE_MINT.to_bytes()
        || pool_data[107..139] != lp.to_bytes()
        || pool_data[139..171] != base.to_bytes()
        || pool_data[171..203] != quote.to_bytes()
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let evidence_hash = solana_sha256_hasher::hashv(&[
        &policy_hash(),
        mint.key.as_ref(),
        curve.key.as_ref(),
        &curve_data,
        pool.key.as_ref(),
        &pool_data,
    ])
    .to_bytes();
    Ok(Graduation {
        mint: *mint.key,
        curve: *curve.key,
        pool: *pool.key,
        evidence_hash,
    })
}
