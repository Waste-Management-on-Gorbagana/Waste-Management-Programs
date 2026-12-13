use super::*;

fn account(key: Pubkey, owner: Pubkey, data: Vec<u8>) -> AccountInfo<'static> {
    AccountInfo::new(
        Box::leak(Box::new(key)),
        true,
        false,
        Box::leak(Box::new(1)),
        Box::leak(data.into_boxed_slice()),
        Box::leak(Box::new(owner)),
        false,
        0,
    )
}

fn fixture() -> (
    Pubkey,
    OperationGrant,
    Vec<AccountInfo<'static>>,
    AccountInfo<'static>,
) {
    let master = Pubkey::new_from_array([42; 32]);
    let business = Pubkey::new_from_array([7; 32]);
    let accounts = vec![account(Pubkey::new_unique(), master, vec![])];
    let grant = OperationGrant {
        business,
        authority: Pubkey::find_program_address(&[AUTHORITY_SEED, business.as_ref()], &master).0,
        tool: Pubkey::new_from_array([43; 32]),
        installation: Pubkey::new_from_array([8; 32]),
        ownership_epoch: 0,
        config_revision: 0,
        tool_revision: 1,
        nonce: 0,
        operation: 1,
        invocation_height: 2,
        payload_hash: payload_commitment(b"operation").unwrap(),
        accounts_hash: account_commitment(&[AccountMeta::new_readonly(*accounts[0].key, true)])
            .unwrap(),
    };
    let info = account(
        grant.address(&master).0,
        master,
        grant.encode().unwrap().to_vec(),
    );
    (master, grant, accounts, info)
}

#[test]
fn codec_roundtrips_bounds_and_rejects_noncanonical_encodings() {
    let (_, mut grant, _, _) = fixture();
    for value in [0, 1, u64::MAX] {
        grant.nonce = value;
        grant.ownership_epoch = value;
        grant.config_revision = value;
        grant.tool_revision = value.max(1);
        for operation in [1, u16::MAX] {
            grant.operation = operation;
            let bytes = grant.encode().unwrap();
            assert_eq!(OperationGrant::decode(&bytes).unwrap(), grant);
            assert_eq!(&bytes[168..176], &value.to_le_bytes());
            for size in 0..GRANT_LEN {
                assert!(OperationGrant::decode(&bytes[..size]).is_err());
            }
            assert!(OperationGrant::decode(&[bytes.as_slice(), &[0]].concat()).is_err());
            for offset in (0..10).chain(11..16).chain(178..184) {
                let mut changed = bytes;
                changed[offset] ^= 128;
                assert!(OperationGrant::decode(&changed).is_err(), "offset {offset}");
            }
            for height in 0..=u8::MAX {
                let mut changed = bytes;
                changed[10] = height;
                assert_eq!(OperationGrant::decode(&changed).is_ok(), height >= 2);
            }
        }
    }
    for offset in [16, 48, 80, 112, 160, 176] {
        let mut bytes = grant.encode().unwrap();
        let length = if offset < 144 {
            32
        } else if offset == 160 {
            8
        } else {
            2
        };
        bytes[offset..offset + length].fill(0);
        assert!(OperationGrant::decode(&bytes).is_err());
    }
}

#[test]
fn commitments_bind_bytes_account_order_privileges_and_exact_limits() {
    let payload = vec![3; MAX_PAYLOAD];
    let original = payload_commitment(&payload).unwrap();
    for index in 0..payload.len() {
        let mut changed = payload.clone();
        changed[index] ^= 1;
        assert_ne!(payload_commitment(&changed).unwrap(), original);
    }
    assert_ne!(
        payload_commitment(&payload[..MAX_PAYLOAD - 1]).unwrap(),
        original
    );
    assert!(payload_commitment(&vec![0; MAX_PAYLOAD + 1]).is_err());
    let metas: Vec<_> = (0..MAX_ACCOUNTS + 1)
        .map(|_| AccountMeta::new_readonly(Pubkey::new_unique(), false))
        .collect();
    for length in 0..=MAX_ACCOUNTS {
        let expected = account_commitment(&metas[..length]).unwrap();
        for index in 0..length {
            for signer in [false, true] {
                let mut changed = metas[..length].to_vec();
                if signer {
                    changed[index].is_signer = true;
                } else {
                    changed[index].is_writable = true;
                }
                assert_ne!(account_commitment(&changed).unwrap(), expected);
            }
        }
        if length > 1 {
            let mut changed = metas[..length].to_vec();
            changed.swap(0, length - 1);
            assert_ne!(account_commitment(&changed).unwrap(), expected);
        }
    }
    assert!(account_commitment(&metas).is_err());
}

#[test]
fn authenticated_grant_rejects_substitution_and_wrong_invocation_depth() {
    let (master, grant, accounts, info) = fixture();
    let mut binding = CallBinding {
        master: &master,
        tool: &grant.tool,
        operation: 1,
        nonce: 0,
        payload: b"operation",
        accounts: &accounts,
        invocation_height: 2,
    };
    assert_eq!(validate_grant(&info, &binding).unwrap(), grant);
    for height in 0..=256 {
        binding.invocation_height = height;
        assert_eq!(validate_grant(&info, &binding).is_ok(), height == 2);
    }
    binding.invocation_height = 2;
    for offset in (16..112).chain(168..178).chain(184..GRANT_LEN) {
        let mut data = grant.encode().unwrap();
        data[offset] ^= 1;
        let changed = account(*info.key, master, data.to_vec());
        assert!(
            validate_grant(&changed, &binding).is_err(),
            "offset {offset}"
        );
    }
    for change in 0..7 {
        let mut changed = info.clone();
        match change {
            0 => changed.is_signer = false,
            1 => changed.is_writable = true,
            2 => changed.executable = true,
            3 => changed.owner = Box::leak(Box::new(Pubkey::new_unique())),
            4 => changed.key = Box::leak(Box::new(Pubkey::new_unique())),
            5 => binding.nonce = 1,
            _ => binding.operation = 2,
        }
        assert!(validate_grant(&changed, &binding).is_err());
        binding.nonce = 0;
        binding.operation = 1;
    }
    binding.accounts = std::slice::from_ref(&info);
    assert!(validate_grant(&info, &binding).is_err());
}

#[test]
fn onchain_depth_is_not_silently_invented_by_native_code() {
    assert_eq!(invocation_height(), Err(ProgramError::UnsupportedSysvar));
}
