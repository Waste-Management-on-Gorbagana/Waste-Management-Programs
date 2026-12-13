use solana_pubkey::Pubkey;

use crate::PubkeyBytes;

pub const LEGACY_TOKEN_PROGRAM: Pubkey =
    solana_pubkey::pubkey!("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
pub const TOKEN_2022_PROGRAM: Pubkey =
    solana_pubkey::pubkey!("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
pub const ASSOCIATED_TOKEN_PROGRAM: Pubkey =
    solana_pubkey::pubkey!("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PdaError {
    NoViableBump,
    AddressMismatch,
    NonCanonicalBump,
    UnsupportedTokenProgram,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanonicalPda {
    pub address: PubkeyBytes,
    pub bump: u8,
}

impl CanonicalPda {
    pub fn validate(&self, address: &PubkeyBytes, bump: u8) -> Result<(), PdaError> {
        if address != &self.address {
            return Err(PdaError::AddressMismatch);
        }
        if bump != self.bump {
            return Err(PdaError::NonCanonicalBump);
        }
        Ok(())
    }
}

fn derive(program: &PubkeyBytes, seeds: &[&[u8]]) -> Result<CanonicalPda, PdaError> {
    let (address, bump) =
        Pubkey::try_find_program_address(seeds, &Pubkey::new_from_array(*program))
            .ok_or(PdaError::NoViableBump)?;
    Ok(CanonicalPda {
        address: address.to_bytes(),
        bump,
    })
}

#[derive(Debug, Clone, Copy)]
pub enum OwnershipPda<'keys> {
    Coordinator { sovereign: &'keys PubkeyBytes },
    Engine { engine_pool: &'keys PubkeyBytes },
    SaleFeeConfig,
}

impl OwnershipPda<'_> {
    pub fn derive(&self, owning_program: &PubkeyBytes) -> Result<CanonicalPda, PdaError> {
        match self {
            Self::Coordinator { sovereign } => {
                derive(owning_program, &[b"sovereign_ownership_v1", *sovereign])
            }
            Self::Engine { engine_pool } => {
                derive(owning_program, &[b"engine_ownership_v1", *engine_pool])
            }
            Self::SaleFeeConfig => derive(owning_program, &[b"ownership_sale_fee_v1"]),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum CoordinatorPda<'keys> {
    ProtocolState,
    VettedLauncher {
        launcher_program: &'keys PubkeyBytes,
    },
    LauncherVerifier {
        launcher_program: &'keys PubkeyBytes,
        verifier_program: &'keys PubkeyBytes,
        verifier_version: u32,
    },
    ApprovedToken {
        mint: &'keys PubkeyBytes,
    },
    Sovereign {
        sovereign_id: u64,
    },
    SovereignName {
        creator: &'keys PubkeyBytes,
        normalized_name_hash: &'keys [u8; 32],
    },
    EventAuthority,
}

impl CoordinatorPda<'_> {
    pub fn derive(&self, coordinator_program: &PubkeyBytes) -> Result<CanonicalPda, PdaError> {
        match self {
            Self::ProtocolState => derive(coordinator_program, &[b"protocol_state"]),
            Self::VettedLauncher { launcher_program } => derive(
                coordinator_program,
                &[b"vetted_launcher", *launcher_program],
            ),
            Self::LauncherVerifier {
                launcher_program,
                verifier_program,
                verifier_version,
            } => derive(
                coordinator_program,
                &[
                    b"launcher_verifier",
                    *launcher_program,
                    *verifier_program,
                    &verifier_version.to_le_bytes(),
                ],
            ),
            Self::ApprovedToken { mint } => {
                derive(coordinator_program, &[b"approved_token", *mint])
            }
            Self::Sovereign { sovereign_id } => derive(
                coordinator_program,
                &[b"sovereign", &sovereign_id.to_le_bytes()],
            ),
            Self::SovereignName {
                creator,
                normalized_name_hash,
            } => derive(
                coordinator_program,
                &[b"sovereign_name", *creator, *normalized_name_hash],
            ),
            Self::EventAuthority => derive(coordinator_program, &[b"__event_authority"]),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum EnginePda<'keys> {
    EnginePool {
        sovereign: &'keys PubkeyBytes,
    },
    BinArray {
        sovereign: &'keys PubkeyBytes,
        page_index: u32,
    },
    GorVault {
        engine_pool: &'keys PubkeyBytes,
    },
    TokenVault {
        engine_pool: &'keys PubkeyBytes,
    },
}

impl EnginePda<'_> {
    pub fn derive(&self, engine_program: &PubkeyBytes) -> Result<CanonicalPda, PdaError> {
        match self {
            Self::EnginePool { sovereign } => derive(engine_program, &[b"engine_pool", *sovereign]),
            Self::BinArray {
                sovereign,
                page_index,
            } => derive(
                engine_program,
                &[b"bin_array", *sovereign, &page_index.to_le_bytes()],
            ),
            Self::GorVault { engine_pool } => derive(engine_program, &[b"gor_vault", *engine_pool]),
            Self::TokenVault { engine_pool } => {
                derive(engine_program, &[b"token_vault", *engine_pool])
            }
        }
    }
}

pub fn associated_token_address(
    owner: &PubkeyBytes,
    mint: &PubkeyBytes,
    token_program: &PubkeyBytes,
) -> Result<CanonicalPda, PdaError> {
    if *token_program != LEGACY_TOKEN_PROGRAM.to_bytes()
        && *token_program != TOKEN_2022_PROGRAM.to_bytes()
    {
        return Err(PdaError::UnsupportedTokenProgram);
    }
    derive(
        &ASSOCIATED_TOKEN_PROGRAM.to_bytes(),
        &[owner, token_program, mint],
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn ownership_sale_fee_config_pda_is_canonical_and_separate() {
        let program = [11; 32];
        let canonical = OwnershipPda::SaleFeeConfig.derive(&program).unwrap();
        let (expected, bump) = Pubkey::find_program_address(
            &[b"ownership_sale_fee_v1"],
            &Pubkey::new_from_array(program),
        );
        assert_eq!(
            (canonical.address, canonical.bump),
            (expected.to_bytes(), bump)
        );
        assert_eq!(
            canonical.validate(&canonical.address, canonical.bump),
            Ok(())
        );
        assert_eq!(
            canonical.validate(&canonical.address, canonical.bump ^ 1),
            Err(PdaError::NonCanonicalBump)
        );
        assert_eq!(
            canonical.validate(&[0; 32], canonical.bump),
            Err(PdaError::AddressMismatch)
        );
        assert_ne!(
            canonical.address,
            OwnershipPda::SaleFeeConfig
                .derive(&[12; 32])
                .unwrap()
                .address
        );
        assert_ne!(
            canonical.address,
            CoordinatorPda::ProtocolState
                .derive(&program)
                .unwrap()
                .address
        );
        assert_ne!(
            canonical.address,
            OwnershipPda::Coordinator {
                sovereign: &[22; 32]
            }
            .derive(&program)
            .unwrap()
            .address
        );
        assert_ne!(
            canonical.address,
            OwnershipPda::Engine {
                engine_pool: &[22; 32]
            }
            .derive(&program)
            .unwrap()
            .address
        );
    }

    #[test]
    fn ownership_pdas_bind_separate_namespaces_programs_and_markets() {
        let program = [11; 32];
        let market = [22; 32];
        for (seed, prefix) in [
            (
                OwnershipPda::Coordinator { sovereign: &market },
                b"sovereign_ownership_v1".as_slice(),
            ),
            (
                OwnershipPda::Engine {
                    engine_pool: &market,
                },
                b"engine_ownership_v1".as_slice(),
            ),
        ] {
            let actual = seed.derive(&program).unwrap();
            let (expected, bump) =
                Pubkey::find_program_address(&[prefix, &market], &Pubkey::new_from_array(program));
            assert_eq!((actual.address, actual.bump), (expected.to_bytes(), bump));
            assert_eq!(actual.validate(&actual.address, actual.bump), Ok(()));
            assert_eq!(
                actual.validate(&actual.address, actual.bump ^ 1),
                Err(PdaError::NonCanonicalBump)
            );
            assert_eq!(
                actual.validate(&[0; 32], actual.bump),
                Err(PdaError::AddressMismatch)
            );
            assert_ne!(actual.address, seed.derive(&[12; 32]).unwrap().address);
        }
        let coordinator = OwnershipPda::Coordinator { sovereign: &market }
            .derive(&program)
            .unwrap();
        let engine = OwnershipPda::Engine {
            engine_pool: &market,
        }
        .derive(&program)
        .unwrap();
        assert_ne!(coordinator.address, engine.address);
        assert_ne!(
            coordinator.address,
            OwnershipPda::Coordinator {
                sovereign: &[23; 32]
            }
            .derive(&program)
            .unwrap()
            .address
        );
        assert_ne!(
            engine.address,
            OwnershipPda::Engine {
                engine_pool: &[23; 32]
            }
            .derive(&program)
            .unwrap()
            .address
        );
        assert_ne!(
            coordinator.address,
            CoordinatorPda::Sovereign { sovereign_id: 22 }
                .derive(&program)
                .unwrap()
                .address
        );
        assert_ne!(
            engine.address,
            EnginePda::EnginePool { sovereign: &market }
                .derive(&program)
                .unwrap()
                .address
        );
    }

    use super::*;
    use core::str::FromStr;

    fn assert_golden(actual: CanonicalPda, address: &str, bump: u8) {
        assert_eq!(
            actual.address,
            Pubkey::from_str(address).unwrap().to_bytes()
        );
        assert_eq!(actual.bump, bump);
    }

    #[test]
    fn all_pda_families_match_independent_web3_fixtures() {
        let program = [1; 32];
        let key = [2; 32];
        let other = [3; 32];
        for (seed, address, bump) in [
            (
                CoordinatorPda::ProtocolState,
                "FRcgGtJMX8outsiVwoep5xfmgsnK74s5tcY6WnALDnTo",
                255,
            ),
            (
                CoordinatorPda::VettedLauncher {
                    launcher_program: &key,
                },
                "4pkmek49uBHPPFrhdwfkrB437667XMpL8xczobNrhnUF",
                254,
            ),
            (
                CoordinatorPda::ApprovedToken { mint: &key },
                "89nSNjWQEff6jnJEVWx2NyC76zKNhSmZ2owSHSLhkdwk",
                255,
            ),
            (
                CoordinatorPda::SovereignName {
                    creator: &key,
                    normalized_name_hash: &other,
                },
                "59yTfx4JqgRSoien4JKydUeF1cxnpAWJju3F4osRD6LU",
                254,
            ),
            (
                CoordinatorPda::EventAuthority,
                "Dxxzy49o4ByAVfRrMCn4QR2TcKDuKyw1ezjQiWLKuzh1",
                254,
            ),
        ] {
            assert_golden(seed.derive(&program).unwrap(), address, bump);
        }
        for (seed, address, bump) in [
            (
                EnginePda::EnginePool { sovereign: &key },
                "3zi3n6jaJa1GN8D5gxR4aKr4747AWvFs8fEwG6sCWtMm",
                255,
            ),
            (
                EnginePda::GorVault { engine_pool: &key },
                "CP8idg4at6SfpkwbDuQDAsgFouniFDdGA4JyiyTbHzMT",
                254,
            ),
            (
                EnginePda::TokenVault { engine_pool: &key },
                "DGfLmZxHM3QhrP95wPs4TjdqE3EULPqqBG82GxuMxgwx",
                254,
            ),
        ] {
            assert_golden(seed.derive(&program).unwrap(), address, bump);
        }
        for (token_program, address, bump) in [
            (
                LEGACY_TOKEN_PROGRAM,
                "BKbxqhBJfLZNgac5dEUesF1V5xRZSzxDkcpQBAy4c8sw",
                254,
            ),
            (
                TOKEN_2022_PROGRAM,
                "DB2rSUqWCtYs8BwzuLqJZK1DfqQ22eeudg4LBS1X6Urh",
                255,
            ),
        ] {
            assert_golden(
                associated_token_address(&key, &other, &token_program.to_bytes()).unwrap(),
                address,
                bump,
            );
        }
    }

    #[test]
    fn numeric_seed_boundaries_match_independent_web3_fixtures() {
        let program = [1; 32];
        let key = [2; 32];
        for (sovereign_id, address, bump) in [
            (0, "84dScxFEV6ekwEw4pneoM6LmQeyJAw5k6cA4UguBJNu5", 255),
            (1, "75HDpZv7SLMQVHziXTatyv4qYVtCdBrq7PLh939PoQDU", 255),
            (
                u64::MAX,
                "8kXG3r3D6HmNyR4CcQRxN4qoyx1TykPGp5RhvCvbJND6",
                253,
            ),
            (
                0x0102_0304_0506_0708,
                "5pwwcZDjFW3tuLCNr6XzvbziAwUNYNo7vQ9Fv2M1HBR4",
                254,
            ),
        ] {
            assert_golden(
                CoordinatorPda::Sovereign { sovereign_id }
                    .derive(&program)
                    .unwrap(),
                address,
                bump,
            );
        }
        for (value, page_address, page_bump, verifier_address, verifier_bump) in [
            (
                0,
                "5LKkEP3GrW8BT5DQsuE68z6N6dGjfFLiZm3JNPQD3tPi",
                253,
                "FCz73cTnYrhR264ypUD6nPbz5SdHBuWXE5vJoYLsjyVG",
                255,
            ),
            (
                1,
                "9W4igkxMWApZGeBbTyhu6DCD9uQakqnEarFnC14NdwVz",
                254,
                "H3KvCLzdnFGdNUHBP2JG6wXgGSw726H9oKWzRxtfutpV",
                254,
            ),
            (
                u32::MAX,
                "AtmQD7FqRjiDT3VfJD4wVSgUpzkEwx1TTpoib6T4Aj5W",
                252,
                "2sz9nKS1Wb68Uc6Ljc8v66vLGArgvXepHUByDUxKYaxR",
                255,
            ),
            (
                0x0102_0304,
                "9ayAEdZ9k8hQy6E5W7sZ2kk7DvkUE6RS6ZtGuhPN4Rov",
                254,
                "F7vraNxftJo8k3gnPdrYiDT6K3Mzj5HigHPzDG8ZspQH",
                252,
            ),
        ] {
            assert_golden(
                EnginePda::BinArray {
                    sovereign: &key,
                    page_index: value,
                }
                .derive(&program)
                .unwrap(),
                page_address,
                page_bump,
            );
            assert_golden(
                CoordinatorPda::LauncherVerifier {
                    launcher_program: &key,
                    verifier_program: &[3; 32],
                    verifier_version: value,
                }
                .derive(&program)
                .unwrap(),
                verifier_address,
                verifier_bump,
            );
        }
    }

    #[test]
    fn numeric_seeds_use_exact_frozen_widths_and_byte_order() {
        let program = [1; 32];
        let key = [2; 32];
        for sovereign_id in [0, 1, u64::MAX, 0x0102_0304_0506_0708] {
            let actual = CoordinatorPda::Sovereign { sovereign_id }
                .derive(&program)
                .unwrap();
            assert_eq!(
                actual,
                derive(&program, &[b"sovereign", &sovereign_id.to_le_bytes()]).unwrap()
            );
            assert_ne!(
                actual,
                derive(
                    &program,
                    &[b"sovereign", &(sovereign_id as u32).to_le_bytes()]
                )
                .unwrap()
            );
            if sovereign_id == 0x0102_0304_0506_0708 {
                assert_ne!(
                    actual,
                    derive(&program, &[b"sovereign", &sovereign_id.to_be_bytes()]).unwrap()
                );
            }
        }
        for value in [0, 1, u32::MAX, 0x0102_0304] {
            let page = EnginePda::BinArray {
                sovereign: &key,
                page_index: value,
            }
            .derive(&program)
            .unwrap();
            assert_eq!(
                page,
                derive(&program, &[b"bin_array", &key, &value.to_le_bytes()]).unwrap()
            );
            assert_ne!(
                page,
                derive(
                    &program,
                    &[b"bin_array", &key, &u64::from(value).to_le_bytes()]
                )
                .unwrap()
            );
            let verifier = CoordinatorPda::LauncherVerifier {
                launcher_program: &key,
                verifier_program: &[3; 32],
                verifier_version: value,
            }
            .derive(&program)
            .unwrap();
            assert_eq!(
                verifier,
                derive(
                    &program,
                    &[b"launcher_verifier", &key, &[3; 32], &value.to_le_bytes()]
                )
                .unwrap()
            );
        }
    }

    #[test]
    fn token_vault_and_reward_ata_use_different_programs_and_seeds() {
        let pool = [2; 32];
        let mint = [3; 32];
        let vault = EnginePda::TokenVault { engine_pool: &pool }
            .derive(&[1; 32])
            .unwrap();
        let legacy =
            associated_token_address(&pool, &mint, &LEGACY_TOKEN_PROGRAM.to_bytes()).unwrap();
        let token_2022 =
            associated_token_address(&pool, &mint, &TOKEN_2022_PROGRAM.to_bytes()).unwrap();
        assert_ne!(vault.address, legacy.address);
        assert_ne!(legacy.address, token_2022.address);
        assert_eq!(
            legacy,
            derive(
                &ASSOCIATED_TOKEN_PROGRAM.to_bytes(),
                &[&pool, &LEGACY_TOKEN_PROGRAM.to_bytes(), &mint]
            )
            .unwrap()
        );
        assert_eq!(
            associated_token_address(&pool, &mint, &[0; 32]),
            Err(PdaError::UnsupportedTokenProgram)
        );
    }

    #[test]
    fn validation_rejects_wrong_address_and_noncanonical_bump() {
        let canonical = CoordinatorPda::ProtocolState.derive(&[1; 32]).unwrap();
        assert_eq!(
            canonical.validate(&canonical.address, canonical.bump),
            Ok(())
        );
        assert_eq!(
            canonical.validate(&[0; 32], canonical.bump),
            Err(PdaError::AddressMismatch)
        );
        assert_eq!(
            canonical.validate(&canonical.address, canonical.bump.wrapping_sub(1)),
            Err(PdaError::NonCanonicalBump)
        );
    }
}
