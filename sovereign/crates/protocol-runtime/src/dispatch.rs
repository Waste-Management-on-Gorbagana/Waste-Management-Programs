use solana_account_info::AccountInfo;
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use sovereign_protocol_abi::{
    errors::CoordinatorError,
    events::EVENT_CPI_PREFIX,
    instructions::{CoordinatorInstruction, EngineInstruction},
};

use crate::RuntimeError;

#[cfg(all(test, not(feature = "business-settlement-fixture")))]
#[test]
fn business_drain_is_disabled_without_its_feature() {
    let ids = ProgramIds {
        coordinator: Pubkey::new_from_array([6; 32]),
        engine: Pubkey::new_from_array([5; 32]),
    };
    assert_eq!(
        process_engine(
            &ids.engine,
            &ids,
            &[],
            &sovereign_protocol_abi::business_settlement::ENGINE_FINALIZE_PREFIX
        ),
        Err(RuntimeError::Program(ProgramError::InvalidInstructionData))
    );
    assert_eq!(
        process_engine(
            &ids.engine,
            &ids,
            &[],
            &sovereign_protocol_abi::business_settlement::ENGINE_DRAIN_PREFIX
        ),
        Err(RuntimeError::Program(ProgramError::InvalidInstructionData))
    );
    assert_eq!(
        process_engine(
            &ids.engine,
            &ids,
            &[],
            &[
                sovereign_protocol_abi::business_settlement::ENGINE_PAGE_PREFIX.as_slice(),
                &0u32.to_le_bytes(),
            ]
            .concat()
        ),
        Err(RuntimeError::Program(ProgramError::InvalidInstructionData))
    );
}

#[derive(Debug, Clone, Copy)]
pub struct ProgramIds {
    pub coordinator: Pubkey,
    pub engine: Pubkey,
}

impl ProgramIds {
    fn validate(&self) -> Result<(), RuntimeError> {
        if self.coordinator == self.engine
            || self.coordinator == Pubkey::default()
            || self.engine == Pubkey::default()
        {
            return Err(RuntimeError::WrongProgram);
        }
        Ok(())
    }
}

pub fn process_coordinator(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    process_coordinator_configured(executing_program, ids, None, accounts, data)
}

pub fn process_coordinator_with_genesis(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    genesis_authority: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    process_coordinator_configured(
        executing_program,
        ids,
        Some(genesis_authority),
        accounts,
        data,
    )
}

