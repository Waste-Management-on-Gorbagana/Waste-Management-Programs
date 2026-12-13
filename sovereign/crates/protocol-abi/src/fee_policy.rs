use borsh::{io, BorshDeserialize, BorshSerialize};

use crate::AbiError;

pub const INVENTORY_FEE_POLICY_VERSION: u8 = 1;
pub const INVENTORY_FEE_POLICY_LEN: usize = 100;
pub const MAX_BUY_FEE_TIERS: usize = 8;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct BuyFeeTierV1 {
    pub starts_at_outstanding: u64,
    pub fee_bps: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryFeePolicyV1 {
    pub format_version: u8,
    pub buy_tier_count: u8,
    pub sell_fee_bps: u16,
    pub revision: u64,
    pub initial_inventory: u64,
    pub buy_tiers: [BuyFeeTierV1; MAX_BUY_FEE_TIERS],
}

fn valid_fee(fee_bps: u16) -> bool {
    (10..=2_000).contains(&fee_bps) && fee_bps.is_multiple_of(10)
}

fn invalid_encoding() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "noncanonical inventory fee policy",
    )
}

impl InventoryFeePolicyV1 {
    pub fn creation_default(initial_inventory: u64) -> Result<Self, AbiError> {
        let mut buy_tiers = [BuyFeeTierV1::default(); MAX_BUY_FEE_TIERS];
        buy_tiers[0].fee_bps = 10;
        let policy = Self {
            format_version: INVENTORY_FEE_POLICY_VERSION,
            buy_tier_count: 1,
            sell_fee_bps: 10,
            revision: 0,
            initial_inventory,
            buy_tiers,
        };
        policy.validate_encoding()?;
        Ok(policy)
    }

