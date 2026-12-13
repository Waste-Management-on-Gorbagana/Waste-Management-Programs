use solana_pubkey::Pubkey;
use std::str::FromStr;

fn validate_ids(
    coordinator: Option<&str>,
    engine: Option<&str>,
    require_ids: bool,
) -> Result<Option<(Pubkey, Pubkey)>, &'static str> {
    match (coordinator, engine) {
        (None, None) if !require_ids => Ok(None),
        (Some(coordinator), Some(engine)) => {
            let coordinator = Pubkey::from_str(coordinator).map_err(|_| "invalid Coordinator program ID")?;
            let engine = Pubkey::from_str(engine).map_err(|_| "invalid Engine program ID")?;
            if coordinator == Pubkey::default() || engine == Pubkey::default() || coordinator == engine {
                return Err("core program IDs must be nonzero and distinct");
            }
            Ok(Some((coordinator, engine)))
        }
        _ => Err("set both SOVEREIGN_COORDINATOR_PROGRAM_ID and SOVEREIGN_ENGINE_PROGRAM_ID before building programs"),
    }
}

fn validate_genesis(
    authority: Option<&str>,
    required: bool,
) -> Result<Option<Pubkey>, &'static str> {
    match authority {
        Some(authority) => {
            let authority =
                Pubkey::from_str(authority).map_err(|_| "invalid MAINNET_GENESIS_AUTHORITY")?;
            if authority == Pubkey::default() {
                return Err("MAINNET_GENESIS_AUTHORITY must be nonzero");
            }
            Ok(Some(authority))
        }
        None if required => {
            Err("set MAINNET_GENESIS_AUTHORITY before building the Coordinator for SBF or production registry")
        }
        None => Ok(None),
    }
}

fn validate_fixture_configuration(
    ids: Option<(Pubkey, Pubkey)>,
    genesis: Option<Pubkey>,
) -> Result<(), &'static str> {
    if ids.is_some_and(|pair| {
        pair != (
            Pubkey::new_from_array([6; 32]),
            Pubkey::new_from_array([5; 32]),
        )
    }) {
        return Err("creation-sbf-fixture requires the disposable Coordinator and Engine IDs");
    }
    if genesis.is_some_and(|authority| authority != Pubkey::new_from_array([2; 32])) {
        return Err("creation-sbf-fixture requires the disposable genesis authority");
    }
    Ok(())
}

fn validate_production_configuration(
    ids: (Pubkey, Pubkey),
    verifier: Pubkey,
    genesis: Pubkey,
) -> Result<(), &'static str> {
    let disposable = [
        Pubkey::new_from_array([5; 32]),
        Pubkey::new_from_array([6; 32]),
        Pubkey::new_from_array([47; 32]),
    ];
    if [ids.0, ids.1, verifier]
        .iter()
        .any(|id| *id == Pubkey::default() || disposable.contains(id))
        || ids.0 == ids.1
        || verifier == ids.0
        || verifier == ids.1
        || genesis == Pubkey::default()
        || genesis == Pubkey::new_from_array([2; 32])
    {
        return Err("production registry requires distinct nonfixture program IDs and a nonfixture genesis authority");
    }
    Ok(())
}

