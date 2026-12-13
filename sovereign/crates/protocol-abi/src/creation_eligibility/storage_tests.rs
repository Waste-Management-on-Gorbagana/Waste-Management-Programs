use super::*;
use crate::{
    accounts::{Lifecycle, Sovereign, SovereignV2, SovereignV3},
    decode_account, discriminator, encode_account,
    events::{SovereignEligibilityCreatedV1, SovereignInventoryFeePolicyCreatedV1},
    fee_policy::InventoryFeePolicyV1,
    AccountLayout, AccountView,
};

fn evidence(admin: bool) -> FixedCreationEligibilityV1 {
    FixedCreationEligibilityV1::new(CreationEligibilitySnapshotV1 {
        version: 1,
        mint: [7; 32],
        token_program: TOKEN_2022_PROGRAM.to_bytes(),
        admin_decision: [8; 32],
        admin_decision_revision: if admin { 2 } else { 0 },
        evidence: if admin {
            CreationEvidenceV1::Admin(AdminCreationEvidenceV1 {
                authority: [9; 32],
                approval_generation: 1,
                approval_slot: 3,
                token_policy_version: 4,
                mint_snapshot_hash: [10; 32],
            })
        } else {
            CreationEvidenceV1::Dumpster(Box::new(DumpsterCreationEvidenceV1 {
                approved_token: [11; 32],
                approval_generation: 1,
                vetted_launcher: [12; 32],
                launcher_program: [13; 32],
                launcher_verifier: [14; 32],
                verifier_program: [15; 32],
                verifier_version: 1,
                proof_type: 1,
                canonical_origin_account: [16; 32],
                migration_pool: [17; 32],
                proof_hash: [18; 32],
                graduation_evidence_hash: [19; 32],
                verification_slot: 20,
                token_policy_version: 4,
            }))
        },
    })
    .unwrap()
}

fn decode<T: AccountLayout>(data: &[u8]) -> Result<T, AbiError> {
    decode_account(
        AccountView {
            address: &[21; 32],
            owner: &[6; 32],
            data,
        },
        &[21; 32],
        &[6; 32],
    )
}

fn sovereign(admin: bool) -> SovereignV3 {
    let mut bytes = alloc::vec![0; SovereignV3::LEN];
    bytes[..8].copy_from_slice(&discriminator("account", SovereignV3::NAME));
    bytes[8] = SovereignV3::VERSION;
    bytes[320..352].copy_from_slice(&[7; 32]);
    bytes[352..384].copy_from_slice(&TOKEN_2022_PROGRAM.to_bytes());
    bytes[384..804].copy_from_slice(&borsh::to_vec(&evidence(admin)).unwrap());
    bytes[972..980].copy_from_slice(&1000u64.to_le_bytes());
    bytes[980..1080].copy_from_slice(
        &borsh::to_vec(&InventoryFeePolicyV1::creation_default(1000).unwrap()).unwrap(),
    );
    decode(&bytes).unwrap()
}

fn event(admin: bool) -> SovereignEligibilityCreatedV1 {
    let mut bytes = alloc::vec![0; SovereignEligibilityCreatedV1::STRUCT_LEN];
    bytes[0] = SovereignEligibilityCreatedV1::VERSION;
    bytes[427..459].copy_from_slice(&[7; 32]);
    bytes[459..491].copy_from_slice(&TOKEN_2022_PROGRAM.to_bytes());
    bytes[492..912].copy_from_slice(&borsh::to_vec(&evidence(admin)).unwrap());
    bytes[936..944].copy_from_slice(&1000u64.to_le_bytes());
    bytes[1018..1118].copy_from_slice(
        &borsh::to_vec(&InventoryFeePolicyV1::creation_default(1000).unwrap()).unwrap(),
    );
    SovereignEligibilityCreatedV1::try_from_slice(&bytes).unwrap()
}

#[test]
fn fixed_evidence_has_one_width_and_rejects_noncanonical_padding() {
    assert_eq!(FixedCreationEligibilityV1::LEN, 420);
    for admin in [false, true] {
        let value = evidence(admin);
        let bytes = borsh::to_vec(&value).unwrap();
        assert_eq!(bytes.len(), 420);
        assert_eq!(
            FixedCreationEligibilityV1::try_from_slice(&bytes).unwrap(),
            value
        );
        let unpadded = value.snapshot().encode().unwrap();
        assert_eq!(&bytes[..unpadded.len()], unpadded);
        for end in 0..bytes.len() {
            assert!(FixedCreationEligibilityV1::try_from_slice(&bytes[..end]).is_err());
        }
        let mut extra = bytes.clone();
        extra.push(0);
        assert!(FixedCreationEligibilityV1::try_from_slice(&extra).is_err());
        for index in unpadded.len()..bytes.len() {
            for bit in 0..8 {
                let mut bad = bytes.clone();
                bad[index] ^= 1 << bit;
                assert!(FixedCreationEligibilityV1::try_from_slice(&bad).is_err());
            }
        }
        for tag in 2..=u8::MAX {
            let mut bad = bytes.clone();
            bad[CreationEligibilitySnapshotV1::SOURCE_OFFSET] = tag;
            assert!(FixedCreationEligibilityV1::try_from_slice(&bad).is_err());
        }
    }
}

