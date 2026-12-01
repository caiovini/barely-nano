use alloc::vec::Vec;
mod backlog_index;
mod backlog_scan;
mod block_batch_processor;
pub use block_batch_processor::{PROF as BLOCK_PROF, try_drop_deferred_batch};
mod block_context;
mod block_processor;
mod block_processor_queue;
mod bounded_backlog;
mod bounded_backlog_plugin;
mod local_block_broadcaster;
mod process_queue;
mod unchecked_map;

use rsnano_core::{Block, BlockHash, SavedBlock};
use rsnano_ledger::{BlockError, RollbackResults};

pub use backlog_scan::{BacklogScan, BacklogScanConfig};
pub use block_context::*;
pub use block_processor::*;
pub(crate) use block_processor_queue::*;
pub use bounded_backlog::*;
pub(crate) use bounded_backlog_plugin::*;
pub(crate) use local_block_broadcaster::*;
pub use process_queue::ProcessQueueConfig;
use rsnano_stats::DetailType;
use strum_macros::{EnumCount, EnumIter, IntoStaticStr};
pub use unchecked_map::*;

#[derive(Debug)]
pub enum LedgerEvent {
    /// The confirmed block + it's confirmation root
    BlocksProcessed(Vec<ProcessedResult>),
    BlocksConfirmed(Vec<(SavedBlock, BlockHash)>),
    BlocksRolledBack(RollbackResults),
    ConfirmationFailed(BlockHash),
    ConfirmingSetNearFull,
    ConfirmingSetRecovered,
}

#[derive(Clone, Debug)]
pub enum ProcessedBlock {
    Saved(SavedBlock),
    Unsaved(Block),
}

impl ProcessedBlock {
    #[inline]
    pub fn block(&self) -> &Block {
        match self {
            Self::Saved(sb) => sb,
            Self::Unsaved(b) => b,
        }
    }

    #[inline]
    pub fn saved_block(&self) -> Option<&SavedBlock> {
        match self {
            Self::Saved(sb) => Some(sb),
            Self::Unsaved(_) => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ProcessedResult {
    pub block_data: ProcessedBlock,
    pub account: Option<rsnano_core::Account>,
    pub source: BlockSource,
    pub status: Result<(), BlockError>,
    pub channel_id: rsnano_network::ChannelId,
}

impl ProcessedResult {
    #[inline]
    pub fn block(&self) -> &Block {
        self.block_data.block()
    }

    #[inline]
    pub fn saved_block(&self) -> Option<&SavedBlock> {
        self.block_data.saved_block()
    }
}

#[derive(
    Copy, Clone, PartialEq, Eq, Debug, PartialOrd, Ord, EnumIter, EnumCount, Hash, IntoStaticStr,
)]
#[strum(serialize_all = "snake_case")]
pub enum BlockSource {
    Unknown = 0,
    Live,
    LiveOriginator,
    Bootstrap,
    BootstrapLegacy,
    Unchecked,
    Local,
    Forced,
    Election,
}

impl From<BlockSource> for DetailType {
    fn from(value: BlockSource) -> Self {
        match value {
            BlockSource::Unknown => DetailType::Unknown,
            BlockSource::Live => DetailType::Live,
            BlockSource::LiveOriginator => DetailType::LiveOriginator,
            BlockSource::Bootstrap => DetailType::Bootstrap,
            BlockSource::BootstrapLegacy => DetailType::BootstrapLegacy,
            BlockSource::Unchecked => DetailType::Unchecked,
            BlockSource::Local => DetailType::Local,
            BlockSource::Forced => DetailType::Forced,
            BlockSource::Election => DetailType::Election,
        }
    }
}
