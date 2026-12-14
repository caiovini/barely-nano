//! Diagnostics only: bounded ring buffers recording bootstrap block-pull replies and their
//! block-processor outcomes for accounts that other blocked accounts depend on ("roots").
//! Read by `/api/metrics`; never influences bootstrap or consensus behaviour.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use rsnano_core::{Account, BlockHash};
use spin::Mutex;

const CAP: usize = 16;

/// One block-pull reply for a dependency account.
#[derive(Clone, Copy, Debug)]
pub struct RootReply {
    pub account: Account,
    /// 1 = BlocksByHash, 2 = BlocksByAccount
    pub query_type: u8,
    /// Requested start hash (zero when pulling by account)
    pub start: BlockHash,
    pub requested: u16,
    pub resp_len: u16,
    /// 0 = Ok, 1 = NothingNew, 2 = Invalid
    pub verify: u8,
    pub first_hash: BlockHash,
    pub first_prev: BlockHash,
    /// Account field of the first returned block (zero for legacy blocks)
    pub first_account: Account,
    pub first_exists: bool,
    /// Blocks actually submitted to the block processor after filtering (0xFFFF = none/n.a.)
    pub submitted: u16,
}

/// Block-processor outcome of the last submitted block of a dependency account's pull batch.
#[derive(Clone, Copy, Debug)]
pub struct RootOutcome {
    pub account: Account,
    pub hash: BlockHash,
    /// 0 Ok, 1 GapPrevious, 2 Old, 3 GapSource, 4 GapEpochOpenPending, 5 Unreceivable, 9 other
    pub result: u8,
}

static REPLIES: Mutex<VecDeque<RootReply>> = Mutex::new(VecDeque::new());
static OUTCOMES: Mutex<VecDeque<RootOutcome>> = Mutex::new(VecDeque::new());

pub(crate) fn record_reply(r: RootReply) {
    if let Some(mut q) = REPLIES.try_lock() {
        if q.len() >= CAP {
            q.pop_front();
        }
        q.push_back(r);
    }
}

/// Updates the `submitted` count of the most recent reply for `account`.
pub(crate) fn set_submitted(account: Account, submitted: usize) {
    if let Some(mut q) = REPLIES.try_lock() {
        if let Some(r) = q.iter_mut().rev().find(|r| r.account == account) {
            r.submitted = submitted.min(0xFFFE) as u16;
        }
    }
}

pub(crate) fn record_outcome(o: RootOutcome) {
    if let Some(mut q) = OUTCOMES.try_lock() {
        if q.len() >= CAP {
            q.pop_front();
        }
        q.push_back(o);
    }
}

pub fn replies() -> Vec<RootReply> {
    REPLIES.lock().iter().copied().collect()
}

pub fn outcomes() -> Vec<RootOutcome> {
    OUTCOMES.lock().iter().copied().collect()
}
