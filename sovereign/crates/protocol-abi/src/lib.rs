#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::vec::Vec;
use borsh::{BorshDeserialize, BorshSerialize};
#[cfg(test)]
use sha2::{Digest, Sha256};

pub mod account_metas;
pub mod accounts;
pub mod admin_approval;
pub mod business_cleanup;
pub mod business_settlement;
pub mod creation_eligibility;
pub mod dumpster;
pub mod errors;
pub mod events;
pub mod fee_policy;
pub mod image_uri;
pub mod instructions;
pub mod names;
pub mod pda;
pub mod primitives;
pub mod privileges;
pub mod return_data;

pub type PubkeyBytes = [u8; 32];
pub const ACCOUNT_VERSION: u8 = 1;
pub const DISCRIMINATOR_LEN: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbiError {
    AddressMismatch,
    OwnerMismatch,
    LengthMismatch,
    DiscriminatorMismatch,
    UnsupportedVersion,
    InvalidEncoding,
}

pub fn discriminator(namespace: &str, name: &str) -> [u8; DISCRIMINATOR_LEN] {
    if namespace == "account" && name == "BinArray" {
        return [0x5c, 0x8e, 0x5c, 0xdc, 0x05, 0x94, 0x46, 0xb5];
    }
    if namespace == "account" && name == "EngineOwnershipV1" {
        return [0xd7, 0xc0, 0xaf, 0x14, 0x81, 0x4a, 0xe9, 0x2d];
    }
    if namespace == "global" && name == "create_sovereign_inventory_fee_policy_v1" {
        return [0xaa, 0xc2, 0x52, 0x34, 0x1c, 0x33, 0xde, 0xc1];
    }
    if namespace == "event" && name == "SovereignInventoryFeePolicyCreatedV1" {
        return [0x47, 0xfd, 0x42, 0xe7, 0x6a, 0xb5, 0xfc, 0xe5];
    }
    let digest = solana_sha256_hasher::hashv(&[namespace.as_bytes(), b":", name.as_bytes()]);
    let mut result = [0; DISCRIMINATOR_LEN];
    result.copy_from_slice(&digest.as_ref()[..DISCRIMINATOR_LEN]);
    result
}

mod sealed {
    pub trait Sealed {}
}

pub trait AccountLayout: sealed::Sealed + BorshSerialize + BorshDeserialize {
    const NAME: &'static str;
    const LEN: usize;
    const VERSION: u8 = ACCOUNT_VERSION;
    const VERSION_OFFSET: usize = DISCRIMINATOR_LEN;

    fn validate_encoding(&self) -> Result<(), AbiError> {
        Ok(())
    }
}

pub struct AccountView<'data> {
    pub address: &'data PubkeyBytes,
    pub owner: &'data PubkeyBytes,
    pub data: &'data [u8],
}

pub fn decode_account<Account: AccountLayout>(
    view: AccountView<'_>,
    expected_address: &PubkeyBytes,
    expected_owner: &PubkeyBytes,
) -> Result<Account, AbiError> {
    validate_account_view::<Account>(&view, expected_address, expected_owner)?;
    let account = Account::try_from_slice(&view.data[DISCRIMINATOR_LEN..])
        .map_err(|_| AbiError::InvalidEncoding)?;
    account.validate_encoding()?;
    Ok(account)
}

fn validate_account_view<Account: AccountLayout>(
    view: &AccountView<'_>,
    expected_address: &PubkeyBytes,
    expected_owner: &PubkeyBytes,
) -> Result<(), AbiError> {
    if view.address != expected_address {
        return Err(AbiError::AddressMismatch);
    }
    if view.owner != expected_owner {
        return Err(AbiError::OwnerMismatch);
    }
    if view.data.len() != Account::LEN {
        return Err(AbiError::LengthMismatch);
    }
    if view.data[..DISCRIMINATOR_LEN] != discriminator("account", Account::NAME) {
        return Err(AbiError::DiscriminatorMismatch);
    }
    if view.data[Account::VERSION_OFFSET] != Account::VERSION {
        return Err(AbiError::UnsupportedVersion);
    }
    Ok(())
}