fn process_coordinator_configured(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    genesis_authority: Option<&Pubkey>,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    ids.validate()?;
    if executing_program != &ids.coordinator {
        return Err(RuntimeError::WrongProgram);
    }
    #[cfg(any(
        feature = "owner-cleanup-sbf-fixture",
        feature = "production-lifecycle"
    ))]
    for (name, operation) in [
        ("close_owner_sovereign_v1", 0),
        ("close_owner_bin_array_v1", 1),
        ("finalize_owner_sovereign_v1", 2),
    ] {
        if data.get(..8) == Some(&sovereign_protocol_abi::discriminator("global", name)) {
            #[cfg(feature = "owner-cleanup-sbf-fixture")]
            validate_creation_fixture_ids(ids)?;
            #[cfg(feature = "production-lifecycle")]
            crate::creation_eligibility::validate_production_ids(ids)?;
            match operation {
                0 => {
                    crate::owner_close::execute_coordinator_owner_close(
                        executing_program,
                        ids,
                        accounts,
                        data,
                    )
                    .map_err(owner_close_error)?;
                }
                1 => {
                    crate::owner_page_cleanup::execute_coordinator_owner_page_close(
                        executing_program,
                        ids,
                        accounts,
                        data,
                    )?;
                }
                _ => {
                    crate::owner_final_cleanup::execute_coordinator_owner_final_cleanup(
                        executing_program,
                        ids,
                        accounts,
                        data,
                    )?;
                }
            }
            return Ok(());
        }
    }
    #[cfg(any(
        feature = "eligibility-management-sbf-fixture",
        feature = "production-lifecycle"
    ))]
    if data.get(..8)
        == Some(&sovereign_protocol_abi::discriminator(
            "global",
            "claim_owner_fees_v1",
        ))
    {
        #[cfg(feature = "eligibility-management-sbf-fixture")]
        validate_creation_fixture_ids(ids)?;
        #[cfg(feature = "production-lifecycle")]
        crate::creation_eligibility::validate_production_ids(ids)?;
        crate::fee_claim::execute_coordinator_owner_fee_claim(
            executing_program,
            ids,
            accounts,
            data,
        )?;
        return Ok(());
    }
    #[cfg(any(
        feature = "eligibility-management-sbf-fixture",
        feature = "production-lifecycle"
    ))]
    if data.get(..8)
        == Some(&sovereign_protocol_abi::discriminator(
            "global",
            "update_inventory_fee_policy_v1",
        ))
    {
        #[cfg(feature = "eligibility-management-sbf-fixture")]
        validate_creation_fixture_ids(ids)?;
        #[cfg(feature = "production-lifecycle")]
        crate::creation_eligibility::validate_production_ids(ids)?;
        crate::fee_policy::execute_coordinator_fee_policy_update(
            executing_program,
            &ids.coordinator,
            &ids.engine,
            accounts,
            data,
        )
        .map_err(RuntimeError::from)?;
        return Ok(());
    }
    #[cfg(any(
        feature = "eligibility-lifecycle-sbf-fixture",
        feature = "production-lifecycle"
    ))]
    for (name, buy) in [
        ("swap_buy_inventory_fee_policy_v1", true),
        ("swap_sell_inventory_fee_policy_v1", false),
    ] {
        if data.get(..8) == Some(&sovereign_protocol_abi::discriminator("global", name)) {
            #[cfg(feature = "eligibility-lifecycle-sbf-fixture")]
            validate_creation_fixture_ids(ids)?;
            #[cfg(feature = "production-lifecycle")]
            crate::creation_eligibility::validate_production_ids(ids)?;
            if buy {
                crate::fee_policy::execute_coordinator_fee_policy_buy(
                    executing_program,
                    ids,
                    accounts,
                    data,
                )
                .map_err(RuntimeError::from)?;
            } else {
                crate::fee_policy::execute_coordinator_fee_policy_sell(
                    executing_program,
                    ids,
                    accounts,
                    data,
                )
                .map_err(RuntimeError::from)?;
            }
            return Ok(());
        }
    }
    #[cfg(feature = "eligibility-sbf-fixture")]
    {
        if data.get(..8)
            == Some(&sovereign_protocol_abi::discriminator(
                "global",
                "create_sovereign_eligibility_v1",
            ))
        {
            validate_creation_fixture_ids(ids)?;
            let _completed =
                crate::creation_funding::eligibility::execute_eligibility_creation_checked(
                    executing_program,
                    ids,
                    accounts,
                    data,
                )?;
            return Ok(());
        }
        if data.get(..8)
            == Some(&sovereign_protocol_abi::discriminator(
                "global",
                "set_admin_token_decision_v1",
            ))
        {
            validate_creation_fixture_ids(ids)?;
            return crate::admin_eligibility::execute_admin_decision(
                executing_program,
                ids,
                accounts,
                data,
            );
        }
    }
    #[cfg(feature = "production-admin-eligibility")]
    if data.get(..8)
        == Some(&sovereign_protocol_abi::discriminator(
            "global",
            "set_admin_token_decision_v1",
        ))
    {
        return crate::admin_eligibility::execute_production_admin_decision(
            executing_program,
            ids,
            accounts,
            data,
        );
    }
    #[cfg(feature = "production-creation")]
    if data.get(..8)
        == Some(&sovereign_protocol_abi::discriminator(
            "global",
            "create_sovereign_eligibility_v1",
        ))
    {
        crate::creation_eligibility::validate_production_ids(ids)?;
        let _completed =
            crate::creation_funding::eligibility::execute_production_eligibility_creation_checked(
                executing_program,
                ids,
                accounts,
                data,
            )?;
        return Ok(());
    }
    #[cfg(feature = "creation-sbf-fixture")]
    if data.get(..8)
        == Some(&sovereign_protocol_abi::discriminator(
            "global",
            "create_sovereign_inventory_fee_policy_v1",
        ))
    {
        validate_creation_fixture_ids(ids)?;
        let _completed = crate::creation_funding::execute_coordinator_fee_policy_creation(
            executing_program,
            ids,
            accounts,
            data,
        )?;
        return Ok(());
    }
    if data.starts_with(&EVENT_CPI_PREFIX) {
        #[cfg(feature = "production-lifecycle")]
        if data.get(8..16)
            == Some(&sovereign_protocol_abi::discriminator(
                "event",
                "BinArrayAllocated",
            ))
        {
            crate::creation_eligibility::validate_production_ids(ids)?;
            return crate::bin_page_allocation::process_event_cpi(
                executing_program,
                ids,
                accounts,
                data,
            );
        }
        #[cfg(any(
            feature = "eligibility-management-sbf-fixture",
            feature = "production-lifecycle"
        ))]
        if data.get(8..16)
            == Some(&sovereign_protocol_abi::discriminator(
                "event",
                "OwnerSovereignFinalizedV1",
            ))
        {
            #[cfg(feature = "eligibility-management-sbf-fixture")]
            validate_creation_fixture_ids(ids)?;
            #[cfg(feature = "production-lifecycle")]
            crate::creation_eligibility::validate_production_ids(ids)?;
            return crate::owner_final_cleanup::process_owner_final_cleanup_event_cpi(
                executing_program,
                &ids.coordinator,
                accounts,
                data,
            );
        }
        #[cfg(any(
            feature = "eligibility-management-sbf-fixture",
            feature = "production-lifecycle"
        ))]
        if data.get(8..16)
            == Some(&sovereign_protocol_abi::discriminator(
                "event",
                "OwnerSovereignPageClosedV1",
            ))
        {
            #[cfg(feature = "eligibility-management-sbf-fixture")]
            validate_creation_fixture_ids(ids)?;
            #[cfg(feature = "production-lifecycle")]
            crate::creation_eligibility::validate_production_ids(ids)?;
            return crate::owner_page_cleanup::process_owner_page_close_event_cpi(
                executing_program,
                &ids.coordinator,
                accounts,
                data,
            );
        }
        #[cfg(any(
            feature = "eligibility-management-sbf-fixture",
            feature = "production-lifecycle"
        ))]
        if data.get(8..16)
            == Some(&sovereign_protocol_abi::discriminator(
                "event",
                "OwnerSovereignClosedV1",
            ))
        {
            #[cfg(feature = "eligibility-management-sbf-fixture")]
            validate_creation_fixture_ids(ids)?;
            #[cfg(feature = "production-lifecycle")]
            crate::creation_eligibility::validate_production_ids(ids)?;
            return crate::owner_close::process_owner_close_event_cpi(
                executing_program,
                &ids.coordinator,
                accounts,
                data,
            );
        }
        #[cfg(any(
            feature = "eligibility-management-sbf-fixture",
            feature = "production-lifecycle"
        ))]
        if data.get(8..16)
            == Some(&sovereign_protocol_abi::discriminator(
                "event",
                "OwnerFeesClaimedV1",
            ))
        {
            #[cfg(feature = "eligibility-management-sbf-fixture")]
            validate_creation_fixture_ids(ids)?;
            #[cfg(feature = "production-lifecycle")]
            crate::creation_eligibility::validate_production_ids(ids)?;
            return crate::fee_claim::process_owner_fee_claim_event_cpi(
                executing_program,
                &ids.coordinator,
                accounts,
                data,
            );
        }
        #[cfg(any(
            feature = "eligibility-management-sbf-fixture",
            feature = "production-lifecycle"
        ))]
        if data.get(8..16)
            == Some(&sovereign_protocol_abi::discriminator(
                "event",
                "InventoryFeePolicyUpdatedV1",
            ))
        {
            #[cfg(feature = "eligibility-management-sbf-fixture")]
            validate_creation_fixture_ids(ids)?;
            #[cfg(feature = "production-lifecycle")]
            crate::creation_eligibility::validate_production_ids(ids)?;
            return crate::fee_policy::process_fee_policy_event_cpi(
                executing_program,
                &ids.coordinator,
                accounts,
                data,
            );
        }
        #[cfg(any(
            feature = "eligibility-lifecycle-sbf-fixture",
            feature = "production-lifecycle"
        ))]
        for (name, buy) in [
            ("BuyInventoryFeePolicyExecutedV1", true),
            ("SellInventoryFeePolicyExecutedV1", false),
        ] {
            if data.get(8..16) == Some(&sovereign_protocol_abi::discriminator("event", name)) {
                #[cfg(feature = "eligibility-lifecycle-sbf-fixture")]
                validate_creation_fixture_ids(ids)?;
                #[cfg(feature = "production-lifecycle")]
                crate::creation_eligibility::validate_production_ids(ids)?;
                return if buy {
                    crate::fee_policy::process_fee_policy_buy_event_cpi(
                        executing_program,
                        &ids.coordinator,
                        accounts,
                        data,
                    )
                } else {
                    crate::fee_policy::process_fee_policy_sell_event_cpi(
                        executing_program,
                        &ids.coordinator,
                        accounts,
                        data,
                    )
                };
            }
        }
        #[cfg(feature = "production-creation")]
        if data.get(8..16)
            == Some(&sovereign_protocol_abi::discriminator(
                "event",
                "SovereignEligibilityCreatedV1",
            ))
        {
            #[cfg(test)]
            if ids.coordinator == Pubkey::new_from_array([6; 32])
                && ids.engine == Pubkey::new_from_array([5; 32])
            {
                return crate::creation_funding::eligibility::process_event_cpi(
                    executing_program,
                    ids,
                    accounts,
                    data,
                );
            }
            return crate::creation_funding::eligibility::process_production_event_cpi(
                executing_program,
                ids,
                accounts,
                data,
            );
        }
        #[cfg(all(feature = "creation-eligibility", not(feature = "production-creation")))]
        if data.get(8..16)
            == Some(&sovereign_protocol_abi::discriminator(
                "event",
                "SovereignEligibilityCreatedV1",
            ))
        {
            return crate::creation_funding::eligibility::process_event_cpi(
                executing_program,
                ids,
                accounts,
                data,
            );
        }
        #[cfg(all(
            feature = "admin-eligibility",
            not(feature = "production-admin-eligibility")
        ))]
        if data.get(8..16)
            == Some(&sovereign_protocol_abi::discriminator(
                "event",
                "AdminTokenDecisionChangedV1",
            ))
        {
            validate_creation_fixture_ids(ids)?;
            return crate::admin_eligibility::process_event(executing_program, ids, accounts, data);
        }
        #[cfg(feature = "production-admin-eligibility")]
        if data.get(8..16)
            == Some(&sovereign_protocol_abi::discriminator(
                "event",
                "AdminTokenDecisionChangedV1",
            ))
        {
            #[cfg(test)]
            if ids.coordinator == Pubkey::new_from_array([6; 32])
                && ids.engine == Pubkey::new_from_array([5; 32])
            {
                return crate::admin_eligibility::process_event(
                    executing_program,
                    ids,
                    accounts,
                    data,
                );
            }
            return crate::admin_eligibility::process_production_event(
                executing_program,
                ids,
                accounts,
                data,
            );
        }
        #[cfg(any(feature = "approval-sbf-fixture", feature = "production-registry"))]
        if crate::approval::is_registry_event(data) {
            #[cfg(feature = "approval-sbf-fixture")]
            validate_creation_fixture_ids(ids)?;
            #[cfg(feature = "production-registry")]
            crate::creation_eligibility::validate_production_ids(ids)?;
            return crate::approval::process_event(executing_program, ids, accounts, data);
        }
        #[cfg(feature = "creation-sbf-fixture")]
        if data.get(8..16)
            == Some(&sovereign_protocol_abi::discriminator(
                "event",
                "SovereignInventoryFeePolicyCreatedV1",
            ))
        {
            validate_creation_fixture_ids(ids)?;
            return crate::creation_funding::process_fee_policy_creation_event_cpi(
                executing_program,
                &ids.coordinator,
                accounts,
                data,
            );
        }
        if data.get(8..16)
            == Some(&sovereign_protocol_abi::discriminator(
                "event",
                "ProtocolInitialized",
            ))
        {
            return crate::initialization::process_initialized_event_cpi(
                executing_program,
                &ids.coordinator,
                accounts,
                data,
            );
        }
        if data.get(8..16)
            == Some(&sovereign_protocol_abi::discriminator(
                "event",
                "BuyExecuted",
            ))
        {
            return crate::coordinator_buy::process_buy_event_cpi(
                executing_program,
                &ids.coordinator,
                accounts,
                data,
            );
        }
        return crate::coordinator_sell::process_sell_event_cpi(
            executing_program,
            &ids.coordinator,
            accounts,
            data,
        );
    }
    let instruction = CoordinatorInstruction::decode(data)
        .map_err(|_| RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData))?;
    match instruction {
        #[cfg(feature = "approval-sbf-fixture")]
        CoordinatorInstruction::SetVettedLauncher { .. }
        | CoordinatorInstruction::SetLauncherVerifier { .. }
        | CoordinatorInstruction::SetApprovedToken { .. } => {
            validate_creation_fixture_ids(ids)?;
            crate::approval::process(executing_program, ids, accounts, data)
        }
        #[cfg(feature = "production-registry")]
        CoordinatorInstruction::SetVettedLauncher { .. }
        | CoordinatorInstruction::SetLauncherVerifier { .. }
        | CoordinatorInstruction::SetApprovedToken { .. } => {
            crate::approval::process_production(executing_program, ids, accounts, data)
        }
        CoordinatorInstruction::InitializeProtocol { .. } => {
            let genesis_authority = genesis_authority
                .ok_or(RuntimeError::Program(ProgramError::InvalidInstructionData))?;
            crate::initialization::initialize_protocol(
                executing_program,
                ids,
                genesis_authority,
                accounts,
                data,
            )?;
            Ok(())
        }
        CoordinatorInstruction::SwapBuy { .. } => {
            crate::coordinator_buy::execute_coordinator_buy(
                executing_program,
                &ids.coordinator,
                &ids.engine,
                accounts,
                data,
            )?;
            Ok(())
        }
        CoordinatorInstruction::SwapSell { .. } => {
            crate::coordinator_sell::execute_coordinator_sell(
                executing_program,
                &ids.coordinator,
                &ids.engine,
                accounts,
                data,
            )?;
            Ok(())
        }
        #[cfg(feature = "production-lifecycle")]
        CoordinatorInstruction::AllocateBinPage { .. } => {
            crate::creation_eligibility::validate_production_ids(ids)?;
            crate::bin_page_allocation::execute_coordinator_allocate_bin_page(
                executing_program,
                ids,
                accounts,
                data,
            )?;
            Ok(())
        }
        _ => Err(RuntimeError::Program(ProgramError::InvalidInstructionData)),
    }
}

