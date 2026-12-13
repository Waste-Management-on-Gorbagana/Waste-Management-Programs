use solana_pubkey::Pubkey;
use std::{env, str::FromStr};

fn main() {
    println!("cargo:rerun-if-env-changed=SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID");
    for name in [
        "SOVEREIGN_COORDINATOR_PROGRAM_ID",
        "SOVEREIGN_ENGINE_PROGRAM_ID",
        "MAINNET_GENESIS_AUTHORITY",
    ] {
        println!("cargo:rerun-if-env-changed={name}");
    }
    if env::var_os("CARGO_FEATURE_PRODUCTION_ELIGIBILITY").is_none() {
        return;
    }
    assert!(
        !env::vars_os().any(|(name, _)| {
            let name = name.to_string_lossy();
            name.starts_with("CARGO_FEATURE_") && name.ends_with("_FIXTURE")
        }),
        "production-eligibility cannot be combined with fixture features"
    );
    let value = env::var("SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID")
        .expect("production-eligibility requires SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID");
    let id = Pubkey::from_str(&value).expect("invalid Dumpster verifier program ID");
    assert!(
        id != Pubkey::default()
            && ![5, 6, 47]
                .iter()
                .any(|byte| id == Pubkey::new_from_array([*byte; 32])),
        "production verifier ID must be nonzero and distinct from fixture identities"
    );
    if env::var_os("CARGO_FEATURE_PRODUCTION_REGISTRY").is_some() {
        let read_key = |name| {
            let value =
                env::var(name).unwrap_or_else(|_| panic!("production-registry requires {name}"));
            Pubkey::from_str(&value).unwrap_or_else(|_| panic!("invalid public key for {name}"))
        };
        let coordinator = read_key("SOVEREIGN_COORDINATOR_PROGRAM_ID");
        let engine = read_key("SOVEREIGN_ENGINE_PROGRAM_ID");
        let genesis = read_key("MAINNET_GENESIS_AUTHORITY");
        let disposable = [
            Pubkey::new_from_array([5; 32]),
            Pubkey::new_from_array([6; 32]),
            Pubkey::new_from_array([47; 32]),
        ];
        assert!(
            [coordinator, engine]
                .iter()
                .all(|key| *key != Pubkey::default() && !disposable.contains(key))
                && coordinator != engine
                && id != coordinator
                && id != engine
                && genesis != Pubkey::default()
                && genesis != Pubkey::new_from_array([2; 32]),
            "production registry requires distinct nonfixture program IDs and a nonfixture genesis authority"
        );
    }
}
