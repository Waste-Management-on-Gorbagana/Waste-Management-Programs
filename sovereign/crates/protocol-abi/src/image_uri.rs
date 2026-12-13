use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

use crate::{errors::CoordinatorError, primitives::FixedAscii200};

pub fn validate_image_uri(uri: &FixedAscii200) -> Result<(), CoordinatorError> {
    let length = usize::from(uri.len);
    if length > uri.bytes.len()
        || uri.bytes[length..].iter().any(|byte| *byte != 0)
        || uri.bytes[..length]
            .iter()
            .any(|byte| !(0x21..=0x7e).contains(byte) || matches!(byte, b'\\' | b'#'))
    {
        return Err(CoordinatorError::InvalidImageUri);
    }
    let bytes = &uri.bytes[..length];
    let valid = if bytes.is_empty() {
        true
    } else if let Some(rest) = bytes.strip_prefix(b"https://") {
        valid_https(rest)
    } else if let Some(rest) = bytes.strip_prefix(b"ipfs://") {
        valid_identifier_path(rest, valid_cid)
    } else if let Some(rest) = bytes.strip_prefix(b"ar://") {
        valid_identifier_path(rest, valid_arweave_id)
    } else {
        false
    };
    if valid {
        Ok(())
    } else {
        Err(CoordinatorError::InvalidImageUri)
    }
}

fn valid_https(rest: &[u8]) -> bool {
    let authority_end = rest
        .iter()
        .position(|byte| matches!(byte, b'/' | b'?'))
        .unwrap_or(rest.len());
    let host = &rest[..authority_end];
    let labels = host.split(|byte| *byte == b'.');
    if host.len() > 253
        || labels.clone().count() < 2
        || labels.clone().any(|label| {
            label.is_empty()
                || label.len() > 63
                || !label[0].is_ascii_alphanumeric()
                || !label[label.len() - 1].is_ascii_alphanumeric()
                || !label
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        })
        || is_ipv4_literal(host)
    {
        return false;
    }
    let tail = &rest[authority_end..];
    let query_start = tail
        .iter()
        .position(|byte| *byte == b'?')
        .unwrap_or(tail.len());
    valid_tail(&tail[..query_start], true)
        && (query_start == tail.len() || valid_tail(&tail[query_start + 1..], false))
}

fn is_ipv4_literal(host: &[u8]) -> bool {
    let Ok(host) = core::str::from_utf8(host) else {
        return false;
    };
    let parts = host.split('.');
    let count = parts.clone().count();
    if !(1..=4).contains(&count) {
        return false;
    }
    for (index, part) in parts.enumerate() {
        let (digits, radix) = if part.starts_with("0x") || part.starts_with("0X") {
            (&part[2..], 16)
        } else if part.len() > 1 && part.starts_with('0') {
            (&part[1..], 8)
        } else {
            (part, 10)
        };
        let Ok(value) = u64::from_str_radix(digits, radix) else {
            return false;
        };
        let limit = if index + 1 == count {
            1_u64 << (8 * (5 - count))
        } else {
            256
        };
        if value >= limit {
            return false;
        }
    }
    true
}

fn valid_identifier_path(rest: &[u8], validate_identifier: fn(&[u8]) -> bool) -> bool {
    let path_start = rest
        .iter()
        .position(|byte| *byte == b'/')
        .unwrap_or(rest.len());
    validate_identifier(&rest[..path_start])
        && !rest[path_start..].contains(&b'?')
        && valid_tail(&rest[path_start..], true)
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn valid_tail(tail: &[u8], check_segments: bool) -> bool {
    let mut decoded = [0; 200];
    let mut length = 0;
    let mut cursor = 0;
    while cursor < tail.len() {
        let byte = tail[cursor];
        if byte == b'%' {
            if cursor + 2 >= tail.len() {
                return false;
            }
            let (Some(high), Some(low)) = (hex(tail[cursor + 1]), hex(tail[cursor + 2])) else {
                return false;
            };
            let value = high * 16 + low;
            if value <= 0x20 || matches!(value, 0x7f | b'\\' | b'#') {
                return false;
            }
            decoded[length] = value;
            cursor += 3;
        } else {
            if !byte.is_ascii_alphanumeric() && !b"-._~!$&'()*+,;=:@/?".contains(&byte) {
                return false;
            }
            decoded[length] = byte;
            cursor += 1;
        }
        length += 1;
    }
    !check_segments
        || !decoded[..length]
            .split(|byte| *byte == b'/')
            .any(|segment| segment == b"." || segment == b"..")
}

fn valid_cid(cid: &[u8]) -> bool {
    if cid.is_empty() || cid.len() > 128 {
        return false;
    }
    if cid.starts_with(b"Qm") && cid.len() == 46 {
        let mut decoded = [0; 34];
        return bs58::decode(cid).onto(&mut decoded).ok() == Some(34)
            && decoded[..2] == [0x12, 0x20];
    }
    if cid[0] != b'b'
        || !cid[1..]
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || (b'2'..=b'7').contains(byte))
    {
        return false;
    }
    let mut encoded = [0; 127];
    encoded[..cid.len() - 1].copy_from_slice(&cid[1..]);
    encoded[..cid.len() - 1].make_ascii_uppercase();
    let mut decoded = [0; 80];
    let Ok(expected_length) = data_encoding::BASE32_NOPAD.decode_len(cid.len() - 1) else {
        return false;
    };
    let Some(output) = decoded.get_mut(..expected_length) else {
        return false;
    };
    let Ok(length) = data_encoding::BASE32_NOPAD.decode_mut(&encoded[..cid.len() - 1], output)
    else {
        return false;
    };
    let mut bytes = &decoded[..length];
    if read_varint(&mut bytes) != Some(1) {
        return false;
    }
    if !matches!(read_varint(&mut bytes), Some(code) if code != 0) {
        return false;
    }
    if !matches!(read_varint(&mut bytes), Some(code) if code != 0) {
        return false;
    }
    matches!(read_varint(&mut bytes), Some(length) if length == bytes.len() as u64)
}

