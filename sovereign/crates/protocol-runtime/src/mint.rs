use alloc::string::ToString;
use solana_account_info::AccountInfo;
use solana_program_error::ProgramError;
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use sovereign_protocol_abi::{
    pda::{LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM},
    AbiError,
};
use spl_token_2022::{
    extension::{
        metadata_pointer::MetadataPointer, transfer_fee::TransferFeeConfig,
        BaseStateWithExtensions, ExtensionType, StateWithExtensions,
    },
    state::Mint,
};
use spl_token_metadata_interface::state::TokenMetadata;

use crate::RuntimeError;

const MAX_FINANCIAL_MINT_LEN: usize = 166
    + 3 * 4
    + core::mem::size_of::<MetadataPointer>()
    + core::mem::size_of::<TransferFeeConfig>()
    + u16::MAX as usize;

#[derive(Debug, Clone, PartialEq)]
pub struct ValidatedMint {
    pub base: Mint,
    pub transfer_fee_config: Option<TransferFeeConfig>,
}

pub fn load_mint(
    account: &AccountInfo<'_>,
    expected_mint: &Pubkey,
    token_program: &Pubkey,
) -> Result<ValidatedMint, RuntimeError> {
    if *token_program != LEGACY_TOKEN_PROGRAM && *token_program != TOKEN_2022_PROGRAM {
        return Err(RuntimeError::UnsupportedTokenProgram);
    }
    if account.key != expected_mint {
        return Err(RuntimeError::Abi(AbiError::AddressMismatch));
    }
    if account.owner != token_program {
        return Err(RuntimeError::Abi(AbiError::OwnerMismatch));
    }
    if account.executable {
        return Err(RuntimeError::ExecutableDataAccount);
    }
    let data = account.try_borrow_data().map_err(RuntimeError::Program)?;
    decode_mint(&data, expected_mint, token_program)
}

pub(crate) fn load_policy_mint(
    protocol: &sovereign_protocol_abi::accounts::ProtocolState,
    account: &AccountInfo<'_>,
    token_program: &Pubkey,
) -> Result<ValidatedMint, RuntimeError> {
    let bit = if *token_program == LEGACY_TOKEN_PROGRAM {
        1
    } else if *token_program == TOKEN_2022_PROGRAM {
        2
    } else {
        return Err(RuntimeError::UnsupportedTokenProgram);
    };
    if protocol.allowed_token_programs & bit == 0 {
        return Err(RuntimeError::UnsupportedTokenProgram);
    }
    let mint = load_mint(account, account.key, token_program)?;
    if *token_program == TOKEN_2022_PROGRAM {
        let data = account.try_borrow_data().map_err(RuntimeError::Program)?;
        let state = StateWithExtensions::<Mint>::unpack(&data).map_err(RuntimeError::Program)?;
        let allowed = protocol
            .allowed_extension_ids
            .get(..usize::from(protocol.allowed_extension_count))
            .ok_or(RuntimeError::MintPolicy)?;
        for extension in state.get_extension_types().map_err(RuntimeError::Program)? {
            if allowed.binary_search(&(extension as u16)).is_err() {
                return Err(RuntimeError::UnsupportedMintExtension);
            }
        }
    }
    Ok(mint)
}

