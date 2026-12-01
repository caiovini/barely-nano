mod common_rules;
mod epoch_block_rules;
mod helpers;
mod open_block_rules;
mod receive_block_rules;
mod send_block_rules;
#[cfg(test)]
mod tests;

use super::BlockInsertInstructions;
use crate::BlockError;
use rsnano_core::{
    utils::UnixMillisTimestamp, Account, AccountInfo, Block, Epochs, PendingInfo, SavedBlock,
};
use rsnano_work::WorkThresholds;

/// Validates a single block before it gets inserted into the ledger
pub(crate) struct BlockValidator<'a> {
    pub block: &'a Block,
    pub epochs: &'a Epochs,
    pub work: &'a WorkThresholds,
    pub block_exists: bool,
    pub account: Account,
    pub previous_block: Option<SavedBlock>,
    pub old_account_info: Option<AccountInfo>,
    pub pending_receive_info: Option<PendingInfo>,
    pub any_pending_exists: bool,
    pub source_block_exists: bool,
    pub is_genesis: bool,
    pub signature_verified: bool,
    pub now: UnixMillisTimestamp,
}

impl<'a> BlockValidator<'a> {
    #[inline]
    fn run_checks(&self) -> Result<(), BlockError> {
        self.epoch_block_pre_checks()?;
        self.ensure_block_does_not_exist_yet()?;
        self.ensure_valid_predecessor()?;
        self.ensure_account_exists_for_none_open_block()?;
        self.ensure_no_double_account_open()?;
        self.ensure_previous_block_is_correct()?;
        self.ensure_valid_signature()?;
        self.ensure_block_is_not_for_burn_account()?;
        self.ensure_open_block_has_link()?;
        self.ensure_no_receive_balance_change_without_link()?;
        self.ensure_pending_receive_is_correct()?;
        self.ensure_sufficient_work()?;
        self.ensure_no_negative_amount_sent()?;
        self.ensure_valid_epoch_block()?;
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) fn validate(&self) -> Result<BlockInsertInstructions, BlockError> {
        self.run_checks()?;
        Ok(self.build_instructions(self.old_account_info.clone().unwrap_or_default()))
    }

    #[inline]
    pub(crate) fn validate_owned(self) -> Result<BlockInsertInstructions, BlockError> {
        self.run_checks()?;
        Ok(self.into_instructions())
    }

    #[inline]
    fn into_instructions(mut self) -> BlockInsertInstructions {
        let is_send = self.is_send();
        let is_recv = self.is_receive();
        let is_epoch = self.is_epoch_block();
        let src_epoch = self.source_epoch();
        let epoch = if is_epoch {
            self.block_epoch_version()
        } else {
            let old_ep = self
                .old_account_info
                .as_ref()
                .map(|i| i.epoch)
                .unwrap_or(rsnano_core::Epoch::Epoch0);
            core::cmp::max(old_ep, src_epoch)
        };
        let old_bal = self
            .old_account_info
            .as_ref()
            .map(|i| i.balance)
            .unwrap_or_default();
        let new_bal = self.new_balance();
        let height = self.new_block_count();
        let rep = self.new_representative();
        let open_blk = self.open_block();
        let details = rsnano_core::BlockDetails::new(epoch, is_send, is_recv, is_epoch);

        let delete_pending = if is_recv {
            Some(rsnano_core::PendingKey::new(
                self.account,
                self.block.source_or_link(),
            ))
        } else {
            None
        };
        let insert_pending = match self.block {
            Block::State(_) => {
                if is_send {
                    let amount = if old_bal > new_bal {
                        old_bal - new_bal
                    } else {
                        new_bal - old_bal
                    };
                    Some((
                        rsnano_core::PendingKey::for_send_block(self.block),
                        PendingInfo::new(self.account, amount, epoch),
                    ))
                } else {
                    None
                }
            }
            Block::LegacySend(send) => {
                let amount_sent = self.amount_sent();
                Some((
                    rsnano_core::PendingKey::new(send.destination(), rsnano_core::BlockBase::hash(send)),
                    PendingInfo::new(self.account, amount_sent, rsnano_core::Epoch::Epoch0),
                ))
            }
            _ => None,
        };
        let set_sideband = rsnano_core::BlockSideband {
            height,
            timestamp: self.now,
            account: self.account,
            balance: new_bal,
            details,
            source_epoch: src_epoch,
        };
        let set_account_info = AccountInfo {
            head: self.block.hash(),
            representative: rep,
            open_block: open_blk,
            balance: new_bal,
            modified: self.now.into(),
            block_count: height,
            epoch,
        };
        let old_account_info = self.old_account_info.take().unwrap_or_default();

        BlockInsertInstructions {
            account: self.account,
            old_account_info,
            set_account_info,
            delete_pending,
            insert_pending,
            set_sideband,
            is_epoch_block: is_epoch,
        }
    }

    fn build_instructions(&self, old_account_info: AccountInfo) -> BlockInsertInstructions {
        BlockInsertInstructions {
            account: self.account,
            old_account_info,
            set_account_info: self.new_account_info(),
            delete_pending: self.delete_received_pending_info(),
            insert_pending: self.new_pending_info(),
            set_sideband: self.new_sideband(),
            is_epoch_block: self.is_epoch_block(),
        }
    }
}
