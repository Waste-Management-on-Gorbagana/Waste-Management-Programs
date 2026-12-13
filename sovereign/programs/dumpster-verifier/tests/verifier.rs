#[cfg(not(any(feature = "test-only", feature = "production-verifier")))]
#[test]
fn default_entrypoint_is_disabled() {
    use sovereign_dumpster_verifier::{process_instruction, FIXTURE_VERIFIER};
    for byte in 0..=u8::MAX {
        assert_eq!(
            process_instruction(&FIXTURE_VERIFIER, &[], &[byte]),
            Err(solana_program_error::ProgramError::InvalidInstructionData)
        );
    }
}

#[cfg(any(feature = "test-only", feature = "production-verifier"))]
#[path = "../../../crates/dumpster-graduation/tests/support/mod.rs"]
mod support;

#[cfg(feature = "production-verifier")]
mod production {
    use super::support::{observed, with_accounts};
    use solana_program_error::ProgramError;
    use solana_pubkey::Pubkey;
    use sovereign_dumpster_verifier::{policy_hash, verify, FIXTURE_VERIFIER, VERSION};
    use sovereign_protocol_abi::{
        instructions::VerifierInstruction,
        return_data::{decode_verifier_return, ExpectedVerifier, RuntimeReturn},
    };

    #[test]
    fn release_identity_and_policy_are_bound_to_the_proof() {
        let verifier = Pubkey::from_str_const(env!("SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID"));
        let data = VerifierInstruction::VerifyToken {
            launcher_program: dumpster_graduation::LAUNCHER.to_bytes(),
            verifier_version: VERSION,
            approval_metadata_hash: policy_hash(),
        }
        .encode()
        .unwrap();
        let mut stored = observed();
        let proof = with_accounts(&mut stored, |accounts| {
            assert_eq!(
                verify(&FIXTURE_VERIFIER, accounts, &data, 7),
                Err(ProgramError::IncorrectProgramId)
            );
            let fixture_data = VerifierInstruction::VerifyToken {
                launcher_program: dumpster_graduation::LAUNCHER.to_bytes(),
                verifier_version: VERSION,
                approval_metadata_hash: sovereign_protocol_abi::dumpster::policy_hash(
                    &dumpster_graduation::policy_hash(),
                ),
            }
            .encode()
            .unwrap();
            assert_eq!(
                verify(&verifier, accounts, &fixture_data, 7),
                Err(ProgramError::InvalidInstructionData)
            );
            let mut writable = accounts.to_vec();
            writable[1].is_writable = true;
            assert_eq!(
                verify(&verifier, &writable, &data, 7),
                Err(ProgramError::InvalidAccountData)
            );
            verify(&verifier, accounts, &data, 7).unwrap()
        });
        let decoded = decode_verifier_return(
            Some(RuntimeReturn {
                program: &verifier.to_bytes(),
                data: &proof,
            }),
            &ExpectedVerifier {
                verifier_program: verifier.to_bytes(),
                mint: stored[0].key.to_bytes(),
                launcher_program: dumpster_graduation::LAUNCHER.to_bytes(),
                verifier_version: VERSION,
                current_slot: 7,
            },
        )
        .unwrap();
        assert_eq!(decoded.canonical_origin_account, stored[1].key.to_bytes());
        assert_ne!(
            policy_hash(),
            sovereign_protocol_abi::dumpster::policy_hash(&dumpster_graduation::policy_hash())
        );
    }
}

#[cfg(feature = "test-only")]
mod enabled {
    use super::support::{observed, with_accounts};
    use solana_program_error::ProgramError;
    use solana_pubkey::Pubkey;
    use sovereign_dumpster_verifier::{policy_hash, verify, FIXTURE_VERIFIER, PROOF_TYPE, VERSION};
    use sovereign_protocol_abi::{
        instructions::VerifierInstruction,
        return_data::{
            decode_verifier_return, ExpectedVerifier, RuntimeReturn, VERIFIER_RETURN_LEN,
        },
    };

    fn instruction() -> Vec<u8> {
        VerifierInstruction::VerifyToken {
            launcher_program: dumpster_graduation::LAUNCHER.to_bytes(),
            verifier_version: VERSION,
            approval_metadata_hash: policy_hash(),
        }
        .encode()
        .unwrap()
    }

    #[test]
    fn observed_proof_roundtrips_through_the_existing_coordinator_contract() {
        let mut stored = observed();
        let before = stored.clone();
        for slot in [0, 1, 61_597_716, u64::MAX] {
            let bytes = with_accounts(&mut stored, |a| {
                verify(&FIXTURE_VERIFIER, a, &instruction(), slot).unwrap()
            });
            assert_eq!(bytes.len(), VERIFIER_RETURN_LEN);
            let proof = decode_verifier_return(
                Some(RuntimeReturn {
                    program: &FIXTURE_VERIFIER.to_bytes(),
                    data: &bytes,
                }),
                &ExpectedVerifier {
                    verifier_program: FIXTURE_VERIFIER.to_bytes(),
                    mint: stored[0].key.to_bytes(),
                    launcher_program: dumpster_graduation::LAUNCHER.to_bytes(),
                    verifier_version: VERSION,
                    current_slot: slot,
                },
            )
            .unwrap();
            assert_eq!(proof.proof_type, PROOF_TYPE);
            assert_eq!(proof.canonical_origin_account, stored[1].key.to_bytes());
            assert_ne!(proof.proof_hash, [0; 32]);
            assert_eq!(stored, before);
        }
    }