#[derive(Debug)]
pub struct BinArrayView<'data> {
    pub sovereign: PubkeyBytes,
    pub engine_pool: PubkeyBytes,
    pub rent_refund_recipient: PubkeyBytes,
    pub page_index: u32,
    pub initialized_bins: u16,
    pub account_version: u8,
    pub bump: u8,
    bins: &'data [u8],
}

impl BinArrayView<'_> {
    pub fn bins_match(&self, expected: &[accounts::Bin; 128]) -> bool {
        self.bins.len() == expected.len() * 24
            && self
                .bins
                .chunks_exact(24)
                .zip(expected)
                .all(|(bytes, bin)| {
                    bytes[..8] == bin.original_capacity.to_le_bytes()
                        && bytes[8..16] == bin.tokens_remaining.to_le_bytes()
                        && bytes[16..24] == bin.gor_locked.to_le_bytes()
                })
    }

    pub fn bin(&self, index: usize) -> Option<accounts::Bin> {
        self.bins
            .chunks_exact(24)
            .nth(index)
            .and_then(|data| accounts::Bin::try_from_slice(data).ok())
    }
}

pub fn decode_bin_array_view<'data>(
    view: AccountView<'data>,
    expected_address: &PubkeyBytes,
    expected_owner: &PubkeyBytes,
) -> Result<BinArrayView<'data>, AbiError> {
    validate_account_view::<accounts::BinArray>(&view, expected_address, expected_owner)?;
    let mut data = &view.data[DISCRIMINATOR_LEN..];
    let (
        sovereign,
        engine_pool,
        rent_refund_recipient,
        page_index,
        initialized_bins,
        account_version,
        bump,
    ): (PubkeyBytes, PubkeyBytes, PubkeyBytes, u32, u16, u8, u8) =
        BorshDeserialize::deserialize(&mut data).map_err(|_| AbiError::InvalidEncoding)?;
    Ok(BinArrayView {
        sovereign,
        engine_pool,
        rent_refund_recipient,
        page_index,
        initialized_bins,
        account_version,
        bump,
        bins: data,
    })
}

#[derive(Debug)]
pub struct BinArrayBuffer {
    data: Vec<u8>,
    bin_offset: usize,
    page_index: u32,
}

impl BinArrayBuffer {
    pub fn page_index(&self) -> u32 {
        self.page_index
    }

    pub fn bin(&self, index: usize) -> Option<accounts::Bin> {
        self.data[self.bin_offset..]
            .chunks_exact(24)
            .nth(index)
            .and_then(|data| accounts::Bin::try_from_slice(data).ok())
    }

    pub fn set_bin(&mut self, index: usize, bin: &accounts::Bin) -> Result<(), AbiError> {
        let mut bytes = self.data[self.bin_offset..]
            .chunks_exact_mut(24)
            .nth(index)
            .ok_or(AbiError::InvalidEncoding)?;
        bin.serialize(&mut bytes)
            .map_err(|_| AbiError::InvalidEncoding)
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.data
    }
}

pub fn decode_bin_array_buffer(
    view: AccountView<'_>,
    expected_address: &PubkeyBytes,
    expected_owner: &PubkeyBytes,
) -> Result<BinArrayBuffer, AbiError> {
    let data = view.data;
    let page = decode_bin_array_view(view, expected_address, expected_owner)?;
    Ok(BinArrayBuffer {
        data: data.to_vec(),
        bin_offset: data.len() - page.bins.len(),
        page_index: page.page_index,
    })
}

pub fn encode_account<Account: AccountLayout>(account: &Account) -> Result<Vec<u8>, AbiError> {
    account.validate_encoding()?;
    let mut data = Vec::with_capacity(Account::LEN);
    data.extend_from_slice(&discriminator("account", Account::NAME));
    account
        .serialize(&mut data)
        .map_err(|_| AbiError::InvalidEncoding)?;
    if data.len() != Account::LEN {
        return Err(AbiError::LengthMismatch);
    }
    if data[Account::VERSION_OFFSET] != Account::VERSION {
        return Err(AbiError::UnsupportedVersion);
    }
    Ok(data)
}

