use solana_pubkey::Pubkey;
use std::{env, str::FromStr};

fn main() {
    println!("cargo:rerun-if-env-changed=SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID");
    if env::var_os("CARGO_FEATURE_PRODUCTION_VERIFIER").is_none() {
        return;
    }
    assert!(
        env::var_os("CARGO_FEATURE_TEST_ONLY").is_none(),
        "production-verifier and test-only cannot be combined"
    );
    let value = env::var("SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID")
        .expect("production-verifier requires SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID");
    let id = Pubkey::from_str(&value).expect("invalid Dumpster verifier program ID");
    assert!(
        id != Pubkey::default() && id != Pubkey::new_from_array([47; 32]),
        "production verifier ID must be nonzero and distinct from the fixture verifier"
    );
}
