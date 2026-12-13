macro_rules! stable_errors {
    ($name:ident { $($variant:ident = $code:literal,)* }) => {
        #[repr(u32)]
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum $name {
            $($variant = $code,)*
        }

        impl $name {
            pub const ALL: &'static [(Self, &'static str)] = &[
                $((Self::$variant, stringify!($variant)),)*
            ];

            pub const fn code(self) -> u32 {
                self as u32
            }
        }

        impl TryFrom<u32> for $name {
            type Error = u32;

            fn try_from(code: u32) -> Result<Self, Self::Error> {
                match code {
                    $($code => Ok(Self::$variant),)*
                    unknown => Err(unknown),
                }
            }
        }
    };
}

stable_errors!(CoordinatorError {
    ArithmeticOverflow = 6000,
    InvalidArgument = 6001,
    InvalidEnumValue = 6002,
    InvalidAccountVersion = 6003,
    InvalidAccountLength = 6004,
    InvalidInstructionData = 6005,
    InvalidPda = 6100,
    InvalidOwner = 6101,
    InvalidProgram = 6102,
    InvalidAccountRelationship = 6103,
    DuplicateAccount = 6104,
    UnexpectedRemainingAccounts = 6105,
    UnauthorizedAuthority = 6200,
    InvalidProposedAuthority = 6201,
    NoPendingAuthority = 6202,
    UnauthorizedPendingAuthority = 6203,
    AuthorityTransferExpired = 6204,
    AuthorityTransferNonceMismatch = 6205,
    AuthorityTransferTimestampOverflow = 6206,
    AuthorityTransferNonceOverflow = 6207,
    ProtocolPaused = 6300,
    InvalidProtocolConfig = 6301,
    InvalidBasePriceBounds = 6302,
    InvalidMaximumSwapFee = 6303,
    InvalidAuthorizedTrader = 6304,
    InvalidTokenProgramPolicy = 6305,
    InvalidExtensionPolicy = 6306,
    CoreProgramNotImmutable = 6307,
    LauncherNotVetted = 6400,
    LauncherInactive = 6401,
    VerifierNotRegistered = 6402,
    VerifierInactive = 6403,
    VerifierNotImmutable = 6404,
    UnsupportedLoader = 6405,
    VerifierVersionExists = 6406,
    VerifierReactivationForbidden = 6407,
    InvalidProgramData = 6408,
    TokenNotApproved = 6500,
    TokenApprovalInactive = 6501,
    InvalidProofReturnData = 6502,
    ProofRejected = 6503,
    ProofIdentityMismatch = 6504,
    ApprovalGenerationMismatch = 6505,
    FreshProofRequired = 6506,
    VerifierReturnProgramMismatch = 6507,
    UnsupportedTokenProgram = 6600,
    UnsupportedMintExtension = 6601,
    UnsafeMintAuthority = 6602,
    UnsafeFreezeAuthority = 6603,
    UnsafeTokenAuthority = 6604,
    TransferFeeQuoteStale = 6605,
    TransferFeeCalculationFailed = 6606,
    TransferFeeBalanceMismatch = 6607,
    InvalidTokenAccount = 6608,
    SovereignIdMismatch = 6700,
    InvalidSovereignName = 6701,
    SovereignNameAlreadyExists = 6702,
    InvalidImageUri = 6703,
    InvalidInventory = 6704,
    InitialInventoryBelowMinimum = 6705,
    InvalidBasePrice = 6706,
    UnauthorizedCreator = 6800,
    InvalidLifecycleTransition = 6801,
    SovereignPaused = 6802,
    SovereignClosed = 6803,
    InvalidCreatorRecipient = 6804,
    CreatorFeesUnavailable = 6805,
    CreatorControlRenounced = 6806,
    UnauthorizedTrader = 6900,
    InvalidTradingMode = 6901,
    SwapFeeOutOfRange = 6902,
    SwapFeeIncrementInvalid = 6903,
    SwapFeeExceedsTraderMaximum = 6904,
    SlippageExceeded = 7000,
    InvalidBinPages = 7001,
    EngineReturnMissing = 7002,
    EngineReturnProgramMismatch = 7003,
    EngineReturnMagicMismatch = 7004,
    EngineReturnVersionMismatch = 7005,
    EngineReturnOperationMismatch = 7006,
    EngineReturnLengthMismatch = 7007,
    EngineStateMismatch = 7008,
    CleanupBeforeClosure = 7100,
    BinArraysRemain = 7101,
    VaultsRemain = 7102,
    InvalidRentRecipient = 7103,
    WithheldFeesRemain = 7104,
    VaultNotDrained = 7105,
    EventSequenceOverflow = 7200,
});

