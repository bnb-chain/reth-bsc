//! Amsterdam block gas and payment reservations, matching go-bsc's two gas pools.

use crate::consensus::payment_lane::{Budget, LaneError, LaneType};
use reth_evm::block::{BlockExecutionError, BlockValidationError};

/// Per-dimension producer ceilings after withholding system and builder-payment gas.
#[derive(Clone, Copy, Debug)]
pub struct ProducerGasLimits {
    /// Maximum cumulative execution gas.
    pub execution: u64,
    /// Maximum cumulative state gas.
    pub state: u64,
}

impl From<u64> for ProducerGasLimits {
    fn from(limit: u64) -> Self {
        Self { execution: limit, state: limit }
    }
}

impl ProducerGasLimits {
    /// Withholds declared payment gas in both dimensions; execution alone is capped.
    pub(crate) fn reserve_payment(limit: u64, payment: u64, execution_cap: u64) -> Option<Self> {
        Some(Self {
            execution: limit.checked_sub(payment.min(execution_cap))?,
            state: limit.checked_sub(payment)?,
        })
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct AmsterdamGas {
    pub execution: u64,
    pub state: u64,
    payment_execution: u64,
    payment_state: u64,
}

impl AmsterdamGas {
    pub fn used(&self) -> u64 {
        self.execution.max(self.state)
    }

    /// Go-BSC reports the largest payment usage and largest unused quota independently.
    /// They can come from different dimensions, even when one has exhausted its quota.
    pub(super) fn payment_lane_usage(&self, quota: u64) -> (u64, u64) {
        let used = self.payment_execution.max(self.payment_state);
        let idle = quota.saturating_sub(self.payment_execution.min(self.payment_state));
        (used, idle)
    }

    /// Largest declared gas limit the two remaining budgets can accommodate.
    /// Once execution can cover a full cap, only state gas constrains the limit.
    pub fn available(&self, limits: ProducerGasLimits, execution_cap: u64) -> u64 {
        let execution = limits.execution.saturating_sub(self.execution);
        let state = limits.state.saturating_sub(self.state);
        if execution >= execution_cap {
            state
        } else {
            execution.min(state)
        }
    }

    pub fn validate(
        &self,
        limit: u64,
        tx_limit: u64,
        execution_cap: u64,
    ) -> Result<(), BlockExecutionError> {
        self.validate_limits(limit.into(), tx_limit, execution_cap)
    }

    pub fn validate_limits(
        &self,
        limits: ProducerGasLimits,
        tx_limit: u64,
        execution_cap: u64,
    ) -> Result<(), BlockExecutionError> {
        let cap = u64::from(u32::MAX);
        if tx_limit > cap {
            let error = revm::context::result::InvalidTransaction::TxGasLimitGreaterThanCap {
                gas_limit: tx_limit,
                cap,
            };
            return Err(BlockValidationError::Other(Box::new(error)).into());
        }
        for (limit, used, required) in [
            (limits.execution, self.execution, tx_limit.min(execution_cap)),
            (limits.state, self.state, tx_limit),
        ] {
            let available = limit.saturating_sub(used);
            if required > available {
                return Err(BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                    transaction_gas_limit: required,
                    block_available_gas: available,
                }
                .into());
            }
        }
        Ok(())
    }

    pub fn record(
        &mut self,
        execution: u64,
        state: u64,
        lane: LaneType,
    ) -> Result<(), BlockExecutionError> {
        self.execution = self
            .execution
            .checked_add(execution)
            .ok_or_else(|| BlockExecutionError::msg("execution gas overflow"))?;
        self.state = self
            .state
            .checked_add(state)
            .ok_or_else(|| BlockExecutionError::msg("state gas overflow"))?;
        if lane == LaneType::PaymentLane {
            self.payment_execution = self
                .payment_execution
                .checked_add(execution)
                .ok_or_else(|| BlockExecutionError::msg("payment execution gas overflow"))?;
            self.payment_state = self
                .payment_state
                .checked_add(state)
                .ok_or_else(|| BlockExecutionError::msg("payment state gas overflow"))?;
        }
        Ok(())
    }

    /// Finalized blocks include actual Parlia gas on top of the user gas maximum.
    pub fn verify_final_lane(&self, limit: u64, total: u64, quota: u64) -> Result<(), LaneError> {
        let user = self.used();
        if total < user || total > limit {
            return Err(LaneError::InvalidGasTotal { user, total, limit });
        }
        self.verify_lane(limit - (total - user), quota)
    }

    pub fn verify_lane(&self, limit: u64, quota: u64) -> Result<(), LaneError> {
        Budget { payment_lane_quota: quota, payment_lane_used: self.payment_execution }
            .verify(limit, self.execution)?;
        Budget { payment_lane_quota: quota, payment_lane_used: self.payment_state }
            .verify(limit, self.state)
    }

    pub fn admits(
        &self,
        limit: u64,
        quota: u64,
        lane: LaneType,
        tx_limit: u64,
        execution_cap: u64,
    ) -> bool {
        self.admits_limits(limit.into(), quota, lane, tx_limit, execution_cap)
    }

    pub fn admits_limits(
        &self,
        limits: ProducerGasLimits,
        quota: u64,
        lane: LaneType,
        tx_limit: u64,
        execution_cap: u64,
    ) -> bool {
        Budget { payment_lane_quota: quota, payment_lane_used: self.payment_execution }.admits(
            limits.execution.saturating_sub(self.execution),
            lane,
            tx_limit.min(execution_cap),
        ) && Budget { payment_lane_quota: quota, payment_lane_used: self.payment_state }.admits(
            limits.state.saturating_sub(self.state),
            lane,
            tx_limit,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn available_subtracts_usage_from_the_matching_reservation() {
        let cap = 1 << 24;
        let limits = ProducerGasLimits::reserve_payment(60_000_000, 30_000_000, cap).unwrap();
        let mut gas =
            AmsterdamGas { execution: 30_000_000, state: 5_000_000, ..Default::default() };
        assert_eq!(gas.available(limits, cap), 13_222_784);
        gas.execution = limits.execution - cap;
        assert_eq!(gas.available(limits, cap), 25_000_000);
        gas.execution += 1;
        assert_eq!(gas.available(limits, cap), cap - 1);
        gas.state = limits.state - 15_000;
        assert_eq!(gas.available(limits, cap), 15_000);
    }

    #[test]
    fn finalized_lane_rejects_inconsistent_totals_even_with_no_idle_quota() {
        let gas = AmsterdamGas { execution: 40, state: 80, ..Default::default() };
        for total in [79, 101] {
            assert_eq!(
                gas.verify_final_lane(100, total, 0),
                Err(LaneError::InvalidGasTotal { user: 80, total, limit: 100 })
            );
        }
        assert!(gas.verify_final_lane(100, 100, 0).is_ok());
        assert!(gas.verify_final_lane(100, 90, 10).is_ok());
        assert!(gas.verify_final_lane(100, 91, 10).is_err());
    }

    #[test]
    fn admission_checks_each_dimension_and_caps_only_execution() {
        let gas = AmsterdamGas { execution: 80, state: 20, ..Default::default() };
        assert!(gas.validate(100, 60, 20).is_ok());
        assert!(gas.validate(100, 81, 20).is_err());
        assert!(gas.validate(100, 60, 21).is_err());
    }

    #[test]
    fn amsterdam_total_transaction_cap_is_independent_of_block_budget() {
        let gas = AmsterdamGas::default();
        let cap = u64::from(u32::MAX);
        assert!(gas.validate(cap + 1, cap, 1 << 24).is_ok());
        let err = gas.validate(cap + 1, cap + 1, 1 << 24).unwrap_err();
        let BlockExecutionError::Validation(BlockValidationError::Other(error)) = err else {
            panic!("expected a transaction cap validation error");
        };
        assert!(matches!(error.downcast_ref::<revm::context::result::InvalidTransaction>(),
            Some(revm::context::result::InvalidTransaction::TxGasLimitGreaterThanCap { gas_limit, cap: actual })
                if *gas_limit == cap + 1 && *actual == cap));
    }

    #[test]
    fn payment_in_one_dimension_does_not_release_the_other() {
        let mut gas = AmsterdamGas::default();
        gas.record(20, 0, LaneType::PaymentLane).unwrap();
        gas.record(70, 81, LaneType::GeneralLane).unwrap();
        assert_eq!(gas.used(), 90);
        assert!(gas.verify_lane(100, 20).is_err());
        assert!(!gas.admits(100, 20, LaneType::GeneralLane, 1, 1));
        assert!(gas.admits(100, 20, LaneType::PaymentLane, 1, 1));
    }

    #[test]
    fn system_gas_reduces_both_budgets() {
        let mut gas = AmsterdamGas::default();
        gas.record(80, 70, LaneType::GeneralLane).unwrap();
        assert!(gas.verify_lane(100, 20).is_ok());
        assert!(gas.verify_lane(99, 20).is_err());
    }

    #[test]
    fn payment_reservation_caps_execution_but_withholds_all_state_gas() {
        let limits = ProducerGasLimits::reserve_payment(100, 60, 20).unwrap();
        assert_eq!((limits.execution, limits.state), (80, 40));
        let gas = AmsterdamGas { execution: 70, state: 0, ..Default::default() };
        assert!(gas.validate_limits(limits, 10, 20).is_ok());
        assert!(gas.validate_limits(limits, 11, 20).is_err());
        let gas = AmsterdamGas { execution: 0, state: 30, ..Default::default() };
        assert!(gas.validate_limits(limits, 10, 20).is_ok());
        assert!(gas.validate_limits(limits, 11, 20).is_err());
        assert!(ProducerGasLimits::reserve_payment(59, 60, 20).is_none());
        // Releasing payment restores the original ceiling in each dimension.
        assert!(gas.validate_limits(100.into(), 60, 20).is_ok());
    }
}