    pub fn validate_encoding(&self) -> Result<(), AbiError> {
        if self.format_version != INVENTORY_FEE_POLICY_VERSION {
            return Err(AbiError::UnsupportedVersion);
        }
        let count = usize::from(self.buy_tier_count);
        if !(1..=MAX_BUY_FEE_TIERS).contains(&count)
            || self.initial_inventory == 0
            || !valid_fee(self.sell_fee_bps)
        {
            return Err(AbiError::InvalidEncoding);
        }
        for (index, tier) in self.buy_tiers[..count].iter().enumerate() {
            if !valid_fee(tier.fee_bps)
                || tier.starts_at_outstanding >= self.initial_inventory
                || (index == 0 && tier.starts_at_outstanding != 0)
                || (index > 0
                    && (tier.starts_at_outstanding
                        <= self.buy_tiers[index - 1].starts_at_outstanding
                        || tier.fee_bps < self.buy_tiers[index - 1].fee_bps))
            {
                return Err(AbiError::InvalidEncoding);
            }
        }
        if self.buy_tiers[count..]
            .iter()
            .any(|tier| *tier != BuyFeeTierV1::default())
        {
            return Err(AbiError::InvalidEncoding);
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<[u8; INVENTORY_FEE_POLICY_LEN], AbiError> {
        self.validate_encoding()?;
        let mut data = [0; INVENTORY_FEE_POLICY_LEN];
        let mut remaining = &mut data[..];
        self.serialize(&mut remaining)
            .map_err(|_| AbiError::InvalidEncoding)?;
        if !remaining.is_empty() {
            return Err(AbiError::LengthMismatch);
        }
        Ok(data)
    }

    pub fn decode(data: &[u8]) -> Result<Self, AbiError> {
        if data.len() != INVENTORY_FEE_POLICY_LEN {
            return Err(AbiError::LengthMismatch);
        }
        if data[0] != INVENTORY_FEE_POLICY_VERSION {
            return Err(AbiError::UnsupportedVersion);
        }
        Self::try_from_slice(data).map_err(|_| AbiError::InvalidEncoding)
    }
}

impl BorshSerialize for InventoryFeePolicyV1 {
    fn serialize<Writer: io::Write>(&self, writer: &mut Writer) -> io::Result<()> {
        self.validate_encoding().map_err(|_| invalid_encoding())?;
        self.format_version.serialize(writer)?;
        self.buy_tier_count.serialize(writer)?;
        self.sell_fee_bps.serialize(writer)?;
        self.revision.serialize(writer)?;
        self.initial_inventory.serialize(writer)?;
        self.buy_tiers.serialize(writer)
    }
}

impl BorshDeserialize for InventoryFeePolicyV1 {
    fn deserialize_reader<Reader: io::Read>(reader: &mut Reader) -> io::Result<Self> {
        let value = Self {
            format_version: u8::deserialize_reader(reader)?,
            buy_tier_count: u8::deserialize_reader(reader)?,
            sell_fee_bps: u16::deserialize_reader(reader)?,
            revision: u64::deserialize_reader(reader)?,
            initial_inventory: u64::deserialize_reader(reader)?,
            buy_tiers: <[BuyFeeTierV1; MAX_BUY_FEE_TIERS]>::deserialize_reader(reader)?,
        };
        value.validate_encoding().map_err(|_| invalid_encoding())?;
        Ok(value)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use alloc::{vec, vec::Vec};

    pub(crate) fn fixture() -> InventoryFeePolicyV1 {
        let mut buy_tiers = [BuyFeeTierV1::default(); MAX_BUY_FEE_TIERS];
        buy_tiers[..3].copy_from_slice(&[
            BuyFeeTierV1 {
                starts_at_outstanding: 0,
                fee_bps: 10,
            },
            BuyFeeTierV1 {
                starts_at_outstanding: 200,
                fee_bps: 500,
            },
            BuyFeeTierV1 {
                starts_at_outstanding: 400,
                fee_bps: 1_000,
            },
        ]);
        InventoryFeePolicyV1 {
            format_version: INVENTORY_FEE_POLICY_VERSION,
            buy_tier_count: 3,
            sell_fee_bps: 10,
            revision: 0x0102_0304_0506_0708,
            initial_inventory: 1_000,
            buy_tiers,
        }
    }

    fn unchecked_bytes(policy: &InventoryFeePolicyV1) -> Vec<u8> {
        let mut data = Vec::new();
        policy.format_version.serialize(&mut data).unwrap();
        policy.buy_tier_count.serialize(&mut data).unwrap();
        policy.sell_fee_bps.serialize(&mut data).unwrap();
        policy.revision.serialize(&mut data).unwrap();
        policy.initial_inventory.serialize(&mut data).unwrap();
        policy.buy_tiers.serialize(&mut data).unwrap();
        assert_eq!(data.len(), INVENTORY_FEE_POLICY_LEN);
        data
    }

    fn assert_invalid(policy: &InventoryFeePolicyV1) {
        assert_eq!(policy.validate_encoding(), Err(AbiError::InvalidEncoding));
        assert_eq!(policy.encode(), Err(AbiError::InvalidEncoding));
        let mut output = vec![7; 5];
        assert!(policy.serialize(&mut output).is_err());
        assert_eq!(output, vec![7; 5]);
        let data = unchecked_bytes(policy);
        assert_eq!(
            InventoryFeePolicyV1::decode(&data),
            Err(AbiError::InvalidEncoding)
        );
        assert!(InventoryFeePolicyV1::try_from_slice(&data).is_err());
    }

    #[test]
    fn creation_default_binds_inventory_revision_and_canonical_flat_fees() {
        for inventory in [1, 1_000, 1_000_000, u64::MAX] {
            let policy = InventoryFeePolicyV1::creation_default(inventory).unwrap();
            let mut expected = [0; 100];
            expected[..4].copy_from_slice(&[1, 1, 10, 0]);
            expected[12..20].copy_from_slice(&inventory.to_le_bytes());
            expected[28..30].copy_from_slice(&10_u16.to_le_bytes());
            assert_eq!(policy.encode().unwrap(), expected);
            assert_eq!(InventoryFeePolicyV1::decode(&expected), Ok(policy.clone()));
            assert_eq!(policy.revision, 0);
            assert_eq!(policy.initial_inventory, inventory);
            assert_eq!(policy.buy_tier_count, 1);
            assert_eq!(
                policy.buy_tiers[0],
                BuyFeeTierV1 {
                    starts_at_outstanding: 0,
                    fee_bps: 10
                }
            );
            assert!(policy.buy_tiers[1..]
                .iter()
                .all(|tier| *tier == BuyFeeTierV1::default()));
        }
    }

    #[test]
    fn creation_default_rejects_zero_inventory() {
        assert_eq!(
            InventoryFeePolicyV1::creation_default(0),
            Err(AbiError::InvalidEncoding)
        );
    }

    #[test]
    fn policy_wire_matches_literal_little_endian_fixture() {
        let policy = fixture();
        let mut expected = [0; 100];
        expected[..20].copy_from_slice(&[
            1, 3, 10, 0, 8, 7, 6, 5, 4, 3, 2, 1, 0xe8, 3, 0, 0, 0, 0, 0, 0,
        ]);
        expected[20..50].copy_from_slice(&[
            0, 0, 0, 0, 0, 0, 0, 0, 10, 0, 200, 0, 0, 0, 0, 0, 0, 0, 0xf4, 1, 0x90, 1, 0, 0, 0, 0,
            0, 0, 0xe8, 3,
        ]);
        assert_eq!(policy.encode().unwrap(), expected);
        assert_eq!(borsh::to_vec(&policy).unwrap(), expected);
        assert_eq!(InventoryFeePolicyV1::decode(&expected).unwrap(), policy);
        assert_eq!(
            InventoryFeePolicyV1::try_from_slice(&expected).unwrap(),
            policy
        );
        assert_eq!(borsh::to_vec(&policy.buy_tiers[0]).unwrap().len(), 10);
    }

    #[test]
    fn policy_wire_is_fixed_width_for_every_tier_count() {
        for count in 1..=MAX_BUY_FEE_TIERS {
            let mut policy = fixture();
            policy.buy_tier_count = u8::try_from(count).unwrap();
            policy.buy_tiers.fill(BuyFeeTierV1::default());
            for (index, tier) in policy.buy_tiers[..count].iter_mut().enumerate() {
                tier.starts_at_outstanding = u64::try_from(index).unwrap();
                tier.fee_bps = 10;
            }
            let data = policy.encode().unwrap();
            assert_eq!(data.len(), 100);
            assert!(data[20 + 10 * count..].iter().all(|byte| *byte == 0));
            assert_eq!(InventoryFeePolicyV1::decode(&data).unwrap(), policy);
        }
    }

    #[test]
    fn policy_wire_rejects_wrong_lengths_and_versions() {
        let data = fixture().encode().unwrap();
        for length in 0..INVENTORY_FEE_POLICY_LEN {
            assert_eq!(
                InventoryFeePolicyV1::decode(&data[..length]),
                Err(AbiError::LengthMismatch)
            );
            assert!(InventoryFeePolicyV1::try_from_slice(&data[..length]).is_err());
        }
        let mut trailing = data.to_vec();
        trailing.push(0);
        assert_eq!(
            InventoryFeePolicyV1::decode(&trailing),
            Err(AbiError::LengthMismatch)
        );
        assert!(InventoryFeePolicyV1::try_from_slice(&trailing).is_err());
        for version in 0..=u8::MAX {
            if version == INVENTORY_FEE_POLICY_VERSION {
                continue;
            }
            let mut policy = fixture();
            policy.format_version = version;
            assert_eq!(policy.encode(), Err(AbiError::UnsupportedVersion));
            let raw = unchecked_bytes(&policy);
            assert_eq!(
                InventoryFeePolicyV1::decode(&raw),
                Err(AbiError::UnsupportedVersion)
            );
            assert!(InventoryFeePolicyV1::try_from_slice(&raw).is_err());
            assert!(borsh::to_vec(&policy).is_err());
        }
    }

    #[test]
    fn policy_wire_rejects_invalid_counts_inventory_and_rates() {
        for count in 0..=u8::MAX {
            if (1..=8).contains(&count) {
                continue;
            }
            let mut policy = fixture();
            policy.buy_tier_count = count;
            assert_invalid(&policy);
        }
        let mut empty = fixture();
        empty.initial_inventory = 0;
        assert_invalid(&empty);
        for rate in [0, 1, 9, 11, 1_999, 2_001, u16::MAX] {
            let mut policy = fixture();
            policy.sell_fee_bps = rate;
            assert_invalid(&policy);
            let mut policy = fixture();
            policy.buy_tiers[1].fee_bps = rate;
            assert_invalid(&policy);
        }
        for rate in (10..=2_000).step_by(10) {
            let mut policy = fixture();
            policy.sell_fee_bps = rate;
            for tier in &mut policy.buy_tiers[..3] {
                tier.fee_bps = rate;
            }
            assert_eq!(
                InventoryFeePolicyV1::decode(&policy.encode().unwrap()).unwrap(),
                policy
            );
        }
    }

    #[test]
    fn policy_wire_rejects_noncanonical_thresholds_and_decreasing_rates() {
        for (index, threshold) in [
            (0, 1),
            (1, 0),
            (1, 400),
            (2, 199),
            (2, 200),
            (2, 1_000),
            (2, u64::MAX),
        ] {
            let mut policy = fixture();
            policy.buy_tiers[index].starts_at_outstanding = threshold;
            assert_invalid(&policy);
        }
        let mut policy = fixture();
        policy.buy_tiers[2].fee_bps = 490;
        assert_invalid(&policy);
        policy.buy_tiers[2].fee_bps = 500;
        assert!(policy.encode().is_ok());
    }

    #[test]
    fn policy_wire_rejects_every_nonzero_unused_slot_byte() {
        let data = fixture().encode().unwrap();
        for offset in 50..INVENTORY_FEE_POLICY_LEN {
            for byte in [1, u8::MAX] {
                let mut dirty = data;
                dirty[offset] = byte;
                assert_eq!(
                    InventoryFeePolicyV1::decode(&dirty),
                    Err(AbiError::InvalidEncoding)
                );
                assert!(InventoryFeePolicyV1::try_from_slice(&dirty).is_err());
            }
        }
        for index in 3..MAX_BUY_FEE_TIERS {
            let mut policy = fixture();
            policy.buy_tiers[index].starts_at_outstanding = 1;
            assert_invalid(&policy);
            let mut policy = fixture();
            policy.buy_tiers[index].fee_bps = 10;
            assert_invalid(&policy);
        }
    }

    #[test]
    fn policy_wire_preserves_full_width_inventory_revision_and_configured_fees() {
        let mut policy = fixture();
        policy.initial_inventory = u64::MAX;
        policy.revision = u64::MAX;
        policy.sell_fee_bps = 2_000;
        policy.buy_tiers[2] = BuyFeeTierV1 {
            starts_at_outstanding: u64::MAX - 1,
            fee_bps: 2_000,
        };
        assert_eq!(
            InventoryFeePolicyV1::decode(&policy.encode().unwrap()).unwrap(),
            policy
        );
        policy.revision = 0;
        policy.initial_inventory = 1;
        policy.buy_tier_count = 1;
        policy.buy_tiers[1..].fill(BuyFeeTierV1::default());
        assert_eq!(
            InventoryFeePolicyV1::decode(&policy.encode().unwrap()).unwrap(),
            policy
        );
        policy.buy_tiers[0].starts_at_outstanding = 1;
        assert_invalid(&policy);
    }
}
