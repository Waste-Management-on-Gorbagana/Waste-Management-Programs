//! Read-only dual-source eligibility used by fixture creation; production routing is disabled.

use alloc::boxed::Box;
use solana_account_info::AccountInfo;
use solana_pubkey::Pubkey;
use sovereign_protocol_abi::{
    accounts::{LauncherVerifier, ProtocolState},
    creation_eligibility::{
        AdminCreationEvidenceV1, CreationEligibilitySnapshotV1, CreationEligibilitySourceV1,
        CreationEvidenceV1, DumpsterCreationEvidenceV1,
    },
    dumpster as dumpster_adapter,
    errors::CoordinatorError,
};

use crate::{
    admin_eligibility::{check_creation_gate, protocol_state},
    creation_approval::{load_creation_approval, CreationApprovalAccounts},
    decode_runtime_account,
    dispatch::ProgramIds,
    mint::ValidatedMint,
    RuntimeError,
};

#[derive(Debug, Clone, PartialEq)]
#[must_use = "Read-only eligibility does not allocate, transfer, authorize a later commit or bypass legacy routing"]
pub struct EligibleCreationTokenV1 {
    protocol: ProtocolState,
    mint: ValidatedMint,
    snapshot: CreationEligibilitySnapshotV1,
}

impl EligibleCreationTokenV1 {
    pub fn protocol(&self) -> &ProtocolState {
        &self.protocol
    }
    pub fn mint(&self) -> &ValidatedMint {
        &self.mint
    }
    pub fn snapshot(&self) -> &CreationEligibilitySnapshotV1 {
        &self.snapshot
    }
}

pub fn load_creation_eligibility_v1(
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    source: CreationEligibilitySourceV1,
) -> Result<EligibleCreationTokenV1, RuntimeError> {
    crate::dispatch::validate_creation_fixture_ids(ids)?;
    load_creation_eligibility_checked(
        ids,
        accounts,
        source,
        dumpster_adapter::FIXTURE_VERIFIER,
        dumpster_adapter::policy_hash,
    )
}

/// Read-only production eligibility; callers must supply the program's pinned core IDs.
/// This does not authorize creation or enable any instruction route.
#[cfg(feature = "production-eligibility")]
pub fn load_production_creation_eligibility_v1(
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    source: CreationEligibilitySourceV1,
) -> Result<EligibleCreationTokenV1, RuntimeError> {
    let verifier = validate_production_ids(ids)?;
    load_creation_eligibility_checked(
        ids,
        accounts,
        source,
        verifier,
        dumpster_adapter::production_policy_hash,
    )
}

#[cfg(feature = "production-eligibility")]
pub(crate) fn validate_production_ids(ids: &ProgramIds) -> Result<Pubkey, RuntimeError> {
    let verifier = Pubkey::from_str_const(env!("SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID"));
    let disposable = [
        Pubkey::new_from_array([5; 32]),
        Pubkey::new_from_array([6; 32]),
        dumpster_adapter::FIXTURE_VERIFIER,
    ];
    if ids.coordinator == Pubkey::default()
        || ids.engine == Pubkey::default()
        || ids.coordinator == ids.engine
        || verifier == ids.coordinator
        || verifier == ids.engine
        || [ids.coordinator, ids.engine, verifier]
            .iter()
            .any(|id| disposable.contains(id))
    {
        return Err(RuntimeError::WrongProgram);
    }
    #[cfg(feature = "production-registry")]
    if ids.coordinator != Pubkey::from_str_const(env!("SOVEREIGN_COORDINATOR_PROGRAM_ID"))
        || ids.engine != Pubkey::from_str_const(env!("SOVEREIGN_ENGINE_PROGRAM_ID"))
    {
        return Err(RuntimeError::WrongProgram);
    }
    Ok(verifier)
}

