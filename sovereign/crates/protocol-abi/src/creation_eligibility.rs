//! Source-specific creation evidence; not a transaction, account or authorization token.

use alloc::{boxed::Box, vec::Vec};
use borsh::{io, BorshDeserialize, BorshSerialize};

use crate::{
    pda::{LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM},
    AbiError, PubkeyBytes,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum CreationEligibilitySourceV1 {
    Admin,
    Dumpster,
}

impl CreationEligibilitySourceV1 {
    pub const fn account_count(self) -> usize {
        match self {
            Self::Admin => 4,
            Self::Dumpster => 11,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct AdminCreationEvidenceV1 {
    pub authority: PubkeyBytes,
    pub approval_generation: u64,
    pub approval_slot: u64,
    pub token_policy_version: u32,
    pub mint_snapshot_hash: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct DumpsterCreationEvidenceV1 {
    pub approved_token: PubkeyBytes,
    pub approval_generation: u64,
    pub vetted_launcher: PubkeyBytes,
    pub launcher_program: PubkeyBytes,
    pub launcher_verifier: PubkeyBytes,
    pub verifier_program: PubkeyBytes,
    pub verifier_version: u32,
    pub proof_type: u16,
    pub canonical_origin_account: PubkeyBytes,
    pub migration_pool: PubkeyBytes,
    pub proof_hash: [u8; 32],
    pub graduation_evidence_hash: [u8; 32],
    pub verification_slot: u64,
    pub token_policy_version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum CreationEvidenceV1 {
    Admin(AdminCreationEvidenceV1),
    Dumpster(Box<DumpsterCreationEvidenceV1>),
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct CreationEligibilitySnapshotV1 {
    pub version: u8,
    pub mint: PubkeyBytes,
    pub token_program: PubkeyBytes,
    pub admin_decision: PubkeyBytes,
    /// Zero denotes canonical absence; otherwise the active decision's revision.
    pub admin_decision_revision: u64,
    pub evidence: CreationEvidenceV1,
}

impl CreationEligibilitySnapshotV1 {
    pub const ADMIN_LEN: usize = 190;
    pub const DUMPSTER_LEN: usize = 420;
    pub const SOURCE_OFFSET: usize = 105;

    pub fn source(&self) -> CreationEligibilitySourceV1 {
        match self.evidence {
            CreationEvidenceV1::Admin(_) => CreationEligibilitySourceV1::Admin,
            CreationEvidenceV1::Dumpster(_) => CreationEligibilitySourceV1::Dumpster,
        }
    }

    pub fn validate_encoding(&self) -> Result<(), AbiError> {
        if self.version != 1 {
            return Err(AbiError::UnsupportedVersion);
        }
        if self.mint == [0; 32]
            || self.admin_decision == [0; 32]
            || ![
                LEGACY_TOKEN_PROGRAM.to_bytes(),
                TOKEN_2022_PROGRAM.to_bytes(),
            ]
            .contains(&self.token_program)
        {
            return Err(AbiError::InvalidEncoding);
        }
        match &self.evidence {
            CreationEvidenceV1::Admin(e)
                if e.authority == [0; 32]
                    || e.approval_generation == 0
                    || e.approval_generation > self.admin_decision_revision =>
            {
                Err(AbiError::InvalidEncoding)
            }
            CreationEvidenceV1::Dumpster(e)
                if e.approval_generation == 0
                    || [
                        e.approved_token,
                        e.vetted_launcher,
                        e.launcher_program,
                        e.launcher_verifier,
                        e.verifier_program,
                        e.canonical_origin_account,
                        e.migration_pool,
                    ]
                    .contains(&[0; 32]) =>
            {
                Err(AbiError::InvalidEncoding)
            }
            _ => Ok(()),
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, AbiError> {
        self.validate_encoding()?;
        borsh::to_vec(self).map_err(|_| AbiError::InvalidEncoding)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, AbiError> {
        if ![Self::ADMIN_LEN, Self::DUMPSTER_LEN].contains(&bytes.len()) {
            return Err(AbiError::LengthMismatch);
        }
        let value = Self::try_from_slice(bytes).map_err(|_| AbiError::InvalidEncoding)?;
        value.validate_encoding()?;
        Ok(value)
    }
}

/// Fixed-width storage for either source; unused Admin bytes must be zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixedCreationEligibilityV1(CreationEligibilitySnapshotV1);

impl FixedCreationEligibilityV1 {
    pub const LEN: usize = CreationEligibilitySnapshotV1::DUMPSTER_LEN;

    pub fn new(snapshot: CreationEligibilitySnapshotV1) -> Result<Self, AbiError> {
        snapshot.validate_encoding()?;
        Ok(Self(snapshot))
    }

    pub fn snapshot(&self) -> &CreationEligibilitySnapshotV1 {
        &self.0
    }
}

fn invalid_fixed_evidence() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "noncanonical creation eligibility",
    )
}

impl BorshSerialize for FixedCreationEligibilityV1 {
    fn serialize<Writer: io::Write>(&self, writer: &mut Writer) -> io::Result<()> {
        self.0
            .validate_encoding()
            .map_err(|_| invalid_fixed_evidence())?;
        self.0.serialize(writer)?;
        if self.0.source() == CreationEligibilitySourceV1::Admin {
            writer.write_all(&[0; Self::LEN - CreationEligibilitySnapshotV1::ADMIN_LEN])?;
        }
        Ok(())
    }
}

impl BorshDeserialize for FixedCreationEligibilityV1 {
    fn deserialize_reader<Reader: io::Read>(reader: &mut Reader) -> io::Result<Self> {
        let mut bytes = [0; Self::LEN];
        reader.read_exact(&mut bytes)?;
        let length = match bytes[CreationEligibilitySnapshotV1::SOURCE_OFFSET] {
            0 => CreationEligibilitySnapshotV1::ADMIN_LEN,
            1 => CreationEligibilitySnapshotV1::DUMPSTER_LEN,
            _ => return Err(invalid_fixed_evidence()),
        };
        if bytes[length..].iter().any(|byte| *byte != 0) {
            return Err(invalid_fixed_evidence());
        }
        let snapshot = CreationEligibilitySnapshotV1::decode(&bytes[..length])
            .map_err(|_| invalid_fixed_evidence())?;
        Ok(Self(snapshot))
    }
}

#[cfg(test)]
mod storage_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_snapshots_roundtrip_with_distinct_exact_shapes() {
        for counter in [1, 2, u64::MAX] {
            for evidence in [
                CreationEvidenceV1::Admin(AdminCreationEvidenceV1 {
                    authority: [1; 32],
                    approval_generation: counter,
                    approval_slot: u64::MAX,
                    token_policy_version: u32::MAX,
                    mint_snapshot_hash: [2; 32],
                }),
                CreationEvidenceV1::Dumpster(Box::new(DumpsterCreationEvidenceV1 {
                    approved_token: [3; 32],
                    approval_generation: counter,
                    vetted_launcher: [4; 32],
                    launcher_program: [5; 32],
                    launcher_verifier: [6; 32],
                    verifier_program: [7; 32],
                    verifier_version: 1,
                    proof_type: 1,
                    canonical_origin_account: [8; 32],
                    migration_pool: [9; 32],
                    proof_hash: [10; 32],
                    graduation_evidence_hash: [11; 32],
                    verification_slot: u64::MAX,
                    token_policy_version: u32::MAX,
                })),
            ] {
                let snapshot = CreationEligibilitySnapshotV1 {
                    version: 1,
                    mint: [12; 32],
                    token_program: TOKEN_2022_PROGRAM.to_bytes(),
                    admin_decision: [13; 32],
                    admin_decision_revision: counter,
                    evidence,
                };
                let bytes = snapshot.encode().unwrap();
                assert_eq!(
                    bytes.len(),
                    match snapshot.source() {
                        CreationEligibilitySourceV1::Admin =>
                            CreationEligibilitySnapshotV1::ADMIN_LEN,
                        CreationEligibilitySourceV1::Dumpster =>
                            CreationEligibilitySnapshotV1::DUMPSTER_LEN,
                    }
                );
                assert_eq!(
                    CreationEligibilitySnapshotV1::decode(&bytes).unwrap(),
                    snapshot
                );
                for end in 0..bytes.len() {
                    assert!(CreationEligibilitySnapshotV1::decode(&bytes[..end]).is_err());
                }
                let mut extra = bytes.clone();
                extra.push(0);
                assert!(CreationEligibilitySnapshotV1::decode(&extra).is_err());
                for tag in 2..=u8::MAX {
                    let mut bad = bytes.clone();
                    bad[105] = tag;
                    assert!(CreationEligibilitySnapshotV1::decode(&bad).is_err());
                }
                let mut swapped = bytes.clone();
                swapped[105] ^= 1;
                assert!(CreationEligibilitySnapshotV1::decode(&swapped).is_err());
                let mut bad = snapshot.clone();
                bad.version = 2;
                assert_eq!(bad.encode(), Err(AbiError::UnsupportedVersion));
                bad = snapshot.clone();
                bad.admin_decision_revision = 0;
                assert_eq!(
                    bad.encode().is_ok(),
                    snapshot.source() == CreationEligibilitySourceV1::Dumpster
                );
                bad.mint = [0; 32];
                assert!(bad.encode().is_err());
            }
        }
    }
}