stable_errors!(EngineError {
    UnauthorizedCoordinator = 6000,
    InvalidSovereign = 6001,
    InvalidCoordinatorProgram = 6002,
    InvalidPoolRelationship = 6003,
    PoolNotTrading = 6100,
    PoolPaused = 6101,
    PoolUnwound = 6102,
    InvalidStateTransition = 6103,
    InvalidBinArray = 6200,
    InvalidPageIndex = 6201,
    NonSequentialPage = 6202,
    MissingBinPage = 6203,
    DuplicateBinPage = 6204,
    BinInvariantViolation = 6205,
    PageCountOverflow = 6206,
    ArithmeticOverflow = 6300,
    DivisionByZero = 6301,
    InvalidCurveConfig = 6302,
    PriceBelowFloor = 6303,
    BuyZeroInput = 6400,
    BuyNoFill = 6401,
    BuySlippageExceeded = 6402,
    BuyRefundMismatch = 6403,
    InsufficientTokenReserve = 6404,
    SellZeroInput = 6500,
    SellNoFill = 6501,
    SellSlippageExceeded = 6502,
    SellExceedsPrincipal = 6503,
    SellTransferMismatch = 6504,
    InverseTransferFeeFailed = 6505,
    UnsupportedTokenProgram = 6600,
    TransferFeeQuoteStale = 6601,
    TransferFeeCalculationFailed = 6602,
    TransferFeeBalanceMismatch = 6603,
    GorVaultInsolvent = 6700,
    TokenVaultInsolvent = 6701,
    AccountingMismatch = 6702,
    InvalidVault = 6703,
    TokenSurplusRequiresSweep = 6704,
    NoTokenSurplus = 6705,
    NoAirdroppedRewards = 6706,
    FeeOutOfRange = 6800,
    FeeClaimExceedsAccrued = 6801,
    InvalidCreatorRecipient = 6802,
    PoolNotDrained = 6900,
    BinArraysRemain = 6901,
    VaultsRemain = 6902,
    WithheldFeesRemain = 6903,
    InvalidRentRecipient = 6904,
    ReturnDataTooLarge = 7000,
    ReturnDataEncodingFailed = 7001,
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_match_every_frozen_specification_entry() {
        let spec = include_str!("../../../PROTOCOL_SPEC.md");
        for (marker, actual) in [
            (
                "Coordinator codes:",
                CoordinatorError::ALL
                    .iter()
                    .map(|(error, name)| (error.code(), *name))
                    .collect::<alloc::vec::Vec<_>>(),
            ),
            (
                "Engine V4 codes:",
                EngineError::ALL
                    .iter()
                    .map(|(error, name)| (error.code(), *name))
                    .collect(),
            ),
        ] {
            let block = spec
                .split_once(marker)
                .unwrap()
                .1
                .split_once("```text")
                .unwrap()
                .1
                .split_once("```")
                .unwrap()
                .0;
            let mut words = block.split_whitespace();
            let mut expected = alloc::vec::Vec::new();
            while let Some(code) = words.next() {
                expected.push((code.parse::<u32>().unwrap(), words.next().unwrap()));
            }
            assert_eq!(actual, expected);
        }
        for (error, _) in CoordinatorError::ALL {
            assert_eq!(CoordinatorError::try_from(error.code()), Ok(*error));
        }
        for (error, _) in EngineError::ALL {
            assert_eq!(EngineError::try_from(error.code()), Ok(*error));
        }
        for unknown in [0, 5999, 6006, 6099, 7201, u32::MAX] {
            assert!(CoordinatorError::try_from(unknown).is_err());
            assert!(EngineError::try_from(unknown).is_err());
        }
    }
}
