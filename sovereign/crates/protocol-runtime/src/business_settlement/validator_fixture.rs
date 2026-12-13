use super::*;
use alloc::{borrow::ToOwned, string::ToString, vec, vec::Vec};
use core::str::FromStr;
use serde_json::{json, Value};
use solana_pubkey::Pubkey;
use solana_sysvar::rent::Rent;
use sovereign_protocol_abi::{
    accounts::{Bin, BinArray, SovereignV2},
    decode_account, encode_account,
    pda::EnginePda,
    AccountLayout, AccountView,
};

fn key(value: &Value) -> Pubkey {
    Pubkey::from_str(value.as_str().unwrap()).unwrap()
}

fn index(accounts: &[Value], pubkey: &str) -> usize {
    accounts.iter().position(|a| a["pubkey"] == pubkey).unwrap()
}

fn load<T: AccountLayout>(a: &Value) -> T {
    let data: Vec<u8> = serde_json::from_value(a["data"].clone()).unwrap();
    let address = key(&a["pubkey"]).to_bytes();
    let owner = key(&a["owner"]).to_bytes();
    decode_account(
        AccountView {
            address: &address,
            owner: &owner,
            data: &data,
        },
        &address,
        &owner,
    )
    .unwrap()
}

fn store<T: AccountLayout>(a: &mut Value, state: &T) {
    a["data"] = json!(encode_account(state).unwrap());
}

fn prepare(mut seed: Value, count: u32) -> Value {
    assert!((1..=49).contains(&count));
    let metas = seed["metas"].as_array().unwrap().clone();
    let holder_key = seed["holder"].as_str().unwrap().to_owned();
    let third_party = key(&seed["thirdParty"]);
    let accounts = seed["accounts"].as_array_mut().unwrap();
    let role = |n: usize| metas[n]["pubkey"].as_str().unwrap();
    let floor_index = index(accounts, role(6));
    let pool_index = index(accounts, role(8));
    let gor_index = index(accounts, role(10));
    let vault_index = index(accounts, role(11));
    let holder_index = index(accounts, &holder_key);
    let mut floor: SovereignV2 = load(&accounts[floor_index]);
    let mut pool: EnginePoolV2 = load(&accounts[pool_index]);
    let mut gor: GorVault = load(&accounts[gor_index]);
    let exposure = pool.bin_zero_capacity.min(200);
    assert!(exposure > 0 && pool.spendable_token_reserve > exposure);
    pool.spendable_token_reserve -= exposure;
    pool.outstanding_settled_tokens = exposure;
    pool.principal_gor_reserve = 50;
    pool.unclaimed_creator_fees = 10;
    pool.cumulative_creator_fees_accrued = 30;
    pool.cumulative_creator_fees_claimed = 20;
    pool.cumulative_gross_buy_token_debits = exposure + 11;
    pool.cumulative_net_sell_token_credits = 11;
    pool.highest_allocated_page = count - 1;
    pool.open_bin_array_count = count;
    gor.accounted_principal_gor = 50;
    gor.accounted_creator_fees = 10;
    floor.event_sequence += 3;
    store(&mut accounts[floor_index], &floor);
    store(&mut accounts[pool_index], &pool);
    store(&mut accounts[gor_index], &gor);
    let native = accounts[gor_index]["lamports"].as_u64().unwrap() + 60;
    accounts[gor_index]["lamports"] = json!(native);
    let mut vault: Vec<u8> = serde_json::from_value(accounts[vault_index]["data"].clone()).unwrap();
    let mut holder: Vec<u8> =
        serde_json::from_value(accounts[holder_index]["data"].clone()).unwrap();
    let before = u64::from_le_bytes(vault[64..72].try_into().unwrap());
    let owned = u64::from_le_bytes(holder[64..72].try_into().unwrap());
    vault[64..72].copy_from_slice(&(before - exposure).to_le_bytes());
    holder[64..72].copy_from_slice(&(owned + exposure).to_le_bytes());
    accounts[vault_index]["data"] = json!(vault);
    accounts[holder_index]["data"] = json!(holder);
    let engine = key(&metas[15]["pubkey"]);
    let mut pages = vec![];
    for page_index in 0..count {
        let pda = EnginePda::BinArray {
            sovereign: &pool.sovereign,
            page_index,
        }
        .derive(&engine.to_bytes())
        .unwrap();
        let payer = if page_index % 2 == 0 {
            pool.creator
        } else {
            third_party.to_bytes()
        };
        let mut page = BinArray {
            sovereign: pool.sovereign,
            engine_pool: key(&metas[8]["pubkey"]).to_bytes(),
            rent_refund_recipient: payer,
            page_index,
            initialized_bins: (6250 - page_index * 128).min(128) as u16,
            account_version: 1,
            bump: pda.bump,
            bins: [Bin {
                original_capacity: 0,
                tokens_remaining: 0,
                gor_locked: 0,
            }; 128],
        };
        for offset in 0..page.initialized_bins {
            let capacity = sovereign_engine_math::bin_capacity(
                pool.bin_zero_capacity,
                (page_index * 128 + u32::from(offset)) as u16,
            )
            .unwrap();
            page.bins[usize::from(offset)] = Bin {
                original_capacity: capacity,
                tokens_remaining: capacity,
                gor_locked: 0,
            };
        }
        if page_index == 0 {
            page.bins[0].tokens_remaining -= exposure;
            page.bins[0].gor_locked = 50;
        }
        let address = Pubkey::new_from_array(pda.address).to_string();
        let record = json!({"pubkey": address, "owner": engine.to_string(),
            "lamports": Rent::default().minimum_balance(BinArray::LEN),
            "data": encode_account(&page).unwrap()});
        if let Some(existing) = accounts.iter().position(|a| a["pubkey"] == address) {
            accounts[existing] = record;
        } else {
            accounts.push(record);
        }
        pages.push(json!({"address": address, "payer": Pubkey::new_from_array(payer).to_string(), "index": page_index}));
    }
    let plan = plan_drain(
        &pool,
        &gor,
        PhysicalVaultBalances {
            spendable_tokens: before - exposure,
            withheld_tokens: 0,
            gor_lamports: native,
            gor_rent_minimum: Rent::default().minimum_balance(GorVault::LEN),
        },
    )
    .unwrap();
    assert_eq!(plan.pre_close_outstanding_tokens, exposure);
    assert_eq!(plan.gor_returned, 60);
    assert_eq!(before + owned, plan.tokens_returned + owned + exposure);
    seed["pages"] = json!(pages);
    seed["expectedExposure"] = json!(exposure);
    seed["gorRent"] = json!(Rent::default().minimum_balance(GorVault::LEN));
    seed
}

