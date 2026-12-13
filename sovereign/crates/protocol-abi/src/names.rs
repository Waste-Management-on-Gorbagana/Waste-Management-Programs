use sha2::{Digest, Sha256};

use crate::{errors::CoordinatorError, primitives::FixedAscii32};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedSovereignName {
    pub display_name: FixedAscii32,
    pub normalized_name_hash: [u8; 32],
}

pub fn normalize_sovereign_name(
    input: &FixedAscii32,
) -> Result<NormalizedSovereignName, CoordinatorError> {
    let length = usize::from(input.len);
    if length > input.bytes.len()
        || !input.bytes[..length]
            .iter()
            .all(|byte| (0x20..=0x7e).contains(byte))
        || input.bytes[length..].iter().any(|byte| *byte != 0)
    {
        return Err(CoordinatorError::InvalidSovereignName);
    }
    let mut display_name = FixedAscii32 {
        len: 0,
        bytes: [0; 32],
    };
    let mut pending_space = false;
    for &byte in &input.bytes[..length] {
        if byte == b' ' {
            pending_space = display_name.len != 0;
        } else {
            if pending_space {
                display_name.bytes[usize::from(display_name.len)] = b' ';
                display_name.len += 1;
            }
            display_name.bytes[usize::from(display_name.len)] = byte;
            display_name.len += 1;
            pending_space = false;
        }
    }
    if display_name.len < 3 {
        return Err(CoordinatorError::InvalidSovereignName);
    }
    let mut normalized = display_name.bytes;
    normalized.make_ascii_lowercase();
    let normalized_name_hash = Sha256::digest(&normalized[..usize::from(display_name.len)]).into();
    Ok(NormalizedSovereignName {
        display_name,
        normalized_name_hash,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pda::CoordinatorPda;
    use alloc::string::String;

    fn name(bytes: &[u8]) -> FixedAscii32 {
        let mut name = FixedAscii32 {
            len: bytes.len() as u8,
            bytes: [0; 32],
        };
        name.bytes[..bytes.len()].copy_from_slice(bytes);
        name
    }

    #[test]
    fn names_match_frozen_normalization_and_sha256_vectors() {
        let spec = include_str!("../../../PROTOCOL_SPEC.md");
        for (input, display, normalized, expected_hash) in [
            (
                "  The   GOR Father!  ",
                "The GOR Father!",
                "the gor father!",
                "59bbada6c5117bfc7a12225a0c4968e2361ce01c227013968a305228569d5455",
            ),
            (
                "TRASH//ROYALTY #1",
                "TRASH//ROYALTY #1",
                "trash//royalty #1",
                "6be63d795b11982a8b6349d0b180608d98d79481d7bac9825b6cf19995ee014d",
            ),
        ] {
            for expected in [input, display, normalized, expected_hash] {
                assert!(spec.contains(expected));
            }
            let result = normalize_sovereign_name(&name(input.as_bytes())).unwrap();
            assert_eq!(result.display_name, name(display.as_bytes()));
            assert_eq!(display.to_ascii_lowercase(), normalized);
            let hash: String = result
                .normalized_name_hash
                .iter()
                .map(|byte| alloc::format!("{byte:02x}"))
                .collect();
            assert_eq!(hash, expected_hash);
            assert_eq!(normalize_sovereign_name(&result.display_name), Ok(result));
        }
    }

    #[test]
    fn names_enforce_wire_and_normalized_length_boundaries() {
        for length in 0..=32 {
            let input = name(&[b'A'; 32][..length]);
            let result = normalize_sovereign_name(&input);
            if length < 3 {
                assert_eq!(result, Err(CoordinatorError::InvalidSovereignName));
            } else {
                assert_eq!(result.unwrap().display_name, input);
            }
        }
        for bytes in [b"   ".as_slice(), b" A ", b" A  B", b"  Ab  "] {
            let result = normalize_sovereign_name(&name(bytes));
            if bytes == b" A  B" {
                assert_eq!(result.unwrap().display_name, name(b"A B"));
            } else {
                assert_eq!(result, Err(CoordinatorError::InvalidSovereignName));
            }
        }
        let mut invalid = name(b"Valid");
        invalid.bytes[31] = b' ';
        assert_eq!(
            normalize_sovereign_name(&invalid),
            Err(CoordinatorError::InvalidSovereignName)
        );
        invalid.len = 33;
        assert_eq!(
            normalize_sovereign_name(&invalid),
            Err(CoordinatorError::InvalidSovereignName)
        );
        invalid.len = u8::MAX;
        assert_eq!(
            normalize_sovereign_name(&invalid),
            Err(CoordinatorError::InvalidSovereignName)
        );
    }

    #[test]
    fn names_reject_nonprintable_bytes_without_unicode_or_control_normalization() {
        for byte in 0..=u8::MAX {
            let input = name(&[b'A', byte, b'Z']);
            let result = normalize_sovereign_name(&input);
            if (0x20..=0x7e).contains(&byte) {
                assert_eq!(result.unwrap().display_name, input);
            } else {
                assert_eq!(result, Err(CoordinatorError::InvalidSovereignName));
            }
        }
    }

    #[test]
    fn name_uniqueness_preserves_punctuation_and_creator_namespaces() {
        let original = normalize_sovereign_name(&name(b"  A  B! ")).unwrap();
        let equivalent = normalize_sovereign_name(&name(b"a b!")).unwrap();
        let punctuation = normalize_sovereign_name(&name(b"A B?")).unwrap();
        assert_eq!(
            original.normalized_name_hash,
            equivalent.normalized_name_hash
        );
        assert_ne!(
            original.normalized_name_hash,
            punctuation.normalized_name_hash
        );
        let derive = |creator, hash: &[u8; 32]| {
            CoordinatorPda::SovereignName {
                creator: &creator,
                normalized_name_hash: hash,
            }
            .derive(&[6; 32])
            .unwrap()
        };
        assert_eq!(
            derive([1; 32], &original.normalized_name_hash),
            derive([1; 32], &equivalent.normalized_name_hash)
        );
        assert_ne!(
            derive([1; 32], &original.normalized_name_hash),
            derive([2; 32], &original.normalized_name_hash)
        );
        assert_ne!(
            derive([1; 32], &original.normalized_name_hash),
            derive([1; 32], &punctuation.normalized_name_hash)
        );
    }
}