fn decode_mint(
    data: &[u8],
    mint: &Pubkey,
    token_program: &Pubkey,
) -> Result<ValidatedMint, RuntimeError> {
    let max_len = if cfg!(feature = "metadata-independent") {
        MAX_FINANCIAL_MINT_LEN
    } else {
        4096
    };
    if data.len() < Mint::LEN || data.len() > max_len {
        return Err(RuntimeError::MintPolicy);
    }
    let (base, transfer_fee_config) = if *token_program == LEGACY_TOKEN_PROGRAM {
        if data.len() != Mint::LEN {
            return Err(RuntimeError::MintPolicy);
        }
        (Mint::unpack(data).map_err(RuntimeError::Program)?, None)
    } else if *token_program == TOKEN_2022_PROGRAM {
        let state = StateWithExtensions::<Mint>::unpack(data).map_err(RuntimeError::Program)?;
        if cfg!(feature = "metadata-independent") {
            validate_bounded_mint_tlv(state.get_tlv_data())?;
        }
        let mut extensions = state.get_extension_types().map_err(RuntimeError::Program)?;
        extensions.sort_unstable_by_key(|extension| *extension as u16);
        if extensions.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(RuntimeError::MintPolicy);
        }
        if extensions
            .iter()
            .any(|extension| !supported_extension(*extension))
        {
            return Err(RuntimeError::UnsupportedMintExtension);
        }
        if state.try_get_account_len().map_err(RuntimeError::Program)? != data.len() {
            return Err(RuntimeError::MintPolicy);
        }
        let transfer_fee_config = if extensions.contains(&ExtensionType::TransferFeeConfig) {
            let config = *state
                .get_extension::<TransferFeeConfig>()
                .map_err(RuntimeError::Program)?;
            if Option::<Pubkey>::from(config.transfer_fee_config_authority).is_some()
                || u16::from(config.older_transfer_fee.transfer_fee_basis_points) >= 10000
                || u16::from(config.newer_transfer_fee.transfer_fee_basis_points) >= 10000
            {
                return Err(RuntimeError::MintPolicy);
            }
            Some(config)
        } else {
            None
        };
        let has_pointer = extensions.contains(&ExtensionType::MetadataPointer);
        if has_pointer != extensions.contains(&ExtensionType::TokenMetadata) {
            return Err(RuntimeError::MintPolicy);
        }
        if has_pointer {
            let pointer = state
                .get_extension::<MetadataPointer>()
                .map_err(RuntimeError::Program)?;
            if !cfg!(feature = "metadata-independent")
                && (Option::<Pubkey>::from(pointer.authority).is_some()
                    || Option::<Pubkey>::from(pointer.metadata_address) != Some(*mint))
            {
                return Err(RuntimeError::MintPolicy);
            }
            let metadata = state
                .get_extension_bytes::<TokenMetadata>()
                .map_err(RuntimeError::Program)?;
            if cfg!(feature = "metadata-independent") {
                // Display bytes are not financial state; only the immutable mint binding is used.
                if metadata.get(32..64) != Some(mint.as_ref()) {
                    return Err(RuntimeError::MintPolicy);
                }
            } else {
                validate_metadata(metadata, mint)?;
            }
        }
        (state.base, transfer_fee_config)
    } else {
        return Err(RuntimeError::UnsupportedTokenProgram);
    };
    if base.freeze_authority.is_some() {
        return Err(RuntimeError::UnsafeFreezeAuthority);
    }
    if base.decimals > 19 {
        return Err(RuntimeError::MintPolicy);
    }
    Ok(ValidatedMint {
        base,
        transfer_fee_config,
    })
}

fn validate_bounded_mint_tlv(mut tlv: &[u8]) -> Result<(), RuntimeError> {
    let mut count = 0;
    while !tlv.is_empty() {
        // The SDK's exact account-length check below handles canonical trailing padding.
        if tlv.len() < 2 || tlv[..2] == [0; 2] {
            return Ok(());
        }
        if count == 3 || tlv.len() < 4 {
            return Err(RuntimeError::MintPolicy);
        }
        let kind = ExtensionType::try_from(&tlv[..2]).map_err(RuntimeError::Program)?;
        if !supported_extension(kind) {
            return Err(RuntimeError::UnsupportedMintExtension);
        }
        let length = usize::from(u16::from_le_bytes([tlv[2], tlv[3]]));
        tlv = tlv.get(4 + length..).ok_or(RuntimeError::MintPolicy)?;
        count += 1;
    }
    Ok(())
}

fn supported_extension(kind: ExtensionType) -> bool {
    matches!(
        kind,
        ExtensionType::TransferFeeConfig
            | ExtensionType::MetadataPointer
            | ExtensionType::TokenMetadata
    )
}