#[test]
#[ignore = "exports constructed traded-state genesis from an actual master creation snapshot"]
fn export_validator_settlement_fixture() {
    extern crate std;
    let directory = std::path::PathBuf::from(std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap());
    let seed =
        serde_json::from_slice(&std::fs::read(directory.join("settlement-seed.json")).unwrap())
            .unwrap();
    let count = std::env::var("SOVEREIGN_FIXTURE_PAGES")
        .unwrap()
        .parse::<u32>()
        .unwrap();
    let result = prepare(seed, count);
    let output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(directory.join("settlement-genesis.json"))
        .unwrap();
    serde_json::to_writer_pretty(output, &result).unwrap();
}

#[test]
fn generated_genesis_preserves_tokens_and_canonical_page_identity() {
    for token_2022 in [false, true] {
        let (_, c) = super::drain::tests::fixture(token_2022);
        let mut accounts: Vec<Value> = c
            .iter()
            .filter(|a| !a.executable)
            .map(|a| {
                json!({
                    "pubkey": a.key.to_string(), "owner": a.owner.to_string(),
                    "lamports": a.lamports(), "data": a.try_borrow_data().unwrap().to_vec(),
                })
            })
            .collect();
        let pool_index = index(&accounts, &c[2].key.to_string());
        let gor_index = index(&accounts, &c[3].key.to_string());
        let vault_index = index(&accounts, &c[4].key.to_string());
        let mut pool: EnginePoolV2 = load(&accounts[pool_index]);
        pool.spendable_token_reserve = pool.initial_spendable_inventory;
        pool.outstanding_settled_tokens = 0;
        store(&mut accounts[pool_index], &pool);
        accounts[gor_index]["lamports"] = json!(Rent::default().minimum_balance(GorVault::LEN));
        let mut vault: Vec<u8> =
            serde_json::from_value(accounts[vault_index]["data"].clone()).unwrap();
        vault[64..72].copy_from_slice(&pool.initial_spendable_inventory.to_le_bytes());
        accounts[vault_index]["data"] = json!(vault);
        let mut metas = vec![json!({"pubkey": c[0].key.to_string()}); 21];
        for (role, source) in [(6, 1), (8, 2), (10, 3), (11, 4), (15, 10)] {
            metas[role] = json!({"pubkey": c[source].key.to_string()});
        }
        let seed = json!({"accounts": accounts, "metas": metas, "holder": c[6].key.to_string(), "thirdParty": c[0].key.to_string()});
        for count in 1..=49 {
            let result = prepare(seed.clone(), count);
            assert_eq!(result["pages"].as_array().unwrap().len(), count as usize);
            let accounts = result["accounts"].as_array().unwrap();
            let changed: EnginePoolV2 = load(&accounts[pool_index]);
            assert_eq!(
                changed.spendable_token_reserve + changed.outstanding_settled_tokens,
                pool.initial_spendable_inventory
            );
            assert_eq!(changed.open_bin_array_count, count);
            for page in result["pages"].as_array().unwrap() {
                let data: BinArray =
                    load(&accounts[index(accounts, page["address"].as_str().unwrap())]);
                assert_eq!(u64::from(data.page_index), page["index"].as_u64().unwrap());
                assert_eq!(
                    data.initialized_bins,
                    (6250 - data.page_index * 128).min(128) as u16
                );
                assert_eq!(data.sovereign, changed.sovereign);
                assert_eq!(data.engine_pool, c[2].key.to_bytes());
            }
        }
    }
}
