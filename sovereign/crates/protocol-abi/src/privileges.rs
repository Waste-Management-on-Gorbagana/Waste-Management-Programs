use crate::PubkeyBytes;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleClass {
    Wallet,
    NonWallet,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Privileges {
    pub signer: bool,
    pub writable: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct AccountRole {
    pub address: PubkeyBytes,
    pub class: RoleClass,
    pub required: Privileges,
    pub actual: Privileges,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivilegeError {
    InvalidIdentityRule,
    RequiredIdentityMismatch,
    ForbiddenAlias,
    PrivilegeMismatch,
}

pub fn validate_roles(
    roles: &[AccountRole],
    required_identities: &[(usize, usize)],
) -> Result<(), PrivilegeError> {
    for &(first, second) in required_identities {
        if first >= roles.len() || second >= roles.len() || first == second {
            return Err(PrivilegeError::InvalidIdentityRule);
        }
        if roles[first].address != roles[second].address {
            return Err(PrivilegeError::RequiredIdentityMismatch);
        }
    }
    for (index, role) in roles.iter().enumerate() {
        for (other_index, other) in roles.iter().enumerate().skip(index + 1) {
            if role.address == other.address
                && !(role.class == RoleClass::Wallet && other.class == RoleClass::Wallet)
                && !required_identities.iter().any(|&(first, second)| {
                    (first == index && second == other_index)
                        || (first == other_index && second == index)
                })
            {
                return Err(PrivilegeError::ForbiddenAlias);
            }
        }
    }
    for role in roles {
        let mut required = Privileges {
            signer: false,
            writable: false,
        };
        for alias in roles.iter().filter(|other| other.address == role.address) {
            required.signer |= alias.required.signer;
            required.writable |= alias.required.writable;
        }
        if role.actual != required {
            return Err(PrivilegeError::PrivilegeMismatch);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const READ_ONLY: Privileges = Privileges {
        signer: false,
        writable: false,
    };
    const SIGNER: Privileges = Privileges {
        signer: true,
        writable: false,
    };
    const WRITABLE: Privileges = Privileges {
        signer: false,
        writable: true,
    };
    const BOTH: Privileges = Privileges {
        signer: true,
        writable: true,
    };

    #[test]
    fn wallet_aliases_use_the_complete_privilege_union() {
        let mut roles = [
            AccountRole {
                address: [1; 32],
                class: RoleClass::Wallet,
                required: SIGNER,
                actual: BOTH,
            },
            AccountRole {
                address: [1; 32],
                class: RoleClass::Wallet,
                required: WRITABLE,
                actual: BOTH,
            },
            AccountRole {
                address: [1; 32],
                class: RoleClass::Wallet,
                required: READ_ONLY,
                actual: BOTH,
            },
        ];
        assert_eq!(validate_roles(&roles, &[]), Ok(()));
        roles[2].actual = WRITABLE;
        assert_eq!(
            validate_roles(&roles, &[]),
            Err(PrivilegeError::PrivilegeMismatch)
        );
    }

    #[test]
    fn aliases_are_rejected_before_privilege_checks() {
        for (first, second) in [
            (RoleClass::Wallet, RoleClass::NonWallet),
            (RoleClass::NonWallet, RoleClass::Wallet),
            (RoleClass::NonWallet, RoleClass::NonWallet),
        ] {
            let roles = [
                AccountRole {
                    address: [1; 32],
                    class: first,
                    required: SIGNER,
                    actual: READ_ONLY,
                },
                AccountRole {
                    address: [1; 32],
                    class: second,
                    required: WRITABLE,
                    actual: READ_ONLY,
                },
            ];
            assert_eq!(
                validate_roles(&roles, &[]),
                Err(PrivilegeError::ForbiddenAlias)
            );
        }
    }

    #[test]
    fn named_identity_exceptions_are_required_and_pair_specific() {
        let role = AccountRole {
            address: [1; 32],
            class: RoleClass::NonWallet,
            required: READ_ONLY,
            actual: READ_ONLY,
        };
        assert_eq!(validate_roles(&[role, role], &[(0, 1)]), Ok(()));
        assert_eq!(
            validate_roles(&[role, role, role], &[(0, 1)]),
            Err(PrivilegeError::ForbiddenAlias)
        );
        let different = AccountRole {
            address: [2; 32],
            ..role
        };
        assert_eq!(
            validate_roles(&[role, different], &[(0, 1)]),
            Err(PrivilegeError::RequiredIdentityMismatch)
        );
        assert_eq!(
            validate_roles(&[role], &[(0, 1)]),
            Err(PrivilegeError::InvalidIdentityRule)
        );
        assert_eq!(
            validate_roles(&[role], &[(0, 0)]),
            Err(PrivilegeError::InvalidIdentityRule)
        );
    }

    #[test]
    fn distinct_accounts_reject_missing_or_excess_privileges() {
        for required in [READ_ONLY, SIGNER, WRITABLE, BOTH] {
            for actual in [READ_ONLY, SIGNER, WRITABLE, BOTH] {
                let role = AccountRole {
                    address: [1; 32],
                    class: RoleClass::NonWallet,
                    required,
                    actual,
                };
                assert_eq!(validate_roles(&[role], &[]).is_ok(), required == actual);
            }
        }
    }
}
