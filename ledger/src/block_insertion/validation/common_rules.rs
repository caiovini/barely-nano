use super::BlockValidator;
use crate::BlockError;
use rsnano_core::PublicKey;

impl<'a> BlockValidator<'a> {
    pub(crate) fn ensure_block_does_not_exist_yet(&self) -> Result<(), BlockError> {
        if self.block_exists {
            Err(BlockError::Old)
        } else {
            Ok(())
        }
    }

    pub(crate) fn ensure_valid_signature(&self) -> Result<(), BlockError> {
        if let rsnano_core::Block::State(state_block) = self.block {
            if self.has_epoch_link(state_block) && !self.is_epoch_block() {
                let pub_key: PublicKey = self.account.into();
                return pub_key
                    .verify(self.block.hash().as_bytes(), self.block.signature())
                    .map_err(|_| BlockError::BadSignature);
            }
        }
        if self.signature_verified || self.block.is_signature_verified() {
            return Ok(());
        }
        let result = if self.is_epoch_block() {
            self.epochs.validate_epoch_signature(self.block)
        } else {
            let pub_key: PublicKey = self.account.into();
            self.block.verify_with_key(&pub_key)
        };
        
        if result.is_err() {
            tracing::debug!(
                "Validation: BadSignature - Hash: {}, Account: {}, is_epoch: {}",
                self.block.hash(),
                self.account,
                self.is_epoch_block()
            );
        }

        result.map_err(|_| BlockError::BadSignature)
    }

    pub(crate) fn ensure_account_exists_for_none_open_block(&self) -> Result<(), BlockError> {
        if !self.block.is_open() && self.is_new_account() {
            Err(BlockError::GapPrevious)
        } else {
            Ok(())
        }
    }

    pub(crate) fn ensure_previous_block_is_correct(&self) -> Result<(), BlockError> {
        self.ensure_previous_block_exists()?;
        self.ensure_previous_block_is_account_head()
    }

    fn ensure_previous_block_exists(&self) -> Result<(), BlockError> {
        if self.account_exists() && !self.has_previous_block() {
            tracing::debug!(
                "Validation: GapPrevious - account {} exists but previous block {} NOT found in store",
                self.account.encode_account(),
                self.block.previous()
            );
            return Err(BlockError::GapPrevious);
        }

        if self.is_new_account() && !self.block.previous().is_zero() {
            tracing::debug!("Validation: GapPrevious - new account but previous hash is non-zero: {}", self.block.previous());
            return Err(BlockError::GapPrevious);
        }

        Ok(())
    }

    fn ensure_previous_block_is_account_head(&self) -> Result<(), BlockError> {
        if let Some(info) = &self.old_account_info {
            if self.block.previous() != info.head {
                return Err(BlockError::Fork);
            }
        }

        Ok(())
    }

    pub(crate) fn ensure_sufficient_work(&self) -> Result<(), BlockError> {
        if self.is_genesis {
            return Ok(());
        }
        if !cfg!(test) && self.block.is_pow_base_verified() {
            let valid_epoch = match self.block {
                rsnano_core::Block::State(s) => {
                    if self.has_epoch_link(s) && self.previous_balance() == s.balance() {
                        !matches!(
                            self.epochs
                                .epoch(&s.link())
                                .unwrap_or(rsnano_core::Epoch::Invalid),
                            rsnano_core::Epoch::Invalid
                        )
                    } else {
                        true
                    }
                }
                _ => true,
            };
            if valid_epoch {
                return Ok(());
            }
        }
        let details = self.block_details();
        if !self.work.is_valid_pow(self.block, &details) {
            Err(BlockError::InsufficientWork)
        } else {
            Ok(())
        }
    }

    pub(crate) fn ensure_valid_predecessor(&self) -> Result<(), BlockError> {
        if self.block.previous().is_zero() {
            return Ok(());
        }

        if let Some(previous) = self.previous_block.as_ref() {
            if !self.block.valid_predecessor(previous.block_type()) {
                return Err(BlockError::BlockPosition);
            }
            return Ok(());
        }

        if self.has_previous_block() {
            return Ok(());
        }

        Err(BlockError::GapPrevious)
    }
}