pub fn process_engine(
    executing_program: &Pubkey,
    ids: &ProgramIds,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> Result<(), RuntimeError> {
    ids.validate()?;
    if executing_program != &ids.engine {
        return Err(RuntimeError::WrongProgram);
    }
    #[cfg(any(
        feature = "owner-cleanup-sbf-fixture",
        feature = "production-lifecycle"
    ))]
    for (name, operation) in [
        ("drain_owner_pool_v1", 0),
        ("close_owner_bin_array_v1", 1),
        ("close_owner_pool_and_vaults_v1", 2),
    ] {
        if data.get(..8) == Some(&sovereign_protocol_abi::discriminator("global", name)) {
            #[cfg(feature = "owner-cleanup-sbf-fixture")]
            validate_creation_fixture_ids(ids)?;
            #[cfg(feature = "production-lifecycle")]
            crate::creation_eligibility::validate_production_ids(ids)?;
            match operation {
                0 => {
                    let _drained = crate::owner_close::execute_engine_owner_drain(
                        executing_program,
                        ids,
                        accounts,
                        data,
                    )?;
                }
                1 => {
                    crate::owner_page_cleanup::execute_engine_owner_page_close(
                        executing_program,
                        ids,
                        accounts,
                        data,
                    )?;
                }
                _ => {
                    crate::owner_final_cleanup::execute_engine_owner_final_cleanup(
                        executing_program,
                        ids,
                        accounts,
                        data,
                    )?;
                }
            }
            return Ok(());
        }
    }
    #[cfg(any(
        feature = "eligibility-management-sbf-fixture",
        feature = "production-lifecycle"
    ))]
    if data.get(..8)
        == Some(&sovereign_protocol_abi::discriminator(
            "global",
            "claim_owner_fees_v1",
        ))
    {
        #[cfg(feature = "eligibility-management-sbf-fixture")]
        validate_creation_fixture_ids(ids)?;
        #[cfg(feature = "production-lifecycle")]
        crate::creation_eligibility::validate_production_ids(ids)?;
        crate::fee_claim::execute_engine_owner_fee_claim(executing_program, ids, accounts, data)?;
        return Ok(());
    }
    #[cfg(any(
        feature = "eligibility-management-sbf-fixture",
        feature = "production-lifecycle"
    ))]
    if data.get(..8)
        == Some(&sovereign_protocol_abi::discriminator(
            "global",
            "set_inventory_fee_policy_v1",
        ))
    {
        #[cfg(feature = "eligibility-management-sbf-fixture")]
        validate_creation_fixture_ids(ids)?;
        #[cfg(feature = "production-lifecycle")]
        crate::creation_eligibility::validate_production_ids(ids)?;
        crate::fee_policy::execute_engine_fee_policy_update(
            executing_program,
            &ids.engine,
            &ids.coordinator,
            accounts,
            data,
        )
        .map_err(RuntimeError::from)?;
        return Ok(());
    }
    #[cfg(any(
        feature = "eligibility-lifecycle-sbf-fixture",
        feature = "production-lifecycle"
    ))]
    for (name, buy) in [
        ("buy_inventory_fee_policy_v1", true),
        ("sell_inventory_fee_policy_v1", false),
    ] {
        if data.get(..8) == Some(&sovereign_protocol_abi::discriminator("global", name)) {
            #[cfg(feature = "eligibility-lifecycle-sbf-fixture")]
            validate_creation_fixture_ids(ids)?;
            #[cfg(feature = "production-lifecycle")]
            crate::creation_eligibility::validate_production_ids(ids)?;
            if buy {
                let _settled = crate::fee_policy::execute_engine_fee_policy_buy(
                    executing_program,
                    ids,
                    accounts,
                    data,
                )
                .map_err(RuntimeError::from)?;
            } else {
                let _settled = crate::fee_policy::execute_engine_fee_policy_sell(
                    executing_program,
                    ids,
                    accounts,
                    data,
                )
                .map_err(RuntimeError::from)?;
            }
            return Ok(());
        }
    }
    #[cfg(feature = "business-settlement-fixture")]
    if data == sovereign_protocol_abi::business_settlement::ENGINE_DRAIN_PREFIX {
        return crate::business_settlement::drain::engine(executing_program, ids, accounts);
    }
    #[cfg(feature = "business-settlement-fixture")]
    if data == sovereign_protocol_abi::business_settlement::ENGINE_FINALIZE_PREFIX {
        return crate::business_settlement::finalize::engine(executing_program, ids, accounts);
    }
    #[cfg(feature = "business-settlement-fixture")]
    if data.starts_with(&sovereign_protocol_abi::business_settlement::ENGINE_PAGE_PREFIX) {
        return crate::business_settlement::pages::engine(executing_program, ids, accounts, data);
    }
    #[cfg(feature = "business-cleanup-fixture")]
    if data == sovereign_protocol_abi::business_cleanup::ENGINE_PREFIX {
        validate_creation_fixture_ids(ids)?;
        return crate::business_cleanup::engine(executing_program, ids, accounts);
    }
    #[cfg(any(feature = "creation-sbf-fixture", feature = "production-creation"))]
    {
        if data.get(..8)
            == Some(&sovereign_protocol_abi::discriminator(
                "global",
                "initialize_pool_inventory_fee_policy_v1",
            ))
        {
            #[cfg(feature = "creation-sbf-fixture")]
            validate_creation_fixture_ids(ids)?;
            #[cfg(feature = "production-creation")]
            crate::creation_eligibility::validate_production_ids(ids)?;
            let _published =
                crate::engine_initialization::execute_engine_fee_policy_initialization(
                    executing_program,
                    ids,
                    accounts,
                    data,
                )?;
            return Ok(());
        }
        if data.get(..8)
            == Some(&sovereign_protocol_abi::discriminator(
                "global",
                "initialize_ownership_v1",
            ))
        {
            #[cfg(feature = "creation-sbf-fixture")]
            validate_creation_fixture_ids(ids)?;
            #[cfg(feature = "production-creation")]
            crate::creation_eligibility::validate_production_ids(ids)?;
            crate::engine_initialization::initialize_engine_ownership_checked(
                executing_program,
                ids,
                accounts,
                data,
            )?;
            return Ok(());
        }
    }
    let instruction = EngineInstruction::decode(data)
        .map_err(|_| RuntimeError::Program(ProgramError::InvalidInstructionData))?;
    match instruction {
        EngineInstruction::Buy { .. } => {
            crate::buy_settlement::settle_engine_buy(
                executing_program,
                &ids.engine,
                &ids.coordinator,
                accounts,
                data,
            )?;
            Ok(())
        }
        EngineInstruction::Sell { .. } => {
            crate::sell_settlement::settle_engine_sell(
                executing_program,
                &ids.engine,
                &ids.coordinator,
                accounts,
                data,
            )?;
            Ok(())
        }
        #[cfg(feature = "production-lifecycle")]
        EngineInstruction::AllocateBinPage { .. } => {
            crate::creation_eligibility::validate_production_ids(ids)?;
            crate::bin_page_allocation::execute_engine_allocate_bin_page(
                executing_program,
                ids,
                accounts,
                data,
            )?;
            Ok(())
        }
        _ => Err(RuntimeError::Program(ProgramError::InvalidInstructionData)),
    }
}