#[cfg(not(test))]
fn main() {
    use std::env::{self, VarError};
    println!("cargo:rerun-if-changed=../build.rs");
    let read = |name: &str| {
        println!("cargo:rerun-if-env-changed={name}");
        match env::var(name) {
            Ok(value) => Some(value),
            Err(VarError::NotPresent) => None,
            Err(VarError::NotUnicode(_)) => panic!("{name} must be a base58 public key"),
        }
    };
    let coordinator = read("SOVEREIGN_COORDINATOR_PROGRAM_ID");
    let engine = read("SOVEREIGN_ENGINE_PROGRAM_ID");
    let sbf = env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("solana");
    let fixture = env::var_os("CARGO_FEATURE_CREATION_SBF_FIXTURE").is_some()
        || env::var_os("CARGO_FEATURE_ADMIN_ELIGIBILITY_FIXTURE").is_some();
    let production_registry = env::var_os("CARGO_FEATURE_PRODUCTION_REGISTRY").is_some();
    let configured_ids = match validate_ids(
        coordinator.as_deref(),
        engine.as_deref(),
        sbf || production_registry,
    ) {
        Ok(Some((coordinator, engine))) => {
            if fixture {
                validate_fixture_configuration(Some((coordinator, engine)), None)
                    .unwrap_or_else(|message| panic!("{message}"));
            }
            println!("cargo:rustc-env=SOVEREIGN_COORDINATOR_PROGRAM_ID={coordinator}");
            println!("cargo:rustc-env=SOVEREIGN_ENGINE_PROGRAM_ID={engine}");
            Some((coordinator, engine))
        }
        Ok(None) => None,
        Err(message) => panic!("{message}"),
    };
    if env::var("CARGO_PKG_NAME").as_deref() == Ok("sovereign-coordinator-program") {
        let genesis = read("MAINNET_GENESIS_AUTHORITY");
        match validate_genesis(genesis.as_deref(), sbf || production_registry) {
            Ok(Some(authority)) => {
                if fixture {
                    validate_fixture_configuration(None, Some(authority))
                        .unwrap_or_else(|message| panic!("{message}"));
                }
                if production_registry {
                    let value = read("SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID").expect(
                        "production-registry requires SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID",
                    );
                    let verifier =
                        Pubkey::from_str(&value).expect("invalid Dumpster verifier program ID");
                    validate_production_configuration(
                        configured_ids.expect("production-registry requires core IDs"),
                        verifier,
                        authority,
                    )
                    .unwrap_or_else(|message| panic!("{message}"));
                }
                println!("cargo:rustc-env=MAINNET_GENESIS_AUTHORITY={authority}")
            }
            Ok(None) => (),
            Err(message) => panic!("{message}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_configuration_rejects_disposable_or_overlapping_identities() {
        let coordinator = Pubkey::new_from_array([90; 32]);
        let engine = Pubkey::new_from_array([91; 32]);
        let verifier = Pubkey::new_from_array([92; 32]);
        let genesis = Pubkey::new_from_array([93; 32]);
        assert!(
            validate_production_configuration((coordinator, engine), verifier, genesis).is_ok()
        );
        for bad in [
            Pubkey::default(),
            Pubkey::new_from_array([5; 32]),
            Pubkey::new_from_array([6; 32]),
            Pubkey::new_from_array([47; 32]),
        ] {
            assert!(validate_production_configuration((bad, engine), verifier, genesis).is_err());
            assert!(
                validate_production_configuration((coordinator, bad), verifier, genesis).is_err()
            );
            assert!(
                validate_production_configuration((coordinator, engine), bad, genesis).is_err()
            );
        }
        assert!(
            validate_production_configuration((coordinator, coordinator), verifier, genesis)
                .is_err()
        );
        assert!(
            validate_production_configuration((coordinator, engine), coordinator, genesis).is_err()
        );
        assert!(validate_production_configuration(
            (coordinator, engine),
            verifier,
            Pubkey::new_from_array([2; 32])
        )
        .is_err());
    }

    #[test]
    fn creation_fixture_configuration_rejects_nonfixture_identities() {
        let coordinator = Pubkey::new_from_array([6; 32]);
        let engine = Pubkey::new_from_array([5; 32]);
        let genesis = Pubkey::new_from_array([2; 32]);
        assert_eq!(
            validate_fixture_configuration(Some((coordinator, engine)), Some(genesis)),
            Ok(())
        );
        assert_eq!(validate_fixture_configuration(None, None), Ok(()));
        for wrong in [Pubkey::default(), Pubkey::new_from_array([9; 32])] {
            assert!(validate_fixture_configuration(Some((wrong, engine)), Some(genesis)).is_err());
            assert!(
                validate_fixture_configuration(Some((coordinator, wrong)), Some(genesis)).is_err()
            );
            assert!(
                validate_fixture_configuration(Some((coordinator, engine)), Some(wrong)).is_err()
            );
        }
    }

    #[test]
    fn coordinator_genesis_configuration_rejects_missing_or_invalid_authority() {
        assert_eq!(validate_genesis(None, false), Ok(None));
        assert!(validate_genesis(None, true).is_err());
        let authority = Pubkey::new_from_array([2; 32]);
        for required in [false, true] {
            assert_eq!(
                validate_genesis(Some(&authority.to_string()), required),
                Ok(Some(authority))
            );
            for value in ["", "invalid", &Pubkey::default().to_string()] {
                assert!(validate_genesis(Some(value), required).is_err());
            }
        }
    }

    #[test]
    fn build_requires_explicit_valid_pair_for_sbf() {
        let coordinator = Pubkey::new_from_array([6; 32]).to_string();
        let engine = Pubkey::new_from_array([5; 32]).to_string();
        let zero = Pubkey::default().to_string();
        assert_eq!(validate_ids(None, None, false), Ok(None));
        assert!(validate_ids(None, None, true).is_err());
        for required in [false, true] {
            assert_eq!(
                validate_ids(Some(&coordinator), Some(&engine), required),
                Ok(Some((
                    Pubkey::new_from_array([6; 32]),
                    Pubkey::new_from_array([5; 32])
                )))
            );
            for (coordinator, engine) in [
                (Some(coordinator.as_str()), None),
                (None, Some(engine.as_str())),
                (Some(""), Some(&engine)),
                (Some(&coordinator), Some("not-a-public-key")),
                (Some(&zero), Some(&engine)),
                (Some(&coordinator), Some(&zero)),
                (Some(&coordinator), Some(&coordinator)),
            ] {
                assert!(validate_ids(coordinator, engine, required).is_err());
            }
        }
    }
}