pub fn encode_account_into<Account: AccountLayout>(
    account: &Account,
    data: &mut [u8],
) -> Result<(), AbiError> {
    account.validate_encoding()?;
    if data.len() != Account::LEN {
        return Err(AbiError::LengthMismatch);
    }
    data[..DISCRIMINATOR_LEN].copy_from_slice(&discriminator("account", Account::NAME));
    let mut remaining = &mut data[DISCRIMINATOR_LEN..];
    account
        .serialize(&mut remaining)
        .map_err(|_| AbiError::InvalidEncoding)?;
    if !remaining.is_empty() {
        return Err(AbiError::LengthMismatch);
    }
    if data[Account::VERSION_OFFSET] != Account::VERSION {
        return Err(AbiError::UnsupportedVersion);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use accounts::*;

    fn fixture<Account: AccountLayout>() -> Vec<u8> {
        let mut data = alloc::vec![0; Account::LEN];
        data[..8].copy_from_slice(&discriminator("account", Account::NAME));
        data[Account::VERSION_OFFSET] = ACCOUNT_VERSION;
        data
    }

    fn decode<Account: AccountLayout>(data: &[u8]) -> Result<Account, AbiError> {
        decode_account(
            AccountView {
                address: &[1; 32],
                owner: &[2; 32],
                data,
            },
            &[1; 32],
            &[2; 32],
        )
    }

    fn round_trip<Account: AccountLayout>() {
        let data = fixture::<Account>();
        let decoded = decode::<Account>(&data).unwrap();
        assert_eq!(encode_account(&decoded).unwrap(), data);
        let mut storage = alloc::vec![0x5a; Account::LEN + 2];
        encode_account_into(&decoded, &mut storage[1..Account::LEN + 1]).unwrap();
        assert_eq!(&storage[1..Account::LEN + 1], data.as_slice());
        assert_eq!(storage[0], 0x5a);
        assert_eq!(storage[Account::LEN + 1], 0x5a);
        for length in [Account::LEN - 1, Account::LEN + 1] {
            assert_eq!(
                encode_account_into(&decoded, &mut storage[..length]),
                Err(AbiError::LengthMismatch)
            );
        }
        assert_eq!(
            decode::<Account>(&data[..data.len() - 1]).err(),
            Some(AbiError::LengthMismatch)
        );
        let mut trailing = data.clone();
        trailing.push(0);
        assert_eq!(
            decode::<Account>(&trailing).err(),
            Some(AbiError::LengthMismatch)
        );
    }

    #[test]
    fn engine_account_lengths_round_trip_exactly() {
        round_trip::<EnginePool>();
        round_trip::<BinArray>();
        round_trip::<GorVault>();
        assert_eq!(core::mem::size_of::<accounts::Bin>(), 24);
        assert_eq!(core::mem::size_of::<BinArray>(), 3_176);
        assert_eq!(core::mem::offset_of!(BinArray, bins), 104);
        assert_eq!(BinArray::VERSION_OFFSET, 110);
    }

    #[test]
    fn borrowed_bin_array_matches_owned_decoder_and_rejections() {
        let mut data = fixture::<BinArray>();
        for (index, byte) in data[DISCRIMINATOR_LEN..].iter_mut().enumerate() {
            *byte = index.wrapping_mul(37) as u8;
        }
        data[BinArray::VERSION_OFFSET] = ACCOUNT_VERSION;
        let owned = decode::<BinArray>(&data).unwrap();
        let borrowed = decode_bin_array_view(
            AccountView {
                address: &[1; 32],
                owner: &[2; 32],
                data: &data,
            },
            &[1; 32],
            &[2; 32],
        )
        .unwrap();
        assert_eq!(borrowed.sovereign, owned.sovereign);
        assert_eq!(borrowed.engine_pool, owned.engine_pool);
        assert_eq!(borrowed.rent_refund_recipient, owned.rent_refund_recipient);
        assert_eq!(borrowed.page_index, owned.page_index);
        assert_eq!(borrowed.initialized_bins, owned.initialized_bins);
        assert_eq!(borrowed.account_version, owned.account_version);
        assert_eq!(borrowed.bump, owned.bump);
        for (index, bin) in owned.bins.iter().enumerate() {
            assert_eq!(borrowed.bin(index).as_ref(), Some(bin));
        }
        assert_eq!(borrowed.bin(128), None);
        assert_eq!(borrowed.bin(usize::MAX), None);
        assert!(core::mem::size_of::<BinArrayView<'_>>() < 256);
        assert!(borrowed.bins_match(&owned.bins));
        let mut changed = data.clone();
        for offset in (BinArray::LEN - 128 * 24)..BinArray::LEN {
            changed[offset] ^= 1;
            let mutated = decode_bin_array_view(
                AccountView {
                    address: &[1; 32],
                    owner: &[2; 32],
                    data: &changed,
                },
                &[1; 32],
                &[2; 32],
            )
            .unwrap();
            assert!(!mutated.bins_match(&owned.bins), "bin byte {offset}");
            changed[offset] ^= 1;
        }

        for invalid in 0..6 {
            let mut changed = data.clone();
            let mut address = [1; 32];
            let mut owner = [2; 32];
            match invalid {
                0 => address = [3; 32],
                1 => owner = [3; 32],
                2 => {
                    changed.pop();
                }
                3 => changed.push(0),
                4 => changed[0] ^= 1,
                5 => changed[BinArray::VERSION_OFFSET] = 0,
                _ => unreachable!(),
            }
            let view = || AccountView {
                address: &address,
                owner: &owner,
                data: &changed,
            };
            let expected = decode_account::<BinArray>(view(), &[1; 32], &[2; 32]).unwrap_err();
            assert_eq!(
                decode_bin_array_view(view(), &[1; 32], &[2; 32]).unwrap_err(),
                expected
            );
        }
    }

    #[test]
    fn bin_array_buffer_edits_match_owned_encoding() {
        let mut data = fixture::<BinArray>();
        for (index, byte) in data[DISCRIMINATOR_LEN..].iter_mut().enumerate() {
            *byte = index.wrapping_mul(37) as u8;
        }
        data[BinArray::VERSION_OFFSET] = ACCOUNT_VERSION;
        let mut expected = decode::<BinArray>(&data).unwrap();
        let mut buffer = decode_bin_array_buffer(
            AccountView {
                address: &[1; 32],
                owner: &[2; 32],
                data: &data,
            },
            &[1; 32],
            &[2; 32],
        )
        .unwrap();
        assert_eq!(buffer.data, data);
        assert_eq!(buffer.page_index(), expected.page_index);
        for index in (0..128).rev() {
            assert_eq!(buffer.bin(index), Some(expected.bins[index]));
            let bin = Bin {
                original_capacity: u64::MAX - index as u64,
                tokens_remaining: index as u64,
                gor_locked: u64::MAX,
            };
            buffer.set_bin(index, &bin).unwrap();
            expected.bins[index] = bin;
            assert_eq!(buffer.data, encode_account(&expected).unwrap());
        }
        for index in [128, usize::MAX] {
            assert_eq!(buffer.bin(index), None);
            assert_eq!(
                buffer.set_bin(index, &expected.bins[0]),
                Err(AbiError::InvalidEncoding)
            );
        }
        assert_eq!(buffer.into_bytes(), encode_account(&expected).unwrap());
    }

    #[test]
    fn coordinator_account_lengths_round_trip_exactly() {
        round_trip::<ProtocolState>();
        round_trip::<VettedLauncher>();
        round_trip::<LauncherVerifier>();
        round_trip::<ApprovedToken>();
        round_trip::<Sovereign>();
        round_trip::<SovereignName>();
    }

    #[test]
    fn account_discriminators_match_independent_sha256_fixtures() {
        for (name, expected) in [
            (
                "ProtocolState",
                [0x21, 0x33, 0xad, 0x86, 0x23, 0x8c, 0xc3, 0xf8],
            ),
            (
                "VettedLauncher",
                [0x27, 0x98, 0x5f, 0x14, 0xde, 0x5a, 0xc8, 0x06],
            ),
            (
                "LauncherVerifier",
                [0x9d, 0x7a, 0x0e, 0x0c, 0xf6, 0x31, 0x46, 0x0a],
            ),
            (
                "ApprovedToken",
                [0x8e, 0x02, 0x74, 0x67, 0x84, 0x03, 0xaa, 0xa8],
            ),
            (
                "Sovereign",
                [0x5a, 0xe5, 0x03, 0xbb, 0x35, 0xe5, 0x7e, 0xd7],
            ),
            (
                "SovereignName",
                [0x40, 0xac, 0xeb, 0x79, 0x6f, 0xd6, 0x0b, 0xa5],
            ),
            (
                "EnginePool",
                [0x21, 0xaa, 0xeb, 0x04, 0x9e, 0xd4, 0x92, 0xa9],
            ),
            ("BinArray", [0x5c, 0x8e, 0x5c, 0xdc, 0x05, 0x94, 0x46, 0xb5]),
            ("GorVault", [0xde, 0x7f, 0xfa, 0x2c, 0xb2, 0x42, 0xa6, 0xc0]),
        ] {
            assert_eq!(discriminator("account", name), expected);
            let digest = Sha256::digest(alloc::format!("account:{name}").as_bytes());
            assert_eq!(&digest[..DISCRIMINATOR_LEN], expected.as_slice());
        }
        for namespace in ["global", "event"] {
            let digest = Sha256::digest(alloc::format!("{namespace}:BinArray").as_bytes());
            assert_eq!(
                discriminator(namespace, "BinArray").as_slice(),
                &digest[..DISCRIMINATOR_LEN],
            );
        }
    }

    #[test]
    fn creation_discriminator_fast_paths_match_sha256_and_isolate_names() {
        for (namespace, name, expected) in [
            (
                "account",
                "EngineOwnershipV1",
                [0xd7, 0xc0, 0xaf, 0x14, 0x81, 0x4a, 0xe9, 0x2d],
            ),
            (
                "global",
                "create_sovereign_inventory_fee_policy_v1",
                [0xaa, 0xc2, 0x52, 0x34, 0x1c, 0x33, 0xde, 0xc1],
            ),
            (
                "event",
                "SovereignInventoryFeePolicyCreatedV1",
                [0x47, 0xfd, 0x42, 0xe7, 0x6a, 0xb5, 0xfc, 0xe5],
            ),
        ] {
            assert_eq!(discriminator(namespace, name), expected);
            for candidate_namespace in [namespace, "account", "global", "event", "", "Event"] {
                for candidate_name in [
                    alloc::string::String::from(name),
                    alloc::format!("{name}_"),
                    alloc::string::String::from(&name[..name.len() - 1]),
                    name.to_ascii_uppercase(),
                ] {
                    let digest = Sha256::digest(
                        alloc::format!("{candidate_namespace}:{candidate_name}").as_bytes(),
                    );
                    assert_eq!(
                        discriminator(candidate_namespace, &candidate_name).as_slice(),
                        &digest[..DISCRIMINATOR_LEN]
                    );
                }
            }
        }
    }

    #[test]
    fn discriminator_hash_matches_sha256_across_padding_boundaries() {
        for namespace in ["", "account", "global", "event", "a:\0", "\u{00e9}"] {
            for length in 0..=130 {
                for character in ["a", "\0", "\u{00e9}"] {
                    let name = character.repeat(length);
                    let expected = Sha256::digest(alloc::format!("{namespace}:{name}").as_bytes());
                    assert_eq!(
                        discriminator(namespace, &name).as_slice(),
                        &expected[..DISCRIMINATOR_LEN],
                        "namespace={namespace:?}, length={length}, character={character:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn account_fields_use_frozen_offsets_and_little_endian() {
        let mut data = fixture::<EnginePool>();
        data[14..46].fill(17);
        data[270..278].copy_from_slice(&0x0102_0304_0506_0708_u64.to_le_bytes());
        data[378..382].copy_from_slice(&0x0102_0304_u32.to_le_bytes());
        data[390..392].copy_from_slice(&2_000_u16.to_le_bytes());
        let pool = decode::<EnginePool>(&data).unwrap();
        assert_eq!(pool.sovereign, [17; 32]);
        assert_eq!(pool.initial_spendable_inventory, 0x0102_0304_0506_0708);
        assert_eq!(pool.active_bin, 0x0102_0304);
        assert_eq!(pool.creator_swap_fee_bps, 2_000);
        assert_eq!(encode_account(&pool).unwrap(), data);

        let mut page = fixture::<BinArray>();
        page[104..108].copy_from_slice(&48_u32.to_le_bytes());
        page[108..110].copy_from_slice(&106_u16.to_le_bytes());
        page[112..120].copy_from_slice(&u64::MAX.to_le_bytes());
        page[3_176..3_184].copy_from_slice(&0x0102_0304_0506_0708_u64.to_le_bytes());
        let decoded = decode::<BinArray>(&page).unwrap();
        assert_eq!(decoded.page_index, 48);
        assert_eq!(decoded.initialized_bins, 106);
        assert_eq!(decoded.bins[0].original_capacity, u64::MAX);
        assert_eq!(decoded.bins[127].gor_locked, 0x0102_0304_0506_0708);
        assert_eq!(encode_account(&decoded).unwrap(), page);
    }

    #[test]
    fn coordinator_rejects_noncanonical_fields() {
        let mut data = fixture::<ProtocolState>();
        data[10] = 2;
        assert_eq!(
            decode::<ProtocolState>(&data).err(),
            Some(AbiError::InvalidEncoding)
        );
        data[10] = 0;
        data[11] = 4;
        assert_eq!(
            decode::<ProtocolState>(&data).err(),
            Some(AbiError::InvalidEncoding)
        );
        data[11] = 3;
        data[12] = 33;
        assert_eq!(
            decode::<ProtocolState>(&data).err(),
            Some(AbiError::InvalidEncoding)
        );
        data[12] = 2;
        data[203..205].copy_from_slice(&1_u16.to_le_bytes());
        data[205..207].copy_from_slice(&1_u16.to_le_bytes());
        assert_eq!(
            decode::<ProtocolState>(&data).err(),
            Some(AbiError::InvalidEncoding)
        );
        data[205..207].copy_from_slice(&2_u16.to_le_bytes());
        assert!(decode::<ProtocolState>(&data).is_ok());
        data[207] = 3;
        assert_eq!(
            decode::<ProtocolState>(&data).err(),
            Some(AbiError::InvalidEncoding)
        );

        let mut sovereign = fixture::<Sovereign>();
        sovereign[10] = 3;
        assert_eq!(
            decode::<Sovereign>(&sovereign).err(),
            Some(AbiError::InvalidEncoding)
        );
        sovereign[10] = 0;
        sovereign[11] = 2;
        assert_eq!(
            decode::<Sovereign>(&sovereign).err(),
            Some(AbiError::InvalidEncoding)
        );
        sovereign[11] = 0;
        sovereign[15] = b'A';
        assert_eq!(
            decode::<Sovereign>(&sovereign).err(),
            Some(AbiError::InvalidEncoding)
        );
    }

    #[test]
    fn preflight_rejects_untrusted_identity_before_payload() {
        let data = [255];
        let view = AccountView {
            address: &[9; 32],
            owner: &[9; 32],
            data: &data,
        };
        assert_eq!(
            decode_account::<EnginePool>(view, &[1; 32], &[2; 32]).err(),
            Some(AbiError::AddressMismatch)
        );
        let view = AccountView {
            address: &[1; 32],
            owner: &[9; 32],
            data: &data,
        };
        assert_eq!(
            decode_account::<EnginePool>(view, &[1; 32], &[2; 32]).err(),
            Some(AbiError::OwnerMismatch)
        );
        assert_eq!(
            decode::<EnginePool>(&data).err(),
            Some(AbiError::LengthMismatch)
        );
    }

    #[test]
    fn preflight_checks_discriminator_then_version_then_fields() {
        let mut data = fixture::<EnginePool>();
        data[0] ^= 1;
        data[8] = 2;
        data[11] = 255;
        assert_eq!(
            decode::<EnginePool>(&data).err(),
            Some(AbiError::DiscriminatorMismatch)
        );
        data[..8].copy_from_slice(&discriminator("account", EnginePool::NAME));
        assert_eq!(
            decode::<EnginePool>(&data).err(),
            Some(AbiError::UnsupportedVersion)
        );
        data[8] = 1;
        assert_eq!(
            decode::<EnginePool>(&data).err(),
            Some(AbiError::InvalidEncoding)
        );
        let mut page = fixture::<BinArray>();
        page[8] = 255;
        assert!(decode::<BinArray>(&page).is_ok());
        page[110] = 2;
        assert_eq!(
            decode::<BinArray>(&page).err(),
            Some(AbiError::UnsupportedVersion)
        );
    }
}