#[cfg(any(feature = "creation-sbf-fixture", feature = "admin-eligibility"))]
pub(crate) fn validate_creation_fixture_ids(ids: &ProgramIds) -> Result<(), RuntimeError> {
    if ids.coordinator != Pubkey::new_from_array([6; 32])
        || ids.engine != Pubkey::new_from_array([5; 32])
    {
        return Err(RuntimeError::WrongProgram);
    }
    Ok(())
}

#[cfg(any(
    feature = "owner-cleanup-sbf-fixture",
    feature = "production-lifecycle"
))]
fn owner_close_error(error: crate::ownership::OwnershipOperationError) -> RuntimeError {
    use crate::ownership::{OwnershipError, OwnershipOperationError};
    match error {
        OwnershipOperationError::Runtime(error) => error,
        OwnershipOperationError::Ownership(error) => match error {
            OwnershipError::MissingSignature => {
                RuntimeError::Program(ProgramError::MissingRequiredSignature)
            }
            OwnershipError::NotOwner => {
                RuntimeError::Coordinator(CoordinatorError::UnauthorizedCreator)
            }
            OwnershipError::Closed => RuntimeError::Coordinator(CoordinatorError::SovereignClosed),
            OwnershipError::PermanentlyLocked => {
                RuntimeError::Coordinator(CoordinatorError::InvalidLifecycleTransition)
            }
            _ => RuntimeError::Program(ProgramError::InvalidArgument),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_protocol_abi::{
        account_metas::MetaError, discriminator, instructions::TransferFeeQuote,
    };

    fn ids() -> ProgramIds {
        ProgramIds {
            coordinator: Pubkey::new_from_array([6; 32]),
            engine: Pubkey::new_from_array([5; 32]),
        }
    }

    #[cfg(all(
        feature = "creation-eligibility",
        not(feature = "eligibility-sbf-fixture"),
        not(feature = "production-creation"),
        not(feature = "production-admin-eligibility")
    ))]
    #[test]
    fn shared_eligibility_does_not_enable_mutations_or_other_identities() {
        let fixture = ids();
        let other = ProgramIds {
            coordinator: Pubkey::new_from_array([9; 32]),
            ..fixture
        };
        assert_eq!(validate_creation_fixture_ids(&fixture), Ok(()));
        assert_eq!(
            validate_creation_fixture_ids(&other),
            Err(RuntimeError::WrongProgram)
        );
        for name in [
            "create_sovereign_eligibility_v1",
            "set_admin_token_decision_v1",
        ] {
            assert_eq!(
                process_coordinator(
                    &fixture.coordinator,
                    &fixture,
                    &[],
                    &discriminator("global", name)
                ),
                Err(RuntimeError::Coordinator(
                    CoordinatorError::InvalidInstructionData
                ))
            );
        }
        for name in [
            "SovereignEligibilityCreatedV1",
            "AdminTokenDecisionChangedV1",
        ] {
            let data = [EVENT_CPI_PREFIX.as_slice(), &discriminator("event", name)].concat();
            assert_eq!(
                process_coordinator(&other.coordinator, &other, &[], &data),
                Err(RuntimeError::WrongProgram)
            );
            assert!(process_coordinator(&fixture.coordinator, &fixture, &[], &data).is_err());
        }
        assert_eq!(
            crate::creation_funding::check_legacy_creation_policy(),
            Err(ProgramError::InvalidInstructionData)
        );
    }

    #[cfg(feature = "production-creation")]
    #[test]
    fn production_creation_dispatch_is_opt_in_and_identity_pinned() {
        let verifier = Pubkey::from_str_const(env!("SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID"));
        let (ids, alternate) = crate::creation_eligibility::tests::production_test_ids(verifier);
        let create = discriminator("global", "create_sovereign_eligibility_v1");
        assert_eq!(
            process_coordinator(&ids.coordinator, &ids, &[], &create),
            Err(RuntimeError::Metas(MetaError::AccountCount))
        );
        let wrong = ProgramIds {
            engine: alternate,
            ..ids
        };
        assert_eq!(
            process_coordinator(&ids.coordinator, &wrong, &[], &create),
            Err(RuntimeError::WrongProgram)
        );
        for (name, data) in [
            (
                "initialize_pool_inventory_fee_policy_v1",
                discriminator("global", "initialize_pool_inventory_fee_policy_v1").to_vec(),
            ),
            (
                "initialize_ownership_v1",
                sovereign_protocol_abi::instructions::EngineOwnershipInitializeInstruction::InitializeOwnershipV1 {}.encode().unwrap(),
            ),
        ] {
            assert_eq!(
                process_engine(&ids.engine, &wrong, &[], &data),
                Err(RuntimeError::WrongProgram),
                "{name}"
            );
            assert!(
                process_engine(&ids.engine, &ids, &[], &data).is_err(),
                "{name}"
            );
        }
        assert_eq!(
            process_coordinator(
                &ids.coordinator,
                &ids,
                &[],
                &discriminator("global", "set_admin_token_decision_v1")
            ),
            Err(RuntimeError::Metas(MetaError::AccountCount))
        );
    }

    #[cfg(feature = "production-lifecycle")]
    #[test]
    fn production_lifecycle_routes_are_identity_pinned() {
        let verifier = Pubkey::from_str_const(env!("SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID"));
        let (ids, alternate) = crate::creation_eligibility::tests::production_test_ids(verifier);
        let wrong = ProgramIds {
            engine: alternate,
            ..ids
        };
        let mut operations = alloc::vec::Vec::new();
        for (coordinator, name) in [
            (true, "swap_buy_inventory_fee_policy_v1"),
            (true, "swap_sell_inventory_fee_policy_v1"),
            (false, "buy_inventory_fee_policy_v1"),
            (false, "sell_inventory_fee_policy_v1"),
            (true, "claim_owner_fees_v1"),
            (false, "claim_owner_fees_v1"),
            (true, "update_inventory_fee_policy_v1"),
            (false, "set_inventory_fee_policy_v1"),
            (true, "close_owner_sovereign_v1"),
            (true, "close_owner_bin_array_v1"),
            (true, "finalize_owner_sovereign_v1"),
            (false, "drain_owner_pool_v1"),
            (false, "close_owner_bin_array_v1"),
            (false, "close_owner_pool_and_vaults_v1"),
        ] {
            operations.push((coordinator, discriminator("global", name).to_vec()));
        }
        operations.push((
            true,
            CoordinatorInstruction::AllocateBinPage { page_index: 0 }
                .encode()
                .unwrap(),
        ));
        operations.push((
            false,
            EngineInstruction::AllocateBinPage { page_index: 0 }
                .encode()
                .unwrap(),
        ));
        for (coordinator, data) in operations {
            let route = |ids: &ProgramIds| {
                if coordinator {
                    process_coordinator(&ids.coordinator, ids, &[], &data)
                } else {
                    process_engine(&ids.engine, ids, &[], &data)
                }
            };
            let disabled_error = if coordinator {
                RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData)
            } else {
                RuntimeError::Program(ProgramError::InvalidInstructionData)
            };
            assert_ne!(route(&ids), Err(disabled_error), "{data:?}");
            assert_eq!(route(&wrong), Err(RuntimeError::WrongProgram), "{data:?}");
        }

        for name in [
            "BuyInventoryFeePolicyExecutedV1",
            "SellInventoryFeePolicyExecutedV1",
            "InventoryFeePolicyUpdatedV1",
            "OwnerFeesClaimedV1",
            "OwnerSovereignClosedV1",
            "OwnerSovereignPageClosedV1",
            "OwnerSovereignFinalizedV1",
        ] {
            let data = [EVENT_CPI_PREFIX.as_slice(), &discriminator("event", name)].concat();
            assert_eq!(
                process_coordinator(&ids.coordinator, &wrong, &[], &data),
                Err(RuntimeError::WrongProgram),
                "{name}"
            );
        }
    }

    #[cfg(all(
        feature = "production-admin-eligibility",
        not(feature = "production-creation")
    ))]
    #[test]
    fn production_admin_decision_dispatch_is_opt_in_and_identity_pinned() {
        let verifier = Pubkey::from_str_const(env!("SOVEREIGN_DUMPSTER_VERIFIER_PROGRAM_ID"));
        let (ids, alternate) = crate::creation_eligibility::tests::production_test_ids(verifier);
        let decision = discriminator("global", "set_admin_token_decision_v1");
        assert_eq!(
            process_coordinator(&ids.coordinator, &ids, &[], &decision),
            Err(RuntimeError::Metas(MetaError::AccountCount))
        );
        let wrong = ProgramIds {
            engine: alternate,
            ..ids
        };
        assert_eq!(
            process_coordinator(&ids.coordinator, &wrong, &[], &decision),
            Err(RuntimeError::WrongProgram)
        );
        let event = [
            EVENT_CPI_PREFIX.as_slice(),
            &discriminator("event", "AdminTokenDecisionChangedV1"),
        ]
        .concat();
        assert_ne!(
            process_coordinator(&ids.coordinator, &ids, &[], &event),
            Err(RuntimeError::Program(ProgramError::InvalidInstructionData))
        );
        assert_eq!(
            process_coordinator(&ids.coordinator, &wrong, &[], &event),
            Err(RuntimeError::WrongProgram)
        );
        assert_eq!(
            process_coordinator(
                &ids.coordinator,
                &ids,
                &[],
                &discriminator("global", "create_sovereign_eligibility_v1")
            ),
            Err(RuntimeError::Coordinator(
                CoordinatorError::InvalidInstructionData
            ))
        );
    }

    #[test]
    fn eligibility_sbf_routes_require_disposable_identities() {
        let ids = ids();
        for name in [
            "create_sovereign_eligibility_v1",
            "set_admin_token_decision_v1",
        ] {
            let data = discriminator("global", name);
            let wrong = ProgramIds {
                engine: Pubkey::new_from_array([9; 32]),
                ..ids
            };
            assert_eq!(
                process_coordinator(&ids.coordinator, &wrong, &[], &data),
                Err(
                    if cfg!(feature = "eligibility-sbf-fixture")
                        || (cfg!(feature = "production-creation")
                            && name == "create_sovereign_eligibility_v1")
                        || (cfg!(feature = "production-admin-eligibility")
                            && name == "set_admin_token_decision_v1")
                    {
                        RuntimeError::WrongProgram
                    } else {
                        RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData)
                    }
                )
            );
            assert_eq!(
                process_coordinator(&ids.engine, &ids, &[], &data),
                Err(RuntimeError::WrongProgram)
            );
        }
    }

    #[test]
    fn creation_fixture_routes_are_opt_in_and_identity_bound() {
        let ids = ids();
        let coordinator_data =
            discriminator("global", "create_sovereign_inventory_fee_policy_v1").to_vec();
        for data in [
            discriminator("global", "initialize_pool_inventory_fee_policy_v1").to_vec(),
            discriminator("global", "initialize_ownership_v1").to_vec(),
        ] {
            let wrong = ProgramIds {
                coordinator: Pubkey::new_from_array([9; 32]),
                ..ids
            };
            #[cfg(any(feature = "creation-sbf-fixture", feature = "production-creation"))]
            assert_eq!(
                process_engine(&ids.engine, &wrong, &[], &data),
                Err(RuntimeError::WrongProgram)
            );
            #[cfg(not(any(feature = "creation-sbf-fixture", feature = "production-creation")))]
            assert_eq!(
                process_engine(&ids.engine, &wrong, &[], &data),
                Err(RuntimeError::Program(ProgramError::InvalidInstructionData))
            );
        }

        let wrong = ProgramIds {
            engine: Pubkey::new_from_array([9; 32]),
            ..ids
        };
        #[cfg(feature = "creation-sbf-fixture")]
        {
            assert_eq!(
                process_coordinator(&ids.coordinator, &wrong, &[], &coordinator_data),
                Err(RuntimeError::WrongProgram)
            );
            let data = sovereign_protocol_abi::instructions::EngineOwnershipInitializeInstruction::InitializeOwnershipV1 {}.encode().unwrap();
            assert_eq!(
                process_engine(&ids.engine, &ids, &[], &data),
                Err(RuntimeError::Metas(MetaError::AccountCount))
            );
        }
        #[cfg(not(feature = "creation-sbf-fixture"))]
        assert_eq!(
            process_coordinator(&ids.coordinator, &wrong, &[], &coordinator_data),
            Err(RuntimeError::Coordinator(
                CoordinatorError::InvalidInstructionData
            ))
        );
        #[cfg(feature = "production-creation")]
        {
            let data = sovereign_protocol_abi::instructions::EngineOwnershipInitializeInstruction::InitializeOwnershipV1 {}.encode().unwrap();
            assert_eq!(
                process_engine(&ids.engine, &ids, &[], &data),
                Err(RuntimeError::WrongProgram)
            );
        }
    }

    #[test]
    fn approval_routes_are_separately_opt_in_and_identity_bound() {
        let ids = ids();
        for instruction in [
            CoordinatorInstruction::SetVettedLauncher {
                active: true,
                approval_metadata_hash: [0; 32],
            },
            CoordinatorInstruction::SetLauncherVerifier {
                verifier_version: 1,
                active: true,
                approval_metadata_hash: [0; 32],
            },
            CoordinatorInstruction::SetApprovedToken {
                activate: true,
                expected_generation: 0,
            },
        ] {
            let data = instruction.encode().unwrap();
            let expected = if cfg!(feature = "approval-sbf-fixture") {
                RuntimeError::Metas(MetaError::AccountCount)
            } else if cfg!(feature = "production-registry") {
                RuntimeError::WrongProgram
            } else {
                RuntimeError::Program(ProgramError::InvalidInstructionData)
            };
            assert_eq!(
                process_coordinator(&ids.coordinator, &ids, &[], &data),
                Err(expected)
            );
            let wrong = ProgramIds {
                engine: Pubkey::new_from_array([99; 32]),
                ..ids
            };
            let expected = if cfg!(any(
                feature = "approval-sbf-fixture",
                feature = "production-registry"
            )) {
                RuntimeError::WrongProgram
            } else {
                RuntimeError::Program(ProgramError::InvalidInstructionData)
            };
            assert_eq!(
                process_coordinator(&ids.coordinator, &wrong, &[], &data),
                Err(expected)
            );
        }
    }

    #[test]
    fn lifecycle_trades_and_events_are_separately_opt_in_and_identity_bound() {
        let ids = ids();
        let wrong = ProgramIds {
            engine: Pubkey::new_from_array([99; 32]),
            ..ids
        };
        for (coordinator, names) in [
            (
                true,
                [
                    "swap_buy_inventory_fee_policy_v1",
                    "swap_sell_inventory_fee_policy_v1",
                ],
            ),
            (
                false,
                [
                    "buy_inventory_fee_policy_v1",
                    "sell_inventory_fee_policy_v1",
                ],
            ),
        ] {
            for name in names {
                let mut data = discriminator("global", name).to_vec();
                data.resize(52, 0);
                let route = |ids: &ProgramIds| {
                    if coordinator {
                        process_coordinator(&ids.coordinator, ids, &[], &data)
                    } else {
                        process_engine(&ids.engine, ids, &[], &data)
                    }
                };
                let closed = if coordinator {
                    RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData)
                } else {
                    RuntimeError::Program(ProgramError::InvalidInstructionData)
                };
                if cfg!(feature = "production-lifecycle") {
                    assert_eq!(route(&ids), Err(RuntimeError::WrongProgram), "{name}");
                    assert_eq!(route(&wrong), Err(RuntimeError::WrongProgram), "{name}");
                } else if cfg!(feature = "eligibility-lifecycle-sbf-fixture") {
                    assert_eq!(route(&wrong), Err(RuntimeError::WrongProgram), "{name}");
                    let expected = if coordinator {
                        RuntimeError::Program(ProgramError::UnsupportedSysvar)
                    } else {
                        RuntimeError::Metas(MetaError::AccountCount)
                    };
                    assert_eq!(route(&ids), Err(expected), "{name}");
                } else {
                    assert_eq!(route(&ids), Err(closed.clone()), "{name}");
                    assert_eq!(route(&wrong), Err(closed), "{name}");
                }
            }
        }
        for event in [
            "BuyInventoryFeePolicyExecutedV1",
            "SellInventoryFeePolicyExecutedV1",
        ] {
            let mut data = EVENT_CPI_PREFIX.to_vec();
            data.extend_from_slice(&discriminator("event", event));
            assert_eq!(
                process_coordinator(&ids.coordinator, &wrong, &[], &data),
                Err(
                    if cfg!(feature = "eligibility-lifecycle-sbf-fixture")
                        || cfg!(feature = "production-lifecycle")
                    {
                        RuntimeError::WrongProgram
                    } else {
                        RuntimeError::Metas(MetaError::AccountCount)
                    }
                ),
            );
        }
    }

    #[test]
    fn fee_policy_management_routes_are_opt_in_and_identity_bound() {
        let ids = ids();
        let wrong = ProgramIds {
            engine: Pubkey::new_from_array([99; 32]),
            ..ids
        };
        for (coordinator, name) in [
            (true, "update_inventory_fee_policy_v1"),
            (false, "set_inventory_fee_policy_v1"),
        ] {
            let data = discriminator("global", name);
            let route = |ids: &ProgramIds| {
                if coordinator {
                    process_coordinator(&ids.coordinator, ids, &[], &data)
                } else {
                    process_engine(&ids.engine, ids, &[], &data)
                }
            };
            if cfg!(feature = "production-lifecycle") {
                assert_eq!(route(&ids), Err(RuntimeError::WrongProgram), "{name}");
                assert_eq!(route(&wrong), Err(RuntimeError::WrongProgram), "{name}");
            } else if cfg!(feature = "eligibility-management-sbf-fixture") {
                assert_eq!(route(&wrong), Err(RuntimeError::WrongProgram), "{name}");
                assert_eq!(
                    route(&ids),
                    Err(RuntimeError::Program(ProgramError::UnsupportedSysvar)),
                    "{name}"
                );
            } else {
                let expected = if coordinator {
                    RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData)
                } else {
                    RuntimeError::Program(ProgramError::InvalidInstructionData)
                };
                assert_eq!(route(&ids), Err(expected.clone()), "{name}");
                assert_eq!(route(&wrong), Err(expected), "{name}");
            }
        }
        let mut event = EVENT_CPI_PREFIX.to_vec();
        event.extend_from_slice(&discriminator("event", "InventoryFeePolicyUpdatedV1"));
        assert_eq!(
            process_coordinator(&ids.coordinator, &wrong, &[], &event),
            Err(
                if cfg!(feature = "eligibility-management-sbf-fixture")
                    || cfg!(feature = "production-lifecycle")
                {
                    RuntimeError::WrongProgram
                } else {
                    RuntimeError::Metas(MetaError::AccountCount)
                }
            )
        );
        assert_eq!(
            process_coordinator(&ids.coordinator, &ids, &[], &event),
            Err(if cfg!(feature = "production-lifecycle") {
                RuntimeError::WrongProgram
            } else {
                RuntimeError::Metas(MetaError::AccountCount)
            })
        );
    }

    #[test]
    fn owner_fee_claim_routes_are_opt_in_and_identity_bound() {
        let ids = ids();
        let wrong = ProgramIds {
            engine: Pubkey::new_from_array([99; 32]),
            ..ids
        };
        let data = discriminator("global", "claim_owner_fees_v1");
        for coordinator in [true, false] {
            let route = |ids: &ProgramIds| {
                if coordinator {
                    process_coordinator(&ids.coordinator, ids, &[], &data)
                } else {
                    process_engine(&ids.engine, ids, &[], &data)
                }
            };
            if cfg!(feature = "production-lifecycle") {
                assert_eq!(route(&ids), Err(RuntimeError::WrongProgram));
                assert_eq!(route(&wrong), Err(RuntimeError::WrongProgram));
            } else if cfg!(feature = "eligibility-management-sbf-fixture") {
                assert_eq!(route(&wrong), Err(RuntimeError::WrongProgram));
                assert_eq!(
                    route(&ids),
                    Err(RuntimeError::Metas(MetaError::AccountCount))
                );
            } else {
                let expected = if coordinator {
                    RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData)
                } else {
                    RuntimeError::Program(ProgramError::InvalidInstructionData)
                };
                assert_eq!(route(&ids), Err(expected.clone()));
                assert_eq!(route(&wrong), Err(expected));
            }
        }
    }

    #[test]
    fn owner_cleanup_routes_are_opt_in_and_identity_bound() {
        use sovereign_protocol_abi::instructions::{
            CoordinatorOwnerCloseInstruction, CoordinatorOwnerFinalCleanupInstruction,
            CoordinatorOwnerPageCloseInstruction, EngineOwnerCloseInstruction,
            EngineOwnerFinalCleanupInstruction, EngineOwnerPageCloseInstruction,
        };
        let ids = ids();
        let instructions = [
            (
                true,
                true,
                CoordinatorOwnerCloseInstruction::CloseOwnerSovereignV1 {}
                    .encode()
                    .unwrap(),
            ),
            (
                true,
                false,
                CoordinatorOwnerPageCloseInstruction::CloseOwnerBinArrayV1 { page_index: 0 }
                    .encode()
                    .unwrap(),
            ),
            (
                true,
                false,
                CoordinatorOwnerFinalCleanupInstruction::FinalizeOwnerSovereignV1 {}
                    .encode()
                    .unwrap(),
            ),
            (
                false,
                true,
                EngineOwnerCloseInstruction::DrainOwnerPoolV1 {}
                    .encode()
                    .unwrap(),
            ),
            (
                false,
                false,
                EngineOwnerPageCloseInstruction::CloseOwnerBinArrayV1 { page_index: 0 }
                    .encode()
                    .unwrap(),
            ),
            (
                false,
                false,
                EngineOwnerFinalCleanupInstruction::CloseOwnerPoolAndVaultsV1 {}
                    .encode()
                    .unwrap(),
            ),
        ];
        for (coordinator, reads_sysvars_first, data) in instructions {
            let route = |ids: &ProgramIds, data: &[u8]| {
                if coordinator {
                    process_coordinator(&ids.coordinator, ids, &[], data)
                } else {
                    process_engine(&ids.engine, ids, &[], data)
                }
            };
            for wrong in [
                ProgramIds {
                    coordinator: Pubkey::new_from_array([98; 32]),
                    ..ids
                },
                ProgramIds {
                    engine: Pubkey::new_from_array([99; 32]),
                    ..ids
                },
            ] {
                let expected = if cfg!(feature = "owner-cleanup-sbf-fixture")
                    || cfg!(feature = "production-lifecycle")
                {
                    RuntimeError::WrongProgram
                } else if coordinator {
                    RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData)
                } else {
                    RuntimeError::Program(ProgramError::InvalidInstructionData)
                };
                assert_eq!(route(&wrong, &data), Err(expected));
            }
            if cfg!(feature = "production-lifecycle") {
                assert_eq!(route(&ids, &data), Err(RuntimeError::WrongProgram));
            } else if cfg!(feature = "owner-cleanup-sbf-fixture") {
                let expected = if reads_sysvars_first {
                    RuntimeError::Program(ProgramError::UnsupportedSysvar)
                } else {
                    RuntimeError::Metas(MetaError::AccountCount)
                };
                assert_eq!(route(&ids, &data), Err(expected));
                let mut malformed = data.clone();
                malformed.push(0);
                let error = route(&ids, &malformed).unwrap_err();
                assert!(
                    matches!(error, RuntimeError::Abi(_))
                        || (reads_sysvars_first
                            && error == RuntimeError::Program(ProgramError::UnsupportedSysvar))
                );
            } else {
                let expected = if coordinator {
                    RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData)
                } else {
                    RuntimeError::Program(ProgramError::InvalidInstructionData)
                };
                assert_eq!(route(&ids, &data), Err(expected));
            }
        }
    }

    #[cfg(any(
        feature = "owner-cleanup-sbf-fixture",
        feature = "production-lifecycle"
    ))]
    #[test]
    fn owner_close_dispatch_preserves_authorization_failures() {
        use crate::ownership::{OwnershipError, OwnershipOperationError};
        for (error, expected) in [
            (
                OwnershipError::MissingSignature,
                RuntimeError::Program(ProgramError::MissingRequiredSignature),
            ),
            (
                OwnershipError::NotOwner,
                RuntimeError::Coordinator(CoordinatorError::UnauthorizedCreator),
            ),
            (
                OwnershipError::Closed,
                RuntimeError::Coordinator(CoordinatorError::SovereignClosed),
            ),
            (
                OwnershipError::PermanentlyLocked,
                RuntimeError::Coordinator(CoordinatorError::InvalidLifecycleTransition),
            ),
        ] {
            assert_eq!(
                owner_close_error(OwnershipOperationError::Ownership(error)),
                expected
            );
        }
        let error = RuntimeError::Program(ProgramError::AccountBorrowFailed);
        assert_eq!(
            owner_close_error(OwnershipOperationError::Runtime(error.clone())),
            error
        );
    }

    #[cfg(not(feature = "production-lifecycle"))]
    #[test]
    fn owner_close_event_fixture_is_identity_bound() {
        let ids = ids();
        let wrong = ProgramIds {
            engine: Pubkey::new_from_array([99; 32]),
            ..ids
        };
        let mut data = EVENT_CPI_PREFIX.to_vec();
        data.extend_from_slice(&discriminator("event", "OwnerSovereignClosedV1"));
        assert_eq!(
            process_coordinator(&ids.coordinator, &wrong, &[], &data),
            Err(if cfg!(feature = "eligibility-management-sbf-fixture") {
                RuntimeError::WrongProgram
            } else {
                RuntimeError::Metas(MetaError::AccountCount)
            })
        );
        assert_eq!(
            process_coordinator(&ids.coordinator, &ids, &[], &data),
            Err(RuntimeError::Metas(MetaError::AccountCount))
        );
    }

    #[cfg(not(feature = "production-lifecycle"))]
    #[test]
    fn owner_page_close_event_fixture_is_identity_bound() {
        let ids = ids();
        let wrong = ProgramIds {
            engine: Pubkey::new_from_array([99; 32]),
            ..ids
        };
        let mut data = EVENT_CPI_PREFIX.to_vec();
        data.extend_from_slice(&discriminator("event", "OwnerSovereignPageClosedV1"));
        assert_eq!(
            process_coordinator(&ids.coordinator, &wrong, &[], &data),
            Err(if cfg!(feature = "eligibility-management-sbf-fixture") {
                RuntimeError::WrongProgram
            } else {
                RuntimeError::Metas(MetaError::AccountCount)
            })
        );
        assert_eq!(
            process_coordinator(&ids.coordinator, &ids, &[], &data),
            Err(RuntimeError::Metas(MetaError::AccountCount))
        );
    }

    #[cfg(not(feature = "production-lifecycle"))]
    #[test]
    fn owner_final_cleanup_event_fixture_is_identity_bound() {
        let ids = ids();
        let wrong = ProgramIds {
            engine: Pubkey::new_from_array([99; 32]),
            ..ids
        };
        let mut data = EVENT_CPI_PREFIX.to_vec();
        data.extend_from_slice(&discriminator("event", "OwnerSovereignFinalizedV1"));
        assert_eq!(
            process_coordinator(&ids.coordinator, &wrong, &[], &data),
            Err(if cfg!(feature = "eligibility-management-sbf-fixture") {
                RuntimeError::WrongProgram
            } else {
                RuntimeError::Metas(MetaError::AccountCount)
            })
        );
        assert_eq!(
            process_coordinator(&ids.coordinator, &ids, &[], &data),
            Err(RuntimeError::Metas(MetaError::AccountCount))
        );
    }

    #[test]
    fn dispatch_checks_trusted_program_ids_before_instruction_data() {
        let valid = ids();
        for invalid in [
            ProgramIds {
                coordinator: valid.engine,
                ..valid
            },
            ProgramIds {
                coordinator: Pubkey::default(),
                ..valid
            },
            ProgramIds {
                engine: Pubkey::default(),
                ..valid
            },
        ] {
            assert_eq!(
                process_coordinator(&invalid.coordinator, &invalid, &[], &[]),
                Err(RuntimeError::WrongProgram)
            );
            assert_eq!(
                process_engine(&invalid.engine, &invalid, &[], &[]),
                Err(RuntimeError::WrongProgram)
            );
        }
        assert_eq!(
            process_coordinator(&valid.engine, &valid, &[], &[]),
            Err(RuntimeError::WrongProgram)
        );
        assert_eq!(
            process_engine(&valid.coordinator, &valid, &[], &[]),
            Err(RuntimeError::WrongProgram)
        );
    }

    #[test]
    fn dispatch_rejects_every_unimplemented_instruction() {
        let ids = ids();
        for (name, length) in CoordinatorInstruction::LAYOUTS {
            if *name == "swap_sell" || *name == "swap_buy" {
                continue;
            }
            #[cfg(feature = "production-lifecycle")]
            if *name == "allocate_bin_page" {
                continue;
            }
            if cfg!(any(
                feature = "approval-sbf-fixture",
                feature = "production-registry"
            )) && matches!(
                *name,
                "set_vetted_launcher" | "set_launcher_verifier" | "set_approved_token"
            ) {
                continue;
            }
            let mut data = discriminator("global", name).to_vec();
            data.resize(8 + length, 0);
            CoordinatorInstruction::decode(&data).unwrap();
            assert_eq!(
                process_coordinator(&ids.coordinator, &ids, &[], &data),
                Err(RuntimeError::Program(ProgramError::InvalidInstructionData)),
                "{name}"
            );
        }
        for (name, length) in EngineInstruction::LAYOUTS {
            if *name == "sell" || *name == "buy" {
                continue;
            }
            #[cfg(feature = "production-lifecycle")]
            if *name == "allocate_bin_page" {
                continue;
            }
            let mut data = discriminator("global", name).to_vec();
            data.resize(8 + length, 0);
            EngineInstruction::decode(&data).unwrap();
            assert_eq!(
                process_engine(&ids.engine, &ids, &[], &data),
                Err(RuntimeError::Program(ProgramError::InvalidInstructionData)),
                "{name}"
            );
        }
    }

    #[test]
    fn beta_dispatch_rejects_renunciation_and_sale_configuration() {
        use sovereign_protocol_abi::instructions::CoordinatorOwnershipSaleFeeInstruction;

        let ids = ids();
        let genesis = Pubkey::new_from_array([2; 32]);
        for (data, expected) in [
            (
                CoordinatorInstruction::RenounceSovereignControl {}
                    .encode()
                    .unwrap(),
                RuntimeError::Program(ProgramError::InvalidInstructionData),
            ),
            (
                CoordinatorOwnershipSaleFeeInstruction::InitializeOwnershipSaleFeeConfigV1 {}
                    .encode()
                    .unwrap(),
                RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData),
            ),
            (
                CoordinatorOwnershipSaleFeeInstruction::UpdateOwnershipSaleFeeRecipientV1 {
                    expected_revision: 0,
                }
                .encode()
                .unwrap(),
                RuntimeError::Coordinator(CoordinatorError::InvalidInstructionData),
            ),
        ] {
            assert_eq!(
                process_coordinator(&ids.coordinator, &ids, &[], &data),
                Err(expected.clone())
            );
            assert_eq!(
                process_coordinator_with_genesis(&ids.coordinator, &ids, &genesis, &[], &data),
                Err(expected)
            );
            assert_eq!(
                process_engine(&ids.engine, &ids, &[], &data),
                Err(RuntimeError::Program(ProgramError::InvalidInstructionData))
            );
        }
    }

    #[test]
    fn dispatch_routes_coordinator_buy_and_rejects_malformed_bytes() {
        let ids = ids();
        let data = CoordinatorInstruction::SwapBuy {
            gor_input: 1_000,
            min_tokens_out: 39,
            max_swap_fee_bps: 50,
            transfer_fee_quote: TransferFeeQuote {
                epoch: 0,
                basis_points: 0,
                maximum_fee: 0,
            },
        }
        .encode()
        .unwrap();
        assert_eq!(
            process_coordinator(&ids.coordinator, &ids, &[], &data),
            Err(RuntimeError::Metas(MetaError::AccountCount))
        );
        for length in 0..data.len() {
            assert_eq!(
                process_coordinator(&ids.coordinator, &ids, &[], &data[..length]),
                Err(RuntimeError::Coordinator(
                    CoordinatorError::InvalidInstructionData
                ))
            );
        }
        let mut trailing = data;
        trailing.push(0);
        assert_eq!(
            process_coordinator(&ids.coordinator, &ids, &[], &trailing),
            Err(RuntimeError::Coordinator(
                CoordinatorError::InvalidInstructionData
            ))
        );
    }

    #[test]
    fn dispatch_routes_engine_buy_and_rejects_malformed_buy_bytes() {
        let ids = ids();
        let wire = EngineInstruction::Buy {
            gor_input: 1_000,
            min_tokens_out: 39,
            effective_fee_bps: 50,
            transfer_fee_quote: TransferFeeQuote {
                epoch: 0,
                basis_points: 0,
                maximum_fee: 0,
            },
        }
        .encode()
        .unwrap();
        assert_eq!(
            process_engine(&ids.engine, &ids, &[], &wire),
            Err(RuntimeError::Metas(MetaError::AccountCount))
        );
        for size in 0..wire.len() {
            assert_eq!(
                process_engine(&ids.engine, &ids, &[], &wire[..size]),
                Err(RuntimeError::Program(ProgramError::InvalidInstructionData))
            );
        }
        let mut trailing = wire;
        trailing.push(0);
        assert_eq!(
            process_engine(&ids.engine, &ids, &[], &trailing),
            Err(RuntimeError::Program(ProgramError::InvalidInstructionData))
        );
    }

    #[test]
    fn dispatch_routes_sell_and_event_without_swallowing_handler_failures() {
        let ids = ids();
        let quote = TransferFeeQuote {
            epoch: 0,
            basis_points: 0,
            maximum_fee: 0,
        };
        let coordinator = CoordinatorInstruction::SwapSell {
            token_input: 9,
            min_gor_out: 1,
            max_swap_fee_bps: 50,
            transfer_fee_quote: quote,
        }
        .encode()
        .unwrap();
        let engine = EngineInstruction::Sell {
            token_input: 9,
            min_gor_out: 1,
            effective_fee_bps: 50,
            transfer_fee_quote: quote,
        }
        .encode()
        .unwrap();
        assert_eq!(
            process_coordinator(&ids.coordinator, &ids, &[], &coordinator),
            Err(RuntimeError::Metas(MetaError::AccountCount))
        );
        assert_eq!(
            process_engine(&ids.engine, &ids, &[], &engine),
            Err(RuntimeError::Metas(MetaError::AccountCount))
        );
        assert_eq!(
            process_coordinator(&ids.coordinator, &ids, &[], &EVENT_CPI_PREFIX),
            Err(RuntimeError::Metas(MetaError::AccountCount))
        );
        for size in 0..coordinator.len() {
            assert_eq!(
                process_coordinator(&ids.coordinator, &ids, &[], &coordinator[..size]),
                Err(RuntimeError::Coordinator(
                    CoordinatorError::InvalidInstructionData
                ))
            );
            assert_eq!(
                process_engine(&ids.engine, &ids, &[], &engine[..size]),
                Err(RuntimeError::Program(ProgramError::InvalidInstructionData))
            );
        }
        let mut trailing = coordinator;
        trailing.push(0);
        assert_eq!(
            process_coordinator(&ids.coordinator, &ids, &[], &trailing),
            Err(RuntimeError::Coordinator(
                CoordinatorError::InvalidInstructionData
            ))
        );
        assert_eq!(
            process_engine(&ids.engine, &ids, &[], &trailing),
            Err(RuntimeError::Program(ProgramError::InvalidInstructionData))
        );
    }
}