#[test]
fn sovereign_v3_preserves_eligibility_across_lifecycle_states() {
    assert_eq!(SovereignV3::LEN, 1234);
    assert_eq!(SovereignV3::VERSION, 3);
    for admin in [false, true] {
        let mut value = sovereign(admin);
        let initial = value.eligibility.clone();
        for lifecycle in [Lifecycle::Open, Lifecycle::Paused, Lifecycle::Closed] {
            value.lifecycle = lifecycle;
            value.event_sequence = u64::MAX;
            let bytes = encode_account(&value).unwrap();
            assert_eq!(bytes.len(), 1234);
            assert_eq!(decode::<SovereignV3>(&bytes).unwrap(), value);
            assert_eq!(value.eligibility, initial);
            assert_eq!(&bytes[384..804], borsh::to_vec(&initial).unwrap());
        }
        let bytes = encode_account(&value).unwrap();
        for end in 0..bytes.len() {
            assert!(decode::<SovereignV3>(&bytes[..end]).is_err());
        }
        let mut extra = bytes.clone();
        extra.push(0);
        assert!(decode::<SovereignV3>(&extra).is_err());
        for offset in [
            0,
            8,
            384,
            384 + CreationEligibilitySnapshotV1::SOURCE_OFFSET,
        ] {
            let mut bad = bytes.clone();
            bad[offset] = 255;
            assert!(decode::<SovereignV3>(&bad).is_err());
        }
        for offset in [320, 352, 972] {
            let mut bad = bytes.clone();
            bad[offset] ^= 1;
            assert!(decode::<SovereignV3>(&bad).is_err());
        }
        value.token_mint[0] ^= 1;
        assert!(encode_account(&value).is_err());
    }
}

#[test]
fn old_record_layouts_stay_distinct_and_byte_compatible() {
    let v3 = encode_account(&sovereign(true)).unwrap();
    let mut v2 = v3[..384].to_vec();
    v2.extend_from_slice(&[30; 96]);
    v2.extend_from_slice(&v3[804..]);
    v2[..8].copy_from_slice(&discriminator("account", SovereignV2::NAME));
    v2[8] = 2;
    let old = decode::<SovereignV2>(&v2).unwrap();
    assert_eq!(v2.len(), 910);
    assert_eq!(encode_account(&old).unwrap(), v2);
    assert_eq!(old.approved_token, [30; 32]);
    assert_eq!(old.vetted_launcher, [30; 32]);
    assert_eq!(old.launcher_verifier, [30; 32]);
    let mut v1 = v2[..656].to_vec();
    v1.extend_from_slice(&10u16.to_le_bytes());
    v1.extend_from_slice(&v2[756..]);
    v1[..8].copy_from_slice(&discriminator("account", Sovereign::NAME));
    v1[8] = 1;
    assert_eq!(v1.len(), 812);
    assert_eq!(
        encode_account(&decode::<Sovereign>(&v1).unwrap()).unwrap(),
        v1
    );
    assert!(decode::<SovereignV3>(&v1).is_err());
    assert!(decode::<SovereignV3>(&v2).is_err());
    assert!(decode::<SovereignV2>(&v3).is_err());
    assert!(decode::<Sovereign>(&v3).is_err());
}

#[test]
fn creation_event_has_exact_new_frame_and_checks_evidence_binding() {
    assert_eq!(SovereignEligibilityCreatedV1::STRUCT_LEN, 1281);
    for admin in [false, true] {
        let value = event(admin);
        let bytes = value.encode().unwrap();
        let cpi = value.encode_cpi().unwrap();
        assert_eq!(bytes.len(), 1289);
        assert_eq!(cpi.len(), 1297);
        assert_eq!(
            SovereignEligibilityCreatedV1::decode(&bytes).unwrap(),
            value
        );
        assert_eq!(
            SovereignEligibilityCreatedV1::decode_cpi(&cpi).unwrap(),
            value
        );
        assert!(SovereignInventoryFeePolicyCreatedV1::decode(&bytes).is_err());
        assert!(SovereignInventoryFeePolicyCreatedV1::decode_cpi(&cpi).is_err());
        for end in 0..cpi.len() {
            assert!(SovereignEligibilityCreatedV1::decode_cpi(&cpi[..end]).is_err());
        }
        for offset in [
            0,
            8,
            16,
            16 + 492,
            16 + 492 + CreationEligibilitySnapshotV1::SOURCE_OFFSET,
        ] {
            let mut bad = cpi.clone();
            bad[offset] = 255;
            assert!(SovereignEligibilityCreatedV1::decode_cpi(&bad).is_err());
        }
        for offset in [16 + 427, 16 + 459, 16 + 936] {
            let mut bad = cpi.clone();
            bad[offset] ^= 1;
            assert!(SovereignEligibilityCreatedV1::decode_cpi(&bad).is_err());
        }
        let mut bad = value.clone();
        bad.token_program = LEGACY_TOKEN_PROGRAM.to_bytes();
        assert!(bad.encode().is_err());
        assert!(bad.encode_cpi().is_err());
        let mut extra = cpi.clone();
        extra.push(0);
        assert!(SovereignEligibilityCreatedV1::decode_cpi(&extra).is_err());
    }
}