fn load_creation_eligibility_checked(
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    source: CreationEligibilitySourceV1,
    expected_verifier: Pubkey,
    expected_policy_hash: fn(&[u8; 32]) -> [u8; 32],
) -> Result<EligibleCreationTokenV1, RuntimeError> {
    if accounts.len() != source.account_count() {
        return Err(RuntimeError::Metas(
            sovereign_protocol_abi::account_metas::MetaError::AccountCount,
        ));
    }
    for (role, account) in accounts.iter().enumerate() {
        if account.is_signer
            || account.is_writable != (role == 0)
            || account.executable != (role == 2 || role == 9)
            || accounts[..role]
                .iter()
                .any(|other| other.key == account.key)
        {
            return Err(RuntimeError::AccountRelationship);
        }
    }
    let coordinator = &ids.coordinator;
    let protocol = protocol_state(coordinator, &accounts[0])?;
    let decision =
        check_creation_gate(coordinator, accounts[1].key, accounts[2].key, &accounts[3])?;
    if protocol.globally_paused {
        return Err(RuntimeError::Coordinator(CoordinatorError::ProtocolPaused));
    }
    let mint = crate::mint::load_policy_mint(&protocol, &accounts[1], accounts[2].key)?;
    let revision = decision.as_ref().map_or(0, |r| r.revision);
    let evidence = match source {
        CreationEligibilitySourceV1::Admin => {
            let record = decision.ok_or(RuntimeError::Coordinator(
                CoordinatorError::TokenNotApproved,
            ))?;
            if mint.base.decimals != record.token_decimals {
                return Err(RuntimeError::AccountRelationship);
            }
            CreationEvidenceV1::Admin(AdminCreationEvidenceV1 {
                authority: record.authority,
                approval_generation: record.approval_generation,
                approval_slot: record.approval_slot,
                token_policy_version: record.token_policy_version,
                mint_snapshot_hash: record.mint_snapshot_hash,
            })
        }
        CreationEligibilitySourceV1::Dumpster => {
            let approval = load_creation_approval(
                coordinator,
                accounts[1].key,
                accounts[2].key,
                CreationApprovalAccounts {
                    approved_token: &accounts[4],
                    vetted_launcher: &accounts[5],
                    launcher_verifier: &accounts[6],
                },
            )?;
            if approval.launcher_program != dumpster_graduation::LAUNCHER.to_bytes()
                || approval.verifier_program != expected_verifier.to_bytes()
                || approval.verifier_version != dumpster_adapter::VERSION
                || approval.proof_type != dumpster_adapter::PROOF_TYPE
                || accounts[9].key.to_bytes() != approval.verifier_program
                || mint.base.decimals != approval.token_decimals
            {
                return Err(RuntimeError::Coordinator(
                    CoordinatorError::ProofIdentityMismatch,
                ));
            }
            let verifier: LauncherVerifier =
                decode_runtime_account(&accounts[6], accounts[6].key, coordinator)?;
            if verifier.approval_metadata_hash
                != expected_policy_hash(&dumpster_graduation::policy_hash())
                || verifier.supported_loader != 0
                || verifier.program_data_address != accounts[10].key.to_bytes()
            {
                return Err(RuntimeError::Coordinator(
                    CoordinatorError::ProofIdentityMismatch,
                ));
            }
            crate::initialization::validate_immutable_core(&accounts[9], &accounts[10])?;
            let graduation = dumpster_graduation::verify(&accounts[1], &accounts[7], &accounts[8])
                .map_err(RuntimeError::Program)?;
            if approval.canonical_origin_account != graduation.curve().to_bytes() {
                return Err(RuntimeError::Coordinator(
                    CoordinatorError::ProofIdentityMismatch,
                ));
            }
            CreationEvidenceV1::Dumpster(Box::new(DumpsterCreationEvidenceV1 {
                approved_token: accounts[4].key.to_bytes(),
                approval_generation: approval.approval_generation,
                vetted_launcher: approval.vetted_launcher,
                launcher_program: approval.launcher_program,
                launcher_verifier: approval.launcher_verifier,
                verifier_program: approval.verifier_program,
                verifier_version: approval.verifier_version,
                proof_type: approval.proof_type,
                canonical_origin_account: approval.canonical_origin_account,
                migration_pool: graduation.pool().to_bytes(),
                proof_hash: approval.proof_hash,
                graduation_evidence_hash: graduation.evidence_hash(),
                verification_slot: approval.verification_slot,
                token_policy_version: approval.token_policy_version,
            }))
        }
    };
    let snapshot = CreationEligibilitySnapshotV1 {
        version: 1,
        mint: accounts[1].key.to_bytes(),
        token_program: accounts[2].key.to_bytes(),
        admin_decision: accounts[3].key.to_bytes(),
        admin_decision_revision: revision,
        evidence,
    };
    snapshot.validate_encoding().map_err(RuntimeError::Abi)?;
    Ok(EligibleCreationTokenV1 {
        protocol,
        mint,
        snapshot,
    })
}

#[cfg(test)]
pub(crate) mod tests;
