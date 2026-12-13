use base64::{engine::general_purpose::STANDARD, Engine};
use solana_account_info::AccountInfo;
use solana_pubkey::Pubkey;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredAccount {
    pub key: Pubkey,
    pub owner: Pubkey,
    pub data: Vec<u8>,
    pub lamports: u64,
}

pub fn observed() -> Vec<StoredAccount> {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/graduated.json")).unwrap();
    [
        (
            "mint",
            "mintData",
            Pubkey::from_str_const("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb"),
        ),
        ("curve", "curveData", dumpster_graduation::LAUNCHER),
        ("pool", "poolData", dumpster_graduation::AMM),
    ]
    .map(|(key, data, owner)| StoredAccount {
        key: fixture[key].as_str().unwrap().parse().unwrap(),
        owner,
        data: STANDARD.decode(fixture[data].as_str().unwrap()).unwrap(),
        lamports: 1_000_000,
    })
    .to_vec()
}

pub fn with_accounts<T>(
    stored: &mut [StoredAccount],
    test: impl FnOnce(&mut [AccountInfo<'_>]) -> T,
) -> T {
    let mut accounts: Vec<_> = stored
        .iter_mut()
        .map(|a| {
            AccountInfo::new(
                &a.key,
                false,
                false,
                &mut a.lamports,
                &mut a.data,
                &a.owner,
                false,
                0,
            )
        })
        .collect();
    test(&mut accounts)
}
