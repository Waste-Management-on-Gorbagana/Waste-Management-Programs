extern crate std;

use super::{dumpster as replay, *};
use serde_json::{json, Value};
use sovereign_protocol_abi::{
    dumpster,
    return_data::{
        encode_verifier_return, VerifierProof, RETURN_ABI_VERSION, VERIFIER_RETURN_MAGIC,
    },
};
use std::{fs, path::Path};

struct Backend {
    ids: ProgramIds,
    verifier: Pubkey,
    slot: u64,
    returned: Option<(Pubkey, Vec<u8>)>,
    proof: Option<Vec<u8>>,
}

impl crate::cpi::CpiBackend for Backend {
    fn current_slot(&mut self) -> Result<u64, RuntimeError> {
        Ok(self.slot)
    }

    fn set_return_data(&mut self, data: &[u8]) {
        self.returned = Some((self.ids.coordinator, data.to_vec()));
    }

    fn get_return_data(&mut self) -> Option<(Pubkey, Vec<u8>)> {
        self.returned.clone()
    }

    fn invoke_signed(
        &mut self,
        ix: &Instruction,
        infos: &[AccountInfo<'_>],
        seeds: &[&[&[u8]]],
    ) -> ProgramResult {
        assert!(seeds.is_empty());
        assert_eq!(ix.program_id, self.verifier);
        assert!(self.proof.is_none());
        let VerifierInstruction::VerifyToken {
            launcher_program,
            verifier_version,
            approval_metadata_hash,
        } = VerifierInstruction::decode(&ix.data).unwrap();
        let policy = dumpster::production_policy_hash(&dumpster_graduation::policy_hash());
        assert_eq!(launcher_program, dumpster_graduation::LAUNCHER.to_bytes());
        assert_eq!(verifier_version, dumpster::VERSION);
        assert_eq!(approval_metadata_hash, policy);
        assert_eq!(ix.accounts.len(), 3);
        let children: Vec<_> = ix
            .accounts
            .iter()
            .map(|meta| {
                assert!(!meta.is_signer && !meta.is_writable);
                let mut info = infos
                    .iter()
                    .find(|a| a.key == &meta.pubkey)
                    .unwrap()
                    .clone();
                info.is_signer = false;
                info.is_writable = false;
                info
            })
            .collect();
        let graduation = dumpster_graduation::verify(&children[0], &children[1], &children[2])?;
        let proof_hash = solana_sha256_hasher::hashv(&[
            &VERIFIER_RETURN_MAGIC,
            &[RETURN_ABI_VERSION],
            self.verifier.as_ref(),
            &dumpster::VERSION.to_le_bytes(),
            &dumpster::PROOF_TYPE.to_le_bytes(),
            &policy,
            &graduation.evidence_hash(),
        ])
        .to_bytes();
        let proof = encode_verifier_return(&VerifierProof {
            verified: true,
            mint: graduation.mint().to_bytes(),
            launcher_program,
            verifier_program: self.verifier.to_bytes(),
            verifier_version,
            proof_type: dumpster::PROOF_TYPE,
            canonical_origin_account: graduation.curve().to_bytes(),
            proof_hash,
            verification_slot: self.slot,
        })
        .unwrap();
        self.proof = Some(proof.clone());
        self.returned = Some((self.verifier, proof));
        Ok(())
    }
}

pub(crate) fn execute(
    world: &mut [AccountInfo<'static>],
    case: &Value,
    clock: Clock,
) -> replay::ExecutionResult {
    let ids = ProgramIds {
        coordinator: Pubkey::from_str_const(env!("SOVEREIGN_COORDINATOR_PROGRAM_ID")),
        engine: Pubkey::from_str_const(env!("SOVEREIGN_ENGINE_PROGRAM_ID")),
    };
    let (roles, mut infos) = replay::case_accounts(world, case);
    let data = replay::bytes(&case["data"]);
    let instruction = CoordinatorInstruction::decode(&data).unwrap();
    validate_production_registry(&ids, &infos, &instruction)?;
    let mut event = None;
    let mut backend = Backend {
        ids,
        verifier: Pubkey::from_str_const(env!("SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID")),
        slot: clock.slot,
        returned: None,
        proof: None,
    };
    process_with(
        &ids.coordinator,
        &ids,
        &mut infos,
        &data,
        || Ok((Rent::default(), clock)),
        |ix, accounts, seeds| {
            if ix.program_id == ids.coordinator {
                assert!(event.replace(ix.data.clone()).is_none());
                assert_eq!(
                    Pubkey::create_program_address(seeds[0], &ids.coordinator).unwrap(),
                    *world[15].key
                );
                assert_eq!(
                    ix.accounts,
                    vec![AccountMeta::new_readonly(*world[15].key, true)]
                );
                let mut authority = accounts
                    .iter()
                    .find(|a| a.key == world[15].key)
                    .unwrap()
                    .clone();
                authority.is_signer = true;
                crate::program_boundary::process_coordinator(
                    &ids.coordinator,
                    &ids,
                    &[authority],
                    &ix.data,
                )
            } else {
                apply_system_for(ix, accounts, seeds, &ids.coordinator)
            }
        },
        |ix, accounts, identity| {
            crate::cpi::invoke_verifier_with(&mut backend, ix, accounts, identity)
        },
    )?;
    for (role, info) in roles.into_iter().zip(infos) {
        world[role] = info;
    }
    Ok((event.expect("registry event"), backend.proof))
}

#[test]
#[ignore = "replays retained production-registry validator receipts"]
fn verify_validator_production_registry_receipts() {
    let directory = std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap();
    let directory = Path::new(&directory);
    let spec: Value =
        serde_json::from_slice(&fs::read(directory.join("creation-fixture.json")).unwrap())
            .unwrap();
    assert_eq!(
        spec,
        production_registry_fixture(
            spec["creator"].as_str().unwrap().parse().unwrap(),
            spec["authority"].as_str().unwrap().parse().unwrap(),
        )
    );
    assert_eq!(spec["cases"].as_array().unwrap().len(), 14);
    replay::assert_receipt_continuity(directory, &spec, None);
    let verified = replay::replay_receipts(directory, &spec, execute);
    let output = std::env::var("SOVEREIGN_ORACLE_OUTPUT").unwrap();
    replay::write_new(
        Path::new(&output),
        &json!({"scope":spec["scope"], "verified":verified,
            "verifierModel":"independent production proof calculation",
            "systemCpi":"native model", "accountRollback":"fee-only snapshot"}),
    );
}