fn validate_metadata(data: &[u8], mint: &Pubkey) -> Result<(), RuntimeError> {
    let parsed = sovereign_protocol_abi::primitives::parse_token_metadata_prefix(data)
        .map_err(|error| RuntimeError::Program(ProgramError::BorshIoError(error.to_string())))?;
    if parsed.mint != &mint.to_bytes()
        || (parsed.update_authority != &[0; 32] && !cfg!(feature = "mutable-display-metadata"))
        || parsed.encoded_len != data.len()
    {
        return Err(RuntimeError::MintPolicy);
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use alloc::vec::Vec;
    use solana_program_option::COption;
    use spl_token_2022::extension::{BaseStateWithExtensionsMut, StateWithExtensionsMut};
    use spl_type_length_value::variable_len_pack::VariableLenPack;

    pub(crate) fn base_mint() -> Mint {
        Mint {
            mint_authority: COption::Some(Pubkey::new_from_array([2; 32])),
            supply: u64::MAX,
            decimals: 9,
            is_initialized: true,
            freeze_authority: COption::None,
        }
    }

    pub(crate) fn mint_bytes(base: Mint, config: Option<TransferFeeConfig>) -> Vec<u8> {
        let Some(config) = config else {
            let mut data = alloc::vec![0; Mint::LEN];
            Mint::pack(base, &mut data).unwrap();
            return data;
        };
        let length =
            ExtensionType::try_calculate_account_len::<Mint>(&[ExtensionType::TransferFeeConfig])
                .unwrap();
        let mut data = alloc::vec![0; length];
        let mut state = StateWithExtensionsMut::<Mint>::unpack_uninitialized(&mut data).unwrap();
        *state.init_extension::<TransferFeeConfig>(true).unwrap() = config;
        state.base = base;
        state.pack_base();
        state.init_account_type().unwrap();
        data
    }

    pub(crate) fn metadata_bytes(
        mint: Pubkey,
        metadata: &TokenMetadata,
        pointer: MetadataPointer,
        with_fee: bool,
    ) -> Vec<u8> {
        let mut extensions = alloc::vec![ExtensionType::MetadataPointer];
        if with_fee {
            extensions.push(ExtensionType::TransferFeeConfig);
        }
        let length = ExtensionType::try_calculate_account_len::<Mint>(&extensions).unwrap()
            + 4
            + metadata.get_packed_len().unwrap();
        let mut data = alloc::vec![0; length];
        let mut state = StateWithExtensionsMut::<Mint>::unpack_uninitialized(&mut data).unwrap();
        *state.init_extension::<MetadataPointer>(true).unwrap() = pointer;
        if with_fee {
            state.init_extension::<TransferFeeConfig>(true).unwrap();
        }
        state.init_variable_len_extension(metadata, true).unwrap();
        state.base = base_mint();
        state.base.mint_authority = COption::Some(mint);
        state.pack_base();
        state.init_account_type().unwrap();
        data
    }

    #[test]
    fn recorded_dumpster_mint_follows_selected_metadata_policy() {
        use base64::Engine;
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../dumpster-graduation/tests/fixtures/graduated.json"
        ))
        .unwrap();
        let mint: Pubkey = fixture["mint"].as_str().unwrap().parse().unwrap();
        let data = base64::engine::general_purpose::STANDARD
            .decode(fixture["mintData"].as_str().unwrap())
            .unwrap();
        let result = decode_mint(&data, &mint, &TOKEN_2022_PROGRAM);
        if cfg!(feature = "metadata-independent") {
            let validated = result.unwrap();
            assert_eq!(validated.base.decimals, 6);
            assert!(validated.base.freeze_authority.is_none());
            assert!(validated.transfer_fee_config.is_none());
        } else {
            assert_eq!(result, Err(RuntimeError::MintPolicy));
        }
    }

    #[test]
    #[cfg(feature = "metadata-independent")]
    fn maximum_metadata_preserves_active_transfer_fee_calculation() {
        let mint = Pubkey::new_from_array([1; 32]);
        let mut metadata = TokenMetadata {
            mint,
            update_authority: Some(mint).try_into().unwrap(),
            ..Default::default()
        };
        metadata.name = "x".repeat(usize::from(u16::MAX) - metadata.get_packed_len().unwrap());
        let mut data = metadata_bytes(
            mint,
            &metadata,
            MetadataPointer {
                authority: Some(mint).try_into().unwrap(),
                metadata_address: None.try_into().unwrap(),
            },
            true,
        );
        {
            let mut state = StateWithExtensionsMut::<Mint>::unpack(&mut data).unwrap();
            let config = state.get_extension_mut::<TransferFeeConfig>().unwrap();
            config.older_transfer_fee.transfer_fee_basis_points = 100.into();
            config.older_transfer_fee.maximum_fee = u64::MAX.into();
            config.newer_transfer_fee.epoch = 5.into();
            config.newer_transfer_fee.transfer_fee_basis_points = 200.into();
            config.newer_transfer_fee.maximum_fee = 15.into();
        }
        assert_eq!(data.len(), MAX_FINANCIAL_MINT_LEN);
        let mut lamports = 1;
        let account = AccountInfo::new(
            &mint,
            false,
            false,
            &mut lamports,
            &mut data,
            &TOKEN_2022_PROGRAM,
            false,
            0,
        );
        for (epoch, fee) in [(1, 10), (5, 15)] {
            let active = crate::transfer_fee::load_transfer_fee_with_epoch(
                &account,
                &mint,
                &TOKEN_2022_PROGRAM,
                || Ok(epoch),
            )
            .unwrap();
            let amounts = active.for_gross(1000).unwrap();
            assert_eq!(amounts.withheld, fee);
            assert_eq!(amounts.net, 1000 - fee);
        }
    }

    #[test]
    fn metadata_validation_matches_sdk_for_boundaries_and_malformed_payloads() {
        let mint = Pubkey::new_from_array([1; 32]);
        let check = |data: &[u8]| {
            let expected = TokenMetadata::unpack_from_slice(data)
                .map_err(RuntimeError::Program)
                .and_then(|metadata| {
                    if metadata.mint != mint
                        || (Option::<Pubkey>::from(metadata.update_authority).is_some()
                            && !cfg!(feature = "mutable-display-metadata"))
                        || metadata.get_packed_len().map_err(RuntimeError::Program)? != data.len()
                    {
                        Err(RuntimeError::MintPolicy)
                    } else {
                        Ok(())
                    }
                });
            assert_eq!(validate_metadata(data, &mint), expected);
        };
        for (fields, key) in [
            (0, ""),
            (1, ""),
            (85, ""),
            (170, ""),
            (256, ""),
            (400, ""),
            (256, "0000"),
            (256, "\u{e9}\u{1f600}"),
        ] {
            let metadata = TokenMetadata {
                mint,
                name: "\u{e9}\u{1f600}".repeat(if fields == 0 { 500 } else { 1 }),
                symbol: "TEST".into(),
                uri: "https://example.invalid".into(),
                additional_metadata: (0..fields).map(|_| (key.into(), "".into())).collect(),
                ..TokenMetadata::default()
            };
            let mut data = alloc::vec![0; metadata.get_packed_len().unwrap()];
            metadata.pack_into_slice(&mut data).unwrap();
            check(&data);
            for end in 0..data.len() {
                check(&data[..end]);
            }
            for index in 0..data.len() {
                let original = data[index];
                data[index] ^= 0xff;
                check(&data);
                data[index] = original;
            }
            data.push(0);
            check(&data);
        }
    }

    #[test]
    #[cfg(not(feature = "metadata-independent"))]
    fn metadata_requires_immutable_self_pointer_and_gated_update_authority() {
        let mint = Pubkey::new_from_array([1; 32]);
        let other = Pubkey::new_from_array([3; 32]);
        let pointer = MetadataPointer {
            authority: None.try_into().unwrap(),
            metadata_address: Some(mint).try_into().unwrap(),
        };
        let metadata = TokenMetadata {
            mint,
            name: "Fixture".into(),
            symbol: "TEST".into(),
            uri: "https://example.invalid/token".into(),
            ..TokenMetadata::default()
        };
        for with_fee in [false, true] {
            let data = metadata_bytes(mint, &metadata, pointer, with_fee);
            assert_eq!(
                decode_mint(&data, &mint, &TOKEN_2022_PROGRAM)
                    .unwrap()
                    .transfer_fee_config
                    .is_some(),
                with_fee
            );
        }
        for (pointer, metadata) in [
            (
                MetadataPointer {
                    authority: Some(mint).try_into().unwrap(),
                    ..pointer
                },
                metadata.clone(),
            ),
            (
                MetadataPointer {
                    metadata_address: Some(other).try_into().unwrap(),
                    ..pointer
                },
                metadata.clone(),
            ),
            (
                MetadataPointer {
                    metadata_address: None.try_into().unwrap(),
                    ..pointer
                },
                metadata.clone(),
            ),
            (
                pointer,
                TokenMetadata {
                    mint: other,
                    ..metadata.clone()
                },
            ),
        ] {
            assert_eq!(
                decode_mint(
                    &metadata_bytes(mint, &metadata, pointer, false),
                    &mint,
                    &TOKEN_2022_PROGRAM
                ),
                Err(RuntimeError::MintPolicy)
            );
        }
        let mutable = TokenMetadata {
            update_authority: Some(mint).try_into().unwrap(),
            ..metadata.clone()
        };
        let result = decode_mint(
            &metadata_bytes(mint, &mutable, pointer, false),
            &mint,
            &TOKEN_2022_PROGRAM,
        );
        if cfg!(feature = "mutable-display-metadata") {
            assert!(result.is_ok());
        } else {
            assert_eq!(result, Err(RuntimeError::MintPolicy));
        }
        let valid = metadata_bytes(mint, &metadata, pointer, false);
        let pointer_end =
            ExtensionType::try_calculate_account_len::<Mint>(&[ExtensionType::MetadataPointer])
                .unwrap();
        assert!(decode_mint(&valid[..pointer_end], &mint, &TOKEN_2022_PROGRAM).is_err());
        let mut missing_pointer = valid[..166].to_vec();
        missing_pointer.extend_from_slice(&valid[pointer_end..]);
        assert!(decode_mint(&missing_pointer, &mint, &TOKEN_2022_PROGRAM).is_err());
        let mut trailing_metadata = valid.clone();
        let length_offset = pointer_end + 2;
        let original_length = u16::from_le_bytes(
            trailing_metadata[length_offset..length_offset + 2]
                .try_into()
                .unwrap(),
        );
        trailing_metadata[length_offset..length_offset + 2]
            .copy_from_slice(&(original_length + 1).to_le_bytes());
        trailing_metadata.push(0);
        assert_eq!(
            decode_mint(&trailing_metadata, &mint, &TOKEN_2022_PROGRAM),
            Err(RuntimeError::MintPolicy)
        );
        let mut malformed = valid.clone();
        malformed[pointer_end + 4 + 64..pointer_end + 4 + 68]
            .copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_mint(&malformed, &mint, &TOKEN_2022_PROGRAM).is_err());
        let boundary = TokenMetadata {
            name: "x".repeat(metadata.name.len() + 4096 - valid.len()),
            ..metadata.clone()
        };
        let boundary_data = metadata_bytes(mint, &boundary, pointer, false);
        assert_eq!(boundary_data.len(), 4096);
        assert!(decode_mint(&boundary_data, &mint, &TOKEN_2022_PROGRAM).is_ok());
        let oversized = TokenMetadata {
            name: boundary.name + "x",
            ..boundary
        };
        assert!(decode_mint(
            &metadata_bytes(mint, &oversized, pointer, false),
            &mint,
            &TOKEN_2022_PROGRAM
        )
        .is_err());
    }

    #[test]
    fn mutable_display_metadata_cannot_change_validated_token_economics() {
        let mint = Pubkey::new_from_array([1; 32]);
        let pointer = MetadataPointer {
            authority: None.try_into().unwrap(),
            metadata_address: Some(mint).try_into().unwrap(),
        };
        for with_fee in [false, true] {
            let immutable = TokenMetadata {
                mint,
                name: "Fixture".into(),
                symbol: "TEST".into(),
                uri: "https://example.invalid/token".into(),
                ..Default::default()
            };
            let expected = decode_mint(
                &metadata_bytes(mint, &immutable, pointer, with_fee),
                &mint,
                &TOKEN_2022_PROGRAM,
            )
            .unwrap();
            for index in 0..32 {
                for value in [1, u8::MAX] {
                    let mut authority = [0; 32];
                    authority[index] = value;
                    let mutable = TokenMetadata {
                        update_authority: Some(Pubkey::new_from_array(authority))
                            .try_into()
                            .unwrap(),
                        name: "Changed display name".into(),
                        symbol: "NEW".into(),
                        uri: "https://example.invalid/changed".into(),
                        ..immutable.clone()
                    };
                    let data = metadata_bytes(mint, &mutable, pointer, with_fee);
                    let result = decode_mint(&data, &mint, &TOKEN_2022_PROGRAM);
                    if cfg!(feature = "mutable-display-metadata") {
                        assert_eq!(result.unwrap(), expected);
                        let mut frozen = data.clone();
                        let mut state =
                            StateWithExtensionsMut::<Mint>::unpack(&mut frozen).unwrap();
                        state.base.freeze_authority = COption::Some(mint);
                        state.pack_base();
                        assert_eq!(
                            decode_mint(&frozen, &mint, &TOKEN_2022_PROGRAM),
                            Err(RuntimeError::UnsafeFreezeAuthority)
                        );
                    } else {
                        assert_eq!(result, Err(RuntimeError::MintPolicy));
                    }
                }
            }
            let mut boundary = TokenMetadata {
                update_authority: Some(mint).try_into().unwrap(),
                ..immutable
            };
            let original_len = metadata_bytes(mint, &boundary, pointer, with_fee).len();
            boundary.name.push_str(&"x".repeat(4096 - original_len));
            let boundary_data = metadata_bytes(mint, &boundary, pointer, with_fee);
            assert_eq!(boundary_data.len(), 4096);
            let result = decode_mint(&boundary_data, &mint, &TOKEN_2022_PROGRAM);
            if cfg!(feature = "mutable-display-metadata") {
                assert_eq!(result.unwrap(), expected);
            } else {
                assert_eq!(result, Err(RuntimeError::MintPolicy));
            }
            boundary.name.push('x');
            let oversized = metadata_bytes(mint, &boundary, pointer, with_fee);
            assert_eq!(oversized.len(), 4097);
            assert_eq!(
                decode_mint(&oversized, &mint, &TOKEN_2022_PROGRAM),
                if cfg!(feature = "metadata-independent") {
                    Ok(expected)
                } else {
                    Err(RuntimeError::MintPolicy)
                }
            );
        }
    }

    #[test]
    #[cfg(feature = "metadata-independent")]
    fn financial_metadata_is_opaque_bounded_and_independent_of_pointer_changes() {
        let mint = Pubkey::new_from_array([1; 32]);
        let other = Pubkey::new_from_array([2; 32]);
        let metadata = TokenMetadata {
            mint,
            name: "Fixture".into(),
            ..Default::default()
        };
        for with_fee in [false, true] {
            let baseline = metadata_bytes(
                mint,
                &metadata,
                MetadataPointer {
                    authority: None.try_into().unwrap(),
                    metadata_address: Some(mint).try_into().unwrap(),
                },
                with_fee,
            );
            let expected = decode_mint(&baseline, &mint, &TOKEN_2022_PROGRAM).unwrap();
            let body_start = baseline.len() - metadata.get_packed_len().unwrap();
            for authority in [None, Some(other)] {
                for address in [None, Some(mint), Some(other)] {
                    let template = metadata_bytes(
                        mint,
                        &metadata,
                        MetadataPointer {
                            authority: authority.try_into().unwrap(),
                            metadata_address: address.try_into().unwrap(),
                        },
                        with_fee,
                    );
                    for length in [64, 65, 117, 4096, 4097, 16384, 32768, u16::MAX as usize] {
                        let mut data = template[..body_start].to_vec();
                        data[body_start - 2..body_start]
                            .copy_from_slice(&(length as u16).to_le_bytes());
                        data.resize(body_start + length, 0xff);
                        data[body_start + 32..body_start + 64].copy_from_slice(mint.as_ref());
                        if data.len() == spl_token_2022::state::Multisig::LEN {
                            data.extend_from_slice(&[0; 2]);
                        }
                        assert_eq!(
                            decode_mint(&data, &mint, &TOKEN_2022_PROGRAM).unwrap(),
                            expected
                        );
                        if with_fee && length == u16::MAX as usize {
                            assert_eq!(data.len(), MAX_FINANCIAL_MINT_LEN);
                            let mut too_large = data.clone();
                            too_large.push(0);
                            assert_eq!(
                                decode_mint(&too_large, &mint, &TOKEN_2022_PROGRAM),
                                Err(RuntimeError::MintPolicy)
                            );
                        }
                        data[body_start + 32] ^= 0xff;
                        assert_eq!(
                            decode_mint(&data, &mint, &TOKEN_2022_PROGRAM),
                            Err(RuntimeError::MintPolicy)
                        );
                    }
                    let mut short = template[..body_start + 63].to_vec();
                    short[body_start - 2..body_start].copy_from_slice(&63u16.to_le_bytes());
                    assert_eq!(
                        decode_mint(&short, &mint, &TOKEN_2022_PROGRAM),
                        Err(RuntimeError::MintPolicy)
                    );
                }
            }
        }
    }

    #[test]
    #[cfg(feature = "metadata-independent")]
    fn independent_metadata_retains_financial_and_structural_rejections() {
        let mint = Pubkey::new_from_array([1; 32]);
        let metadata = TokenMetadata {
            mint,
            update_authority: Some(mint).try_into().unwrap(),
            name: "x".repeat(32_768),
            ..Default::default()
        };
        let data = metadata_bytes(
            mint,
            &metadata,
            MetadataPointer {
                authority: Some(mint).try_into().unwrap(),
                metadata_address: None.try_into().unwrap(),
            },
            true,
        );
        assert!(decode_mint(&data, &mint, &TOKEN_2022_PROGRAM).is_ok());
        let original = StateWithExtensions::<Mint>::unpack(&data).unwrap();
        let entries = [
            (
                ExtensionType::MetadataPointer,
                original.get_extension_bytes::<MetadataPointer>().unwrap(),
            ),
            (
                ExtensionType::TransferFeeConfig,
                original.get_extension_bytes::<TransferFeeConfig>().unwrap(),
            ),
            (
                ExtensionType::TokenMetadata,
                original.get_extension_bytes::<TokenMetadata>().unwrap(),
            ),
        ];
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let mut reordered = data[..166].to_vec();
            for index in order {
                let (kind, bytes) = entries[index];
                reordered.extend_from_slice(&(kind as u16).to_le_bytes());
                reordered.extend_from_slice(&u16::try_from(bytes.len()).unwrap().to_le_bytes());
                reordered.extend_from_slice(bytes);
            }
            assert_eq!(
                decode_mint(&reordered, &mint, &TOKEN_2022_PROGRAM),
                decode_mint(&data, &mint, &TOKEN_2022_PROGRAM)
            );
            let mut state = StateWithExtensionsMut::<Mint>::unpack(&mut reordered).unwrap();
            state
                .get_extension_mut::<TransferFeeConfig>()
                .unwrap()
                .transfer_fee_config_authority = Some(mint).try_into().unwrap();
            assert_eq!(
                decode_mint(&reordered, &mint, &TOKEN_2022_PROGRAM),
                Err(RuntimeError::MintPolicy)
            );
        }
        for field in 0..5 {
            let mut changed = data.clone();
            let mut state = StateWithExtensionsMut::<Mint>::unpack(&mut changed).unwrap();
            match field {
                0 => state.base.freeze_authority = COption::Some(mint),
                1 => state.base.decimals = 20,
                2 => {
                    state
                        .get_extension_mut::<TransferFeeConfig>()
                        .unwrap()
                        .transfer_fee_config_authority = Some(mint).try_into().unwrap()
                }
                3 => {
                    state
                        .get_extension_mut::<TransferFeeConfig>()
                        .unwrap()
                        .older_transfer_fee
                        .transfer_fee_basis_points = 10000.into()
                }
                _ => {
                    state
                        .get_extension_mut::<TransferFeeConfig>()
                        .unwrap()
                        .newer_transfer_fee
                        .transfer_fee_basis_points = 10000.into()
                }
            }
            state.pack_base();
            assert!(decode_mint(&changed, &mint, &TOKEN_2022_PROGRAM).is_err());
        }
        let mut missing_pointer = data[..166].to_vec();
        missing_pointer.extend_from_slice(&data[234..]);
        assert_eq!(
            decode_mint(&missing_pointer, &mint, &TOKEN_2022_PROGRAM),
            Err(RuntimeError::MintPolicy)
        );
        let mut duplicate = data.clone();
        duplicate.extend_from_slice(&data[166..234]);
        assert_eq!(
            decode_mint(&duplicate, &mint, &TOKEN_2022_PROGRAM),
            Err(RuntimeError::MintPolicy)
        );
        let mut unsupported = data.clone();
        unsupported[166..168].copy_from_slice(&(ExtensionType::TransferHook as u16).to_le_bytes());
        assert_eq!(
            decode_mint(&unsupported, &mint, &TOKEN_2022_PROGRAM),
            Err(RuntimeError::UnsupportedMintExtension)
        );
        let mut short_pointer = data.clone();
        short_pointer[168..170].copy_from_slice(&63u16.to_le_bytes());
        short_pointer.remove(233);
        assert!(decode_mint(&short_pointer, &mint, &TOKEN_2022_PROGRAM).is_err());
        let mut missing_metadata = data[..346].to_vec();
        assert_eq!(
            decode_mint(&missing_metadata, &mint, &TOKEN_2022_PROGRAM),
            Err(RuntimeError::MintPolicy)
        );
        missing_metadata[168..170].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(decode_mint(&missing_metadata, &mint, &TOKEN_2022_PROGRAM).is_err());
    }

    #[test]
    fn mint_extensions_reject_unknown_duplicate_padded_and_malformed_data() {
        let mint = Pubkey::new_from_array([1; 32]);
        let valid = mint_bytes(base_mint(), Some(TransferFeeConfig::default()));
        for extension_id in [
            u16::MAX,
            ExtensionType::TransferHook as u16,
            ExtensionType::MintCloseAuthority as u16,
            ExtensionType::Uninitialized as u16,
        ] {
            let mut data = valid.clone();
            data[166..168].copy_from_slice(&extension_id.to_le_bytes());
            assert!(decode_mint(&data, &mint, &TOKEN_2022_PROGRAM).is_err());
        }
        let mut duplicate = valid.clone();
        duplicate.extend_from_slice(&valid[166..]);
        assert_eq!(
            decode_mint(&duplicate, &mint, &TOKEN_2022_PROGRAM),
            Err(RuntimeError::MintPolicy)
        );
        let mut padded = valid.clone();
        padded.push(0);
        assert_eq!(
            decode_mint(&padded, &mint, &TOKEN_2022_PROGRAM),
            Err(RuntimeError::MintPolicy)
        );
        for length in [0, 81, 83, 165, 166, valid.len() - 1] {
            assert!(decode_mint(&valid[..length], &mint, &TOKEN_2022_PROGRAM).is_err());
        }
        let mut malformed = valid.clone();
        malformed[168..170].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(decode_mint(&malformed, &mint, &TOKEN_2022_PROGRAM).is_err());
        assert!(decode_mint(&valid, &mint, &LEGACY_TOKEN_PROGRAM).is_err());
    }

    #[test]
    fn mint_preflight_checks_identity_before_data_borrows() {
        let key = Pubkey::new_from_array([1; 32]);
        let wrong = Pubkey::new_from_array([9; 32]);
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            let mut data = mint_bytes(base_mint(), None);
            let mut lamports = 1;
            let account = AccountInfo::new(
                &key,
                false,
                false,
                &mut lamports,
                &mut data,
                &program,
                false,
                0,
            );
            let held = account.try_borrow_mut_data().unwrap();
            for (address, owner, executable, error) in [
                (
                    &wrong,
                    &wrong,
                    true,
                    RuntimeError::Abi(AbiError::AddressMismatch),
                ),
                (
                    &key,
                    &wrong,
                    true,
                    RuntimeError::Abi(AbiError::OwnerMismatch),
                ),
                (&key, &program, true, RuntimeError::ExecutableDataAccount),
                (
                    &key,
                    &program,
                    false,
                    RuntimeError::Program(solana_program_error::ProgramError::AccountBorrowFailed),
                ),
            ] {
                let mut mutated = account.clone();
                mutated.key = address;
                mutated.owner = owner;
                mutated.executable = executable;
                assert_eq!(load_mint(&mutated, &key, &program), Err(error));
            }
            assert_eq!(
                load_mint(&account, &key, &wrong),
                Err(RuntimeError::UnsupportedTokenProgram)
            );
            drop(held);
            assert!(load_mint(&account, &key, &program).is_ok());
        }
    }

    #[test]
    fn plain_mints_preserve_risk_fields_and_reject_freeze_authority_or_invalid_decimals() {
        let mint = Pubkey::new_from_array([1; 32]);
        for program in [LEGACY_TOKEN_PROGRAM, TOKEN_2022_PROGRAM] {
            for decimals in [0, 9, 19] {
                let base = Mint {
                    decimals,
                    ..base_mint()
                };
                let decoded = decode_mint(&mint_bytes(base, None), &mint, &program).unwrap();
                assert_eq!(decoded.base, base);
                assert!(decoded.transfer_fee_config.is_none());
            }
            for base in [
                Mint {
                    decimals: 20,
                    ..base_mint()
                },
                Mint {
                    freeze_authority: COption::Some(mint),
                    ..base_mint()
                },
                Mint {
                    is_initialized: false,
                    ..base_mint()
                },
            ] {
                assert!(decode_mint(&mint_bytes(base, None), &mint, &program).is_err());
            }
        }
    }

    #[test]
    fn transfer_fee_policy_rejects_mutable_or_confiscatory_schedules() {
        let mint = Pubkey::new_from_array([1; 32]);
        for (older_bps, newer_bps, authority, accepted) in [
            (0, 0, None, true),
            (9999, 9999, None, true),
            (10000, 0, None, false),
            (0, 10000, None, false),
            (u16::MAX, 0, None, false),
            (0, u16::MAX, None, false),
            (0, 0, Some(mint), false),
        ] {
            let mut config = TransferFeeConfig {
                transfer_fee_config_authority: authority.try_into().unwrap(),
                withdraw_withheld_authority: Some(mint).try_into().unwrap(),
                withheld_amount: u64::MAX.into(),
                ..TransferFeeConfig::default()
            };
            config.older_transfer_fee.transfer_fee_basis_points = older_bps.into();
            config.newer_transfer_fee.transfer_fee_basis_points = newer_bps.into();
            config.older_transfer_fee.maximum_fee = u64::MAX.into();
            config.newer_transfer_fee.maximum_fee = u64::MAX.into();
            config.newer_transfer_fee.epoch = 42.into();
            let data = mint_bytes(base_mint(), Some(config));
            let result = decode_mint(&data, &mint, &TOKEN_2022_PROGRAM);
            assert_eq!(result.is_ok(), accepted);
            if accepted {
                assert_eq!(result.unwrap().transfer_fee_config, Some(config));
            }
        }
    }
}
