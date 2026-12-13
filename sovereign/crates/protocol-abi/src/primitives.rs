use crate::PubkeyBytes;
use borsh::{io, BorshDeserialize, BorshSerialize};

fn invalid_encoding() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "noncanonical ABI value")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OptionalPubkey {
    pub present: bool,
    pub key: PubkeyBytes,
}

impl OptionalPubkey {
    fn validate(&self) -> io::Result<()> {
        if !self.present && self.key != [0; 32] {
            return Err(invalid_encoding());
        }
        Ok(())
    }
}

impl BorshDeserialize for OptionalPubkey {
    fn deserialize_reader<Reader: io::Read>(reader: &mut Reader) -> io::Result<Self> {
        let value = Self {
            present: bool::deserialize_reader(reader)?,
            key: PubkeyBytes::deserialize_reader(reader)?,
        };
        value.validate()?;
        Ok(value)
    }
}

impl BorshSerialize for OptionalPubkey {
    fn serialize<Writer: io::Write>(&self, writer: &mut Writer) -> io::Result<()> {
        self.validate()?;
        self.present.serialize(writer)?;
        self.key.serialize(writer)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixedAscii<const CAPACITY: usize> {
    pub len: u8,
    pub bytes: [u8; CAPACITY],
}

pub type FixedAscii32 = FixedAscii<32>;
pub type FixedAscii200 = FixedAscii<200>;

pub struct TokenMetadataPrefix<'a> {
    pub update_authority: &'a PubkeyBytes,
    pub mint: &'a PubkeyBytes,
    pub encoded_len: usize,
}

#[derive(Debug)]
pub enum MetadataDecodeError {
    UnexpectedLength,
    Utf8(core::str::Utf8Error),
}

impl core::fmt::Display for MetadataDecodeError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::UnexpectedLength => formatter.write_str("Unexpected length of input"),
            Self::Utf8(error) => error.fmt(formatter),
        }
    }
}

// Authority and trailing-byte policies belong to the caller, not this prefix decoder.
pub fn parse_token_metadata_prefix(
    data: &[u8],
) -> Result<TokenMetadataPrefix<'_>, MetadataDecodeError> {
    fn take<'a>(remaining: &mut &'a [u8], length: usize) -> Result<&'a [u8], MetadataDecodeError> {
        let bytes = remaining
            .get(..length)
            .ok_or(MetadataDecodeError::UnexpectedLength)?;
        *remaining = &remaining[length..];
        Ok(bytes)
    }
    fn length(remaining: &mut &[u8]) -> Result<u32, MetadataDecodeError> {
        let bytes = take(remaining, 4)?;
        Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
    }
    fn string(remaining: &mut &[u8]) -> Result<(), MetadataDecodeError> {
        let size = length(remaining)? as usize;
        let bytes = take(remaining, size)?;
        if !bytes.is_ascii() {
            core::str::from_utf8(bytes).map_err(MetadataDecodeError::Utf8)?;
        }
        Ok(())
    }
    let mut remaining = data;
    let update_authority = take(&mut remaining, 32)?.try_into().unwrap();
    let mint = take(&mut remaining, 32)?.try_into().unwrap();
    for _ in 0..3 {
        string(&mut remaining)?;
    }
    let fields = length(&mut remaining)?;
    for _ in 0..fields {
        string(&mut remaining)?;
        string(&mut remaining)?;
    }
    Ok(TokenMetadataPrefix {
        update_authority,
        mint,
        encoded_len: data.len() - remaining.len(),
    })
}

impl<const CAPACITY: usize> FixedAscii<CAPACITY> {
    fn validate(&self) -> io::Result<()> {
        let length = usize::from(self.len);
        if length > CAPACITY
            || !self.bytes[..length]
                .iter()
                .all(|byte| (0x20..=0x7e).contains(byte))
            || self.bytes[length..].iter().any(|byte| *byte != 0)
        {
            return Err(invalid_encoding());
        }
        Ok(())
    }
}

impl<const CAPACITY: usize> BorshDeserialize for FixedAscii<CAPACITY> {
    fn deserialize_reader<Reader: io::Read>(reader: &mut Reader) -> io::Result<Self> {
        let value = Self {
            len: u8::deserialize_reader(reader)?,
            bytes: <[u8; CAPACITY]>::deserialize_reader(reader)?,
        };
        value.validate()?;
        Ok(value)
    }
}

impl<const CAPACITY: usize> BorshSerialize for FixedAscii<CAPACITY> {
    fn serialize<Writer: io::Write>(&self, writer: &mut Writer) -> io::Result<()> {
        self.validate()?;
        self.len.serialize(writer)?;
        self.bytes.serialize(writer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_pubkey_is_fixed_width_and_canonical() {
        let mut data = [0; 33];
        assert!(OptionalPubkey::try_from_slice(&data).is_ok());
        data[1] = 1;
        assert!(OptionalPubkey::try_from_slice(&data).is_err());
        data[0] = 1;
        let value = OptionalPubkey::try_from_slice(&data).unwrap();
        assert_eq!(borsh::to_vec(&value).unwrap(), data);
        data[0] = 2;
        assert!(OptionalPubkey::try_from_slice(&data).is_err());
        assert!(borsh::to_vec(&OptionalPubkey {
            present: false,
            key: [1; 32]
        })
        .is_err());
    }

    fn ascii_boundaries<const CAPACITY: usize>() {
        let mut value = FixedAscii::<CAPACITY> {
            len: 0,
            bytes: [0; CAPACITY],
        };
        let data = borsh::to_vec(&value).unwrap();
        assert_eq!(data.len(), CAPACITY + 1);
        assert_eq!(
            FixedAscii::<CAPACITY>::try_from_slice(&data).unwrap(),
            value
        );
        value.len = u8::try_from(CAPACITY).unwrap();
        value.bytes.fill(b'~');
        assert!(FixedAscii::<CAPACITY>::try_from_slice(&borsh::to_vec(&value).unwrap()).is_ok());
        let mut invalid_length = borsh::to_vec(&value).unwrap();
        invalid_length[0] = u8::try_from(CAPACITY + 1).unwrap();
        assert!(FixedAscii::<CAPACITY>::try_from_slice(&invalid_length).is_err());
        let mut invalid_padding = borsh::to_vec(&value).unwrap();
        invalid_padding[0] -= 1;
        assert!(FixedAscii::<CAPACITY>::try_from_slice(&invalid_padding).is_err());
        for bad_byte in [0, 31, 127, 128, 255] {
            let mut bad = borsh::to_vec(&value).unwrap();
            bad[1] = bad_byte;
            assert!(FixedAscii::<CAPACITY>::try_from_slice(&bad).is_err());
        }
        value.len -= 1;
        assert!(borsh::to_vec(&value).is_err());
        value.len = u8::try_from(CAPACITY + 1).unwrap();
        assert!(borsh::to_vec(&value).is_err());
    }

    #[test]
    fn fixed_ascii_rejects_padding_controls_and_excess_length() {
        ascii_boundaries::<32>();
        ascii_boundaries::<200>();
    }
}