    #[test]
    fn request_bytes_lengths_and_executing_identity_are_bound() {
        let data = instruction();
        with_accounts(&mut observed(), |a| {
            assert_eq!(
                verify(&Pubkey::default(), a, &data, 1),
                Err(ProgramError::IncorrectProgramId)
            );
            for end in 0..data.len() {
                assert!(verify(&FIXTURE_VERIFIER, a, &data[..end], 1).is_err());
            }
            for index in 0..data.len() {
                let mut changed = data.clone();
                changed[index] ^= 0xff;
                assert!(verify(&FIXTURE_VERIFIER, a, &changed, 1).is_err());
            }
            let mut changed = data.clone();
            changed.push(0);
            assert!(verify(&FIXTURE_VERIFIER, a, &changed, 1).is_err());
        });
    }

    #[test]
    fn wrapper_requires_exact_readonly_proof_schema() {
        with_accounts(&mut observed(), |a| {
            for end in 0..3 {
                assert!(verify(&FIXTURE_VERIFIER, &a[..end], &instruction(), 1).is_err());
            }
            let mut extra = a.to_vec();
            extra.push(a[0].clone());
            assert!(verify(&FIXTURE_VERIFIER, &extra, &instruction(), 1).is_err());
            for role in 0..3 {
                for privilege in 0..3 {
                    let mut changed = a.to_vec();
                    match privilege {
                        0 => changed[role].is_writable = true,
                        1 => changed[role].is_signer = true,
                        _ => changed[role].executable = true,
                    }
                    assert!(verify(&FIXTURE_VERIFIER, &changed, &instruction(), 1).is_err());
                }
            }
            for (left, right) in [(0, 1), (0, 2), (1, 2)] {
                let mut changed = a.to_vec();
                changed.swap(left, right);
                assert!(verify(&FIXTURE_VERIFIER, &changed, &instruction(), 1).is_err());
            }
        });
    }

    fn validator_fixture(creator: Pubkey) -> serde_json::Value {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let mut stored = observed();
        let data = instruction();
        let zero = with_accounts(&mut stored, |a| {
            verify(&FIXTURE_VERIFIER, a, &data, 0).unwrap()
        });
        let one = with_accounts(&mut stored, |a| {
            verify(&FIXTURE_VERIFIER, a, &data, 1).unwrap()
        });
        assert_eq!(zero.len(), 184);
        assert_eq!(one[..176], zero[..176]);
        assert_eq!(&zero[176..], &0u64.to_le_bytes());
        assert_eq!(&one[176..], &1u64.to_le_bytes());
        let mut bad_policy = data.clone();
        *bad_policy.last_mut().unwrap() ^= 1;
        for (roles, writable, request, expected) in [
            (
                vec![0, 1, 2],
                false,
                &bad_policy,
                ProgramError::InvalidInstructionData,
            ),
            (vec![0, 1], false, &data, ProgramError::NotEnoughAccountKeys),
            (vec![0, 1, 2], true, &data, ProgramError::InvalidAccountData),
            (
                vec![0, 1, 1],
                false,
                &data,
                ProgramError::InvalidAccountData,
            ),
            (
                vec![0, 2, 1],
                false,
                &data,
                ProgramError::IncorrectProgramId,
            ),
        ] {
            with_accounts(&mut stored, |accounts| {
                let mut infos: Vec<_> = roles.iter().map(|role| accounts[*role].clone()).collect();
                if writable {
                    infos[2].is_writable = true;
                }
                assert_eq!(verify(&FIXTURE_VERIFIER, &infos, request, 7), Err(expected));
            });
        }
        let genesis: Vec<_> = stored
            .iter()
            .map(|a| {
                serde_json::json!({
                    "pubkey": a.key.to_string(), "owner": a.owner.to_string(),
                    "lamports": solana_sysvar::rent::Rent::default().minimum_balance(a.data.len()),
                    "data": STANDARD.encode(&a.data),
                })
            })
            .collect();
        serde_json::json!({
            "scope":"dumpster-verifier-and-real-alt",
            "creator":creator.to_string(),
            "verifier":FIXTURE_VERIFIER.to_string(),
            "metas":stored.iter().map(|a| serde_json::json!({"pubkey":a.key.to_string(),"isSigner":false,"isWritable":false})).collect::<Vec<_>>(),
            "genesis":genesis, "instruction":STANDARD.encode(data),
            "invalidPolicy":STANDARD.encode(bad_policy),
            "returnAtSlotZero":STANDARD.encode(zero), "returnSlotOffset":176,
            "limitation":"Recorded public mint/curve/pool. Real verifier execution, not registry approval or complete V3 creation."
        })
    }

    #[test]
    fn validator_fixture_binds_native_errors_and_entire_return_frame() {
        let fixture = validator_fixture(Pubkey::new_from_array([81; 32]));
        assert_eq!(fixture["genesis"].as_array().unwrap().len(), 3);
        assert_eq!(fixture["returnSlotOffset"], 176);
    }

    #[test]
    #[ignore = "exports public accounts and a native golden return for isolated SBF"]
    fn export_validator_dumpster_verifier_fixture() {
        let directory = std::path::PathBuf::from(std::env::var("SOVEREIGN_FIXTURE_DIR").unwrap());
        let creator = std::env::var("SOVEREIGN_TEST_CREATOR")
            .unwrap()
            .parse()
            .unwrap();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(directory.join("creation-fixture.json"))
            .unwrap();
        serde_json::to_writer_pretty(file, &validator_fixture(creator)).unwrap();
    }
}