fn read_varint(input: &mut &[u8]) -> Option<u64> {
    let original = *input;
    let (value, remaining) = unsigned_varint::decode::u64(original).ok()?;
    let mut buffer = unsigned_varint::encode::u64_buffer();
    if unsigned_varint::encode::u64(value, &mut buffer)
        != &original[..original.len() - remaining.len()]
    {
        return None;
    }
    *input = remaining;
    Some(value)
}

fn valid_arweave_id(id: &[u8]) -> bool {
    let mut decoded = [0; 36];
    id.len() == 43 && URL_SAFE_NO_PAD.decode_slice(id, &mut decoded).ok() == Some(32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{format, string::String, vec};

    fn uri(value: &str) -> FixedAscii200 {
        let mut uri = FixedAscii200 {
            len: value.len() as u8,
            bytes: [0; 200],
        };
        uri.bytes[..value.len()].copy_from_slice(value.as_bytes());
        uri
    }

    fn check(value: &str, valid: bool) {
        let input = uri(value);
        let before = input.clone();
        assert_eq!(
            validate_image_uri(&input),
            if valid {
                Ok(())
            } else {
                Err(CoordinatorError::InvalidImageUri)
            },
            "{value}"
        );
        assert_eq!(input, before);
    }

    fn cid_v1(bytes: &[u8]) -> String {
        format!(
            "b{}",
            data_encoding::BASE32_NOPAD
                .encode(bytes)
                .to_ascii_lowercase()
        )
    }

    #[test]
    fn image_uri_https_obeys_exact_grammar_without_rewriting() {
        for value in [
            "",
            "https://Example.COM",
            "https://a.b/",
            "https://a-b.Example/image%2Epng?x=1&y=a/b?c",
            "https://a.b?",
            "https://a.b/a//b",
            "https://a.b/-._~!$&'()*+,;=:@/",
            "https://a.b/?path=../x",
            "https://a.b/%252e/%ff",
        ] {
            check(value, true);
        }
        for value in [
            "https://",
            "HTTPS://example.com/a",
            "http://example.com",
            " https://a.b",
            "https://a.b/a b",
            "https://localhost",
            "https://a..b",
            "https://a.b.",
            "https://-a.b",
            "https://a-.b",
            "https://a_b.c",
            "https://127.0.0.1",
            "https://127.1",
            "https://0x7f.1",
            "https://0177.0.0.1",
            "https://[::1]",
            "https://a.b:443",
            "https://user@a.b",
            "https://a.b/#x",
            "https://a.b/\\x",
            "https://a.b/<x>",
            "https://a.b/[x]",
            "https://a.b/%",
            "https://a.b/%0",
            "https://a.b/%GG",
            "https://a.b/.",
            "https://a.b/../x",
            "https://a.b/%2e",
            "https://a.b/.%2E/x",
            "https://a.b/%2e%2fimg",
            "https://a.b/img%2f..",
        ] {
            check(value, false);
        }
        check(&format!("https://{}.com", "a".repeat(63)), true);
        check(&format!("https://{}.com", "a".repeat(64)), false);
    }

    #[test]
    fn image_uri_percent_rules_cover_every_decoded_byte() {
        for byte in 0..=u8::MAX {
            let valid = byte > 0x20 && !matches!(byte, 0x7f | b'\\' | b'#');
            check(&format!("https://a.b/image%{byte:02X}.png"), valid);
            check(&format!("https://a.b/?image=%{byte:02x}"), valid);
        }
    }

    #[test]
    fn image_uri_ipfs_validates_multihashes_and_canonical_varints() {
        let mut multihash = vec![0x12, 0x20];
        multihash.extend_from_slice(&[7; 32]);
        let cid_v0 = bs58::encode(&multihash).into_string();
        check(&format!("ipfs://{cid_v0}/image.png"), true);
        let mut bytes = vec![1, 0x55];
        bytes.extend_from_slice(&multihash);
        let cid = cid_v1(&bytes);
        check(&format!("ipfs://{cid}"), true);
        check(&format!("ipfs://{cid}/path/image%2Epng"), true);
        for suffix in ["?x", "/?x", "/../image", "/%2e/image"] {
            check(&format!("ipfs://{cid}{suffix}"), false);
        }
        check(&format!("ipfs://{}", cid.to_ascii_uppercase()), false);
        check(&format!("ipfs://{cid}="), false);
        for invalid in [
            vec![],
            vec![0, 0x55, 0x12, 0],
            vec![1, 0, 0x12, 0],
            vec![1, 0x55, 0, 0],
            vec![1, 0x55, 0x12, 1],
            vec![1, 0x55, 0x12, 0, 7],
            vec![0x81, 0, 0x55, 0x12, 0],
            vec![1, 0xd5, 0, 0x12, 0],
            vec![1, 0x55, 0x92, 0, 0],
            vec![1, 0x55, 0x12, 0x80, 0],
        ] {
            check(&format!("ipfs://{}", cid_v1(&invalid)), false);
        }
        check(
            "ipfs://Qm00000000000000000000000000000000000000000000",
            false,
        );
        check("ipfs://b", false);
    }

    #[test]
    fn image_uri_cid_boundaries_reject_noncanonical_bits_and_varint_overflow() {
        for length in 0..=129 {
            check(&format!("ipfs://b{}", "a".repeat(length)), false);
        }
        for digest_length in [0, 32, 75, 76] {
            let mut bytes = vec![1, 0x55, 0x12, digest_length];
            bytes.extend_from_slice(&vec![7; usize::from(digest_length)]);
            let cid = cid_v1(&bytes);
            if digest_length == 75 {
                assert_eq!(cid.len(), 128);
            }
            check(&format!("ipfs://{cid}"), digest_length != 76);
            if digest_length == 32 {
                let mut noncanonical = cid.into_bytes();
                let alphabet = b"abcdefghijklmnopqrstuvwxyz234567";
                let last = noncanonical.last_mut().unwrap();
                let value = alphabet.iter().position(|byte| byte == last).unwrap();
                *last = alphabet[value + 1];
                check(
                    &format!("ipfs://{}", core::str::from_utf8(&noncanonical).unwrap()),
                    false,
                );
            }
        }
        let mut bytes = vec![1];
        let mut buffer = unsigned_varint::encode::u64_buffer();
        bytes.extend_from_slice(unsigned_varint::encode::u64(u64::MAX, &mut buffer));
        bytes.extend_from_slice(unsigned_varint::encode::u64(u64::MAX, &mut buffer));
        bytes.push(0);
        check(&format!("ipfs://{}", cid_v1(&bytes)), true);
        bytes[10] = 2;
        check(&format!("ipfs://{}", cid_v1(&bytes)), false);
        for prefix in [[0x12, 0x21], [0x13, 0x20]] {
            let mut bytes = prefix.to_vec();
            bytes.extend_from_slice(&[7; 32]);
            check(
                &format!("ipfs://{}", bs58::encode(bytes).into_string()),
                false,
            );
        }
    }

    #[test]
    fn image_uri_arweave_requires_exact_unpadded_canonical_identifier() {
        let id = URL_SAFE_NO_PAD.encode([0; 32]);
        check(&format!("ar://{id}"), true);
        check(&format!("ar://{id}/image.png"), true);
        for suffix in ["=", "A", "?x", "/?x", "/..", "/%2E"] {
            check(&format!("ar://{id}{suffix}"), false);
        }
        check(&format!("ar://{}", &id[..42]), false);
        check(&format!("ar://{}B", &id[..42]), false);
        check(&format!("ar://{}+", &id[..42]), false);
    }

    #[test]
    fn image_uri_rejects_malformed_fixed_width_values() {
        let value = format!("https://a.b/{}", "a".repeat(188));
        assert_eq!(value.len(), 200);
        check(&value, true);
        let mut input = uri(&value);
        input.len = 201;
        assert_eq!(
            validate_image_uri(&input),
            Err(CoordinatorError::InvalidImageUri)
        );
        input.len = u8::MAX;
        assert_eq!(
            validate_image_uri(&input),
            Err(CoordinatorError::InvalidImageUri)
        );
        let mut input = uri("");
        input.bytes[199] = 1;
        assert_eq!(
            validate_image_uri(&input),
            Err(CoordinatorError::InvalidImageUri)
        );
        for byte in [0, 0x1f, 0x20, 0x7f, 0x80, 0xff] {
            let mut input = uri("https://a.b/x");
            input.bytes[12] = byte;
            assert_eq!(
                validate_image_uri(&input),
                Err(CoordinatorError::InvalidImageUri)
            );
        }
    }
}
