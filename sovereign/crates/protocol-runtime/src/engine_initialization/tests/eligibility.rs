use super::*;
use sovereign_protocol_abi::accounts::SovereignV3;

#[derive(Debug, PartialEq)]
pub(super) struct EntryOutput {
    pub(super) returned: Vec<u8>,
    pub(super) accounts: Vec<(u64, Vec<u8>)>,
}

pub(super) fn replace_sovereign_layout(account: &AccountInfo<'_>) {
    let length = if account.data_len() == SovereignV2::LEN {
        SovereignV3::LEN
    } else {
        assert_eq!(account.data_len(), SovereignV3::LEN);
        SovereignV2::LEN
    };
    *account.try_borrow_mut_data().unwrap() =
        alloc::boxed::Box::leak(alloc::vec![0; length].into_boxed_slice());
}

#[test]
fn fee_policy_engine_rejects_unsupported_sovereign_lengths_before_side_effects() {
    let mut lengths = alloc::vec![
        0,
        1,
        Sovereign::LEN,
        SovereignV2::LEN - 1,
        SovereignV2::LEN + 1,
        SovereignV3::LEN - 1,
        SovereignV3::LEN + 1,
    ];
    if !cfg!(feature = "creation-eligibility") {
        lengths.push(SovereignV3::LEN);
    }
    for length in lengths {
        assert!(draft_entry_case_for_length(
            TOKEN_2022_PROGRAM,
            Some(0),
            "unsupported_layout",
            length,
        )
        .is_none());
    }
}

#[cfg(feature = "creation-eligibility")]
#[test]
fn fee_policy_engine_v3_financial_accounts_and_return_equal_v2() {
    for (program, withheld) in [
        (LEGACY_TOKEN_PROGRAM, None),
        (TOKEN_2022_PROGRAM, None),
        (TOKEN_2022_PROGRAM, Some(0)),
        (TOKEN_2022_PROGRAM, Some(999)),
    ] {
        let legacy =
            draft_entry_case_for_length(program, withheld, "success", SovereignV2::LEN).unwrap();
        let eligibility =
            draft_entry_case_for_length(program, withheld, "success", SovereignV3::LEN).unwrap();
        assert_eq!(eligibility, legacy);
    }
    let legacy = draft_entry_case_for_length(
        TOKEN_2022_PROGRAM,
        Some(777),
        "rounding_exact_minimum",
        SovereignV2::LEN,
    )
    .unwrap();
    let eligibility = draft_entry_case_for_length(
        TOKEN_2022_PROGRAM,
        Some(777),
        "rounding_exact_minimum",
        SovereignV3::LEN,
    )
    .unwrap();
    assert_eq!(eligibility, legacy);
}

#[cfg(feature = "creation-eligibility")]
#[test]
fn fee_policy_engine_v3_preserves_authentication_and_cpi_failure_guards() {
    let mut modes = [
        "context",
        "count",
        "frozen_wire",
        "other_wire",
        "trailing",
        "quote_epoch",
        "quote_rate",
        "quote_max",
        "epoch_error",
        "rent_error",
        "minimum",
        "rounding_above_minimum",
        "zero_capacity",
        "overflow",
        "rent_short",
    ]
    .map(alloc::string::String::from)
    .to_vec();
    for role in 0..10 {
        for change in [
            "key",
            "signer",
            "writable",
            "executable",
            "hold_lamports",
            "hold_data",
            "owner",
        ] {
            if (change == "hold_data" || change == "owner") && role >= 8 {
                continue;
            }
            modes.push(alloc::format!("{change}_{role}"));
        }
    }
    for call in 0..8 {
        for fault in ["error", "noop"] {
            modes.push(alloc::format!("system_{fault}_{call}"));
        }
    }
    for call in 0..3 {
        for fault in ["error", "noop", "dirty"] {
            modes.push(alloc::format!("token_{fault}_{call}"));
        }
    }
    for mode in modes {
        assert!(
            draft_entry_case_for_length(TOKEN_2022_PROGRAM, Some(0), &mode, SovereignV3::LEN,)
                .is_none(),
            "{mode}"
        );
    }
}

#[cfg(feature = "creation-eligibility")]
#[test]
fn fee_policy_engine_keeps_selected_layout_across_sysvars_cpis_and_publication() {
    for length in [SovereignV2::LEN, SovereignV3::LEN] {
        assert!(
            draft_entry_case_for_length(TOKEN_2022_PROGRAM, Some(0), "rent_resize", length,)
                .is_none()
        );
        for call in 0..8 {
            assert!(draft_entry_case_for_length(
                TOKEN_2022_PROGRAM,
                Some(0),
                &alloc::format!("system_resize_{call}"),
                length,
            )
            .is_none());
        }
        for call in 0..3 {
            assert!(draft_entry_case_for_length(
                TOKEN_2022_PROGRAM,
                Some(0),
                &alloc::format!("token_resize_{call}"),
                length,
            )
            .is_none());
        }
        assert!(
            draft_entry_case_for_length(TOKEN_2022_PROGRAM, Some(0), "post_resize", length,)
                .is_some()
        );
    }
}

#[cfg(feature = "creation-eligibility")]
#[test]
fn fee_policy_engine_staged_v3_allocation_vault_inventory_and_installation() {
    for length in [SovereignV2::LEN, SovereignV3::LEN] {
        for balance_case in 0..3 {
            allocation_sovereign_layout_case(
                TOKEN_2022_PROGRAM,
                Some(777),
                182,
                Rent::default(),
                balance_case,
                (None, "token_inventory_install_success"),
                length,
            );
        }
        for mode in [
            "token_sovereign_layout_changed",
            "token_inventory_pre_layout_changed",
            "token_inventory_install_sovereign_layout_changed",
        ] {
            allocation_sovereign_layout_case(
                TOKEN_2022_PROGRAM,
                Some(777),
                182,
                Rent::default(),
                1,
                (None, mode),
                length,
            );
        }
    }
}
